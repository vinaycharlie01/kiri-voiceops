//! Kiri VoiceOps: the voice-driven infrastructure operations domain.
//!
//! Incidents detected on containers, the safety rules for changing them
//! (restrictions and approvals), phone calls to the owner, real-time voice
//! conversations with an AI model, and the audit trail that ties them
//! together. Like the rest of the domain: `std` only, no I/O.

pub mod audit;
pub mod call;
pub mod conversation;
pub mod cost;
pub mod dependencies;
pub mod diagnostics;
pub mod ids;
pub mod incident;
pub mod ports;
pub mod safety;
pub mod tool;

pub use audit::{AuditEvent, AuditKind, Correlation};
pub use call::{CallRecord, CallStatus, InvalidPhoneNumber, PhoneNumber};
pub use conversation::{
    AudioChunk, Channel, ConversationInput, ConversationLink, ConversationOutput, ModelInput,
    ModelLink, ModelOutput, Speaker, VoiceSetup, VoiceState,
};
pub use cost::{CostEstimate, CostRates, IncidentUsage};
pub use dependencies::{Dependencies, DependencyHealth, dependencies_of, parse_depends_on};
pub use diagnostics::{ContainerInspection, ContainerLogs, ContainerStats, HealthStatus, LogQuery};
pub use ids::{ApprovalId, CallId, ConversationId, IncidentId, RestrictionId};
pub use incident::{
    Incident, IncidentStage, InvalidTransition, Investigation, Measurement, NotificationState,
    RecoveryStatus, Severity, TimelineEntry,
};
pub use ports::{
    AudioDevice, AudioError, AudioStream, ContainerDiagnostics, PhoneCallGateway, PlacedCall,
    ProviderCallUpdate, StoreError, Telephony, TelephonyError, VoiceModel, VoiceModelError,
    VoiceOpsStore,
};
pub use safety::{
    ApprovalRequest, ApprovalStatus, Operation, Restriction, RestrictionKind, Role, name_matches,
    name_matches_strictly,
};
pub use tool::{ParamKind, ToolCall, ToolParam, ToolSpec, ToolValue};
