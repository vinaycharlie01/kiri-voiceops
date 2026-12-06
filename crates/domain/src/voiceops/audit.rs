//! The audit trail: every decision and side effect, with correlation IDs.

use std::time::SystemTime;

use super::ids::{ApprovalId, CallId, ConversationId, IncidentId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuditKind {
    EngineEvent,
    EngineUnavailable,
    IncidentOpened,
    IncidentUpdated,
    Investigation,
    CallRequested,
    CallStatus,
    CallFailed,
    CallSuppressed,
    ConversationStarted,
    ConversationEnded,
    ToolCall,
    RestrictionAdded,
    ApprovalRequested,
    ApprovalDecided,
    ActionRefused,
    ActionExecuted,
    Verification,
    SecurityRejected,
}

impl AuditKind {
    pub const ALL: [AuditKind; 19] = [
        Self::EngineEvent,
        Self::EngineUnavailable,
        Self::IncidentOpened,
        Self::IncidentUpdated,
        Self::Investigation,
        Self::CallRequested,
        Self::CallStatus,
        Self::CallFailed,
        Self::CallSuppressed,
        Self::ConversationStarted,
        Self::ConversationEnded,
        Self::ToolCall,
        Self::RestrictionAdded,
        Self::ApprovalRequested,
        Self::ApprovalDecided,
        Self::ActionRefused,
        Self::ActionExecuted,
        Self::Verification,
        Self::SecurityRejected,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::EngineEvent => "engine.event",
            Self::EngineUnavailable => "engine.unavailable",
            Self::IncidentOpened => "incident.opened",
            Self::IncidentUpdated => "incident.updated",
            Self::Investigation => "incident.investigation",
            Self::CallRequested => "call.requested",
            Self::CallStatus => "call.status",
            Self::CallFailed => "call.failed",
            Self::CallSuppressed => "call.suppressed",
            Self::ConversationStarted => "conversation.started",
            Self::ConversationEnded => "conversation.ended",
            Self::ToolCall => "tool.call",
            Self::RestrictionAdded => "restriction.added",
            Self::ApprovalRequested => "approval.requested",
            Self::ApprovalDecided => "approval.decided",
            Self::ActionRefused => "action.refused",
            Self::ActionExecuted => "action.executed",
            Self::Verification => "action.verification",
            Self::SecurityRejected => "security.rejected",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == code)
    }
}

/// The IDs an event belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Correlation {
    pub incident_id: Option<IncidentId>,
    pub call_id: Option<CallId>,
    pub conversation_id: Option<ConversationId>,
    pub approval_id: Option<ApprovalId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditEvent {
    pub at: SystemTime,
    pub kind: AuditKind,
    pub correlation: Correlation,
    pub detail: String,
}
