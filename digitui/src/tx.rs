//! Transmit: signal generators (CW, BPSK31/63, RTTY), PTT via the serial RTS line, and a
//! playback thread that keys the radio, plays the audio into the TX sink and unkeys.
//! Everything here is opt-in (--tx); nothing transmits unless the operator confirms.

use crate::dsp::RATE;
use crate::engine::{Ev, Mode, Settings};
use crate::psk::VARICODE;
use crate::rtty::{CODE_FIGS, CODE_LTRS, FIGS, LTRS};
use std::path::Path;
use std::f64::consts::PI;
use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn gen_rtty(text: &str, center: f64, shift: f64, baud: f64, reverse: bool) -> Vec<f32> {
    let mut segs: Vec<(bool, f64)> = vec![(true, 20.0)];
    let mut figs = false;
    let frame = |segs: &mut Vec<(bool, f64)>, code: u8| {
        segs.push((false, 1.0));
        for b in 0..5 {
            segs.push((code >> b & 1 == 1, 1.0));
        }
        segs.push((true, 1.5));
    };
    frame(&mut segs, CODE_LTRS);
    for ch in text.chars() {
        if ch == '\n' {
            frame(&mut segs, 8);
            frame(&mut segs, 2);
            continue;
        }
        let in_l = LTRS.iter().position(|c| *c == ch);
        let in_f = FIGS.iter().position(|c| *c == ch);
        let code = if ch == ' ' {
            4
        } else if let (Some(i), false) = (in_l, figs) {
            i as u8
        } else if let (Some(i), true) = (in_f, figs) {
            i as u8
        } else if let Some(i) = in_l {
            frame(&mut segs, CODE_LTRS);
            figs = false;
            i as u8
        } else {
            frame(&mut segs, CODE_FIGS);
            figs = true;
            in_f.expect("char not in baudot") as u8
        };
        frame(&mut segs, code);
        if ch == ' ' && figs {
            figs = false; // USOS
        }
    }
    segs.push((true, 20.0));
    let (lo, hi) = (center - shift / 2.0, center + shift / 2.0);
    let (fm, fs) = if reverse { (hi, lo) } else { (lo, hi) };
    let bit = RATE as f64 / baud;
    let total: f64 = segs.iter().map(|s| s.1).sum::<f64>() * bit;
    let mut out = Vec::with_capacity(total as usize);
    let (mut idx, mut seg_end, mut phase) = (0usize, segs[0].1 * bit, 0.0f64);
    for i in 0..total as usize {
        while i as f64 >= seg_end && idx + 1 < segs.len() {
            idx += 1;
            seg_end += segs[idx].1 * bit;
        }
        let f = if segs[idx].0 { fm } else { fs };
        phase += 2.0 * PI * f / RATE as f64;
        out.push((0.3 * phase.sin()) as f32);
    }
    out
}


pub fn gen_psk(text: &str, carrier: f64, baud: f64, lead: usize) -> Vec<f32> {
    let mut bits: Vec<bool> = vec![false; 40]; // idle = continuous reversals
    for ch in text.bytes() {
        bits.extend(VARICODE[ch as usize].bytes().map(|b| b == b'1'));
        bits.extend([false, false]);
    }
    bits.extend(vec![false; 20]);
    // phase sign per symbol: bit 0 flips, bit 1 holds
    let mut sign = 1.0f64;
    let signs: Vec<f64> = bits
        .iter()
        .map(|b| {
            if !b {
                sign = -sign;
            }
            sign
        })
        .collect();
    let sps = RATE as f64 / baud;
    let n = (signs.len() as f64 * sps) as usize;
    let mut out = vec![0.0f32; lead];
    for i in 0..n {
        // symbol centres at k+0.5; between centres the envelope follows a raised cosine
        let tau = i as f64 / sps - 0.5;
        let k = tau.floor();
        let u = tau - k;
        let a = if k < 0.0 { signs[0] } else { signs[k as usize] };
        let b = signs[((k + 1.0) as usize).min(signs.len() - 1)];
        let env = a * (1.0 + (PI * u).cos()) / 2.0 + b * (1.0 - (PI * u).cos()) / 2.0;
        let t = (i + lead) as f64 / RATE as f64;
        out.push((0.3 * env * (2.0 * PI * carrier * t).sin()) as f32);
    }
    out
}


