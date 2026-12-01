//! Continuous audio capture (ffmpeg -> 12 kHz mono s16le on a pipe).
//! Feeds a ring buffer (for slot decoding) and an FFT (for the waterfall).

use crate::engine::Ev;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const RATE: usize = 12000;
const KEEP: usize = RATE * 40;
const FFT_N: usize = 2048;
const HOP: usize = 3000; // 0.25 s
pub const BINS: usize = 512; // 0 .. 3000 Hz

pub struct Ring {
    buf: Vec<i16>,
    total: u64, // samples ever received
    t0: f64,    // estimated wall-clock time of sample 0
    last_t: f64,
}

pub struct Shared {
    pub ring: Mutex<Ring>,
    pub stop: AtomicBool,
}

fn now_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            ring: Mutex::new(Ring { buf: Vec::new(), total: 0, t0: f64::MAX, last_t: 0.0 }),
            stop: AtomicBool::new(false),
        })
    }

    /// Samples for [start, start+len) seconds of wall-clock time, if fully buffered.
    pub fn extract(&self, start: f64, len: f64) -> Option<Vec<i16>> {
        let r = self.ring.lock().ok()?;
        if r.t0 == f64::MAX {
            return None;
        }
        let first = ((start - r.t0) * RATE as f64).round() as i64;
        let n = (len * RATE as f64) as i64;
        let base = r.total as i64 - r.buf.len() as i64;
        if first < base || first + n > r.total as i64 {
            return None;
        }
        let a = (first - base) as usize;
        Some(r.buf[a..a + n as usize].to_vec())
    }
}

pub fn write_wav(path: &std::path::Path, samples: &[i16]) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = (samples.len() * 2) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // mono
    f.write_all(&(RATE as u32).to_le_bytes())?;
    f.write_all(&((RATE * 2) as u32).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

fn fft(re: &mut [f32], im: &mut [f32]) {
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
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        for i in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (i + k, i + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
}

/// 512 bins covering 0..3000 Hz, scaled 0..255 relative to the median (noise floor).
fn spectrum(win: &[i16], hann: &[f32]) -> Vec<u8> {
    let mut re: Vec<f32> = win.iter().zip(hann).map(|(s, w)| *s as f32 / 32768.0 * w).collect();
    let mut im = vec![0.0f32; FFT_N];
    fft(&mut re, &mut im);
    let db: Vec<f32> = (0..BINS).map(|i| 10.0 * (re[i] * re[i] + im[i] * im[i] + 1e-12).log10()).collect();
    let mut sorted = db.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = sorted[BINS / 2];
    db.iter().map(|d| (((d - med + 3.0) / 45.0) * 255.0).clamp(0.0, 255.0) as u8).collect()
}

pub fn spawn(shared: Arc<Shared>, ev: Sender<Ev>, dev: String) {
    std::thread::spawn(move || {
        let hann: Vec<f32> = (0..FFT_N)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / FFT_N as f32).cos())
            .collect();
        while !shared.stop.load(Ordering::Relaxed) {
            let child = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-f", "alsa", "-ar", "48000", "-ac", "2", "-i"])
                .arg(&dev)
                .args(["-ac", "1", "-ar", "12000", "-f", "s16le", "-flush_packets", "1", "-"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    let _ = ev.send(Ev::Log(format!("audio: cannot start ffmpeg: {e}")));
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            {
                let mut r = shared.ring.lock().unwrap();
                r.buf.clear();
                r.total = 0;
                r.t0 = f64::MAX;
            }
            let mut out = child.stdout.take().unwrap();
            let mut raw = vec![0u8; 4096];
            let mut carry: Option<u8> = None;
            let mut since_fft = 0usize;
            loop {
                if shared.stop.load(Ordering::Relaxed) {
                    break;
                }
                let n = match out.read(&mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let t = now_f();
                let mut samples: Vec<i16> = Vec::with_capacity(n / 2 + 1);
                let mut bytes = raw[..n].to_vec();
                if let Some(c) = carry.take() {
                    bytes.insert(0, c);
                }
                if bytes.len() % 2 == 1 {
                    carry = bytes.pop();
                }
                for c in bytes.chunks_exact(2) {
                    samples.push(i16::from_le_bytes([c[0], c[1]]));
                }
                let mut win: Option<Vec<i16>> = None;
                {
                    let mut r = shared.ring.lock().unwrap();
                    r.buf.extend_from_slice(&samples);
                    r.total += samples.len() as u64;
                    if r.buf.len() > KEEP {
                        let cut = r.buf.len() - KEEP;
                        r.buf.drain(0..cut);
                    }
                    // clock estimate: arrival time is never early, so track the minimum
                    let est = t - r.total as f64 / RATE as f64;
                    let dt = if r.last_t > 0.0 { t - r.last_t } else { 0.0 };
                    r.t0 = if r.t0 == f64::MAX { est } else { (r.t0 + dt * 1e-4).min(est) };
                    r.last_t = t;
                    since_fft += samples.len();
                    if since_fft >= HOP && r.buf.len() >= FFT_N {
                        since_fft = 0;
                        win = Some(r.buf[r.buf.len() - FFT_N..].to_vec());
                    }
                }
                if let Some(w) = win {
                    if ev.send(Ev::Spectrum(spectrum(&w, &hann))).is_err() {
                        shared.stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            if !shared.stop.load(Ordering::Relaxed) {
                let _ = ev.send(Ev::Log("audio: capture stopped, restarting...".into()));
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    });
}
