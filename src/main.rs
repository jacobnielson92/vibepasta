use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal::{self, disable_raw_mode, enable_raw_mode},
};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use signal_hook::{consts::SIGWINCH, iterator::Signals};
use std::{
    env, fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

/// Ensures raw mode is always disabled when the program exits or panics.
struct RawModeGuard;

impl RawModeGuard {
    fn new() -> Result<Self> {
        enable_raw_mode().context("Failed to enable terminal raw mode")?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        // Ensure cursor is visible on exit
        print!("\x1b[?25h");
        let _ = std::io::stdout().flush();
    }
}

// ---------------------------------------------------------------------------
// Key bindings / config
// ---------------------------------------------------------------------------

/// A single key chord, e.g. Alt+Up or Ctrl+Space.
#[derive(Clone, Debug)]
struct Binding {
    ctrl: bool,
    alt: bool,
    shift: bool,
    code: KeyCode,
}

impl Binding {
    fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim().to_ascii_lowercase();
        if spec.is_empty() {
            return None;
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
        let (key_part, mods) = parts.split_last()?;
        for m in mods {
            match *m {
                "ctrl" | "control" => ctrl = true,
                "alt" => alt = true,
                "shift" => shift = true,
                _ => return None,
            }
        }
        let code = match *key_part {
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "enter" | "return" => KeyCode::Enter,
            "esc" | "escape" => KeyCode::Esc,
            "tab" => KeyCode::Tab,
            "backspace" => KeyCode::Backspace,
            "delete" | "del" => KeyCode::Delete,
            "pageup" | "page_up" => KeyCode::PageUp,
            "pagedown" | "page_down" => KeyCode::PageDown,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "space" => KeyCode::Char(' '),
            other => {
                let mut chars = other.chars();
                let c = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                KeyCode::Char(c)
            }
        };
        Some(Self {
            ctrl,
            alt,
            shift,
            code,
        })
    }

    fn matches(&self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl != self.ctrl || alt != self.alt || shift != self.shift {
            return false;
        }
        match self.code {
            // Ctrl+Space is often reported as NUL by terminals.
            KeyCode::Char(' ') if self.ctrl => matches!(
                key.code,
                KeyCode::Char(' ') | KeyCode::Char('\0') | KeyCode::Null
            ),
            code => key.code == code,
        }
    }
}

#[derive(Clone, Debug)]
struct Config {
    toggle: Vec<Binding>,
    up: Vec<Binding>,
    down: Vec<Binding>,
    extend_up: Vec<Binding>,
    extend_down: Vec<Binding>,
    page_up: Vec<Binding>,
    page_down: Vec<Binding>,
    half_up: Vec<Binding>,
    half_down: Vec<Binding>,
    copy: Vec<Binding>,
    exit: Vec<Binding>,
}

const DEFAULT_CONFIG: &str = "\
# line-highlighter key bindings (TOML). Separate several keys with commas.
# Keys: ctrl, alt, shift + up/down/left/right/pageup/pagedown/enter/esc/space/tab or one character.
toggle = \"ctrl+space\"
up = \"alt+up, k\"
down = \"alt+down, j\"
extend_up = \"alt+shift+up\"
extend_down = \"alt+shift+down\"
page_up = \"pageup\"
page_down = \"pagedown\"
half_up = \"ctrl+u\"
half_down = \"ctrl+d\"
copy = \"enter, y\"
exit = \"esc, q\"
";

fn parse_bindings(value: &str) -> Vec<Binding> {
    value.split(',').filter_map(Binding::parse).collect()
}

fn config_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("line-highlighter").join("config.toml"))
}

