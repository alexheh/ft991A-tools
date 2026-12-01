//! Radio/slot engine: runs in its own thread. Owns CAT, audio capture, decoding,
//! transmitting (via ft8tx.sh) and the FT8 QSO state machine.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use crate::audio::{write_wav, Shared};
use crate::settings;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_TX_EXTRA: u32 = 6;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Cq,
    ToMe,
    Other,
}

#[derive(Clone, Debug)]
pub struct Msg {
    pub slot: i64,
    pub time: String,
    pub snr: f32,
    pub dt: String,
    pub hz: u32,
    pub text: String,
    pub tokens: Vec<String>,
    pub kind: Kind,
}

impl Msg {
    /// Callsign of a CQ caller ("CQ Q1ABC AA00", "CQ DX Q1ABC AA00").
    pub fn cq_call(&self) -> Option<String> {
        if self.tokens.first().map(|s| s.as_str()) != Some("CQ") {
            return None;
        }
        let t1 = self.tokens.get(1)?;
        if t1.chars().any(|c| c.is_ascii_digit()) {
            Some(t1.clone())
        } else {
            self.tokens.get(2).cloned()
        }
    }
}

pub enum Cmd {
    Cq(u32),
    Answer { call: String, their_slot: i64 },
    Abort,
    SetFreq(u64),
    SetAudio(u32),
    SetVol(f32),
    Arm(bool),
    SetCall(String),
    SetGrid(String),
    Quit,
}

pub enum Ev {
    Decodes(Vec<Msg>),
    Status { freq: u64, mode: String, ptt: bool, strength_db: f32 },
    Log(String),
    Meter(String),
    State(String),
    Activity(String), // what the engine is doing right now (RX/TX + slot)
    Spectrum(Vec<u8>),
    Call(String), // the callsign was changed and saved
    Grid(String), // the grid locator was changed and saved
}

#[derive(Clone, Debug)]
enum St {
    Idle,
    /// CQ sent (or about to be), `left` CQs remain after the current one
    Cq { left: u32 },
    /// We called `partner`; waiting for their answer. `calls_left` more attempts.
    Call { partner: String, calls_left: u32 },
    Qso { partner: String, last: String, psnr: f32, tries: u32, out: String, done: bool },
}

fn now_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}
fn parity(slot: i64) -> i64 {
    (slot / 15) % 2
}
fn hms(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).unwrap().format("%H:%M:%S").to_string()
}
fn stamp(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).unwrap().format("%Y-%m-%d %H:%M:%S").to_string()
}
pub fn report(snr: f32) -> String {
    let v = snr.round().clamp(-30.0, 32.0) as i32;
    format!("{}{:02}", if v < 0 { '-' } else { '+' }, v.abs())
}

pub struct Engine {
    tx: Sender<Ev>,
    rx: Receiver<Cmd>,
    dir: PathBuf,
    shared: Arc<Shared>,
    // empty until saved; TX is refused while either is
    call: String,
    grid: String,
    audio: u32,
    vol: f32,
    armed: bool,
    freq: u64,
    st: St,
    pending: Option<(String, i64)>, // (message, not_before epoch)
    tx_par: i64,
    tx_count: u32,
    tx_cap: u32,
    awaiting: bool,
    quit: bool,
}

impl Engine {
    pub fn new(tx: Sender<Ev>, rx: Receiver<Cmd>, shared: Arc<Shared>, call: String, grid: String) -> Self {
        let dir = PathBuf::from(
            std::env::var("FT8_DIR").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../ft8").into()),
        );
        Engine {
            tx,
            rx,
            dir,
            shared,
            call,
            grid,
            audio: 800,
            vol: 0.9,
            armed: false,
            freq: 0,
            st: St::Idle,
            pending: None,
            tx_par: 0,
            tx_count: 0,
            tx_cap: 0,
            awaiting: false,
            quit: false,
        }
    }

