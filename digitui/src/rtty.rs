//! RTTY (Baudot, async 5N1.5) decoder: dual matched filter + start-edge bit timing.

use crate::dsp::{Boxcar, Nco, RATE};
use crate::engine::{Decoder, Settings, Status};

// ITA2. '\0' = not printable / shift codes handled separately.
pub const LTRS: [char; 32] = [
    '\0', 'E', '\n', 'A', ' ', 'S', 'I', 'U', '\r', 'D', 'R', 'J', 'N', 'F', 'C', 'K', 'T', 'Z', 'L', 'W', 'H', 'Y', 'P',
    'Q', 'O', 'B', 'G', '\0', 'M', 'X', 'V', '\0',
];
pub const FIGS: [char; 32] = [
    '\0', '3', '\n', '-', ' ', '\'', '8', '7', '\r', '$', '4', '\0', ',', '!', ':', '(', '5', '"', ')', '2', '#', '6', '0',
    '1', '9', '?', '&', '\0', '.', '/', ';', '\0',
];
pub const CODE_LTRS: u8 = 31;
pub const CODE_FIGS: u8 = 27;

#[derive(Clone, Copy)]
struct Frame {
    tc: u64, // sample index of the start-edge zero crossing
    bits: u8,
    k: u32, // next bit to sample: 0 = start, 1..=5 data, 6 = stop
}

pub struct Rtty {
    mark_f: f32,
    space_f: f32,
    baud: f32,
    mark: Nco,
    space: Nco,
    bm: Boxcar,
    bs: Boxcar,
    n: f64, // samples per bit
    t: u64,
    pin: f64,
    level: f64,
    squelch: f64,
    frame: Option<Frame>,
    mark_ok: bool,
    figs: bool,
    usos: bool,
    last_nl: bool,
    chars: u32,
    errs: u32,
}

impl Rtty {
    pub fn new(s: &Settings) -> Rtty {
        let (lo, hi) = (s.freq - s.shift / 2.0, s.freq + s.shift / 2.0);
        let (mark_f, space_f) = if s.reverse { (hi, lo) } else { (lo, hi) };
        let n = RATE as f64 / s.baud as f64;
        Rtty {
            mark_f,
            space_f,
            baud: s.baud,
            mark: Nco::new(mark_f as f64),
            space: Nco::new(space_f as f64),
            bm: Boxcar::new(n.round() as usize),
            bs: Boxcar::new(n.round() as usize),
            n,
            t: 0,
            pin: 0.0,
            level: 0.0,
            squelch: s.squelch as f64,
            frame: None,
            mark_ok: false,
            figs: false,
            usos: s.usos,
            last_nl: true,
            chars: 0,
            errs: 0,
        }
    }

    fn baudot(&mut self, code: u8, out: &mut String) {
        match code {
            CODE_LTRS => self.figs = false,
            CODE_FIGS => self.figs = true,
            0 => {}
            2 | 8 => {
                if !self.last_nl {
                    out.push('\n');
                    self.last_nl = true;
                }
            }
            4 => {
                out.push(' ');
                self.last_nl = false;
                if self.usos && self.figs {
                    self.figs = false;
                }
            }
            c => {
                let ch = if self.figs { FIGS[c as usize] } else { LTRS[c as usize] };
                if ch != '\0' {
                    out.push(ch);
                    self.last_nl = false;
                }
            }
        }
    }

    fn step(&mut self, d: f32, out: &mut String) {
        self.t += 1;
        let open = self.squelch <= 0.0 || self.level >= self.squelch;
        match self.frame {
            None => {
                if d > 0.3 {
                    self.mark_ok = true;
                }
                if self.mark_ok && d < 0.0 && open {
                    self.frame = Some(Frame { tc: self.t, bits: 0, k: 0 });
                    self.mark_ok = false;
                }
            }
            Some(mut f) => {
                // The boxcar output at time tc + (k+0.5)*N is centred on bit k.
                let due = f.tc + ((f.k as f64 + 0.5) * self.n) as u64;
                if self.t >= due {
                    let bit = d > 0.0;
                    match f.k {
                        0 => {
                            if d >= -0.1 {
                                self.frame = None; // false start
                                return;
                            }
                        }
                        1..=5 => f.bits |= (bit as u8) << (f.k - 1),
                        _ => {
                            if bit {
                                self.baudot(f.bits, out);
                                self.chars += 1;
                            } else {
                                self.errs += 1;
                            }
                            self.mark_ok = bit;
                            self.frame = None;
                            return;
                        }
                    }
                    f.k += 1;
                }
                self.frame = Some(f);
            }
        }
    }
}

impl Decoder for Rtty {
    fn process(&mut self, xs: &[f32], out: &mut String) {
        for &x in xs {
            let x = x as f64;
            self.pin += (x * x - self.pin) * (1.0 / 6000.0);
            let (mc, ms) = self.mark.next();
            let (sc, ss) = self.space.next();
            let m = self.bm.push((x * mc, x * ms));
            let s = self.bs.push((x * sc, x * ss));
            let am = 2.0 * m.0.hypot(m.1);
            let asp = 2.0 * s.0.hypot(s.1);
            let d = ((am - asp) / (am + asp + 1e-9)) as f32;
            let strong = am.max(asp);
            let r = strong * strong / 2.0 / (self.pin + 1e-9);
            self.level += (r - self.level) * 0.001;
            self.step(d, out);
        }
    }

    fn status(&self) -> Status {
        Status {
            level: self.level as f32,
            open: self.squelch <= 0.0 || self.level >= self.squelch,
            info: format!("{:.2} Bd  {} ch  {} err", self.baud, self.chars, self.errs),
            markers: vec![(self.mark_f, 'M'), (self.space_f, 'S')],
        }
    }
}
