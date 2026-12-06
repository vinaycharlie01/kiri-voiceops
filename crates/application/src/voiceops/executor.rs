//! ActionExecution and RecoveryVerification.
//!
//! An approved operation runs through the existing [`ContainerService`]
//! (its state rules and activity feed), then the container is inspected
//! again and again until it is verifiably recovered or the time is up. An
//! engine accepting the request is never reported as success on its own.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use kai_domain::voiceops::{
    ApprovalRequest, AuditKind, ContainerDiagnostics, ContainerInspection, Correlation,
    HealthStatus, IncidentStage, Operation, RecoveryStatus,
};
use kai_domain::{ContainerId, ContainerState};

use super::config::VoiceOpsConfig;
use super::detection::Detector;
use super::records::Records;
use crate::{ContainerActionRequest, ContainerService};

/// The verified outcome of one operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionReport {
    pub operation: Operation,
    pub container: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub verified: bool,
    pub verdict: String,
    pub duration_ms: u64,
}

/// How verification judges one inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    Done,
    /// Keep waiting (health starting, restarting…).
    Wait(String),
    Failed(String),
}

/// Pure: has `op` taken effect on the container, judged from `after`?
/// `since_running` is how long it has been continuously running and healthy.
pub fn judge(
    op: Operation,
    before: Option<&ContainerInspection>,
    after: &ContainerInspection,
    since_running: Duration,
    stable: Duration,
) -> Check {
    match op {
        Operation::Stop => {
            if !after.running {
                Check::Done
            } else {
                Check::Wait(format!("{} is still running", after.container_name))
            }
        }
        Operation::Start | Operation::Restart => {
            if after.state == ContainerState::Exited || after.state == ContainerState::Dead {
                return Check::Failed(format!(
                    "{} stopped again{}",
                    after.container_name,
                    after
                        .exit_code
                        .map_or_else(String::new, |c| format!(" with exit code {c}"))
                ));
            }
            if let Some(b) = before
                && b.running && after.restart_count > b.restart_count {
                    return Check::Failed(format!(
                        "{} crashed and was restarted by Docker again",
                        after.container_name
                    ));
                }
            match after.health_status {
                HealthStatus::Unhealthy => Check::Failed(format!(
                    "{} is running but its health check fails",
                    after.container_name
                )),
                HealthStatus::Starting => Check::Wait("health check still starting".into()),
                _ if !after.running => {
                    Check::Wait(format!("{} is {}", after.container_name, after.state))
                }
                _ if since_running < stable => Check::Wait("watching that it stays up".into()),
                _ => Check::Done,
            }
        }
    }
}

pub struct Executor {
    records: Arc<Records>,
    containers: Arc<ContainerService>,
    diagnostics: Arc<dyn ContainerDiagnostics>,
    detector: Arc<Mutex<Detector>>,
    config: VoiceOpsConfig,
    poll: Duration,
}

impl std::fmt::Debug for Executor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor").finish_non_exhaustive()
    }
}

impl Executor {
    pub fn new(
        records: Arc<Records>,
        containers: Arc<ContainerService>,
        diagnostics: Arc<dyn ContainerDiagnostics>,
        detector: Arc<Mutex<Detector>>,
        config: VoiceOpsConfig,
    ) -> Self {
        Self {
            records,
            containers,
            diagnostics,
            detector,
            config,
            poll: Duration::from_secs(1),
        }
    }

    /// For tests: how often verification re-inspects.
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    fn stage(&self, a: &ApprovalRequest, stage: IncidentStage, note: String) {
        if let Some(id) = &a.incident_id {
            let now = self.records.now();
            self.records.update_incident(id, |i| {
                let _ = i.advance(stage, now, note);
            });
        }
    }

