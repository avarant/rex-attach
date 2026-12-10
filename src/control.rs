//! The control connection, owned by one task so that the stdin loop and the pane stream can
//! both make calls. While idle the task keeps reading, so pings are answered and events
//! (which this client doesn't use) don't pile up.

use anyhow::{Result, anyhow};
use rexrs::{AsyncRexClient, Endpoint};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

type Request = (String, Value, oneshot::Sender<Result<Value>>);

#[derive(Clone)]
pub struct Control {
    tx: mpsc::Sender<Request>,
}

pub fn endpoint() -> Result<Endpoint> {
    if let Ok(address) = std::env::var("REX_SERVER") {
        return Ok(Endpoint::parse(&address)?);
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    Ok(Endpoint::unix(format!("{runtime}/rex/server.sock")))
}

impl Control {
    pub async fn connect(endpoint: Endpoint) -> Result<Self> {
        let mut client = AsyncRexClient::builder().name("rex-attach").endpoint(endpoint).connect().await?;
        let (tx, mut rx) = mpsc::channel::<Request>(64);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    request = rx.recv() => {
                        let Some((method, payload, reply)) = request else { break };
                        let result = client.call_raw(&method, payload).await.map_err(|e| anyhow!("{method}: {e}"));
                        client.drain_events().for_each(drop);
                        let _ = reply.send(result);
                    }
                    event = client.next_event() => {
                        if event.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Control { tx })
    }

    pub async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send((method.to_owned(), payload, reply))
            .await
            .map_err(|_| anyhow!("lost the connection to Rex"))?;
        answer.await.map_err(|_| anyhow!("lost the connection to Rex"))?
    }
}