fn load_config() -> Config {
    let mut cfg = Config {
        toggle: parse_bindings("ctrl+space"),
        up: parse_bindings("alt+up, k"),
        down: parse_bindings("alt+down, j"),
        extend_up: parse_bindings("alt+shift+up"),
        extend_down: parse_bindings("alt+shift+down"),
        page_up: parse_bindings("pageup"),
        page_down: parse_bindings("pagedown"),
        half_up: parse_bindings("ctrl+u"),
        half_down: parse_bindings("ctrl+d"),
        copy: parse_bindings("enter, y"),
        exit: parse_bindings("esc, q"),
    };

    let Some(path) = config_path() else {
        return cfg;
    };
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, DEFAULT_CONFIG);
        return cfg;
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return cfg;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        let bindings = parse_bindings(value);
        match key {
            "toggle" => cfg.toggle = bindings,
            "up" => cfg.up = bindings,
            "down" => cfg.down = bindings,
            "extend_up" => cfg.extend_up = bindings,
            "extend_down" => cfg.extend_down = bindings,
            "page_up" => cfg.page_up = bindings,
            "page_down" => cfg.page_down = bindings,
            "half_up" => cfg.half_up = bindings,
            "half_down" => cfg.half_down = bindings,
            "copy" => cfg.copy = bindings,
            "exit" => cfg.exit = bindings,
            _ => {}
        }
    }
    cfg
}

fn matches_any(bindings: &[Binding], key: &KeyEvent) -> bool {
    bindings.iter().any(|b| b.matches(key))
}

// ---------------------------------------------------------------------------
// Highlight state & overlay rendering
// ---------------------------------------------------------------------------

/// Selection state. Line coordinates are measured from the live bottom line
/// (`0` = bottom live row), and increase upward. Scrolling the viewport does
/// not change a line's coordinate, so selections stay anchored to the text.
struct Highlight {
    active: bool,
    anchor: isize,
    focus: isize,
    scroll_offset: usize,
}

impl Highlight {
    fn inactive() -> Self {
        Self {
            active: false,
            anchor: 0,
            focus: 0,
            scroll_offset: 0,
        }
    }

    fn range(&self) -> (isize, isize) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }
}

type SharedStdout = Arc<Mutex<std::io::Stdout>>;
type SharedParser = Arc<Mutex<vt100::Parser>>;

/// State shared with the PTY output thread so it can pause streaming while the
/// highlight overlay is visible (including scrolled history).
struct OutputGate {
    paused: bool,
    pending: Vec<u8>,
}

/// Coordinate of visible row `row` for a given scrollback offset.
fn coord_for_row(rows: u16, scroll_offset: usize, row: u16) -> isize {
    rows as isize - 1 + scroll_offset as isize - row as isize
}

/// Visible row for a line coordinate, if that line is currently on screen.
fn row_for_coord(rows: u16, scroll_offset: usize, coord: isize) -> Option<u16> {
    let r = rows as isize - 1 + scroll_offset as isize - coord;
    if r >= 0 && r < rows as isize {
        Some(r as u16)
    } else {
        None
    }
}

/// Number of lines currently available in the scrollback history.
fn scrollback_len(parser: &mut vt100::Parser) -> usize {
    let saved = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(usize::MAX);
    let len = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(saved);
    len
}

/// Set the parser scrollback offset and return the clamped value.
fn sync_scroll(parser: &mut vt100::Parser, offset: usize) -> usize {
    parser.screen_mut().set_scrollback(offset);
    parser.screen().scrollback()
}

/// Lines moved by PageUp/PageDown: one screen minus one line.
fn page_step(parser: &SharedParser) -> isize {
    let (rows, _) = parser.lock().unwrap().screen().size();
    rows.saturating_sub(1).max(1) as isize
}

/// Lines moved by Ctrl+U/Ctrl+D: half a screen.
fn half_page_step(parser: &SharedParser) -> isize {
    let (rows, _) = parser.lock().unwrap().screen().size();
    (rows / 2).max(1) as isize
}

/// Move the highlight cursor by `delta` lines (positive = up/older).
fn move_focus(parser: &SharedParser, highlight: &mut Highlight, delta: isize, extend: bool) {
    let mut parser = parser.lock().unwrap();
    let (rows, _) = parser.screen().size();
    if rows == 0 {
        return;
    }
    let rows_i = rows as isize;
    let max_scroll = scrollback_len(&mut parser);
    let max_coord = max_scroll as isize + rows_i - 1;
    let target = (highlight.focus + delta).clamp(0, max_coord);
    highlight.focus = target;
    if !extend {
        highlight.anchor = target;
    }

    let s = highlight.scroll_offset as isize;
    let desired = if target > s + rows_i - 1 {
        (target - (rows_i - 1)).max(0) as usize
    } else if target < s {
        target.max(0) as usize
    } else {
        highlight.scroll_offset
    };
    let desired = desired.min(max_scroll);
    highlight.scroll_offset = sync_scroll(&mut parser, desired);
}

