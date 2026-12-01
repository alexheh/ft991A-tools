mod audio;
mod cw;
mod dsp;
mod engine;
mod multi;
mod olivia;
mod psk;
mod rtty;
mod tx;
#[cfg(test)]
mod tests;
mod wav;

use dsp::{BINS, BIN_HZ};
use engine::{make_decoder, Ev, In, Mode, Settings, Status, BAUDS, OLIVIA, SHIFTS, SQUELCH};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_HZ: f32 = BINS as f32 * BIN_HZ;
const WF_ROWS: usize = 400;

/// Transmit state; present only when started with --tx.
struct Tx {
    ptt: Arc<tx::Ptt>,
    cfg: tx::TxConfig,
    ev: Sender<Ev>,
    abort: Arc<AtomicBool>,
    active: bool,
    /// Text being typed (after pressing `t`).
    compose: Option<String>,
    /// Prepared audio waiting for a `y` confirmation: (text, samples).
    confirm: Option<(String, Vec<f32>)>,
}

struct App {
    tx: Option<Tx>,
    s: Settings,
    mem: [f32; 6],
    lines: Vec<String>,
    st: Status,
    wf: VecDeque<Vec<u8>>,
    zoom: bool,
    msg: String,
    source: String,
    to_engine: Sender<In>,
    from_engine: Receiver<Ev>,
    last_audio: Option<Instant>,
    wf_inner: Rect,
    view: (f32, f32),
    log: Option<std::fs::File>,
    quit: bool,
}

impl App {
    fn push_text(&mut self, t: &str) {
        for ch in t.chars() {
            match ch {
                '\n' => self.end_line(),
                c if (' '..='~').contains(&c) => self.lines.last_mut().unwrap().push(c),
                _ => {}
            }
        }
    }

    fn end_line(&mut self) {
        let line = self.lines.last().cloned().unwrap_or_default();
        if !line.trim().is_empty() {
            if let Some(f) = self.log.as_mut() {
                let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ");
                if self.s.mode == Mode::All {
                    // line is already tagged "<freq> CW|PSK <text>"
                    let _ = writeln!(f, "{} ALL {}", ts, line.trim());
                } else {
                    let _ = writeln!(f, "{} {} {:.0}Hz {}", ts, self.s.mode.name(), self.s.freq, line.trim_end());
                }
            }
        }
        self.lines.push(String::new());
        if self.lines.len() > 1000 {
            self.lines.drain(0..200);
        }
    }

    fn drain(&mut self) {
        while let Ok(ev) = self.from_engine.try_recv() {
            match ev {
                Ev::Text(t) => self.push_text(&t),
                Ev::Spectrum(r) => {
                    self.last_audio = Some(Instant::now());
                    self.wf.push_front(r);
                    self.wf.truncate(WF_ROWS);
                }
                Ev::Status(s) => self.st = s,
                Ev::Settings(s) => {
                    self.mem[s.mode.index()] = s.freq;
                    self.s = s;
                }
                Ev::Log(m) => self.msg = m,
                Ev::TxDone(r) => {
                    if let Some(t) = self.tx.as_mut() {
                        t.active = false;
                    }
                    self.msg = match r {
                        None => "TX done".into(),
                        Some(e) => format!("TX error: {e}"),
                    };
                }
            }
        }
    }

    fn apply(&mut self) {
        self.mem[self.s.mode.index()] = self.s.freq;
        let _ = self.to_engine.send(In::Set(self.s.clone()));
    }

    fn set_mode(&mut self, m: Mode) {
        self.mem[self.s.mode.index()] = self.s.freq;
        self.s.mode = m;
        self.s.freq = self.mem[m.index()];
        self.apply();
    }

    fn tune(&mut self, delta: f32) {
        self.s.freq = (self.s.freq + delta).clamp(100.0, MAX_HZ - 100.0);
        self.apply();
    }

