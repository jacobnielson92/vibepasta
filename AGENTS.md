# Project: Terminal Line-Highlighter & Navigation Wrapper

## 1. Project Overview
Build a lightweight, zero-lag pseudo-terminal (PTY) wrapper written in **Rust** (or **Go**) that runs natively on Linux. The application wraps the user's default shell (`$SHELL`, e.g., `bash` or `zsh`) and adds editor-style line highlighting and cursor navigation across terminal output via custom hotkeys.

## 2. Target Environments & Constraints
The compiled binary must run seamlessly across two distinct environments:
1. **ChromeOS Penguin Container (Crostini):** Standard Debian Linux environment (`x86_64` or `aarch64` depending on Chromebook CPU).
2. **Android Termux (`proot-distro` Debian 13 "Trixie"):** User-space `proot` environment on `aarch64` (ARM64).
   - **Critical `proot` Constraint:** `proot` intercepts syscalls via `ptrace`, adding overhead to heavy I/O and process spawning. Keep dependencies minimal, avoid bloated runtimes, and compile static or minimally linked single binaries.
   - **Terminal Compatibility:** Must work cleanly over standard ANSI/VT100 escape sequences compatible with ChromeOS Terminal (`hterm`) and Termux.

## 3. Core Architecture
Do not attempt to build this as a shell plugin (`bash`/`zsh` widgets cannot reliably highlight historical stdout). Implement a **PTY Proxy / Multiplexer** architecture:
1. **PTY Allocation:** Spawn the child shell inside a newly allocated PTY (`portable-pty` in Rust or `creack/pty` in Go) and propagate window resize signals (`SIGWINCH`).
2. **Raw Mode I/O Loop:** Put the host `stdin` into raw mode (`crossterm` / `term`) and run concurrent non-blocking streams bridging host `stdin` <-> PTY master <-> host `stdout`.
3. **Virtual Screen Buffer:** Parse incoming ANSI escape codes from the child shell using an in-memory terminal emulator (`vt100` crate in Rust) so the app maintains an accurate 2D grid of visible rows, cursor coordinates, and scrollback history.
4. **Mode Switching & Rendering:**
   - **Passthrough Mode (Default):** Forward keystrokes directly to the PTY and stream output directly to `stdout`.
   - **Highlight/Navigation Mode:** Triggered by custom hotkeys. Intercepts navigation keys without sending them to the underlying shell, tracks a virtual `highlight_row` index, and overlays reverse-video ANSI styling (`\x1b[7m` ... `\x1b[27m`) onto the target row(s).

## 4. Required Hotkeys & Behaviors
Implement configurable keybindings (defaulting to non-conflicting `Alt` or `Ctrl+Space` chords) for:
- **Toggle Highlight / Select Current Line:** Highlights the entire row where the cursor currently sits (or enters Highlight Mode).
- **Highlight Next Up (`Alt+Up` / `k` in Highlight Mode):** Moves the virtual cursor up one row and shifts the highlight bar to that line.
- **Highlight Next Down (`Alt+Down` / `j` in Highlight Mode):** Moves the virtual cursor down one row and shifts the highlight bar to that line.
- **Extend Selection Up/Down (`Alt+Shift+Up/Down`):** Expands the highlighted region across multiple contiguous lines.
- **Copy Highlighted Line(s) (`Enter` or `y` in Highlight Mode):** Copies the stripped plain text of the highlighted line(s) to the system clipboard using **OSC 52** escape sequences (`\x1b]52;c;<base64>\x07`) so clipboard sync works natively over both ChromeOS Terminal and Termux without X11/Wayland dependencies.
- **Exit Highlight Mode (`Esc` or `q`):** Clears the highlight overlay, restores the real cursor position, and returns to Passthrough Mode.

## 5. Recommended Tech Stack (Rust Preferred)
- **Language:** Rust (2021 edition)
- **PTY Management:** `portable-pty`
- **Terminal Raw Mode & Events:** `crossterm`
- **VT100 Grid & Escape Parser:** `vt100`
- **Clipboard Encoding:** `base64` (for OSC 52 clipboard output)
- **Signal Handling:** `signal-hook` (for `SIGWINCH` terminal resize forwarding)

## 6. Build & Cross-Compilation Targets
Ensure the project compiles cleanly into standalone binaries for both target platforms:
- **ARM64 (Termux `proot` Debian 13 & ARM Chromebooks):** `aarch64-unknown-linux-gnu` (or `aarch64-unknown-linux-musl` for zero-glibc-mismatch portability)
- **x86_64 (Intel/AMD Chromebooks):** `x86_64-unknown-linux-gnu`

## 7. Implementation Milestones
1. **Milestone 1 (PTY Passthrough):** Spawn `$SHELL` in a PTY, forward raw keystrokes and `SIGWINCH` resizes, and cleanly restore terminal state on exit (including panics).
2. **Milestone 2 (VT100 State Tracking):** Pipe PTY output through the `vt100` parser while rendering to `stdout`, verifying zero visual corruption with tools like `ls --color`, `htop`, or `vim`.
3. **Milestone 3 (Highlight Overlay Engine):** Intercept the trigger hotkey, pause shell input, render the reverse-video bar on the current row, and support moving the highlight up/down cleanly.
4. **Milestone 4 (OSC 52 Yank & Polish):** Add plain-text extraction from the `vt100` grid, OSC 52 clipboard copy on `Enter`/`y`, and a minimal TOML/JSON config file for custom keybindings.

## 8. Coding Rules for the Agent
- **Panic Safety:** Always implement a `Drop` guard that disables terminal raw mode and shows the cursor (`\x1b[?25h`) before exiting, even on runtime errors, so the user is never left with a broken terminal.
- **Zero External GUI Dependencies:** Do not rely on `xclip`, `xsel`, or `wl-copy`—use **OSC 52** for clipboard operations so it works inside headless `proot` and Crostini out of the box.
- **Low Latency:** Avoid unnecessary allocations inside the main PTY read/write loop.