pub fn gen_cw(text: &str, tone: f64, wpm: f64) -> Vec<f32> {
    let table: &[(&str, char)] = &crate::cw::MORSE;
    let dit = 1.2 / wpm * RATE as f64;
    let mut keys: Vec<(bool, f64)> = vec![(false, 10.0)];
    for (wi, word) in text.split(' ').enumerate() {
        if wi > 0 {
            keys.push((false, 4.0)); // 3 (after char) + 4 = 7
        }
        for ch in word.chars() {
            let pat = table.iter().find(|(_, c)| *c == ch).unwrap().0;
            for e in pat.chars() {
                keys.push((true, if e == '.' { 1.0 } else { 3.0 }));
                keys.push((false, 1.0));
            }
            keys.push((false, 2.0));
        }
    }
    keys.push((false, 20.0));
    let mut out = Vec::new();
    let mut gate = 0.0f64;
    let mut phase = 0.0f64;
    for (on, d) in keys {
        for _ in 0..(d * dit) as usize {
            gate += ((on as u8 as f64) - gate) * 0.02; // soft keying
            phase += 2.0 * PI * tone / RATE as f64;
            out.push((0.3 * gate * phase.sin()) as f32);
        }
    }
    out
}


// ---- configuration, PTT, playback ----------------------------------------------------

#[derive(Clone)]
pub struct TxConfig {
    /// Serial port whose RTS line keys the radio (FT-991A: the CP2105 "Standard" port, if01).
    pub ptt_port: String,
    /// PulseAudio sink feeding the radio's USB audio.
    pub sink: String,
    /// Peak amplitude 0..1 of the generated audio. Keep it low; set power with the radio.
    pub level: f32,
    pub wpm: f32,
    /// Refuse transmissions longer than this.
    pub max_secs: f32,
    pub lead_ms: u64,
    pub tail_ms: u64,
}

impl TxConfig {
    pub fn new() -> TxConfig {
        TxConfig {
            ptt_port: std::env::var("DIGITUI_PTT").unwrap_or_else(|_| {
                // when there is no single match, opening the pattern fails and names what was looked for
                find_ptt_port(Path::new(BY_ID)).unwrap_or_else(|| format!("{BY_ID}/*CP2105*-if01-port0"))
            }),
            sink: "qsstv_tx".into(),
            level: 0.25,
            wpm: 20.0,
            max_secs: 90.0,
            lead_ms: 300,
            tail_ms: 300,
        }
    }
}

const BY_ID: &str = "/dev/serial/by-id";

/// The CP2105 if01 port in `dir`. None if there is none, or several: guessing could key the wrong device.
pub fn find_ptt_port(dir: &Path) -> Option<String> {
    let mut found = std::fs::read_dir(dir).ok()?.flatten().filter(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.contains("CP2105") && name.ends_with("-if01-port0")
    });
    let port = found.next()?;
    found.next().is_none().then(|| port.path().to_string_lossy().into_owned())
}

/// RTS-keyed PTT. The port is opened once at start-up and kept open: opening a serial port
/// asserts RTS, so doing it at transmit time would key the radio before we are ready.
pub struct Ptt {
    f: File,
}

impl Ptt {
    pub fn open(path: &str) -> Result<Ptt, String> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("PTT port {path}: {e}"))?;
        let p = Ptt { f };
        p.set(false)?;
        Ok(p)
    }

    pub fn set(&self, on: bool) -> Result<(), String> {
        let bit: libc::c_int = libc::TIOCM_RTS;
        let req = if on { libc::TIOCMBIS } else { libc::TIOCMBIC };
        // SAFETY: valid open tty fd and a pointer to a live c_int.
        let r = unsafe { libc::ioctl(self.f.as_raw_fd(), req, &bit) };
        if r == 0 { Ok(()) } else { Err(format!("PTT ioctl failed: {}", std::io::Error::last_os_error())) }
    }
}