    fn start_tx(&mut self, text: String, samples: Vec<f32>) {
        let t = self.tx.as_mut().unwrap();
        t.abort.store(false, Ordering::Relaxed);
        t.active = true;
        tx::spawn(t.ptt.clone(), t.cfg.clone(), samples, t.abort.clone(), t.ev.clone());
        let line = format!("TX> {text}");
        self.push_text(&format!("{line}\n"));
        if let Some(f) = self.log.as_mut() {
            let _ = writeln!(
                f,
                "{} TX {} {:.0}Hz {}",
                chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ"),
                self.s.mode.name(),
                self.s.freq,
                text
            );
        }
        self.msg = "TRANSMITTING - Esc aborts".into();
    }

    /// Keys while a transmission is active, being composed or awaiting confirmation.
    /// Returns true if the key was consumed.
    fn tx_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        let Some(t) = self.tx.as_mut() else { return false };
        if t.active {
            let quit = matches!(code, KeyCode::Char('q')) || (matches!(code, KeyCode::Char('c')) && mods.contains(KeyModifiers::CONTROL));
            if code == KeyCode::Esc || quit {
                t.abort.store(true, Ordering::Relaxed);
                let _ = t.ptt.set(false);
                self.msg = "TX aborted".into();
                if quit {
                    self.quit = true;
                }
            }
            return true;
        }
        if let Some((text, samples)) = t.confirm.take() {
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.start_tx(text, samples);
            } else {
                self.msg = "TX cancelled".into();
            }
            return true;
        }
        if let Some(buf) = t.compose.as_mut() {
            match code {
                KeyCode::Esc => {
                    t.compose = None;
                    self.msg = "TX cancelled".into();
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Enter => {
                    let text = buf.trim().to_string();
                    t.compose = None;
                    if !text.is_empty() {
                        match tx::build(&self.s, &text, &t.cfg) {
                            Ok(x) => {
                                self.msg = format!(
                                    "Transmit {} s of {} at {:.0} Hz?  y = transmit, any other key = cancel",
                                    (x.len() / dsp::RATE) as u32 + 1,
                                    self.s.mode.name(),
                                    self.s.freq
                                );
                                t.confirm = Some((text, x));
                            }
                            Err(e) => self.msg = e,
                        }
                    }
                }
                KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) && buf.len() < 300 => buf.push(c),
                _ => {}
            }
            return true;
        }
        if code == KeyCode::Char('t') {
            if matches!(self.s.mode, Mode::Cw | Mode::Psk31 | Mode::Psk63 | Mode::Rtty) {
                t.compose = Some(String::new());
                self.msg.clear();
            } else {
                self.msg = format!("transmit is not supported in {} mode", self.s.mode.name());
            }
            return true;
        }
        false
    }

    fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        if self.tx_key(code, mods) {
            return;
        }
        let big = mods.contains(KeyModifiers::SHIFT);
        let m = self.s.mode.index();
        if self.s.mode == Mode::All
            && !matches!(code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc | KeyCode::Char('c' | 'q' | 'm' | 'M' | 'x'))
        {
            return; // carriers are found automatically; tuning keys would restart the decoder
        }
        match code {
            KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Tab | KeyCode::Char('m') => self.set_mode(Mode::ALL[(m + 1) % 6]),
            KeyCode::BackTab | KeyCode::Char('M') => self.set_mode(Mode::ALL[(m + 5) % 6]),
            KeyCode::Left => self.tune(if big { -10.0 } else { -1.0 }),
            KeyCode::Right => self.tune(if big { 10.0 } else { 1.0 }),
            KeyCode::Down | KeyCode::PageDown => self.tune(-100.0),
            KeyCode::Up | KeyCode::PageUp => self.tune(100.0),
            KeyCode::Char('s') => {
                let i = SHIFTS.iter().position(|v| *v == self.s.shift).unwrap_or(0);
                self.s.shift = SHIFTS[(i + 1) % SHIFTS.len()];
                self.apply();
            }
            KeyCode::Char('b') if self.s.mode == Mode::Olivia => {
                self.s.olivia = (self.s.olivia + 1) % OLIVIA.len();
                self.apply();
            }
            KeyCode::Char('b') => {
                let i = BAUDS.iter().position(|v| *v == self.s.baud).unwrap_or(0);
                self.s.baud = BAUDS[(i + 1) % BAUDS.len()];
                self.apply();
            }
            KeyCode::Char('r') => {
                self.s.reverse = !self.s.reverse;
                self.apply();
            }
            KeyCode::Char('u') => {
                self.s.usos = !self.s.usos;
                self.apply();
            }
            KeyCode::Char('f') => {
                self.s.afc = !self.s.afc;
                self.apply();
            }
            KeyCode::Char('[') | KeyCode::Char(']') => {
                let i = SQUELCH.iter().position(|v| *v >= self.s.squelch).unwrap_or(0);
                let j = if code == KeyCode::Char(']') { (i + 1).min(SQUELCH.len() - 1) } else { i.saturating_sub(1) };
                self.s.squelch = SQUELCH[j];
                self.apply();
            }
            KeyCode::Char('a') => {
                let _ = self.to_engine.send(In::AutoTune);
            }
            KeyCode::Char('z') => self.zoom = !self.zoom,
            KeyCode::Char('x') => {
                self.lines = vec![String::new()];
            }
            _ => {}
        }
    }

    fn click(&mut self, col: u16, row: u16) {
        let r = self.wf_inner;
        if self.s.mode == Mode::All {
            return;
        }
        if r.width == 0 || col < r.x || col >= r.x + r.width || row < r.y || row >= r.y + r.height {
            return;
        }
        let hz = self.view.0 + (self.view.1 - self.view.0) * (col - r.x) as f32 / r.width as f32;
        // RTTY: click the lower tone; others: click the carrier.
        self.s.freq = if self.s.mode == Mode::Rtty { hz + self.s.shift / 2.0 } else { hz }.round();
        self.s.freq = self.s.freq.clamp(100.0, MAX_HZ - 100.0);
        self.apply();
    }

    fn view_range(&self) -> (f32, f32) {
        if self.zoom && self.s.mode != Mode::All {
            let c = self.s.freq.clamp(300.0, MAX_HZ - 300.0);
            (c - 300.0, c + 300.0)
        } else {
            (0.0, MAX_HZ)
        }
    }

    // ---- drawing ----------------------------------------------------------------

    fn draw(&mut self, f: &mut Frame) {
        let [head, wf, text, foot] =
            Layout::vertical([Constraint::Length(3), Constraint::Percentage(40), Constraint::Min(4), Constraint::Length(3)])
                .areas(f.area());
        self.draw_head(f, head);
        self.draw_wf(f, wf);
        self.draw_text(f, text);
        self.draw_foot(f, foot);
    }

    fn draw_head(&self, f: &mut Frame, area: Rect) {
        let s = &self.s;
        let dim = Style::default().fg(Color::DarkGray);
        let hot = Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD);
        let on = |b: bool| if b { Span::styled("on", Style::default().fg(Color::Green)) } else { Span::styled("off", dim) };
        let mut sp = vec![
            Span::styled(format!(" {} ", s.mode.name()), Style::default().fg(Color::Black).bg(Color::Cyan)),
            Span::raw(" "),
        ];
        if s.mode != Mode::All {
            sp.push(Span::styled(format!("{:.0} Hz", s.freq), hot));
        }
        if s.mode == Mode::Rtty {
            sp.push(Span::raw(format!("  shift {:.0}", s.shift)));
            sp.push(Span::raw(format!("  {:.2} Bd", s.baud)));
            sp.push(Span::raw("  rev "));
            sp.push(on(s.reverse));
            sp.push(Span::raw("  usos "));
            sp.push(on(s.usos));
        }
        if s.mode == Mode::Olivia {
            let (t, b) = OLIVIA[s.olivia];
            sp.push(Span::raw(format!("  {t}/{b}")));
            sp.push(Span::raw("  rev "));
            sp.push(on(s.reverse));
        }
        if matches!(s.mode, Mode::Psk31 | Mode::Psk63) {
            sp.push(Span::raw("  afc "));
            sp.push(on(s.afc));
        }
        if s.mode == Mode::All {
            sp.push(Span::styled("auto-detect CW + PSK31", dim));
        } else {
        sp.push(Span::raw(if s.squelch > 0.0 { format!("  sq {:.2}", s.squelch) } else { "  sq off".to_string() }));
        }
        sp.push(Span::raw("  "));
        // level meter: -30 dB .. 0 dB over 10 blocks
        let db = 10.0 * (self.st.level.max(1e-6)).log10();
        let n = (((db + 30.0) / 30.0).clamp(0.0, 1.0) * 10.0).round() as usize;
        let col = if self.st.open { Color::Green } else { Color::DarkGray };
        sp.push(Span::styled("█".repeat(n), Style::default().fg(col)));
        sp.push(Span::styled("░".repeat(10 - n), dim));
        sp.push(Span::styled(if self.st.open { " LOCK " } else { " ---- " }, Style::default().fg(col)));
        sp.push(Span::styled(self.st.info.clone(), dim));
        if self.tx.as_ref().map(|t| t.active).unwrap_or(false) {
            sp.push(Span::styled("  ● TX ", Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD)));
        }
        let stale = self.last_audio.map(|t| t.elapsed() > Duration::from_secs(2)).unwrap_or(true);
        if stale {
            sp.push(Span::styled("  NO AUDIO", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)));
        }
        let b = Block::bordered().title(format!(" digitui · {} ", self.source));
        f.render_widget(Paragraph::new(Line::from(sp)).block(b), area);
    }

    fn draw_wf(&mut self, f: &mut Frame, area: Rect) {
        self.view = self.view_range();
        let (lo, hi) = self.view;
        let b = Block::bordered().title(format!(" Waterfall {:.0}–{:.0} Hz ", lo, hi));
        let inner = b.inner(area);
        f.render_widget(b, area);
        self.wf_inner = inner;
        if inner.height < 3 || inner.width < 10 {
            return;
        }
        let w = inner.width as usize;
        let col_of = |hz: f32| ((hz - lo) / (hi - lo) * w as f32).floor() as i64;

        // ruler
        let step = if self.zoom { 100.0 } else { 500.0 };
        let mut ruler = vec![' '; w];
        let mut hz = (lo / step).ceil() * step;
        while hz <= hi {
            let label = format!("{:.0}", hz);
            let c = col_of(hz);
            if c >= 0 && (c as usize) + label.len() <= w {
                for (k, ch) in label.chars().enumerate() {
                    ruler[c as usize + k] = ch;
                }
            }
            hz += step;
        }
        // markers
        let mut marks: Vec<(usize, char)> = Vec::new();
        for (fz, ch) in &self.st.markers {
            let c = col_of(*fz);
            if c >= 0 && (c as usize) < w {
                marks.push((c as usize, *ch));
            }
        }
        let buf = f.buffer_mut();
        for (i, ch) in ruler.iter().enumerate() {
            if let Some(c) = buf.cell_mut((inner.x + i as u16, inner.y)) {
                c.set_char(*ch).set_fg(Color::Gray);
            }
        }
        for (x, ch) in &marks {
            if let Some(c) = buf.cell_mut((inner.x + *x as u16, inner.y + 1)) {
                c.set_char(*ch).set_fg(Color::Yellow).set_style(Style::default().add_modifier(Modifier::BOLD));
            }
        }
        // waterfall: two pixel rows per cell via half blocks
        for r in 0..(inner.height - 2) as usize {
            let top = self.wf.get(2 * r);
            let bot = self.wf.get(2 * r + 1);
            for cx in 0..w {
                let b0 = (((lo + (hi - lo) * cx as f32 / w as f32) / BIN_HZ) as usize).min(BINS - 1);
                let b1 = (((lo + (hi - lo) * (cx + 1) as f32 / w as f32) / BIN_HZ).ceil() as usize).clamp(b0 + 1, BINS);
                let pick = |row: Option<&Vec<u8>>| row.map(|v| *v[b0..b1].iter().max().unwrap_or(&0)).unwrap_or(0);
                let (t, bt) = (pick(top), pick(bot));
                if let Some(c) = buf.cell_mut((inner.x + cx as u16, inner.y + 2 + r as u16)) {
                    c.set_char('▀').set_fg(heat(t)).set_bg(heat(bt));
                }
            }
        }
    }

    fn draw_text(&self, f: &mut Frame, area: Rect) {
        let b = Block::bordered().title(" Decoded ");
        let inner = b.inner(area);
        f.render_widget(b, area);
        let w = inner.width.max(1) as usize;
        let mut rows: Vec<String> = Vec::new();
        for l in self.lines.iter().rev().take(inner.height as usize * 2 + 50).collect::<Vec<_>>().into_iter().rev() {
            if l.is_empty() {
                rows.push(String::new());
            }
            let cs: Vec<char> = l.chars().collect();
            for ch in cs.chunks(w) {
                rows.push(ch.iter().collect());
            }
        }
        let h = inner.height as usize;
        let start = rows.len().saturating_sub(h);
        let all = self.s.mode == Mode::All;
        let lines: Vec<Line> = rows[start..]
            .iter()
            .map(|r| match tag_len(r).filter(|_| all) {
                Some(n) => {
                    let hz: u32 = r[..4].trim().parse().unwrap_or(0);
                    Line::from(vec![
                        Span::styled(r[..n].to_string(), Style::default().fg(tag_color(hz)).add_modifier(Modifier::BOLD)),
                        Span::raw(r[n..].to_string()),
                    ])
                }
                None => Line::from(r.as_str()),
            })
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_foot(&self, f: &mut Frame, area: Rect) {
        if let Some(t) = &self.tx {
            let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
            let prompt = if t.active {
                Some(Line::from(Span::styled("● TRANSMITTING  (Esc = abort)", red)))
            } else if t.confirm.is_some() {
                Some(Line::from(Span::styled(self.msg.clone(), red)))
            } else {
                t.compose.as_ref().map(|b| {
                    Line::from(vec![Span::styled("TX> ", red), Span::raw(b.clone()), Span::styled("▏", Style::default().fg(Color::Yellow)), Span::styled("   Enter = review, Esc = cancel", Style::default().fg(Color::DarkGray))])
                })
            };
            if let Some(p) = prompt {
                f.render_widget(Paragraph::new(vec![p]), area);
                return;
            }
        }
        let k = Style::default().fg(Color::Yellow);
        let key = |a: &'static str, b: &'static str| vec![Span::styled(a, k), Span::raw(format!(" {b}  "))];
        if self.s.mode == Mode::All {
            let mut l = Vec::new();
            for (a, b) in [("Tab", "mode"), ("x", "clear"), ("q", "quit")] {
                l.extend(key(a, b));
            }
            l.push(Span::styled(self.msg.clone(), Style::default().fg(Color::Magenta)));
            f.render_widget(Paragraph::new(vec![Line::from(l)]), area);
            return;
        }
        let mut l1 = Vec::new();
        for (a, b) in [("Tab", "mode"), ("←/→", "±1Hz"), ("S-←/→", "±10"), ("↑/↓", "±100"), ("click", "tune"), ("a", "auto"), ("z", "zoom")] {
            l1.extend(key(a, b));
        }
        let mut l2 = Vec::new();
        for (a, b) in [("s", "shift"), ("b", "baud/preset"), ("r", "reverse"), ("u", "usos"), ("f", "afc"), ("[ ]", "squelch"), ("x", "clear"), ("q", "quit")] {
            l2.extend(key(a, b));
        }
        if self.tx.is_some() {
            l2.extend(key("t", "transmit"));
        }
        l2.push(Span::styled(self.msg.clone(), Style::default().fg(Color::Magenta)));
        f.render_widget(Paragraph::new(vec![Line::from(l1), Line::from(l2)]).block(Block::new()), area);
    }
}