    /// Runs an approval that `Guard::begin_execution` already moved to Executing.
    pub fn execute(&self, a: &ApprovalRequest) -> ActionReport {
        let started = Instant::now();
        let started_at = self.records.now();
        let correlation = Correlation {
            incident_id: a.incident_id.clone(),
            conversation_id: Some(a.conversation_id.clone()),
            approval_id: Some(a.id.clone()),
            call_id: None,
        };
        let before = self.diagnostics.inspection(&a.target_id).ok();
        self.lock_detector().suppress(
            &a.target_id,
            started_at + self.config.verify_timeout + Duration::from_secs(30),
        );
        self.stage(
            a,
            IncidentStage::Executing,
            format!("{} {}", a.operation, a.target_name),
        );
        if let Some(id) = &a.incident_id {
            self.records.update_incident(id, |i| {
                i.recovery =
                    RecoveryStatus::Executing(format!("{} {}", a.operation, a.target_name));
            });
        }
        let performed = self.containers.perform_action(ContainerActionRequest {
            id: a.target_id.clone(),
            action: a.operation.action(),
            confirmed: true,
        });
        let report = match performed {
            Err(e) => ActionReport {
                operation: a.operation,
                container: a.target_name.clone(),
                before: before.as_ref().map(ContainerInspection::summary),
                after: self
                    .diagnostics
                    .inspection(&a.target_id)
                    .ok()
                    .map(|i| i.summary()),
                verified: false,
                verdict: format!("Docker refused or failed the {}: {e}", a.operation),
                duration_ms: started.elapsed().as_millis() as u64,
            },
            Ok(_) => {
                self.records.audit(
                    AuditKind::ActionExecuted,
                    correlation.clone(),
                    format!(
                        "{} {}: accepted by the engine; verifying",
                        a.operation, a.target_name
                    ),
                );
                self.stage(
                    a,
                    IncidentStage::Verifying,
                    "inspecting the container".into(),
                );
                self.verify(a, before.as_ref(), started)
            }
        };
        let now = self.records.now();
        self.records.audit(
            AuditKind::Verification,
            correlation,
            format!(
                "{} {}: {} ({}) in {} ms; before: {}; after: {}",
                a.operation,
                a.target_name,
                if report.verified {
                    "VERIFIED"
                } else {
                    "NOT RECOVERED"
                },
                report.verdict,
                report.duration_ms,
                report.before.as_deref().unwrap_or("unknown"),
                report.after.as_deref().unwrap_or("unknown"),
            ),
        );
        if let Some(id) = &a.incident_id {
            let verified = report.verified;
            let verdict = report.verdict.clone();
            self.records.update_incident(id, |i| {
                if verified {
                    i.recovery = RecoveryStatus::Verified(verdict.clone());
                    let _ = i.advance(IncidentStage::Recovered, now, verdict.clone());
                    if let Ok(d) = now.duration_since(i.detected_at) {
                        i.measure("resolution", d);
                    }
                } else {
                    i.recovery = RecoveryStatus::Failed(verdict.clone());
                    let _ = i.advance(IncidentStage::RecoveryFailed, now, verdict.clone());
                }
                i.measure("recovery", Duration::from_millis(report.duration_ms));
                if let Ok(d) = started_at.duration_since(a.requested_at) {
                    i.measure("approval_wait", d);
                }
            });
            if verified {
                self.lock_detector().closed(&a.target_id, now);
            }
        }
        report
    }

    fn lock_detector(&self) -> std::sync::MutexGuard<'_, Detector> {
        self.detector.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn verify(
        &self,
        a: &ApprovalRequest,
        before: Option<&ContainerInspection>,
        started: Instant,
    ) -> ActionReport {
        let deadline = started + self.config.verify_timeout;
        let mut running_since: Option<Instant> = None;
        let mut last: Option<ContainerInspection> = None;
        let mut reason;
        loop {
            match self.diagnostics.inspection(&a.target_id) {
                Ok(now) => {
                    let ok_now = now.running
                        && !matches!(
                            now.health_status,
                            HealthStatus::Unhealthy | HealthStatus::Starting
                        );
                    if ok_now {
                        running_since.get_or_insert_with(Instant::now);
                    } else {
                        running_since = None;
                    }
                    let up_for = running_since.map_or(Duration::ZERO, |s| s.elapsed());
                    let check = judge(a.operation, before, &now, up_for, self.config.verify_stable);
                    last = Some(now);
                    match check {
                        Check::Done => {
                            let after = last.as_ref().map(ContainerInspection::summary);
                            return ActionReport {
                                operation: a.operation,
                                container: a.target_name.clone(),
                                before: before.map(ContainerInspection::summary),
                                verdict: format!("verified: {}", after.clone().unwrap_or_default()),
                                after,
                                verified: true,
                                duration_ms: started.elapsed().as_millis() as u64,
                            };
                        }
                        Check::Failed(why) => {
                            reason = why;
                            // A crash right after a restart may be followed
                            // by Docker restarting it: keep watching until
                            // the deadline rather than declaring too early.
                            if a.operation == Operation::Stop
                                || Instant::now() + self.poll >= deadline
                            {
                                break;
                            }
                        }
                        Check::Wait(why) => reason = why,
                    }
                }
                Err(e) => reason = format!("cannot inspect: {e}"),
            }
            if Instant::now() + self.poll >= deadline {
                break;
            }
            std::thread::sleep(self.poll);
        }
        ActionReport {
            operation: a.operation,
            container: a.target_name.clone(),
            before: before.map(ContainerInspection::summary),
            after: last.as_ref().map(ContainerInspection::summary),
            verified: false,
            verdict: format!(
                "not recovered after {} s: {reason}",
                self.config.verify_timeout.as_secs()
            ),
            duration_ms: started.elapsed().as_millis() as u64,
        }
    }

