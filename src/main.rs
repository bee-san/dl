mod aria2;

use anyhow::{Result, bail};
use aria2::{Aria2, Download};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Margin};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str = "\
dl — resilient downloader with a TUI. Resumes partial files and retries on network errors.

  dl [URL...]                open the TUI, adding any URLs given
  dl -d DIR [URL...]         download into DIR (default ~/Downloads)
  dl -i FILE                 add every URL listed in FILE (one per line)
  dl -l LIMIT                cap total speed, e.g. 5M or 500K (0 = no cap); remembered

Unfinished downloads are remembered: quit with q and run dl again to pick them up.";

/// aria2 exit codes that retrying won't fix.
fn fatal(code: u32) -> Option<&'static str> {
    match code {
        3 => Some("not found (404)"),
        9 => Some("not enough disk space"),
        13 => Some("file already exists"),
        24 => Some("authorization failed"),
        28 => Some("bad option"),
        _ => None,
    }
}

/// Retry state, keyed by a download's first URL so it survives the gid changing on re-add.
struct Retry {
    attempts: u32,
    /// When to re-add; None while the current attempt is still running.
    at: Option<Instant>,
}

enum Mode {
    Normal,
    Adding(String),
    Limit(String),
    ConfirmRemove(String),
    Help,
}

/// Every key, for the ? screen.
const KEYS: &[(&str, &str)] = &[
    ("a", "add URLs (paste several at once)"),
    ("p / space", "pause or resume the selected download"),
    ("P", "pause or resume everything"),
    ("l", "set a max total download speed"),
    ("r", "retry a failed download now"),
    ("x / Del", "remove the selected download"),
    ("c", "clear finished downloads from the list"),
    ("j k / ↑ ↓", "move up and down"),
    ("g G / Home End", "jump to top or bottom"),
    ("?", "show or hide this help"),
    ("q / Esc", "quit (unfinished downloads resume next time)"),
    ("", ""),
    ("paste", "pasting a URL anywhere adds it"),
    ("Ctrl-U", "clear a text prompt"),
];

enum Edit {
    Submit,
    Cancel,
    Continue,
}

/// Shared line editing for the text prompts.
fn edit_line(buf: &mut String, code: KeyCode, mods: KeyModifiers) -> Edit {
    match code {
        KeyCode::Enter => return Edit::Submit,
        KeyCode::Esc => return Edit::Cancel,
        KeyCode::Backspace => {
            buf.pop();
        }
        KeyCode::Char('u') if mods.contains(KeyModifiers::CONTROL) => buf.clear(),
        KeyCode::Char(c) => buf.push(c),
        _ => {}
    }
    Edit::Continue
}

