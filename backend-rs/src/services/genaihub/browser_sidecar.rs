//! Headless Entra ID sign-in via the Node Playwright sidecar
//! (`sidecar/aad-browser/login.mjs`), replacing `entra_browser.py`.
//!
//! Protocol (stdio, UTF-8, NDJSON):
//! - stdin line 1: `{"verification_uri","user_code","username","password","totp_secret","timeout_s","channel","debug_dir"}`
//! - stdin later: `{"cmd":"stop"}` once the backend already has the token
//! - stdout: `{"event":"step",...}` | `{"event":"done","reason":...}` | `{"event":"error","code":...,"message":...}`
//! - stderr: logs only (forwarded to tracing)

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use super::errors::GenaihubAuthError;
use super::oauth::BrowserJob;

/// Same text as the Python `PLAYWRIGHT_MISSING` error.
pub const PLAYWRIGHT_MISSING_MESSAGE: &str = "运行环境未安装 Playwright（pip install -r requirements-aad-browser.txt）";

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Node executable: `AIDBQUERY_NODE`, else `node` on PATH.
pub fn node_executable() -> String {
    env_nonempty("AIDBQUERY_NODE").unwrap_or_else(|| "node".to_string())
}

/// Sidecar script: `AIDBQUERY_AAD_SIDECAR`, else `<exe dir>/sidecar/aad-browser/login.mjs`.
pub fn script_path() -> PathBuf {
    if let Some(p) = env_nonempty("AIDBQUERY_AAD_SIDECAR") {
        return PathBuf::from(p);
    }
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join("sidecar").join("aad-browser").join("login.mjs")
}

fn missing() -> GenaihubAuthError {
    GenaihubAuthError::new("PLAYWRIGHT_MISSING", PLAYWRIGHT_MISSING_MESSAGE)
}

fn browser_error(detail: &str) -> GenaihubAuthError {
    GenaihubAuthError::new(
        "BROWSER_ERROR",
        format!("浏览器自动登录出错：{}", crate::util::pystr::py_head(detail, 300)),
    )
}

pub(crate) async fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}

/// Drive the device-login page until AAD confirms sign-in.
pub async fn run(job: BrowserJob, mut done: watch::Receiver<bool>) -> Result<(), GenaihubAuthError> {
    if job.username.is_empty() || job.password.is_empty() {
        return Err(GenaihubAuthError::new("CONFIG", "未配置账号或密码"));
    }
    let script = script_path();
    if !script.is_file() {
        tracing::warn!("aad-browser sidecar script not found: {}", script.display());
        return Err(missing());
    }
    let node = node_executable();
    let mut child = match Command::new(&node)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("cannot start node ({node}): {e}");
            return Err(missing());
        }
    };

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!("{line}");
            }
        });
    }

    let request = json!({
        "verification_uri": job.verification_uri,
        "user_code": job.user_code,
        "username": job.username,
        "password": job.password,
        "totp_secret": job.totp_secret,
        "timeout_s": job.timeout_s,
        "channel": Value::Null,
        "debug_dir": Value::Null,
    });
    if let Some(w) = stdin.as_mut() {
        let line = format!("{}\n", crate::json::dumps(&request, crate::json::RESPONSE));
        if let Err(e) = w.write_all(line.as_bytes()).await {
            kill_tree(&mut child).await;
            return Err(browser_error(&e.to_string()));
        }
        let _ = w.flush().await;
    }

    let mut lines = BufReader::new(stdout).lines();
    let mut stop_deadline: Option<tokio::time::Instant> = None;
    let mut outcome: Option<Result<(), GenaihubAuthError>> = None;
    loop {
        let stop_requested = stop_deadline.is_none() && *done.borrow();
        if stop_requested {
            if let Some(w) = stdin.as_mut() {
                let _ = w.write_all(b"{\"cmd\":\"stop\"}\n").await;
                let _ = w.flush().await;
            }
            stop_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(15));
        }
        let deadline_sleep = async {
            match stop_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let Ok(Value::Object(ev)) = serde_json::from_str::<Value>(&line) else {
                            tracing::info!("aad-browser: {line}");
                            continue;
                        };
                        match ev.get("event").and_then(Value::as_str) {
                            Some("step") => {
                                let g = |k: &str| ev.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let (name, host, note) = (g("name"), g("host"), g("note"));
                                tracing::info!("genaihub browser step={name} host={host} {note}");
                            }
                            Some("done") => {
                                let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                tracing::info!("genaihub browser done reason={reason}");
                                outcome = Some(Ok(()));
                                break;
                            }
                            Some("error") => {
                                let code = ev.get("code").and_then(Value::as_str).unwrap_or("BROWSER_ERROR");
                                let message = ev.get("message").and_then(Value::as_str).unwrap_or("");
                                outcome = Some(Err(GenaihubAuthError::new(code, message)));
                                break;
                            }
                            _ => {}
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        outcome = Some(Err(browser_error(&e.to_string())));
                        break;
                    }
                }
            }
            changed = done.changed(), if stop_deadline.is_none() => {
                if changed.is_err() {
                    // Sender dropped: treat as stop.
                    stop_deadline = Some(tokio::time::Instant::now());
                    if let Some(w) = stdin.as_mut() {
                        let _ = w.write_all(b"{\"cmd\":\"stop\"}\n").await;
                    }
                    stop_deadline = Some(stop_deadline.unwrap() + Duration::from_secs(15));
                }
            }
            _ = deadline_sleep => {
                tracing::warn!("aad-browser sidecar did not stop within 15s, killing");
                kill_tree(&mut child).await;
                return Ok(());
            }
        }
    }
    drop(stdin);
    match tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
        Ok(Ok(status)) => {
            if outcome.is_none() {
                outcome = Some(Err(browser_error(&format!("sidecar exited without result ({status})"))));
            }
        }
        _ => {
            kill_tree(&mut child).await;
            if outcome.is_none() {
                outcome = Some(Err(browser_error("sidecar exited without result")));
            }
        }
    }
    outcome.unwrap()
}
