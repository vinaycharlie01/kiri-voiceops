//! 24 kHz (Gemini) → 8 kHz (telephone) conversion.
//!
//! The same low-pass decimator as the Twilio adapter; adapters may not
//! depend on each other, so it is repeated here.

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

    fn tone(freq: f64, rate: u32, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| {
                ((2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin() * 10_000.0)
                    as i16
            })
            .collect()
    }

    #[test]
    fn decimates_24k_to_8k() {
        let mut d = ToNarrowband::new(24_000);
        let out = d.process(&tone(1_000.0, 24_000, 2_400));
        assert!((out.len() as i64 - 800).abs() <= 2, "{}", out.len());
        let mut same = ToNarrowband::new(8_000);
        assert_eq!(same.process(&[1, 2, 3]), [1, 2, 3]);
    }
}
