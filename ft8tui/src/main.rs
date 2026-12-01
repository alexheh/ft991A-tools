mod audio;
mod engine;
mod settings;

use engine::{Cmd, Engine, Ev, Kind, Msg};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BANDS: [(&str, u64); 6] = [
    ("80m", 3_573_000),
    ("40m", 7_074_000),
    ("30m", 10_136_000),
    ("20m", 14_074_000),
    ("15m", 21_074_000),
    ("10m", 28_074_000),
];

#[derive(Clone, Copy, PartialEq)]
enum Prompt {
    Freq,
    Call,
    Grid,
}

struct App {
    call: String,
    grid: String,
    msgs: Vec<Msg>,
    sel: Option<usize>,
    log: Vec<String>,
    freq: u64,
    mode: String,
    ptt: bool,
    strength: f32,
    armed: bool,
    audio: u32,
    vol: f32,
    state: String,
    activity: String,
    meter: String,
    last_slot_msgs: Vec<Msg>,
    wf: VecDeque<(i64, Vec<u8>)>,
    acc: Vec<u8>,
    acc_t0: f64,
    input: Option<(Prompt, String)>,
    rounds: u32,
    to_engine: Sender<Cmd>,
    from_engine: Receiver<Ev>,
    quit: bool,
}

fn now_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

