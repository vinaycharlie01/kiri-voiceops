//! VoiceOpsService: the facade driving adapters use.
//!
//! Composes the monitor (DockerMonitoring + IncidentDetection), the
//! investigator, the safety guard, the executor, the conversation
//! orchestrator and the phone notifier, and gives the desktop one snapshot
//! to render and a handful of commands. All work runs on background
//! threads; nothing here blocks a UI thread except `snapshot`, which only
//! copies memory.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use kai_domain::voiceops::{
    ApprovalId, ApprovalRequest, AudioDevice, AuditEvent, AuditKind, CallId, CallRecord,
    ContainerDiagnostics, ConversationId, Correlation, Incident, IncidentId, IncidentStage,
    LogQuery, NotificationState, Restriction, RestrictionId, RestrictionKind, Severity, Telephony,
    VoiceModel, VoiceOpsStore,
};
use kai_domain::{
    Clock, ContainerId, ContainerRuntime, ContainerState, EngineEvent, EngineEventSource,
};

use super::config::VoiceOpsConfig;
use super::conversation::{ConversationView, Conversations};
use super::desktop::{DesktopVoice, Levels};
use super::detection::{Decision, Detector, Observation, Signal};
use super::executor::Executor;
use super::investigation::{Gathered, analyze};
use super::phone::PhoneNotifier;
use super::records::{ObservedEvent, Records};
use super::safety::{Guard, Requester};
use super::tools::Toolbox;
use crate::ContainerService;

/// The adapters VoiceOps runs on, chosen by a composition root.
pub struct VoiceOpsPorts {
    pub runtime: Arc<dyn ContainerRuntime>,
    pub diagnostics: Arc<dyn ContainerDiagnostics>,
    pub events: Arc<dyn EngineEventSource>,
    /// The existing container use cases: actions go through them.
    pub containers: Arc<ContainerService>,
    pub voice: Option<Arc<dyn VoiceModel>>,
    pub telephony: Option<Arc<dyn Telephony>>,
    pub audio: Option<Arc<dyn AudioDevice>>,
    pub store: Arc<dyn VoiceOpsStore>,
    pub clock: Arc<dyn Clock>,
    /// The application log (never receives secrets).
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

/// Infrastructure at a glance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InfraSummary {
    pub engine_reachable: bool,
    pub engine_note: String,
    pub total: usize,
    pub running: usize,
    pub unhealthy: Vec<String>,
    pub restarting: Vec<String>,
    pub checked_at: Option<SystemTime>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorStatus {
    pub following_events: bool,
    pub events_seen: u64,
    pub last_event_at: Option<SystemTime>,
    pub last_error: Option<String>,
}

/// Everything the desktop shows, copied out in one call.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceOpsSnapshot {
    pub now: SystemTime,
    pub infra: InfraSummary,
    pub monitor: MonitorStatus,
    pub incidents: Vec<Incident>,
    pub calls: Vec<CallRecord>,
    pub approvals: Vec<ApprovalRequest>,
    pub restrictions: Vec<Restriction>,
    pub audit: Vec<AuditEvent>,
    pub model: Option<String>,
    pub desktop_audio_available: bool,
    pub desktop_conversation: Option<ConversationView>,
    pub desktop_error: Option<String>,
    pub levels: Levels,
    pub phone_conversation: Option<ConversationView>,
    pub calls_configured: bool,
    pub calls_enabled: bool,
    pub owner_phone_masked: Option<String>,
    pub telephony: String,
    pub config_warnings: Vec<String>,
    /// For per-incident cost estimates (`CostEstimate::new(incident.usage, &rates)`).
    pub cost_rates: kai_domain::voiceops::CostRates,
    /// Who may do what, in one line for the UI.
    pub access_policy: String,
}

pub struct VoiceOpsService {
    records: Arc<Records>,
    runtime: Arc<dyn ContainerRuntime>,
    diagnostics: Arc<dyn ContainerDiagnostics>,
    events: Arc<dyn EngineEventSource>,
    detector: Arc<Mutex<Detector>>,
    guard: Arc<Guard>,
    executor: Arc<Executor>,
    conversations: Arc<Conversations>,
    phone: Arc<PhoneNotifier>,
    desktop: DesktopVoice,
    infra: Mutex<InfraSummary>,
    monitor: Mutex<MonitorStatus>,
    events_seen: AtomicU64,
    started: AtomicBool,
    config_warnings: Vec<String>,
    config: VoiceOpsConfig,
    log: Arc<dyn Fn(String) + Send + Sync>,
}

