//! The full-screen pickers: Ctrl-b s (sessions) and Ctrl-b w (every session with its tabs).

use anyhow::Result;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::control::Control;
use crate::keys::{self, Key};
use crate::tty;

/// A picked session, and the tab to show in it (None: the session's active tab).
pub struct Choice {
    pub session_id: String,
    pub window_id: Option<String>,
}

struct Row {
    session_id: String,
    window_id: Option<String>,
    text: String,
}

/// Shows the picker; returns the choice, or None to go back to the pane.
pub async fn pick(
    ctl: &Control,
    keys: &mut mpsc::Receiver<Vec<u8>>,
    current_session: &str,
    current_window: &str,
    with_tabs: bool,
) -> Result<Option<Choice>> {
    let rows = rows(ctl, with_tabs).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let current = |r: &Row| match &r.window_id {
        Some(w) => w == current_window,
        None => r.session_id == current_session,
    };
    // Start on the tab being shown, or else on its session.
    let mut at = rows
        .iter()
        .position(|r| r.window_id.as_deref() == Some(current_window))
        .or_else(|| rows.iter().position(|r| r.session_id == current_session))
        .unwrap_or(0);
    let title = if with_tabs { "Rex tabs" } else { "Rex sessions" };
    loop {
        let (_, height) = tty::size();
        let visible = (height as usize).saturating_sub(3).max(1);
        let top = at.saturating_sub(visible - 1);
        let mut out = format!(
            "\x1b[?1049l\x1b[0m\x1b[H\x1b[2J\x1b[3J{title}  (j/k, 1-9, Enter to switch, Esc to go back)\r\n\r\n"
        );
        for (i, row) in rows.iter().enumerate().skip(top).take(visible) {
            let number = if i < 9 { format!("{}", i + 1) } else { " ".into() };
            let style = if i == at { "\x1b[7m" } else if row.window_id.is_none() { "\x1b[1m" } else { "" };
            let here = if current(row) { "  *" } else { "" };
            out.push_str(&format!("{style}{number} {}{here}\x1b[0m\r\n", row.text));
        }
        tty::write(out.as_bytes());

        let Some(bytes) = keys.recv().await else { return Ok(None) };
        let Some(key) = keys::split(&bytes).first().map(|k| keys::classify(k)) else { continue };
        let chosen = match key {
            Key::Escape | Key::Char(b'q') => return Ok(None),
            Key::Char(b'\r' | b'\n') => Some(at),
            Key::Char(b'j') | Key::Down => {
                at = (at + 1).min(rows.len() - 1);
                None
            }
            Key::Char(b'k') | Key::Up => {
                at = at.saturating_sub(1);
                None
            }
            Key::Char(d @ b'1'..=b'9') if ((d - b'1') as usize) < rows.len() => Some((d - b'1') as usize),
            _ => None,
        };
        if let Some(i) = chosen {
            let row = &rows[i];
            return Ok(Some(Choice { session_id: row.session_id.clone(), window_id: row.window_id.clone() }));
        }
    }
}

async fn rows(ctl: &Control, with_tabs: bool) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for (session_id, label) in crate::list_sessions(ctl).await? {
        // Viewing a session needs this connection attached to it; attaching returns the view.
        let attached = ctl.call("session.attach", json!({"session_id": session_id})).await?;
        let windows = attached["view"]["windows"].as_array().cloned().unwrap_or_default();
        let tabs = if windows.len() == 1 { "1 tab".into() } else { format!("{} tabs", windows.len()) };
        rows.push(Row { session_id: session_id.clone(), window_id: None, text: format!("{label}  ({tabs})") });
        if !with_tabs {
            continue;
        }
        for (n, window) in windows.iter().enumerate() {
            let Some(window_id) = window["window_id"].as_str() else { continue };
            let name = tab_name(ctl, &session_id, window).await;
            rows.push(Row {
                session_id: session_id.clone(),
                window_id: Some(window_id.to_owned()),
                text: format!("    {}: {name}", n + 1),
            });
        }
    }
    Ok(rows)
}

/// The tab's own label, or, for an unnamed tab, its pane's terminal title or directory.
async fn tab_name(ctl: &Control, session_id: &str, window: &Value) -> String {
    let label = window["label"].as_str().unwrap_or("");
    let unnamed = label.is_empty() || label.starts_with("Window ");
    if !unnamed {
        return label.to_owned();
    }
    let Some(block_id) = window["focused_block_id"].as_str() else { return label.to_owned() };
    let call = |method: &'static str| {
        ctl.call(method, json!({"session_id": session_id, "block_id": block_id, "args": {}}))
    };
    let title = call("com.superlogical.terminal.title").await.ok();
    let title = title.as_ref().and_then(|t| t["title"].as_str()).unwrap_or("").trim().to_owned();
    if !title.is_empty() {
        return title;
    }
    let pwd = call("com.superlogical.terminal.pwd").await.ok();
    let pwd = pwd.as_ref().and_then(|p| p["pwd"].as_str()).unwrap_or("");
    let path = pwd.strip_prefix("file://").map(|p| &p[p.find('/').unwrap_or(0)..]).unwrap_or(pwd);
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ if !path.is_empty() => path.to_owned(),
        _ => label.to_owned(),
    }
}
