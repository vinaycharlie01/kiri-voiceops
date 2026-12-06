//! Kiri VoiceOps use cases: monitoring and incident detection,
//! investigation, the safety guard and approvals, execution with
//! verification, the shared voice agent, phone notification and desktop
//! voice. Depends on the domain's ports only.

pub mod config;
pub mod conversation;
pub mod desktop;
pub mod detection;
pub mod executor;
pub mod investigation;
pub mod memory_store;
pub mod phone;
pub mod prompt;
pub mod records;
pub mod safety;
pub mod service;
pub mod tools;

pub use config::VoiceOpsConfig;
pub use conversation::ConversationView;
pub use desktop::Levels;
pub use memory_store::MemoryStore;
pub use phone::PhoneNotifier;
pub use service::{InfraSummary, MonitorStatus, VoiceOpsPorts, VoiceOpsService, VoiceOpsSnapshot};