impl App {
    fn drain(&mut self) {
        while let Ok(ev) = self.from_engine.try_recv() {
            match ev {
                Ev::Decodes(v) => {
                    self.last_slot_msgs = v.clone();
                    for m in v {
                        if m.kind == Kind::ToMe {
                            self.log.push(format!("{} <- {}", m.time, m.text));
                        }
                        self.msgs.push(m);
                    }
                    if self.msgs.len() > 2000 {
                        let n = self.msgs.len() - 2000;
                        self.msgs.drain(0..n);
                        if let Some(s) = self.sel {
                            self.sel = Some(s.saturating_sub(n));
                        }
                    }
                }
                Ev::Status { freq, mode, ptt, strength_db } => {
                    self.freq = freq;
                    self.mode = mode;
                    self.ptt = ptt;
                    self.strength = strength_db;
                }
                Ev::Log(s) => self.push_log(s),
                Ev::Call(c) => self.call = c,
                Ev::Grid(g) => self.grid = g,
                Ev::Meter(s) => self.meter = s,
                Ev::State(s) => self.state = s,
                Ev::Activity(s) => self.activity = s,
                Ev::Spectrum(v) => {
                    for (a, b) in self.acc.iter_mut().zip(v.iter()) {
                        *a = (*a).max(*b);
                    }
                    let t = now_f();
                    if self.acc_t0 == 0.0 {
                        self.acc_t0 = t;
                    }
                    if t - self.acc_t0 >= 1.0 {
                        let row = std::mem::replace(&mut self.acc, vec![0; audio::BINS]);
                        self.wf.push_back((t as i64, row));
                        while self.wf.len() > 80 {
                            self.wf.pop_front();
                        }
                        self.acc_t0 = t;
                    }
                }
            }
        }
    }
    fn push_log(&mut self, s: String) {
        self.log.push(s);
        if self.log.len() > 500 {
            self.log.remove(0);
        }
    }
    fn send(&self, c: Cmd) {
        let _ = self.to_engine.send(c);
    }
    fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        if mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Some((kind, buf)) = self.input.as_mut() {
            let kind = *kind;
            match code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let t = buf.trim().to_string();
                    match kind {
                        Prompt::Freq => {
                            self.input = None;
                            // accept MHz ("14.074") or Hz/kHz
                            if let Ok(v) = t.parse::<f64>() {
                                let hz = if v < 100.0 { v * 1e6 } else if v < 100_000.0 { v * 1e3 } else { v };
                                self.send(Cmd::SetFreq(hz.round() as u64));
                            } else {
                                self.push_log(format!("Not a frequency: {t}"));
                            }
                        }
                        // an invalid callsign leaves the prompt open to be corrected
                        Prompt::Call => {
                            if settings::parse_call(&t).is_some() {
                                // go on to the grid if that is still missing
                                self.input = self.grid.is_empty().then(|| (Prompt::Grid, String::new()));
                                self.send(Cmd::SetCall(t));
                            }
                        }
                        Prompt::Grid => {
                            if settings::parse_grid(&t).is_some() {
                                self.input = None;
                                self.send(Cmd::SetGrid(t));
                            }
                        }
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if kind == Prompt::Freq && (c.is_ascii_digit() || c == '.') => buf.push(c),
                KeyCode::Char(c) if kind == Prompt::Call && (c.is_ascii_alphanumeric() || c == '/') && buf.len() < 9 => {
                    buf.push(c.to_ascii_uppercase())
                }
                KeyCode::Char(c) if kind == Prompt::Grid && c.is_ascii_alphanumeric() && buf.len() < 6 => {
                    buf.push(c.to_ascii_uppercase())
                }
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('t') => {
                self.armed = !self.armed;
                self.send(Cmd::Arm(self.armed));
            }
            KeyCode::Char('c') => self.send(Cmd::Cq(self.rounds)),
            KeyCode::Char('x') | KeyCode::Esc => self.send(Cmd::Abort),
            KeyCode::Char('f') => self.input = Some((Prompt::Freq, String::new())),
            KeyCode::Char('s') => self.input = Some((Prompt::Call, self.call.clone())),
            KeyCode::Char('g') => self.input = Some((Prompt::Grid, self.grid.clone())),
            KeyCode::Char('b') => {
                let i = BANDS.iter().position(|b| b.1 == self.freq).map(|i| (i + 1) % BANDS.len()).unwrap_or(3);
                self.send(Cmd::SetFreq(BANDS[i].1));
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.audio = (self.audio + 50).min(2800);
                self.send(Cmd::SetAudio(self.audio));
            }
            KeyCode::Char('-') => {
                self.audio = self.audio.saturating_sub(50).max(200);
                self.send(Cmd::SetAudio(self.audio));
            }
            KeyCode::Char(']') => {
                self.vol = (self.vol + 0.05).min(1.0);
                self.send(Cmd::SetVol(self.vol));
            }
            KeyCode::Char('[') => {
                self.vol = (self.vol - 0.05).max(0.05);
                self.send(Cmd::SetVol(self.vol));
            }
            KeyCode::Up => {
                if !self.msgs.is_empty() {
                    let cur = self.sel.unwrap_or(self.msgs.len());
                    self.sel = Some(cur.saturating_sub(1));
                }
            }
            KeyCode::Down => {
                if let Some(s) = self.sel {
                    if s + 1 >= self.msgs.len() {
                        self.sel = None;
                    } else {
                        self.sel = Some(s + 1);
                    }
                }
            }
            KeyCode::End => self.sel = None,
            KeyCode::Enter => {
                if let Some(i) = self.sel {
                    if let Some(m) = self.msgs.get(i) {
                        if let Some(call) = m.cq_call() {
                            self.send(Cmd::Answer { call, their_slot: m.slot });
                        } else {
                            self.push_log("Select a CQ line (green) to answer.".into());
                        }
                    }
                } else {
                    self.push_log("Use up/down to select a CQ, then Enter.".into());
                }
            }
            _ => {}
        }
    }
}

fn s_meter(db: f32) -> String {
    // hamlib STRENGTH is dB relative to S9
    if db >= 0.0 {
        format!("S9+{:.0}", db)
    } else {
        let s = (9.0 + db / 6.0).round().clamp(0.0, 9.0);
        format!("S{:.0}", s)
    }
}

