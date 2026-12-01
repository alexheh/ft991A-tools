//! Synthesise RTTY / PSK31 / CW audio with noise and check the decoders recover it.

use crate::dsp::RATE;
use crate::engine::{make_decoder, Mode, Settings};
use crate::psk::VARICODE;
use crate::tx::{gen_cw, gen_psk, gen_rtty};
use std::f64::consts::PI;

struct Rng(u64);
impl Rng {
    fn uni(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn gauss(&mut self) -> f64 {
        (0..12).map(|_| self.uni()).sum::<f64>() - 6.0
    }
}

fn add_noise(x: &mut [f32], sigma: f64) {
    let mut r = Rng(12345);
    for v in x.iter_mut() {
        *v += (r.gauss() * sigma) as f32;
    }
}

fn run(s: &Settings, x: &[f32]) -> String {
    let mut dec = make_decoder(s);
    let mut out = String::new();
    let mut x = x.to_vec();
    x.extend(std::iter::repeat(0.0).take(RATE * 2));
    for c in x.chunks(1000) {
        dec.process(c, &mut out);
    }
    out
}

// ---- RTTY ----------------------------------------------------------------------

#[test]
fn rtty_clean() {
    let s = Settings::new(Mode::Rtty);
    let x = gen_rtty("CQ CQ DE Q1ABC Q1ABC 599 73 K", s.freq as f64, 170.0, 45.45, false);
    let out = run(&s, &x);
    assert!(out.contains("CQ CQ DE Q1ABC Q1ABC 599 73 K"), "got {out:?}");
}

#[test]
fn rtty_noisy_with_offset() {
    let mut s = Settings::new(Mode::Rtty);
    s.freq = 1500.0;
    let mut x = gen_rtty("THE QUICK BROWN FOX 1234567890", 1500.0, 170.0, 45.45, false);
    x.splice(0..0, std::iter::repeat(0.0).take(137));
    add_noise(&mut x, 0.1);
    let out = run(&s, &x);
    assert!(out.contains("THE QUICK BROWN FOX 1234567890"), "got {out:?}");
}

#[test]
fn rtty_reverse_and_75_baud() {
    let mut s = Settings::new(Mode::Rtty);
    s.reverse = true;
    s.baud = 75.0;
    s.shift = 425.0;
    let x = gen_rtty("RYRYRY DE TEST", s.freq as f64, 425.0, 75.0, true);
    let out = run(&s, &x);
    assert!(out.contains("RYRYRY DE TEST"), "got {out:?}");
}

// ---- PSK -----------------------------------------------------------------------

#[test]
fn varicode_table_sane() {
    let mut seen = std::collections::HashSet::new();
    for c in VARICODE {
        assert!(c.starts_with('1') && c.ends_with('1') && !c.contains("00"), "bad code {c}");
        assert!(seen.insert(c), "duplicate {c}");
    }
    assert_eq!(VARICODE[b'e' as usize], "11");
    assert_eq!(VARICODE[b' ' as usize], "1");
}

#[test]
fn psk31_clean_with_afc() {
    let mut s = Settings::new(Mode::Psk31);
    s.freq = 1000.0;
    let x = gen_psk("CQ CQ DE Q1ABC pse k", 1004.0, 31.25, 301);
    let out = run(&s, &x);
    assert!(out.contains("CQ DE Q1ABC pse k"), "got {out:?}");
}

#[test]
fn psk31_noisy() {
    let mut s = Settings::new(Mode::Psk31);
    s.freq = 1500.0;
    let mut x = gen_psk("The quick brown fox jumps over the lazy dog", 1500.0, 31.25, 77);
    add_noise(&mut x, 0.12);
    let out = run(&s, &x);
    assert!(out.contains("quick brown fox jumps over the lazy"), "got {out:?}");
}

#[test]
fn psk63_clean() {
    let mut s = Settings::new(Mode::Psk63);
    s.freq = 1200.0;
    let x = gen_psk("hello from psk63 123", 1200.0, 62.5, 5);
    let out = run(&s, &x);
    assert!(out.contains("hello from psk63 123"), "got {out:?}");
}

// ---- CW ------------------------------------------------------------------------

#[test]
fn cw_clean() {
    let s = Settings::new(Mode::Cw);
    let x = gen_cw("CQ DE Q1ABC TEST 599", 700.0, 18.0);
    let out = run(&s, &x);
    assert!(out.contains("CQ DE Q1ABC TEST 599"), "got {out:?}");
}

#[test]
fn cw_noisy_fast() {
    let s = Settings::new(Mode::Cw);
    let mut x = gen_cw("QRZ DE N0CALL K", 700.0, 28.0);
    add_noise(&mut x, 0.08);
    let out = run(&s, &x);
    assert!(out.contains("QRZ DE N0CALL K"), "got {out:?}");
}

#[test]
fn noise_only_is_silent() {
    for mode in Mode::ALL {
        let s = Settings::new(mode);
        let mut x = vec![0.0f32; RATE * 20];
        add_noise(&mut x, 0.1);
        let out = run(&s, &x);
        assert!(out.trim().len() < 6, "{mode:?} printed garbage on noise: {out:?}");
    }
}

// ---- Olivia --------------------------------------------------------------------
// Encoder ported from fldigi's pj_mfsk.h (MFSK_Encoder / MFSK_Modulator).

fn ifht(d: &mut [i32]) {
    let n = d.len();
    let mut step = n / 2;
    while step > 0 {
        let mut p = 0;
        while p < n {
            for q in p..p + step {
                let (b1, b2) = (d[q], d[q + step]);
                d[q] = b1 - b2;
                d[q + step] = b1 + b2;
            }
            p += 2 * step;
        }
        step /= 2;
    }
}

/// 64 symbols (bps-bit values) for one block of `bps` characters.
fn olivia_block(chars: &[u8], bps: usize) -> [u8; 64] {
    const SCR: u64 = 0xE257E6D0291574EC;
    let mut out = [0u8; 64];
    for fb in 0..bps {
        let c = (chars[fb] & 127) as usize;
        let mut f = [0i32; 64];
        if c < 64 {
            f[c] = 1;
        } else {
            f[c - 64] = -1;
        }
        ifht(&mut f);
        let mut cb = (fb * 13) & 63;
        for tb in 0..64 {
            if SCR >> cb & 1 == 1 {
                f[tb] = -f[tb];
            }
            cb = (cb + 1) & 63;
        }
        let mut rot = 0;
        for tb in 0..64 {
            if f[tb] < 0 {
                let mut bit = fb + rot;
                if bit >= bps {
                    bit -= bps;
                }
                out[tb] |= 1 << bit;
            }
            rot += 1;
            if rot >= bps {
                rot -= bps;
            }
        }
    }
    out
}

fn gen_olivia(text: &str, tones: usize, bw: f64, centre: f64, lead_blocks: usize, tail_blocks: usize) -> Vec<f32> {
    let bps = tones.trailing_zeros() as usize;
    let l = (24000.0 * tones as f64 / bw) as usize;
    let hop = l / 2;
    let spacing = bw / tones as f64;
    let first = centre - (tones as f64 - 1.0) / 2.0 * spacing;
    let mut chars: Vec<u8> = vec![0; lead_blocks * bps];
    chars.extend(text.bytes());
    while chars.len() % bps != 0 {
        chars.push(0);
    }
    chars.extend(vec![0u8; tail_blocks * bps]);
    let mut syms = Vec::new();
    for blk in chars.chunks(bps) {
        syms.extend(olivia_block(blk, bps));
    }
    let mut out = vec![0.0f32; (syms.len() + 1) * hop + l];
    let mut rng = Rng(777);
    for (k, s) in syms.iter().enumerate() {
        let idx = (*s ^ (*s >> 1)) as f64; // Gray
        let f = first + idx * spacing;
        let ph0 = if rng.uni() < 0.5 { 0.0 } else { PI };
        for t in 0..l {
            let w = 1.0 - (2.0 * PI * t as f64 / l as f64).cos();
            let a = ph0 + 2.0 * PI * f * (k * hop + t) as f64 / RATE as f64;
            out[k * hop + t] += (0.07 * w * a.cos()) as f32;
        }
    }
    out
}

fn olivia_settings(preset: usize, freq: f32) -> Settings {
    let mut s = Settings::new(Mode::Olivia);
    s.olivia = preset;
    s.freq = freq;
    s
}

#[test]
fn olivia_32_1000_clean() {
    let s = olivia_settings(2, 1500.0);
    let x = gen_olivia("CQ CQ CQ DE Q1ABC Q1ABC K", 32, 1000.0, 1500.0, 4, 8);
    let out = run(&s, &x);
    assert!(out.contains("CQ CQ CQ DE Q1ABC Q1ABC K"), "got {out:?}");
}

#[test]
fn olivia_16_500_noisy_offset() {
    // centre 17 Hz off what the decoder is tuned to; 0 dB-ish SNR in the tone bandwidth
    let s = olivia_settings(1, 1000.0);
    let mut x = gen_olivia("Hello from Olivia 16/500", 16, 500.0, 1017.0, 4, 8);
    x.splice(0..0, std::iter::repeat(0.0).take(1234));
    add_noise(&mut x, 0.15);
    let out = run(&s, &x);
    assert!(out.contains("Hello from Olivia 16/500"), "got {out:?}");
}

#[test]
fn olivia_8_250_clean() {
    let s = olivia_settings(0, 1800.0);
    let x = gen_olivia("test 8/250 de n0call", 8, 250.0, 1800.0, 4, 8);
    let out = run(&s, &x);
    assert!(out.contains("test 8/250 de n0call"), "got {out:?}");
}

// ---- ALL (multi-carrier) --------------------------------------------------------

#[test]
fn all_mode_decodes_cw_and_psk_together() {
    let cw = gen_cw(&"CQ TEST DE Q2XYZ Q2XYZ K ".repeat(4), 1500.0, 20.0);
    let psk = gen_psk(&"CQ CQ de Q3DEF Q3DEF pse k ".repeat(4), 800.0, 31.25, 0);
    let n = cw.len().max(psk.len());
    let mut x = vec![0.0f32; n];
    for (i, v) in x.iter_mut().enumerate() {
        *v = cw.get(i).copied().unwrap_or(0.0) + psk.get(i).copied().unwrap_or(0.0);
    }
    add_noise(&mut x, 0.02);
    let out = run(&Settings::new(Mode::All), &x);
    assert!(out.contains("Q2XYZ"), "cw missing: {out:?}");
    assert!(out.contains("Q3DEF"), "psk missing: {out:?}");
}

#[test]
fn all_mode_catches_the_start_of_a_message() {
    // a live stream always has some noise before a message starts
    let mut x = vec![0.0f32; 3 * RATE];
    x.extend(gen_cw("CQ TEST DE Q2XYZ K", 1500.0, 20.0));
    add_noise(&mut x, 0.02);
    let out = run(&Settings::new(Mode::All), &x);
    assert!(out.contains("CQ TEST DE Q2XYZ"), "start lost: {out:?}");
}

// ---- transmit audio (offline: nothing here keys a radio) ----------------------------

fn tx_roundtrip(mode: Mode, text: &str, freq: f32) -> String {
    let mut s = Settings::new(mode);
    s.freq = freq;
    let cfg = crate::tx::TxConfig::new();
    let mut x = vec![0.0f32; RATE]; // noise lead, as on a live stream
    x.extend(crate::tx::build(&s, text, &cfg).expect("build"));
    add_noise(&mut x, 0.01);
    run(&s, &x)
}

#[test]
fn tx_cw_roundtrip() {
    assert!(tx_roundtrip(Mode::Cw, "cq test de n0call k", 700.0).contains("CQ TEST DE N0CALL K"));
}

#[test]
fn tx_psk31_roundtrip() {
    assert!(tx_roundtrip(Mode::Psk31, "CQ CQ de N0CALL pse k", 1000.0).contains("CQ CQ de N0CALL pse k"));
}

#[test]
fn tx_rtty_roundtrip_and_unsupported_chars_dropped() {
    // lowercase is uppercased, the unencodable "~" is dropped instead of panicking
    assert!(tx_roundtrip(Mode::Rtty, "cq cq de n0call~ k", 2210.0).contains("CQ CQ DE N0CALL K"));
}

#[test]
fn tx_refuses_unsupported_modes_and_overlong_text() {
    let cfg = crate::tx::TxConfig::new();
    assert!(crate::tx::build(&Settings::new(Mode::Olivia), "x", &cfg).is_err());
    assert!(crate::tx::build(&Settings::new(Mode::All), "x", &cfg).is_err());
    let long = "CQ ".repeat(200);
    assert!(crate::tx::build(&Settings::new(Mode::Cw), &long, &cfg).is_err());
}

#[test]
fn ptt_port_is_found_only_when_unambiguous() {
    let dir = std::env::temp_dir().join(format!("digitui_ptt_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let add = |name: &str| std::fs::write(dir.join(name), "").unwrap();
    add("usb-Maker_CP2105_AAAA-if00-port0");
    add("usb-Maker_Other_BBBB-if01-port0");
    assert_eq!(crate::tx::find_ptt_port(&dir), None);
    add("usb-Maker_CP2105_AAAA-if01-port0");
    assert!(crate::tx::find_ptt_port(&dir).unwrap().ends_with("CP2105_AAAA-if01-port0"));
    add("usb-Maker_CP2105_CCCC-if01-port0");
    assert_eq!(crate::tx::find_ptt_port(&dir), None);
    std::fs::remove_dir_all(dir).unwrap();
}
