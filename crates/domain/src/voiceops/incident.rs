//! Incidents: a failure on one container, its investigation, the owner's
//! notification and the recovery, with a timeline of every stage reached.

use std::fmt;
use std::time::{Duration, SystemTime};

use super::call::CallId;
use super::ids::IncidentId;
use crate::container::ContainerId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Critical => "CRITICAL",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_uppercase().as_str() {
            "INFO" => Some(Self::Info),
            "WARNING" | "WARN" => Some(Self::Warning),
            "CRITICAL" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// Where an incident is in its pipeline. The order is the happy path:
/// DETECTED → INVESTIGATING → OWNER NOTIFIED → APPROVAL REQUESTED →
/// APPROVED → EXECUTING → VERIFYING → RECOVERED.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IncidentStage {
    Detected,
    Investigating,
    Investigated,
    OwnerNotified,
    ApprovalRequested,
    Approved,
    Executing,
    Verifying,
    Recovered,
    /// Verification found the container still broken. Not terminal: the
    /// owner can approve another action.
    RecoveryFailed,
    /// The container came back on its own, or someone else fixed it.
    Resolved,
    /// Closed by the owner without recovery.
    Dismissed,
}

impl IncidentStage {
    pub const PIPELINE: [IncidentStage; 8] = [
        Self::Detected,
        Self::Investigating,
        Self::OwnerNotified,
        Self::ApprovalRequested,
        Self::Approved,
        Self::Executing,
        Self::Verifying,
        Self::Recovered,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Detected => "DETECTED",
            Self::Investigating => "INVESTIGATING",
            Self::Investigated => "INVESTIGATED",
            Self::OwnerNotified => "OWNER NOTIFIED",
            Self::ApprovalRequested => "APPROVAL REQUESTED",
            Self::Approved => "APPROVED",
            Self::Executing => "EXECUTING",
            Self::Verifying => "VERIFYING",
            Self::Recovered => "RECOVERED",
            Self::RecoveryFailed => "RECOVERY FAILED",
            Self::Resolved => "RESOLVED",
            Self::Dismissed => "DISMISSED",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [
            Self::Detected,
            Self::Investigating,
            Self::Investigated,
            Self::OwnerNotified,
            Self::ApprovalRequested,
            Self::Approved,
            Self::Executing,
            Self::Verifying,
            Self::Recovered,
            Self::RecoveryFailed,
            Self::Resolved,
            Self::Dismissed,
        ]
        .into_iter()
        .find(|s| s.label() == word)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Recovered | Self::Resolved | Self::Dismissed)
    }

    /// Whether `self → next` is a valid move.
    pub fn can_move_to(self, next: IncidentStage) -> bool {
        use IncidentStage::*;
        if self.is_terminal() {
            return false;
        }
        match next {
            // Closing from any open stage is always possible.
            Resolved | Dismissed => true,
            Detected => false,
            Investigating => matches!(self, Detected | Investigated | RecoveryFailed),
            Investigated => self == Investigating,
            // Notified can happen before or after the investigation finished.
            OwnerNotified => matches!(
                self,
                Detected | Investigating | Investigated | RecoveryFailed
            ),
            // A new request supersedes a denied/expired one.
            ApprovalRequested => matches!(
                self,
                Detected
                    | Investigating
                    | Investigated
                    | OwnerNotified
                    | ApprovalRequested
                    | Approved
                    | RecoveryFailed
            ),
            Approved => self == ApprovalRequested,
            Executing => self == Approved,
            Verifying => self == Executing,
            Recovered | RecoveryFailed => matches!(self, Verifying | Executing),
        }
    }
}

impl fmt::Display for IncidentStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidTransition {
    pub from: IncidentStage,
    pub to: IncidentStage,
}

impl fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "incident cannot move from {} to {}", self.from, self.to)
    }
}

impl std::error::Error for InvalidTransition {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub stage: IncidentStage,
    pub at: SystemTime,
    pub note: String,
}

