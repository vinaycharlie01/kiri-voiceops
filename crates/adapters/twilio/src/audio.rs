//! Telephony audio: G.711 μ-law (Twilio Media Streams' `audio/x-mulaw`,
//! 8 kHz mono) and the stateful decimator that brings Gemini's 24 kHz
//! output down to 8 kHz without aliasing. Stateful: the filter carries its
//! history across chunks, so chunk boundaries never click.

const BIAS: i32 = 0x84;
const CLIP: i32 = 32_635;

/// One 16-bit sample → one μ-law byte.
pub fn encode_sample(sample: i16) -> u8 {
    let mut s = i32::from(sample);
    let sign = if s < 0 {
        s = -s;
        0x80
    } else {
        0
    };
    s = s.min(CLIP) + BIAS;
    let exponent = (7 - (s >> 7).leading_zeros().saturating_sub(24) as i32).clamp(0, 7);
    let mantissa = (s >> (exponent + 3)) & 0x0F;
    !(sign | (exponent << 4) | mantissa) as u8
}

/// One μ-law byte → one 16-bit sample.
pub fn decode_sample(byte: u8) -> i16 {
    let u = !byte;
    let sign = u & 0x80;
    let exponent = i32::from((u >> 4) & 0x07);
    let mantissa = i32::from(u & 0x0F);
    let magnitude = (((mantissa << 3) + BIAS) << exponent) - BIAS;
    (if sign != 0 { -magnitude } else { magnitude }) as i16
}

pub fn encode(samples: &[i16]) -> Vec<u8> {
    samples.iter().map(|&s| encode_sample(s)).collect()
}

pub fn decode(bytes: &[u8]) -> Vec<i16> {
    bytes.iter().map(|&b| decode_sample(b)).collect()
}

/// Windowed-sinc low-pass taps (Blackman), cutoff as a fraction of the rate.
fn lowpass(taps: usize, cutoff: f64) -> Vec<f32> {
    let m = (taps - 1) as f64;
    let mut h: Vec<f64> = (0..taps)
        .map(|i| {
            let n = i as f64 - m / 2.0;
            let sinc = if n == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * std::f64::consts::PI * cutoff * n).sin() / (std::f64::consts::PI * n)
            };
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / m).cos()
                + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / m).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|x| *x /= sum);
    h.into_iter().map(|x| x as f32).collect()
}

/// Converts any input rate to 8 kHz. Integer ratios (24 k, 16 k, 48 k) use
/// a low-pass FIR then keep every n-th sample; others interpolate linearly
/// after the same low-pass.
#[derive(Debug)]
pub struct ToNarrowband {
    rate: u32,
    taps: Vec<f32>,
    history: Vec<f32>,
    /// Position of the next output sample, in input samples (fractional path).
    phase: f64,
    /// Input samples consumed modulo the factor (integer path).
    offset: usize,
}

impl ToNarrowband {
    pub const OUT_RATE: u32 = 8_000;

    pub fn new(input_rate: u32) -> Self {
        let rate = input_rate.max(Self::OUT_RATE);
        // Pass 3.4 kHz (telephone band), stop by 4 kHz.
        let cutoff = 3_400.0 / f64::from(rate);
        Self {
            rate,
            taps: lowpass(63, cutoff),
            history: Vec::new(),
            phase: 0.0,
            offset: 0,
        }
    }

    pub fn input_rate(&self) -> u32 {
        self.rate
    }

    /// Drops filter state (after a barge-in, the old audio is discarded).
    pub fn reset(&mut self) {
        self.history.clear();
        self.phase = 0.0;
        self.offset = 0;
    }

    pub fn process(&mut self, input: &[i16]) -> Vec<i16> {
        if self.rate == Self::OUT_RATE {
            return input.to_vec();
        }
        let n = self.taps.len();
        if self.history.is_empty() {
            self.history = vec![0.0; n - 1];
        }
        let mut buf = std::mem::take(&mut self.history);
        buf.extend(input.iter().map(|&s| f32::from(s)));
        // filtered[k] is the filter output aligned to input sample k.
        let filtered = |k: usize, buf: &[f32]| -> f32 {
            self.taps
                .iter()
                .zip(&buf[k..k + n])
                .map(|(t, x)| t * x)
                .sum()
        };
        let available = buf.len() + 1 - n;
        let mut out = Vec::with_capacity(available / 2 + 1);
        if self.rate % Self::OUT_RATE == 0 {
            let factor = (self.rate / Self::OUT_RATE) as usize;
            let mut k = (factor - self.offset) % factor;
            while k < available {
                out.push(filtered(k, &buf).round().clamp(-32768.0, 32767.0) as i16);
                k += factor;
            }
            self.offset = (self.offset + available) % factor;
        } else {
            let step = f64::from(self.rate) / f64::from(Self::OUT_RATE);
            while self.phase + 1.0 < available as f64 {
                let i = self.phase.floor() as usize;
                let frac = (self.phase - i as f64) as f32;
                let a = filtered(i, &buf);
                let b = filtered(i + 1, &buf);
                out.push((a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16);
                self.phase += step;
            }
            self.phase -= available as f64;
        }
        self.history = buf.split_off(available);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mulaw_round_trips_within_quantisation() {
        for s in [
            0i16, 1, -1, 100, -100, 1000, -1000, 8000, -8000, 32767, -32768,
        ] {
            let back = decode_sample(encode_sample(s));
            let tolerance = (i32::from(s).abs() / 16).max(8);
            assert!(
                (i32::from(back) - i32::from(s)).abs() <= tolerance,
                "{s} → {back}"
            );
        }
        // Reference values of the G.711 μ-law table.
        assert_eq!(encode_sample(0), 0xFF);
        assert_eq!(decode_sample(0xFF), 0);
        assert_eq!(decode_sample(0x00), -32124);
        assert_eq!(decode_sample(0x80), 32124);
    }

    fn tone(freq: f64, rate: u32, n: usize, start: usize) -> Vec<i16> {
        (start..start + n)
            .map(|i| {
                ((2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin() * 10_000.0)
                    as i16
            })
            .collect()
    }

    fn rms(x: &[i16]) -> f64 {
        (x.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
    }

    #[test]
    fn decimation_keeps_speech_and_removes_what_would_alias() {
        let mut d = ToNarrowband::new(24_000);
        // Fed in uneven chunks: state must carry across them.
        let mut out = Vec::new();
        let mut pos = 0;
        for size in [480, 7, 1000, 333, 2980] {
            out.extend(d.process(&tone(1_000.0, 24_000, size, pos)));
            pos += size;
        }
        assert!(
            (out.len() as i64 - (pos / 3) as i64).abs() <= 2,
            "{} vs {}",
            out.len(),
            pos / 3
        );
        let speech = rms(&out[100..]);
        assert!(speech > 6_000.0, "1 kHz passes: {speech}");

        let mut d = ToNarrowband::new(24_000);
        let aliased = d.process(&tone(6_000.0, 24_000, 4_800, 0));
        assert!(
            rms(&aliased[100..]) < 300.0,
            "6 kHz is filtered: {}",
            rms(&aliased[100..])
        );
    }

    #[test]
    fn non_integer_rates_and_passthrough() {
        let mut d = ToNarrowband::new(44_100);
        let out = d.process(&tone(500.0, 44_100, 4_410, 0));
        assert!((out.len() as i64 - 800).abs() <= 3, "{}", out.len());
        let mut same = ToNarrowband::new(8_000);
        assert_eq!(same.process(&[1, 2, 3]), [1, 2, 3]);
    }
}
