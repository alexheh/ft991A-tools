//! DSP building blocks: NCO, sliding window, FFT spectrogram, signal finding.

use std::f64::consts::PI;

pub const RATE: usize = 12_000;
pub const FFT_N: usize = 4096;
const HOP: usize = 2400; // 0.2 s per waterfall row
pub const BINS: usize = 1024; // 0 .. 3000 Hz
pub const BIN_HZ: f32 = RATE as f32 / FFT_N as f32;

/// Numerically controlled oscillator; `next()` returns e^{-j phase} as (cos, -sin).
pub struct Nco {
    phase: f64,
    inc: f64,
}

impl Nco {
    pub fn new(freq: f64) -> Nco {
        Nco { phase: 0.0, inc: 2.0 * PI * freq / RATE as f64 }
    }
    pub fn set_freq(&mut self, freq: f64) {
        self.inc = 2.0 * PI * freq / RATE as f64;
    }
    #[inline]
    pub fn next(&mut self) -> (f64, f64) {
        let (s, c) = self.phase.sin_cos();
        self.phase += self.inc;
        if self.phase > 2.0 * PI {
            self.phase -= 2.0 * PI;
        }
        (c, -s)
    }
}

/// Sliding-window mean of complex samples (a rectangular matched filter).
pub struct Boxcar {
    buf: Vec<(f64, f64)>,
    i: usize,
    sum: (f64, f64),
}

impl Boxcar {
    pub fn new(n: usize) -> Boxcar {
        Boxcar { buf: vec![(0.0, 0.0); n.max(1)], i: 0, sum: (0.0, 0.0) }
    }
    #[inline]
    pub fn push(&mut self, v: (f64, f64)) -> (f64, f64) {
        let old = self.buf[self.i];
        self.buf[self.i] = v;
        self.i += 1;
        if self.i == self.buf.len() {
            self.i = 0;
        }
        self.sum.0 += v.0 - old.0;
        self.sum.1 += v.1 - old.1;
        let n = self.buf.len() as f64;
        (self.sum.0 / n, self.sum.1 / n)
    }
}

pub struct Spectrogram {
    hist: Vec<f32>,
    since: usize,
    hann: Vec<f32>,
    tw: Vec<(f32, f32)>,
    /// Smoothed linear power per bin (used for auto-tune).
    pub avg: Vec<f32>,
}

