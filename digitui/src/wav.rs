//! Minimal WAV reader for offline decoding (PCM16 / float32, any rate, any channels).

use crate::dsp::RATE;

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Returns mono samples resampled to 12 kHz.
pub fn read(path: &str) -> Result<Vec<f32>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(format!("{path}: not a WAV file"));
    }
    let (mut fmt, mut ch, mut rate, mut bits) = (1u16, 1usize, RATE as u32, 16u16);
    let mut data: Option<&[u8]> = None;
    let mut p = 12;
    while p + 8 <= b.len() {
        let sz = u32le(&b[p + 4..p + 8]) as usize;
        let body = &b[p + 8..(p + 8 + sz).min(b.len())];
        match &b[p..p + 4] {
            b"fmt " if body.len() >= 16 => {
                fmt = u16le(&body[0..2]);
                ch = (u16le(&body[2..4]) as usize).max(1);
                rate = u32le(&body[4..8]);
                bits = u16le(&body[14..16]);
            }
            b"data" => data = Some(body),
            _ => {}
        }
        p += 8 + sz + (sz & 1);
    }
    let data = data.ok_or("no data chunk")?;
    let raw: Vec<f32> = match (fmt, bits) {
        (1 | 0xFFFE, 16) => data.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect(),
        (3, 32) => data.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect(),
        _ => return Err(format!("unsupported WAV format {fmt}/{bits} bit (use 16-bit PCM or float32)")),
    };
    let mono: Vec<f32> = raw.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
    if rate as usize == RATE {
        return Ok(mono);
    }
    let ratio = rate as f64 / RATE as f64;
    let n = (mono.len() as f64 / ratio) as usize;
    Ok((0..n)
        .map(|i| {
            let t = i as f64 * ratio;
            let k = t as usize;
            let f = (t - k as f64) as f32;
            mono[k] * (1.0 - f) + mono[(k + 1).min(mono.len() - 1)] * f
        })
        .collect())
}