/// Length of a leading "<freq> CW|PSK " tag (ALL mode lines), if present.
fn tag_len(r: &str) -> Option<usize> {
    let b = r.as_bytes();
    if b.len() < 8 || !r.is_char_boundary(4) || r[..4].trim().parse::<u32>().is_err() {
        return None;
    }
    ["CW ", "PSK "].iter().find(|k| r[5..].starts_with(*k)).map(|k| 5 + k.len())
}

/// Stable colour per carrier so interleaved stations are easy to tell apart.
fn tag_color(hz: u32) -> Color {
    const C: [Color; 6] = [Color::Cyan, Color::Green, Color::Magenta, Color::Yellow, Color::LightBlue, Color::LightRed];
    C[(hz / 20) as usize % C.len()]
}

fn heat(v: u8) -> Color {
    const STOPS: [(f32, [f32; 3]); 6] = [
        (0.0, [0.0, 0.0, 0.0]),
        (0.2, [0.0, 0.0, 120.0]),
        (0.45, [0.0, 150.0, 255.0]),
        (0.7, [255.0, 240.0, 0.0]),
        (0.9, [255.0, 60.0, 0.0]),
        (1.0, [255.0, 255.0, 255.0]),
    ];
    let t = v as f32 / 255.0;
    for w in STOPS.windows(2) {
        if t <= w[1].0 {
            let u = (t - w[0].0) / (w[1].0 - w[0].0);
            let c = |i: usize| (w[0].1[i] + (w[1].1[i] - w[0].1[i]) * u) as u8;
            return Color::Rgb(c(0), c(1), c(2));
        }
    }
    Color::White
}

