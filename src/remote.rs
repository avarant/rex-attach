//! A control socket for other programs on this machine, such as the Konsole Rex sidebar. It lets
//! them ask what this rex-attach shows, and tell it to show another session, tab or pane.
//!
//! The socket is $XDG_RUNTIME_DIR/rex-attach/<pid>.sock, in a directory only this account can
//! open. A client sends one JSON line and reads one JSON line back:
//!
//!   {"status": true}                          -> {"server": "local", "session_id": ..., "window_id": ..., "block_id": ...}
//!   {"switch": {"session_id": "...", "window_id": "...", "block_id": "..."}}   -> {"ok": true}
//!
//! In a switch, window_id and block_id are optional; without them the session's active tab shows.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;

/// What to show next.
pub struct Switch {
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
}

/// What this rex-attach shows right now, for status requests.
#[derive(Clone, Default)]
pub struct Shown {
    pub session_id: String,
    pub window_id: String,
    pub block_id: String,
}

pub struct Remote {
    pub switches: mpsc::Receiver<Switch>,
    pub shown: Arc<Mutex<Option<Shown>>>,
    path: Option<PathBuf>,
}

impl Drop for Remote {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Remote {
    pub fn set_shown(&self, shown: Shown) {
        *self.shown.lock().unwrap() = Some(shown);
    }
}

/// Opens the socket. If it can't (no runtime directory, say), rex-attach works as before, just
/// without remote control.
pub fn start(server: String) -> Remote {
    let (tx, switches) = mpsc::channel(8);
    let shown = Arc::new(Mutex::new(None));
    let path = listen(server, tx, shown.clone());
    Remote { switches, shown, path }
}

fn listen(server: String, tx: mpsc::Sender<Switch>, shown: Arc<Mutex<Option<Shown>>>) -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("rex-attach");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    // Sockets of rex-attach processes that were killed, and so never removed their own.
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| n.strip_suffix(".sock"));
        if pid.is_some_and(|pid| !std::path::Path::new("/proc").join(pid).exists()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let path = dir.join(format!("{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (tx, shown, server) = (tx.clone(), shown.clone(), server.clone());
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                if BufReader::new(read).read_line(&mut line).await.is_err() {
                    return;
                }
                let reply = answer(&line, &tx, &shown, &server).await;
                let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
            });
        }
    });
    Some(path)
}

async fn answer(line: &str, tx: &mpsc::Sender<Switch>, shown: &Mutex<Option<Shown>>, server: &str) -> Value {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return json!({"error": "expected one JSON object"});
    };
    if request.get("status").is_some() {
        let shown = shown.lock().unwrap().clone().unwrap_or_default();
        return json!({
            "server": server,
            "session_id": shown.session_id,
            "window_id": shown.window_id,
            "block_id": shown.block_id,
        });
    }
    if let Some(switch) = request.get("switch") {
        let text = |key: &str| switch[key].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let Some(session_id) = text("session_id") else {
            return json!({"error": "switch needs a session_id"});
        };
        let switch = Switch { session_id, window_id: text("window_id"), block_id: text("block_id") };
        return match tx.send(switch).await {
            Ok(()) => json!({"ok": true}),
            Err(_) => json!({"error": "rex-attach is exiting"}),
        };
    }
    json!({"error": "unknown request"})
}
