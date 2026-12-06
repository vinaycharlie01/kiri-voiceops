//! Domain records ↔ JSON documents. Explicit field by field, so the domain
//! stays free of serialization libraries and the stored shape is visible.

use std::time::{Duration, SystemTime};

use kai_domain::ContainerId;
use kai_domain::voiceops::{
    ApprovalId, ApprovalRequest, ApprovalStatus, AuditEvent, AuditKind, CallId, CallRecord,
    CallStatus, Channel, ConversationId, Correlation, Incident, IncidentId, IncidentStage,
    Investigation, Measurement, NotificationState, Operation, RecoveryStatus, Restriction,
    RestrictionId, RestrictionKind, Severity, TimelineEntry,
};
use serde_json::{Value, json};

pub fn ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub fn time(v: &Value) -> Option<SystemTime> {
    v.as_i64()
        .map(|n| SystemTime::UNIX_EPOCH + Duration::from_millis(n.max(0) as u64))
}

fn opt_ms(t: Option<SystemTime>) -> Value {
    t.map_or(Value::Null, |t| json!(ms(t)))
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

fn bad(what: &str) -> String {
    format!("stored {what} is unreadable")
}

fn notification_to(n: &NotificationState) -> Value {
    match n {
        NotificationState::NotRequired => json!({"k": "not_required"}),
        NotificationState::Pending => json!({"k": "pending"}),
        NotificationState::Calling { attempt } => json!({"k": "calling", "attempt": attempt}),
        NotificationState::Answered => json!({"k": "answered"}),
        NotificationState::Failed(r) => json!({"k": "failed", "r": r}),
        NotificationState::Suppressed(r) => json!({"k": "suppressed", "r": r}),
    }
}

fn notification_from(v: &Value) -> NotificationState {
    match v["k"].as_str() {
        Some("pending") => NotificationState::Pending,
        Some("calling") => NotificationState::Calling {
            attempt: v["attempt"].as_u64().unwrap_or(1) as u32,
        },
        Some("answered") => NotificationState::Answered,
        Some("failed") => NotificationState::Failed(s(&v["r"])),
        Some("suppressed") => NotificationState::Suppressed(s(&v["r"])),
        _ => NotificationState::NotRequired,
    }
}

fn recovery_to(r: &RecoveryStatus) -> Value {
    match r {
        RecoveryStatus::NotStarted => json!({"k": "not_started"}),
        RecoveryStatus::Executing(m) => json!({"k": "executing", "m": m}),
        RecoveryStatus::Verified(m) => json!({"k": "verified", "m": m}),
        RecoveryStatus::Failed(m) => json!({"k": "failed", "m": m}),
    }
}

fn recovery_from(v: &Value) -> RecoveryStatus {
    match v["k"].as_str() {
        Some("executing") => RecoveryStatus::Executing(s(&v["m"])),
        Some("verified") => RecoveryStatus::Verified(s(&v["m"])),
        Some("failed") => RecoveryStatus::Failed(s(&v["m"])),
        _ => RecoveryStatus::NotStarted,
    }
}

pub fn incident_to(i: &Incident) -> Value {
    json!({
        "id": i.id.as_str(),
        "container_id": i.container_id.as_str(),
        "container_name": i.container_name,
        "severity": i.severity.label(),
        "detected_at": ms(i.detected_at),
        "failed_at": opt_ms(i.failed_at),
        "stage": i.stage.label(),
        "description": i.description,
        "evidence": i.evidence,
        "investigation": i.investigation.as_ref().map(|v| json!({
            "summary": v.summary,
            "facts": v.facts,
            "hypotheses": v.hypotheses,
            "suggested_action": v.suggested_action,
            "log_excerpt": v.log_excerpt,
            "completed_at": ms(v.completed_at),
            "duration_ms": v.duration_ms,
        })),
        "recovery": recovery_to(&i.recovery),
        "notification": notification_to(&i.notification),
        "call_ids": i.call_ids.iter().map(CallId::as_str).collect::<Vec<_>>(),
        "timeline": i.timeline.iter().map(|e| json!({"stage": e.stage.label(), "at": ms(e.at), "note": e.note})).collect::<Vec<_>>(),
        "measurements": i.measurements.iter().map(|m| json!({"name": m.name, "ms": m.millis})).collect::<Vec<_>>(),
        "restart_count": i.restart_count,
        "usage": {
            "call_connected_ms": i.usage.call_connected_ms,
            "model_audio_in_ms": i.usage.model_audio_in_ms,
            "model_audio_out_ms": i.usage.model_audio_out_ms,
            "conversations": i.usage.conversations,
            "tool_calls": i.usage.tool_calls,
        },
    })
}

pub fn incident_from(v: &Value) -> Result<Incident, String> {
    let investigation = match &v["investigation"] {
        Value::Null => None,
        x => Some(Investigation {
            summary: s(&x["summary"]),
            facts: strings(&x["facts"]),
            hypotheses: strings(&x["hypotheses"]),
            suggested_action: x["suggested_action"].as_str().map(str::to_owned),
            log_excerpt: strings(&x["log_excerpt"]),
            completed_at: time(&x["completed_at"]).unwrap_or(SystemTime::UNIX_EPOCH),
            duration_ms: x["duration_ms"].as_u64().unwrap_or(0),
        }),
    };
    Ok(Incident {
        id: IncidentId::new(s(&v["id"])).ok_or_else(|| bad("incident id"))?,
        container_id: ContainerId::new(s(&v["container_id"])).map_err(|_| bad("container id"))?,
        container_name: s(&v["container_name"]),
        severity: Severity::parse(&s(&v["severity"])).unwrap_or(Severity::Warning),
        detected_at: time(&v["detected_at"]).ok_or_else(|| bad("detection time"))?,
        failed_at: time(&v["failed_at"]),
        stage: IncidentStage::parse(&s(&v["stage"])).ok_or_else(|| bad("stage"))?,
        description: s(&v["description"]),
        evidence: strings(&v["evidence"]),
        investigation,
        recovery: recovery_from(&v["recovery"]),
        notification: notification_from(&v["notification"]),
        call_ids: strings(&v["call_ids"])
            .into_iter()
            .filter_map(CallId::new)
            .collect(),
        timeline: v["timeline"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(TimelineEntry {
                    stage: IncidentStage::parse(e["stage"].as_str()?)?,
                    at: time(&e["at"])?,
                    note: s(&e["note"]),
                })
            })
            .collect(),
        measurements: v["measurements"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| Measurement {
                name: s(&m["name"]),
                millis: m["ms"].as_u64().unwrap_or(0),
            })
            .collect(),
        restart_count: v["restart_count"].as_u64().unwrap_or(0) as u32,
        // Absent in history written before usage was measured: zero.
        usage: kai_domain::voiceops::IncidentUsage {
            call_connected_ms: v["usage"]["call_connected_ms"].as_u64().unwrap_or(0),
            model_audio_in_ms: v["usage"]["model_audio_in_ms"].as_u64().unwrap_or(0),
            model_audio_out_ms: v["usage"]["model_audio_out_ms"].as_u64().unwrap_or(0),
            conversations: v["usage"]["conversations"].as_u64().unwrap_or(0) as u32,
            tool_calls: v["usage"]["tool_calls"].as_u64().unwrap_or(0) as u32,
        },
    })
}

