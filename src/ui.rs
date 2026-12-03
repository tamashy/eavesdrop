//! Main terminal UI. Two views, switched with Tab:
//!  * Record     — start / pause / stop, level meters, level history, warnings
//!  * Recordings — list of saved recordings and a player (see `browser`)
//!
//! Stopping a recording saves it in the background and gets the next one ready,
//! so you can listen to it and record again without leaving the app.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use anyhow::Result;
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

use crate::{
    Meter,
    browser::{self, Library},
    clock::State,
    input::{self, Action, TextInput},
    meter,
    record::{Outcome, Recorder, Saving, Take},
    theme::{self, Themed, Tone},
};

const TICK: Duration = Duration::from_millis(100);
const HISTORY: usize = 600; // 60 s at 10 Hz
const SILENCE: f32 = 0.001; // -60 dBFS
const SILENT_WARN_AFTER: Duration = Duration::from_secs(15);
/// Peak marker stays put this long before falling back.
const PEAK_HOLD: Duration = Duration::from_millis(1500);
/// "CLIP" stays visible this long after a sample hit full scale.
const CLIP_SHOW: Duration = Duration::from_secs(3);
/// A dropout note stays visible this long.
const GLITCH_SHOW: Duration = Duration::from_secs(10);
/// Peak at or above this counts as clipping (-0.1 dBFS).
const CLIP: f32 = 0.9886;

pub struct Config {
    pub recorder: Recorder,
    /// Auto-stop (and save) after this much *recorded* time.
    pub limit: Option<Duration>,
    /// Start the first recording right away.
    pub start_now: bool,
    /// Description for the first recording (`--about`).
    pub about: String,
    /// Fires on SIGINT (only relevant if raw mode didn't catch Ctrl+C).
    pub stop: mpsc::Receiver<()>,
    /// Shown on the Record view at the start (e.g. recovered recordings).
    pub notes: Vec<String>,
    /// Interrupted recordings being recovered in the background.
    pub recovering: Vec<Saving>,
}

struct Channel {
    name: String,
    meter: Arc<Meter>,
    level: f32,
    /// Recent peak, held for `PEAK_HOLD` then falling.
    peak: f32,
    peak_at: Instant,
    clipped_at: Option<Instant>,
    hist: VecDeque<u64>,
    last_sound: Option<Instant>,
    /// Dropouts already looked at.
    glitches_seen: u32,
    /// Dropouts while recording this take, and when the last one was.
    glitches: u32,
    glitch_at: Option<Instant>,
}

impl Channel {
    fn new((name, meter): (String, Arc<Meter>)) -> Self {
        Self {
            name,
            meter,
            level: 0.0,
            peak: 0.0,
            peak_at: Instant::now(),
            clipped_at: None,
            hist: VecDeque::with_capacity(HISTORY),
            last_sound: None,
            glitches_seen: 0,
            glitches: 0,
            glitch_at: None,
        }
    }

    fn tick(&mut self, now: Instant, recording: bool) {
        // Dropouts only matter while recording; while idle they are ignored.
        let g = self.meter.glitches.load(Ordering::Relaxed);
        if g > self.glitches_seen {
            if recording {
                self.glitches += g - self.glitches_seen;
                self.glitch_at = Some(now);
            }
            self.glitches_seen = g;
        }
        let p = self.meter.take_peak();
        // Fast attack, smooth release so the meter is readable.
        self.level = p.max(self.level * 0.75);
        if p >= self.peak {
            self.peak = p;
            self.peak_at = now;
        } else if now.duration_since(self.peak_at) >= PEAK_HOLD {
            self.peak = (self.peak * 0.8).max(self.level);
        }
        if p >= CLIP {
            self.clipped_at = Some(now);
        }
        if self.hist.len() == HISTORY {
            self.hist.pop_front();
        }
        self.hist.push_back((level_ratio(p) * 100.0) as u64);
        if p > SILENCE {
            self.last_sound = Some(now);
        }
    }

