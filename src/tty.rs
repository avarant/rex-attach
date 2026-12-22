//! The local terminal: raw mode, size, stdin reader, output, and cleanup.

use anyhow::Result;
use std::io::{Read, Write};
use std::sync::Mutex;
use tokio::sync::mpsc;

static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

pub struct RawMode;

impl RawMode {
    pub fn enter() -> Result<Self> {
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut term) != 0 {
                anyhow::bail!("stdin is not a terminal");
            }
            *SAVED.lock().unwrap() = Some(term);
            libc::cfmakeraw(&mut term);
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
        Ok(RawMode)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore();
    }
}

/// Turns off the modes a program in a pane may have turned on: the alternate screen, mouse
/// reporting, bracketed paste, focus reports, kitty keyboard, application cursor and keypad keys.
/// Sent before showing another pane too, or the old pane's modes would stay on for the new one.
pub const RESET_MODES: &[u8] = b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[>4;0m\x1b[?1l\x1b>\x1b[?25h\x1b[0m";

/// Puts the terminal back: leaves the alternate screen, turns off mouse reporting, bracketed
/// paste, kitty keyboard and other modes a program in the pane may have turned on, shows the
/// cursor, and restores cooked mode. Safe to call more than once.
pub fn restore() {
    if let Some(term) = SAVED.lock().unwrap().take() {
        write(RESET_MODES);
        write(b"\x1b[H\x1b[2J");
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
}

/// Columns and rows of the terminal.
pub fn size() -> (u16, u16) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return (ws.ws_col, ws.ws_row);
        }
    }
    (80, 24)
}

pub fn write(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

/// Reads stdin on its own thread. Each read is one chunk, so a key's escape sequence
/// (sent by the terminal in one write) usually arrives whole.
pub fn spawn_stdin(tx: mpsc::Sender<Vec<u8>>) {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
}