/// Parses a speed like "5M", "500k", "1.5 MiB/s" or "2048" into bytes per second.
/// "0", "off", "none" and "" mean no limit.
fn parse_speed(text: &str) -> Option<u64> {
    let t = text.trim().to_ascii_lowercase().replace(' ', "");
    let t = t.trim_end_matches("/s").trim_end_matches("ps");
    if matches!(t, "" | "0" | "off" | "none" | "no" | "unlimited") {
        return Some(0);
    }
    let t = t.trim_end_matches("ib").trim_end_matches('b');
    let (num, mult) = match t.chars().last()? {
        'k' => (&t[..t.len() - 1], 1024.0),
        'm' => (&t[..t.len() - 1], 1024.0 * 1024.0),
        'g' => (&t[..t.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (t, 1.0),
    };
    let n: f64 = num.parse().ok()?;
    (n >= 0.0 && n.is_finite()).then_some((n * mult) as u64)
}

struct App {
    aria: Aria2,
    downloads: HashMap<String, Download>,
    order: Vec<String>,
    table: TableState,
    mode: Mode,
    message: Option<(String, Instant)>,
    retries: HashMap<String, Retry>,
    dir: PathBuf,
    /// Overall speed cap in bytes/s; 0 = none.
    limit: u64,
    limit_file: PathBuf,
}

fn main() -> Result<()> {
    let home = PathBuf::from(std::env::var("HOME")?);
    let mut dir = home.join("Downloads");
    let mut urls = Vec::new();
    let mut limit_arg = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-d" => {
                dir = PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("-d needs a directory"))?,
                )
            }
            "-i" => {
                let file = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("-i needs a file"))?;
                urls.extend(split_urls(&std::fs::read_to_string(file)?));
            }
            "-l" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("-l needs a speed, e.g. 5M"))?;
                limit_arg =
                    Some(parse_speed(&v).ok_or_else(|| anyhow::anyhow!("can't read speed {v:?}"))?);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if s.starts_with('-') => bail!("unknown option {s}\n\n{USAGE}"),
            _ => urls.push(a),
        }
    }
    std::fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;

    let state = std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".local/state"))
        .join("dl");
    std::fs::create_dir_all(&state)?;
    // One dl at a time: two would overwrite each other's session file.
    let lock = std::fs::File::create(state.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!("dl is already running in another terminal — add URLs there (press a).");
    }
    let aria = Aria2::spawn(&dir, &state.join("session"))?;
    let limit_file = state.join("limit");
    let saved = std::fs::read_to_string(&limit_file)
        .ok()
        .and_then(|s| s.trim().parse().ok());

    let mut app = App {
        aria,
        downloads: HashMap::new(),
        order: Vec::new(),
        table: TableState::default().with_selected(Some(0)),
        mode: Mode::Normal,
        message: None,
        retries: HashMap::new(),
        dir,
        limit: 0,
        limit_file,
    };
    if let Some(l) = limit_arg.or(saved) {
        app.set_limit(l);
    }
    app.refresh()?;
    app.add_urls(&urls);

    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let result = app.run(&mut terminal);
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    // Don't carry downloads that can never succeed (404, auth...) into the next session.
    for d in app.downloads.values() {
        if d.status == "error" && d.error_code.and_then(fatal).is_some() {
            let _ = app.aria.forget(&d.gid);
        }
    }
    let unfinished = app.unfinished();
    if unfinished > 0 {
        println!("dl: saving progress…");
    }
    app.aria.shutdown();
    if unfinished > 0 {
        println!("dl: {unfinished} unfinished — run dl again to resume.");
    }
    result
}

fn split_urls(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(String::from)
        .collect()
}

