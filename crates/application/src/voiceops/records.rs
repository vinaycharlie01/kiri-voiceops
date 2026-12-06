//! The in-memory record of incidents, calls, approvals, restrictions and the
//! audit trail, written through to the [`VoiceOpsStore`] port on every
//! change so history survives a restart. One lock; never held across I/O
//! other than the store write.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use kai_domain::voiceops::{
    ApprovalId, ApprovalRequest, AuditEvent, AuditKind, CallId, CallRecord, ConversationId,
    Correlation, Incident, IncidentId, Restriction, RestrictionId, VoiceOpsStore,
};
use kai_domain::{Clock, ContainerId};

const MAX_INCIDENTS: usize = 200;
const MAX_CALLS: usize = 200;
const MAX_APPROVALS: usize = 200;
const MAX_AUDIT: usize = 500;
const MAX_ENGINE_EVENTS: usize = 300;

/// A Docker event as the monitor saw it, for `get_docker_events`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedEvent {
    pub at: SystemTime,
    pub container_id: ContainerId,
    pub container_name: String,
    pub action: String,
}

#[derive(Default)]
struct Inner {
    incidents: Vec<Incident>,
    calls: Vec<CallRecord>,
    approvals: Vec<ApprovalRequest>,
    restrictions: Vec<Restriction>,
    audit: VecDeque<AuditEvent>,
    events: VecDeque<ObservedEvent>,
}

fn push_bounded<T>(v: &mut Vec<T>, item: T, max: usize) {
    if v.len() >= max {
        v.remove(0);
    }
    v.push(item);
}

pub struct Records {
    inner: Mutex<Inner>,
    store: Arc<dyn VoiceOpsStore>,
    clock: Arc<dyn Clock>,
    counter: AtomicU64,
    /// Where storage failures are reported (the app log); never fatal.
    on_store_error: Box<dyn Fn(String) + Send + Sync>,
}

impl std::fmt::Debug for Records {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Records").finish_non_exhaustive()
    }
}

