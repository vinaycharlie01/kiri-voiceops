//! What an incident cost to handle: measured usage (connected call time,
//! audio sent to and received from the voice model, tool calls) and an
//! estimate from configured rates. Usage is measured, never guessed; the
//! money is an estimate because it depends on the provider's price list.

use std::fmt;

/// Measured while conversations about an incident run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IncidentUsage {
    /// Phone conversations' connected time.
    pub call_connected_ms: u64,
    /// Audio streamed to the voice model (the owner, or silence on the line).
    pub model_audio_in_ms: u64,
    /// Audio the voice model spoke.
    pub model_audio_out_ms: u64,
    pub conversations: u32,
    pub tool_calls: u32,
}

impl IncidentUsage {
    pub fn add(&mut self, other: &IncidentUsage) {
        self.call_connected_ms += other.call_connected_ms;
        self.model_audio_in_ms += other.model_audio_in_ms;
        self.model_audio_out_ms += other.model_audio_out_ms;
        self.conversations += other.conversations;
        self.tool_calls += other.tool_calls;
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Prices per minute, from `KIRI_COST_*`. Zero means "free" (a self-hosted
/// PBX) or "not configured".
#[derive(Clone, Debug, PartialEq)]
pub struct CostRates {
    pub currency: String,
    pub telephony_per_min: f64,
    pub model_audio_in_per_min: f64,
    pub model_audio_out_per_min: f64,
}

impl Default for CostRates {
    fn default() -> Self {
        Self {
            currency: "USD".into(),
            telephony_per_min: 0.0,
            model_audio_in_per_min: 0.0,
            model_audio_out_per_min: 0.0,
        }
    }
}

impl CostRates {
    pub fn configured(&self) -> bool {
        self.telephony_per_min > 0.0
            || self.model_audio_in_per_min > 0.0
            || self.model_audio_out_per_min > 0.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CostEstimate {
    pub usage: IncidentUsage,
    pub currency: String,
    pub telephony: f64,
    pub model: f64,
    pub total: f64,
    pub rates_configured: bool,
}

fn minutes(ms: u64) -> f64 {
    ms as f64 / 60_000.0
}

impl CostEstimate {
    pub fn new(usage: IncidentUsage, rates: &CostRates) -> Self {
        let telephony = minutes(usage.call_connected_ms) * rates.telephony_per_min;
        let model = minutes(usage.model_audio_in_ms) * rates.model_audio_in_per_min
            + minutes(usage.model_audio_out_ms) * rates.model_audio_out_per_min;
        Self {
            usage,
            currency: rates.currency.clone(),
            telephony,
            model,
            total: telephony + model,
            rates_configured: rates.configured(),
        }
    }

    /// "≈ 0.042 USD (phone 2.0 min: 0.000, voice model 1.9 min in / 1.1 min out: 0.042)"
    pub fn describe(&self) -> String {
        let u = &self.usage;
        let usage = format!(
            "phone {:.1} min, voice model {:.1} min in / {:.1} min out, {} tool calls",
            minutes(u.call_connected_ms),
            minutes(u.model_audio_in_ms),
            minutes(u.model_audio_out_ms),
            u.tool_calls
        );
        if self.rates_configured {
            format!(
                "≈ {:.3} {} (phone {:.3} + voice model {:.3}); {usage}",
                self.total, self.currency, self.telephony, self.model
            )
        } else {
            format!("{usage} (set KIRI_COST_* rates for a money estimate)")
        }
    }
}

impl fmt::Display for CostEstimate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_from_measured_minutes() {
        let usage = IncidentUsage {
            call_connected_ms: 120_000,
            model_audio_in_ms: 120_000,
            model_audio_out_ms: 60_000,
            conversations: 1,
            tool_calls: 5,
        };
        let rates = CostRates {
            currency: "USD".into(),
            telephony_per_min: 0.01,
            model_audio_in_per_min: 0.005,
            model_audio_out_per_min: 0.02,
        };
        let e = CostEstimate::new(usage, &rates);
        assert!((e.telephony - 0.02).abs() < 1e-9);
        assert!((e.model - 0.03).abs() < 1e-9);
        assert!((e.total - 0.05).abs() < 1e-9);
        assert!(e.describe().starts_with("≈ 0.050 USD"));
        let free = CostEstimate::new(usage, &CostRates::default());
        assert!(free.describe().contains("set KIRI_COST_"));
    }

    #[test]
    fn usage_adds_up() {
        let mut a = IncidentUsage::default();
        assert!(a.is_empty());
        a.add(&IncidentUsage {
            tool_calls: 2,
            conversations: 1,
            ..Default::default()
        });
        a.add(&IncidentUsage {
            tool_calls: 3,
            conversations: 1,
            ..Default::default()
        });
        assert_eq!((a.tool_calls, a.conversations), (5, 2));
    }
}
