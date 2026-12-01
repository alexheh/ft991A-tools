//! "ALL" mode: find every narrow carrier in the passband and decode each one:
//! keyed carriers as CW, steady ones as PSK31. Lines are tagged `freq CW|PSK text`.

use crate::cw::Cw;
use crate::dsp::{Spectrogram, BINS, BIN_HZ, RATE};
use std::collections::VecDeque;
use crate::psk::Psk;
use crate::engine::{Decoder, Mode, Settings, Status};

const LO_HZ: f32 = 350.0;
const HI_HZ: f32 = 2800.0;
const MAX_CH: usize = 12;
/// Peak must exceed the median noise power by this factor (~9 dB).
const THRESH: f32 = 6.0;
/// Carriers closer than this are treated as one signal (keying sidebands).
const MERGE_HZ: f32 = 40.0;
/// A peak this much weaker than a stronger one within SPUR_HZ is taken as its spur/splatter.
const SPUR_HZ: f32 = 400.0;
const SPUR_RATIO: f32 = 16.0;
/// Rows (0.2 s each) a carrier must persist at one frequency before it gets a decoder.
const CONFIRM_ROWS: u32 = 4;
/// Per-row (0.2 s) smoothing of the detection spectrum: ~1 s time constant.
const HOLD_RATE: f32 = 0.15;
/// Audio kept so a new channel can decode what was sent before it was detected.
const REPLAY: usize = 5 * RATE;
/// Rows (0.2 s each) a channel may go unseen before it is dropped.
const DROP_ROWS: u32 = 150;

struct Chan {
    freq: f32,
    cw: Cw,
    psk: Psk,
    /// Last text came from the PSK31 decoder (steady carrier) rather than CW.
    psk_mode: bool,
    unseen: u32,
    pending: String,
    quiet: u32,
    /// Set once the channel has produced a plausible word; until then its text is held back.
    confirmed: bool,
}

const DIT_LETTERS: &str = "EITSH5*";

/// A word that noise rarely produces: a known contest/QSO word, a callsign-like token,
/// or 4+ characters with no unknown symbols that is not just dit letters.
fn plausible(w: &str) -> bool {
    let w = w.trim();
    if ["CQ", "DE", "TEST", "QRZ", "5NN", "599", "73", "TU", "QSO", "RST", "PSE", "UR", "AGN"].contains(&w) {
        return true;
    }
    if w.contains('*') || w.len() < 3 {
        return false;
    }
    let mut d: Vec<char> = w.chars().collect();
    d.sort();
    d.dedup();
    let call = w.len() >= 4 && w.chars().any(|c| c.is_ascii_digit()) && w.chars().any(|c| c.is_ascii_alphabetic());
    call || (w.len() >= 4 && d.len() >= 3 && w.chars().any(|c| !DIT_LETTERS.contains(c)))
}

/// Words made only of dit letters (E, I, T, S, H, 5) or containing unknown symbols are noise.
fn noise_word_cw(w: &str) -> bool {
    w.contains('*') || (w != "TEST" && w.chars().all(|c| DIT_LETTERS.contains(c)))
}

/// PSK31 text from noise looks like random single letters and symbols; real text has vowel-bearing words.
fn plausible_psk(w: &str) -> bool {
    let w = w.trim();
    let ok = |c: char| c.is_ascii_alphanumeric() || ".,/-?'".contains(c);
    w.len() >= 3 && w.chars().all(ok) && (w.chars().any(|c| "aeiouAEIOU".contains(c)) || w.chars().any(|c| c.is_ascii_digit()))
}

fn noise_word_psk(w: &str) -> bool {
    w.len() == 1 && !"aAI0123456789".contains(w) || !w.chars().all(|c| c.is_ascii_graphic())
}

pub struct Multi {
    spec: Spectrogram,
    hold: Vec<f32>,
    chans: Vec<Chan>,
    last: Option<usize>,
    last_psk: bool,
    sq: f32,
    /// Carriers seen recently but not yet promoted to a channel: (freq, consecutive rows).
    cands: Vec<(f32, u32)>,
    ring: VecDeque<f32>,
}