    fn clipping(&self) -> bool {
        self.clipped_at.is_some_and(|t| t.elapsed() < CLIP_SHOW)
    }

    fn muted(&self) -> bool {
        self.meter.muted.load(Ordering::Relaxed)
    }
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Peak (0..1) → meter position (0..1) on a -60..0 dB scale.
fn level_ratio(p: f32) -> f64 {
    if p <= 0.0 {
        return 0.0;
    }
    (((20.0 * p.log10()) + 60.0) / 60.0).clamp(0.0, 1.0) as f64
}

fn db_label(p: f32) -> String {
    if p <= SILENCE {
        "  -∞ dB".into()
    } else {
        format!("{:>4.0} dB", 20.0 * p.log10())
    }
}

fn level_color(p: f32) -> Color {
    let db = 20.0 * p.max(1e-9).log10();
    let t = theme::get();
    if db > -3.0 {
        t.err
    } else if db > -12.0 {
        t.warn
    } else {
        t.ok
    }
}

/// "~/…/eavesdrop/eavesdrop_2026-11-05.opus" — home shortened, middle elided to fit `max` chars.
pub fn short_path(p: &Path, max: usize) -> String {
    let mut s = p.display().to_string();
    if let Some(home) = dirs::home_dir().map(|h| h.display().to_string())
        && let Some(rest) = s.strip_prefix(&home)
    {
        s = format!("~{rest}");
    }
    let n = s.chars().count();
    if n <= max || max < 8 {
        return s;
    }
    let tail: String = s.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

pub fn fmt_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.2} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b => format!("{} KB", b / 1024),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Record,
    Recordings,
}

/// The current take with its UI state.
struct Live {
    take: Take,
    system: Channel,
    mic: Option<Channel>,
}

struct App {
    rec: Recorder,
    limit: Option<Duration>,
    live: Option<Live>,
    /// Opening the capture streams failed (Space retries).
    open_error: Option<String>,
    library: Library,
    view: View,
    /// Takes being finished in the background.
    saving: Vec<Saving>,
    /// Result of the last save, shown on the Record view.
    notes: Vec<(Tone, String)>,
    /// Description of the current recording, saved with it.
    about: String,
    /// Editor for `about` while open.
    about_edit: Option<TextInput>,
    /// "Discard this recording?" is being asked.
    confirm_discard: bool,
}

impl App {
    fn new(rec: Recorder, limit: Option<Duration>, about: String) -> Result<Self> {
        let library = Library::new(rec.out_dir.clone())?;
        let mut app = Self {
            rec,
            limit,
            live: None,
            open_error: None,
            library,
            view: View::Record,
            saving: Vec::new(),
            notes: Vec::new(),
            about,
            about_edit: None,
            confirm_discard: false,
        };
        app.open_take();
        Ok(app)
    }

    fn open_take(&mut self) {
        match self.rec.new_take() {
            Ok(take) => {
                let system = Channel::new((self.rec.system.name.clone(), take.system.clone()));
                let mic = match (&self.rec.mic, &take.mic) {
                    (Some(i), Some(m)) => Some(Channel::new((i.name.clone(), m.clone()))),
                    _ => None,
                };
                self.live = Some(Live { take, system, mic });
                self.open_error = None;
            }
            Err(e) => self.open_error = Some(format!("{e:#}")),
        }
    }

    fn state(&self) -> Option<State> {
        self.live.as_ref().map(|l| l.take.clock.state())
    }

    fn toggle_recording(&mut self) {
        let Some(live) = &self.live else {
            self.open_take(); // retry after an error
            return;
        };
        if live.take.clock.toggle() == State::Recording {
            // Playing back now would end up in the recording.
            self.library.pause_playback();
        }
    }