fn ui(f: &mut Frame, app: &App) {
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(6), Constraint::Length((area.height / 3).clamp(9, 18)), Constraint::Length(2)])
        .split(area);

    // ---- status
    let secs = now_f();
    let into = secs % 15.0;
    let slot_par = ((secs / 15.0).floor() as i64) % 2;
    let (ptt_txt, ptt_style) = if app.ptt {
        ("TX", Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD))
    } else {
        ("RX", Style::default().fg(Color::Black).bg(Color::Green))
    };
    let armed = if app.armed {
        Span::styled(" TX ARMED ", Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD))
    } else {
        Span::styled(" TX safe ", Style::default().fg(Color::Black).bg(Color::Gray))
    };
    let band = BANDS.iter().find(|b| b.1 == app.freq).map(|b| b.0).unwrap_or("");
    let l1 = Line::from(vec![
        Span::styled(
            format!(
                " {} {} ",
                if app.call.is_empty() { "(no callsign)" } else { &app.call },
                if app.grid.is_empty() { "(no grid)" } else { &app.grid },
            ),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("{:.3} kHz {} {} ", app.freq as f64 / 1000.0, band, app.mode)),
        Span::styled(format!(" {} ", ptt_txt), ptt_style),
        Span::raw(format!(" {}  ", s_meter(app.strength))),
        armed,
        Span::raw(format!("  TX audio {} Hz  drive {:.0}%", app.audio, app.vol * 100.0)),
    ]);
    let bar_len = 30usize;
    let filled = ((into / 15.0) * bar_len as f64) as usize;
    let bar: String = (0..bar_len).map(|i| if i < filled { '#' } else { '-' }).collect();
    let l2 = Line::from(vec![
        Span::raw(format!(" {}  slot {} ", app.activity, slot_par)),
        Span::styled(format!("[{}] {:>4.1}s", bar, into), Style::default().fg(Color::Cyan)),
    ]);
    let l3 = Line::from(Span::styled(format!(" {}", app.state), Style::default().fg(Color::Yellow)));
    f.render_widget(
        Paragraph::new(vec![l1, l2, l3]).block(Block::default().borders(Borders::ALL).title(" FT8 ")),
        rows[0],
    );

    // ---- middle: decodes + log
    let mid = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
        .split(rows[1]);
    let items: Vec<ListItem> = app
        .msgs
        .iter()
        .map(|m| {
            let style = match m.kind {
                Kind::ToMe => Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
                Kind::Cq => Style::default().fg(Color::Green),
                Kind::Other => Style::default(),
            };
            ListItem::new(Line::from(Span::styled(
                format!("{} {:>+5.1} {:>5} {:>4}  {}", m.time, m.snr, m.dt, m.hz, m.text),
                style,
            )))
        })
        .collect();
    let mut state = ListState::default();
    let n = app.msgs.len();
    state.select(app.sel.or(if n > 0 { Some(n - 1) } else { None }));
    let title = if app.sel.is_some() { " Decodes (selected, End = follow) " } else { " Decodes " };
    f.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        mid[0],
        &mut state,
    );
    let h = mid[1].height.saturating_sub(2) as usize;
    let skip = app.log.len().saturating_sub(h);
    let log_lines: Vec<Line> = app.log.iter().skip(skip).map(|s| Line::from(s.as_str())).collect();
    f.render_widget(
        Paragraph::new(log_lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(" Activity ")),
        mid[1],
    );

    // ---- waterfall
    let inner_w = rows[2].width.saturating_sub(2) as usize;
    let inner_h = rows[2].height.saturating_sub(2) as usize;
    let wf_rows = inner_h.saturating_sub(3);
    let mut lines = waterfall_lines(app, inner_w, wf_rows);
    lines.extend(axis_lines(app, inner_w));
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Waterfall 0-3000 Hz  (* CQ  @ to you  ^ your TX {} Hz) {} ", app.audio, app.meter)),
        ),
        rows[2],
    );

    // ---- help
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" c", Style::default().fg(Color::Yellow)),
            Span::raw(" CQ  "),
            Span::styled("Enter", Style::default().fg(Color::Yellow)),
            Span::raw(" answer selected CQ  "),
            Span::styled("x", Style::default().fg(Color::Yellow)),
            Span::raw(" abort  "),
            Span::styled("t", Style::default().fg(Color::Yellow)),
            Span::raw(" arm TX  "),
            Span::styled("f", Style::default().fg(Color::Yellow)),
            Span::raw(" freq  "),
            Span::styled("b", Style::default().fg(Color::Yellow)),
            Span::raw(" band  "),
            Span::styled("s", Style::default().fg(Color::Yellow)),
            Span::raw(" callsign  "),
            Span::styled("g", Style::default().fg(Color::Yellow)),
            Span::raw(" grid  "),
            Span::styled("+/-", Style::default().fg(Color::Yellow)),
            Span::raw(" audio Hz  "),
            Span::styled("[ ]", Style::default().fg(Color::Yellow)),
            Span::raw(" drive  "),
            Span::styled("q", Style::default().fg(Color::Yellow)),
            Span::raw(" quit"),
        ]))
        .wrap(Wrap { trim: true }),
        rows[3],
    );

    // ---- frequency / callsign / grid prompt
    if let Some((kind, buf)) = &app.input {
        let title = match kind {
            Prompt::Freq => " Frequency (MHz, e.g. 14.074) ",
            Prompt::Call if buf.is_empty() => " Your callsign (Enter saves, Esc skips) ",
            Prompt::Call if settings::parse_call(buf).is_none() => " Callsign: not a standard call yet ",
            Prompt::Call => " Callsign: Enter saves ",
            Prompt::Grid if buf.is_empty() => " Your grid (Enter saves, Esc skips) ",
            Prompt::Grid if settings::parse_grid(buf).is_none() => " Grid: 4 or 6 characters, like AA00 ",
            Prompt::Grid => " Grid (4 characters are sent): Enter saves ",
        };
        let r = centered(48, 3, area);
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(format!("{}_", buf)).block(Block::default().borders(Borders::ALL).title(title)),
            r,
        );
    }
}

