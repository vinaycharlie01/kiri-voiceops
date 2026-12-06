//! The safety model: which operations exist, the restrictions the owner sets,
//! and approvals that bind one spoken (or clicked) "yes" to exactly one
//! operation on exactly one container, in one conversation, for a short time.

use std::fmt;
use std::time::SystemTime;

use super::conversation::Channel;
use super::ids::{ApprovalId, ConversationId, IncidentId, RestrictionId};
use crate::container::{ContainerAction, ContainerId};

/// The state-changing operations VoiceOps may perform. Deliberately small:
/// no remove, no kill, no exec, no shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    Restart,
    Start,
    Stop,
}

impl Operation {
    pub const ALL: [Operation; 3] = [Self::Restart, Self::Start, Self::Stop];

    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "restart" | "restart_container" => Some(Self::Restart),
            "start" | "start_container" => Some(Self::Start),
            "stop" | "stop_container" => Some(Self::Stop),
            _ => None,
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }

    /// Destructive: takes a running service away. Needs the owner role,
    /// and on the phone the owner PIN (a spoken yes is not enough).
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::Stop)
    }

    pub fn action(self) -> ContainerAction {
        match self {
            Self::Restart => ContainerAction::Restart,
            Self::Start => ContainerAction::Start,
            Self::Stop => ContainerAction::Stop,
        }
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.verb())
    }
}

/// Who is on a channel, for authorization. Ordered: an owner can do
/// everything an operator can.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// Read-only: may investigate and set restrictions, never change.
    Viewer,
    /// May restart and start.
    Operator,
    /// May do everything, including destructive operations.
    Owner,
}

impl Role {
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "viewer" | "read-only" | "readonly" => Some(Self::Viewer),
            "operator" | "oncall" | "on-call" => Some(Self::Operator),
            "owner" | "admin" => Some(Self::Owner),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Owner => "owner",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Lowercase ASCII letters and digits only.
fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether a spoken or typed `target` ("PostgreSQL", "payment service")
/// names the container `name` (`demo-postgres-1`) or its image (`postgres:16`).
///
/// Used for restrictions, where matching too much is the safe direction.
/// A target matches when the container's name (or image) contains it, or
/// when one of its spoken phrases does: a phrase ("PostgreSQL",
/// "kiri-demo-postgres-1") matches when each of its distinctive words
/// overlaps a distinctive word of the name or image. Words shared by every
/// container of a project ("kiri" in "kiri-demo-…") are not enough on their
/// own, so "kiri-demo-postgres-1" never matches "kiri-demo-payment-1".
pub fn name_matches(target: &str, name: &str, image: &str) -> bool {
    let t = normalized(target);
    if t.len() < 3 {
        return false;
    }
    if normalized(name).contains(&t) || normalized(image).contains(&t) {
        return true;
    }
    let image_repo = image.rsplit('/').next().unwrap_or(image);
    let image_repo = image_repo.split([':', '@']).next().unwrap_or(image_repo);
    let name_words: Vec<String> = distinctive_words(name)
        .into_iter()
        .chain(distinctive_words(image_repo))
        .collect();
    target
        .split_whitespace()
        .map(distinctive_words)
        .filter(|phrase| !phrase.is_empty())
        .any(|phrase| {
            phrase.iter().all(|tw| {
                name_words
                    .iter()
                    .any(|nw| tw.contains(nw.as_str()) || nw.contains(tw.as_str()))
            })
        })
}

/// Words of four or more letters that are not numbers or generic.
fn distinctive_words(s: &str) -> Vec<String> {
    s.split(['-', '_', '.', '/', ':', ',', ' '])
        .map(normalized)
        .filter(|w| {
            w.len() >= 4 && !w.bytes().all(|b| b.is_ascii_digit()) && !GENERIC.contains(&w.as_str())
        })
        .collect()
}

/// Words too generic to identify a container on their own.
const GENERIC: [&str; 10] = [
    "service",
    "server",
    "worker",
    "container",
    "demo",
    "prod",
    "production",
    "staging",
    "alpine",
    "latest",
];

/// Strict form, for allowlists where matching too much is the unsafe
/// direction: the container's name (or image) contains the whole target.
pub fn name_matches_strictly(target: &str, name: &str, image: &str) -> bool {
    let t = normalized(target);
    t.len() >= 3 && (normalized(name).contains(&t) || normalized(image).contains(&t))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestrictionKind {
    /// "Don't touch PostgreSQL": no operation on matching containers.
    ProtectContainer(String),
    /// "Don't stop containers": this operation is refused everywhere.
    DenyOperation(Operation),
    /// "Only inspect payment-service": operations only on matching containers.
    OnlyContainer(String),
    /// "Read-only": no operation at all.
    ReadOnly,
}

impl RestrictionKind {
    /// Whether this restriction forbids `op` on the container.
    pub fn blocks(&self, op: Operation, name: &str, image: &str) -> bool {
        match self {
            Self::ProtectContainer(target) => name_matches(target, name, image),
            Self::DenyOperation(denied) => *denied == op,
            Self::OnlyContainer(target) => !name_matches_strictly(target, name, image),
            Self::ReadOnly => true,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::ProtectContainer(t) => format!("do not modify {t}"),
            Self::DenyOperation(op) => format!("do not {op} any container"),
            Self::OnlyContainer(t) => format!("only {t} may be changed"),
            Self::ReadOnly => "read-only: no changes at all".into(),
        }
    }

    pub fn code(&self) -> (&'static str, String) {
        match self {
            Self::ProtectContainer(t) => ("protect", t.clone()),
            Self::DenyOperation(op) => ("deny_operation", op.verb().into()),
            Self::OnlyContainer(t) => ("only", t.clone()),
            Self::ReadOnly => ("read_only", String::new()),
        }
    }

    pub fn from_code(kind: &str, target: &str) -> Option<Self> {
        Some(match kind {
            "protect" | "protect_container" => Self::ProtectContainer(target.trim().to_owned()),
            "deny_operation" => Self::DenyOperation(Operation::parse(target)?),
            "only" | "only_container" => Self::OnlyContainer(target.trim().to_owned()),
            "read_only" => Self::ReadOnly,
            _ => return None,
        })
    }
}

/// A restriction the owner set. With an incident, it binds every
/// conversation about that incident, on any channel; without one, it binds
/// everything until the owner lifts it from the desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restriction {
    pub id: RestrictionId,
    pub incident_id: Option<IncidentId>,
    pub kind: RestrictionKind,
    pub created_at: SystemTime,
    /// Who set it: "phone conversation …", "configuration", …
    pub source: String,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    /// The conversation ended or a newer request replaced it.
    Cancelled,
    Executing,
    Executed,
}

impl ApprovalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Executing => "executing",
            Self::Executed => "executed",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [
            Self::Pending,
            Self::Approved,
            Self::Denied,
            Self::Expired,
            Self::Cancelled,
            Self::Executing,
            Self::Executed,
        ]
        .into_iter()
        .find(|s| s.label() == word)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: ApprovalId,
    pub incident_id: Option<IncidentId>,
    pub conversation_id: ConversationId,
    pub channel: Channel,
    pub operation: Operation,
    pub target_id: ContainerId,
    pub target_name: String,
    pub requested_at: SystemTime,
    pub expires_at: SystemTime,
    pub status: ApprovalStatus,
    pub decided_at: Option<SystemTime>,
    /// What Kiri read back, and what the owner answered.
    pub readback: String,
    pub confirmation_context: String,
    /// Only the owner PIN on the keypad can approve it (destructive, or
    /// above the channel's role): a spoken or pressed "yes" is not enough.
    pub requires_owner_pin: bool,
}

