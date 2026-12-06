//! VoiceOps ports. Driven ports (implemented by adapters): container
//! diagnostics, the voice model, telephony, audio devices and storage.
//! One driving port (implemented by the application, called by the
//! telephony adapter's webhook server): [`PhoneCallGateway`].
//!
//! Like the rest of the domain's ports they are synchronous; streaming goes
//! through the std channels in [`ConversationLink`] and [`ModelLink`].
//! Adapters that speak async protocols own their runtimes.

use std::fmt;
use std::sync::mpsc::SyncSender;
use std::time::SystemTime;

use super::audit::AuditEvent;
use super::call::{CallId, CallRecord, CallStatus, PhoneNumber};
use super::conversation::{AudioChunk, ConversationLink, ModelLink, VoiceSetup};
use super::diagnostics::{ContainerInspection, ContainerLogs, ContainerStats, LogQuery};
use super::incident::Incident;
use super::safety::{ApprovalRequest, Restriction};
use crate::container::ContainerId;
use crate::ports::RuntimeError;

/// Read-only container facts beyond the lifecycle port.
pub trait ContainerDiagnostics: Send + Sync {
    fn inspection(&self, id: &ContainerId) -> Result<ContainerInspection, RuntimeError>;
    fn logs(&self, id: &ContainerId, query: LogQuery) -> Result<ContainerLogs, RuntimeError>;
    /// One sample (no stream). Only meaningful for running containers.
    fn stats(&self, id: &ContainerId) -> Result<ContainerStats, RuntimeError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceModelError {
    NotConfigured(String),
    Connect(String),
}

impl fmt::Display for VoiceModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(m) => write!(f, "voice model not configured: {m}"),
            Self::Connect(m) => write!(f, "voice model connection failed: {m}"),
        }
    }
}

impl std::error::Error for VoiceModelError {}

/// A real-time speech-to-speech model with tool calling.
pub trait VoiceModel: Send + Sync {
    /// Opens a session; returns once it is set up (or failed).
    fn connect(&self, setup: VoiceSetup) -> Result<ModelLink, VoiceModelError>;
    /// For display: the model name.
    fn describe(&self) -> String;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelephonyError {
    NotConfigured(String),
    /// The provider refused the request (bad number, unverified number…).
    Rejected(String),
    /// The provider could not be reached.
    Unavailable(String),
}

impl fmt::Display for TelephonyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(m) => write!(f, "telephony not configured: {m}"),
            Self::Rejected(m) => write!(f, "telephony provider refused: {m}"),
            Self::Unavailable(m) => write!(f, "telephony provider unavailable: {m}"),
        }
    }
}

impl std::error::Error for TelephonyError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedCall {
    pub provider_call_id: String,
    pub status: CallStatus,
}

/// Places outbound calls whose audio connects back to a [`PhoneCallGateway`].
pub trait Telephony: Send + Sync {
    fn place_call(
        &self,
        call_id: &CallId,
        to: &PhoneNumber,
        ring_timeout_secs: u32,
        max_duration_secs: u32,
    ) -> Result<PlacedCall, TelephonyError>;
    fn hang_up(&self, provider_call_id: &str) -> Result<(), TelephonyError>;
    /// For display: provider, caller ID (masked) and public endpoint.
    fn describe(&self) -> String;
}

/// A provider status callback, already authenticated by the adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCallUpdate {
    pub provider_call_id: String,
    pub status: CallStatus,
    pub at: SystemTime,
}

/// What the telephony adapter's server calls into. The adapter has already
/// authenticated the request (signature, per-call token) before calling.
pub trait PhoneCallGateway: Send + Sync {
    fn call_status(&self, call_id: &CallId, update: ProviderCallUpdate);
    /// The call's bidirectional audio connected: start its conversation.
    /// Refused for unknown, finished or already-connected calls.
    fn open_conversation(&self, call_id: &CallId) -> Result<ConversationLink, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioError(pub String);

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "audio device: {}", self.0)
    }
}

impl std::error::Error for AudioError {}

/// An open microphone + speaker pair. Dropping it stops both.
pub trait AudioStream: Send {
    /// Queues audio for playback (any sample rate; the adapter converts).
    fn play(&self, chunk: AudioChunk);
    /// Drops everything queued (barge-in).
    fn clear(&self);
    /// Audio queued but not yet played.
    fn buffered_ms(&self) -> u64;
    /// Recent levels, 0.0–1.0, for the waveform.
    fn input_level(&self) -> f32;
    fn output_level(&self) -> f32;
}

/// The desktop's microphone and speakers.
pub trait AudioDevice: Send + Sync {
    /// Starts capture (chunks go to `mic`, dropped when it is full) and
    /// playback. Fails with a readable reason, e.g. microphone permission.
    fn open(&self, mic: SyncSender<AudioChunk>) -> Result<Box<dyn AudioStream>, AudioError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "storage: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

/// Durable history: survives restarts so the dashboard can show it.
pub trait VoiceOpsStore: Send + Sync {
    fn save_incident(&self, incident: &Incident) -> Result<(), StoreError>;
    /// Newest first.
    fn incidents(&self, limit: usize) -> Result<Vec<Incident>, StoreError>;
    fn save_call(&self, call: &CallRecord) -> Result<(), StoreError>;
    fn calls(&self, limit: usize) -> Result<Vec<CallRecord>, StoreError>;
    fn save_approval(&self, approval: &ApprovalRequest) -> Result<(), StoreError>;
    fn approvals(&self, limit: usize) -> Result<Vec<ApprovalRequest>, StoreError>;
    fn save_restriction(&self, restriction: &Restriction) -> Result<(), StoreError>;
    fn restrictions(&self) -> Result<Vec<Restriction>, StoreError>;
    fn append_audit(&self, event: &AuditEvent) -> Result<(), StoreError>;
    /// Newest first.
    fn audit(&self, limit: usize) -> Result<Vec<AuditEvent>, StoreError>;
}