/// Repaint the full viewport for the current scrollback offset, with the
/// reverse-video selection overlay, status marker, and cursor position.
fn render(
    stdout: &SharedStdout,
    parser: &SharedParser,
    highlight: Option<&Highlight>,
) -> std::io::Result<()> {
    let mut out = stdout.lock().unwrap();
    let mut parser = parser.lock().unwrap();
    let offset = match highlight {
        Some(h) => sync_scroll(&mut parser, h.scroll_offset),
        None => sync_scroll(&mut parser, 0),
    };
    let screen = parser.screen();
    let (rows, cols) = screen.size();
    if rows == 0 || cols == 0 {
        return Ok(());
    }

    let formatted: Vec<Vec<u8>> = screen.rows_formatted(0, cols).collect();
    let texts: Vec<String> = screen.rows(0, cols).collect();
    let mut buf: Vec<u8> = Vec::with_capacity(rows as usize * (cols as usize + 16));

    for r in 0..rows {
        buf.extend_from_slice(format!("\x1b[{};1H\x1b[0m\x1b[2K", r + 1).as_bytes());
        let selected = match highlight {
            Some(h) => {
                let (lo, hi) = h.range();
                let c = coord_for_row(rows, offset, r);
                c >= lo && c <= hi
            }
            None => false,
        };
        if selected {
            // Reverse-video bar over plain text of the selected row.
            buf.extend_from_slice(b"\x1b[0m\x1b[7m");
            let text = texts.get(r as usize).map(String::as_str).unwrap_or("");
            let trimmed = text.trim_end();
            buf.extend_from_slice(trimmed.as_bytes());
            let mut width = trimmed.chars().count() as u16;
            while width < cols {
                buf.push(b' ');
                width += 1;
            }
            buf.extend_from_slice(b"\x1b[0m");
        } else if let Some(row) = formatted.get(r as usize) {
            // Preserve the original row with its colors.
            buf.extend_from_slice(row);
        }
    }

    if let Some(h) = highlight {
        if offset > 0 {
            let label = format!("[SCROLL -{}]", offset);
            let width = label.chars().count() as u16;
            if width <= cols {
                buf.extend_from_slice(
                    format!("\x1b[1;{}H\x1b[0m\x1b[7m{}\x1b[0m", cols - width + 1, label)
                        .as_bytes(),
                );
            }
        }
        if offset == 0 {
            let (cr, cc) = screen.cursor_position();
            buf.extend_from_slice(format!("\x1b[{};{}H", cr + 1, cc + 1).as_bytes());
        } else if let Some(r) = row_for_coord(rows, offset, h.focus) {
            buf.extend_from_slice(format!("\x1b[{};1H", r + 1).as_bytes());
        }
    } else {
        let (cr, cc) = screen.cursor_position();
        buf.extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", cr + 1, cc + 1).as_bytes());
    }

    out.write_all(&buf)?;
    out.flush()
}

/// Extract plain text of the selected line coordinates, in screen order
/// (top/oldest first). Works across live rows and scrollback history.
fn extract_selection(parser: &SharedParser, lo: isize, hi: isize) -> String {
    let mut parser = parser.lock().unwrap();
    let (rows, cols) = parser.screen().size();
    if rows == 0 || cols == 0 {
        return String::new();
    }
    let rows_i = rows as isize;
    let max_scroll = scrollback_len(&mut parser);
    let max_coord = max_scroll as isize + rows_i - 1;
    let lo = lo.clamp(0, max_coord);
    let hi = hi.clamp(0, max_coord);
    if lo > hi {
        return String::new();
    }
    let saved = parser.screen().scrollback();
    let mut lines = Vec::new();
    for coord in (lo..=hi).rev() {
        let (offset, row): (usize, u16) = if coord < rows_i {
            (0, (rows_i - 1 - coord) as u16)
        } else {
            ((coord - (rows_i - 1)) as usize, 0)
        };
        parser.screen_mut().set_scrollback(offset);
        let line = parser
            .screen()
            .rows(0, cols)
            .nth(row as usize)
            .unwrap_or_default();
        lines.push(line.trim_end().to_string());
    }
    parser.screen_mut().set_scrollback(saved);
    lines.join("\n")
}