fn run(term: &mut DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    while !app.quit {
        app.drain();
        term.draw(|f| app.draw(f))?;
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => app.key(k.code, k.modifiers),
                Event::Mouse(m) if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) => app.click(m.column, m.row),
                _ => {}
            }
        }
    }
    Ok(())
}

fn usage() {
    eprintln!(
        "digitui - RTTY / PSK31 / PSK63 / CW decoder (TUI)

usage: digitui [options]
  --source NAME     PulseAudio source (default {}; env DIGITUI_SOURCE)
  --mode M          rtty | psk31 | psk63 | cw | olivia | all  (default rtty)
  --freq HZ         audio frequency (RTTY: centre of mark/space)
  --shift HZ        RTTY shift (170, 425, 850)
  --baud N          RTTY baud (45.45, 50, 75, 100)
  --olivia T/B      Olivia tones/bandwidth, e.g. 32/1000 (default), 16/500, 8/250
  --reverse         RTTY: swap mark/space
  --squelch X       tone/total power threshold, 0 = off (default 0.05)
  --decode FILE     decode a WAV file to stdout and exit (no TUI)
  --tx              enable transmit (key 't'): CW, PSK31/63, RTTY via RTS PTT + the TX sink
  --ptt PORT        serial port whose RTS keys the radio (env DIGITUI_PTT; default CP2105 if01)
  --tx-sink NAME    audio sink for TX (default qsstv_tx)
  --tx-level X      TX audio peak 0.01..0.9 (default 0.25; set power on the radio)
  --wpm N           CW speed for transmit (default 20)",
        audio::DEFAULT_SOURCE
    );
}