    /// Stops the current take, saves it in the background, gets a new one ready.
    fn stop_and_save(&mut self) {
        self.confirm_discard = false;
        let Some(live) = self.live.take() else { return };
        let name = live.take.output_path();
        self.saving
            .push(live.take.stop(std::mem::take(&mut self.about)));
        self.notes = vec![(
            Tone::Warn,
            format!(
                "… Saving {}",
                name.file_name().unwrap_or_default().to_string_lossy()
            ),
        )];
        self.open_take();
    }

    /// Throws the current take away (nothing saved) and gets a new one ready.
    fn discard(&mut self) {
        self.confirm_discard = false;
        let Some(live) = self.live.take() else { return };
        let recorded = live.take.clock.recorded();
        // Joined like a save, so its temp files are gone before the app exits.
        self.saving.push(live.take.discard());
        self.about.clear();
        self.notes = vec![(
            Tone::Warn,
            format!(
                "✗ Recording discarded ({} not saved)",
                fmt_duration(recorded)
            ),
        )];
        self.open_take();
    }

    /// Collects finished saves.
    fn poll_saving(&mut self) {
        let (done, pending): (Vec<_>, Vec<_>) =
            self.saving.drain(..).partition(|h| h.is_finished());
        self.saving = pending;
        for h in done {
            let mut saved = None;
            let result = h
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("save thread panicked")));
            match result {
                Ok(Outcome::Discarded | Outcome::Aborted) => continue,
                Ok(Outcome::Saved {
                    path,
                    recorded,
                    warnings,
                    ..
                }) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let msg = format!(
                        "✓ Saved {name} ({}) — Tab to listen",
                        fmt_duration(recorded)
                    );
                    self.library.set_status(Tone::Ok, format!("✓ Saved {name}"));
                    self.notes = vec![(Tone::Ok, msg)];
                    self.notes
                        .extend(warnings.into_iter().map(|w| (Tone::Warn, w)));
                    saved = Some(path.clone());
                }
                Err(e) => {
                    let msg = format!("✗ Saving failed: {e:#}");
                    self.library.set_status(Tone::Err, msg.clone());
                    self.notes = vec![(Tone::Err, msg)];
                }
            }
            if let Err(e) = self.library.rescan() {
                self.library.set_status(Tone::Err, format!("✗ {e:#}"));
            }
            if let Some(p) = &saved {
                self.library.select_path(p);
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        if let Some(live) = self.live.as_mut() {
            let recording = live.take.clock.state() == State::Recording;
            live.system.tick(now, recording);
            if let Some(m) = live.mic.as_mut() {
                m.tick(now, recording);
            }
        }
        if let (Some(limit), Some(live)) = (self.limit, &self.live)
            && live.take.clock.recorded() >= limit
        {
            self.stop_and_save();
        }
        if self.live.as_ref().is_some_and(|l| l.take.status.full()) {
            self.stop_and_save();
            self.notes.push((
                Tone::Warn,
                "⚠ Stopped: the WAV file reached its 4 GB limit (~6 h). Use --format opus for longer recordings.".into(),
            ));
        }
        self.poll_saving();
        self.library.recording = self.state() == Some(State::Recording);
    }

    /// Returns false to quit.
    fn handle_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Paste(s) => {
                if let Some(ed) = &mut self.about_edit {
                    ed.insert_str(&s);
                } else if self.view == View::Recordings {
                    self.library.paste(&s);
                }
                true
            }
            Event::Key(k) if k.kind == KeyEventKind::Press => self.handle_key(k),
            _ => true,
        }
    }

    /// Returns false to quit.
    fn handle_key(&mut self, k: KeyEvent) -> bool {
        // Open dialogs get every key, so typing "q" or Tab doesn't quit / switch.
        if let Some(ed) = &mut self.about_edit {
            match ed.handle_key(k) {
                Action::None => {}
                Action::Cancel => self.about_edit = None,
                Action::Submit => {
                    self.about = ed.text().trim_end().to_string();
                    self.about_edit = None;
                }
            }
            return true;
        }
        if self.confirm_discard {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.discard(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.confirm_discard = false
                }
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.confirm_discard = false
                }
                _ => {}
            }
            return true;
        }
        if self.view == View::Recordings && self.library.modal_open() {
            self.library.handle_key(k);
            return true;
        }
        match k.code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Char('t') => {
                theme::cycle();
                return true;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.view = match self.view {
                    View::Record => View::Recordings,
                    View::Recordings => View::Record,
                };
                return true;
            }
            _ => {}
        }
        match self.view {
            View::Record => match k.code {
                KeyCode::Esc => return false,
                KeyCode::Char(' ') | KeyCode::Char('p') | KeyCode::Enter => self.toggle_recording(),
                KeyCode::Char('s') => {
                    if self.live.as_ref().is_some_and(|l| l.take.clock.started()) {
                        self.stop_and_save();
                    }
                }
                KeyCode::Char('x') => {
                    if self.live.as_ref().is_some_and(|l| l.take.clock.started()) {
                        self.confirm_discard = true;
                    }
                }
                KeyCode::Char('m') => {
                    if let Some(m) = self.live.as_ref().and_then(|l| l.mic.as_ref()) {
                        m.meter.muted.fetch_xor(true, Ordering::Relaxed);
                    }
                }
                KeyCode::Char('e') => self.about_edit = Some(TextInput::new(&self.about, true)),
                _ => {}
            },
            View::Recordings => match k.code {
                KeyCode::Esc => self.view = View::Record,
                _ => {
                    self.library.recording = self.state() == Some(State::Recording);
                    self.library.handle_key(k);
                }
            },
        }
        true
    }

    /// Stops the current take (saving it if it was started) and returns all pending saves.
    fn finish(mut self) -> Vec<Saving> {
        if let Some(live) = self.live.take() {
            self.saving.push(live.take.stop(self.about));
        }
        self.saving
    }
}