    fn log(&self, s: impl Into<String>) {
        let _ = self.tx.send(Ev::Log(s.into()));
    }
    fn state(&self, s: impl Into<String>) {
        let _ = self.tx.send(Ev::State(s.into()));
    }
    fn rig(&self, args: &[&str]) -> String {
        let mut c = Command::new("rigctl");
        c.args(["-m", "1035", "-r", "/dev/ttyUSB0", "-s", "38400"]).args(args);
        match c.stderr(Stdio::null()).output() {
            Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
            Err(_) => String::new(),
        }
    }
    fn poll_status(&mut self) {
        let out = self.rig(&["f", "m", "l", "STRENGTH", "t"]);
        let l: Vec<&str> = out.lines().collect();
        if l.len() >= 5 {
            self.freq = l[0].trim().parse().unwrap_or(self.freq);
            let _ = self.tx.send(Ev::Status {
                freq: self.freq,
                mode: l[1].trim().to_string(),
                ptt: l[4].trim() == "1",
                strength_db: l[3].trim().parse().unwrap_or(-60.0),
            });
        }
    }

    fn set_state_text(&self) {
        let t = match &self.st {
            St::Idle => "Idle (monitoring)".to_string(),
            St::Cq { left } => format!("Calling CQ ({} more after this)", left),
            St::Call { partner, .. } => format!("Calling {}", partner),
            St::Qso { partner, out, .. } => format!("QSO with {} - next: {}", partner, out),
        };
        self.state(t);
    }

    /// Handle commands; returns true if an abort was requested.
    fn handle_cmds(&mut self) -> bool {
        let mut abort = false;
        loop {
            match self.rx.try_recv() {
                Ok(Cmd::Quit) => {
                    self.quit = true;
                    abort = true;
                }
                Ok(Cmd::Abort) => {
                    self.st = St::Idle;
                    self.pending = None;
                    self.awaiting = false;
                    self.log("Aborted.");
                    self.set_state_text();
                    abort = true;
                }
                Ok(Cmd::SetFreq(hz)) => {
                    self.rig(&["F", &hz.to_string()]);
                    self.log(format!("Frequency set to {:.3} kHz", hz as f64 / 1000.0));
                    self.poll_status();
                }
                Ok(Cmd::SetAudio(a)) => {
                    self.audio = a;
                    self.log(format!("TX audio frequency {} Hz", a));
                }
                Ok(Cmd::SetVol(v)) => {
                    self.vol = v;
                    self.log(format!("TX drive {:.0}%", v * 100.0));
                }
                Ok(Cmd::Arm(b)) => {
                    self.armed = b;
                    self.log(if b { "TX ARMED" } else { "TX disarmed" });
                    if !b {
                        self.st = St::Idle;
                        self.pending = None;
                        self.awaiting = false;
                        self.set_state_text();
                    }
                }
                Ok(Cmd::SetCall(c)) => self.set_call(&c),
                Ok(Cmd::SetGrid(g)) => self.set_grid(&g),
                Ok(Cmd::Cq(n)) => {
                    if let Some(hint) = self.missing_setting() {
                        self.log(hint);
                    } else if !self.armed {
                        self.log("TX is not armed (press t).");
                    } else {
                        self.start_cq(n);
                    }
                }
                Ok(Cmd::Answer { call, their_slot }) => {
                    if let Some(hint) = self.missing_setting() {
                        self.log(hint);
                    } else if !self.armed {
                        self.log("TX is not armed (press t).");
                    } else {
                        self.start_answer(call, their_slot);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.quit = true;
                    abort = true;
                    break;
                }
            }
        }
        abort
    }

    fn missing_setting(&self) -> Option<&'static str> {
        if self.call.is_empty() {
            Some("Set your callsign first (press s).")
        } else if self.grid.is_empty() {
            Some("Set your grid locator first (press g).")
        } else {
            None
        }
    }

    fn set_call(&mut self, input: &str) {
        if let Some(call) = self.save_setting("Callsign", input, settings::parse_call, settings::callsign_path()) {
            self.call = call.clone();
            let _ = self.tx.send(Ev::Call(call));
        }
    }

    fn set_grid(&mut self, input: &str) {
        if let Some(grid) = self.save_setting("Grid", input, settings::parse_grid, settings::grid_path()) {
            self.grid = grid.clone();
            let _ = self.tx.send(Ev::Grid(grid));
        }
    }

