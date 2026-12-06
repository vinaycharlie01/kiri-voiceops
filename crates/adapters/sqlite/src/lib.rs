//! Kai's durable VoiceOps history in SQLite (the `VoiceOpsStore` port).
//!
//! Each record is a JSON document keyed by its ID, with the columns the
//! queries need (time, incident). The audit trail is append-only rows with
//! every correlation ID, so one incident can be traced from the Docker
//! event to the call, the approval, the action and its verification.

#![forbid(unsafe_code)]

mod codec;

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use kai_domain::voiceops::{
    ApprovalRequest, AuditEvent, CallRecord, Incident, Restriction, StoreError, VoiceOpsStore,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS incidents (id TEXT PRIMARY KEY, at INTEGER NOT NULL, doc TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS calls (id TEXT PRIMARY KEY, at INTEGER NOT NULL, incident_id TEXT, doc TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS approvals (id TEXT PRIMARY KEY, at INTEGER NOT NULL, incident_id TEXT, doc TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS restrictions (id TEXT PRIMARY KEY, at INTEGER NOT NULL, doc TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS audit (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    incident_id TEXT, call_id TEXT, conversation_id TEXT, approval_id TEXT,
    detail TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS audit_incident ON audit(incident_id);
CREATE INDEX IF NOT EXISTS incidents_at ON incidents(at);
CREATE INDEX IF NOT EXISTS calls_at ON calls(at);
";

/// Audit rows kept; older ones are pruned on open.
const MAX_AUDIT_ROWS: i64 = 50_000;

pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

fn err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        Self::init(Connection::open(path).map_err(err)?)
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(SCHEMA).map_err(err)?;
        conn.execute(
            "DELETE FROM audit WHERE seq <= (SELECT MAX(seq) FROM audit) - ?1",
            params![MAX_AUDIT_ROWS],
        )
        .map_err(err)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn upsert(
        &self,
        table: &str,
        id: &str,
        at: i64,
        incident: Option<&str>,
        doc: &Value,
    ) -> Result<(), StoreError> {
        let c = self.conn();
        let sql = match table {
            "incidents" | "restrictions" => format!(
                "INSERT INTO {table} (id, at, doc) VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET doc = excluded.doc"
            ),
            _ => format!(
                "INSERT INTO {table} (id, at, incident_id, doc) VALUES (?1, ?2, ?4, ?3) ON CONFLICT(id) DO UPDATE SET doc = excluded.doc"
            ),
        };
        if incident.is_some() || !matches!(table, "incidents" | "restrictions") {
            c.execute(&sql, params![id, at, doc.to_string(), incident])
                .map_err(err)?;
        } else {
            c.execute(&sql, params![id, at, doc.to_string()])
                .map_err(err)?;
        }
        Ok(())
    }

    fn docs<T>(
        &self,
        table: &str,
        limit: usize,
        decode: impl Fn(&Value) -> Result<T, String>,
    ) -> Result<Vec<T>, StoreError> {
        let c = self.conn();
        let mut stmt = c
            .prepare(&format!(
                "SELECT doc FROM {table} ORDER BY at DESC, rowid DESC LIMIT ?1"
            ))
            .map_err(err)?;
        let rows = stmt
            .query_map(params![limit as i64], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let text = row.map_err(err)?;
            // An unreadable record is skipped, not fatal: history stays usable.
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Ok(x) = decode(&v) {
                    out.push(x);
                }
            }
        }
        Ok(out)
    }

    /// The number of audit rows for an incident (diagnostics).
    pub fn audit_count(&self, incident: &str) -> Result<i64, StoreError> {
        self.conn()
            .query_row(
                "SELECT COUNT(*) FROM audit WHERE incident_id = ?1",
                params![incident],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)
            .map(|n| n.unwrap_or(0))
    }
}

impl VoiceOpsStore for SqliteStore {
    fn save_incident(&self, i: &Incident) -> Result<(), StoreError> {
        self.upsert(
            "incidents",
            i.id.as_str(),
            codec::ms(i.detected_at),
            None,
            &codec::incident_to(i),
        )
    }

    fn incidents(&self, limit: usize) -> Result<Vec<Incident>, StoreError> {
        self.docs("incidents", limit, codec::incident_from)
    }

    fn save_call(&self, c: &CallRecord) -> Result<(), StoreError> {
        self.upsert(
            "calls",
            c.id.as_str(),
            codec::ms(c.requested_at),
            c.incident_id.as_ref().map(|i| i.as_str()),
            &codec::call_to(c),
        )
    }

    fn calls(&self, limit: usize) -> Result<Vec<CallRecord>, StoreError> {
        self.docs("calls", limit, codec::call_from)
    }

    fn save_approval(&self, a: &ApprovalRequest) -> Result<(), StoreError> {
        self.upsert(
            "approvals",
            a.id.as_str(),
            codec::ms(a.requested_at),
            a.incident_id.as_ref().map(|i| i.as_str()),
            &codec::approval_to(a),
        )
    }

    fn approvals(&self, limit: usize) -> Result<Vec<ApprovalRequest>, StoreError> {
        self.docs("approvals", limit, codec::approval_from)
    }

    fn save_restriction(&self, r: &Restriction) -> Result<(), StoreError> {
        self.upsert(
            "restrictions",
            r.id.as_str(),
            codec::ms(r.created_at),
            None,
            &codec::restriction_to(r),
        )
    }

    fn restrictions(&self) -> Result<Vec<Restriction>, StoreError> {
        let mut all = self.docs("restrictions", 10_000, codec::restriction_from)?;
        all.reverse();
        Ok(all)
    }

    fn append_audit(&self, e: &AuditEvent) -> Result<(), StoreError> {
        let c = &e.correlation;
        self.conn()
            .execute(
                "INSERT INTO audit (at, kind, incident_id, call_id, conversation_id, approval_id, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    codec::ms(e.at),
                    e.kind.code(),
                    c.incident_id.as_ref().map(|x| x.as_str()),
                    c.call_id.as_ref().map(|x| x.as_str()),
                    c.conversation_id.as_ref().map(|x| x.as_str()),
                    c.approval_id.as_ref().map(|x| x.as_str()),
                    e.detail,
                ],
            )
            .map_err(err)?;
        Ok(())
    }

    fn audit(&self, limit: usize) -> Result<Vec<AuditEvent>, StoreError> {
        let c = self.conn();
        let mut stmt = c
            .prepare("SELECT at, kind, incident_id, call_id, conversation_id, approval_id, detail FROM audit ORDER BY seq DESC LIMIT ?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(codec::audit_from_row(
                    r.get(0)?,
                    &r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(e) = row.map_err(err)? {
                out.push(e);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kai_domain::ContainerId;
    use kai_domain::voiceops::*;
    use std::time::{Duration, SystemTime};

    fn t(s: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + s)
    }

    fn incident() -> Incident {
        let mut i = Incident::open(
            IncidentId::new("inc-1").unwrap(),
            ContainerId::new("demo-payment-service-1").unwrap(),
            "demo-payment-service-1".into(),
            Severity::Critical,
            "restart loop".into(),
            vec!["exit 1".into()],
            t(0),
        );
        i.failed_at = Some(t(0) - Duration::from_millis(850));
        i.investigation = Some(Investigation {
            summary: "db timeout".into(),
            facts: vec!["restarted 8 times".into()],
            hypotheses: vec!["connectivity".into()],
            suggested_action: Some("restart".into()),
            log_excerpt: vec!["ERROR timeout".into()],
            completed_at: t(1),
            duration_ms: 420,
        });
        i.notification = NotificationState::Failed("busy".into());
        i.recovery = RecoveryStatus::Verified("running, healthy".into());
        i.call_ids.push(CallId::new("call-1").unwrap());
        i.advance(IncidentStage::Investigating, t(1), "x").unwrap();
        i.measure("detection", Duration::from_millis(850));
        i
    }

    #[test]
    fn incidents_survive_a_reopen_exactly() {
        let dir = std::env::temp_dir().join(format!("kai-sqlite-{}", std::process::id()));
        let path = dir.join("voiceops.db");
        let i = incident();
        {
            let store = SqliteStore::open(&path).unwrap();
            store.save_incident(&i).unwrap();
            let mut updated = i.clone();
            updated.add_evidence("more".into());
            store.save_incident(&updated).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        let back = store.incidents(10).unwrap();
        assert_eq!(back.len(), 1, "upserted, not duplicated");
        let mut expected = i;
        expected.add_evidence("more".into());
        assert_eq!(back[0], expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calls_approvals_restrictions_and_audit_round_trip() {
        let store = SqliteStore::in_memory().unwrap();
        let call = CallRecord {
            id: CallId::new("call-1").unwrap(),
            incident_id: Some(IncidentId::new("inc-1").unwrap()),
            attempt: 2,
            to_masked: "+91******3210".into(),
            provider_call_id: Some("CA123".into()),
            status: CallStatus::Failed("busy".into()),
            requested_at: t(5),
            placed_at: Some(t(6)),
            answered_at: None,
            stream_started_at: None,
            first_response_at: None,
            ended_at: Some(t(30)),
            failure: Some("busy".into()),
        };
        store.save_call(&call).unwrap();
        assert_eq!(store.calls(5).unwrap(), [call]);

        let approval = ApprovalRequest {
            id: ApprovalId::new("apr-1").unwrap(),
            incident_id: None,
            conversation_id: ConversationId::new("conv-1").unwrap(),
            channel: Channel::Phone,
            operation: Operation::Restart,
            target_id: ContainerId::new("abc").unwrap(),
            target_name: "payment".into(),
            requested_at: t(10),
            expires_at: t(130),
            status: ApprovalStatus::Executed,
            decided_at: Some(t(12)),
            readback: "I am going to restart payment only.".into(),
            confirmation_context: "heard: \"haudu\"".into(),
            requires_owner_pin: true,
        };
        store.save_approval(&approval).unwrap();
        assert_eq!(store.approvals(5).unwrap(), [approval]);

        let r = Restriction {
            id: RestrictionId::new("rst-1").unwrap(),
            incident_id: Some(IncidentId::new("inc-1").unwrap()),
            kind: RestrictionKind::ProtectContainer("PostgreSQL".into()),
            created_at: t(11),
            source: "phone conversation".into(),
            active: true,
        };
        store.save_restriction(&r).unwrap();
        assert_eq!(store.restrictions().unwrap(), [r]);

        let e = AuditEvent {
            at: t(12),
            kind: AuditKind::ActionExecuted,
            correlation: Correlation {
                incident_id: Some(IncidentId::new("inc-1").unwrap()),
                call_id: Some(CallId::new("call-1").unwrap()),
                conversation_id: Some(ConversationId::new("conv-1").unwrap()),
                approval_id: Some(ApprovalId::new("apr-1").unwrap()),
            },
            detail: "restart payment: verified".into(),
        };
        store.append_audit(&e).unwrap();
        assert_eq!(store.audit(5).unwrap(), [e]);
        assert_eq!(store.audit_count("inc-1").unwrap(), 1);
    }
}