/// Runs the app until the user quits. Returns the saves still in progress
/// (including the current recording, if one was started).
pub fn run(cfg: Config) -> Result<Vec<Saving>> {
    let Config {
        recorder,
        limit,
        start_now,
        about,
        stop,
        notes,
        recovering,
    } = cfg;
    let mut app = App::new(recorder, limit, about)?;
    app.notes = notes.into_iter().map(|n| (Tone::Ok, n)).collect();
    if !recovering.is_empty() {
        app.notes.push((
            Tone::Warn,
            format!(
                "… Recovering {} unfinished recording(s) from an older version",
                recovering.len()
            ),
        ));
    }
    app.saving = recovering;
    if start_now {
        app.toggle_recording();
    }

    let mut terminal = init_terminal();
    let result = (|| -> Result<()> {
        let mut last_tick = Instant::now() - TICK;
        loop {
            let now = Instant::now();
            if now.duration_since(last_tick) >= TICK {
                last_tick = now;
                app.tick(now);
                terminal.draw(|f| draw(f, &mut app))?;
            }
            if stop.try_recv().is_ok() {
                return Ok(());
            }
            if event::poll(TICK.saturating_sub(last_tick.elapsed()))?
                && !app.handle_event(event::read()?)
            {
                return Ok(());
            }
        }
    })();
    restore_terminal();
    let pending = app.finish();
    result.map(|()| pending)
}