const GUTTER: usize = 9;

fn heat(v: u8) -> Color {
    let stops: [(f32, [f32; 3]); 6] = [
        (0.0, [0.0, 0.0, 25.0]),
        (0.25, [0.0, 40.0, 140.0]),
        (0.5, [0.0, 180.0, 200.0]),
        (0.7, [240.0, 240.0, 60.0]),
        (0.88, [255.0, 80.0, 0.0]),
        (1.0, [255.0, 255.0, 255.0]),
    ];
    let t = v as f32 / 255.0;
    for w in stops.windows(2) {
        if t <= w[1].0 {
            let k = (t - w[0].0) / (w[1].0 - w[0].0);
            let c = |i: usize| (w[0].1[i] + (w[1].1[i] - w[0].1[i]) * k) as u8;
            return Color::Rgb(c(0), c(1), c(2));
        }
    }
    Color::White
}

fn waterfall_lines(app: &App, width: usize, rows: usize) -> Vec<Line<'static>> {
    let cols = width.saturating_sub(GUTTER).max(1);
    let bins = audio::BINS;
    let mut out = Vec::with_capacity(rows);
    let n = app.wf.len();
    for r in 0..rows {
        let mut spans: Vec<Span> = Vec::with_capacity(cols + 1);
        if r < n {
            let (epoch, row) = &app.wf[n - 1 - r];
            // time label where a 15 s slot boundary falls between this row and the older one
            let older = if r + 1 < n { app.wf[n - 2 - r].0 } else { *epoch - 1 };
            let label = if epoch / 15 != older / 15 {
                let e = (epoch / 15) * 15;
                chrono::DateTime::from_timestamp(e, 0).unwrap().format("%H:%M:%S ").to_string()
            } else {
                " ".repeat(GUTTER)
            };
            spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
            for x in 0..cols {
                let lo = x * bins / cols;
                let hi = ((x + 1) * bins / cols).max(lo + 1).min(bins);
                let v = row[lo..hi].iter().copied().max().unwrap_or(0);
                spans.push(Span::styled(" ", Style::default().bg(heat(v))));
            }
        } else {
            spans.push(Span::raw(" ".repeat(width)));
        }
        out.push(Line::from(spans));
    }
    out
}

