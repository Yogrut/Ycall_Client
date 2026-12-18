//! Second-order Butterworth high-pass filter for DC / infrasonic blocking in
//! the capture pipeline.
//!
//! The microphone stream has a multi-second DC / sub-100 Hz startup transient
//! (observed RMS up to ~0.3 with >90 % of the energy below 100 Hz). The filter
//! sits after the mono mix and optional resampling (i.e. on the 48 kHz mono
//! signal) and before the 960-sample framing.
//!
//! Coefficients are precomputed in `new` from the fixed 48 kHz pipeline rate;
//! only the two state variables change while running. `process` is plain
//! arithmetic in f64 (no allocation, no locks), safe for the audio callback.

/// Default cutoff: ~80 Hz, second-order Butterworth (Q = 1/sqrt(2)).
pub const DEFAULT_CUTOFF_HZ: f64 = 80.0;
/// The filter always runs on the internal 48 kHz mono signal.
pub const FILTER_SAMPLE_RATE: f64 = 48_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HighpassCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

/// RBJ biquad high-pass coefficients for a second-order Butterworth response.
pub fn highpass_coefficients(sample_rate: f64, cutoff_hz: f64) -> HighpassCoeffs {
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let w0 = 2.0 * std::f64::consts::PI * cutoff_hz / sample_rate;
    let (sin_w0, cos_w0) = w0.sin_cos();
    let alpha = sin_w0 / (2.0 * q);
    let a0 = 1.0 + alpha;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha;
    let b0 = (1.0 + cos_w0) * 0.5;
    let b1 = -(1.0 + cos_w0);
    let b2 = (1.0 + cos_w0) * 0.5;
    HighpassCoeffs {
        b0: b0 / a0,
        b1: b1 / a0,
        b2: b2 / a0,
        a1: a1 / a0,
        a2: a2 / a0,
    }
}

/// A second-order Butterworth high-pass biquad (Direct Form II Transposed,
/// f64 coefficients and state; input/output are f32 pipeline samples).
#[derive(Clone, Debug)]
pub struct HighpassFilter {
    coeffs: HighpassCoeffs,
    s1: f64,
    s2: f64,
}

impl HighpassFilter {
    pub fn new(sample_rate: f64, cutoff_hz: f64) -> Self {
        Self {
            coeffs: highpass_coefficients(sample_rate, cutoff_hz),
            s1: 0.0,
            s2: 0.0,
        }
    }

    /// Butterworth 80 Hz high-pass on the 48 kHz internal rate.
    pub fn for_pipeline() -> Self {
        Self::new(FILTER_SAMPLE_RATE, DEFAULT_CUTOFF_HZ)
    }

    pub fn coefficients(&self) -> HighpassCoeffs {
        self.coeffs
    }

    /// One sample. Allocation-free, lock-free; designed for the audio callback.
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        let x = f64::from(input);
        let y = self.coeffs.b0 * x + self.s1;
        self.s1 = self.coeffs.b1 * x - self.coeffs.a1 * y + self.s2;
        self.s2 = self.coeffs.b2 * x - self.coeffs.a2 * y;
        y as f32
    }

    pub fn reset(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }
}

impl Default for HighpassFilter {
    fn default() -> Self {
        Self::for_pipeline()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amplitude_at(samples: &[f32], rate: f64, freq: f64) -> f64 {
        // The slice must span an integer number of periods of `freq`; phase is
        // relative to the slice start.
        let w = 2.0 * std::f64::consts::PI * freq / rate;
        let mut sin_sum = 0.0f64;
        let mut cos_sum = 0.0f64;
        for (i, &sample) in samples.iter().enumerate() {
            let phase = w * i as f64;
            sin_sum += f64::from(sample) * phase.sin();
            cos_sum += f64::from(sample) * phase.cos();
        }
        2.0 * (sin_sum * sin_sum + cos_sum * cos_sum).sqrt() / samples.len() as f64
    }

    #[test]
    fn highpass_attenuates_dc_and_5hz_over_40db_and_keeps_1khz_within_half_db() {
        let fs = 48_000usize;
        let total = fs * 3;
        let mut filter = HighpassFilter::for_pipeline();
        let input: Vec<f32> = (0..total)
            .map(|i| {
                let t = i as f64 / fs as f64;
                let two_pi_t = 2.0 * std::f64::consts::PI * t;
                (0.5 * (two_pi_t * 1000.0).sin() + 0.3 + 0.3 * (two_pi_t * 5.0).sin()) as f32
            })
            .collect();
        let output: Vec<f32> = input.iter().map(|&x| filter.process(x)).collect();

        // Steady state: discard the first second, analyse the next two seconds
        // (integer numbers of periods for 5 Hz and 1 kHz).
        let start = fs;
        let segment = &output[start..start + 2 * fs];
        let dc_out = segment.iter().map(|&x| f64::from(x)).sum::<f64>() / segment.len() as f64;
        let dc_db = 20.0 * (dc_out.abs() / 0.3).log10();
        let five_hz = amplitude_at(segment, fs as f64, 5.0);
        let five_db = 20.0 * (five_hz / 0.3).log10();
        let one_khz = amplitude_at(segment, fs as f64, 1000.0);
        let gain_db = 20.0 * (one_khz / 0.5).log10();
        eprintln!("highpass: DC {dc_db:.1} dB, 5 Hz {five_db:.1} dB, 1 kHz gain {gain_db:+.3} dB");
        assert!(dc_db < -40.0, "DC attenuation only {dc_db:.1} dB");
        assert!(five_db < -40.0, "5 Hz attenuation only {five_db:.1} dB");
        assert!(
            gain_db.abs() < 0.5,
            "1 kHz gain {gain_db:+.3} dB outside ±0.5 dB"
        );
    }

    #[test]
    fn unit_step_decays_to_zero_quickly_without_diverging() {
        let fs = 48_000usize;
        let mut filter = HighpassFilter::for_pipeline();
        let step = 480usize; // 10 ms of silence, then a unit step.
        let total = fs; // 1 s
        let out: Vec<f32> = (0..total)
            .map(|i| filter.process(if i >= step { 1.0 } else { 0.0 }))
            .collect();

        // The filter initially passes the step (edge), then blocks the DC.
        let early_max = out[step..step + 240]
            .iter()
            .fold(0.0f32, |acc, &x| acc.max(x.abs()));
        assert!(early_max > 0.8, "step edge not passed: {early_max}");

        // Find when the output has settled to near zero and stays there.
        let settle = (step..total)
            .find(|&i| out[i..].iter().all(|x| x.abs() < 0.01))
            .expect("output never settled");
        let settle_ms = (settle - step) as f64 / fs as f64 * 1000.0;
        let peak = out.iter().fold(0.0f32, |acc, &x| acc.max(x.abs()));
        let tail_max = out[total - 2_400..]
            .iter()
            .fold(0.0f32, |acc, &x| acc.max(x.abs()));
        eprintln!(
            "highpass step: early_max {early_max:.3}, settle {settle_ms:.1} ms, peak {peak:.3}, tail_max {tail_max:.6}"
        );
        assert!(settle_ms < 100.0, "step settled too slowly: {settle_ms} ms");
        assert!(tail_max < 0.001, "tail did not converge: {tail_max}");
        assert!(peak < 1.5, "divergent overshoot: peak {peak}");
    }
}
