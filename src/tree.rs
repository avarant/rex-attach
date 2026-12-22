//! `rex-attach --tree`: every session with its tabs and panes, as one line of JSON, for programs
//! such as the Konsole Rex sidebar. It only reads: it attaches this short-lived connection to each
//! session to see it, as the pickers do, and never takes or resizes a pane.
//!
//! {"sessions": [{"id", "label", "tabs": [{"id", "name", "active", "panes": [{"id", "name", "focused"}]}]}]}

use anyhow::Result;
use serde_json::{Value, json};

use crate::control::Control;
use crate::server::Server;

pub async fn print(server: Option<&str>) -> Result<()> {
    let server = Server::resolve(server)?;
    let ctl = Control::connect(&server).await?;
    let mut sessions = Vec::new();
    for (session_id, label) in crate::list_sessions(&ctl).await? {
        let attached = ctl.call("session.attach", json!({"session_id": session_id})).await?;
        let view = &attached["view"];
        let active = view["active_window_id"].as_str().unwrap_or_default();
        let mut tabs = Vec::new();
        for window in view["windows"].as_array().into_iter().flatten() {
            let Some(window_id) = window["window_id"].as_str() else { continue };
            let focused = window["focused_block_id"].as_str().unwrap_or_default();
            let mut panes = Vec::new();
            let mut focused_name = None;
            for block in window["layers"].as_array().into_iter().flatten().flat_map(|l| l["blocks"].as_array().into_iter().flatten()) {
                let Some(block_id) = block["block_id"].as_str() else { continue };
                let name = pane_name(&ctl, &session_id, block).await;
                if block_id == focused {
                    focused_name = Some(name.clone());
                }
                panes.push(json!({"id": block_id, "name": name, "focused": block_id == focused}));
            }
            let label = window["label"].as_str().unwrap_or("");
            let unnamed = label.is_empty() || label.starts_with("Window ");
            let name = match focused_name {
                Some(name) if unnamed => name,
                _ => label.to_owned(),
            };
            tabs.push(json!({"id": window_id, "name": name, "active": window_id == active, "panes": panes}));
        }
        sessions.push(json!({"id": session_id, "label": label, "tabs": tabs}));
    }
    println!("{}", json!({"sessions": sessions}));
    Ok(())
}

/// A terminal's title, or else its directory. Other blocks (a file browser, say) answer neither,
/// so they get their label.
pub async fn pane_name(ctl: &Control, session_id: &str, block: &Value) -> String {
    let block_id = block["block_id"].as_str().unwrap_or_default();
    let label = block["label"].as_str().unwrap_or("pane").to_owned();
    let call = |method: &'static str| ctl.call(method, json!({"session_id": session_id, "block_id": block_id, "args": {}}));
    let title = call("com.superlogical.terminal.title").await.ok();
    let title = title.as_ref().and_then(|t| t["title"].as_str()).unwrap_or("").trim().to_owned();
    if !title.is_empty() {
        // Shells title themselves user@host:dir; the sidebar already says which machine.
        if let Some((who, dir)) = title.split_once(':')
            && who.contains('@')
            && !who.contains(' ')
            && !dir.is_empty()
        {
            return dir.trim().to_owned();
        }
        return title;
    }
    let pwd = call("com.superlogical.terminal.pwd").await.ok();
    let pwd = pwd.as_ref().and_then(|p| p["pwd"].as_str()).unwrap_or("");
    let path = pwd.strip_prefix("file://").map(|p| &p[p.find('/').unwrap_or(0)..]).unwrap_or(pwd);
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ if !path.is_empty() => path.to_owned(),
        _ => label,
    }
}