fn axis_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let cols = width.saturating_sub(GUTTER).max(1);
    let mut ruler = vec![' '; cols];
    for k in 0..=6u32 {
        let hz = k * 500;
        let label = format!("{}", hz);
        let x = ((hz as f64 / 3000.0) * (cols.saturating_sub(1)) as f64) as usize;
        let x = x.min(cols.saturating_sub(label.len()));
        for (i, ch) in label.chars().enumerate() {
            if x + i < cols {
                ruler[x + i] = ch;
            }
        }
    }
    let pos = |hz: u32| (((hz.min(3000)) as f64 / 3000.0) * (cols.saturating_sub(1)) as f64) as usize;
    let w = (cols * 50 / 3000).max(1);
    let mut sig = vec![' '; cols];
    for m in &app.last_slot_msgs {
        let c = match m.kind {
            Kind::ToMe => '@',
            Kind::Cq => '*',
            Kind::Other => '|',
        };
        let x = pos(m.hz);
        for k in 0..w {
            if x + k < cols {
                sig[x + k] = c;
            }
        }
    }
    let mut txm = vec![' '; cols];
    let x = pos(app.audio);
    for k in 0..w {
        if x + k < cols {
            txm[x + k] = '^';
        }
    }
    let pad = " ".repeat(GUTTER);
    vec![
        Line::from(Span::styled(format!("{}{}", pad, ruler.into_iter().collect::<String>()), Style::default().fg(Color::DarkGray))),
        Line::from(format!("{}{}", pad, sig.into_iter().collect::<String>())),
        Line::from(Span::styled(format!("{}{}", pad, txm.into_iter().collect::<String>()), Style::default().fg(Color::Red))),
    ]
}

fn centered(w: u16, h: u16, r: Rect) -> Rect {
    Rect {
        x: r.x + r.width.saturating_sub(w) / 2,
        y: r.y + r.height.saturating_sub(h) / 2,
        width: w.min(r.width),
        height: h.min(r.height),
    }
}

fn run(term: &mut DefaultTerminal, mut app: App) -> std::io::Result<()> {
    while !app.quit {
        app.drain();
        term.draw(|f| ui(f, &app))?;
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    app.key(k.code, k.modifiers);
                }
            }
        }
    }
    app.send(Cmd::Abort);
    app.send(Cmd::Quit);
    Ok(())
}

fn main() {
    // refuse to start if something else holds the radio
    for pat in ["qsstv", "ft8live"] {
        let out = std::process::Command::new("pgrep").args(["-f", &format!("bin/{}|{}\\.sh|^{}$", pat, pat, pat)]).output();
        if pat == "qsstv" {
            let o = std::process::Command::new("pgrep").args(["-x", "qsstv"]).output();
            if matches!(o, Ok(ref x) if x.status.success()) {
                eprintln!("QSSTV is running and holds the radio's audio. Close it first.");
                std::process::exit(1);
            }
        } else if let Ok(o) = out {
            let _ = o;
        }
    }
    let rounds = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(3);
    let (to_engine, cmd_rx) = channel();
    let (ev_tx, from_engine) = channel();
    let shared = audio::Shared::new();
    let dev = std::env::var("FT8_DEVICE").unwrap_or_else(|_| "usbstream:CARD=CODEC".into());
    audio::spawn(shared.clone(), ev_tx.clone(), dev);
    let call = settings::load(&settings::callsign_path(), settings::parse_call).unwrap_or_default();
    let grid = settings::load(&settings::grid_path(), settings::parse_grid).unwrap_or_default();
    let (engine_call, engine_grid) = (call.clone(), grid.clone());
    let handle = std::thread::spawn(move || Engine::new(ev_tx, cmd_rx, shared, engine_call, engine_grid).run());
    let app = App {
        // ask for missing settings straight away
        input: if call.is_empty() {
            Some((Prompt::Call, String::new()))
        } else {
            grid.is_empty().then(|| (Prompt::Grid, String::new()))
        },
        call,
        grid,
        msgs: vec![],
        sel: None,
        log: vec![],
        freq: 0,
        mode: String::new(),
        ptt: false,
        strength: -60.0,
        armed: false,
        audio: 800,
        vol: 0.9,
        state: "Idle (monitoring)".into(),
        activity: String::new(),
        meter: String::new(),
        last_slot_msgs: vec![],
        wf: VecDeque::new(),
        acc: vec![0; audio::BINS],
        acc_t0: 0.0,
        rounds,
        to_engine,
        from_engine,
        quit: false,
    };
    let mut term = ratatui::init();
    let res = run(&mut term, app);
    ratatui::restore();
    // give the engine a moment to unkey and exit
    let t0 = std::time::Instant::now();
    while !handle.is_finished() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Err(e) = res {
        eprintln!("error: {e}");
    }
}