impl App {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut last_poll = Instant::now();
        loop {
            terminal.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(250))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        if self.on_key(k.code, k.modifiers) {
                            return Ok(());
                        }
                    }
                    Event::Paste(text) => match &mut self.mode {
                        Mode::Adding(buf) => {
                            buf.push(' ');
                            buf.push_str(&text);
                        }
                        _ => self.add_urls(&split_urls(&text)),
                    },
                    _ => {}
                }
            }
            if last_poll.elapsed() >= Duration::from_millis(500) {
                last_poll = Instant::now();
                if !self.aria.is_alive() {
                    bail!("aria2c stopped unexpectedly");
                }
                if let Err(e) = self.refresh() {
                    self.say(format!("aria2: {e}"));
                }
                self.run_retries();
            }
        }
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    fn set_limit(&mut self, bytes: u64) {
        match self.aria.set_limit(bytes) {
            Ok(()) => {
                self.limit = bytes;
                let _ = std::fs::write(&self.limit_file, bytes.to_string());
                self.say(if bytes == 0 {
                    "speed limit off".to_string()
                } else {
                    format!("speed limited to {}/s", human(bytes))
                });
            }
            Err(e) => self.say(format!("could not set limit: {e}")),
        }
    }

    fn selected(&self) -> Option<&Download> {
        self.table
            .selected()
            .and_then(|i| self.order.get(i))
            .and_then(|g| self.downloads.get(g))
    }

    fn unfinished(&self) -> usize {
        self.downloads
            .values()
            .filter(|d| match d.status.as_str() {
                "complete" | "removed" => false,
                "error" => d.error_code.and_then(fatal).is_none(),
                _ => true,
            })
            .count()
    }

    fn refresh(&mut self) -> Result<()> {
        let list = self.aria.list()?;
        let mut seen = HashSet::new();
        for d in list {
            seen.insert(d.gid.clone());
            if !self.order.contains(&d.gid) {
                self.order.push(d.gid.clone());
            }
            if let Some(u) = d.uris.first() {
                if d.status == "complete" {
                    self.retries.remove(u);
                } else if d.status == "error" && d.error_code.is_some_and(|c| fatal(c).is_none()) {
                    let r = self.retries.entry(u.clone()).or_insert(Retry {
                        attempts: 0,
                        at: None,
                    });
                    if r.at.is_none() {
                        r.at = Some(Instant::now() + backoff(r.attempts + 1));
                    }
                }
            }
            self.downloads.insert(d.gid.clone(), d);
        }
        self.downloads.retain(|g, _| seen.contains(g));
        self.order.retain(|g| seen.contains(g));
        let n = self.order.len();
        match self.table.selected() {
            Some(i) if n > 0 && i >= n => self.table.select(Some(n - 1)),
            None => self.table.select(Some(0)),
            _ => {}
        }
        Ok(())
    }

    /// Re-adds downloads that failed with a recoverable error once their back-off has passed.
    /// The partial file is kept, so aria2 resumes where it stopped.
    fn run_retries(&mut self) {
        let now = Instant::now();
        let due: Vec<Download> = self
            .downloads
            .values()
            .filter(|d| d.status == "error")
            .filter(|d| {
                d.uris
                    .first()
                    .and_then(|u| self.retries.get(u))
                    .and_then(|r| r.at)
                    .is_some_and(|at| at <= now)
            })
            .cloned()
            .collect();
        for d in due {
            self.restart(&d);
        }
    }

    fn restart(&mut self, d: &Download) {
        // Pin the file name so the retry finds the partial file even if the server stops
        // sending a Content-Disposition name.
        let out = (!d.name.is_empty() && d.total > 0).then_some(d.name.as_str());
        match self.aria.add(&d.uris, Some(&d.dir), out) {
            Ok(gid) => {
                let _ = self.aria.forget(&d.gid);
                if let Some(slot) = self.order.iter_mut().find(|g| **g == d.gid) {
                    *slot = gid; // keep the row where it was
                }
                if let Some(u) = d.uris.first() {
                    let r = self.retries.entry(u.clone()).or_insert(Retry {
                        attempts: 0,
                        at: None,
                    });
                    r.attempts += 1;
                    r.at = None;
                    let n = r.attempts;
                    self.say(format!("retry #{n}: {}", d.name));
                }
            }
            Err(e) => self.say(format!("could not retry {}: {e}", d.name)),
        }
    }

    fn add_urls(&mut self, urls: &[String]) {
        if urls.is_empty() {
            return;
        }
        let mut known: HashSet<String> = self
            .downloads
            .values()
            .filter(|d| d.status != "complete" && d.status != "removed")
            .flat_map(|d| d.uris.iter().cloned())
            .collect();
        let (mut added, mut skipped) = (0, 0);
        for u in urls {
            if !known.insert(u.clone()) {
                skipped += 1;
                continue;
            }
            match self.aria.add(std::slice::from_ref(u), None, None) {
                Ok(_) => added += 1,
                Err(e) => {
                    self.say(format!("could not add {u}: {e}"));
                    let _ = self.refresh();
                    return;
                }
            }
        }
        let mut msg = format!("added {added}");
        if skipped > 0 {
            msg += &format!(", {skipped} already queued");
        }
        self.say(msg);
        let _ = self.refresh();
    }

    /// Returns true when the app should quit.
    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
            return true;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Adding(mut buf) => {
                match edit_line(&mut buf, code, mods) {
                    Edit::Submit => self.add_urls(&split_urls(&buf)),
                    Edit::Cancel => {}
                    Edit::Continue => self.mode = Mode::Adding(buf),
                }
                false
            }
            Mode::Limit(mut buf) => {
                match edit_line(&mut buf, code, mods) {
                    Edit::Submit => match parse_speed(&buf) {
                        Some(l) => self.set_limit(l),
                        None => {
                            self.say(format!("can't read {buf:?} — try 5M, 500K or 0"));
                            self.mode = Mode::Limit(buf);
                        }
                    },
                    Edit::Cancel => {}
                    Edit::Continue => self.mode = Mode::Limit(buf),
                }
                false
            }
            Mode::ConfirmRemove(gid) => {
                if matches!(code, KeyCode::Char('y') | KeyCode::Enter) {
                    if let Err(e) = self.aria.remove(&gid) {
                        self.say(e.to_string());
                    } else {
                        self.say("removed (partial file left on disk)");
                    }
                    let _ = self.refresh();
                }
                false
            }
            Mode::Help => {
                // Any key closes help; q still quits so it never feels stuck.
                code == KeyCode::Char('q')
            }
            Mode::Normal => self.on_normal_key(code),
        }
    }

    fn on_normal_key(&mut self, code: KeyCode) -> bool {
        let n = self.order.len();
        let i = self.table.selected().unwrap_or(0);
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.table.select(Some((i + 1).min(n - 1)))
            }
            KeyCode::Up | KeyCode::Char('k') => self.table.select(Some(i.saturating_sub(1))),
            KeyCode::Home | KeyCode::Char('g') => self.table.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') if n > 0 => self.table.select(Some(n - 1)),
            KeyCode::Char('a') | KeyCode::Char('i') => self.mode = Mode::Adding(String::new()),
            KeyCode::Char('?') | KeyCode::Char('h') | KeyCode::F(1) => self.mode = Mode::Help,
            KeyCode::Char('l') => {
                let current = if self.limit == 0 {
                    String::new()
                } else {
                    short_speed(self.limit)
                };
                self.mode = Mode::Limit(current);
            }
            KeyCode::Char('p') | KeyCode::Char(' ') => {
                if let Some(d) = self.selected().cloned() {
                    let r = match d.status.as_str() {
                        "active" | "waiting" => self.aria.pause(&d.gid),
                        "paused" => self.aria.unpause(&d.gid),
                        _ => Ok(()),
                    };
                    if let Err(e) = r {
                        self.say(e.to_string());
                    }
                    let _ = self.refresh();
                }
            }
            KeyCode::Char('P') => {
                let all: Vec<Download> = self.downloads.values().cloned().collect();
                let running = all
                    .iter()
                    .any(|d| d.status == "active" || d.status == "waiting");
                for d in all {
                    let _ = match (running, d.status.as_str()) {
                        (true, "active" | "waiting") => self.aria.pause(&d.gid),
                        (false, "paused") => self.aria.unpause(&d.gid),
                        _ => Ok(()),
                    };
                }
                let _ = self.refresh();
            }
            KeyCode::Char('r') => {
                if let Some(d) = self.selected().cloned()
                    && d.status == "error"
                {
                    self.restart(&d);
                    let _ = self.refresh();
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(d) = self.selected().cloned() {
                    if matches!(d.status.as_str(), "complete" | "error" | "removed") {
                        let _ = self.aria.forget(&d.gid);
                        if let Some(u) = d.uris.first() {
                            self.retries.remove(u);
                        }
                        let _ = self.refresh();
                    } else {
                        self.mode = Mode::ConfirmRemove(d.gid);
                    }
                }
            }
            KeyCode::Char('c') => {
                let done: Vec<String> = self
                    .downloads
                    .values()
                    .filter(|d| d.status == "complete" || d.status == "removed")
                    .map(|d| d.gid.clone())
                    .collect();
                for g in done {
                    let _ = self.aria.forget(&g);
                }
                let _ = self.refresh();
            }
            _ => {}
        }
        false
    }

    fn draw(&mut self, f: &mut Frame) {
        let [header, body, input, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(if matches!(self.mode, Mode::Normal | Mode::Help) {
                0
            } else {
                3
            }),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let active = self
            .downloads
            .values()
            .filter(|d| d.status == "active")
            .count();
        let speed: u64 = self.downloads.values().map(|d| d.speed).sum();
        let done = self
            .downloads
            .values()
            .filter(|d| d.status == "complete")
            .count();
        f.render_widget(
            Line::from(vec![
                " dl ".bold().black().on_cyan(),
                format!(
                    "  {active} active · {done}/{} done · ",
                    self.downloads.len()
                )
                .into(),
                format!("{}/s", human(speed)).bold(),
                if self.limit > 0 {
                    format!(" (max {}/s)", human(self.limit)).yellow()
                } else {
                    "".into()
                },
                format!("  → {}", self.dir.display()).dark_gray(),
            ]),
            header,
        );

        let rows: Vec<Row> = self
            .order
            .iter()
            .filter_map(|g| self.downloads.get(g))
            .map(|d| self.row(d))
            .collect();
        let empty = rows.is_empty();
        let table = Table::new(
            rows,
            [
                Constraint::Length(9),
                Constraint::Fill(1),
                Constraint::Length(25),
                Constraint::Length(21),
                Constraint::Length(11),
                Constraint::Length(7),
            ],
        )
        .header(
            Row::new(["status", "file", "progress", "size", "speed", "eta"]).style(
                Style::new()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::DarkGray),
            ),
        )
        .row_highlight_style(
            Style::new()
                .bg(Color::Rgb(40, 44, 52))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌")
        .block(Block::bordered().border_style(Style::new().dark_gray()));
        f.render_stateful_widget(table, body, &mut self.table);
        if empty {
            f.render_widget(
                Paragraph::new("Nothing here yet — press a to add a URL, or paste one.")
                    .dark_gray(),
                body.inner(Margin::new(2, 2)),
            );
        }

        match &self.mode {
            Mode::Adding(buf) => {
                // Show the end of long input so the cursor stays visible.
                let width = input.width.saturating_sub(3) as usize;
                let chars: Vec<char> = buf.chars().collect();
                let shown: String = chars[chars.len().saturating_sub(width)..].iter().collect();
                f.render_widget(
                    Paragraph::new(format!("{shown}▏")).block(
                        Block::bordered()
                            .title(
                                " add URLs — several at once is fine · Enter adds · Esc cancels ",
                            )
                            .border_style(Style::new().cyan()),
                    ),
                    input,
                );
            }
            Mode::Limit(buf) => {
                f.render_widget(
                    Paragraph::new(format!("{buf}▏")).block(
                        Block::bordered()
                            .title(" max total speed — e.g. 5M, 500K · 0 or empty = no limit · Enter sets · Esc cancels ")
                            .border_style(Style::new().yellow()),
                    ),
                    input,
                );
            }
            Mode::ConfirmRemove(gid) => {
                let name = self.downloads.get(gid).map_or("", |d| d.name.as_str());
                f.render_widget(
                    Paragraph::new(format!("Stop and remove “{name}”?  y / n"))
                        .block(Block::bordered().border_style(Style::new().yellow())),
                    input,
                );
            }
            Mode::Help => {
                let w = 66.min(f.area().width);
                let h = (KEYS.len() as u16 + 4).min(f.area().height);
                let area = ratatui::layout::Rect {
                    x: f.area().x + (f.area().width - w) / 2,
                    y: f.area().y + (f.area().height - h) / 2,
                    width: w,
                    height: h,
                };
                let lines: Vec<Line> = KEYS
                    .iter()
                    .map(|(k, v)| {
                        Line::from(vec![format!(" {k:>15}  ").bold().cyan(), (*v).into()])
                    })
                    .collect();
                f.render_widget(ratatui::widgets::Clear, area);
                f.render_widget(
                    Paragraph::new(lines).block(
                        Block::bordered()
                            .title(" keys ")
                            .title_bottom(" any key closes ")
                            .padding(ratatui::widgets::Padding::vertical(1))
                            .border_style(Style::new().cyan()),
                    ),
                    area,
                );
            }
            Mode::Normal => {}
        }

        let msg = self
            .message
            .as_ref()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(5))
            .map(|(m, _)| m.clone());
        let line = match msg {
            Some(m) => Line::from(format!(" {m}").yellow()),
            None => Line::from(
                [
                    ("a", "add"),
                    ("p", "pause"),
                    ("l", "limit"),
                    ("?", "help"),
                    ("x", "remove"),
                    ("q", "quit"),
                ]
                .iter()
                .flat_map(|(k, v)| [format!(" {k} ").bold().cyan(), format!("{v} ").dark_gray()])
                .collect::<Vec<Span>>(),
            ),
        };
        f.render_widget(line, footer);
    }

    fn row<'a>(&self, d: &'a Download) -> Row<'a> {
        let (label, color) = match d.status.as_str() {
            "active" if d.speed == 0 => ("connect", Color::Yellow),
            "active" => ("↓ active", Color::Green),
            "waiting" => ("queued", Color::Gray),
            "paused" => ("paused", Color::Blue),
            "complete" => ("✓ done", Color::Cyan),
            "removed" => ("removed", Color::DarkGray),
            "error" => match d.error_code.and_then(fatal) {
                Some(_) => ("✗ failed", Color::Red),
                None => ("retrying", Color::Yellow),
            },
            _ => ("?", Color::Gray),
        };
        let frac = if d.total > 0 {
            d.done as f64 / d.total as f64
        } else {
            0.0
        };
        let name = if d.status == "error" {
            let why = match d.error_code.and_then(fatal) {
                Some(f) => f.to_string(),
                None => self.retry_note(d),
            };
            Line::from(vec![d.name.as_str().into(), format!("  {why}").dark_gray()])
        } else {
            Line::from(d.name.as_str())
        };
        let size = match d.total {
            0 => human(d.done),
            t => format!("{} / {}", human(d.done), human(t)),
        };
        let active = d.status == "active";
        let eta = if active && d.speed > 0 && d.total > d.done {
            duration((d.total - d.done) / d.speed)
        } else {
            String::new()
        };
        let speed = if active {
            format!("{}/s", human(d.speed))
        } else {
            String::new()
        };
        Row::new([
            Cell::from(label).style(Style::new().fg(color)),
            Cell::from(name),
            Cell::from(bar(frac, d.total > 0, 18, color)),
            Cell::from(size),
            Cell::from(speed),
            Cell::from(eta),
        ])
    }

    fn retry_note(&self, d: &Download) -> String {
        let secs = d
            .uris
            .first()
            .and_then(|u| self.retries.get(u))
            .and_then(|r| r.at)
            .map(|at| at.saturating_duration_since(Instant::now()).as_secs());
        match secs {
            Some(s) => format!("{} — retry in {s}s", d.error_message),
            None => d.error_message.clone(),
        }
    }
}

