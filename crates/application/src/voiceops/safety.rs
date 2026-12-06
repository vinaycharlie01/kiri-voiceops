//! ApprovalService and the authorization layer.
//!
//! The voice model can only *ask*. Every rule is enforced here, in Rust:
//! supported and allowed operation, the container exists (resolved to
//! exactly one), restrictions (configured, global and the incident's own,
//! whichever channel set them), the requester's role (and, for
//! destructive operations by phone, the owner PIN on the keypad), the
//! container's state, a pending approval
//! bound to this conversation, the owner's answer heard *after* the
//! read-back and classified here (not by the model), expiry, and one
//! execution per approval.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use kai_domain::voiceops::{
    ApprovalId, ApprovalRequest, ApprovalStatus, AuditKind, Channel, ConversationId, Correlation,
    DependencyHealth, IncidentId, Operation, Restriction, RestrictionKind, Role, dependencies_of,
    name_matches, name_matches_strictly,
};
use kai_domain::{Container, ContainerRuntime};

use super::config::VoiceOpsConfig;
use super::records::Records;

/// The owner's answer to a read-back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    Affirmative,
    Negative,
    Ambiguous,
}

const YES: [&str; 30] = [
    "yes",
    "yeah",
    "yep",
    "yup",
    "ya",
    "sure",
    "ok",
    "okay",
    "approve",
    "approved",
    "confirm",
    "confirmed",
    "proceed",
    "go",
    "haudu",
    "houdu",
    "howdu",
    "hoon",
    "hu",
    "sari",
    "saari",
    "maadi",
    "maadu",
    "madi",
    "madu",
    "aagli",
    "agli",
    "ಹೌದು",
    "ಸರಿ",
    "ಮಾಡಿ",
];
const YES_EXTRA: [&str; 3] = ["ಮಾಡು", "ಆಗಲಿ", "ಓಕೆ"];
const NO: [&str; 16] = [
    "no",
    "nope",
    "not",
    "dont",
    "don't",
    "stop",
    "cancel",
    "wait",
    "hold",
    "never",
    "beda",
    "bedaa",
    "illa",
    "ಬೇಡ",
    "ಇಲ್ಲ",
    "ನಿಲ್ಲಿಸಿ",
];

/// Classifies what the owner said after a read-back. Kannada, English and
/// mixed. Anything with a "no" in it, both, or neither is not a yes.
pub fn classify(utterance: &str) -> Confirmation {
    let lower = utterance.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let negative = words.iter().any(|w| {
        NO.contains(w) || w.ends_with("beda") || w.ends_with("bedaa") || w.ends_with("ಬೇಡ")
    }) || lower.contains("go back");
    let affirmative = words
        .iter()
        .any(|w| YES.contains(w) || YES_EXTRA.contains(w))
        || lower.contains("go ahead")
        || lower.contains("do it");
    match (affirmative, negative) {
        (true, false) => Confirmation::Affirmative,
        (false, true) => Confirmation::Negative,
        _ => Confirmation::Ambiguous,
    }
}

/// Who is asking, for every safety decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requester {
    pub conversation: ConversationId,
    pub channel: Channel,
    pub incident: Option<IncidentId>,
    /// Who is on the channel (from configuration, per channel).
    pub role: Role,
}

/// The result of a PIN typed on the keypad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinOutcome {
    Approved(ApprovalRequest),
    Wrong {
        attempts_left: u32,
    },
    /// Too many wrong entries: the approval is denied.
    Locked,
}

pub struct Guard {
    records: Arc<Records>,
    runtime: Arc<dyn ContainerRuntime>,
    config: VoiceOpsConfig,
    pin_failures: Mutex<HashMap<ApprovalId, u32>>,
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guard").finish_non_exhaustive()
    }
}

