//! Runner for the Copilot SDK sidecar (`sidecar/copilot/bridge.mjs`): one Node
//! process per request, NDJSON over stdio (protocol documented in bridge.mjs).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::{CopilotError, home_dir};
use crate::services::genaihub::browser_sidecar::{kill_tree, node_executable};

/// `AIDBQUERY_COPILOT_SIDECAR` (the desktop launcher points it at
/// `aidbquery/vendor/copilot/bridge.mjs`), else `<exe dir>/sidecar/copilot/bridge.mjs`.
pub fn script_path() -> PathBuf {
    if let Some(p) = std::env::var("AIDBQUERY_COPILOT_SIDECAR").ok().filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(p);
    }
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join("sidecar").join("copilot").join("bridge.mjs")
}

fn event_error(ev: &Map<String, Value>) -> CopilotError {
    let s = |k: &str| ev.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let code = s("code");
    CopilotError {
        code: if code.is_empty() { "SDK_ERROR".into() } else { code },
        message: s("message"),
        status: ev.get("status").and_then(Value::as_u64).map(|v| v as u16),
    }
}

pub struct Sidecar {
    /// `None` once reaped by [`Sidecar::finish`] or handed to the drop cleanup.
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
}

/// Close stdin, give the bridge time to abort and delete its session, then kill it.
async fn reap(mut child: Child, stdin: Option<ChildStdin>) {
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(15), child.wait()).await.is_err() {
        tracing::warn!("copilot sidecar did not exit within 15s, killing");
        kill_tree(&mut child).await;
    }
}

impl Drop for Sidecar {
    // A dropped request (e.g. the client disconnected mid-query) still lets
    // the bridge clean up instead of killing it outright.
    fn drop(&mut self) {
        let Some(child) = self.child.take() else { return };
        let stdin = self.stdin.take();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(reap(child, stdin));
        }
    }
}

impl Sidecar {
    /// Spawn the bridge and send the request line (`home` is filled in here).
    pub async fn start(mut request: Map<String, Value>) -> Result<Self, CopilotError> {
        let script = script_path();
        if !script.is_file() {
            tracing::warn!("copilot sidecar script not found: {}", script.display());
            return Err(CopilotError::new("SIDECAR_MISSING", "bridge.mjs not found"));
        }
        let node = node_executable();
        let mut child = Command::new(&node)
            .arg(&script)
            .current_dir(script.parent().unwrap_or(&script))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                tracing::warn!("cannot start node ({node}) for copilot sidecar: {e}");
                CopilotError::new("SIDECAR_MISSING", format!("cannot start Node.js: {e}"))
            })?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::info!("{line}");
                }
            });
        }
        let stdout = child.stdout.take().expect("piped stdout");
        let mut sidecar = Sidecar { stdin: child.stdin.take(), child: Some(child), lines: BufReader::new(stdout).lines() };
        request.insert("home".into(), json!(home_dir().to_string_lossy()));
        sidecar.send(&Value::Object(request)).await?;
        Ok(sidecar)
    }

    pub async fn send(&mut self, v: &Value) -> Result<(), CopilotError> {
        let Some(w) = self.stdin.as_mut() else {
            return Err(CopilotError::new("SDK_ERROR", "sidecar stdin closed"));
        };
        let line = format!("{}\n", crate::json::dumps(v, crate::json::RESPONSE));
        w.write_all(line.as_bytes()).await.map_err(|e| CopilotError::new("SDK_ERROR", e.to_string()))?;
        w.flush().await.map_err(|e| CopilotError::new("SDK_ERROR", e.to_string()))
    }

    /// Next event object; `None` once the sidecar closed stdout.
    pub async fn next_event(&mut self) -> Option<Map<String, Value>> {
        loop {
            match self.lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                    Ok(Value::Object(ev)) => return Some(ev),
                    _ => tracing::info!("copilot sidecar: {line}"),
                },
                _ => return None,
            }
        }
    }

    pub async fn abort(&mut self) {
        let _ = self.send(&json!({"cmd": "abort"})).await;
    }

    /// Close stdin and reap the process (killing it after a grace period).
    pub async fn finish(mut self) {
        if let Some(child) = self.child.take() {
            reap(child, self.stdin.take()).await;
        }
    }

    /// Read until the first terminal event (`expect` or `error`).
    async fn expect(mut self, expect: &str, timeout: Duration) -> Result<Map<String, Value>, CopilotError> {
        let outcome = tokio::time::timeout(timeout, async {
            while let Some(ev) = self.next_event().await {
                match ev.get("event").and_then(Value::as_str) {
                    Some(e) if e == expect => return Ok(ev),
                    Some("error") => return Err(event_error(&ev)),
                    _ => {}
                }
            }
            Err(CopilotError::new("SDK_ERROR", "sidecar exited without a result"))
        })
        .await
        .unwrap_or_else(|_| Err(CopilotError::new("TIMEOUT", format!("no response within {}s", timeout.as_secs()))));
        self.finish().await;
        outcome
    }
}

/// Map a sidecar `error` event to a [`CopilotError`].
pub fn error_of(ev: &Map<String, Value>) -> CopilotError {
    event_error(ev)
}

/// `(github login, models)` available to the token's Copilot subscription.
pub async fn list_models(token: &str) -> Result<(String, Vec<Value>), CopilotError> {
    let mut req = Map::new();
    req.insert("cmd".into(), json!("models"));
    req.insert("token".into(), json!(token));
    let ev = Sidecar::start(req).await?.expect("models", Duration::from_secs(90)).await?;
    let login = ev.get("login").and_then(Value::as_str).unwrap_or("").to_string();
    let models = match ev.get("models") {
        Some(Value::Array(m)) => m.clone(),
        _ => Vec::new(),
    };
    Ok((login, models))
}

/// A single tool-less model turn; returns `(answer, usage)`.
pub async fn complete(
    token: &str,
    model: &str,
    system: &str,
    prompt: &str,
    timeout_s: u64,
) -> Result<(String, Value), CopilotError> {
    let mut req = Map::new();
    req.insert("cmd".into(), json!("complete"));
    req.insert("token".into(), json!(token));
    req.insert("model".into(), json!(model));
    req.insert("system".into(), json!(system));
    req.insert("prompt".into(), json!(prompt));
    req.insert("max_turns".into(), json!(1));
    req.insert("timeout_s".into(), json!(timeout_s));
    let ev = Sidecar::start(req).await?.expect("done", Duration::from_secs(timeout_s + 60)).await?;
    let content = ev.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    Ok((content, ev.get("usage").cloned().unwrap_or(Value::Null)))
}