impl std::fmt::Debug for VoiceOpsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceOpsService").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Docker's event words that matter to detection.
fn signal_for(action: &str) -> Option<Signal> {
    match action {
        "die" => Some(Signal::Died {
            exit_code: None,
            oom: false,
        }),
        "oom" => Some(Signal::Died {
            exit_code: Some(137),
            oom: true,
        }),
        "kill" | "stop" => Some(Signal::StopRequested),
        a if a.starts_with("health_status") && a.contains("unhealthy") => {
            Some(Signal::Unhealthy { output: None })
        }
        _ => None,
    }
}

impl VoiceOpsService {
    pub fn new(
        ports: VoiceOpsPorts,
        config: VoiceOpsConfig,
        config_warnings: Vec<String>,
    ) -> Arc<Self> {
        let kept_config = config.clone();
        let log = ports.log.clone();
        let store_log = log.clone();
        let records = Arc::new(Records::load(
            ports.store,
            ports.clock,
            Box::new(move |e| store_log(format!("voiceops store: {e}"))),
        ));
        let detector = Arc::new(Mutex::new(Detector::new(&config)));
        let guard = Arc::new(Guard::new(
            records.clone(),
            ports.runtime.clone(),
            config.clone(),
        ));
        let executor = Arc::new(Executor::new(
            records.clone(),
            ports.containers,
            ports.diagnostics.clone(),
            detector.clone(),
            config.clone(),
        ));
        let toolbox = Arc::new(
            Toolbox::new(
                records.clone(),
                ports.runtime.clone(),
                ports.diagnostics.clone(),
                guard.clone(),
                executor.clone(),
            )
            .with_cost_rates(kept_config.cost_rates.clone()),
        );
        let conversations = Arc::new(Conversations::new(
            records.clone(),
            ports.voice,
            toolbox,
            guard.clone(),
            config.clone(),
        ));
        let phone = Arc::new(PhoneNotifier::new(
            records.clone(),
            ports.telephony,
            conversations.clone(),
            config,
            log.clone(),
        ));
        let desktop = DesktopVoice::new(ports.audio, conversations.clone());
        Arc::new(Self {
            records,
            runtime: ports.runtime,
            diagnostics: ports.diagnostics,
            events: ports.events,
            detector,
            guard,
            executor,
            conversations,
            phone,
            desktop,
            infra: Mutex::new(InfraSummary::default()),
            monitor: Mutex::new(MonitorStatus::default()),
            events_seen: AtomicU64::new(0),
            started: AtomicBool::new(false),
            config_warnings,
            config: kept_config,
            log,
        })
    }

    /// The gateway the telephony adapter's server calls into.
    pub fn phone_gateway(&self) -> Arc<PhoneNotifier> {
        self.phone.clone()
    }