fn draw(f: &mut Frame, app: &mut App) {
    let t = theme::get();
    fill_background(f);
    let [tabs, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(f.area());

    // ---- tab bar (with the recording state, visible from both views) ------
    let tab = |label: &'static str, v: View| {
        if app.view == v {
            Span::styled(
                format!(" {label} "),
                Style::new().fg(t.on_color).bg(t.accent).bold(),
            )
        } else {
            Span::raw(format!(" {label} ")).subtle()
        }
    };
    let mut spans = vec![
        Span::raw(" eavesdrop  ").bold(),
        tab("● Record", View::Record),
        Span::raw(" "),
        tab("♫ Recordings", View::Recordings),
        Span::raw("   Tab switch · t theme: ").subtle(),
        Span::raw(t.name).subtle(),
    ];
    if let Some(live) = &app.live {
        let clock = &live.take.clock;
        let blink = (clock.origin().elapsed().as_millis() / 600).is_multiple_of(2);
        match clock.state() {
            State::Recording => {
                spans.push(Span::styled(
                    if blink { "   ● REC " } else { "     REC " },
                    Style::new().fg(t.err).bold(),
                ));
                spans.push(Span::raw(fmt_duration(clock.recorded())).bold());
            }
            State::Paused => {
                spans.push(Span::styled(
                    "   ❚❚ PAUSED ",
                    Style::new().fg(t.warn).bold(),
                ));
                spans.push(Span::raw(fmt_duration(clock.recorded())).bold());
            }
            State::Ready => {}
        }
    }
    if !app.saving.is_empty() {
        spans.push(Span::raw("   saving…").fg(t.warn));
    }
    f.render_widget(Line::from(spans), tabs);

    match app.view {
        View::Record => draw_record(f, body, app),
        View::Recordings => app.library.draw(f, body),
    }
    if app.confirm_discard
        && let Some(live) = &app.live
    {
        let recorded = fmt_duration(live.take.clock.recorded());
        input::draw_confirm(
            f,
            body,
            "Discard recording?".into(),
            vec![
                Line::from(vec![
                    Span::raw("Throw away this recording ("),
                    Span::raw(recorded).bold(),
                    Span::raw(") without saving it?"),
                ]),
                Line::from("It keeps recording until you answer. This can't be undone.").subtle(),
            ],
            Tone::Err,
        );
    }
    if let Some(ed) = &mut app.about_edit {
        input::draw_input(
            f,
            body,
            "About this recording".into(),
            vec![
                Line::from("What is this recording about? Topic, people, key points…").subtle(),
                Line::from("Saved next to the recording when it's saved.").subtle(),
            ],
            ed,
            8,
            browser::describe_hint(ed),
        );
    }
}

/// Paints the theme's background over the whole screen.
pub fn fill_background(f: &mut Frame) {
    f.render_widget(Block::new().style(theme::get().base()), f.area());
}

/// Like `ratatui::init`, plus bracketed paste (so pasted text arrives in one piece).
pub fn init_terminal() -> ratatui::DefaultTerminal {
    let t = ratatui::init();
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::EnableBracketedPaste
    );
    t
}

pub fn restore_terminal() {
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::DisableBracketedPaste
    );
    ratatui::restore();
}