    /// After a restart of Kiri during an action: what is the container's
    /// actual state now? (Never repeats the action.)
    pub fn current_state(&self, id: &ContainerId) -> String {
        match self.diagnostics.inspection(id) {
            Ok(i) => i.summary(),
            Err(e) => format!("cannot inspect: {e}"),
        }
    }
}

/// When a timestamp is unknown, durations are not invented.
pub fn since(earlier: Option<SystemTime>, later: SystemTime) -> Option<Duration> {
    later.duration_since(earlier?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insp(state: ContainerState, health: HealthStatus, restarts: u32) -> ContainerInspection {
        ContainerInspection {
            container_id: ContainerId::new("p").unwrap(),
            container_name: "payment".into(),
            image: "busybox".into(),
            running: state == ContainerState::Running,
            state,
            exit_code: Some(1),
            restart_count: restarts,
            oom_killed: false,
            health_status: health,
            health_failing_streak: 0,
            last_health_output: None,
            started_at: None,
            finished_at: None,
            restart_policy: "no".into(),
            engine_error: None,
            compose_service: None,
        }
    }

    const STABLE: Duration = Duration::from_secs(5);

    #[test]
    fn recovery_needs_running_healthy_and_stable() {
        use ContainerState::*;
        let r = Operation::Restart;
        let healthy = insp(Running, HealthStatus::Healthy, 0);
        assert_eq!(
            judge(r, None, &healthy, Duration::from_secs(6), STABLE),
            Check::Done
        );
        assert!(matches!(
            judge(r, None, &healthy, Duration::from_secs(1), STABLE),
            Check::Wait(_)
        ));
        assert!(matches!(
            judge(
                r,
                None,
                &insp(Running, HealthStatus::Starting, 0),
                Duration::from_secs(9),
                STABLE
            ),
            Check::Wait(_)
        ));
        assert!(matches!(
            judge(
                r,
                None,
                &insp(Running, HealthStatus::Unhealthy, 0),
                Duration::from_secs(9),
                STABLE
            ),
            Check::Failed(_)
        ));
        assert!(matches!(
            judge(
                r,
                None,
                &insp(Exited, HealthStatus::None, 0),
                Duration::ZERO,
                STABLE
            ),
            Check::Failed(_)
        ));
    }

    #[test]
    fn a_new_crash_after_the_restart_is_a_failure() {
        let before = insp(ContainerState::Running, HealthStatus::None, 2);
        let after = insp(ContainerState::Running, HealthStatus::None, 3);
        assert!(matches!(
            judge(
                Operation::Restart,
                Some(&before),
                &after,
                Duration::from_secs(9),
                STABLE
            ),
            Check::Failed(_)
        ));
    }

    #[test]
    fn stop_is_verified_by_not_running() {
        let stopped = insp(ContainerState::Exited, HealthStatus::None, 0);
        assert_eq!(
            judge(Operation::Stop, None, &stopped, Duration::ZERO, STABLE),
            Check::Done
        );
    }
}