/// The investigation's result: facts (read from Docker) kept apart from
/// hypotheses (inferred), so the voice agent can say which is which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Investigation {
    pub summary: String,
    pub facts: Vec<String>,
    pub hypotheses: Vec<String>,
    pub suggested_action: Option<String>,
    /// Latest log lines (redacted, bounded).
    pub log_excerpt: Vec<String>,
    pub completed_at: SystemTime,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationState {
    /// Below the calling threshold, or calls are off.
    NotRequired,
    /// Policy allows a call; one is about to be (re)tried.
    Pending,
    Calling {
        attempt: u32,
    },
    /// The owner answered: only provider confirmation sets this.
    Answered,
    /// Every allowed attempt failed; the reason says how.
    Failed(String),
    /// Not called on purpose (cooldown, duplicate, disabled).
    Suppressed(String),
}

impl NotificationState {
    pub fn label(&self) -> String {
        match self {
            Self::NotRequired => "not required".into(),
            Self::Pending => "call pending".into(),
            Self::Calling { attempt } => format!("calling (attempt {attempt})"),
            Self::Answered => "owner answered".into(),
            Self::Failed(r) => format!("call failed: {r}"),
            Self::Suppressed(r) => format!("not called: {r}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryStatus {
    NotStarted,
    Executing(String),
    Verified(String),
    Failed(String),
}

impl RecoveryStatus {
    pub fn label(&self) -> String {
        match self {
            Self::NotStarted => "not started".into(),
            Self::Executing(a) => format!("executing {a}"),
            Self::Verified(m) => format!("verified: {m}"),
            Self::Failed(m) => format!("failed: {m}"),
        }
    }
}

/// A measured duration, from stored timestamps (never hardcoded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measurement {
    pub name: String,
    pub millis: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    pub id: IncidentId,
    pub container_id: ContainerId,
    pub container_name: String,
    pub severity: Severity,
    pub detected_at: SystemTime,
    /// When the container actually failed (its FinishedAt), when known:
    /// detection latency is `detected_at - failed_at`.
    pub failed_at: Option<SystemTime>,
    pub stage: IncidentStage,
    pub description: String,
    pub evidence: Vec<String>,
    pub investigation: Option<Investigation>,
    pub recovery: RecoveryStatus,
    pub notification: NotificationState,
    pub call_ids: Vec<CallId>,
    pub timeline: Vec<TimelineEntry>,
    pub measurements: Vec<Measurement>,
    pub restart_count: u32,
    /// Measured call and voice-model usage, for the cost estimate.
    pub usage: super::cost::IncidentUsage,
}

impl Incident {
    /// Evidence lines kept per incident.
    pub const MAX_EVIDENCE: usize = 40;

    pub fn open(
        id: IncidentId,
        container_id: ContainerId,
        container_name: String,
        severity: Severity,
        description: String,
        evidence: Vec<String>,
        at: SystemTime,
    ) -> Self {
        let mut incident = Self {
            id,
            container_id,
            container_name,
            severity,
            detected_at: at,
            failed_at: None,
            stage: IncidentStage::Detected,
            description: description.clone(),
            evidence: Vec::new(),
            investigation: None,
            recovery: RecoveryStatus::NotStarted,
            notification: NotificationState::NotRequired,
            call_ids: Vec::new(),
            timeline: vec![TimelineEntry {
                stage: IncidentStage::Detected,
                at,
                note: description,
            }],
            measurements: Vec::new(),
            restart_count: 0,
            usage: super::cost::IncidentUsage::default(),
        };
        for e in evidence {
            incident.add_evidence(e);
        }
        incident
    }

    pub fn is_open(&self) -> bool {
        !self.stage.is_terminal()
    }

    /// Moves to `stage`, recording it on the timeline.
    pub fn advance(
        &mut self,
        stage: IncidentStage,
        at: SystemTime,
        note: impl Into<String>,
    ) -> Result<(), InvalidTransition> {
        if !self.stage.can_move_to(stage) {
            return Err(InvalidTransition {
                from: self.stage,
                to: stage,
            });
        }
        self.stage = stage;
        self.timeline.push(TimelineEntry {
            stage,
            at,
            note: note.into(),
        });
        Ok(())
    }

    /// Adds evidence once; the oldest goes when the bound is reached.
    pub fn add_evidence(&mut self, line: String) {
        if self.evidence.contains(&line) {
            return;
        }
        if self.evidence.len() >= Self::MAX_EVIDENCE {
            self.evidence.remove(0);
        }
        self.evidence.push(line);
    }

    pub fn escalate(&mut self, severity: Severity) -> bool {
        if severity > self.severity {
            self.severity = severity;
            true
        } else {
            false
        }
    }

    /// When `stage` was first reached.
    pub fn reached(&self, stage: IncidentStage) -> Option<SystemTime> {
        self.timeline
            .iter()
            .find(|e| e.stage == stage)
            .map(|e| e.at)
    }

    /// Records (or replaces) a measurement.
    pub fn measure(&mut self, name: &str, d: Duration) {
        let millis = d.as_millis() as u64;
        match self.measurements.iter_mut().find(|m| m.name == name) {
            Some(m) => m.millis = millis,
            None => self.measurements.push(Measurement {
                name: name.to_owned(),
                millis,
            }),
        }
    }

    pub fn measurement(&self, name: &str) -> Option<u64> {
        self.measurements
            .iter()
            .find(|m| m.name == name)
            .map(|m| m.millis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use IncidentStage::*;

    fn incident() -> Incident {
        Incident::open(
            IncidentId::new("inc-1").unwrap(),
            ContainerId::new("payment").unwrap(),
            "payment".into(),
            Severity::Critical,
            "restart loop".into(),
            vec!["exit 1".into(), "exit 1".into()],
            SystemTime::UNIX_EPOCH,
        )
    }

    #[test]
    fn the_happy_path_is_valid_in_order() {
        let mut i = incident();
        for stage in IncidentStage::PIPELINE.into_iter().skip(1) {
            i.advance(stage, SystemTime::UNIX_EPOCH, "").unwrap();
        }
        assert_eq!(i.stage, Recovered);
        assert_eq!(i.timeline.len(), 8);
        assert!(!i.is_open());
    }

    #[test]
    fn execution_needs_approval_first() {
        let mut i = incident();
        assert!(i.advance(Executing, SystemTime::UNIX_EPOCH, "").is_err());
        i.advance(ApprovalRequested, SystemTime::UNIX_EPOCH, "")
            .unwrap();
        assert!(i.advance(Executing, SystemTime::UNIX_EPOCH, "").is_err());
        i.advance(Approved, SystemTime::UNIX_EPOCH, "").unwrap();
        i.advance(Executing, SystemTime::UNIX_EPOCH, "").unwrap();
    }

    #[test]
    fn failed_recovery_can_be_retried_and_closed_incidents_stay_closed() {
        let mut i = incident();
        for s in [
            ApprovalRequested,
            Approved,
            Executing,
            Verifying,
            RecoveryFailed,
        ] {
            i.advance(s, SystemTime::UNIX_EPOCH, "").unwrap();
        }
        i.advance(ApprovalRequested, SystemTime::UNIX_EPOCH, "")
            .unwrap();
        i.advance(Dismissed, SystemTime::UNIX_EPOCH, "").unwrap();
        assert!(
            i.advance(Investigating, SystemTime::UNIX_EPOCH, "")
                .is_err()
        );
    }

    #[test]
    fn evidence_is_deduplicated_and_bounded_and_severity_only_rises() {
        let mut i = incident();
        assert_eq!(i.evidence, ["exit 1"]);
        for n in 0..100 {
            i.add_evidence(format!("line {n}"));
        }
        assert_eq!(i.evidence.len(), Incident::MAX_EVIDENCE);
        assert!(!i.escalate(Severity::Warning));
        assert_eq!(i.severity, Severity::Critical);
    }
}
