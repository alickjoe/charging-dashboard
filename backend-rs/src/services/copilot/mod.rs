//! GitHub Copilot provider: GitHub device-flow sign-in and the Copilot SDK
//! sidecar (`sidecar/copilot/bridge.mjs`). See docs/specs/github-copilot-provider.en.md.

pub mod auth;
pub mod device;
pub mod sidecar;

use std::path::PathBuf;

use serde_json::{Value, json};

pub const PROVIDER: &str = "github_copilot";

/// Public client ID of the aidbquery GitHub OAuth App (device flow enabled).
const DEFAULT_CLIENT_ID: &str = "Ov23liny1IZZq64PF6RM";

pub fn client_id() -> String {
    std::env::var("AIDBQUERY_GITHUB_CLIENT_ID")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string())
}

/// Copilot runtime state lives next to config.db, isolated from the user's `~/.copilot`.
pub fn home_dir() -> PathBuf {
    crate::store::db_dir().join("copilot")
}

pub fn is_copilot(cfg: &serde_json::Map<String, Value>) -> bool {
    cfg.get("provider").and_then(Value::as_str) == Some(PROVIDER)
}

/// Failure of a sign-in or sidecar call; `code` is stable and shown to the user.
#[derive(Debug, Clone)]
pub struct CopilotError {
    pub code: String,
    pub message: String,
    /// HTTP status reported by the Copilot API, when known.
    pub status: Option<u16>,
}

impl CopilotError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.to_string(), message: message.into(), status: None }
    }

    /// Text for the UI; well-known codes get an actionable hint.
    pub fn user_message(&self) -> String {
        let hint = match self.code.as_str() {
            "LOGIN_REQUIRED" | "AUTHENTICATION" => "GitHub 登录已失效，请在 AI 配置页重新登录 GitHub Copilot",
            "AUTHORIZATION" | "POLICY" => "该 GitHub 账号无权使用此模型或 Copilot 已被组织策略禁用，请联系组织管理员",
            "QUOTA" => "Copilot 额度已用尽，请在 GitHub 查看用量或联系管理员",
            "RATE_LIMIT" => "Copilot 请求过于频繁，请稍后再试",
            "NODE_TOO_OLD" => "本机 Node.js 版本过低，GitHub Copilot 需要 Node.js 20.19 / 22.12 及以上",
            "SIDECAR_MISSING" => "GitHub Copilot 组件未安装完整，请重新安装 aidbquery",
            "TIMEOUT" => "GitHub Copilot 请求超时",
            _ => "",
        };
        if hint.is_empty() { format!("[{}] {}", self.code, self.message) } else { format!("{hint}（{}）", self.message) }
    }

    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "message": self.user_message()})
    }
}

impl std::fmt::Display for CopilotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

#[derive(Default)]
pub struct CopilotState {
    pub logins: device::LoginStore,
}
