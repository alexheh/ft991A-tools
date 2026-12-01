//! Olivia MFSK decoder (Pawel Jalocha's design, as used by fldigi's `pj_mfsk.h`).
//!
//! Signal: `tones` MFSK tones spread over `bw` Hz (spacing bw/tones), one Gray-coded
//! symbol every tones/bw seconds, each symbol a 2-symbol-long raised-cosine tone burst
//! (50% overlap, random phase -> non-coherent detection). A FEC block is 64 symbols
//! carrying log2(tones) characters; each 7-bit character becomes a 64-bit Walsh-Hadamard
//! code word, scrambled, and interleaved across the block by rotating bit columns.
//!
//! Receiver: two DFT slices per symbol on a (tone-spacing/2) bin grid, soft symbol bits
//! from the energies, and a brute-force synchroniser: every block phase (128) x every
//! frequency offset (+-8 bins) is decoded in parallel and scored by its Walsh peak vs
//! the rest; the best one, integrated over 4 blocks, is the one that gets printed.

use crate::dsp::RATE;
use crate::engine::{Decoder, Settings, Status, OLIVIA};
use std::f32::consts::PI;

const SCRAMBLE: u64 = 0xE257_E6D0_2915_74EC;
const BLOCK: usize = 64; // symbols per FEC block (2^(7-1))
const MARGIN: usize = 8; // frequency search, +- bins of tone_spacing/2
const FO: usize = 2 * MARGIN + 1;
const PHASES: usize = 2 * BLOCK; // two slices per symbol
const INTEG: usize = 4; // sync integration, blocks

/// Forward fast Hadamard transform (unnormalised), as in pj_fht.h.
fn fht(d: &mut [f32]) {
    let n = d.len();
    let mut step = 1;
    while step < n {
        let mut p = 0;
        while p < n {
            for q in p..p + step {
                let (b1, b2) = (d[q], d[q + step]);
                d[q] = b2 + b1;
                d[q + step] = b2 - b1;
            }
            p += 2 * step;
        }
        step *= 2;
    }
}

fn gray_decode(mut g: usize) -> usize {
    let mut b = g;
    while g > 0 {
        g >>= 1;
        b ^= g;
    }
    b
}

/// 3-stage integrator from pj_lowpass3.h.
#[derive(Clone, Copy, Default)]
struct Lp {
    o1: f32,
    o2: f32,
    out: f32,
}

impl Lp {
    fn process(&mut self, inp: f32, weight: f32) {
        let w = 2.0 * weight;
        let d1 = (inp - self.o1) * w;
        let d12 = (self.o1 - self.o2) * w;
        let d23 = (self.o2 - self.out) * w;
        self.o1 += d1;
        self.o2 += d12;
        self.out += d23;
        self.o2 += d23 * 0.1;
    }
}

/// Soft-decision FEC block decoder for one (slice parity, frequency offset) pair.
struct SoftDec {
    bps: usize,
    buf: Vec<f32>, // BLOCK symbols x bps soft bits (+ = 0, - = 1), circular
    ptr: usize,
    fht: [f32; BLOCK],
    chars: [u8; 8],
    signal: f32,
    noise: f32,
}

impl SoftDec {
    fn new(bps: usize) -> SoftDec {
        SoftDec { bps, buf: vec![0.0; BLOCK * bps], ptr: 0, fht: [0.0; BLOCK], chars: [0; 8], signal: 0.0, noise: 0.0 }
    }

    fn input(&mut self, sym: &[f32]) {
        for b in 0..self.bps {
            self.buf[self.ptr] = sym[b];
            self.ptr += 1;
        }
        if self.ptr >= self.buf.len() {
            self.ptr -= self.buf.len();
        }
    }

