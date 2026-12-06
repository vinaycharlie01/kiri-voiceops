//! PhoneNotification and CallSession services.
//!
//! Decides whether an incident warrants calling the owner (policy,
//! severity, cooldown, attempts), places the call through the
//! [`Telephony`] port, follows provider status callbacks, retries
//! unanswered calls a bounded number of times, and starts the shared
//! conversation when the call's audio connects. The owner is only ever
//! marked as notified on provider confirmation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use kai_domain::ContainerId;
use kai_domain::voiceops::{
    AuditKind, CallId, CallRecord, CallStatus, Channel, ConversationLink, Correlation, Incident,
    IncidentId, IncidentStage, NotificationState, PhoneCallGateway, ProviderCallUpdate, Severity,
    Telephony,
};

use super::config::VoiceOpsConfig;
use super::conversation::Conversations;
use super::records::Records;

/// Pure policy: may an incident trigger a call now?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallDecision {
    Call { attempt: u32 },
    Skip(String),
}

/// What the policy needs to know about history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallHistory {
    /// Attempts already made for this incident.
    pub attempts: u32,
    /// Whether one of them was answered.
    pub answered: bool,
    /// Another call is ringing or connected right now.
    pub call_active: bool,
    /// The last call about this container (any incident).
    pub last_call_for_container: Option<SystemTime>,
}

pub fn call_policy(
    config: &VoiceOpsConfig,
    calls_enabled: bool,
    telephony_ready: bool,
    severity: Severity,
    history: &CallHistory,
    now: SystemTime,
    is_retry: bool,
) -> CallDecision {
    if !calls_enabled {
        return CallDecision::Skip("phone calls are disabled".into());
    }
    if !telephony_ready {
        return CallDecision::Skip("telephony is not configured".into());
    }
    if config.owner_phone.is_none() {
        return CallDecision::Skip("no owner phone number configured".into());
    }
    if severity < config.call_min_severity {
        return CallDecision::Skip(format!(
            "{} is below the calling threshold",
            severity.label()
        ));
    }
    if history.answered {
        return CallDecision::Skip("the owner already answered a call about this incident".into());
    }
    if history.call_active {
        return CallDecision::Skip("a call is already in progress".into());
    }
    if history.attempts >= config.max_call_attempts {
        return CallDecision::Skip(format!(
            "all {} call attempts used",
            config.max_call_attempts
        ));
    }
    if !is_retry
        && let Some(last) = history.last_call_for_container {
            let since = now.duration_since(last).unwrap_or_default();
            if since < config.call_cooldown {
                return CallDecision::Skip(format!(
                    "call cooldown ({} s left)",
                    (config.call_cooldown - since).as_secs()
                ));
            }
        }
    CallDecision::Call {
        attempt: history.attempts + 1,
    }
}

pub struct PhoneNotifier {
    records: Arc<Records>,
    telephony: Option<Arc<dyn Telephony>>,
    conversations: Arc<Conversations>,
    config: VoiceOpsConfig,
    enabled: AtomicBool,
    retries: Mutex<Vec<(IncidentId, SystemTime)>>,
    last_call_for_container: Mutex<HashMap<ContainerId, SystemTime>>,
    log: Arc<dyn Fn(String) + Send + Sync>,
}

