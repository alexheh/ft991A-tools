//! CW (Morse) decoder: tone envelope at 100 frames/s, adaptive threshold and dit length.

use crate::dsp::{Nco, RATE};
use crate::engine::{Decoder, Settings, Status};

const FRAME: usize = RATE / 100;

pub const MORSE: [(&str, char); 51] = [
    (".-", 'A'), ("-...", 'B'), ("-.-.", 'C'), ("-..", 'D'), (".", 'E'), ("..-.", 'F'), ("--.", 'G'), ("....", 'H'),
    ("..", 'I'), (".---", 'J'), ("-.-", 'K'), (".-..", 'L'), ("--", 'M'), ("-.", 'N'), ("---", 'O'), (".--.", 'P'),
    ("--.-", 'Q'), (".-.", 'R'), ("...", 'S'), ("-", 'T'), ("..-", 'U'), ("...-", 'V'), (".--", 'W'), ("-..-", 'X'),
    ("-.--", 'Y'), ("--..", 'Z'), ("-----", '0'), (".----", '1'), ("..---", '2'), ("...--", '3'), ("....-", '4'),
    (".....", '5'), ("-....", '6'), ("--...", '7'), ("---..", '8'), ("----.", '9'), (".-.-.-", '.'), ("--..--", ','),
    ("..--..", '?'), ("-..-.", '/'), ("-...-", '='), (".-.-.", '+'), ("-....-", '-'), ("-.--.", '('), ("-.--.-", ')'),
    (".--.-.", '@'), ("---...", ':'), (".-..-.", '"'), ("-.-.--", '!'), ("...-.-", '%'), ("..--.-", '_'),
];

pub struct Cw {
    freq: f32,
    nco: Nco,
    acc: (f64, f64),
    n: usize,
    peak: f64,
    floor: f64,
    avg2: f64,
    on: bool,
    run: u32,
    dit: f64, // frames
    sym: String,
    word_done: bool,
    last_space: bool,
    pin: f64,
    level: f64,
    squelch: f64,
    /// Fraction of recent frames (~3 s) with the tone well below its peak: high for keyed CW, low for steady carriers.
    off_frac: f64,
}

impl Cw {
    pub fn new(s: &Settings) -> Cw {
        Cw {
            freq: s.freq,
            nco: Nco::new(s.freq as f64),
            acc: (0.0, 0.0),
            n: 0,
            peak: 0.0,
            floor: 0.0,
            avg2: 0.0,
            on: false,
            run: 0,
            dit: 6.0,
            sym: String::new(),
            word_done: true,
            last_space: true,
            pin: 0.0,
            level: 0.0,
            squelch: s.squelch as f64,
            off_frac: 0.0,
        }
    }

    /// True when the tone is being keyed on and off (as opposed to a steady carrier such as PSK).
    pub fn keyed(&self) -> bool {
        self.off_frac > 0.2
    }

    fn open(&self) -> bool {
        self.squelch <= 0.0 || self.level >= self.squelch
    }

    fn flush(&mut self, out: &mut String) {
        if self.sym.is_empty() {
            return;
        }
        let c = MORSE.iter().find(|(p, _)| *p == self.sym).map(|(_, c)| *c).unwrap_or('*');
        out.push(c);
        self.last_space = false;
        self.sym.clear();
    }

    fn frame(&mut self, env: f64, out: &mut String) {
        if env > self.peak {
            self.peak = env;
        } else {
            self.peak += (env - self.peak) * 0.002;
        }
        if env < self.floor {
            self.floor += (env - self.floor) * 0.3;
        } else {
            self.floor += (env - self.floor) * 0.004;
        }
        // mean tone power over ~1 s (keyed signals sit at ~50% duty) vs total input power
        self.avg2 += (env * env - self.avg2) * 0.01;
        self.level = self.avg2 / 2.0 / (self.pin + 1e-9);
        self.off_frac += (((env < 0.3 * self.peak) as u8 as f64) - self.off_frac) * 0.01;
        let span = self.peak - self.floor;
        let valid = self.peak > self.floor * 5.0 && self.open();
        let mut now = self.on;
        if valid {
            if !self.on && env > self.floor + 0.5 * span {
                now = true;
            } else if self.on && env < self.floor + 0.35 * span {
                now = false;
            }
        } else {
            now = false;
        }
        let run = self.run as f64;
        if now != self.on {
            if now {
                // space just ended
                if run >= 2.0 * self.dit {
                    self.flush(out);
                }
            } else if run >= 0.4 * self.dit {
                // mark just ended
                if run >= 2.0 * self.dit {
                    self.sym.push('-');
                    self.dit += 0.25 * (run / 3.0 - self.dit);
                } else {
                    self.sym.push('.');
                    if run >= 0.6 * self.dit {
                        self.dit += 0.25 * (run - self.dit);
                    }
                }
                self.dit = self.dit.clamp(2.0, 30.0);
                if self.sym.len() > 8 {
                    self.sym.clear();
                }
            }
            self.on = now;
            self.run = 1;
            self.word_done = false;
        } else {
            self.run += 1;
            if !self.on {
                let run = self.run as f64;
                if run >= 2.0 * self.dit {
                    self.flush(out);
                }
                if run >= 5.0 * self.dit && !self.word_done {
                    self.word_done = true;
                    if !self.last_space {
                        out.push(' ');
                        self.last_space = true;
                    }
                }
            }
        }
    }
}

impl Decoder for Cw {
    fn process(&mut self, xs: &[f32], out: &mut String) {
        for &x in xs {
            let x = x as f64;
            self.pin += (x * x - self.pin) * (1.0 / 6000.0);
            let (c, s) = self.nco.next();
            self.acc.0 += x * c;
            self.acc.1 += x * s;
            self.n += 1;
            if self.n == FRAME {
                let env = 2.0 * self.acc.0.hypot(self.acc.1) / FRAME as f64;
                self.acc = (0.0, 0.0);
                self.n = 0;
                self.frame(env, out);
            }
        }
    }

    fn status(&self) -> Status {
        Status {
            level: self.level as f32,
            open: self.open() && self.peak > self.floor * 5.0,
            info: format!("{:.0} WPM", 120.0 / self.dit),
            markers: vec![(self.freq, '▼')],
        }
    }
}