impl Spectrogram {
    pub fn new() -> Spectrogram {
        let hann = (0..FFT_N).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / FFT_N as f64).cos() as f32).collect();
        let tw = (0..FFT_N / 2)
            .map(|k| {
                let a = -2.0 * PI * k as f64 / FFT_N as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .collect();
        Spectrogram { hist: Vec::new(), since: 0, hann, tw, avg: vec![0.0; BINS + 1] }
    }

    /// Feed samples; returns any new waterfall rows (0..255 per bin, 0 = noise floor).
    pub fn push(&mut self, xs: &[f32]) -> Vec<Vec<u8>> {
        let mut rows = Vec::new();
        self.hist.extend_from_slice(xs);
        self.since += xs.len();
        if self.since >= HOP && self.hist.len() >= FFT_N {
            self.since = 0;
            rows.push(self.compute());
        }
        if self.hist.len() > FFT_N * 2 {
            let cut = self.hist.len() - FFT_N;
            self.hist.drain(0..cut);
        }
        rows
    }

    fn compute(&mut self) -> Vec<u8> {
        let start = self.hist.len() - FFT_N;
        let mut re: Vec<f32> = (0..FFT_N).map(|i| self.hist[start + i] * self.hann[i]).collect();
        let mut im = vec![0.0f32; FFT_N];
        fft(&mut re, &mut im, &self.tw);
        let p: Vec<f32> = (0..BINS).map(|i| re[i] * re[i] + im[i] * im[i] + 1e-12).collect();
        for i in 0..BINS {
            self.avg[i] += (p[i] - self.avg[i]) * 0.4;
        }
        let db: Vec<f32> = p.iter().map(|v| 10.0 * v.log10()).collect();
        let mut sorted = db.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = sorted[BINS / 2];
        db.iter().map(|d| (((d - med - 1.0) / 40.0) * 255.0).clamp(0.0, 255.0) as u8).collect()
    }

    fn median(&self) -> f32 {
        let mut v = self.avg[..BINS].to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[BINS / 2].max(1e-12)
    }

    /// Frequency of the local peak near bin `i`, parabolically interpolated.
    fn refine(&self, i: usize, span: usize) -> f32 {
        let lo = i.saturating_sub(span).max(1);
        let hi = (i + span).min(BINS - 2);
        let mut b = lo;
        for k in lo..=hi {
            if self.avg[k] > self.avg[b] {
                b = k;
            }
        }
        let (a, m, c) = (self.avg[b - 1].max(1e-12).ln(), self.avg[b].max(1e-12).ln(), self.avg[b + 1].max(1e-12).ln());
        let den = a - 2.0 * m + c;
        let d = if den.abs() > 1e-9 { (0.5 * (a - c) / den).clamp(-1.0, 1.0) } else { 0.0 };
        (b as f32 + d) * BIN_HZ
    }

    /// Strongest narrow carrier in [lo, hi] Hz (PSK / CW).
    pub fn find_peak(&self, lo: f32, hi: f32) -> Option<f32> {
        let a = ((lo / BIN_HZ) as usize).max(2);
        let b = ((hi / BIN_HZ) as usize).min(BINS - 3);
        let mut best = a;
        for i in a..=b {
            if self.avg[i] > self.avg[best] {
                best = i;
            }
        }
        if self.avg[best] < self.median() * 8.0 {
            return None;
        }
        Some(self.refine(best, 2))
    }

    /// Centre of the `bw`-Hz-wide stretch with the highest mean power (wideband modes).
    pub fn find_band(&self, bw: f32) -> Option<f32> {
        let w = ((bw / BIN_HZ).round() as usize).max(2);
        let lo = (200.0 / BIN_HZ) as usize;
        let hi = ((2900.0 / BIN_HZ) as usize).min(BINS);
        if lo + w >= hi {
            return None;
        }
        let mut pre = vec![0.0f32; BINS + 1];
        for i in 0..BINS {
            pre[i + 1] = pre[i] + self.avg[i];
        }
        let mut best = (lo, 0.0f32);
        for s in lo..=hi - w {
            let m = (pre[s + w] - pre[s]) / w as f32;
            if m > best.1 {
                best = (s, m);
            }
        }
        if best.1 < self.median() * 2.5 {
            return None;
        }
        Some((best.0 as f32 + w as f32 / 2.0) * BIN_HZ)
    }

    /// Centre frequency of the best pair of tones `shift` Hz apart (RTTY).
    pub fn find_pair(&self, shift: f32, lo: f32, hi: f32) -> Option<f32> {
        let sb = (shift / BIN_HZ).round() as usize;
        let a = ((lo / BIN_HZ) as usize).max(3);
        let b = ((hi / BIN_HZ) as usize).min(BINS - 4 - sb);
        if a >= b {
            return None;
        }
        let mut best = (a, 0.0f32);
        for i in a..=b {
            let score = (self.avg[i] * self.avg[i + sb]).sqrt();
            if score > best.1 {
                best = (i, score);
            }
        }
        if best.1 < self.median() * 5.0 {
            return None;
        }
        let f1 = self.refine(best.0, 2);
        let f2 = self.refine(best.0 + sb, 2);
        Some((f1 + f2) / 2.0)
    }
}

fn fft(re: &mut [f32], im: &mut [f32], tw: &[(f32, f32)]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let step = n / len;
        for i in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (wr, wi) = tw[k * step];
                let (a, b) = (i + k, i + k + len / 2);
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}