/// 5, 10, 20, 40, 80, 160, then 300 seconds.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(if attempt < 7 { 5 << (attempt - 1) } else { 300 })
}

fn bar(frac: f64, known: bool, width: usize, color: Color) -> Line<'static> {
    if !known {
        return Line::default();
    }
    let filled = ((frac * width as f64).round() as usize).min(width);
    Line::from(vec![
        Span::styled("━".repeat(filled), Style::new().fg(color)),
        Span::styled(
            "━".repeat(width - filled),
            Style::new().fg(Color::Rgb(60, 60, 60)),
        ),
        Span::raw(format!(" {:>3.0}%", frac * 100.0)),
    ])
}

/// A speed in the form the limit prompt accepts, e.g. "5M" or "1.5M".
fn short_speed(bytes: u64) -> String {
    for (unit, size) in [("G", 1u64 << 30), ("M", 1 << 20), ("K", 1 << 10)] {
        if bytes >= size {
            let v = bytes as f64 / size as f64;
            return format!(
                "{}{unit}",
                format!("{v:.2}")
                    .trim_end_matches('0')
                    .trim_end_matches('.')
            );
        }
    }
    bytes.to_string()
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn duration(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds() {
        assert_eq!(parse_speed("5M"), Some(5 << 20));
        assert_eq!(parse_speed("500k"), Some(500 << 10));
        assert_eq!(parse_speed("1.5 MiB/s"), Some(1572864));
        assert_eq!(parse_speed("2MB"), Some(2 << 20));
        assert_eq!(parse_speed("1g"), Some(1 << 30));
        assert_eq!(parse_speed("2048"), Some(2048));
        assert_eq!(parse_speed(""), Some(0));
        assert_eq!(parse_speed("off"), Some(0));
        assert_eq!(parse_speed("fast"), None);
        assert_eq!(parse_speed("-3M"), None);
        assert_eq!(short_speed(5 << 20), "5M");
        assert_eq!(short_speed(1572864), "1.5M");
        assert_eq!(parse_speed(&short_speed(1572864)), Some(1572864));
    }
}
