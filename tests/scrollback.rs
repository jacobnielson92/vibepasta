use base64::{engine::general_purpose::STANDARD, Engine as _};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

fn find_last_osc52(data: &[u8]) -> Option<String> {
    let prefix = b"\x1b]52;c;";
    let pos = data.windows(prefix.len()).rposition(|w| w == prefix)?;
    let start = pos + prefix.len();
    let end = start + data[start..].iter().position(|&b| b == 0x07)?;
    let decoded = STANDARD.decode(&data[start..end]).ok()?;
    String::from_utf8(decoded).ok()
}

fn wait_for<F: Fn(&[u8]) -> bool>(
    output: &Arc<Mutex<Vec<u8>>>,
    timeout: Duration,
    check: F,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if check(&output.lock().unwrap()) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

fn send(master: &mut dyn Write, bytes: &[u8]) {
    master.write_all(bytes).unwrap();
    master.flush().unwrap();
    thread::sleep(Duration::from_millis(30));
}

#[test]
fn selects_and_copies_lines_from_scrollback() {
    let base = std::env::temp_dir().join(format!("line-highlighter-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let script = base.join("shell.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         i=1\n\
         while [ \"$i\" -le 60 ]; do\n\
           if [ \"$i\" -lt 60 ]; then\n\
             printf 'LINE-%02d\\n' \"$i\"\n\
           else\n\
             printf 'LINE-%02d' \"$i\"\n\
           fi\n\
           i=$((i + 1))\n\
         done\n\
         exec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_dir = base.join("config");
    fs::create_dir_all(&cfg_dir).unwrap();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 10,
            cols: 40,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_line-highlighter"));
    cmd.env("SHELL", &script);
    cmd.env("XDG_CONFIG_HOME", &cfg_dir);
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();

    let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let output_reader = Arc::clone(&output);
    let reader_handle = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => output_reader.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });

    // 60 lines on a 10-row terminal means lines 01..50 are in scrollback.
    assert!(
        wait_for(&output, Duration::from_secs(5), |data| {
            data.windows(7).any(|w| w == b"LINE-60")
        }),
        "shell output did not reach LINE-60"
    );
    thread::sleep(Duration::from_millis(100));

    // Enter highlight mode on LINE-60 (bottom live row).
    send(&mut writer, b"\x00");

    // Move up 15 rows into scrollback history: cursor lands on LINE-45 and
    // the viewport scrolls up by 6 rows.
    for _ in 0..15 {
        send(&mut writer, b"\x1b[1;3A");
    }

    // Extend selection upward two lines: LINE-43, LINE-44, LINE-45.
    send(&mut writer, b"\x1b[1;4A");
    send(&mut writer, b"\x1b[1;4A");

    assert!(
        wait_for(&output, Duration::from_secs(3), |data| {
            data.windows(8).any(|w| w == b"[SCROLL ")
        }),
        "scrolled viewport indicator was not rendered"
    );

    // Copy and exit highlight mode.
    send(&mut writer, b"\r");

    assert!(
        wait_for(&output, Duration::from_secs(5), |data| {
            find_last_osc52(data).is_some()
        }),
        "no OSC 52 clipboard sequence was emitted"
    );

    let clipboard = find_last_osc52(&output.lock().unwrap()).unwrap();
    assert_eq!(clipboard, "LINE-43\nLINE-44\nLINE-45");

    let _ = child.kill();
    let _ = child.wait();
    drop(writer);
    let _ = reader_handle.join();
    let _ = fs::remove_dir_all(&base);
}
