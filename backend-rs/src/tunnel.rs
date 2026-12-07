//! WSS tunnel manager (port of `app/ws_tunnel.py`, spec §9).
//!
//! One loopback TCP listener per tunnelled connection; every accepted TCP
//! connection is bridged to its own `wss://host:port/path` WebSocket session
//! (subprotocol `binary`, no certificate verification, optional Basic auth).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

const WS_OPEN_TIMEOUT: u64 = 15;
const PING_INTERVAL: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, PartialEq, Eq, Debug)]
struct Params {
    host: String,
    port: u16,
    path: String,
    auth_user: String,
    auth_password: String,
}

struct Entry {
    port: u16,
    params: Params,
    task: JoinHandle<()>,
}

#[derive(Clone, Default)]
pub struct TunnelManager {
    inner: Arc<Mutex<HashMap<String, Entry>>>,
}

pub fn tunnel_error_message() -> String {
    format!(
        "隧道连接失败: 无法在 {WS_OPEN_TIMEOUT} 秒内建立 WSS 隧道（请检查企业网络、隧道路径与隧道服务是否可用）"
    )
}

fn ws_url(host: &str, port: u16, path: &str) -> String {
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    format!("wss://{host}:{port}{path}")
}

fn auth_header(user: &str, password: &str) -> Option<String> {
    if user.is_empty() {
        return None;
    }
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    Some(format!("Basic {token}"))
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn open_ws(p: &Params) -> anyhow::Result<Ws> {
    let mut req = ws_url(&p.host, p.port, &p.path).into_client_request()?;
    let headers = req.headers_mut();
    headers.insert("Sec-WebSocket-Protocol", HeaderValue::from_static("binary"));
    if let Some(a) = auth_header(&p.auth_user, &p.auth_password) {
        headers.insert("Authorization", HeaderValue::from_str(&a)?);
    }
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = None;
    cfg.max_frame_size = None;
    let connector = Connector::Rustls(crate::pg::tls::insecure_client_config());
    let fut = tokio_tungstenite::connect_async_tls_with_config(req, Some(cfg), false, Some(connector));
    match tokio::time::timeout(Duration::from_secs(WS_OPEN_TIMEOUT), fut).await {
        Ok(Ok((ws, _resp))) => Ok(ws),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => anyhow::bail!("timed out during opening handshake"),
    }
}

async fn pipe(tcp: TcpStream, params: Params) {
    let peer = tcp.peer_addr().ok();
    let ws = match open_ws(&params).await {
        Ok(ws) => ws,
        Err(e) => {
            tracing::warn!("tunnel {:?}: {}", peer, e);
            return;
        }
    };
    tracing::debug!("tunnel {:?}: wss session established", peer);
    let (mut tcp_r, mut tcp_w) = tcp.into_split();
    let (mut sink, mut stream) = ws.split();
    let mut buf = vec![0u8; 65536];
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    let mut ping_deadline: Option<tokio::time::Instant> = None;
    loop {
        let deadline = ping_deadline;
        tokio::select! {
            r = tcp_r.read(&mut buf) => match r {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.send(Message::Binary(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
            },
            m = stream.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    if tcp_w.write_all(&b).await.is_err() { break; }
                }
                Some(Ok(Message::Text(t))) => {
                    if tcp_w.write_all(t.as_bytes()).await.is_err() { break; }
                }
                Some(Ok(Message::Pong(_))) => ping_deadline = None,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                if sink.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
                if ping_deadline.is_none() {
                    ping_deadline = Some(tokio::time::Instant::now() + PING_TIMEOUT);
                }
            },
            _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                tracing::warn!("tunnel {:?}: keepalive ping timeout", peer);
                break;
            },
        }
    }
    let _ = sink.close().await;
    let _ = tcp_w.shutdown().await;
    tracing::debug!("tunnel {:?}: client disconnected", peer);
}

impl TunnelManager {
    /// Returns the local loopback port bridging to `wss://host:port{path}`,
    /// (re)building the listener when missing or when parameters changed.
    pub async fn ensure(
        &self,
        key: &str,
        host: &str,
        port: u16,
        path: &str,
        auth_user: Option<String>,
        auth_password: Option<String>,
    ) -> anyhow::Result<u16> {
        let params = Params {
            host: host.to_string(),
            port,
            path: path.to_string(),
            auth_user: auth_user.unwrap_or_default(),
            auth_password: auth_password.unwrap_or_default(),
        };
        let mut map = self.inner.lock().await;
        if let Some(e) = map.get(key) {
            if e.params == params {
                return Ok(e.port);
            }
        }
        if let Some(old) = map.remove(key) {
            old.task.abort();
            tracing::info!("WSS tunnel bridge stopped: {}", key);
        }

        // Probe: handshake then close immediately.
        match open_ws(&params).await {
            Ok(mut ws) => {
                let _ = ws.close(None).await;
            }
            Err(e) => {
                tracing::debug!("tunnel probe failed: {}", e);
                anyhow::bail!(tunnel_error_message());
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_port = listener.local_addr()?.port();
        let p2 = params.clone();
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((sock, _)) => {
                        tokio::spawn(pipe(sock, p2.clone()));
                    }
                    Err(e) => {
                        tracing::warn!("tunnel accept error: {}", e);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
        tracing::info!(
            "WSS tunnel bridge '{}': 127.0.0.1:{} -> wss://{}:{}{}",
            key, local_port, host, port, path
        );
        map.insert(key.to_string(), Entry { port: local_port, params, task });
        Ok(local_port)
    }

    pub async fn stop(&self, key: &str) {
        if let Some(e) = self.inner.lock().await.remove(key) {
            e.task.abort();
            tracing::info!("WSS tunnel bridge stopped: {}", key);
        }
    }

    pub async fn stop_all(&self) {
        let mut map = self.inner.lock().await;
        for (k, e) in map.drain() {
            e.task.abort();
            tracing::info!("WSS tunnel bridge stopped: {}", k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_auth() {
        assert_eq!(ws_url("h", 443, "pgwss"), "wss://h:443/pgwss");
        assert_eq!(ws_url("h", 8443, "/x"), "wss://h:8443/x");
        assert_eq!(auth_header("", "p"), None);
        assert_eq!(auth_header("u", "p").unwrap(), "Basic dTpw");
        assert_eq!(
            tunnel_error_message(),
            "隧道连接失败: 无法在 15 秒内建立 WSS 隧道（请检查企业网络、隧道路径与隧道服务是否可用）"
        );
    }
}
