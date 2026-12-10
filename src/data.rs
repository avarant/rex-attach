//! The pane's output stream (`rex.data.terminal.v1`, undocumented; worked out from open-source
//! clients). HELLO with a ticket, WELCOME with a nonce, then a binary Ghostty snapshot, then the
//! terminal's raw output with Rex's own metadata embedded as `ESC _ rex1;<nonce>;<json> ESC \`.
//!
//! The snapshot is skipped: instead the screen is redrawn from `format vt`, which Konsole can
//! show as is, and the raw output after it is passed straight through.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use rexrs::Endpoint;
use serde_json::json;
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::HeaderValue};

use crate::control::Control;
use crate::tty;

const PROTOCOL: &str = "rex.data.terminal.v1";
const SNAPSHOT_MAGIC: &[u8] = b"GHOSTSNP\x01\x00";
const FINISH_TAG: u16 = 6;

/// Streams the pane to stdout until it ends (Ok) or the connection fails (Err).
pub async fn stream(ctl: Control, endpoint: Endpoint, session_id: String, block_id: String) -> Result<()> {
    let ticket = ctl
        .call("data.connect", json!({"session_id": session_id, "block_id": block_id, "data_ref_id": "terminal", "subprotocol": PROTOCOL}))
        .await?;
    let ticket = URL_SAFE_NO_PAD.decode(ticket["ticket"].as_str().context("no ticket")?)?;

    let Endpoint::Unix(path) = &endpoint else { bail!("only local Unix-socket servers for now") };
    let socket = UnixStream::connect(path).await?;
    let mut request = endpoint.ws_url("/api/data").into_client_request()?;
    request.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static(PROTOCOL));
    let (mut ws, _) = tokio_tungstenite::client_async(request, socket).await?;

    let mut hello = vec![0x01];
    hello.extend(ticket);
    ws.send(Message::Binary(hello.into())).await?;

    let mut nonce = None;
    let mut snapshot = Some(Vec::new());
    let mut metadata = None::<Apc>;

    while let Some(message) = ws.next().await {
        let bytes = match message? {
            Message::Binary(bytes) => bytes.to_vec(),
            Message::Close(frame) => {
                // 4000: the pane itself is gone.
                return match frame.map(|f| u16::from(f.code)) {
                    Some(4000) | None => Ok(()),
                    Some(code) => bail!("pane stream closed ({code})"),
                };
            }
            _ => continue,
        };
        if nonce.is_none() {
            if bytes.first() == Some(&0x82) {
                bail!("Rex refused the pane stream (reason {})", bytes.get(1).copied().unwrap_or(0));
            }
            ensure!(bytes.len() == 32 && bytes[0] == 0x81, "unexpected WELCOME");
            let n = u64::from_le_bytes(bytes[24..32].try_into()?);
            nonce = Some(n);
            metadata = Some(Apc::new(n));
            continue;
        }
        let mut output = bytes;
        if let Some(buffer) = snapshot.as_mut() {
            buffer.extend_from_slice(&output);
            let Some(end) = snapshot_end(buffer)? else { continue };
            let tail = buffer.split_off(end);
            snapshot = None;
            redraw(&ctl, &session_id, &block_id).await?;
            output = tail;
        }
        let shown = metadata.as_mut().expect("nonce").strip(&output);
        tty::write(&shown);
    }
    Ok(())
}

/// Clears the terminal and draws the pane's screen and scrollback with its modes and cursor.
async fn redraw(ctl: &Control, session_id: &str, block_id: &str) -> Result<()> {
    let screen = ctl
        .call(
            "com.superlogical.terminal.format",
            json!({"session_id": session_id, "block_id": block_id, "args": {
                "format": "vt", "extra_cursor": true, "extra_modes": true, "extra_charsets": true,
                "extra_keyboard": true, "extra_kitty_keyboard": true,
            }}),
        )
        .await?;
    let mut out = b"\x1b[?1049l\x1b[0m\x1b[H\x1b[2J\x1b[3J".to_vec();
    out.extend_from_slice(screen["content"].as_str().unwrap_or_default().as_bytes());
    tty::write(&out);
    Ok(())
}

/// Where the snapshot ends, by its FINISH record (records: u16 tag, u32 length, 4 more header bytes).
fn snapshot_end(bytes: &[u8]) -> Result<Option<usize>> {
    if bytes.len() < SNAPSHOT_MAGIC.len() {
        return Ok(None);
    }
    ensure!(bytes.starts_with(SNAPSHOT_MAGIC), "unknown snapshot format");
    let mut at = SNAPSHOT_MAGIC.len();
    while bytes.len() >= at + 10 {
        let tag = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let len = u32::from_le_bytes(bytes[at + 2..at + 6].try_into()?) as usize;
        let end = at + 10 + len;
        if end > bytes.len() {
            return Ok(None);
        }
        if tag == FINISH_TAG {
            return Ok(Some(end));
        }
        at = end;
    }
    Ok(None)
}

/// Removes Rex's metadata from the output. Only sequences that carry this stream's nonce are
/// Rex's; anything else, including a program's own APC, passes through. A sequence cut off at
/// the end of a frame is kept until the next frame completes it.
struct Apc {
    start: Vec<u8>,
    held: Vec<u8>,
}

const ST: &[u8] = b"\x1b\\";

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl Apc {
    fn new(nonce: u64) -> Self {
        Apc { start: format!("\x1b_rex1;{nonce};").into_bytes(), held: Vec::new() }
    }

    fn strip(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut rest = std::mem::take(&mut self.held);
        rest.extend_from_slice(bytes);
        let mut out = Vec::with_capacity(rest.len());
        let mut from = 0;
        while let Some(at) = find(&rest[from..], &self.start).map(|i| from + i) {
            out.extend_from_slice(&rest[from..at]);
            let body = at + self.start.len();
            match find(&rest[body..], ST) {
                Some(end) => from = body + end + ST.len(),
                None => {
                    self.held = rest[at..].to_vec();
                    return out;
                }
            }
        }
        // Hold back a tail that could be the beginning of the next metadata sequence.
        let tail = &rest[from..];
        let keep = (1..self.start.len().min(tail.len() + 1))
            .rev()
            .find(|&n| self.start.starts_with(&tail[tail.len() - n..]))
            .unwrap_or(0);
        out.extend_from_slice(&tail[..tail.len() - keep]);
        self.held = tail[tail.len() - keep..].to_vec();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Apc;

    fn strip_in_two(input: &[u8], cut: usize, nonce: u64) -> Vec<u8> {
        let mut apc = Apc::new(nonce);
        let mut out = apc.strip(&input[..cut]);
        out.extend(apc.strip(&input[cut..]));
        out
    }

    #[test]
    fn strips_own_metadata_wherever_frames_split() {
        let input = b"x\x1b[32my\x1b_rex1;7;{\"type\":\"title\"}\x1b\\\x1b_rex1;7;{}\x1b\\end";
        for cut in 0..=input.len() {
            assert_eq!(strip_in_two(input, cut, 7), b"x\x1b[32myend", "cut at {cut}");
        }
    }

    #[test]
    fn leaves_other_escape_sequences_alone() {
        let input = b"\x1b_rex1;8;{}\x1b\\\x1b_other\x1b\\\x1b";
        let mut apc = Apc::new(7);
        let mut out = apc.strip(input);
        out.extend(apc.strip(b"[0m"));
        assert_eq!(out, b"\x1b_rex1;8;{}\x1b\\\x1b_other\x1b\\\x1b[0m");
    }
}