fn status_to(c: &CallStatus) -> Value {
    match c {
        CallStatus::Failed(r) => json!({"k": "failed", "r": r}),
        other => json!({"k": other.label()}),
    }
}

fn status_from(v: &Value) -> CallStatus {
    match v["k"].as_str() {
        Some("failed") => CallStatus::Failed(s(&v["r"])),
        Some(word) => CallStatus::parse(word),
        None => CallStatus::Failed("unknown".into()),
    }
}

pub fn call_to(c: &CallRecord) -> Value {
    json!({
        "id": c.id.as_str(),
        "incident_id": c.incident_id.as_ref().map(IncidentId::as_str),
        "attempt": c.attempt,
        "to_masked": c.to_masked,
        "provider_call_id": c.provider_call_id,
        "status": status_to(&c.status),
        "requested_at": ms(c.requested_at),
        "placed_at": opt_ms(c.placed_at),
        "answered_at": opt_ms(c.answered_at),
        "stream_started_at": opt_ms(c.stream_started_at),
        "first_response_at": opt_ms(c.first_response_at),
        "ended_at": opt_ms(c.ended_at),
        "failure": c.failure,
    })
}

pub fn call_from(v: &Value) -> Result<CallRecord, String> {
    Ok(CallRecord {
        id: CallId::new(s(&v["id"])).ok_or_else(|| bad("call id"))?,
        incident_id: v["incident_id"].as_str().and_then(IncidentId::new),
        attempt: v["attempt"].as_u64().unwrap_or(1) as u32,
        to_masked: s(&v["to_masked"]),
        provider_call_id: v["provider_call_id"].as_str().map(str::to_owned),
        status: status_from(&v["status"]),
        requested_at: time(&v["requested_at"]).ok_or_else(|| bad("call time"))?,
        placed_at: time(&v["placed_at"]),
        answered_at: time(&v["answered_at"]),
        stream_started_at: time(&v["stream_started_at"]),
        first_response_at: time(&v["first_response_at"]),
        ended_at: time(&v["ended_at"]),
        failure: v["failure"].as_str().map(str::to_owned),
    })
}

