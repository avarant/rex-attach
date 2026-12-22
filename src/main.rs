//! rex-attach: a tmux-like terminal client for Rex. It shows one pane at a time, the focused
//! pane of a session's active tab, by passing the pane's output straight to the terminal it
//! runs in (Konsole, etc.) and typing keystrokes back into the pane.
//!
//! Prefix Ctrl-b, then: d detach, s sessions, w tabs, n/p next/previous tab, c new tab, Ctrl-b itself.

mod control;
mod data;
mod keys;
mod picker;
mod remote;
mod server;
mod tree;
mod tty;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use control::Control;
use server::Server;


/// The focused pane of a session's active tab.
#[derive(Clone)]
struct Target {
    session_id: String,
    session_label: String,
    window_id: String,
    block_id: String,
    windows: Vec<String>,
}

const USAGE: &str = "usage: rex-attach [-S SERVER] [SESSION]
       rex-attach [-S SERVER] --tree

SERVER is this machine's Rex server by default (or $REX_SERVER). Another one on your tailnet:
a Tailscale device name (rex-mac), a full name, or https://host.

Prefix Ctrl-b, then: d detach, s sessions, w tabs, n/p next/previous tab, c new tab,
Ctrl-b send Ctrl-b

--tree prints every session with its tabs and panes as JSON, for programs such as the
Konsole Rex sidebar, and exits.";

enum Outcome {
    Detach,
    Switch(picker::Choice),
    Reload,
    PaneGone,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut server, mut want, mut tree) = (None, None, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "-S" | "--server" => server = args.next(),
            "--tree" => tree = true,
            _ if arg.starts_with("--server=") => server = Some(arg["--server=".len()..].to_owned()),
            _ if arg.starts_with('-') => {
                eprintln!("rex-attach: unknown option {arg}\n\n{USAGE}");
                std::process::exit(2);
            }
            _ => want = Some(arg),
        }
    }
    if tree {
        match tree::print(server.as_deref()).await {
            Ok(()) => return,
            Err(error) => {
                eprintln!("rex-attach: {error:#}");
                std::process::exit(1);
            }
        }
    }
    let result = run(server, want).await;
    tty::restore();
    match result {
        Ok(message) => println!("{message}"),
        Err(error) => {
            eprintln!("rex-attach: {error:#}");
            std::process::exit(1);
        }
    }
}

async fn run(server: Option<String>, want: Option<String>) -> Result<String> {
    let server = Server::resolve(server.as_deref())?;
    let ctl = Control::connect(&server).await?;
    let on = server.label().map(|host| format!(" on {host}")).unwrap_or_default();
    let mut session = match want {
        Some(name) => resolve_session(&ctl, &name).await?,
        None => first_session(&ctl).await?,
    };

    let mut remote = remote::start(server.label().unwrap_or("local").to_owned());
    let _raw = tty::RawMode::enter()?;
    let (keys_tx, mut keys) = mpsc::channel::<Vec<u8>>(64);
    tty::spawn_stdin(keys_tx);
    let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;

    loop {
        let target = target(&ctl, &session).await?;
        match attach(&ctl, &server, &target, &mut keys, &mut winch, &mut remote).await? {
            Outcome::Detach => return Ok(format!("[detached (from session {}{on})]", target.session_label)),
            Outcome::Switch(choice) => {
                if let Some(window_id) = &choice.window_id {
                    ctl.call("session.focus_window", json!({"session_id": choice.session_id, "window_id": window_id})).await?;
                }
                session = choice.session_id;
            }
            Outcome::Reload => {}
            Outcome::PaneGone => {
                // The pane ended (e.g. `exit`). Show what's left of the session; when the session
                // is gone too, exit like tmux does.
                let sessions = list_sessions(&ctl).await?;
                if sessions.iter().any(|(id, _)| *id == session) && has_windows(&ctl, &session).await? {
                    continue;
                }
                return Ok("[exited]".into());
            }
        }
    }
}