fn draw_record(f: &mut Frame, area: Rect, app: &App) {
    let t = theme::get();
    let Some(live) = &app.live else {
        let mut lines = vec![Line::from(Span::styled(
            format!(
                "✗ Cannot open audio devices: {}",
                app.open_error.as_deref().unwrap_or("?")
            ),
            Style::new().fg(t.err),
        ))];
        lines.push(Line::from("Press Space to try again, Tab for recordings, q to quit.").subtle());
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
        return;
    };
    let clock = &live.take.clock;
    let (system, mic) = (&live.system, live.mic.as_ref());
    let limit = app.limit;
    let state = clock.state();
    let recorded = clock.recorded();
    // Warnings look at how long the devices have been open, so problems show up
    // while still in the ready state, before anything is recorded.
    let mut warnings = collect_warnings(clock.origin().elapsed(), system, mic);
    if let Some(e) = live.take.status.error() {
        warnings.insert(
            0,
            (
                Tone::Err,
                format!(
                    "✗ Writing the recording failed: {e}. The audio up to that point will be saved."
                ),
            ),
        );
    }
    warnings.extend(app.notes.iter().cloned());

    let [header, system_area, mic_area, info, warn_area, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(5),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(area);

    // ---- header ------------------------------------------------------------
    let blink = (clock.origin().elapsed().as_millis() / 600).is_multiple_of(2);
    let (icon, label, color) = match state {
        State::Ready => (" ○ ", "READY ", t.warn),
        State::Recording => (if blink { " ● " } else { "   " }, "REC ", t.err),
        State::Paused => (" ❚❚ ", "PAUSED ", t.warn),
    };
    let mut spans = vec![
        Span::styled(icon, Style::new().fg(color).bold()),
        Span::styled(label, Style::new().fg(color).bold()),
        Span::styled(fmt_duration(recorded), Style::new().bold()),
    ];
    match state {
        State::Ready => spans.push(Span::raw("   press Space to start recording").fg(t.warn)),
        State::Paused => spans.push(Span::raw("   press Space to resume").fg(t.warn)),
        State::Recording => {}
    }
    if let Some(l) = limit {
        spans.push(
            Span::raw(format!(
                "   auto-stop in {}",
                fmt_duration(l.saturating_sub(recorded))
            ))
            .subtle(),
        );
    }
    f.render_widget(Line::from(spans), header);

    // ---- channels ----------------------------------------------------------
    draw_channel(f, system_area, "System audio", Some(system));
    draw_channel(f, mic_area, "Microphone", mic);

    // ---- info --------------------------------------------------------------
    let bytes = live.take.status.bytes.load(Ordering::Relaxed);
    let output = live.take.output_path();
    let info_text = vec![
        Line::from(vec![
            Span::raw(if state == State::Ready {
                "Will save  "
            } else {
                "Saving to  "
            })
            .subtle(),
            Span::raw(short_path(&output, info.width.saturating_sub(13) as usize)),
        ]),
        Line::from(vec![
            Span::raw("Size       ").subtle(),
            Span::raw(fmt_bytes(bytes)),
        ]),
        match app.about.lines().next() {
            Some(first) => Line::from(vec![
                Span::raw("About      ").subtle(),
                Span::raw(first.to_string()).fg(t.info),
                Span::raw(if app.about.lines().count() > 1 {
                    " …"
                } else {
                    ""
                })
                .subtle(),
            ]),
            None => Line::from(vec![
                Span::raw("About      ").subtle(),
                Span::raw("press e to note what this recording is about").subtle(),
            ]),
        },
    ];
    f.render_widget(
        Paragraph::new(info_text).block(theme::panel().title(" Recording ")),
        info,
    );

    // ---- warnings / save results -------------------------------------------
    if !warnings.is_empty() {
        let lines: Vec<Line> = warnings
            .into_iter()
            .map(|(tone, text)| Line::from(Span::styled(text, Style::new().fg(tone.color()))))
            .collect();
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), warn_area);
    }

    // ---- footer ------------------------------------------------------------
    let key = browser::key_span;
    let toggle = match state {
        State::Ready => " start   ",
        State::Recording => " pause   ",
        State::Paused => " resume   ",
    };
    let mut footer_spans = vec![key("space"), Span::raw(toggle)];
    if state != State::Ready {
        footer_spans.extend([
            key("s"),
            Span::raw(" stop & save   "),
            key("x"),
            Span::raw(" discard   "),
        ]);
    }
    if let Some(m) = mic {
        footer_spans.push(key("m"));
        footer_spans.push(Span::raw(if m.muted() {
            " unmute mic   "
        } else {
            " mute mic   "
        }));
    }
    footer_spans.extend([
        key("e"),
        Span::raw(" about   "),
        key("tab"),
        Span::raw(" recordings   "),
        key("t"),
        Span::raw(" theme   "),
        key("q"),
        Span::raw(if state == State::Ready {
            " quit"
        } else {
            " save & quit"
        }),
    ]);
    // Wraps onto a second line in narrow terminals.
    f.render_widget(
        Paragraph::new(Line::from(footer_spans)).wrap(Wrap { trim: true }),
        footer,
    );
}

