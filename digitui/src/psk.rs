//! BPSK31 / BPSK63 decoder: baseband mix, 16 samples/symbol, envelope-based symbol
//! timing, differential detection, Varicode, optional AFC.

use crate::dsp::{Boxcar, Nco, RATE};
use crate::engine::{Decoder, Mode, Settings, Status};
use std::f64::consts::PI;

const SPS: usize = 16; // decimated samples per symbol

/// G3PLX Varicode, index = ASCII code.
pub const VARICODE: [&str; 128] = [
    "1010101011", "1011011011", "1011101101", "1101110111", "1011101011", "1101011111", "1011101111", "1011111101",
    "1011111111", "11101111", "11101", "1101101111", "1011011101", "11111", "1101110101", "1110101011", "1011110111",
    "1011110101", "1110101101", "1110101111", "1101011011", "1101101011", "1101101101", "1101010111", "1101111011",
    "1101111101", "1110110111", "1101010101", "1101011101", "1110111011", "1011111011", "1101111111", "1", "111111111",
    "101011111", "111110101", "111011011", "1011010101", "1010111011", "101111111", "11111011", "11110111", "101101111",
    "111011111", "1110101", "110101", "1010111", "110101111", "10110111", "10111101", "11101101", "11111111",
    "101110111", "101011011", "101101011", "110101101", "110101011", "110110111", "11110101", "110111101", "111101101",
    "1010101", "111010111", "1010101111", "1010111101", "1111101", "11101011", "10101101", "10110101", "1110111",
    "11011011", "11111101", "101010101", "1111111", "111111101", "101111101", "11010111", "10111011", "11011101",
    "10101011", "11010101", "111011101", "10101111", "1101111", "1101101", "101010111", "110110101", "101011101",
    "101110101", "101111011", "1010101101", "111110111", "111101111", "111111011", "1010111111", "101101101",
    "1011011111", "1011", "1011111", "101111", "101101", "11", "111101", "1011011", "101011", "1101", "111101011",
    "10111111", "11011", "111011", "1111", "111", "111111", "110111111", "10101", "10111", "101", "110111", "1111011",
    "1101011", "11011111", "1011101", "111010101", "1010110111", "110111011", "1010110101", "1011010111", "1110110101",
];

/// Key = 1 sentinel bit followed by the code bits (max 10 bits -> < 2048).
fn lookup_table() -> Vec<Option<u8>> {
    let mut t = vec![None; 2048];
    for (ch, code) in VARICODE.iter().enumerate() {
        let mut key = 1usize;
        for b in code.bytes() {
            key = (key << 1) | (b == b'1') as usize;
        }
        t[key] = Some(ch as u8);
    }
    t
}

pub struct Psk {
    base: f64,
    off: f64,
    afc: bool,
    nco: Nco,
    d: usize,
    sym_t: f64,
    acc: (f64, f64),
    n: usize,
    bx: Boxcar,
    phase: usize,
    env: [f64; SPS],
    best: usize,
    prev: Option<(f64, f64)>,
    code: usize,
    table: Vec<Option<u8>>,
    pin: f64,
    level: f64,
    squelch: f64,
    baud: f32,
}

impl Psk {
    pub fn new(s: &Settings) -> Psk {
        let baud = if s.mode == Mode::Psk63 { 62.5 } else { 31.25 };
        let d = (RATE as f32 / (baud * SPS as f32)).round() as usize;
        Psk {
            base: s.freq as f64,
            off: 0.0,
            afc: s.afc,
            nco: Nco::new(s.freq as f64),
            d,
            sym_t: 1.0 / baud as f64,
            acc: (0.0, 0.0),
            n: 0,
            bx: Boxcar::new(SPS / 2),
            phase: 0,
            env: [0.0; SPS],
            best: 0,
            prev: None,
            code: 1,
            table: lookup_table(),
            pin: 0.0,
            level: 0.0,
            squelch: s.squelch as f64,
            baud,
        }
    }

    fn open(&self) -> bool {
        self.squelch <= 0.0 || self.level >= self.squelch
    }

    fn push_bit(&mut self, bit: bool, out: &mut String) {
        if self.code == 1 && !bit {
            return; // idle zeros
        }
        self.code = (self.code << 1) | bit as usize;
        if self.code & 3 == 0 {
            let word = self.code >> 2; // code bits with sentinel, separator stripped
            if word > 1 && word < self.table.len() {
                if let Some(c) = self.table[word] {
                    match c {
                        8 => {
                            out.pop();
                        }
                        10 | 13 => out.push('\n'),
                        32..=126 => out.push(c as char),
                        _ => {}
                    }
                }
            }
            self.code = 1;
        } else if self.code >= 4096 {
            self.code = 1;
        }
    }

    fn decide(&mut self, z: (f64, f64), mag: f64, out: &mut String) {
        let r = mag * mag / 2.0 / (self.pin + 1e-9);
        self.level += (r - self.level) * 0.1;
        let open = self.open();
        if let Some(p) = self.prev {
            // z * conj(prev): phase change between consecutive symbols
            let dot = (z.0 * p.0 + z.1 * p.1, z.1 * p.0 - z.0 * p.1);
            if open {
                self.push_bit(dot.0 > 0.0, out);
                if self.afc {
                    let ang = dot.1.atan2(dot.0);
                    let err = ang - (ang / PI).round() * PI;
                    let df = err / (2.0 * PI * self.sym_t);
                    self.off = (self.off + 0.02 * df).clamp(-10.0, 10.0);
                    self.nco.set_freq(self.base + self.off);
                }
            } else {
                self.code = 1;
            }
        }
        self.prev = Some(z);
    }

    fn symbol_tick(&mut self, z: (f64, f64), out: &mut String) {
        let mag = z.0.hypot(z.1);
        let p = self.phase;
        self.phase = (self.phase + 1) % SPS;
        // Amplitude peaks mid-symbol (it dips at phase reversals): track the best slot.
        self.env[p] += 0.05 * (mag - self.env[p]);
        let mut m = 0;
        for i in 1..SPS {
            if self.env[i] > self.env[m] {
                m = i;
            }
        }
        if self.env[m] > self.env[self.best] * 1.15 {
            self.best = m;
        }
        if p == self.best {
            self.decide(z, mag, out);
        }
    }
}

impl Decoder for Psk {
    fn process(&mut self, xs: &[f32], out: &mut String) {
        for &x in xs {
            let x = x as f64;
            self.pin += (x * x - self.pin) * (1.0 / 6000.0);
            let (c, s) = self.nco.next();
            self.acc.0 += x * c;
            self.acc.1 += x * s;
            self.n += 1;
            if self.n == self.d {
                let k = 2.0 / self.d as f64;
                let z = self.bx.push((self.acc.0 * k, self.acc.1 * k));
                self.acc = (0.0, 0.0);
                self.n = 0;
                self.symbol_tick(z, out);
            }
        }
    }

    fn status(&self) -> Status {
        Status {
            level: self.level as f32,
            open: self.open(),
            info: format!("{:.2} Bd  AFC {:+.1} Hz", self.baud, self.off),
            markers: vec![((self.base + self.off) as f32, '▼')],
        }
    }
}
