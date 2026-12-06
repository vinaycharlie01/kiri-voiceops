//! A [`VoiceOpsStore`] in memory: for tests, and the fallback when the
//! durable store cannot be opened (history then lasts until Kiri quits).

use std::sync::Mutex;

use kai_domain::voiceops::{
    ApprovalRequest, AuditEvent, CallRecord, Incident, Restriction, StoreError, VoiceOpsStore,
};

#[derive(Debug, Default)]
pub struct MemoryStore {
    incidents: Mutex<Vec<Incident>>,
    calls: Mutex<Vec<CallRecord>>,
    approvals: Mutex<Vec<ApprovalRequest>>,
    restrictions: Mutex<Vec<Restriction>>,
    audit: Mutex<Vec<AuditEvent>>,
}

fn upsert<T: Clone>(v: &Mutex<Vec<T>>, item: &T, same: impl Fn(&T) -> bool) {
    let mut v = v.lock().unwrap_or_else(|e| e.into_inner());
    match v.iter_mut().find(|x| same(x)) {
        Some(x) => *x = item.clone(),
        None => v.push(item.clone()),
    }
}

fn newest<T: Clone>(v: &Mutex<Vec<T>>, limit: usize) -> Vec<T> {
    v.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .take(limit)
        .cloned()
        .collect()
}

impl VoiceOpsStore for MemoryStore {
    fn save_incident(&self, i: &Incident) -> Result<(), StoreError> {
        upsert(&self.incidents, i, |x| x.id == i.id);
        Ok(())
    }
    fn incidents(&self, limit: usize) -> Result<Vec<Incident>, StoreError> {
        Ok(newest(&self.incidents, limit))
    }
    fn save_call(&self, c: &CallRecord) -> Result<(), StoreError> {
        upsert(&self.calls, c, |x| x.id == c.id);
        Ok(())
    }
    fn calls(&self, limit: usize) -> Result<Vec<CallRecord>, StoreError> {
        Ok(newest(&self.calls, limit))
    }
    fn save_approval(&self, a: &ApprovalRequest) -> Result<(), StoreError> {
        upsert(&self.approvals, a, |x| x.id == a.id);
        Ok(())
    }
    fn approvals(&self, limit: usize) -> Result<Vec<ApprovalRequest>, StoreError> {
        Ok(newest(&self.approvals, limit))
    }
    fn save_restriction(&self, r: &Restriction) -> Result<(), StoreError> {
        upsert(&self.restrictions, r, |x| x.id == r.id);
        Ok(())
    }
    fn restrictions(&self) -> Result<Vec<Restriction>, StoreError> {
        Ok(self
            .restrictions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }
    fn append_audit(&self, e: &AuditEvent) -> Result<(), StoreError> {
        self.audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(e.clone());
        Ok(())
    }
    fn audit(&self, limit: usize) -> Result<Vec<AuditEvent>, StoreError> {
        Ok(newest(&self.audit, limit))
    }
}
