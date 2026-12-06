//! Outbound calls to the infrastructure owner.

use std::fmt;
use std::time::SystemTime;

pub use super::ids::CallId;
use super::ids::IncidentId;

/// A phone number in E.164 form (`+` and 8–15 digits). Validated, so it can
/// go into a provider request without escaping concerns.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PhoneNumber(String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidPhoneNumber;

impl fmt::Display for InvalidPhoneNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an international (E.164) phone number, e.g. +919876543210")
    }
}

impl std::error::Error for InvalidPhoneNumber {}

impl PhoneNumber {
    /// Accepts spaces, dashes and parentheses for readability; stores `+digits`.
    pub fn parse(raw: &str) -> Result<Self, InvalidPhoneNumber> {
        let raw = raw.trim();
        let rest = raw.strip_prefix('+').ok_or(InvalidPhoneNumber)?;
        let mut digits = String::new();
        for c in rest.chars() {
            match c {
                '0'..='9' => digits.push(c),
                ' ' | '-' | '(' | ')' | '.' => {}
                _ => return Err(InvalidPhoneNumber),
            }
        }
        if !(8..=15).contains(&digits.len()) || digits.starts_with('0') {
            return Err(InvalidPhoneNumber);
        }
        Ok(Self(format!("+{digits}")))
    }

    pub fn as_e164(&self) -> &str {
        &self.0
    }

    /// For display and logs: `+91******3210`.
    pub fn masked(&self) -> String {
        let s = &self.0;
        let keep_start = 3.min(s.len());
        let keep_end = 4.min(s.len().saturating_sub(keep_start));
        format!(
            "{}{}{}",
            &s[..keep_start],
            "*".repeat(s.len() - keep_start - keep_end),
            &s[s.len() - keep_end..]
        )
    }
}

/// Never prints the full number.
impl fmt::Debug for PhoneNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PhoneNumber({})", self.masked())
    }
}

/// A call's state, as the provider reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallStatus {
    /// Asked for; the provider has not accepted it yet.
    Requested,
    Queued,
    Ringing,
    /// Answered: only a provider callback or the media stream sets this.
    InProgress,
    Completed,
    Busy,
    NoAnswer,
    Canceled,
    Failed(String),
}

impl CallStatus {
    /// Parses Twilio-style status words.
    pub fn parse(word: &str) -> Self {
        match word {
            "queued" | "initiated" => Self::Queued,
            "ringing" => Self::Ringing,
            "in-progress" | "answered" => Self::InProgress,
            "completed" => Self::Completed,
            "busy" => Self::Busy,
            "no-answer" => Self::NoAnswer,
            "canceled" => Self::Canceled,
            "requested" => Self::Requested,
            other => Self::Failed(other.to_owned()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Requested => "requested".into(),
            Self::Queued => "queued".into(),
            Self::Ringing => "ringing".into(),
            Self::InProgress => "in-progress".into(),
            Self::Completed => "completed".into(),
            Self::Busy => "busy".into(),
            Self::NoAnswer => "no-answer".into(),
            Self::Canceled => "canceled".into(),
            Self::Failed(r) => format!("failed: {r}"),
        }
    }

    /// The call is over.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Busy | Self::NoAnswer | Self::Canceled | Self::Failed(_)
        )
    }

    /// Over without the owner having answered: worth a retry.
    pub fn is_unreached(&self) -> bool {
        matches!(self, Self::Busy | Self::NoAnswer | Self::Failed(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallRecord {
    pub id: CallId,
    pub incident_id: Option<IncidentId>,
    pub attempt: u32,
    pub to_masked: String,
    pub provider_call_id: Option<String>,
    pub status: CallStatus,
    pub requested_at: SystemTime,
    /// The provider accepted the call request.
    pub placed_at: Option<SystemTime>,
    pub answered_at: Option<SystemTime>,
    /// The bidirectional audio stream connected.
    pub stream_started_at: Option<SystemTime>,
    pub first_response_at: Option<SystemTime>,
    pub ended_at: Option<SystemTime>,
    pub failure: Option<String>,
}

impl CallRecord {
    pub fn duration_secs(&self, now: SystemTime) -> Option<u64> {
        let start = self.answered_at?;
        let end = self.ended_at.unwrap_or(now);
        end.duration_since(start).ok().map(|d| d.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn international_numbers_parse_and_mask() {
        let n = PhoneNumber::parse("+91 98765-43210").unwrap();
        assert_eq!(n.as_e164(), "+919876543210");
        assert_eq!(n.masked(), "+91******3210");
        assert!(!format!("{n:?}").contains("98765"));
        assert!(PhoneNumber::parse("+1 (415) 555-0100").is_ok());
        for bad in [
            "919876543210",
            "+12",
            "+0123456789",
            "+91abc",
            "+1234567890123456",
        ] {
            assert!(PhoneNumber::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn provider_statuses_classify() {
        assert!(CallStatus::parse("no-answer").is_unreached());
        assert!(CallStatus::parse("busy").is_final());
        assert!(!CallStatus::parse("completed").is_unreached());
        assert_eq!(CallStatus::parse("in-progress"), CallStatus::InProgress);
    }
}
