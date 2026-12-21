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
    copy: Vec<Binding>,
    exit: Vec<Binding>,
}

const DEFAULT_CONFIG: &str = "\
# line-highlighter key bindings (TOML). Separate several keys with commas.
# Keys: ctrl, alt, shift + up/down/left/right/enter/esc/space/tab or one character.
toggle = \"ctrl+space\"
up = \"alt+up, k\"
down = \"alt+down, j\"
extend_up = \"alt+shift+up\"
extend_down = \"alt+shift+down\"
copy = \"enter, y\"
exit = \"esc, q\"
";

fn parse_bindings(value: &str) -> Vec<Binding> {
    value
        .split(',')
        .filter_map(Binding::parse)
        .collect()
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

struct Highlight {
    active: bool,
    anchor: u16,
    focus: u16,
}

impl Highlight {
    fn inactive() -> Self {
        Self {
            active: false,
            anchor: 0,
            focus: 0,
        }
    }

    fn range(&self) -> (u16, u16) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }
}

type SharedStdout = Arc<Mutex<std::io::Stdout>>;
type SharedParser = Arc<Mutex<vt100::Parser>>;

/// Redraw changed rows on the host terminal. `old` is the previous selection
/// range, `new` is the current selection range. Rows that leave the selection
/// are restored with their original colors; selected rows get reverse video.
fn render_overlay(
    stdout: &SharedStdout,
    parser: &SharedParser,
    old: Option<(u16, u16)>,
    new: Option<(u16, u16)>,
) -> std::io::Result<()> {
    let mut out = stdout.lock().unwrap();
    let parser = parser.lock().unwrap();
    let screen = parser.screen();
    let (rows, cols) = screen.size();
    if rows == 0 || cols == 0 {
        return Ok(());
    }

    let in_range = |range: Option<(u16, u16)>, r: u16| match range {
        Some((a, b)) => r >= a && r <= b,
        None => false,
    };

    let mut formatted: Vec<Vec<u8>> = screen.rows_formatted(0, cols).collect();
    let texts: Vec<String> = screen.rows(0, cols).collect();

    let mut buf: Vec<u8> = Vec::with_capacity(256);
    for r in 0..rows {
        let old_has = in_range(old, r);
        let new_has = in_range(new, r);
        if !old_has && !new_has {
            continue;
        }
        buf.extend_from_slice(format!("\x1b[{};1H", r + 1).as_bytes());
        if new_has {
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
        } else {
            // Restore the original row with its colors.
            if let Some(row) = formatted.get_mut(r as usize) {
                buf.extend_from_slice(row);
            }
        }
    }

    // Restore the real cursor position.
    let (cr, cc) = screen.cursor_position();
    buf.extend_from_slice(format!("\x1b[{};{}H", cr + 1, cc + 1).as_bytes());
    out.write_all(&buf)?;
    out.flush()
}

/// Write the selected rows as plain text to the clipboard with OSC 52.
fn copy_selection(
    stdout: &SharedStdout,
    parser: &SharedParser,
    top: u16,
    bottom: u16,
) -> std::io::Result<usize> {
    let text = {
        let parser = parser.lock().unwrap();
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        if rows == 0 || cols == 0 {
            return Ok(0);
        }
        let top = top.min(rows - 1);
        let bottom = bottom.min(rows - 1);
        let mut lines: Vec<String> = Vec::new();
        for row in screen.rows(0, cols).skip(top as usize).take((bottom - top + 1) as usize) {
            lines.push(row.trim_end().to_string());
        }
        lines.join("\n")
    };
    let encoded = STANDARD.encode(text.as_bytes());
    let mut out = stdout.lock().unwrap();
    write!(out, "\x1b]52;c;{}\x07", encoded)?;
    out.flush()?;
    Ok(text.len())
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
    let size = current_pty_size();
    let parser: SharedParser = Arc::new(Mutex::new(vt100::Parser::new(
        size.rows,
        size.cols,
        1000,
    )));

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
                parser.set_size(size.rows, size.cols);
            }
        }
    });

    // 6. Thread: Stream PTY output -> VT100 parser -> Host stdout
    let running_out = Arc::clone(&running);
    let parser_out = Arc::clone(&parser);
    let stdout_out = Arc::clone(&stdout);
    let out_handle = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while running_out.load(Ordering::Relaxed) {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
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
                        let old = Some(highlight.range());
                        highlight.active = false;
                        let _ = render_overlay(&stdout, &parser, old, None);
                    } else if matches_any(&config.copy, &key_event) {
                        let (top, bottom) = highlight.range();
                        let _ = copy_selection(&stdout, &parser, top, bottom);
                    } else if matches_any(&config.up, &key_event) {
                        let (rows, _) = parser.lock().unwrap().screen().size();
                        if rows > 0 {
                            let old = highlight.range();
                            let row = highlight.focus.saturating_sub(1).min(rows - 1);
                            highlight.anchor = row;
                            highlight.focus = row;
                            let new = highlight.range();
                            let _ = render_overlay(&stdout, &parser, Some(old), Some(new));
                        }
                    } else if matches_any(&config.down, &key_event) {
                        let (rows, _) = parser.lock().unwrap().screen().size();
                        if rows > 0 {
                            let old = highlight.range();
                            let row = (highlight.focus + 1).min(rows - 1);
                            highlight.anchor = row;
                            highlight.focus = row;
                            let new = highlight.range();
                            let _ = render_overlay(&stdout, &parser, Some(old), Some(new));
                        }
                    } else if matches_any(&config.extend_up, &key_event) {
                        let (rows, _) = parser.lock().unwrap().screen().size();
                        if rows > 0 {
                            let old = highlight.range();
                            highlight.focus = highlight.focus.saturating_sub(1).min(rows - 1);
                            let new = highlight.range();
                            let _ = render_overlay(&stdout, &parser, Some(old), Some(new));
                        }
                    } else if matches_any(&config.extend_down, &key_event) {
                        let (rows, _) = parser.lock().unwrap().screen().size();
                        if rows > 0 {
                            let old = highlight.range();
                            highlight.focus = (highlight.focus + 1).min(rows - 1);
                            let new = highlight.range();
                            let _ = render_overlay(&stdout, &parser, Some(old), Some(new));
                        }
                    }
                    // All other keys are swallowed while highlight mode is on.
                } else {
                    if matches_any(&config.toggle, &key_event) {
                        let row = {
                            let parser = parser.lock().unwrap();
                            let (rows, _) = parser.screen().size();
                            if rows == 0 {
                                0
                            } else {
                                parser.screen().cursor_position().0.min(rows - 1)
                            }
                        };
                        highlight.active = true;
                        highlight.anchor = row;
                        highlight.focus = row;
                        let range = highlight.range();
                        let _ = render_overlay(&stdout, &parser, None, Some(range));
                    } else if let Some(bytes) = encode_key_event(key_event) {
                        if pty_writer.write_all(&bytes).is_err() {
                            break;
                        }
                        let _ = pty_writer.flush();
                    }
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
    // Clear any active highlight overlay before leaving.
    if highlight.active {
        let old = Some(highlight.range());
        let _ = render_overlay(&stdout, &parser, old, None);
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
                let byte = (c.to_ascii_lowercase() as u8).wrapping_sub(b'a').wrapping_add(1);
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
        _ => return None,
    };

    if alt && !bytes.is_empty() {
        bytes.insert(0, 0x1b);
    }

    Some(bytes)
}