impl ApprovalRequest {
    pub fn is_expired(&self, now: SystemTime) -> bool {
        now >= self.expires_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_names_match_compose_container_names() {
        assert!(name_matches(
            "PostgreSQL",
            "demo-postgres-1",
            "postgres:16-alpine"
        ));
        assert!(name_matches("postgres", "demo-postgres-1", "postgres:16"));
        assert!(name_matches(
            "payment service",
            "demo-payment-service-1",
            "busybox"
        ));
        assert!(!name_matches("database", "db", "postgres:16"));
        assert!(!name_matches("payment", "demo-postgres-1", "postgres:16"));
        assert!(!name_matches("1", "demo-postgres-1", "postgres"));
        // A full container name never matches its project siblings.
        assert!(name_matches("kiri-demo-postgres-1", "kiri-demo-postgres-1", "postgres:16"));
        assert!(!name_matches("kiri-demo-postgres-1", "kiri-demo-payment-service-1", "busybox:1.36"));
        assert!(!name_matches("kiri-demo-postgres-1", "kiri-demo-inventory-service-1", "busybox"));
        // Several spoken names: any of them.
        assert!(name_matches("postgres and redis", "app-redis-1", "redis:7"));
    }

    #[test]
    fn restrictions_block_what_they_say() {
        let protect = RestrictionKind::ProtectContainer("PostgreSQL".into());
        assert!(protect.blocks(Operation::Restart, "demo-postgres-1", "postgres:16"));
        assert!(!protect.blocks(Operation::Restart, "demo-payment-service-1", "busybox"));

        let only = RestrictionKind::OnlyContainer("payment-service".into());
        assert!(!only.blocks(Operation::Restart, "demo-payment-service-1", "busybox"));
        assert!(only.blocks(Operation::Restart, "demo-inventory-service-1", "busybox"));

        let no_stop = RestrictionKind::DenyOperation(Operation::Stop);
        assert!(no_stop.blocks(Operation::Stop, "x", "y"));
        assert!(!no_stop.blocks(Operation::Restart, "x", "y"));
        assert!(RestrictionKind::ReadOnly.blocks(Operation::Start, "x", "y"));
    }

    #[test]
    fn roles_are_ordered_and_parse() {
        assert!(Role::Owner > Role::Operator && Role::Operator > Role::Viewer);
        assert_eq!(Role::parse("On-Call"), Some(Role::Operator));
        assert_eq!(Role::parse("root"), None);
        assert!(Operation::Stop.is_destructive());
        assert!(!Operation::Restart.is_destructive());
    }

    #[test]
    fn restriction_codes_round_trip() {
        for k in [
            RestrictionKind::ProtectContainer("postgres".into()),
            RestrictionKind::DenyOperation(Operation::Stop),
            RestrictionKind::OnlyContainer("payment".into()),
            RestrictionKind::ReadOnly,
        ] {
            let (kind, target) = k.code();
            assert_eq!(RestrictionKind::from_code(kind, &target), Some(k));
        }
    }
}