    /// Validates and saves a new setting; returns the value to use from now on.
    fn save_setting(&self, name: &str, input: &str, parse: fn(&str) -> Option<String>, path: PathBuf) -> Option<String> {
        if !matches!(self.st, St::Idle) {
            self.log("Abort the current CQ/QSO (x) before changing settings.");
            return None;
        }
        let Some(value) = parse(input) else {
            self.log(format!("{name} not valid: {input}"));
            return None;
        };
        match settings::save(&path, &value) {
            Ok(()) => self.log(format!("{name} {value} saved to {}", path.display())),
            Err(e) => self.log(format!("{name} {value} set for this session only, could not save: {e}")),
        }
        Some(value)
    }

    fn start_cq(&mut self, n: u32) {
        let nb = now_f() as i64 + 4;
        self.tx_par = parity(((nb + 14) / 15) * 15);
        self.pending = Some((format!("CQ {} {}", self.call, self.grid), nb));
        self.st = St::Cq { left: n.saturating_sub(1) };
        self.tx_count = 0;
        self.tx_cap = n + MAX_TX_EXTRA;
        self.log(format!("Starting CQ ({} rounds)", n));
        self.set_state_text();
    }

    fn start_answer(&mut self, call: String, their_slot: i64) {
        // we transmit in the opposite slot parity to the station we answer
        self.tx_par = 1 - parity(their_slot);
        self.pending = Some((format!("{} {} {}", call, self.call, self.grid), now_f() as i64));
        self.st = St::Call { partner: call.clone(), calls_left: 1 };
        self.tx_count = 0;
        self.tx_cap = 2 + MAX_TX_EXTRA;
        self.log(format!("Calling {}", call));
        self.set_state_text();
    }

    fn next_boundary(&self) -> i64 {
        let n = now_f();
        ((n / 15.0).floor() as i64 + 1) * 15
    }