fn draw_channel(f: &mut Frame, area: Rect, label: &str, ch: Option<&Channel>) {
    let t = theme::get();
    let Some(ch) = ch else {
        let block = theme::panel()
            .border_style(Style::new().fg(t.off))
            .title(format!(" {label} · off "));
        f.render_widget(
            Paragraph::new("No microphone — recording system audio only")
                .subtle()
                .block(block),
            area,
        );
        return;
    };

    let muted = ch.muted();
    let mut title = vec![
        Span::raw(format!(" {label} · ")),
        Span::raw(ch.name.clone()).bold(),
        Span::raw(" "),
    ];
    if ch.clipping() && !muted {
        title.push(Span::styled(
            " CLIP ",
            Style::new().fg(t.on_color).bg(t.err).bold(),
        ));
        title.push(Span::raw(" "));
    }
    if muted {
        title.push(Span::styled(
            " MUTED ",
            Style::new().fg(t.on_color).bg(t.err).bold(),
        ));
        title.push(Span::raw(" "));
    }
    let block = theme::panel().title(Line::from(title));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [meter_row, scale_row, hist_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(if inner.height >= 4 { 1 } else { 0 }),
        Constraint::Min(0),
    ])
    .areas(inner);

    // Bar + current level, e.g. "███████▌    ▕   -18 dB".
    let label = db_label(ch.level);
    let label_w = label.chars().count() as u16 + 1;
    let [bar_area, label_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(label_w)]).areas(meter_row);
    let buf = f.buffer_mut();
    meter::bar(
        buf,
        bar_area,
        t,
        level_ratio(ch.level),
        level_ratio(ch.peak),
        muted,
    );
    let label_color = if muted { t.off } else { level_color(ch.level) };
    buf.set_string(
        label_area.x + 1,
        label_area.y,
        label,
        Style::new().fg(label_color).bold(),
    );
    meter::scale(
        buf,
        Rect {
            width: bar_area.width,
            ..scale_row
        },
        t.subtle().fg.unwrap_or(t.off),
    );

    let data: Vec<u64> = ch.hist.iter().copied().collect();
    meter::history(buf, hist_area, t, &data, muted);
}

fn collect_warnings(
    elapsed: Duration,
    system: &Channel,
    mic: Option<&Channel>,
) -> Vec<(Tone, String)> {
    let mut w = Vec::new();
    for (label, ch) in [("System audio", Some(system)), ("Microphone", mic)] {
        let Some(ch) = ch else { continue };
        if let Some(e) = ch.meter.error.lock().ok().and_then(|e| e.clone()) {
            w.push((Tone::Err, format!("✗ {label}: {e}")));
        }
        if ch.glitch_at.is_some_and(|t| t.elapsed() < GLITCH_SHOW) {
            w.push((
                Tone::Warn,
                format!(
                    "⚠ {label}: brief dropout, the computer was busy ({} in this recording)",
                    ch.glitches
                ),
            ));
        }
    }
    let silent_for = match system.last_sound {
        Some(t) => t.elapsed(),
        None => elapsed,
    };
    if silent_for >= SILENT_WARN_AFTER {
        let hint = if system.last_sound.is_none() && cfg!(target_os = "macos") {
            " If others are talking, allow your terminal app under System Settings › Privacy & \
             Security › Screen & System Audio Recording (\"System Audio Recording Only\"), then restart it."
        } else if system.last_sound.is_none() {
            " Check the sound plays through the captured device (eavesdrop --list, --system)."
        } else {
            ""
        };
        w.push((
            Tone::Warn,
            format!("⚠ No system audio for {}.{hint}", fmt_duration(silent_for)),
        ));
    }
    if let Some(m) = mic
        && !m.muted()
        && m.last_sound.is_none()
        && elapsed >= SILENT_WARN_AFTER
    {
        w.push((
            Tone::Warn,
            "⚠ Microphone has been silent since the start — check mic permission / device.".into(),
        ));
    }
    w
}
