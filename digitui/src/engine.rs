//! Shared types and the decoder thread: audio in -> spectrogram + decoder -> events out.

use crate::cw::Cw;
use crate::dsp::{Spectrogram, RATE};
use crate::multi::Multi;
use crate::olivia::Olivia;
use crate::psk::Psk;
use crate::rtty::Rtty;
use std::sync::mpsc::{Receiver, Sender};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Rtty,
    Psk31,
    Psk63,
    Cw,
    Olivia,
    All,
}

impl Mode {
    pub const ALL: [Mode; 6] = [Mode::Rtty, Mode::Psk31, Mode::Psk63, Mode::Cw, Mode::Olivia, Mode::All];
    pub fn name(self) -> &'static str {
        match self {
            Mode::Rtty => "RTTY",
            Mode::Psk31 => "PSK31",
            Mode::Psk63 => "PSK63",
            Mode::Cw => "CW",
            Mode::Olivia => "OLIVIA",
            Mode::All => "ALL",
        }
    }
    pub fn index(self) -> usize {
        Mode::ALL.iter().position(|m| *m == self).unwrap()
    }
    pub fn default_freq(self) -> f32 {
        match self {
            Mode::Rtty => 2210.0, // mark 2125 / space 2295
            Mode::Psk31 | Mode::Psk63 => 1000.0,
            Mode::Cw => 700.0,
            Mode::Olivia => 1500.0,
            Mode::All => 1500.0,
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s.to_ascii_lowercase().as_str() {
            "rtty" => Some(Mode::Rtty),
            "psk31" | "psk" => Some(Mode::Psk31),
            "psk63" => Some(Mode::Psk63),
            "cw" => Some(Mode::Cw),
            "olivia" => Some(Mode::Olivia),
            "all" | "scan" => Some(Mode::All),
            _ => None,
        }
    }
}

pub const SHIFTS: [f32; 3] = [170.0, 425.0, 850.0];
pub const BAUDS: [f32; 4] = [45.45, 50.0, 75.0, 100.0];
/// Olivia (tones, bandwidth Hz) presets, e.g. 32/1000.
pub const OLIVIA: [(usize, usize); 8] =
    [(8, 250), (16, 500), (32, 1000), (8, 500), (16, 1000), (32, 500), (64, 1000), (4, 250)];
pub const SQUELCH: [f32; 7] = [0.0, 0.01, 0.02, 0.05, 0.1, 0.2, 0.4];

#[derive(Clone, Debug)]
pub struct Settings {
    pub mode: Mode,
    /// Audio Hz: carrier (PSK/CW) or centre between the two tones (RTTY).
    pub freq: f32,
    pub shift: f32,
    pub baud: f32,
    pub reverse: bool,
    pub usos: bool,
    pub afc: bool,
    pub squelch: f32,
    /// Index into OLIVIA.
    pub olivia: usize,
}

impl Settings {
    pub fn new(mode: Mode) -> Settings {
        Settings {
            mode,
            freq: mode.default_freq(),
            shift: 170.0,
            baud: 45.45,
            reverse: false,
            usos: true,
            afc: true,
            squelch: 0.05,
            olivia: 2,
        }
    }
}

#[derive(Clone, Default)]
pub struct Status {
    /// Tone power relative to total input power (0..1).
    pub level: f32,
    pub open: bool,
    pub info: String,
    /// Frequencies to mark on the waterfall.
    pub markers: Vec<(f32, char)>,
}

pub trait Decoder: Send {
    fn process(&mut self, samples: &[f32], out: &mut String);
    fn status(&self) -> Status;
}

pub fn make_decoder(s: &Settings) -> Box<dyn Decoder> {
    match s.mode {
        Mode::Rtty => Box::new(Rtty::new(s)),
        Mode::Psk31 | Mode::Psk63 => Box::new(Psk::new(s)),
        Mode::Cw => Box::new(Cw::new(s)),
        Mode::Olivia => Box::new(Olivia::new(s)),
        Mode::All => Box::new(Multi::new(s)),
    }
}

pub enum In {
    Audio(Vec<f32>),
    Set(Settings),
    AutoTune,
    Quit,
}

pub enum Ev {
    Text(String),
    Spectrum(Vec<u8>),
    Status(Status),
    Settings(Settings),
    Log(String),
    /// Transmission finished (None) or failed.
    TxDone(Option<String>),
}

pub fn spawn(rx: Receiver<In>, tx: Sender<Ev>, s: Settings) {
    std::thread::spawn(move || {
        let mut s = s;
        let mut dec = make_decoder(&s);
        let mut spec = Spectrogram::new();
        let mut since_status = 0usize;
        while let Ok(m) = rx.recv() {
            let ok = match m {
                In::Audio(x) => {
                    let mut ok = true;
                    for row in spec.push(&x) {
                        ok &= tx.send(Ev::Spectrum(row)).is_ok();
                    }
                    let mut out = String::new();
                    dec.process(&x, &mut out);
                    if !out.is_empty() {
                        ok &= tx.send(Ev::Text(out)).is_ok();
                    }
                    since_status += x.len();
                    if since_status >= RATE / 10 {
                        since_status = 0;
                        ok &= tx.send(Ev::Status(dec.status())).is_ok();
                    }
                    ok
                }
                In::Set(n) => {
                    s = n;
                    dec = make_decoder(&s);
                    tx.send(Ev::Status(dec.status())).is_ok()
                }
                In::AutoTune => {
                    let found = match s.mode {
                        Mode::Rtty => spec.find_pair(s.shift, 300.0, 2800.0),
                        Mode::Olivia => spec.find_band(OLIVIA[s.olivia].1 as f32),
                        Mode::All => None,
                        _ => spec.find_peak(200.0, 2800.0),
                    };
                    match found {
                        Some(f) => {
                            s.freq = f.round();
                            dec = make_decoder(&s);
                            let _ = tx.send(Ev::Log(format!("auto-tune: {:.0} Hz", s.freq)));
                            tx.send(Ev::Settings(s.clone())).is_ok()
                        }
                        None => tx.send(Ev::Log("auto-tune: no signal found".into())).is_ok(),
                    }
                }
                In::Quit => false,
            };
            if !ok {
                break;
            }
        }
    });
}