pub fn approval_to(a: &ApprovalRequest) -> Value {
    json!({
        "id": a.id.as_str(),
        "incident_id": a.incident_id.as_ref().map(IncidentId::as_str),
        "conversation_id": a.conversation_id.as_str(),
        "channel": a.channel.label(),
        "operation": a.operation.verb(),
        "target_id": a.target_id.as_str(),
        "target_name": a.target_name,
        "requested_at": ms(a.requested_at),
        "expires_at": ms(a.expires_at),
        "status": a.status.label(),
        "decided_at": opt_ms(a.decided_at),
        "readback": a.readback,
        "confirmation_context": a.confirmation_context,
        "requires_owner_pin": a.requires_owner_pin,
    })
}

pub fn approval_from(v: &Value) -> Result<ApprovalRequest, String> {
    Ok(ApprovalRequest {
        id: ApprovalId::new(s(&v["id"])).ok_or_else(|| bad("approval id"))?,
        incident_id: v["incident_id"].as_str().and_then(IncidentId::new),
        conversation_id: ConversationId::new(s(&v["conversation_id"]))
            .ok_or_else(|| bad("conversation id"))?,
        channel: Channel::parse(&s(&v["channel"])).unwrap_or(Channel::Desktop),
        operation: Operation::parse(&s(&v["operation"])).ok_or_else(|| bad("operation"))?,
        target_id: ContainerId::new(s(&v["target_id"])).map_err(|_| bad("target"))?,
        target_name: s(&v["target_name"]),
        requested_at: time(&v["requested_at"]).ok_or_else(|| bad("approval time"))?,
        expires_at: time(&v["expires_at"]).ok_or_else(|| bad("expiry"))?,
        status: ApprovalStatus::parse(&s(&v["status"])).ok_or_else(|| bad("approval status"))?,
        decided_at: time(&v["decided_at"]),
        readback: s(&v["readback"]),
        confirmation_context: s(&v["confirmation_context"]),
        requires_owner_pin: v["requires_owner_pin"].as_bool().unwrap_or(false),
    })
}

pub fn restriction_to(r: &Restriction) -> Value {
    let (kind, target) = r.kind.code();
    json!({
        "id": r.id.as_str(),
        "incident_id": r.incident_id.as_ref().map(IncidentId::as_str),
        "kind": kind,
        "target": target,
        "created_at": ms(r.created_at),
        "source": r.source,
        "active": r.active,
    })
}

pub fn restriction_from(v: &Value) -> Result<Restriction, String> {
    Ok(Restriction {
        id: RestrictionId::new(s(&v["id"])).ok_or_else(|| bad("restriction id"))?,
        incident_id: v["incident_id"].as_str().and_then(IncidentId::new),
        kind: RestrictionKind::from_code(&s(&v["kind"]), &s(&v["target"]))
            .ok_or_else(|| bad("restriction"))?,
        created_at: time(&v["created_at"]).unwrap_or(SystemTime::UNIX_EPOCH),
        source: s(&v["source"]),
        active: v["active"].as_bool().unwrap_or(true),
    })
}

pub fn audit_from_row(
    at: i64,
    kind: &str,
    incident: Option<String>,
    call: Option<String>,
    conversation: Option<String>,
    approval: Option<String>,
    detail: String,
) -> Option<AuditEvent> {
    Some(AuditEvent {
        at: SystemTime::UNIX_EPOCH + Duration::from_millis(at.max(0) as u64),
        kind: AuditKind::parse(kind)?,
        correlation: Correlation {
            incident_id: incident.and_then(IncidentId::new),
            call_id: call.and_then(CallId::new),
            conversation_id: conversation.and_then(ConversationId::new),
            approval_id: approval.and_then(ApprovalId::new),
        },
        detail,
    })
}