impl std::fmt::Debug for PhoneNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneNotifier").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl PhoneNotifier {
    pub fn new(
        records: Arc<Records>,
        telephony: Option<Arc<dyn Telephony>>,
        conversations: Arc<Conversations>,
        config: VoiceOpsConfig,
        log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let enabled = AtomicBool::new(config.calls_enabled);
        Self {
            records,
            telephony,
            conversations,
            config,
            enabled,
            retries: Mutex::new(Vec::new()),
            last_call_for_container: Mutex::new(HashMap::new()),
            log,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.telephony.is_some() && self.config.owner_phone.is_some()
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        self.records.audit(
            AuditKind::CallStatus,
            Correlation::default(),
            format!("phone calls {}", if on { "enabled" } else { "disabled" }),
        );
    }

    pub fn describe(&self) -> String {
        self.telephony
            .as_ref()
            .map_or_else(|| "not configured".into(), |t| t.describe())
    }

    pub fn owner_masked(&self) -> Option<String> {
        self.config.owner_phone.as_ref().map(|p| p.masked())
    }

    pub fn active_call(&self) -> Option<CallRecord> {
        self.records
            .calls()
            .into_iter()
            .find(|c| !c.status.is_final())
    }

    fn history(&self, incident: &Incident) -> CallHistory {
        let calls = self.records.calls();
        let mine: Vec<&CallRecord> = calls
            .iter()
            .filter(|c| c.incident_id.as_ref() == Some(&incident.id))
            .collect();
        CallHistory {
            attempts: mine.len() as u32,
            answered: mine.iter().any(|c| c.answered_at.is_some()),
            call_active: calls.iter().any(|c| !c.status.is_final()),
            last_call_for_container: lock(&self.last_call_for_container)
                .get(&incident.container_id)
                .copied(),
        }
    }

    /// An incident opened or escalated: call if policy says so.
    pub fn consider(&self, incident_id: &IncidentId, is_retry: bool) {
        let Some(incident) = self.records.incident(incident_id) else {
            return;
        };
        if !incident.is_open() {
            return;
        }
        let now = self.records.now();
        let decision = call_policy(
            &self.config,
            self.enabled(),
            self.telephony.is_some(),
            incident.severity,
            &self.history(&incident),
            now,
            is_retry,
        );
        let correlation = Correlation {
            incident_id: Some(incident.id.clone()),
            ..Correlation::default()
        };
        match decision {
            CallDecision::Skip(why) => {
                let below = incident.severity < self.config.call_min_severity;
                self.records.update_incident(&incident.id, |i| {
                    if matches!(
                        i.notification,
                        NotificationState::NotRequired | NotificationState::Suppressed(_)
                    ) {
                        i.notification = if below {
                            NotificationState::NotRequired
                        } else {
                            NotificationState::Suppressed(why.clone())
                        };
                    }
                });
                if !below {
                    self.records
                        .audit(AuditKind::CallSuppressed, correlation, why);
                }
            }
            CallDecision::Call { attempt } => {
                self.place(Some(&incident), attempt);
            }
        }
    }

    /// A test call from the desktop (no incident): same path, real call.
    pub fn test_call(&self) -> Result<CallId, String> {
        if self.telephony.is_none() {
            return Err("telephony is not configured".into());
        }
        if self.config.owner_phone.is_none() {
            return Err("KIRI_OWNER_PHONE_NUMBER is not set".into());
        }
        if self.active_call().is_some() {
            return Err("a call is already in progress".into());
        }
        Ok(self.place(None, 1))
    }

    /// Calls now about an incident, regardless of cooldown (desktop button).
    pub fn call_now(&self, incident_id: &IncidentId) -> Result<CallId, String> {
        let incident = self
            .records
            .incident(incident_id)
            .ok_or("no such incident")?;
        if self.active_call().is_some() {
            return Err("a call is already in progress".into());
        }
        if !self.is_configured() {
            return Err("telephony or the owner's number is not configured".into());
        }
        let attempt = self.history(&incident).attempts + 1;
        Ok(self.place(Some(&incident), attempt))
    }

    fn place(&self, incident: Option<&Incident>, attempt: u32) -> CallId {
        let id = self.records.new_call_id();
        let now = self.records.now();
        let to = self.config.owner_phone.clone().expect("checked by policy");
        let mut record = CallRecord {
            id: id.clone(),
            incident_id: incident.map(|i| i.id.clone()),
            attempt,
            to_masked: to.masked(),
            provider_call_id: None,
            status: CallStatus::Requested,
            requested_at: now,
            placed_at: None,
            answered_at: None,
            stream_started_at: None,
            first_response_at: None,
            ended_at: None,
            failure: None,
        };
        self.records.insert_call(record.clone());
        let correlation = Correlation {
            incident_id: record.incident_id.clone(),
            call_id: Some(id.clone()),
            ..Correlation::default()
        };
        self.records.audit(
            AuditKind::CallRequested,
            correlation.clone(),
            format!("attempt {attempt} to {}", record.to_masked),
        );
        if let Some(i) = incident {
            lock(&self.last_call_for_container).insert(i.container_id.clone(), now);
            self.records.update_incident(&i.id, |inc| {
                inc.notification = NotificationState::Calling { attempt };
                inc.call_ids.push(id.clone());
            });
        }
        let telephony = self.telephony.clone().expect("checked by policy");
        let placed = telephony.place_call(
            &id,
            &to,
            self.config.ring_timeout_secs,
            self.config.max_call_secs,
        );
        let placed_at = self.records.now();
        match placed {
            Ok(p) => {
                record.provider_call_id = Some(p.provider_call_id.clone());
                self.records.update_call(&id, |c| {
                    c.provider_call_id = Some(p.provider_call_id.clone());
                    c.status = p.status.clone();
                    c.placed_at = Some(placed_at);
                });
                self.records.audit(
                    AuditKind::CallStatus,
                    correlation,
                    format!("provider accepted the call ({})", p.status.label()),
                );
                if let Some(i) = incident {
                    self.records.update_incident(&i.id, |inc| {
                        if let Ok(d) = placed_at.duration_since(inc.detected_at) {
                            inc.measure("call_initiation", d);
                        }
                    });
                }
            }
            Err(e) => {
                let why = e.to_string();
                (self.log)(format!("call {id} failed: {why}"));
                self.records.update_call(&id, |c| {
                    c.status = CallStatus::Failed(why.clone());
                    c.failure = Some(why.clone());
                    c.ended_at = Some(placed_at);
                });
                self.records
                    .audit(AuditKind::CallFailed, correlation, why.clone());
                if let Some(i) = incident {
                    self.after_unreached(&i.id, attempt, why);
                }
            }
        }
        id
    }

    fn after_unreached(&self, incident: &IncidentId, attempt: u32, why: String) {
        if attempt < self.config.max_call_attempts {
            let due = self.records.now() + self.config.call_retry_delay;
            lock(&self.retries).push((incident.clone(), due));
            self.records.update_incident(incident, |i| {
                i.notification = NotificationState::Pending;
                i.add_evidence(format!(
                    "call attempt {attempt} not answered ({why}); retrying"
                ));
            });
        } else {
            self.records.update_incident(incident, |i| {
                i.notification = NotificationState::Failed(format!("{attempt} attempt(s): {why}"));
            });
        }
    }

    /// Called periodically: places retries that are due.
    pub fn tick(&self) {
        let now = self.records.now();
        let due: Vec<IncidentId> = {
            let mut r = lock(&self.retries);
            let (due, later): (Vec<_>, Vec<_>) = r.drain(..).partition(|(_, at)| *at <= now);
            *r = later;
            due.into_iter().map(|(i, _)| i).collect()
        };
        for incident in due {
            self.consider(&incident, true);
        }
    }

    /// The incident closed: stop retrying, and hang up a call still ringing.
    pub fn incident_closed(&self, incident: &IncidentId) {
        lock(&self.retries).retain(|(i, _)| i != incident);
        for c in self.records.calls() {
            if c.incident_id.as_ref() == Some(incident)
                && !c.status.is_final()
                && c.answered_at.is_none()
            {
                self.hang_up(&c.id);
            }
        }
    }

    pub fn hang_up(&self, call: &CallId) {
        let Some(c) = self.records.call(call) else {
            return;
        };
        if let (Some(t), Some(sid)) = (&self.telephony, &c.provider_call_id)
            && let Err(e) = t.hang_up(sid) {
                (self.log)(format!("hang up {call}: {e}"));
            }
    }
}