fn main() {
    let mut s = Settings::new(Mode::Rtty);
    let mut source = std::env::var("DIGITUI_SOURCE").unwrap_or_else(|_| audio::DEFAULT_SOURCE.to_string());
    let mut decode: Option<String> = None;
    let mut tx_on = false;
    let mut txcfg = tx::TxConfig::new();
    let mut freq: Option<f32> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| -> String {
            args.next().unwrap_or_else(|| {
                eprintln!("{name} needs a value");
                std::process::exit(2)
            })
        };
        let num = |v: String, name: &str| -> f32 {
            v.parse().unwrap_or_else(|_| {
                eprintln!("bad number for {name}: {v}");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--source" => source = val("--source"),
            "--mode" => {
                let v = val("--mode");
                s.mode = Mode::parse(&v).unwrap_or_else(|| {
                    eprintln!("unknown mode {v}");
                    std::process::exit(2)
                });
            }
            "--freq" => freq = Some(num(val("--freq"), "--freq")),
            "--shift" => s.shift = num(val("--shift"), "--shift"),
            "--baud" => s.baud = num(val("--baud"), "--baud"),
            "--squelch" => s.squelch = num(val("--squelch"), "--squelch"),
            "--olivia" => {
                let v = val("--olivia");
                s.mode = Mode::Olivia;
                s.olivia = OLIVIA
                    .iter()
                    .position(|(t, b)| format!("{t}/{b}") == v)
                    .unwrap_or_else(|| {
                        eprintln!("unsupported Olivia mode {v}; choose one of {:?}", OLIVIA);
                        std::process::exit(2)
                    });
            }
            "--reverse" => s.reverse = true,
            "--decode" => decode = Some(val("--decode")),
            "--tx" => tx_on = true,
            "--ptt" => txcfg.ptt_port = val("--ptt"),
            "--tx-sink" => txcfg.sink = val("--tx-sink"),
            "--tx-level" => txcfg.level = num(val("--tx-level"), "--tx-level").clamp(0.01, 0.9),
            "--wpm" => txcfg.wpm = num(val("--wpm"), "--wpm").clamp(5.0, 50.0),
            _ => {
                usage();
                std::process::exit(if a == "-h" || a == "--help" { 0 } else { 2 });
            }
        }
    }
    s.freq = freq.unwrap_or_else(|| s.mode.default_freq());

    if let Some(path) = decode {
        let mut x = wav::read(&path).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        });
        x.extend(std::iter::repeat(0.0).take(dsp::RATE * 2)); // flush trailing characters
        let mut dec = make_decoder(&s);
        let mut out = String::new();
        for c in x.chunks(1200) {
            dec.process(c, &mut out);
        }
        println!("{out}");
        return;
    }

    if let Err(e) = audio::ensure_source(&source) {
        eprintln!("warning: {e}");
    }
    let ptt = if tx_on {
        match tx::Ptt::open(&txcfg.ptt_port) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let (tx_in, rx_in) = channel::<In>();
    let (tx_ev, rx_ev) = channel::<Ev>();
    let tx_ev_for_tx = tx_ev.clone();
    let stop = Arc::new(AtomicBool::new(false));
    engine::spawn(rx_in, tx_ev.clone(), s.clone());
    audio::spawn(source.clone(), tx_in.clone(), tx_ev, stop.clone());

    let log_path = std::env::var("DIGITUI_LOG").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../digitui_log.txt").into()
    });
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).ok();
    let mut mem = [0.0; 6];
    for m in Mode::ALL {
        mem[m.index()] = m.default_freq();
    }
    mem[s.mode.index()] = s.freq;
    let txstate = ptt.clone().map(|ptt| Tx {
        ptt,
        cfg: txcfg,
        ev: tx_ev_for_tx,
        abort: Arc::new(AtomicBool::new(false)),
        active: false,
        compose: None,
        confirm: None,
    });
    let mut app = App {
        tx: txstate,
        s,
        mem,
        lines: vec![String::new()],
        st: Status::default(),
        wf: VecDeque::new(),
        zoom: false,
        msg: String::new(),
        source,
        to_engine: tx_in.clone(),
        from_engine: rx_ev,
        last_audio: None,
        wf_inner: Rect::default(),
        view: (0.0, MAX_HZ),
        log,
        quit: false,
    };

    let mut term = ratatui::init();
    let _ = ratatui::crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let res = run(&mut term, &mut app);
    let _ = ratatui::crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    app.end_line();
    if let Some(t) = &app.tx {
        t.abort.store(true, Ordering::Relaxed);
        let _ = t.ptt.set(false);
        std::thread::sleep(Duration::from_millis(150));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = tx_in.send(In::Quit);
    if let Err(e) = res {
        eprintln!("error: {e}");
    }
    std::process::exit(0);
}