    fn decode_char(&mut self, fb: usize) {
        let len = self.buf.len();
        let (mut ptr, mut rot) = (self.ptr, fb);
        let mut code_bit = (fb * 13) & (BLOCK - 1);
        for tb in 0..BLOCK {
            let mut bit = self.buf[ptr + rot];
            if SCRAMBLE >> code_bit & 1 == 1 {
                bit = -bit;
            }
            self.fht[tb] = bit;
            code_bit = (code_bit + 1) & (BLOCK - 1);
            rot += 1;
            if rot >= self.bps {
                rot -= self.bps;
            }
            ptr += self.bps;
            if ptr >= len {
                ptr -= len;
            }
        }
        fht(&mut self.fht);
        let (mut peak, mut pos, mut sqr) = (0.0f32, 0usize, 0.0f32);
        for (i, &v) in self.fht.iter().enumerate() {
            sqr += v * v;
            if v.abs() > peak.abs() {
                peak = v;
                pos = i;
            }
        }
        let mut c = pos as u8;
        if peak < 0.0 {
            c += BLOCK as u8;
        }
        sqr -= peak * peak;
        self.chars[fb] = c;
        self.noise += sqr / (BLOCK - 1) as f32;
        self.signal += peak.abs();
    }

    fn process(&mut self) {
        self.signal = 0.0;
        self.noise = 0.0;
        for fb in 0..self.bps {
            self.decode_char(fb);
        }
        self.signal /= self.bps as f32;
        self.noise /= self.bps as f32;
    }

    fn packed(&self) -> u64 {
        let mut p = 0u64;
        for b in (0..self.bps).rev() {
            p = (p << 8) | self.chars[b] as u64;
        }
        p
    }
}

pub struct Olivia {
    tones: usize,
    bps: usize,
    bw: f32,
    spacing: f32,
    binw: f32,
    centre: f32,
    reverse: bool,
    thr: f32,
    l: usize, // window length (two symbols)
    hop: usize, // samples per slice (quarter window)
    kfirst: i64, // bin of the lowest tone at zero offset
    cos: Vec<f32>,
    sin: Vec<f32>,
    win: Vec<f32>,
    xw: Vec<f32>,
    ring: Vec<f32>,
    pos: usize,
    since: usize,
    n: usize,
    en: Vec<f32>,
    dec: Vec<SoftDec>,
    sig: Vec<Lp>,
    noi: Vec<Lp>,
    pipe: Vec<[u64; INTEG]>,
    wp: Vec<usize>,
    best_phase: usize,
    best_sig: f32,
    best_off: usize,
    snr: f32,
    blocks: u32,
}

impl Olivia {
    pub fn new(s: &Settings) -> Olivia {
        let (tones, bw) = OLIVIA[s.olivia.min(OLIVIA.len() - 1)];
        let bps = tones.trailing_zeros() as usize;
        let l = 24000 * tones / bw; // 2 * tones/bw seconds at 12 kHz
        let spacing = bw as f32 / tones as f32;
        let binw = RATE as f32 / l as f32;
        let first_hz = s.freq - (tones as f32 - 1.0) / 2.0 * spacing;
        let w = 1.0 / INTEG as f32;
        let _ = w;
        Olivia {
            tones,
            bps,
            bw: bw as f32,
            spacing,
            binw,
            centre: s.freq,
            reverse: s.reverse,
            thr: if s.squelch <= 0.0 { 0.0 } else { 2.5 + 10.0 * s.squelch },
            l,
            hop: l / 4,
            kfirst: (first_hz / binw).round() as i64,
            cos: (0..l).map(|i| (2.0 * PI * i as f32 / l as f32).cos()).collect(),
            sin: (0..l).map(|i| (2.0 * PI * i as f32 / l as f32).sin()).collect(),
            win: (0..l).map(|i| 1.0 - (2.0 * PI * i as f32 / l as f32).cos()).collect(),
            xw: vec![0.0; l],
            ring: vec![0.0; l],
            pos: 0,
            since: 0,
            n: 0,
            en: Vec::new(),
            dec: (0..2 * FO).map(|_| SoftDec::new(bps)).collect(),
            sig: vec![Lp::default(); PHASES * FO],
            noi: vec![Lp::default(); PHASES * FO],
            pipe: vec![[0; INTEG]; PHASES * FO],
            wp: vec![0; PHASES],
            best_phase: 0,
            best_sig: 0.0,
            best_off: FO / 2,
            snr: 0.0,
            blocks: 0,
        }
    }

