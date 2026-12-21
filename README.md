3line-highlighter (vibepasta)
li
A lightweight, zero-lag pseudo-terminal (PTY) wrapper written in Rust that adds editor-style line highlighting, cursor navigation, and clipboard yanking across any terminal output. Built specifically to run natively on ChromeOS Penguin (Crostini) and Android Termux (proot-distro Debian 13) without X11 or Wayland dependencies.

Features

• Universal Line Highlighting: Works over any shell (bash, zsh) or CLI tool output using an in-memory vt100 screen buffer.
• Multi-Line Selection: Move up and down across terminal rows and extend selections across contiguous lines.
• Scrollback Navigation: Keep the highlight anchored to the text while scrolling through up to 2000 lines of history above the viewport. A `[SCROLL -N]` marker shows the current offset.
• Zero-Dependency Clipboard Sync: Copies selected lines directly to your host device clipboard using OSC 52 escape sequences (\x1b]52;c;<base64>\x07), working seamlessly across ChromeOS Terminal (hterm) and Termux.
• Panic-Safe Terminal Restoration: Automatically restores raw mode and cursor visibility on exit or error.

Installation


1. ChromeOS Penguin (Debian Container)

Ensure build tools and Rust are installed, then build and install the release binary:
bash
sudo apt update && sudo apt install -y build-essential curl pkg-config
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

git clone https://github.com/jacobnielson92/vibepasta.git ~/vibepasta
cd ~/vibepasta
cargo build --release
sudo cp target/release/line-highlighter /usr/local/bin/
Use code with caution.

2. Android Termux (proot-distro Debian 13)

Inside your Debian proot environment, isolate the Linux Rust toolchain from Termux's Android environment variables before building:
bash
apt update && apt install -y build-essential curl pkg-config

export RUSTUP_HOME=/root/.rustup
export CARGO_HOME=/root/.cargo
export PATH="/root/.cargo/bin:$PATH"

curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --default-host aarch64-unknown-linux-gnu

cd ~/vibepasta
cargo build --release
cp target/release/line-highlighter /usr/local/bin/
Use code with caution.
(Optional) Add the three export lines above to /root/.bashrc so future Rust builds inside proot always use the Linux GNU toolchain.

Usage


Manual Launch

Run the wrapper from any terminal session:
bash
line-highlighter
Use code with caution.

Auto-Launch on Terminal Startup (Optional)

To automatically wrap every interactive shell session without nesting inside itself, add the following block to the bottom of your ~/.bashrc:
bash
if [[ -z "$LINE_HIGHLIGHTER_ACTIVE" && $- == *i* ]]; then
    export LINE_HIGHLIGHTER_ACTIVE=1
    exec line-highlighter
fi
Use code with caution.

Default Hotkeys


Entering & Navigating Highlight Mode


Hotkey	Action
Alt + Up
	Enter Highlight Mode (selects current cursor row) / Move highlight up one row
Alt + Down
	Move highlight down one row
k (in Highlight Mode)
	Move highlight up one row (scrolls into history at the top row)
j (in Highlight Mode)
	Move highlight down one row (scrolls back toward live output at the bottom)
PageUp (in Highlight Mode)
	Jump up one full page through scrollback history
PageDown (in Highlight Mode)
	Jump down one full page toward live output
Ctrl + U (in Highlight Mode)
	Jump up half a page through scrollback history
Ctrl + D (in Highlight Mode)
	Jump down half a page toward live output


Multi-Line Selection


Hotkey	Action
Alt + Shift + Up
	Extend highlighted selection upward by one row
Alt + Shift + Down
	Extend highlighted selection downward by one row


Copying & Exiting


Hotkey	Action
Enter or y (in Highlight Mode)
	Copy plain text of highlighted row(s) to clipboard via OSC 52 and exit Highlight Mode
Esc or q (in Highlight Mode)
	Clear highlight overlay, reset scrollback to the live screen, and return to normal shell Passthrough Mode


Troubleshooting

• OSC 52 Paste Not Working: Ensure clipboard write permissions are enabled in your terminal emulator settings (in ChromeOS Terminal, press Ctrl+Shift+P and verify clipboard permissions are allowed).
• Copy Includes Scrollback Lines: Selections stay anchored to line coordinates while the viewport scrolls, so `Enter` or `y` copies the exact plain text of all selected lines, including lines above the live viewport.
• Linker Error (cannot find -llog or -lunwind): This happens in Termux proot when cargo inherits Termux's Android toolchain. Ensure RUSTUP_HOME, CARGO_HOME, and PATH point to /root/.rustup and /root/.cargo, then run cargo clean && cargo build --release.