impl PhoneCallGateway for PhoneNotifier {
    fn call_status(&self, call_id: &CallId, update: ProviderCallUpdate) {
        let Some(before) = self.records.call(call_id) else {
            (self.log)(format!("status for an unknown call {call_id}"));
            return;
        };
        if before
            .provider_call_id
            .as_deref()
            .is_some_and(|p| p != update.provider_call_id)
        {
            self.records.audit(
                AuditKind::SecurityRejected,
                Correlation {
                    call_id: Some(call_id.clone()),
                    ..Correlation::default()
                },
                "status callback with a mismatched provider call id",
            );
            return;
        }
        if before.status.is_final() {
            return;
        }
        let status = update.status.clone();
        let (after, _) = self
            .records
            .update_call(call_id, |c| {
                c.provider_call_id
                    .get_or_insert(update.provider_call_id.clone());
                c.status = status.clone();
                if status == CallStatus::InProgress && c.answered_at.is_none() {
                    c.answered_at = Some(update.at);
                }
                if status.is_final() {
                    c.ended_at = Some(update.at);
                    if status.is_unreached() {
                        c.failure = Some(status.label());
                    }
                }
            })
            .expect("exists");
        let correlation = Correlation {
            incident_id: after.incident_id.clone(),
            call_id: Some(call_id.clone()),
            ..Correlation::default()
        };
        self.records
            .audit(AuditKind::CallStatus, correlation, status.label());
        let Some(incident) = after.incident_id.clone() else {
            return;
        };
        if status == CallStatus::InProgress {
            self.mark_answered(&after, &incident, update.at);
        }
        if status.is_unreached() || (status == CallStatus::Canceled && after.answered_at.is_none())
        {
            self.after_unreached(&incident, after.attempt, status.label());
        }
    }