    /// Starts monitoring (once): recovers state left by a previous run,
    /// follows Docker events, sweeps periodically, schedules call retries.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        self.recover_after_restart();
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("kiri-voiceops-events".into())
            .spawn(move || me.follow_events());
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("kiri-voiceops-sweep".into())
            .spawn(move || {
                loop {
                    me.sweep();
                    me.phone.tick();
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
    }

    /// Kiri was shut down during an incident: pending approvals are void,
    /// and an action that was executing is not repeated: the container's
    /// actual state is inspected and recorded.
    fn recover_after_restart(&self) {
        let now = self.records.now();
        let cancelled = self.guard.expire_stale(now);
        if cancelled > 0 {
            self.records.audit(
                AuditKind::ApprovalDecided,
                Correlation::default(),
                format!("{cancelled} approval(s) from before the restart cancelled"),
            );
        }
        for incident in self
            .records
            .incidents()
            .into_iter()
            .filter(Incident::is_open)
        {
            let mut detector = lock(&self.detector);
            detector.opened(&incident.container_id, incident.id.clone());
            drop(detector);
            if matches!(
                incident.stage,
                IncidentStage::Executing | IncidentStage::Verifying
            ) {
                let state = self.executor.current_state(&incident.container_id);
                self.records.update_incident(&incident.id, |i| {
                    let _ = i.advance(
                        IncidentStage::RecoveryFailed,
                        now,
                        format!("Kiri restarted while the action ran; not repeated. Container now: {state}"),
                    );
                    i.recovery = kai_domain::voiceops::RecoveryStatus::Failed(format!("interrupted by restart; now {state}"));
                });
            } else {
                self.records.update_incident(&incident.id, |i| {
                    i.add_evidence("Kiri restarted during this incident; state re-checked".into());
                });
            }
        }
    }

    fn follow_events(self: Arc<Self>) {
        loop {
            lock(&self.monitor).following_events = true;
            let me = self.clone();
            let result = self.events.follow(&mut |event| {
                if let EngineEvent::ContainerChanged { id, action } = event {
                    me.on_container_event(id, action);
                }
                ControlFlow::Continue(())
            });
            let mut m = lock(&self.monitor);
            m.following_events = false;
            let why = match result {
                Ok(()) => "event stream ended".to_owned(),
                Err(e) => e.to_string(),
            };
            if m.last_error.as_deref() != Some(why.as_str()) {
                self.records.audit(
                    AuditKind::EngineUnavailable,
                    Correlation::default(),
                    why.clone(),
                );
            }
            m.last_error = Some(why);
            drop(m);
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    fn on_container_event(self: &Arc<Self>, id: ContainerId, action: String) {
        let now = self.records.now();
        let n = self.events_seen.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut m = lock(&self.monitor);
            m.events_seen = n;
            m.last_event_at = Some(now);
            m.last_error = None;
        }
        let Some(signal) = signal_for(&action) else {
            // Still recorded for get_docker_events (start, restart, health…).
            if matches!(
                action.as_str(),
                "start" | "restart" | "create" | "destroy" | "pause" | "unpause"
            ) || action.starts_with("health_status")
            {
                let name = self
                    .runtime
                    .container(&id)
                    .ok()
                    .flatten()
                    .map_or_else(|| id.short().to_owned(), |c| c.name);
                self.records.observe_event(ObservedEvent {
                    at: now,
                    container_id: id,
                    container_name: name,
                    action,
                });
            }
            return;
        };
        // Facts for the detector come from a fresh inspection, not the event.
        let inspection = self.diagnostics.inspection(&id).ok();
        let name = inspection
            .as_ref()
            .map_or_else(|| id.short().to_owned(), |i| i.container_name.clone());
        self.records.observe_event(ObservedEvent {
            at: now,
            container_id: id.clone(),
            container_name: name.clone(),
            action: action.clone(),
        });
        let signal = match signal {
            Signal::Died { oom, .. } => Signal::Died {
                exit_code: inspection.as_ref().and_then(|i| i.exit_code),
                oom: oom || inspection.as_ref().is_some_and(|i| i.oom_killed),
            },
            Signal::Unhealthy { .. } => Signal::Unhealthy {
                output: inspection
                    .as_ref()
                    .and_then(|i| i.last_health_output.clone()),
            },
            s => s,
        };
        let observation = Observation {
            container_id: id.clone(),
            container_name: name,
            image: inspection
                .as_ref()
                .map(|i| i.image.clone())
                .unwrap_or_default(),
            signal,
            at: now,
            restart_count: inspection.as_ref().map_or(0, |i| i.restart_count),
        };
        let decision = lock(&self.detector).observe(observation);
        self.apply(
            decision,
            &id,
            inspection.as_ref().and_then(|i| i.finished_at),
            inspection.as_ref().map_or(0, |i| i.restart_count),
        );
    }

    fn apply(
        self: &Arc<Self>,
        decision: Decision,
        container: &ContainerId,
        failed_at: Option<SystemTime>,
        restarts: u32,
    ) {
        let now = self.records.now();
        match decision {
            Decision::Ignore(_) => {}
            Decision::Open {
                severity,
                description,
                evidence,
            } => {
                let name = self
                    .runtime
                    .container(container)
                    .ok()
                    .flatten()
                    .map_or_else(|| container.short().to_owned(), |c| c.name);
                let id = self.records.new_incident_id();
                let mut incident = Incident::open(
                    id.clone(),
                    container.clone(),
                    name,
                    severity,
                    description.clone(),
                    evidence,
                    now,
                );
                incident.failed_at = failed_at;
                incident.restart_count = restarts;
                if let Some(f) = failed_at
                    && let Ok(d) = now.duration_since(f)
                {
                    incident.measure("detection", d);
                }
                self.records.insert_incident(incident);
                lock(&self.detector).opened(container, id.clone());
                self.records.audit(
                    AuditKind::IncidentOpened,
                    Correlation {
                        incident_id: Some(id.clone()),
                        ..Correlation::default()
                    },
                    format!("[{}] {description}", severity.label()),
                );
                let me = self.clone();
                let _ = std::thread::Builder::new()
                    .name("kiri-investigate".into())
                    .spawn(move || {
                        me.investigate(&id);
                        me.phone.consider(&id, false);
                    });
            }
            Decision::Update {
                incident_id,
                evidence,
                escalate_to,
                description,
            } => {
                let updated = self.records.update_incident(&incident_id, |i| {
                    for e in evidence {
                        i.add_evidence(e);
                    }
                    i.restart_count = i.restart_count.max(restarts);
                    let escalated = escalate_to.is_some_and(|s| i.escalate(s));
                    if escalated && let Some(d) = description {
                        i.description = d;
                    }
                    escalated
                });
                if let Some((incident, true)) = updated {
                    self.records.audit(
                        AuditKind::IncidentUpdated,
                        Correlation {
                            incident_id: Some(incident_id.clone()),
                            ..Correlation::default()
                        },
                        format!(
                            "escalated to {}: {}",
                            incident.severity.label(),
                            incident.description
                        ),
                    );
                    let me = self.clone();
                    let _ = std::thread::Builder::new()
                        .name("kiri-investigate".into())
                        .spawn(move || {
                            me.investigate(&incident_id);
                            me.phone.consider(&incident_id, false);
                        });
                }
            }
        }
    }

    /// Runs (or re-runs) the investigation of an incident on real Docker data.
    pub fn investigate(&self, id: &IncidentId) {
        let Some(incident) = self.records.incident(id) else {
            return;
        };
        let started = self.records.now();
        self.records.update_incident(id, |i| {
            let _ = i.advance(
                IncidentStage::Investigating,
                started,
                "inspecting container, logs, stats and events",
            );
        });
        let container = &incident.container_id;
        let inspection = match self.diagnostics.inspection(container) {
            Ok(i) => i,
            Err(e) => {
                self.records.update_incident(id, |i| {
                    i.add_evidence(format!("could not inspect the container: {e}"))
                });
                return;
            }
        };
        let logs = self
            .diagnostics
            .logs(
                container,
                LogQuery {
                    tail: 80,
                    since: Some(started - Duration::from_secs(15 * 60)),
                },
            )
            .map(|l| l.log_lines)
            .unwrap_or_default();
        let stats = if inspection.running {
            self.diagnostics.stats(container).ok()
        } else {
            None
        };
        let others = self.runtime.list_containers(true).unwrap_or_default();
        let events: Vec<ObservedEvent> = self
            .records
            .events_since(started - Duration::from_secs(15 * 60), 100)
            .into_iter()
            .filter(|e| &e.container_id == container)
            .collect();
        let now = self.records.now();
        let investigation = analyze(Gathered {
            inspection: &inspection,
            logs: &logs,
            stats: stats.as_ref(),
            others: &others,
            events: &events,
            started,
            now,
        });
        let summary = investigation.summary.clone();
        let ms = investigation.duration_ms;
        self.records.update_incident(id, |i| {
            i.restart_count = i.restart_count.max(inspection.restart_count);
            i.investigation = Some(investigation);
            i.measure("investigation", Duration::from_millis(ms));
            let _ = i.advance(IncidentStage::Investigated, now, summary.clone());
        });
        self.records.audit(
            AuditKind::Investigation,
            Correlation {
                incident_id: Some(id.clone()),
                ..Correlation::default()
            },
            format!("{summary} ({ms} ms)"),
        );
    }

    /// Every few seconds: container counts for the dashboard, and auto-
    /// resolution of WARNING incidents whose container is healthy again.
    fn sweep(&self) {
        let now = self.records.now();
        let summary = match self.runtime.list_containers(true) {
            Ok(list) => InfraSummary {
                engine_reachable: true,
                engine_note: String::new(),
                total: list.len(),
                running: list
                    .iter()
                    .filter(|c| c.state == ContainerState::Running)
                    .count(),
                unhealthy: list
                    .iter()
                    .filter(|c| c.status.contains("(unhealthy)"))
                    .map(|c| c.name.clone())
                    .collect(),
                restarting: list
                    .iter()
                    .filter(|c| c.state == ContainerState::Restarting)
                    .map(|c| c.name.clone())
                    .collect(),
                checked_at: Some(now),
            },
            Err(e) => InfraSummary {
                engine_reachable: false,
                engine_note: e.to_string(),
                checked_at: Some(now),
                ..InfraSummary::default()
            },
        };
        let healthy: Vec<String> = if summary.engine_reachable {
            self.runtime
                .list_containers(true)
                .unwrap_or_default()
                .into_iter()
                .filter(|c| {
                    c.state == ContainerState::Running
                        && !c.status.contains("unhealthy")
                        && !c.status.contains("starting")
                })
                .map(|c| c.id.as_str().to_owned())
                .collect()
        } else {
            Vec::new()
        };
        *lock(&self.infra) = summary;
        for i in self
            .records
            .incidents()
            .into_iter()
            .filter(Incident::is_open)
        {
            let quiet = self
                .records
                .events_since(now - Duration::from_secs(120), 50)
                .iter()
                .all(|e| e.container_id != i.container_id || e.action != "die");
            let untouched = matches!(
                i.stage,
                IncidentStage::Detected
                    | IncidentStage::Investigating
                    | IncidentStage::Investigated
            );
            let old_enough =
                now.duration_since(i.detected_at).unwrap_or_default() > Duration::from_secs(120);
            if i.severity == Severity::Warning
                && untouched
                && old_enough
                && quiet
                && healthy.iter().any(|h| h == i.container_id.as_str())
                && !matches!(
                    i.notification,
                    NotificationState::Calling { .. } | NotificationState::Answered
                )
            {
                self.close(
                    &i.id,
                    IncidentStage::Resolved,
                    "container healthy again on its own",
                );
            }
        }
    }

    fn close(&self, id: &IncidentId, stage: IncidentStage, note: &str) {
        let now = self.records.now();
        if let Some((i, Ok(()))) = self
            .records
            .update_incident(id, |i| i.advance(stage, now, note))
        {
            lock(&self.detector).closed(&i.container_id, now);
            self.phone.incident_closed(id);
            self.records.audit(
                AuditKind::IncidentUpdated,
                Correlation {
                    incident_id: Some(id.clone()),
                    ..Correlation::default()
                },
                format!("{}: {note}", stage.label()),
            );
        }
    }

    // ── Commands for the desktop ─────────────────────────────────────

    pub fn snapshot(&self) -> VoiceOpsSnapshot {
        let desktop_conversation = self
            .desktop
            .conversation()
            .and_then(|id| self.conversations.view(&id));
        let phone_conversation = self
            .conversations
            .active()
            .into_iter()
            .find(|c| c.channel == kai_domain::voiceops::Channel::Phone);
        VoiceOpsSnapshot {
            now: self.records.now(),
            infra: lock(&self.infra).clone(),
            monitor: lock(&self.monitor).clone(),
            incidents: self.records.incidents(),
            calls: self.records.calls(),
            approvals: self.records.approvals().into_iter().take(30).collect(),
            restrictions: self.records.active_restrictions(),
            audit: self.records.recent_audit(80),
            model: self.conversations.model_description(),
            desktop_audio_available: self.desktop.audio_available(),
            desktop_conversation,
            desktop_error: self.desktop.last_error(),
            levels: self.desktop.levels(),
            phone_conversation,
            calls_configured: self.phone.is_configured(),
            calls_enabled: self.phone.enabled(),
            owner_phone_masked: self.phone.owner_masked(),
            telephony: self.phone.describe(),
            config_warnings: self.config_warnings.clone(),
            cost_rates: self.config.cost_rates.clone(),
            access_policy: self.access_policy(),
        }
    }

    /// The incident's measured usage and estimated cost.
    pub fn cost_estimate(
        &self,
        incident: &kai_domain::voiceops::Incident,
    ) -> kai_domain::voiceops::CostEstimate {
        kai_domain::voiceops::CostEstimate::new(incident.usage, &self.config.cost_rates)
    }

    /// "phone: operator · desktop: owner · restart/start: operator · stop: owner (+ PIN by phone)"
    pub fn access_policy(&self) -> String {
        let c = &self.config;
        format!(
            "phone: {} · desktop: {} · restart: {} · start: {} · stop: {} ({})",
            c.phone_role,
            c.desktop_role,
            c.restart_role,
            c.start_role,
            c.stop_role,
            if c.owner_pin.is_some() {
                "owner PIN on the keypad by phone"
            } else {
                "desktop only: no owner PIN set"
            }
        )
    }

    /// Starts desktop voice about the newest open incident (blocking: call
    /// from a background thread).
    pub fn start_desktop_voice(&self) -> Result<ConversationId, String> {
        let incident = self
            .records
            .incidents()
            .into_iter()
            .find(Incident::is_open)
            .map(|i| i.id);
        self.desktop.start(incident)
    }

    /// Opens a voice conversation for a remote client, such as the web
    /// dashboard's browser microphone: the same agent, tools, guard and
    /// audit as desktop voice (desktop channel and role), about the newest
    /// open incident. The client streams its audio at `sample_rate` into
    /// the link and plays the agent's audio from it. Blocking.
    pub fn open_remote_voice(
        &self,
        sample_rate: u32,
    ) -> Result<kai_domain::voiceops::ConversationLink, String> {
        let incident = self
            .records
            .incidents()
            .into_iter()
            .find(Incident::is_open)
            .map(|i| i.id);
        self.conversations.start(
            kai_domain::voiceops::Channel::Desktop,
            incident,
            None,
            sample_rate,
        )
    }

    pub fn stop_desktop_voice(&self) {
        self.desktop.stop();
    }

    pub fn decide_from_desktop(&self, approval: &ApprovalId, approve: bool) -> Result<(), String> {
        self.conversations.approve_from_desktop(approval, approve)
    }

    pub fn set_calls_enabled(&self, on: bool) {
        self.phone.set_enabled(on);
    }

    pub fn test_call(&self) -> Result<CallId, String> {
        self.phone.test_call()
    }

    pub fn call_now(&self, incident: &IncidentId) -> Result<CallId, String> {
        self.phone.call_now(incident)
    }

    pub fn hang_up(&self, call: &CallId) {
        self.phone.hang_up(call);
    }

    pub fn dismiss(&self, incident: &IncidentId) {
        self.close(
            incident,
            IncidentStage::Dismissed,
            "dismissed by the owner on the desktop",
        );
    }

    /// Lifting a restriction is deliberate and local: desktop only.
    pub fn lift_restriction(&self, id: &RestrictionId) {
        self.records.update_restriction(id, |r| r.active = false);
        self.records.audit(
            AuditKind::RestrictionAdded,
            Correlation::default(),
            format!("restriction {id} lifted from the desktop"),
        );
    }

    /// A restriction set from the desktop (global).
    pub fn add_restriction(&self, kind: RestrictionKind) {
        let who = Requester {
            conversation: self.records.new_conversation_id(),
            channel: kai_domain::voiceops::Channel::Desktop,
            incident: None,
            role: self.config.desktop_role,
        };
        self.guard.add_restriction(&who, kind);
    }

    pub fn log(&self, line: String) {
        (self.log)(line);
    }
}

impl std::fmt::Debug for VoiceOpsPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceOpsPorts").finish_non_exhaustive()
    }
}