/// Write the selected lines as plain text to the clipboard with OSC 52.
fn copy_selection(
    stdout: &SharedStdout,
    parser: &SharedParser,
    lo: isize,
    hi: isize,
) -> std::io::Result<usize> {
    let text = extract_selection(parser, lo, hi);
    let encoded = STANDARD.encode(text.as_bytes());
    let mut out = stdout.lock().unwrap();
    write!(out, "\x1b]52;c;{}\x07", encoded)?;
    out.flush()?;
    Ok(text.len())
}

/// Resume PTY output streaming and flush any bytes buffered while paused.
fn resume_output(gate: &Arc<Mutex<OutputGate>>, parser: &SharedParser, stdout: &SharedStdout) {
    let pending = {
        let mut gate = gate.lock().unwrap();
        gate.paused = false;
        std::mem::take(&mut gate.pending)
    };
    if pending.is_empty() {
        return;
    }
    if let Ok(mut parser) = parser.lock() {
        parser.process(&pending);
    }
    let mut out = stdout.lock().unwrap();
    let _ = out.write_all(&pending);
    let _ = out.flush();
}

// ---------------------------------------------------------------------------
// PTY helpers
// ---------------------------------------------------------------------------

fn current_pty_size() -> PtySize {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    // Some environments (e.g. proot without a real tty) report 0x0.
    let cols = if cols < 2 { 80 } else { cols };
    let rows = if rows < 1 { 24 } else { rows };
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn main() -> Result<()> {
    let config = load_config();

    // 1. Initialize PTY system with current terminal dimensions
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(current_pty_size())
        .context("Failed to open PTY")?;

    // 2. Spawn user's default shell ($SHELL or fallback to /bin/bash)
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    let mut cmd = CommandBuilder::new(&shell);
    if let Ok(cwd) = env::current_dir() {
        cmd.cwd(cwd);
    }

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .with_context(|| format!("Failed to spawn shell: {}", shell))?;

    // Drop slave handle in parent so EOF triggers properly when shell exits
    drop(pair.slave);

    // 3. Enable raw mode with panic-safe cleanup
    let _raw_guard = RawModeGuard::new()?;

    let running = Arc::new(AtomicBool::new(true));
    let stdout: SharedStdout = Arc::new(Mutex::new(std::io::stdout()));

    // 4. Clone PTY reader/writer before moving the master into the resize thread
    let mut pty_reader = pair.master.try_clone_reader()?;
    let mut pty_writer = pair.master.take_writer()?;
    let master_resize = pair.master;

    // Virtual screen buffer for VT100 state tracking (Milestone 2)
    const SCROLLBACK_LEN: usize = 2000;
    let size = current_pty_size();
    let parser: SharedParser = Arc::new(Mutex::new(vt100::Parser::new(
        size.rows,
        size.cols,
        SCROLLBACK_LEN,
    )));
    let gate = Arc::new(Mutex::new(OutputGate {
        paused: false,
        pending: Vec::new(),
    }));

    // 5. Thread: Forward SIGWINCH resize events to the PTY master and parser
    let running_resize = Arc::clone(&running);
    let parser_resize = Arc::clone(&parser);
    let mut signals = Signals::new([SIGWINCH])?;
    thread::spawn(move || {
        for _ in signals.forever() {
            if !running_resize.load(Ordering::Relaxed) {
                break;
            }
            let size = current_pty_size();
            let _ = master_resize.resize(size);
            if let Ok(mut parser) = parser_resize.lock() {
                parser.screen_mut().set_size(size.rows, size.cols);
            }
        }
    });

    // 6. Thread: Stream PTY output -> VT100 parser -> Host stdout
    let running_out = Arc::clone(&running);
    let parser_out = Arc::clone(&parser);
    let stdout_out = Arc::clone(&stdout);
    let gate_out = Arc::clone(&gate);
    let out_handle = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while running_out.load(Ordering::Relaxed) {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    {
                        let mut gate = gate_out.lock().unwrap();
                        if gate.paused {
                            gate.pending.extend_from_slice(&buf[..n]);
                            continue;
                        }
                    }
                    if let Ok(mut parser) = parser_out.lock() {
                        parser.process(&buf[..n]);
                    }
                    let mut out = stdout_out.lock().unwrap();
                    if out.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = out.flush();
                }
            }
        }
        running_out.store(false, Ordering::Relaxed);
    });

    // 7. Main Loop: Read host keystrokes -> Intercept hotkeys or forward to PTY
    let mut highlight = Highlight::inactive();

    while running.load(Ordering::Relaxed) {
        if event::poll(Duration::from_millis(20))? {
            if let Event::Key(key_event) = event::read()? {
                if key_event.kind == KeyEventKind::Release {
                    // Ignore key release events.
                } else if highlight.active {
                    if matches_any(&config.exit, &key_event)
                        || matches_any(&config.toggle, &key_event)
                    {
                        highlight.active = false;
                        highlight.scroll_offset = 0;
                        resume_output(&gate, &parser, &stdout);
                        let _ = render(&stdout, &parser, None);
                    } else if matches_any(&config.copy, &key_event) {
                        let (lo, hi) = highlight.range();
                        let _ = copy_selection(&stdout, &parser, lo, hi);
                        highlight.active = false;
                        highlight.scroll_offset = 0;
                        resume_output(&gate, &parser, &stdout);
                        let _ = render(&stdout, &parser, None);
                    } else if matches_any(&config.up, &key_event) {
                        move_focus(&parser, &mut highlight, 1, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.down, &key_event) {
                        move_focus(&parser, &mut highlight, -1, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.extend_up, &key_event) {
                        move_focus(&parser, &mut highlight, 1, true);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.extend_down, &key_event) {
                        move_focus(&parser, &mut highlight, -1, true);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.page_up, &key_event) {
                        let step = page_step(&parser);
                        move_focus(&parser, &mut highlight, step, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.page_down, &key_event) {
                        let step = page_step(&parser);
                        move_focus(&parser, &mut highlight, -step, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.half_up, &key_event) {
                        let step = half_page_step(&parser);
                        move_focus(&parser, &mut highlight, step, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    } else if matches_any(&config.half_down, &key_event) {
                        let step = half_page_step(&parser);
                        move_focus(&parser, &mut highlight, -step, false);
                        let _ = render(&stdout, &parser, Some(&highlight));
                    }
                    // All other keys are swallowed while highlight mode is on.
                } else if matches_any(&config.toggle, &key_event) {
                    let coord = {
                        let parser = parser.lock().unwrap();
                        let (rows, _) = parser.screen().size();
                        if rows == 0 {
                            0
                        } else {
                            let cursor_row = parser.screen().cursor_position().0.min(rows - 1);
                            rows as isize - 1 - cursor_row as isize
                        }
                    };
                    gate.lock().unwrap().paused = true;
                    highlight.active = true;
                    highlight.anchor = coord;
                    highlight.focus = coord;
                    highlight.scroll_offset = 0;
                    let _ = render(&stdout, &parser, Some(&highlight));
                } else if let Some(bytes) = encode_key_event(key_event) {
                    if pty_writer.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = pty_writer.flush();
                }
            }
        }

        // Check if child shell has exited
        if let Ok(Some(_)) = child.try_wait() {
            running.store(false, Ordering::Relaxed);
            break;
        }
    }

    let _ = out_handle.join();
    // Clear any active highlight overlay and restore the live screen.
    if highlight.active {
        resume_output(&gate, &parser, &stdout);
        let _ = render(&stdout, &parser, None);
    }
    Ok(())
}

/// Translates basic crossterm KeyEvents into standard VT100 byte sequences.
fn encode_key_event(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let mut bytes = match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                let byte = (c.to_ascii_lowercase() as u8)
                    .wrapping_sub(b'a')
                    .wrapping_add(1);
                vec![byte]
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        _ => return None,
    };

    if alt && !bytes.is_empty() {
        bytes.insert(0, 0x1b);
    }

    Some(bytes)
}