    fn open_conversation(&self, call_id: &CallId) -> Result<ConversationLink, String> {
        let call = self.records.call(call_id).ok_or("unknown call")?;
        if call.status.is_final() {
            return Err(format!("call is already {}", call.status.label()));
        }
        if call.stream_started_at.is_some() {
            self.records.audit(
                AuditKind::SecurityRejected,
                Correlation {
                    call_id: Some(call_id.clone()),
                    ..Correlation::default()
                },
                "second media stream for one call refused",
            );
            return Err("this call already has a conversation".into());
        }
        let now = self.records.now();
        let (call, _) = self
            .records
            .update_call(call_id, |c| {
                c.stream_started_at = Some(now);
                if c.answered_at.is_none() {
                    // Audio flowing is the provider's own proof of answer.
                    c.answered_at = Some(now);
                    c.status = CallStatus::InProgress;
                }
            })
            .expect("exists");
        if let Some(incident) = &call.incident_id {
            self.mark_answered(&call, incident, now);
        }
        // Telephony audio: μ-law 8 kHz decoded to PCM at 8 kHz by the adapter.
        self.conversations.start(
            Channel::Phone,
            call.incident_id.clone(),
            Some(call_id.clone()),
            8000,
        )
    }
}

impl PhoneNotifier {
    fn mark_answered(&self, call: &CallRecord, incident: &IncidentId, at: SystemTime) {
        lock(&self.retries).retain(|(i, _)| i != incident);
        let placed = call.placed_at;
        self.records.update_incident(incident, |i| {
            if i.notification != NotificationState::Answered {
                i.notification = NotificationState::Answered;
                let _ = i.advance(
                    IncidentStage::OwnerNotified,
                    at,
                    format!("owner answered call {}", call.id),
                );
                if let Some(p) = placed {
                    i.measure(
                        "call_connection",
                        at.duration_since(p).unwrap_or(Duration::ZERO),
                    );
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_domain::voiceops::PhoneNumber;

    fn config() -> VoiceOpsConfig {
        VoiceOpsConfig {
            owner_phone: Some(PhoneNumber::parse("+15550000000").unwrap()),
            calls_enabled: true,
            max_call_attempts: 2,
            call_cooldown: Duration::from_secs(300),
            ..VoiceOpsConfig::default()
        }
    }

    fn t(s: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(10_000 + s)
    }

    #[test]
    fn critical_incidents_call_and_warnings_do_not() {
        let h = CallHistory::default();
        assert_eq!(
            call_policy(&config(), true, true, Severity::Critical, &h, t(0), false),
            CallDecision::Call { attempt: 1 }
        );
        assert!(matches!(
            call_policy(&config(), true, true, Severity::Warning, &h, t(0), false),
            CallDecision::Skip(_)
        ));
    }

    #[test]
    fn disabled_unconfigured_or_numberless_never_call() {
        let h = CallHistory::default();
        assert!(matches!(
            call_policy(&config(), false, true, Severity::Critical, &h, t(0), false),
            CallDecision::Skip(_)
        ));
        assert!(matches!(
            call_policy(&config(), true, false, Severity::Critical, &h, t(0), false),
            CallDecision::Skip(_)
        ));
        let no_number = VoiceOpsConfig {
            owner_phone: None,
            ..config()
        };
        assert!(matches!(
            call_policy(&no_number, true, true, Severity::Critical, &h, t(0), false),
            CallDecision::Skip(_)
        ));
    }

    #[test]
    fn retries_are_bounded_and_stop_once_answered() {
        let used = CallHistory {
            attempts: 2,
            ..CallHistory::default()
        };
        assert_eq!(
            call_policy(&config(), true, true, Severity::Critical, &used, t(0), true),
            CallDecision::Skip("all 2 call attempts used".into())
        );
        let one = CallHistory {
            attempts: 1,
            last_call_for_container: Some(t(0)),
            ..CallHistory::default()
        };
        assert_eq!(
            call_policy(&config(), true, true, Severity::Critical, &one, t(60), true),
            CallDecision::Call { attempt: 2 },
            "a retry is not blocked by the cooldown its own first attempt started"
        );
        let answered = CallHistory {
            attempts: 1,
            answered: true,
            ..CallHistory::default()
        };
        assert!(matches!(
            call_policy(
                &config(),
                true,
                true,
                Severity::Critical,
                &answered,
                t(0),
                true
            ),
            CallDecision::Skip(_)
        ));
    }

    #[test]
    fn cooldown_suppresses_a_new_incident_call_for_the_same_container() {
        let h = CallHistory {
            last_call_for_container: Some(t(0)),
            ..CallHistory::default()
        };
        let CallDecision::Skip(why) =
            call_policy(&config(), true, true, Severity::Critical, &h, t(100), false)
        else {
            panic!()
        };
        assert!(why.contains("cooldown"));
        assert_eq!(
            call_policy(&config(), true, true, Severity::Critical, &h, t(400), false),
            CallDecision::Call { attempt: 1 }
        );
    }

    #[test]
    fn only_one_call_at_a_time() {
        let h = CallHistory {
            call_active: true,
            ..CallHistory::default()
        };
        assert!(matches!(
            call_policy(&config(), true, true, Severity::Critical, &h, t(0), false),
            CallDecision::Skip(_)
        ));
    }
}
