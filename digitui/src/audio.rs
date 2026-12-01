//! Audio capture from a PulseAudio/PipeWire source via `parec` (12 kHz mono s16le).
//! The default source is QSSTV's `qsstv_rx.monitor` (see qsstv-ft991a/qsstv_sink.sh),
//! so digitui hears exactly what QSSTV hears and can run alongside it.

use crate::engine::{Ev, In};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_SOURCE: &str = "qsstv_rx.monitor";

fn has_source(src: &str) -> bool {
    Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some(src)))
        .unwrap_or(false)
}

/// Make sure the source exists; for the QSSTV sink, bring it up with qsstv_sink.sh.
pub fn ensure_source(src: &str) -> Result<(), String> {
    if has_source(src) {
        return Ok(());
    }
    if src == DEFAULT_SOURCE {
        let script = std::env::var("DIGITUI_SINK_SCRIPT").unwrap_or_else(|_| {
            // a qsstv-ft991a checkout next to this repository
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../qsstv-ft991a/qsstv_sink.sh").into()
        });
        let _ = Command::new(&script).arg("up").stdout(Stdio::null()).stderr(Stdio::null()).status();
        if has_source(src) {
            return Ok(());
        }
        return Err(format!("source {src} not found (radio on / USB plugged in? tried {script} up)"));
    }
    Err(format!("source {src} not found (see: pactl list short sources)"))
}

pub fn spawn(source: String, tx: Sender<In>, ev: Sender<Ev>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let child = Command::new("parec")
                .args(["-d", &source, "--format=s16le", "--rate=12000", "--channels=1", "--latency-msec=40"])
                .args(["--client-name=digitui", "--stream-name=digitui RX"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    let _ = ev.send(Ev::Log(format!("audio: cannot start parec: {e}")));
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            let mut out = child.stdout.take().unwrap();
            let mut raw = [0u8; 4800];
            let mut carry: Option<u8> = None;
            loop {
                let n = match out.read(&mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut bytes = Vec::with_capacity(n + 1);
                if let Some(c) = carry.take() {
                    bytes.push(c);
                }
                bytes.extend_from_slice(&raw[..n]);
                if bytes.len() % 2 == 1 {
                    carry = bytes.pop();
                }
                let samples: Vec<f32> =
                    bytes.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect();
                if tx.send(In::Audio(samples)).is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            if !stop.load(Ordering::Relaxed) {
                let _ = ev.send(Ev::Log(format!("audio: capture from {source} stopped, retrying...")));
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    });
}