/// Shows one pane until the user detaches, switches, or the pane goes away.
async fn attach(
    ctl: &Control,
    server: &Server,
    target: &Target,
    keys: &mut mpsc::Receiver<Vec<u8>>,
    winch: &mut tokio::signal::unix::Signal,
    remote: &mut remote::Remote,
) -> Result<Outcome> {
    claim_and_resize(ctl, target).await?;
    remote.set_shown(remote::Shown {
        session_id: target.session_id.clone(),
        window_id: target.window_id.clone(),
        block_id: target.block_id.clone(),
    });
    let stream = tokio::spawn(data::stream(ctl.clone(), server.clone(), target.session_id.clone(), target.block_id.clone()));
    let _abort = AbortOnDrop(stream.abort_handle());
    let mut stream = stream;
    let mut typed = Utf8Buffer::default();
    let mut prefixed = false;

    loop {
        tokio::select! {
            ended = &mut stream => {
                return match ended {
                    Ok(Ok(())) => Ok(Outcome::PaneGone),
                    Ok(Err(error)) => Err(error),
                    Err(error) => Err(anyhow!("stream task: {error}")),
                };
            }
            _ = winch.recv() => claim_and_resize(ctl, target).await?,
            // Another program (the Konsole sidebar) asked to show something else.
            Some(switch) = remote.switches.recv() => {
                // Ignore a session that doesn't exist (any more) rather than exit over it.
                if switch.session_id != target.session_id
                    && !list_sessions(ctl).await?.iter().any(|(id, _)| *id == switch.session_id)
                {
                    continue;
                }
                // Rex only lets a connection focus inside a session it is attached to.
                if switch.session_id != target.session_id {
                    ctl.call("session.attach", json!({"session_id": switch.session_id})).await?;
                }
                // A tab or pane that has since closed is not worth exiting over: show what's there.
                if let Some(block_id) = &switch.block_id {
                    let _ = ctl.call("session.focus_block", json!({"session_id": switch.session_id, "block_id": block_id})).await;
                } else if let Some(window_id) = &switch.window_id {
                    let _ = ctl.call("session.focus_window", json!({"session_id": switch.session_id, "window_id": window_id})).await;
                }
                return Ok(if switch.session_id == target.session_id {
                    Outcome::Reload
                } else {
                    Outcome::Switch(picker::Choice { session_id: switch.session_id, window_id: None })
                });
            }
            bytes = keys.recv() => {
                let Some(bytes) = bytes else { return Ok(Outcome::Detach) };
                let mut send = Vec::new();
                for key in keys::split(&bytes) {
                    let kind = keys::classify(key);
                    if !prefixed {
                        if kind == keys::Key::Prefix {
                            prefixed = true;
                        } else {
                            send.extend_from_slice(key);
                        }
                        continue;
                    }
                    if kind == keys::Key::Release {
                        continue;
                    }
                    prefixed = false;
                    match kind {
                        keys::Key::Char(b'd') => return Ok(Outcome::Detach),
                        keys::Key::Char(c @ (b's' | b'w')) => {
                            stream.abort();
                            return Ok(match picker::pick(ctl, keys, &target.session_id, &target.window_id, c == b'w').await? {
                                Some(choice) => Outcome::Switch(choice),
                                None => Outcome::Reload,
                            });
                        }
                        keys::Key::Char(c @ (b'n' | b'p')) => {
                            if let Some(window) = step(&target.windows, &target.window_id, c == b'n') {
                                ctl.call("session.focus_window", json!({"session_id": target.session_id, "window_id": window})).await?;
                                return Ok(Outcome::Reload);
                            }
                        }
                        keys::Key::Char(b'c') => {
                            ctl.call("session.new_window", json!({
                                "session_id": target.session_id,
                                "layout": {"block": {"flavor": "com.superlogical.terminal.shell"}},
                            })).await?;
                            return Ok(Outcome::Reload);
                        }
                        // Ctrl-b twice sends one Ctrl-b, in the encoding the terminal used.
                        keys::Key::Prefix => send.extend_from_slice(key),
                        _ => {}
                    }
                }
                if let Some(text) = typed.push(&send) {
                    ctl.call(
                        "com.superlogical.terminal.write",
                        json!({"session_id": target.session_id, "block_id": target.block_id, "args": {"data": text}}),
                    ).await?;
                }
            }
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Makes this client the pane's size owner and sizes the pane to this terminal, like tmux does.
async fn claim_and_resize(ctl: &Control, target: &Target) -> Result<()> {
    let (columns, rows) = tty::size();
    ctl.call("session.own_block", json!({"session_id": target.session_id, "block_ids": [target.block_id], "mode": "take"})).await?;
    ctl.call(
        "com.superlogical.terminal.resize",
        json!({"session_id": target.session_id, "block_id": target.block_id, "args": {"columns": columns, "rows": rows}}),
    )
    .await?;
    Ok(())
}

async fn target(ctl: &Control, session_id: &str) -> Result<Target> {
    let view = ctl.call("session.attach", json!({"session_id": session_id})).await?;
    let view = &view["view"];
    let windows = view["windows"].as_array().cloned().unwrap_or_default();
    if windows.is_empty() {
        bail!("session {} has no tabs", view["label"].as_str().unwrap_or(session_id));
    }
    let active = view["active_window_id"].as_str().unwrap_or_default();
    let window = windows.iter().find(|w| w["window_id"] == active).unwrap_or(&windows[0]);
    let block_id = window["focused_block_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| first_block(&window["layers"]))
        .context("tab has no pane")?;
    Ok(Target {
        session_id: session_id.to_owned(),
        session_label: view["label"].as_str().unwrap_or(session_id).to_owned(),
        window_id: window["window_id"].as_str().unwrap_or_default().to_owned(),
        block_id,
        windows: windows.iter().filter_map(|w| w["window_id"].as_str().map(str::to_owned)).collect(),
    })
}

fn first_block(layers: &Value) -> Option<String> {
    layers.as_array()?.iter().find_map(|l| l["blocks"].as_array()?.first()?["block_id"].as_str().map(str::to_owned))
}

fn step(windows: &[String], current: &str, forward: bool) -> Option<String> {
    let at = windows.iter().position(|w| w == current)?;
    let n = windows.len();
    if n < 2 {
        return None;
    }
    Some(windows[if forward { (at + 1) % n } else { (at + n - 1) % n }].clone())
}

pub async fn list_sessions(ctl: &Control) -> Result<Vec<(String, String)>> {
    let list = ctl.call("session.list", json!({})).await?;
    Ok(list["sessions"]
        .as_array()
        .map(|s| {
            s.iter()
                .filter_map(|s| Some((s["session_id"].as_str()?.to_owned(), s["label"].as_str().unwrap_or("").to_owned())))
                .collect()
        })
        .unwrap_or_default())
}

async fn has_windows(ctl: &Control, session_id: &str) -> Result<bool> {
    let view = ctl.call("session.view", json!({"session_id": session_id})).await?;
    Ok(view["windows"].as_array().is_some_and(|w| !w.is_empty()))
}

async fn first_session(ctl: &Control) -> Result<String> {
    list_sessions(ctl).await?.into_iter().next().map(|(id, _)| id).context("no Rex sessions (start one with `rex new`)")
}

async fn resolve_session(ctl: &Control, name: &str) -> Result<String> {
    let sessions = list_sessions(ctl).await?;
    sessions
        .iter()
        .find(|(id, label)| label == name || id == name)
        .or_else(|| sessions.iter().find(|(id, _)| id.ends_with(name)))
        .map(|(id, _)| id.clone())
        .with_context(|| format!("no session named {name}"))
}

/// Holds back an incomplete UTF-8 sequence until the rest of it is read.
#[derive(Default)]
struct Utf8Buffer(Vec<u8>);

impl Utf8Buffer {
    fn push(&mut self, bytes: &[u8]) -> Option<String> {
        self.0.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.0) {
            Ok(_) => self.0.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => {
                let text = String::from_utf8_lossy(&self.0).into_owned();
                self.0.clear();
                return Some(text);
            }
        };
        if valid == 0 {
            return None;
        }
        let rest = self.0.split_off(valid);
        let text = String::from_utf8(std::mem::replace(&mut self.0, rest)).ok()?;
        Some(text)
    }
}