    pub fn run(mut self) {
        self.poll_status();
        self.log("Engine started. TX is disarmed (press t to arm).");
        while !self.quit {
            self.handle_cmds();
            if self.quit {
                break;
            }
            let slot = self.next_boundary();
            let will_tx = self.tx_due(slot);
            // wake early for a transmission so the radio is keyed before the slot starts
            let wake = slot as f64 - if will_tx { 1.6 } else { 0.05 };
            while now_f() < wake {
                if self.handle_cmds() && self.quit {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if self.quit {
                break;
            }
            if will_tx {
                if self.tx_due(slot) {
                    self.do_tx(slot);
                }
                // else: aborted while waiting, skip this slot
            } else {
                // the state may have changed to want a TX in this slot; RX otherwise
                self.do_rx(slot);
            }
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        self.rig(&["T", "0"]);
    }

    fn tx_due(&self, slot: i64) -> bool {
        match &self.pending {
            Some((_, nb)) => self.armed && parity(slot) == self.tx_par && slot >= *nb,
            None => false,
        }
    }

    // ---------- transmit ----------
    fn do_tx(&mut self, slot: i64) {
        let (text, _) = self.pending.take().unwrap();
        if self.tx_count >= self.tx_cap {
            self.log("Transmit limit reached, stopping.");
            self.st = St::Idle;
            self.set_state_text();
            return;
        }
        self.tx_count += 1;
        let wav = std::env::temp_dir().join(format!("ft8tui_tx_{}.wav", std::process::id()));
        let gen_status = Command::new(self.dir.join("ft8_lib/gen_ft8"))
            .arg(&text)
            .arg(&wav)
            .arg(self.audio.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !matches!(gen_status, Ok(s) if s.success()) {
            self.log("Could not generate message.");
            self.st = St::Idle;
            return;
        }
        let _ = self.tx.send(Ev::Activity(format!("TX {} UTC: {}", hms(slot), text)));
        self.log(format!("{} TX  {}", hms(slot), text));
        let child = Command::new(self.dir.join("ft8tx.sh"))
            .arg(&wav)
            .arg(format!("{}", self.vol))
            .env("FT8_SLOT", slot.to_string())
            .env("FT8_FAST", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                self.log(format!("Could not start ft8tx.sh: {e}"));
                self.st = St::Idle;
                return;
            }
        };
        // forward meter lines
        let so = child.stdout.take().unwrap();
        let se = child.stderr.take().unwrap();
        let tx1 = self.tx.clone();
        let t1 = std::thread::spawn(move || {
            for l in BufReader::new(so).lines().map_while(Result::ok) {
                if l.contains("ALC=") {
                    let _ = tx1.send(Ev::Meter(l));
                } else if l.contains("ABORT") || l.contains("unkey") {
                    let _ = tx1.send(Ev::Log(l));
                }
            }
        });
        let tx2 = self.tx.clone();
        let t2 = std::thread::spawn(move || {
            for l in BufReader::new(se).lines().map_while(Result::ok) {
                let _ = tx2.send(Ev::Log(format!("tx: {l}")));
            }
        });
        let mut aborted = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(_) => break,
            }
            if self.handle_cmds() {
                // abort: ask the script to stop (it unkeys in its trap)
                let _ = Command::new("kill").arg(child.id().to_string()).status();
                aborted = true;
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = t1.join();
        let _ = t2.join();
        let _ = std::fs::remove_file(&wav);
        // make sure we're back in receive
        let ptt = self.rig(&["t"]);
        if ptt.trim() == "1" {
            self.rig(&["T", "0"]);
            self.log("Radio was still keyed, unkeyed it.");
        }
        let _ = self.tx.send(Ev::Meter(String::new()));
        if aborted {
            self.st = St::Idle;
            self.pending = None;
            self.awaiting = false;
            self.set_state_text();
            return;
        }
        self.after_tx(slot, &text);
    }

    fn after_tx(&mut self, slot: i64, _text: &str) {
        match self.st.clone() {
            St::Qso { done: true, partner, .. } => {
                self.log(format!("QSO with {} complete.", partner));
                self.st = St::Idle;
            }
            St::Idle => {}
            _ => self.awaiting = true,
        }
        let _ = slot;
        self.set_state_text();
    }

    // ---------- receive ----------
    fn do_rx(&mut self, slot: i64) {
        let _ = self.tx.send(Ev::Activity(format!("RX {} UTC", hms(slot))));
        // wait for the slot's signal to finish (FT8 ends ~13.1 s into the slot)
        let end = slot as f64 + 13.95;
        let mut last_poll = now_f();
        while now_f() < end {
            if self.handle_cmds() || self.quit {
                return;
            }
            if now_f() - last_poll > 3.0 {
                self.poll_status();
                last_poll = now_f();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let samples = match self.shared.extract(slot as f64, 13.7) {
            Some(v) => v,
            None => {
                // happens for the first, partial slot after start-up
                let _ = self.tx.send(Ev::Decodes(vec![]));
                return;
            }
        };
        let wav = std::env::temp_dir().join(format!("ft8tui_rx_{}.wav", std::process::id()));
        if write_wav(&wav, &samples).is_err() {
            self.log("could not write temp wav");
            return;
        }
        let out = Command::new(self.dir.join("ft8_lib/decode_ft8"))
            .arg(&wav)
            .stderr(Stdio::null())
            .output();
        let _ = std::fs::remove_file(&wav);
        let mut msgs = Vec::new();
        if let Ok(o) = out {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let p: Vec<&str> = line.split_whitespace().collect();
                if p.len() >= 6 && p[0].len() == 6 && p[0].chars().all(|c| c.is_ascii_digit()) && p[4] == "~" {
                    let tokens: Vec<String> = p[5..].iter().map(|s| s.to_string()).collect();
                    if tokens.first().map(|s| s.starts_with("Error")).unwrap_or(true) {
                        continue; // decoder found a signal it could not unpack
                    }
                    let kind = if tokens.first().map(|s| s.as_str()) == Some(self.call.as_str()) {
                        Kind::ToMe
                    } else if tokens.first().map(|s| s.as_str()) == Some("CQ") {
                        Kind::Cq
                    } else {
                        Kind::Other
                    };
                    msgs.push(Msg {
                        slot,
                        time: hms(slot),
                        snr: p[1].parse().unwrap_or(0.0),
                        dt: p[2].to_string(),
                        hz: p[3].parse().unwrap_or(0),
                        text: tokens.join(" "),
                        tokens,
                        kind,
                    });
                }
            }
        }
        self.write_log(slot, &msgs);
        self.after_rx(slot, &msgs);
        let _ = self.tx.send(Ev::Decodes(msgs));
        self.poll_status();
    }

    fn write_log(&self, slot: i64, msgs: &[Msg]) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.dir.join("ft8_log.txt")) {
            for m in msgs {
                let _ = writeln!(
                    f,
                    "{} UTC  {} Hz  SNR {:+.1}  dt {}  +{} Hz  {}",
                    stamp(slot),
                    self.freq,
                    m.snr,
                    m.dt,
                    m.hz,
                    m.text
                );
            }
        }
    }

    // ---------- QSO logic ----------
    fn after_rx(&mut self, slot: i64, msgs: &[Msg]) {
        if !matches!(self.st, St::Idle) {
            if !self.awaiting {
                return; // still waiting for our own transmission slot
            }
            self.awaiting = false;
        }
        let st = self.st.clone();
        match st {
            St::Idle => {}
            St::Cq { left } => {
                // reply to our CQ?
                if let Some(m) = msgs.iter().find(|m| m.tokens.first().map(|s| s.as_str()) == Some(self.call.as_str()) && m.tokens.len() >= 2) {
                    let partner = m.tokens[1].clone();
                    let last = m.tokens.get(2).cloned().unwrap_or_default();
                    self.log(format!("{} REPLY from {}: {}", hms(slot), partner, m.text));
                    self.begin_qso(slot, partner, last, m.snr);
                } else if left > 0 {
                    self.st = St::Cq { left: left - 1 };
                    self.pending = Some((format!("CQ {} {}", self.call, self.grid), slot + 15));
                    self.log(format!("{} no answer, CQ again", hms(slot)));
                } else {
                    self.log(format!("{} no answer, stopping", hms(slot)));
                    self.st = St::Idle;
                    self.pending = None;
                }
            }
            St::Call { partner, calls_left } => {
                if let Some(m) = msgs.iter().find(|m| m.tokens.len() >= 3 && m.tokens[0] == self.call && m.tokens[1] == partner) {
                    self.log(format!("{} {}: {}", hms(slot), partner, m.text));
                    let last = m.tokens[2].clone();
                    self.begin_qso(slot, partner, last, m.snr);
                } else if calls_left > 0 {
                    self.st = St::Call { partner: partner.clone(), calls_left: calls_left - 1 };
                    self.pending = Some((format!("{} {} {}", partner, self.call, self.grid), slot + 15));
                    self.log(format!("{} no answer from {}, calling again", hms(slot), partner));
                } else {
                    self.log(format!("{} {} did not answer", hms(slot), partner));
                    self.st = St::Idle;
                    self.pending = None;
                }
            }
            St::Qso { partner, last: _, psnr, tries, out, done } => {
                if done {
                    return;
                }
                if let Some(m) = msgs.iter().find(|m| m.tokens.len() >= 3 && m.tokens[0] == self.call && m.tokens[1] == partner) {
                    self.log(format!("{} {}: {}", hms(slot), partner, m.text));
                    let last = m.tokens[2].clone();
                    self.begin_qso(slot, partner, last, m.snr);
                } else if tries + 1 >= 3 {
                    self.log(format!("{} {} stopped answering, giving up", hms(slot), partner));
                    self.st = St::Idle;
                    self.pending = None;
                } else {
                    self.log(format!("{} no answer from {} ({}/3)", hms(slot), partner, tries + 1));
                    self.pending = Some((out.clone(), slot + 15));
                    self.st = St::Qso { partner, last: String::new(), psnr, tries: tries + 1, out, done };
                }
            }
        }
        self.set_state_text();
    }

    /// Decide our next message from their last message and queue it.
    fn begin_qso(&mut self, slot: i64, partner: String, last: String, psnr: f32) {
        let is_rpt = |s: &str| {
            let b = s.as_bytes();
            b.len() == 3 && (b[0] == b'+' || b[0] == b'-') && b[1..].iter().all(|c| c.is_ascii_digit())
        };
        let (out, done) = if last.starts_with('R') && is_rpt(&last[1..]) {
            (format!("{} {} RR73", partner, self.call), true)
        } else if last == "RR73" || last == "RRR" || last == "73" {
            (format!("{} {} 73", partner, self.call), true)
        } else if is_rpt(&last) {
            (format!("{} {} R{}", partner, self.call, report(psnr)), false)
        } else {
            (format!("{} {} {}", partner, self.call, report(psnr)), false)
        };
        self.pending = Some((out.clone(), slot + 15));
        self.st = St::Qso { partner, last, psnr, tries: 0, out, done };
    }
}