impl Records {
    /// Loads history from the store (oldest first in memory).
    pub fn load(
        store: Arc<dyn VoiceOpsStore>,
        clock: Arc<dyn Clock>,
        on_store_error: Box<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let mut inner = Inner::default();
        let mut errors = Vec::new();
        match store.incidents(MAX_INCIDENTS) {
            Ok(mut v) => {
                v.reverse();
                inner.incidents = v;
            }
            Err(e) => errors.push(e.to_string()),
        }
        match store.calls(MAX_CALLS) {
            Ok(mut v) => {
                v.reverse();
                inner.calls = v;
            }
            Err(e) => errors.push(e.to_string()),
        }
        match store.approvals(MAX_APPROVALS) {
            Ok(mut v) => {
                v.reverse();
                inner.approvals = v;
            }
            Err(e) => errors.push(e.to_string()),
        }
        match store.restrictions() {
            Ok(v) => inner.restrictions = v,
            Err(e) => errors.push(e.to_string()),
        }
        match store.audit(MAX_AUDIT) {
            Ok(v) => inner.audit = v.into_iter().rev().collect(),
            Err(e) => errors.push(e.to_string()),
        }
        for e in errors {
            on_store_error(e);
        }
        Self {
            inner: Mutex::new(inner),
            store,
            clock,
            counter: AtomicU64::new(1),
            on_store_error,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn now(&self) -> SystemTime {
        self.clock.now()
    }

    fn report(&self, r: Result<(), kai_domain::voiceops::StoreError>) {
        if let Err(e) = r {
            (self.on_store_error)(e.to_string());
        }
    }

    /// `prefix-<unix ms>-<n>`: unique within and across runs.
    fn next_id(&self, prefix: &str) -> String {
        let ms = self
            .now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{ms}-{n}")
    }

    pub fn new_incident_id(&self) -> IncidentId {
        IncidentId::new(self.next_id("inc")).expect("generated ids are valid")
    }
    pub fn new_call_id(&self) -> CallId {
        CallId::new(self.next_id("call")).expect("generated ids are valid")
    }
    pub fn new_conversation_id(&self) -> ConversationId {
        ConversationId::new(self.next_id("conv")).expect("generated ids are valid")
    }
    pub fn new_approval_id(&self) -> ApprovalId {
        ApprovalId::new(self.next_id("apr")).expect("generated ids are valid")
    }
    pub fn new_restriction_id(&self) -> RestrictionId {
        RestrictionId::new(self.next_id("rst")).expect("generated ids are valid")
    }

    // ── Audit ────────────────────────────────────────────────────────

    pub fn audit(&self, kind: AuditKind, correlation: Correlation, detail: impl Into<String>) {
        let event = AuditEvent {
            at: self.now(),
            kind,
            correlation,
            detail: detail.into(),
        };
        self.report(self.store.append_audit(&event));
        let mut inner = self.lock();
        if inner.audit.len() >= MAX_AUDIT {
            inner.audit.pop_front();
        }
        inner.audit.push_back(event);
    }

    /// Newest first.
    pub fn recent_audit(&self, limit: usize) -> Vec<AuditEvent> {
        self.lock()
            .audit
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    // ── Engine events ────────────────────────────────────────────────

    pub fn observe_event(&self, event: ObservedEvent) {
        let mut inner = self.lock();
        if inner.events.len() >= MAX_ENGINE_EVENTS {
            inner.events.pop_front();
        }
        inner.events.push_back(event);
    }

    /// Events since `since`, newest first, at most `limit`.
    pub fn events_since(&self, since: SystemTime, limit: usize) -> Vec<ObservedEvent> {
        self.lock()
            .events
            .iter()
            .rev()
            .filter(|e| e.at >= since)
            .take(limit)
            .cloned()
            .collect()
    }

    // ── Incidents ────────────────────────────────────────────────────

    pub fn insert_incident(&self, incident: Incident) {
        self.report(self.store.save_incident(&incident));
        push_bounded(&mut self.lock().incidents, incident, MAX_INCIDENTS);
    }

    /// Changes one incident and saves it; returns the new value.
    pub fn update_incident<R>(
        &self,
        id: &IncidentId,
        change: impl FnOnce(&mut Incident) -> R,
    ) -> Option<(Incident, R)> {
        let (snapshot, r) = {
            let mut inner = self.lock();
            let incident = inner.incidents.iter_mut().find(|i| &i.id == id)?;
            let r = change(incident);
            (incident.clone(), r)
        };
        self.report(self.store.save_incident(&snapshot));
        Some((snapshot, r))
    }

    pub fn incident(&self, id: &IncidentId) -> Option<Incident> {
        self.lock().incidents.iter().find(|i| &i.id == id).cloned()
    }

    /// Newest first.
    pub fn incidents(&self) -> Vec<Incident> {
        self.lock().incidents.iter().rev().cloned().collect()
    }

    pub fn open_incident_for(&self, container: &ContainerId) -> Option<Incident> {
        self.lock()
            .incidents
            .iter()
            .rev()
            .find(|i| i.is_open() && &i.container_id == container)
            .cloned()
    }

    // ── Calls ────────────────────────────────────────────────────────

    pub fn insert_call(&self, call: CallRecord) {
        self.report(self.store.save_call(&call));
        push_bounded(&mut self.lock().calls, call, MAX_CALLS);
    }

    pub fn update_call<R>(
        &self,
        id: &CallId,
        change: impl FnOnce(&mut CallRecord) -> R,
    ) -> Option<(CallRecord, R)> {
        let (snapshot, r) = {
            let mut inner = self.lock();
            let call = inner.calls.iter_mut().find(|c| &c.id == id)?;
            let r = change(call);
            (call.clone(), r)
        };
        self.report(self.store.save_call(&snapshot));
        Some((snapshot, r))
    }

    pub fn call(&self, id: &CallId) -> Option<CallRecord> {
        self.lock().calls.iter().find(|c| &c.id == id).cloned()
    }

    /// Newest first.
    pub fn calls(&self) -> Vec<CallRecord> {
        self.lock().calls.iter().rev().cloned().collect()
    }

    // ── Approvals ────────────────────────────────────────────────────

    pub fn insert_approval(&self, approval: ApprovalRequest) {
        self.report(self.store.save_approval(&approval));
        push_bounded(&mut self.lock().approvals, approval, MAX_APPROVALS);
    }

    pub fn update_approval<R>(
        &self,
        id: &ApprovalId,
        change: impl FnOnce(&mut ApprovalRequest) -> R,
    ) -> Option<(ApprovalRequest, R)> {
        let (snapshot, r) = {
            let mut inner = self.lock();
            let a = inner.approvals.iter_mut().find(|a| &a.id == id)?;
            let r = change(a);
            (a.clone(), r)
        };
        self.report(self.store.save_approval(&snapshot));
        Some((snapshot, r))
    }

    /// Applies `change` to every approval matching `filter`; returns the changed ones.
    pub fn update_approvals_where(
        &self,
        filter: impl Fn(&ApprovalRequest) -> bool,
        change: impl Fn(&mut ApprovalRequest),
    ) -> Vec<ApprovalRequest> {
        let changed: Vec<ApprovalRequest> = {
            let mut inner = self.lock();
            inner
                .approvals
                .iter_mut()
                .filter(|a| filter(a))
                .map(|a| {
                    change(a);
                    a.clone()
                })
                .collect()
        };
        for a in &changed {
            self.report(self.store.save_approval(a));
        }
        changed
    }

    pub fn approval(&self, id: &ApprovalId) -> Option<ApprovalRequest> {
        self.lock().approvals.iter().find(|a| &a.id == id).cloned()
    }

    /// Newest first.
    pub fn approvals(&self) -> Vec<ApprovalRequest> {
        self.lock().approvals.iter().rev().cloned().collect()
    }

    // ── Restrictions ─────────────────────────────────────────────────

    pub fn insert_restriction(&self, r: Restriction) {
        self.report(self.store.save_restriction(&r));
        self.lock().restrictions.push(r);
    }

    pub fn update_restriction(&self, id: &RestrictionId, change: impl FnOnce(&mut Restriction)) {
        let snapshot = {
            let mut inner = self.lock();
            let Some(r) = inner.restrictions.iter_mut().find(|r| &r.id == id) else {
                return;
            };
            change(r);
            r.clone()
        };
        self.report(self.store.save_restriction(&snapshot));
    }

    /// Active restrictions that bind `incident` (its own and the global ones).
    pub fn restrictions_for(&self, incident: Option<&IncidentId>) -> Vec<Restriction> {
        self.lock()
            .restrictions
            .iter()
            .filter(|r| r.active && (r.incident_id.is_none() || r.incident_id.as_ref() == incident))
            .cloned()
            .collect()
    }

    pub fn active_restrictions(&self) -> Vec<Restriction> {
        self.lock()
            .restrictions
            .iter()
            .filter(|r| r.active)
            .cloned()
            .collect()
    }
}