    fn slice(&mut self, out: &mut String) {
        let ph = self.n % PHASES;
        let sl = self.n % 2;
        self.n += 1;

        for t in 0..self.l {
            self.xw[t] = self.ring[(self.pos + t) % self.l] * self.win[t];
        }
        // energies of the bins covering all tones +- margin
        let width = 2 * (self.tones - 1) + 1 + 2 * MARGIN;
        let kmin = self.kfirst - MARGIN as i64;
        self.en.clear();
        for j in 0..width {
            let k = kmin + j as i64;
            if k < 1 || k as usize >= self.l / 2 {
                self.en.push(0.0);
                continue;
            }
            let k = k as usize;
            let (mut re, mut im, mut idx) = (0.0f32, 0.0f32, 0usize);
            for t in 0..self.l {
                re += self.xw[t] * self.cos[idx];
                im -= self.xw[t] * self.sin[idx];
                idx += k;
                if idx >= self.l {
                    idx -= self.l;
                }
            }
            self.en.push(re * re + im * im);
        }

        let wgt = 1.0 / INTEG as f32;
        let (mut best_slice_sig, mut best_slice_off) = (0.0f32, 0usize);
        let mut soft = [0.0f32; 8];
        for o in 0..FO {
            // soft symbol bits for this frequency offset
            soft[..self.bps].fill(0.0);
            let mut total = 0.0f32;
            for i in 0..self.tones {
                let col = if self.reverse { self.tones - 1 - i } else { i };
                let e = self.en[2 * col + o];
                let e2 = e * e;
                total += e2;
                let sym = gray_decode(i);
                for b in 0..self.bps {
                    if sym >> b & 1 == 1 {
                        soft[b] -= e2;
                    } else {
                        soft[b] += e2;
                    }
                }
            }
            if total > 0.0 {
                for b in 0..self.bps {
                    soft[b] /= total;
                }
            }
            let d = &mut self.dec[sl * FO + o];
            d.input(&soft[..self.bps]);
            d.process();
            let ix = ph * FO + o;
            self.noi[ix].process(d.noise, wgt);
            self.sig[ix].process(d.signal, wgt);
            self.pipe[ix][self.wp[ph]] = d.packed();
            if self.sig[ix].out > best_slice_sig {
                best_slice_sig = self.sig[ix].out;
                best_slice_off = o;
            }
        }
        self.wp[ph] = (self.wp[ph] + 1) % INTEG;

        if ph == self.best_phase {
            self.best_sig = best_slice_sig;
            self.best_off = best_slice_off;
        } else if best_slice_sig > self.best_sig {
            self.best_sig = best_slice_sig;
            self.best_phase = ph;
            self.best_off = best_slice_off;
        }
        let dist = (ph + PHASES - self.best_phase) % PHASES;
        if dist == PHASES / 2 {
            let noise = self.noi[ph * FO + self.best_off].out.max(0.0).sqrt();
            self.snr = if noise > 0.0 { self.best_sig / noise } else { 0.0 };
            if self.snr >= self.thr {
                // oldest block in the best phase's pipe: output is delayed so the sync can settle
                let mut block = self.pipe[self.best_phase * FO + self.best_off][self.wp[self.best_phase]];
                self.blocks += 1;
                for _ in 0..self.bps {
                    match (block & 0xFF) as u8 {
                        8 => {
                            out.pop();
                        }
                        10 | 13 => {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        c @ 32..=126 => out.push(c as char),
                        _ => {}
                    }
                    block >>= 8;
                }
            }
            if self.snr > 100.0 {
                self.snr = 0.0;
            }
        }
    }
}

impl Decoder for Olivia {
    fn process(&mut self, xs: &[f32], out: &mut String) {
        for &x in xs {
            self.ring[self.pos] = x;
            self.pos += 1;
            if self.pos == self.l {
                self.pos = 0;
            }
            self.since += 1;
            if self.since >= self.hop {
                self.since = 0;
                self.slice(out);
            }
        }
    }

    fn status(&self) -> Status {
        let off_hz = (self.best_off as f32 - MARGIN as f32) * self.binw;
        let half = (self.tones as f32 - 1.0) / 2.0 * self.spacing;
        let c = self.centre + off_hz;
        Status {
            level: (self.snr / 12.0).powi(2),
            open: self.snr >= self.thr.max(1.0),
            info: format!("{}/{:.0}  S/N {:.1}  {:+.0} Hz  {} blk", self.tones, self.bw, self.snr, off_hz, self.blocks),
            markers: vec![(c - half, '['), (c + half, ']')],
        }
    }
}