/// Unkeys on drop, so a panic or early return can never leave the radio transmitting.
struct Keyed<'a>(&'a Ptt);
impl Drop for Keyed<'_> {
    fn drop(&mut self) {
        let _ = self.0.set(false);
    }
}

/// Audio for `text` in the current mode, or an error if the mode cannot transmit.
pub fn build(s: &Settings, text: &str, cfg: &TxConfig) -> Result<Vec<f32>, String> {
    let f = s.freq as f64;
    let mut x = match s.mode {
        Mode::Cw => {
            let t: String = text.to_ascii_uppercase().chars().filter(|c| *c == ' ' || crate::cw::MORSE.iter().any(|(_, m)| m == c)).collect();
            gen_cw(&t, f, cfg.wpm as f64)
        }
        Mode::Psk31 | Mode::Psk63 => {
            let t: String = text.chars().filter(|c| c.is_ascii() && (*c as u32) < 128).collect();
            gen_psk(&t, f, if s.mode == Mode::Psk31 { 31.25 } else { 62.5 }, 0)
        }
        Mode::Rtty => {
            let t: String = text
                .to_ascii_uppercase()
                .chars()
                .filter(|c| *c == ' ' || *c == '\n' || LTRS.contains(c) || FIGS.contains(c))
                .collect();
            gen_rtty(&t, f, s.shift as f64, s.baud as f64, s.reverse)
        }
        m => return Err(format!("transmit is not supported in {} mode", m.name())),
    };
    // the generators peak at 0.3
    let g = cfg.level / 0.3;
    for v in x.iter_mut() {
        *v *= g;
    }
    if x.len() as f32 / RATE as f32 > cfg.max_secs {
        return Err(format!("too long: {:.0} s (limit {:.0} s)", x.len() as f32 / RATE as f32, cfg.max_secs));
    }
    Ok(x)
}

/// Key, play, unkey on a background thread. Setting `abort` stops it within ~50 ms.
pub fn spawn(ptt: Arc<Ptt>, cfg: TxConfig, samples: Vec<f32>, abort: Arc<AtomicBool>, ev: Sender<Ev>) {
    std::thread::spawn(move || {
        let res = run(&ptt, &cfg, &samples, &abort);
        let _ = ptt.set(false);
        let _ = ev.send(Ev::TxDone(res.err()));
    });
}

fn wait(ms: u64, abort: &AtomicBool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) && !abort.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run(ptt: &Ptt, cfg: &TxConfig, samples: &[f32], abort: &AtomicBool) -> Result<(), String> {
    let mut child = Command::new("pacat")
        .args(["--playback", "-d", &cfg.sink, "--format=float32le", "--rate=12000", "--channels=1"])
        .args(["--client-name=digitui", "--stream-name=digitui TX"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start pacat: {e}"))?;
    let _key = Keyed(ptt);
    ptt.set(true)?;
    wait(cfg.lead_ms, abort);
    let mut stdin = child.stdin.take().unwrap();
    let chunk = RATE / 10;
    let start = Instant::now();
    let mut sent = 0usize;
    for c in samples.chunks(chunk) {
        if abort.load(Ordering::Relaxed) {
            break;
        }
        let bytes: Vec<u8> = c.iter().flat_map(|v| v.to_le_bytes()).collect();
        if stdin.write_all(&bytes).is_err() {
            break;
        }
        sent += c.len();
        // do not run more than ~0.5 s ahead of real time, so an abort takes effect quickly
        while !abort.load(Ordering::Relaxed) && (sent as f64 / RATE as f64) - start.elapsed().as_secs_f64() > 0.5 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    drop(stdin);
    // let the buffered audio play out
    while !abort.load(Ordering::Relaxed) {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    wait(cfg.tail_ms, abort);
    Ok(())
}
