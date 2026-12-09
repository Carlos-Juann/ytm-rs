//! Bass, mids and treble: a 3-band tone control on everything the app plays, after the
//! equalizer. Bass is a low shelf, mids a peaking band and treble a high shelf, each at a
//! frequency the listener can move (the defaults are the usual ones for these controls).
//!
//! Like the equalizer, the UI sets `ToneParams` (atomics, so the device's thread never
//! waits on a lock), gains and frequencies glide to new settings rather than jump, and
//! with every band at 0 dB the samples pass through untouched.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};

pub const MAX_DB: f32 = 12.0;

/// The bands, low to high.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Band {
    Bass,
    Mid,
    Treble,
}

impl Band {
    pub const ALL: [Band; 3] = [Band::Bass, Band::Mid, Band::Treble];

    /// The usual centre (mids) or corner (bass, treble), in Hz.
    pub const fn default_hz(self) -> f32 {
        match self {
            Band::Bass => 100.0,
            Band::Mid => 1000.0,
            Band::Treble => 10_000.0,
        }
    }

    /// How far the listener can move it, in Hz.
    pub const fn range_hz(self) -> (f32, f32) {
        match self {
            Band::Bass => (20.0, 500.0),
            Band::Mid => (200.0, 5000.0),
            Band::Treble => (2000.0, 16_000.0),
        }
    }
}

/// Each band's gain (dB) and frequency (Hz), in `Band::ALL` order.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    pub gains: [f32; 3],
    pub freqs: [f32; 3],
}

impl Default for Settings {
    fn default() -> Self {
        Self { gains: [0.0; 3], freqs: Band::ALL.map(Band::default_hz) }
    }
}

impl Settings {
    /// Gains and frequencies kept within their ranges (a broken saved value goes back to
    /// its default).
    pub fn clamped(mut self) -> Self {
        for (i, b) in Band::ALL.into_iter().enumerate() {
            self.gains[i] = if self.gains[i].is_finite() { self.gains[i].clamp(-MAX_DB, MAX_DB) } else { 0.0 };
            let (lo, hi) = b.range_hz();
            self.freqs[i] = if self.freqs[i].is_finite() { self.freqs[i].clamp(lo, hi) } else { b.default_hz() };
        }
        self
    }

    pub fn is_flat(&self) -> bool {
        self.gains.iter().all(|g| *g == 0.0)
    }
}

/// Normalized biquad coefficients (a0 = 1).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Coefs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

/// The filter for `band` at `db` and `hz`, from the Audio EQ Cookbook (Robert
/// Bristow-Johnson): shelves with slope 1, the mids about 1.4 octaves wide (Q 1). At 0 dB
/// each passes everything as it is.
fn design(band: Band, db: f32, hz: f32, rate: f64) -> Coefs {
    // Kept clear of Nyquist, where the filters would go unstable.
    let f = (hz as f64).min(rate * 0.45);
    let a = 10f64.powf(db as f64 / 40.0);
    let w0 = 2.0 * PI * f / rate;
    let (sin, cos) = w0.sin_cos();
    let (b0, b1, b2, a0, a1, a2) = match band {
        Band::Mid => {
            let alpha = sin / 2.0;
            (1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a)
        }
        Band::Bass | Band::Treble => {
            // Slope 1: as steep as a shelf goes without a bump.
            let alpha = sin / 2.0 * 2f64.sqrt();
            let k = 2.0 * a.sqrt() * alpha;
            if band == Band::Bass {
                (
                    a * ((a + 1.0) - (a - 1.0) * cos + k),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                    a * ((a + 1.0) - (a - 1.0) * cos - k),
                    (a + 1.0) + (a - 1.0) * cos + k,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                    (a + 1.0) + (a - 1.0) * cos - k,
                )
            } else {
                (
                    a * ((a + 1.0) + (a - 1.0) * cos + k),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                    a * ((a + 1.0) + (a - 1.0) * cos - k),
                    (a + 1.0) - (a - 1.0) * cos + k,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos),
                    (a + 1.0) - (a - 1.0) * cos - k,
                )
            }
        }
    };
    Coefs { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
}

/// What the UI wants, read by the device's thread.
#[derive(Default)]
pub struct ToneParams {
    /// f32 bits: dB, then Hz.
    gains: [AtomicU32; 3],
    freqs: [AtomicU32; 3],
    /// Bumped after the rest is written, for the device's thread to notice.
    version: AtomicU32,
}