impl Multi {
    pub fn new(s: &Settings) -> Multi {
        Multi { spec: Spectrogram::new(), hold: vec![0.0; BINS + 1], chans: Vec::new(), last: None, last_psk: false, sq: s.squelch, cands: Vec::new(), ring: VecDeque::new() }
    }

    /// Median power in a ±150 Hz window around bin `i`, skipping the carrier's own skirts.
    fn local_floor(&self, i: usize) -> f32 {
        let w = (150.0 / BIN_HZ) as usize;
        let mut v: Vec<f32> = (i.saturating_sub(w).max(1)..(i + w).min(BINS - 1))
            .filter(|k| k.abs_diff(i) > 6)
            .map(|k| self.hold[k])
            .collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2].max(1e-12)
    }

    /// Update the slow-average spectrum and return the carrier frequencies currently present.
    fn peaks(&mut self) -> Vec<(f32, f32)> {
        for i in 0..BINS {
            self.hold[i] += (self.spec.avg[i] - self.hold[i]) * HOLD_RATE;
        }
        let (a, b) = ((LO_HZ / BIN_HZ) as usize, (HI_HZ / BIN_HZ) as usize);
        let mut cand: Vec<(usize, f32)> = (a..b)
            .filter(|&i| (i - 3..=i + 3).all(|k| self.hold[k] <= self.hold[i]) && self.hold[i] > self.local_floor(i) * THRESH)
            .map(|i| (i, self.hold[i]))
            .collect();
        cand.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap());
        let mut out: Vec<(f32, f32)> = Vec::new();
        for (i, p) in cand {
            // power-weighted centre over ±45 Hz, recentred once: idle PSK31 is two tones at ±15.6 Hz,
            // so the strongest bin can sit on a sideband while the centroid is the carrier
            let floor = self.local_floor(i);
            let mut c = i as f32;
            for _ in 0..2 {
                let (mut sw, mut sf) = (0.0f32, 0.0f32);
                let lo = (c as usize).saturating_sub(15).max(1);
                for k in lo..=((c as usize) + 15).min(BINS - 1) {
                    let w = (self.hold[k] - floor).max(0.0);
                    sw += w;
                    sf += w * k as f32;
                }
                if sw > 0.0 {
                    c = sf / sw;
                }
            }
            let f = c * BIN_HZ;
            if out.iter().all(|(g, gp)| (g - f).abs() >= MERGE_HZ && ((g - f).abs() > SPUR_HZ || p * SPUR_RATIO > *gp)) {
                out.push((f, p));
            }
        }
        out
    }

    fn flush(&mut self, idx: usize, out: &mut String) {
        if !self.chans[idx].confirmed {
            if !self.chans[idx].pending.split(' ').any(|w| if self.chans[idx].psk_mode { plausible_psk(w) } else { plausible(w) }) {
                // keep a short tail so a real message that starts late is not lost
                let p = &mut self.chans[idx].pending;
                if p.len() > 60 {
                    *p = p[p.len() - 30..].to_string();
                }
                return;
            }
            self.chans[idx].confirmed = true;
        }
        let psk = self.chans[idx].psk_mode;
        let raw = std::mem::take(&mut self.chans[idx].pending);
        let kept: Vec<&str> = raw.split(' ').filter(|w| !w.is_empty() && !(if psk { noise_word_psk(w) } else { noise_word_cw(w) })).collect();
        let text = if kept.is_empty() { String::new() } else { format!("{} ", kept.join(" ")) };
        if text.trim().is_empty() {
            return;
        }
        if self.last != Some(idx) || self.last_psk != psk {
            self.last_psk = psk;
            out.push_str(&format!("\n{:>4.0} {} ", self.chans[idx].freq, if psk { "PSK" } else { "CW" }));
            self.last = Some(idx);
        }
        out.push_str(&text);
    }
}