impl Guard {
    pub fn new(
        records: Arc<Records>,
        runtime: Arc<dyn ContainerRuntime>,
        config: VoiceOpsConfig,
    ) -> Self {
        Self {
            records,
            runtime,
            config,
            pin_failures: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `who` may ask for `op` at all, and whether only the owner
    /// PIN can approve it. Destructive operations by phone always need the
    /// PIN; so does anything above the phone's role (the PIN proves the
    /// owner is on the line). Below the role elsewhere, or a viewer: refused.
    pub fn authorize(&self, who: &Requester, op: Operation) -> Result<bool, String> {
        let required = self.config.required_role(op);
        if who.role == Role::Viewer {
            return Err(format!(
                "this {} conversation has the viewer role: it may investigate, not change anything",
                who.channel.label()
            ));
        }
        let needs_pin =
            who.channel == Channel::Phone && (op.is_destructive() || who.role < required);
        if needs_pin {
            if self.config.owner_pin.is_none() {
                return Err(format!(
                    "{op} needs the {required} role, proven on the phone with the owner PIN, and no owner PIN is configured (KIRI_OWNER_PIN); it can be done from the desktop app"
                ));
            }
            return Ok(true);
        }
        if who.role < required {
            return Err(format!(
                "{op} needs the {required} role; this {} conversation has {}",
                who.channel.label(),
                who.role
            ));
        }
        Ok(false)
    }

    /// What else an action on `container` touches: running services that
    /// depend on it, and unhealthy services it depends on. For read-backs.
    pub fn impact(&self, op: Operation, container: &Container) -> Vec<String> {
        let Ok(all) = self.runtime.list_containers(true) else {
            return Vec::new();
        };
        let deps = dependencies_of(container, &all);
        let mut notes = Vec::new();
        let down: Vec<&str> = deps
            .running_downstream()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        if !down.is_empty() {
            notes.push(match op {
                Operation::Stop => format!(
                    "Stopping it will break {}, which depend on it.",
                    down.join(" and ")
                ),
                _ if down.len() == 1 => format!(
                    "{} depends on it and may lose its connection for a moment.",
                    down[0]
                ),
                _ => format!(
                    "{} depend on it and may lose their connection for a moment.",
                    down.join(" and ")
                ),
            });
        }
        // Only a (re)start is expected to fix something.
        for up in deps.unhealthy_upstream().into_iter().filter(|_| op != Operation::Stop) {
            notes.push(format!(
                "It depends on {}, which is {}, so this may not fix it.",
                up.name,
                DependencyHealth::of(up).label()
            ));
        }
        notes
    }

    fn correlation(&self, who: &Requester, approval: Option<&ApprovalId>) -> Correlation {
        Correlation {
            incident_id: who.incident.clone(),
            conversation_id: Some(who.conversation.clone()),
            approval_id: approval.cloned(),
            call_id: None,
        }
    }

    /// The one container a spoken name means; an error lists candidates.
    pub fn resolve(&self, target: &str) -> Result<Container, String> {
        let all = self
            .runtime
            .list_containers(true)
            .map_err(|e| format!("cannot list containers: {e}"))?;
        if let Some(c) = all
            .iter()
            .find(|c| c.name == target || c.id.as_str() == target || c.id.short() == target)
        {
            return Ok(c.clone());
        }
        let matches: Vec<&Container> = all
            .iter()
            .filter(|c| name_matches_strictly(target, &c.name, &c.image))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!(
                "no container matches \"{target}\". Containers: {}",
                all.iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            many => Err(format!(
                "\"{target}\" is ambiguous: {}. Ask which one.",
                many.iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Why `op` on `container` is not allowed for this requester, if it isn't.
    pub fn refusal(
        &self,
        op: Operation,
        container: &Container,
        incident: Option<&IncidentId>,
    ) -> Option<String> {
        if !self.config.allowed_operations.contains(&op) {
            return Some(format!("the {op} operation is disabled by configuration"));
        }
        if let Some(p) = self
            .config
            .protected_containers
            .iter()
            .find(|p| name_matches(p, &container.name, &container.image))
        {
            return Some(format!(
                "{} is protected by configuration (\"{p}\")",
                container.name
            ));
        }
        for r in self.records.restrictions_for(incident) {
            if r.kind.blocks(op, &container.name, &container.image) {
                return Some(format!(
                    "blocked by the owner's restriction: {} (set by {})",
                    r.kind.describe(),
                    r.source
                ));
            }
        }
        if let Err(e) = container.check(op.action()) {
            return Some(e.to_string());
        }
        None
    }

    /// Records a restriction. Adding one only ever makes things safer, so
    /// any channel may; lifting one is a desktop-only action.
    pub fn add_restriction(&self, who: &Requester, kind: RestrictionKind) -> Restriction {
        let r = Restriction {
            id: self.records.new_restriction_id(),
            incident_id: who.incident.clone(),
            kind,
            created_at: self.records.now(),
            source: format!("{} conversation", who.channel.label()),
            active: true,
        };
        self.records.insert_restriction(r.clone());
        self.records.audit(
            AuditKind::RestrictionAdded,
            self.correlation(who, None),
            r.kind.describe(),
        );
        r
    }

    /// Asks for an approval. Validates everything that can be validated
    /// before the owner answers; a previous pending approval in the same
    /// conversation is cancelled, so an earlier "yes" can never carry over.
    pub fn request(
        &self,
        who: &Requester,
        op: Operation,
        target: &str,
    ) -> Result<ApprovalRequest, String> {
        let container = self.resolve(target)?;
        let requires_owner_pin = match self.authorize(who, op) {
            Ok(p) => p,
            Err(why) => {
                self.records.audit(
                    AuditKind::ActionRefused,
                    self.correlation(who, None),
                    format!("{op} {}: {why}", container.name),
                );
                return Err(why);
            }
        };
        if let Some(why) = self.refusal(op, &container, who.incident.as_ref()) {
            self.records.audit(
                AuditKind::ActionRefused,
                self.correlation(who, None),
                format!("{op} {}: {why}", container.name),
            );
            return Err(why);
        }
        let now = self.records.now();
        self.records.update_approvals_where(
            |a| a.conversation_id == who.conversation && a.status == ApprovalStatus::Pending,
            |a| {
                a.status = ApprovalStatus::Cancelled;
                a.decided_at = Some(now);
                a.confirmation_context
                    .push_str(" [superseded by a newer request]");
            },
        );
        let protected: Vec<String> = self
            .records
            .restrictions_for(who.incident.as_ref())
            .iter()
            .filter_map(|r| match &r.kind {
                RestrictionKind::ProtectContainer(t) => Some(t.clone()),
                _ => None,
            })
            .chain(self.config.protected_containers.iter().cloned())
            .collect();
        let mut readback = format!("I am going to {op} {} only.", container.name);
        if !protected.is_empty() {
            readback.push_str(&format!(
                " {} will not be modified.",
                protected.join(" and ")
            ));
        }
        for note in self.impact(op, &container) {
            readback.push(' ');
            readback.push_str(&note);
        }
        if requires_owner_pin {
            readback.push_str(
                " This needs the owner: type the owner PIN on the keypad, then the hash key.",
            );
        } else {
            readback.push_str(" Do you approve?");
        }
        let approval = ApprovalRequest {
            id: self.records.new_approval_id(),
            incident_id: who.incident.clone(),
            conversation_id: who.conversation.clone(),
            channel: who.channel,
            operation: op,
            target_id: container.id.clone(),
            target_name: container.name.clone(),
            requested_at: now,
            expires_at: now + self.config.approval_ttl,
            status: ApprovalStatus::Pending,
            decided_at: None,
            readback: readback.clone(),
            confirmation_context: String::new(),
            requires_owner_pin,
        };
        self.records.insert_approval(approval.clone());
        self.records.audit(
            AuditKind::ApprovalRequested,
            self.correlation(who, Some(&approval.id)),
            readback,
        );
        Ok(approval)
    }

    /// Decides a pending approval from the owner's answer. `answer` is what
    /// was heard after the read-back (or "keypad 1", "desktop button").
    pub fn decide(
        &self,
        who: &Requester,
        id: &ApprovalId,
        answer: Confirmation,
        heard: &str,
    ) -> Result<ApprovalRequest, String> {
        let now = self.records.now();
        let current = self
            .records
            .approval(id)
            .ok_or_else(|| format!("no approval {id}"))?;
        if current.conversation_id != who.conversation {
            self.records.audit(
                AuditKind::SecurityRejected,
                self.correlation(who, Some(id)),
                "approval belongs to another conversation",
            );
            return Err("that approval belongs to another conversation; request a new one".into());
        }
        match current.status {
            ApprovalStatus::Pending => {}
            ApprovalStatus::Approved => return Ok(current),
            other => {
                return Err(format!(
                    "that approval is {}; request a new one",
                    other.label()
                ));
            }
        }
        let (updated, _) = self
            .records
            .update_approval(id, |a| {
                a.confirmation_context =
                    format!("heard: \"{}\"", heard.chars().take(200).collect::<String>());
                a.decided_at = Some(now);
                a.status = if a.is_expired(now) {
                    ApprovalStatus::Expired
                } else {
                    match answer {
                        // Only the PIN approves these; a "yes" leaves it pending.
                        Confirmation::Affirmative if a.requires_owner_pin => {
                            a.confirmation_context
                                .push_str(" [a yes is not enough: owner PIN required]");
                            a.decided_at = None;
                            ApprovalStatus::Pending
                        }
                        Confirmation::Affirmative => ApprovalStatus::Approved,
                        Confirmation::Negative => ApprovalStatus::Denied,
                        Confirmation::Ambiguous => {
                            a.decided_at = None;
                            ApprovalStatus::Pending
                        }
                    }
                };
            })
            .ok_or_else(|| format!("no approval {id}"))?;
        if updated.status != ApprovalStatus::Pending {
            self.records.audit(
                AuditKind::ApprovalDecided,
                self.correlation(who, Some(id)),
                format!(
                    "{} {}: {} ({})",
                    updated.operation,
                    updated.target_name,
                    updated.status.label(),
                    updated.confirmation_context
                ),
            );
        }
        match updated.status {
            ApprovalStatus::Approved | ApprovalStatus::Denied | ApprovalStatus::Pending => {
                Ok(updated)
            }
            ApprovalStatus::Expired => {
                Err("the approval expired; read the operation back again and ask once more".into())
            }
            other => Err(format!("approval is {}", other.label())),
        }
    }

    /// Approved → Executing, once. Everything is re-checked against the
    /// container as it is now: a restriction set after the approval wins.
    pub fn begin_execution(
        &self,
        who: &Requester,
        id: &ApprovalId,
    ) -> Result<(ApprovalRequest, Container), String> {
        let a = self
            .records
            .approval(id)
            .ok_or_else(|| format!("no approval {id}"))?;
        if a.conversation_id != who.conversation {
            return Err("that approval belongs to another conversation".into());
        }
        match a.status {
            ApprovalStatus::Approved => {}
            ApprovalStatus::Executing | ApprovalStatus::Executed => {
                return Err(format!(
                    "{} {} was already executed for this approval; it will not be repeated",
                    a.operation, a.target_name
                ));
            }
            ApprovalStatus::Pending => return Err("the owner has not approved yet".into()),
            other => return Err(format!("approval is {}", other.label())),
        }
        let now = self.records.now();
        if now >= a.expires_at + self.config.approval_ttl {
            self.records
                .update_approval(id, |a| a.status = ApprovalStatus::Expired);
            return Err("the approval is too old to act on; ask again".into());
        }
        let container = self
            .runtime
            .container(&a.target_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{} no longer exists", a.target_name))?;
        if let Some(why) = self.refusal(a.operation, &container, a.incident_id.as_ref()) {
            self.records.update_approval(id, |x| {
                x.status = ApprovalStatus::Cancelled;
                x.confirmation_context
                    .push_str(&format!(" [refused at execution: {why}]"));
            });
            return Err(why);
        }
        // Compare-and-set under the records lock: a concurrent caller loses.
        let (a, won) = self
            .records
            .update_approval(id, |x| {
                if x.status == ApprovalStatus::Approved {
                    x.status = ApprovalStatus::Executing;
                    true
                } else {
                    false
                }
            })
            .ok_or_else(|| format!("no approval {id}"))?;
        if !won {
            return Err("this approval is already being executed".into());
        }
        Ok((a, container))
    }

    /// The owner typed a PIN for a pending approval that needs it.
    /// Constant-time comparison; too many wrong entries deny the approval.
    /// The PIN itself is never logged or recorded.
    pub fn verify_owner_pin(
        &self,
        who: &Requester,
        id: &ApprovalId,
        entered: &str,
    ) -> Result<PinOutcome, String> {
        let a = self
            .records
            .approval(id)
            .ok_or_else(|| format!("no approval {id}"))?;
        if a.conversation_id != who.conversation {
            return Err("that approval belongs to another conversation".into());
        }
        if !a.requires_owner_pin || a.status != ApprovalStatus::Pending {
            return Err("no approval is waiting for the owner PIN".into());
        }
        let pin = self
            .config
            .owner_pin
            .as_ref()
            .ok_or("no owner PIN is configured")?;
        let now = self.records.now();
        if a.is_expired(now) {
            self.records
                .update_approval(id, |x| x.status = ApprovalStatus::Expired);
            return Err("the approval expired; ask again".into());
        }
        if pin.matches(entered) {
            let (updated, _) = self
                .records
                .update_approval(id, |x| {
                    x.status = ApprovalStatus::Approved;
                    x.decided_at = Some(now);
                    x.confirmation_context = "owner PIN verified on the keypad".into();
                })
                .ok_or_else(|| format!("no approval {id}"))?;
            self.records.audit(
                AuditKind::ApprovalDecided,
                self.correlation(who, Some(id)),
                format!(
                    "{} {}: approved with the owner PIN",
                    updated.operation, updated.target_name
                ),
            );
            return Ok(PinOutcome::Approved(updated));
        }
        let failures = {
            let mut f = self.pin_failures.lock().unwrap_or_else(|e| e.into_inner());
            let n = f.entry(id.clone()).or_insert(0);
            *n += 1;
            *n
        };
        let max = self.config.max_pin_attempts;
        self.records.audit(
            AuditKind::SecurityRejected,
            self.correlation(who, Some(id)),
            format!(
                "wrong owner PIN for {} {} ({failures} of {max})",
                a.operation, a.target_name
            ),
        );
        if failures >= max {
            self.records.update_approval(id, |x| {
                x.status = ApprovalStatus::Denied;
                x.decided_at = Some(now);
                x.confirmation_context = format!("denied after {failures} wrong owner PINs");
            });
            self.records.audit(
                AuditKind::ApprovalDecided,
                self.correlation(who, Some(id)),
                format!(
                    "{} {}: denied (wrong owner PIN)",
                    a.operation, a.target_name
                ),
            );
            return Ok(PinOutcome::Locked);
        }
        Ok(PinOutcome::Wrong {
            attempts_left: max - failures,
        })
    }

    pub fn finish_execution(&self, id: &ApprovalId) {
        self.records
            .update_approval(id, |a| a.status = ApprovalStatus::Executed);
    }

    /// The conversation ended: its pending approvals are cancelled.
    /// Approved-but-not-started ones are cancelled too (never run later
    /// without the owner on the line). Executing ones are left to finish.
    pub fn conversation_ended(&self, conversation: &ConversationId) -> Vec<ApprovalRequest> {
        let now = self.records.now();
        self.records.update_approvals_where(
            |a| {
                &a.conversation_id == conversation
                    && matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Approved)
            },
            |a| {
                a.status = ApprovalStatus::Cancelled;
                a.decided_at = Some(now);
                a.confirmation_context
                    .push_str(" [conversation ended before execution]");
            },
        )
    }

    /// The newest pending approval of a conversation (keypad answers).
    pub fn pending_for(&self, conversation: &ConversationId) -> Option<ApprovalRequest> {
        self.records
            .approvals()
            .into_iter()
            .find(|a| &a.conversation_id == conversation && a.status == ApprovalStatus::Pending)
    }

    /// At startup: approvals left pending or approved by a previous run can
    /// never be acted on (their conversations are gone).
    pub fn expire_stale(&self, now: SystemTime) -> usize {
        self.records
            .update_approvals_where(
                |a| matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Approved),
                |a| {
                    a.status = ApprovalStatus::Cancelled;
                    a.decided_at = Some(now);
                    a.confirmation_context.push_str(" [Kiri restarted]");
                },
            )
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_answers_in_kannada_english_and_mixed() {
        for yes in [
            "Yes",
            "yes, go ahead",
            "Haudu",
            "houdu maadi",
            "sari",
            "ಹೌದು",
            "ok restart it",
            "approve",
        ] {
            assert_eq!(classify(yes), Confirmation::Affirmative, "{yes}");
        }
        for no in [
            "No",
            "don't",
            "beda",
            "restart maadbeda",
            "ಬೇಡ",
            "illa",
            "cancel that",
            "wait",
        ] {
            assert_eq!(classify(no), Confirmation::Negative, "{no}");
        }
    }

    #[test]
    fn anything_unclear_is_not_a_yes() {
        for unclear in [
            "",
            "hmm",
            "what?",
            "yes no",
            "maybe later",
            "yes but wait",
            "restart payment",
        ] {
            assert_eq!(classify(unclear), Confirmation::Ambiguous, "{unclear}");
        }
    }
}