impl ToneParams {
    pub fn set(&self, s: Settings) {
        let s = s.clamped();
        for i in 0..3 {
            self.gains[i].store(s.gains[i].to_bits(), Ordering::Relaxed);
            self.freqs[i].store(s.freqs[i].to_bits(), Ordering::Relaxed);
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    fn get(&self) -> Settings {
        // Never set: flat, at the defaults.
        let freqs: [f32; 3] = std::array::from_fn(|i| f32::from_bits(self.freqs[i].load(Ordering::Relaxed)));
        if freqs.iter().all(|f| *f == 0.0) {
            return Settings::default();
        }
        Settings { gains: std::array::from_fn(|i| f32::from_bits(self.gains[i].load(Ordering::Relaxed))), freqs }
    }
}

/// Settings are looked at, and the filters moved, this many times a second.
const BLOCKS_PER_SEC: f64 = 1500.0;
/// How far a gain moves per block at most: 12 dB takes ~160 ms, without a click.
const MOVE_DB: f32 = 0.05;
/// How far a frequency moves per block at most, in octaves: 4 octaves take ~0.25 s.
const MOVE_OCT: f32 = 0.01;

/// The tone control itself, owned by the device's stream.
pub struct Tone {
    params: std::sync::Arc<ToneParams>,
    rate: f64,
    /// Frames per block.
    block: u32,
    seen: u32,
    now: Settings,
    target: Settings,
    coefs: [Coefs; 3],
    /// Per channel, per band: the filter's two delays.
    state: Vec<[[f64; 2]; 3]>,
    frame: u32,
    /// False while every gain is 0 dB and the filters have rung out: samples pass as they are.
    active: bool,
}

impl Tone {
    pub fn new(params: std::sync::Arc<ToneParams>, rate: u32, channels: u16) -> Self {
        let rate = rate.max(1) as f64;
        // A device opened mid-song starts at the settings, not gliding up to them.
        let now = params.get();
        let seen = params.version.load(Ordering::Acquire);
        let coefs = std::array::from_fn(|i| design(Band::ALL[i], now.gains[i], now.freqs[i], rate));
        Self {
            params,
            rate,
            block: (rate / BLOCKS_PER_SEC).round().max(1.0) as u32,
            seen,
            now,
            target: now,
            coefs,
            state: vec![[[0.0; 2]; 3]; channels.max(1) as usize],
            frame: 0,
            active: !now.is_flat(),
        }
    }

    /// Once a block: take new settings, and move everything a step towards them.
    fn update(&mut self) {
        let v = self.params.version.load(Ordering::Acquire);
        if v != self.seen {
            self.seen = v;
            self.target = self.params.get();
        }
        if self.now != self.target {
            for i in 0..3 {
                let (g, t) = (self.now.gains[i], self.target.gains[i]);
                let g = if (t - g).abs() <= MOVE_DB { t } else { g + MOVE_DB * (t - g).signum() };
                let (f, tf) = (self.now.freqs[i].log2(), self.target.freqs[i].log2());
                let f = if (tf - f).abs() <= MOVE_OCT { self.target.freqs[i] } else { (f + MOVE_OCT * (tf - f).signum()).exp2() };
                if g != self.now.gains[i] || f != self.now.freqs[i] {
                    self.now.gains[i] = g;
                    self.now.freqs[i] = f;
                    self.coefs[i] = design(Band::ALL[i], g, f, self.rate);
                }
            }
            self.active = true;
        }
        if self.active {
            // Silence (pause) would otherwise ring the delays down into denormals, which
            // are slow on x86.
            let mut ringing = false;
            for d in self.state.iter_mut().flatten().flatten() {
                if d.abs() < 1e-20 {
                    *d = 0.0;
                }
                ringing |= d.abs() > 1e-9;
            }
            // Flat filters let the delays die away on their own; once they have, skip it all.
            if !ringing && self.now == self.target && self.now.is_flat() {
                self.active = false;
                self.state.iter_mut().for_each(|c| *c = [[0.0; 2]; 3]);
            }
        }
    }

    /// One sample for `channel` (samples come interleaved, channel 0 first).
    pub fn process(&mut self, s: f32, channel: usize) -> f32 {
        if channel == 0 {
            if self.frame.is_multiple_of(self.block) {
                self.update();
            }
            self.frame = self.frame.wrapping_add(1);
        }
        if !self.active {
            return s;
        }
        let Some(state) = self.state.get_mut(channel) else { return s };
        let mut x = s as f64;
        for (c, d) in self.coefs.iter().zip(state.iter_mut()) {
            // Transposed direct form II.
            let y = c.b0 * x + d[0];
            d[0] = c.b1 * x - c.a1 * y + d[1];
            d[1] = c.b2 * x - c.a2 * y;
            x = y;
        }
        // A broken sample would stay in the delays for good: start them over.
        let y = x as f32;
        if !y.is_finite() {
            *state = [[0.0; 2]; 3];
            return 0.0;
        }
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tone(s: Settings, rate: u32) -> (Tone, Arc<ToneParams>) {
        let p = Arc::new(ToneParams::default());
        p.set(s);
        (Tone::new(p.clone(), rate, 1), p)
    }

    /// Level of a sine at `f` through `t`, in dB, after it has settled.
    fn gain_at(t: &mut Tone, f: f64, rate: f64) -> f64 {
        let n = rate as usize;
        let mut peak = 0f64;
        for k in 0..n {
            let y = t.process((2.0 * PI * f * k as f64 / rate).sin() as f32 * 0.25, 0) as f64;
            if k > n / 2 {
                peak = peak.max(y.abs());
            }
        }
        20.0 * (peak / 0.25).log10()
    }

    #[test]
    fn flat_passes_samples_through() {
        let (mut t, _) = tone(Settings::default(), 48_000);
        assert!(!t.active);
        assert_eq!(t.process(0.3, 0), 0.3);
    }

    #[test]
    fn each_band_acts_where_it_should() {
        let rate = 48_000.0;
        let set = |i: usize| {
            let mut s = Settings::default();
            s.gains[i] = 6.0;
            s
        };
        // Bass: full boost well under its corner, none well over it.
        let (mut t, _) = tone(set(0), 48_000);
        assert!((gain_at(&mut t, 30.0, rate) - 6.0).abs() < 0.5);
        assert!(gain_at(&mut t, 2000.0, rate).abs() < 0.3);
        // Mids: the boost at its centre, little far from it.
        let (mut t, _) = tone(set(1), 48_000);
        assert!((gain_at(&mut t, 1000.0, rate) - 6.0).abs() < 0.3);
        assert!(gain_at(&mut t, 40.0, rate).abs() < 0.5);
        // Treble: full boost well over its corner, none well under it.
        let (mut t, _) = tone(set(2), 48_000);
        assert!((gain_at(&mut t, 18_000.0, rate) - 6.0).abs() < 0.6);
        assert!(gain_at(&mut t, 200.0, rate).abs() < 0.3);
    }

    #[test]
    fn moving_the_frequency_moves_the_band() {
        let mut s = Settings::default();
        s.gains[1] = 6.0;
        s.freqs[1] = 3000.0;
        let (mut t, _) = tone(s, 48_000);
        assert!((gain_at(&mut t, 3000.0, 48_000.0) - 6.0).abs() < 0.3);
        assert!(gain_at(&mut t, 1000.0, 48_000.0) < 4.0);
    }

    #[test]
    fn a_change_glides_and_back_to_flat_stops_processing() {
        let s = Settings { gains: [6.0, -4.0, 3.0], ..Settings::default() };
        let (mut t, p) = tone(Settings::default(), 48_000);
        p.set(s);
        (0..4_800).for_each(|k| _ = t.process((k as f32 * 0.05).sin() * 0.5, 0));
        assert_eq!(t.now, s);
        p.set(Settings::default());
        (0..48_000).for_each(|_| _ = t.process(0.0, 0));
        assert!(!t.active);
        assert_eq!(t.process(0.3, 0), 0.3);
    }

    #[test]
    fn out_of_range_settings_are_kept_in_range() {
        let s = Settings { gains: [99.0, f32::NAN, -99.0], freqs: [1.0, f32::INFINITY, 99_999.0] }.clamped();
        assert_eq!(s.gains, [MAX_DB, 0.0, -MAX_DB]);
        assert_eq!(s.freqs, [20.0, 1000.0, 16_000.0]);
    }

    #[test]
    fn a_high_treble_corner_on_a_slow_device_stays_stable() {
        let mut s = Settings::default();
        s.gains[2] = 12.0;
        s.freqs[2] = 16_000.0;
        let (mut t, _) = tone(s, 22_050);
        assert!((0..22_050).all(|k| t.process((k as f32 * 0.3).sin(), 0).abs() < 10.0));
    }
}