impl Decoder for Multi {
    fn process(&mut self, samples: &[f32], out: &mut String) {
        let rows = self.spec.push(samples).len();
        if rows > 0 {
            for _ in 0..rows {
                let found = self.peaks();
                for c in self.chans.iter_mut() {
                    c.unseen += 1;
                }
                let mut next: Vec<(f32, u32)> = Vec::new();
                for (f, _) in found {
                    if let Some(c) = self.chans.iter_mut().find(|c| (c.freq - f).abs() < MERGE_HZ) {
                        c.unseen = 0;
                        continue;
                    }
                    let n = self.cands.iter().find(|(g, _)| (g - f).abs() < 15.0).map(|(_, n)| n + 1).unwrap_or(1);
                    if n >= CONFIRM_ROWS && self.chans.len() < MAX_CH {
                        let mut s = Settings::new(Mode::Cw);
                        s.freq = f.round();
                        s.squelch = 0.0;
                        let mut p = Settings::new(Mode::Psk31);
                        p.freq = s.freq;
                        p.squelch = 0.0;
                        let mut ch = Chan { freq: s.freq, cw: Cw::new(&s), psk: Psk::new(&p), psk_mode: false, unseen: 0, pending: String::new(), quiet: 0, confirmed: false };
                        let past: Vec<f32> = self.ring.iter().copied().collect();
                        let (mut a, mut b) = (String::new(), String::new());
                        for c in past.chunks(1200) {
                            ch.cw.process(c, &mut a);
                            ch.psk.process(c, &mut b);
                        }
                        ch.psk_mode = !ch.cw.keyed();
                        ch.pending = if ch.psk_mode { b } else { a };
                        self.chans.push(ch);
                    } else {
                        next.push((f, n));
                    }
                }
                self.cands = next;
            }
        }
        let n = self.chans.len();
        for i in 0..n {
            let mut t = String::new();
            let c = &mut self.chans[i];
            let mut cwt = String::new();
            c.cw.process(samples, &mut cwt);
            let mut pskt = String::new();
            c.psk.process(samples, &mut pskt);
            // a keyed tone is CW; a steady carrier is PSK31
            let psk = !c.cw.keyed();
            if psk != c.psk_mode && !c.pending.is_empty() {
                c.pending.clear();
            }
            c.psk_mode = psk;
            t.push_str(if psk { &pskt } else { &cwt });
            if t.is_empty() {
                c.quiet += samples.len() as u32;
            } else {
                c.quiet = 0;
                c.pending.push_str(&t);
            }
            // flush complete words, or a stale partial word after ~3 s of silence
            if c.pending.ends_with(' ') || (c.quiet > 36_000 && !c.pending.is_empty()) {
                self.flush(i, out);
            }
        }
        self.ring.extend(samples.iter().copied());
        while self.ring.len() > REPLAY {
            self.ring.pop_front();
        }
        // drop vanished channels
        let mut i = 0;
        while i < self.chans.len() {
            if self.chans[i].unseen > DROP_ROWS {
                self.flush(i, out);
                self.chans.remove(i);
                self.last = match self.last {
                    Some(l) if l == i => None,
                    Some(l) if l > i => Some(l - 1),
                    o => o,
                };
            } else {
                i += 1;
            }
        }
        let _ = self.sq;
    }

    fn status(&self) -> Status {
        let mut markers = Vec::new();
        let mut level = 0.0f32;
        let mut open = false;
        for (k, c) in self.chans.iter().enumerate() {
            let st = c.cw.status();
            level = level.max(st.level);
            open |= st.open;
            markers.push((c.freq, if c.confirmed { char::from_digit((k as u32 + 1) % 36, 36).unwrap_or('▼').to_ascii_uppercase() } else { '·' }));
        }
        Status { level, open, info: format!("{} carriers", self.chans.len()), markers }
    }
}
