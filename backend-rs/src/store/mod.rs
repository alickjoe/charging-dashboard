//! SQLite configuration store (port of `app/sqlite_store.py`).
//!
//! One connection per operation (like Python), executed on the blocking pool.

pub mod crypto;
mod ddl;

use std::path::PathBuf;
use std::sync::OnceLock;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Map, Value, json};

use crate::json as pj;

pub type Row = Map<String, Value>;

static DB_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn db_dir() -> PathBuf {
    match std::env::var("DATA_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("data"),
    }
}

pub fn db_path() -> &'static PathBuf {
    DB_PATH.get_or_init(|| db_dir().join("config.db"))
}

fn conn() -> rusqlite::Result<Connection> {
    let path = db_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    c.execute_batch("PRAGMA foreign_keys=ON")?;
    Ok(c)
}

/// Run a blocking store operation on the blocking thread pool.
pub async fn run<T, F>(f: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let c = conn()?;
        f(&c)
    })
    .await?
    .map_err(anyhow::Error::from)
}

fn value_of(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => pj::float(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn row_to_map(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let stmt = r.as_ref();
    let mut m = Map::new();
    for i in 0..stmt.column_count() {
        m.insert(stmt.column_name(i)?.to_string(), value_of(r.get_ref(i)?));
    }
    Ok(m)
}

pub fn query_rows(c: &Connection, sql: &str, params: &[SqlParam]) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = c.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(params.iter()), row_to_map)?;
    rows.collect()
}

pub fn query_one(c: &Connection, sql: &str, params: &[SqlParam]) -> rusqlite::Result<Option<Row>> {
    let mut stmt = c.prepare(sql)?;
    stmt.query_row(params_from_iter(params.iter()), row_to_map).optional()
}

fn exec(c: &Connection, sql: &str, params: &[SqlParam]) -> rusqlite::Result<usize> {
    c.execute(sql, params_from_iter(params.iter()))
}

/// Dynamically typed SQL parameter (Python value passed to sqlite3).
#[derive(Clone, Debug)]
pub enum SqlParam {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

impl rusqlite::ToSql for SqlParam {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value as SV};
        Ok(ToSqlOutput::Owned(match self {
            SqlParam::Null => SV::Null,
            SqlParam::Int(i) => SV::Integer(*i),
            SqlParam::Real(f) => SV::Real(*f),
            SqlParam::Text(s) => SV::Text(s.clone()),
        }))
    }
}

impl From<&Value> for SqlParam {
    fn from(v: &Value) -> Self {
        match v {
            Value::Null => SqlParam::Null,
            Value::Bool(b) => SqlParam::Int(*b as i64),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    SqlParam::Int(i)
                } else {
                    SqlParam::Real(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => SqlParam::Text(s.clone()),
            other => SqlParam::Text(other.to_string()),
        }
    }
}

impl From<&str> for SqlParam {
    fn from(s: &str) -> Self {
        SqlParam::Text(s.to_string())
    }
}
impl From<String> for SqlParam {
    fn from(s: String) -> Self {
        SqlParam::Text(s)
    }
}
impl From<i64> for SqlParam {
    fn from(i: i64) -> Self {
        SqlParam::Int(i)
    }
}
impl From<Option<String>> for SqlParam {
    fn from(s: Option<String>) -> Self {
        s.map(SqlParam::Text).unwrap_or(SqlParam::Null)
    }
}

fn p(v: impl Into<SqlParam>) -> SqlParam {
    v.into()
}

/// Bind named parameters (`:name`) from an ordered map.
fn named(sql: &str, data: &Row, names: &[&str]) -> (String, Vec<SqlParam>) {
    let mut out = sql.to_string();
    let mut params = Vec::new();
    for (i, n) in names.iter().enumerate() {
        out = replace_named(&out, n, &format!("?{}", i + 1));
        params.push(data.get(*n).map(SqlParam::from).unwrap_or(SqlParam::Null));
    }
    (out, params)
}

fn replace_named(sql: &str, name: &str, with: &str) -> String {
    let pat = format!(":{name}");
    let mut out = String::new();
    let mut rest = sql;
    while let Some(pos) = rest.find(&pat) {
        let after = &rest[pos + pat.len()..];
        let boundary = after.chars().next().map(|c| !(c.is_alphanumeric() || c == '_')).unwrap_or(true);
        out.push_str(&rest[..pos]);
        if boundary {
            out.push_str(with);
        } else {
            out.push_str(&pat);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub fn s(row: &Row, k: &str) -> String {
    match row.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

pub fn opt_s(row: &Row, k: &str) -> Option<String> {
    match row.get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

pub fn i(row: &Row, k: &str) -> i64 {
    match row.get(k) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

// ─── init / migrations ────────────────────────────────────────────────

pub async fn init_db() -> anyhow::Result<()> {
    run(|c| {
        c.execute_batch(ddl::DDL)?;
        migrate_legacy_secrets()?;
        let _ = c.execute("ALTER TABLE conversation_messages ADD COLUMN skill_ids TEXT NOT NULL DEFAULT '[]'", []);
        let _ = c.execute("ALTER TABLE conversations ADD COLUMN connection_schemas TEXT NOT NULL DEFAULT '[]'", []);
        if c.execute("ALTER TABLE conversations ADD COLUMN skill_ids TEXT NOT NULL DEFAULT '[]'", []).is_ok() {
            backfill_conversation_skill_ids(c)?;
        }
        for stmt in [
            "ALTER TABLE db_connections ADD COLUMN tunnel_mode INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE db_connections ADD COLUMN tunnel_path TEXT NOT NULL DEFAULT '/pgwss'",
            "ALTER TABLE db_connections ADD COLUMN tunnel_port INTEGER NOT NULL DEFAULT 443",
            "ALTER TABLE db_connections ADD COLUMN tunnel_auth_user TEXT",
            "ALTER TABLE db_connections ADD COLUMN tunnel_auth_password TEXT",
            "ALTER TABLE llm_configs ADD COLUMN provider TEXT NOT NULL DEFAULT 'openai_compatible'",
            "ALTER TABLE llm_configs ADD COLUMN genaihub_env TEXT",
            "ALTER TABLE llm_configs ADD COLUMN auth_mode TEXT",
            "ALTER TABLE llm_configs ADD COLUMN aad_username TEXT",
            "ALTER TABLE llm_configs ADD COLUMN aad_password TEXT",
            "ALTER TABLE llm_configs ADD COLUMN aad_totp_secret TEXT",
            "ALTER TABLE llm_configs ADD COLUMN genaihub_tier TEXT",
            "ALTER TABLE llm_configs ADD COLUMN github_login TEXT",
            "ALTER TABLE llm_configs ADD COLUMN github_refresh_token TEXT",
            "ALTER TABLE llm_configs ADD COLUMN github_token_expires_at REAL",
        ] {
            let _ = c.execute(stmt, []);
        }
        Ok(())
    })
    .await?;
    tracing::info!("SQLite database initialized at {}", db_path().display());
    Ok(())
}

fn migrate_legacy_secrets() -> rusqlite::Result<()> {
    let c = conn()?;
    for (table, column) in [("db_connections", "password"), ("llm_configs", "api_key")] {
        let rows = query_rows(&c, &format!("SELECT id, {column} FROM {table}"), &[])?;
        for r in rows {
            let value = s(&r, column);
            if let Some(enc) = crypto::migrate_value(&value) {
                exec(&c, &format!("UPDATE {table} SET {column} = ? WHERE id = ?"), &[p(enc), p(i(&r, "id"))])?;
            }
        }
    }
    Ok(())
}

/// `_parse_skill_ids`: ints only (no bools), de-duplicated in first-seen order.
pub fn parse_skill_ids(raw: Option<&Value>) -> Vec<i64> {
    let Some(Value::String(raw)) = raw else { return vec![] };
    if raw.is_empty() {
        return vec![];
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else { return vec![] };
    let mut out = Vec::new();
    for item in items {
        if let Value::Number(n) = item {
            if let Some(v) = n.as_i64() {
                if !n.to_string().contains(['.', 'e', 'E']) && !out.contains(&v) {
                    out.push(v);
                }
            }
        }
    }
    out
}

pub fn ids_json(ids: &[i64]) -> String {
    pj::dumps(&json!(ids), pj::SPACED_ASCII)
}

fn skill_union(c: &Connection, conversation_id: i64) -> rusqlite::Result<Vec<i64>> {
    let rows = query_rows(
        c,
        "SELECT skill_ids FROM conversation_messages WHERE conversation_id = ? AND skill_ids != '[]'",
        &[p(conversation_id)],
    )?;
    let mut set = std::collections::BTreeSet::new();
    for r in rows {
        set.extend(parse_skill_ids(r.get("skill_ids")));
    }
    Ok(set.into_iter().collect())
}

fn backfill_conversation_skill_ids(c: &Connection) -> rusqlite::Result<()> {
    let rows = query_rows(c, "SELECT id FROM conversations", &[])?;
    for r in rows {
        let cid = i(&r, "id");
        let latest = query_one(
            c,
            "SELECT skill_ids FROM conversation_messages WHERE conversation_id = ? ORDER BY id DESC LIMIT 1",
            &[p(cid)],
        )?;
        let bound = latest.map(|l| parse_skill_ids(l.get("skill_ids"))).unwrap_or_default();
        exec(c, "UPDATE conversations SET skill_ids = ? WHERE id = ?", &[p(ids_json(&bound)), p(cid)])?;
    }
    Ok(())
}

// ─── ConnectionStore ─────────────────────────────────────────────────

pub mod connections {
    use super::*;

    pub async fn list_all() -> anyhow::Result<Vec<Row>> {
        run(|c| query_rows(c, "SELECT * FROM db_connections ORDER BY created_at DESC", &[])).await
    }

    pub async fn get_by_name(name: &str) -> anyhow::Result<Option<Row>> {
        let name = name.to_string();
        run(move |c| query_one(c, "SELECT * FROM db_connections WHERE name = ?", &[p(name)])).await
    }

    pub async fn create(mut data: Row) -> anyhow::Result<Row> {
        let pw = s(&data, "password");
        data.insert("password".into(), json!(crypto::encrypt(&pw)));
        for (k, d) in [("tunnel_mode", json!(0)), ("tunnel_path", json!("/pgwss")), ("tunnel_port", json!(443)), ("tunnel_auth_user", Value::Null)] {
            data.entry(k.to_string()).or_insert(d);
        }
        let tap = opt_s(&data, "tunnel_auth_password").filter(|t| !t.is_empty());
        data.insert("tunnel_auth_password".into(), tap.map(|t| json!(crypto::encrypt(&t))).unwrap_or(Value::Null));
        run(move |c| {
            let (sql, params) = named(
                "INSERT INTO db_connections
                       (name, label, host, port, database, username, password,
                        ssl_mode, pool_min, pool_max, pool_idle, query_timeout,
                        tunnel_mode, tunnel_path, tunnel_port,
                        tunnel_auth_user, tunnel_auth_password)
                       VALUES (:name, :label, :host, :port, :database, :username, :password,
                               :ssl_mode, :pool_min, :pool_max, :pool_idle, :query_timeout,
                               :tunnel_mode, :tunnel_path, :tunnel_port,
                               :tunnel_auth_user, :tunnel_auth_password)",
                &data,
                &[
                    "name", "label", "host", "port", "database", "username", "password", "ssl_mode", "pool_min",
                    "pool_max", "pool_idle", "query_timeout", "tunnel_mode", "tunnel_path", "tunnel_port",
                    "tunnel_auth_user", "tunnel_auth_password",
                ],
            );
            exec(c, &sql, &params)?;
            Ok(query_one(c, "SELECT * FROM db_connections WHERE name = ?", &[p(s(&data, "name"))])?.unwrap_or_default())
        })
        .await
    }

    pub async fn update(name: &str, data: Row) -> anyhow::Result<Option<Row>> {
        let name = name.to_string();
        run(move |c| {
            let Some(existing) = query_one(c, "SELECT * FROM db_connections WHERE name = ?", &[p(name.clone())])? else {
                return Ok(None);
            };
            let mut merged = existing.clone();
            for (k, v) in &data {
                if !v.is_null() {
                    merged.insert(k.clone(), v.clone());
                }
            }
            match data.get("password") {
                Some(Value::String(pw)) => {
                    merged.insert("password".into(), json!(crypto::encrypt(pw)));
                }
                _ => {
                    merged.insert("password".into(), existing.get("password").cloned().unwrap_or(Value::Null));
                }
            }
            if truthy(data.get("tunnel_auth_password")) {
                let t = s(&data, "tunnel_auth_password");
                merged.insert("tunnel_auth_password".into(), json!(crypto::encrypt(&t)));
            } else {
                merged.insert(
                    "tunnel_auth_password".into(),
                    existing.get("tunnel_auth_password").cloned().unwrap_or(Value::Null),
                );
            }
            merged.insert("name".into(), json!(name));
            let (sql, params) = named(
                "UPDATE db_connections SET
                       label=:label, host=:host, port=:port, database=:database,
                       username=:username, password=:password, ssl_mode=:ssl_mode,
                       pool_min=:pool_min, pool_max=:pool_max, pool_idle=:pool_idle,
                       query_timeout=:query_timeout, updated_at=datetime('now'),
                       tunnel_mode=:tunnel_mode, tunnel_path=:tunnel_path,
                       tunnel_port=:tunnel_port, tunnel_auth_user=:tunnel_auth_user,
                       tunnel_auth_password=:tunnel_auth_password
                       WHERE name=:name",
                &merged,
                &[
                    "label", "host", "port", "database", "username", "password", "ssl_mode", "pool_min", "pool_max",
                    "pool_idle", "query_timeout", "tunnel_mode", "tunnel_path", "tunnel_port", "tunnel_auth_user",
                    "tunnel_auth_password", "name",
                ],
            );
            exec(c, &sql, &params)?;
            query_one(c, "SELECT * FROM db_connections WHERE name = ?", &[p(name)])
        })
        .await
    }

    pub async fn delete(name: &str) -> anyhow::Result<bool> {
        let name = name.to_string();
        run(move |c| Ok(exec(c, "DELETE FROM db_connections WHERE name = ?", &[p(name)])? > 0)).await
    }

    pub fn decrypt_password(mut row: Row) -> Row {
        if let Some(Value::String(pw)) = row.get("password") {
            let d = crypto::decrypt(pw);
            row.insert("password".into(), json!(d));
        }
        if truthy(row.get("tunnel_auth_password")) {
            if let Some(Value::String(t)) = row.get("tunnel_auth_password") {
                let d = crypto::decrypt(t);
                row.insert("tunnel_auth_password".into(), json!(d));
            }
        }
        row
    }
}

// ─── LLMConfigStore ──────────────────────────────────────────────────

pub mod llm_configs {
    use super::*;

    const SECRET_FIELDS: [&str; 2] = ["aad_password", "aad_totp_secret"];

    pub async fn list_all() -> anyhow::Result<Vec<Row>> {
        run(|c| query_rows(c, "SELECT * FROM llm_configs ORDER BY created_at DESC", &[])).await
    }

    pub async fn get_by_id(id: i64) -> anyhow::Result<Option<Row>> {
        run(move |c| query_one(c, "SELECT * FROM llm_configs WHERE id = ?", &[p(id)])).await
    }

    pub async fn get_default() -> anyhow::Result<Option<Row>> {
        run(|c| query_one(c, "SELECT * FROM llm_configs WHERE is_default = 1 LIMIT 1", &[])).await
    }

    pub async fn create(mut data: Row) -> anyhow::Result<Row> {
        let key = s(&data, "api_key");
        data.insert("api_key".into(), json!(crypto::encrypt(&key)));
        for f in SECRET_FIELDS {
            let v = if truthy(data.get(f)) { json!(crypto::encrypt(&s(&data, f))) } else { Value::Null };
            data.insert(f.into(), v);
        }
        for f in ["provider", "genaihub_env", "auth_mode", "aad_username", "genaihub_tier", "github_login"] {
            data.entry(f.to_string()).or_insert(Value::Null);
        }
        if !truthy(data.get("provider")) {
            data.insert("provider".into(), json!("openai_compatible"));
        }
        run(move |c| {
            if truthy(data.get("is_default")) {
                exec(c, "UPDATE llm_configs SET is_default = 0", &[])?;
            }
            let (sql, params) = named(
                "INSERT INTO llm_configs
                       (name, api_base, api_key, model, temperature, max_tokens, is_default,
                        provider, genaihub_env, auth_mode, aad_username, aad_password, aad_totp_secret,
                        genaihub_tier, github_login)
                       VALUES (:name, :api_base, :api_key, :model, :temperature, :max_tokens, :is_default,
                        :provider, :genaihub_env, :auth_mode, :aad_username, :aad_password, :aad_totp_secret,
                        :genaihub_tier, :github_login)",
                &data,
                &[
                    "name", "api_base", "api_key", "model", "temperature", "max_tokens", "is_default", "provider",
                    "genaihub_env", "auth_mode", "aad_username", "aad_password", "aad_totp_secret", "genaihub_tier",
                    "github_login",
                ],
            );
            exec(c, &sql, &params)?;
            Ok(query_one(c, "SELECT * FROM llm_configs WHERE name = ?", &[p(s(&data, "name"))])?.unwrap_or_default())
        })
        .await
    }

    pub async fn update(id: i64, data: Row) -> anyhow::Result<Option<Row>> {
        run(move |c| {
            let Some(existing) = query_one(c, "SELECT * FROM llm_configs WHERE id = ?", &[p(id)])? else {
                return Ok(None);
            };
            let mut merged = existing.clone();
            for (k, v) in &data {
                if !v.is_null() {
                    merged.insert(k.clone(), v.clone());
                }
            }
            match data.get("api_key") {
                Some(Value::String(k)) => {
                    merged.insert("api_key".into(), json!(crypto::encrypt(k)));
                }
                _ => {
                    merged.insert("api_key".into(), existing.get("api_key").cloned().unwrap_or(Value::Null));
                }
            }
            for f in SECRET_FIELDS {
                if truthy(data.get(f)) {
                    merged.insert(f.into(), json!(crypto::encrypt(&s(&data, f))));
                } else {
                    merged.insert(f.into(), existing.get(f).cloned().unwrap_or(Value::Null));
                }
            }
            if truthy(data.get("clear_totp_secret")) {
                merged.insert("aad_totp_secret".into(), Value::Null);
            }
            if truthy(merged.get("is_default")) {
                exec(c, "UPDATE llm_configs SET is_default = 0 WHERE id != ?", &[p(id)])?;
            }
            merged.insert("id".into(), json!(id));
            let (sql, params) = named(
                "UPDATE llm_configs SET
                       name=:name, api_base=:api_base, api_key=:api_key,
                       model=:model, temperature=:temperature,
                       max_tokens=:max_tokens, is_default=:is_default,
                       provider=:provider, genaihub_env=:genaihub_env, auth_mode=:auth_mode,
                       aad_username=:aad_username, aad_password=:aad_password,
                       aad_totp_secret=:aad_totp_secret, genaihub_tier=:genaihub_tier,
                       github_login=:github_login,
                       updated_at=datetime('now')
                       WHERE id=:id",
                &merged,
                &[
                    "name", "api_base", "api_key", "model", "temperature", "max_tokens", "is_default", "provider",
                    "genaihub_env", "auth_mode", "aad_username", "aad_password", "aad_totp_secret", "genaihub_tier",
                    "github_login", "id",
                ],
            );
            exec(c, &sql, &params)?;
            query_one(c, "SELECT * FROM llm_configs WHERE id = ?", &[p(id)])
        })
        .await
    }

    pub async fn delete(id: i64) -> anyhow::Result<bool> {
        run(move |c| Ok(exec(c, "DELETE FROM llm_configs WHERE id = ?", &[p(id)])? > 0)).await
    }

    /// Store a GitHub Copilot token set (access and refresh tokens encrypted);
    /// an empty `access` clears it. `login: None` keeps the stored login.
    pub async fn set_copilot_tokens(
        id: i64,
        access: &str,
        refresh: Option<&str>,
        expires_at: Option<f64>,
        login: Option<&str>,
    ) -> anyhow::Result<()> {
        let access = crypto::encrypt(access);
        let refresh = refresh.filter(|r| !r.is_empty()).map(crypto::encrypt);
        let login = login.map(str::to_string);
        run(move |c| {
            c.execute(
                "UPDATE llm_configs SET api_key = ?1, github_refresh_token = ?2, github_token_expires_at = ?3,
                        github_login = COALESCE(?4, github_login), updated_at = datetime('now')
                 WHERE id = ?5",
                rusqlite::params![access, refresh, expires_at, login, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Drop a stale Copilot refresh token after the config switched provider.
    pub async fn clear_copilot_refresh(id: i64) -> anyhow::Result<()> {
        run(move |c| {
            c.execute(
                "UPDATE llm_configs SET github_refresh_token = NULL, github_token_expires_at = NULL WHERE id = ?1",
                rusqlite::params![id],
            )?;
            Ok(())
        })
        .await
    }

    pub fn decrypt_api_key(mut row: Row) -> Row {
        if let Some(Value::String(k)) = row.get("api_key") {
            let d = crypto::decrypt(k);
            row.insert("api_key".into(), json!(d));
        }
        for f in SECRET_FIELDS.into_iter().chain(["github_refresh_token"]) {
            if truthy(row.get(f)) {
                if let Some(Value::String(v)) = row.get(f) {
                    let d = crypto::decrypt(v);
                    row.insert(f.into(), json!(d));
                }
            }
        }
        row
    }

    pub fn mask_api_key(key: &str) -> String {
        let n = key.chars().count();
        if key.is_empty() || n < 8 {
            return "***".into();
        }
        let head: String = key.chars().take(3).collect();
        let tail: String = key.chars().skip(n - 4).collect();
        format!("{head}...{tail}")
    }
}

// ─── AadTokenCacheStore ──────────────────────────────────────────────

pub mod aad_tokens {
    use super::*;

    pub async fn get(key: &str) -> anyhow::Result<Option<Row>> {
        let key = key.to_string();
        let row = run(move |c| query_one(c, "SELECT * FROM aad_token_cache WHERE cache_key = ?", &[p(key)])).await?;
        Ok(row.map(|mut r| {
            let d = crypto::decrypt(&s(&r, "refresh_token"));
            r.insert("refresh_token".into(), json!(d));
            r
        }))
    }

    pub async fn put(key: &str, refresh_token: &str, account: &str) -> anyhow::Result<()> {
        let enc = crypto::encrypt(refresh_token);
        let (key, account) = (key.to_string(), account.to_string());
        run(move |c| {
            exec(
                c,
                "INSERT INTO aad_token_cache (cache_key, refresh_token, account, updated_at)
                       VALUES (?, ?, ?, datetime('now'))
                       ON CONFLICT(cache_key) DO UPDATE SET
                         refresh_token=excluded.refresh_token,
                         account=excluded.account,
                         updated_at=excluded.updated_at",
                &[p(key), p(enc), p(account)],
            )
            .map(|_| ())
        })
        .await
    }

    pub async fn delete(key: &str) -> anyhow::Result<()> {
        let key = key.to_string();
        run(move |c| exec(c, "DELETE FROM aad_token_cache WHERE cache_key = ?", &[p(key)]).map(|_| ())).await
    }
}

// ─── AnnotationStore ─────────────────────────────────────────────────

pub mod annotations {
    use super::*;

    pub async fn list_by_connection(conn_name: &str) -> anyhow::Result<Vec<Row>> {
        let n = conn_name.to_string();
        run(move |c| {
            query_rows(
                c,
                "SELECT * FROM business_annotations WHERE connection_name = ? ORDER BY table_name, column_name",
                &[p(n)],
            )
        })
        .await
    }

    pub async fn upsert(conn_name: &str, table: &str, column: Option<String>, annotation: &str) -> anyhow::Result<Row> {
        let (n, t, a) = (conn_name.to_string(), table.to_string(), annotation.to_string());
        run(move |c| {
            exec(
                c,
                "INSERT INTO business_annotations
                       (connection_name, table_name, column_name, annotation)
                       VALUES (?, ?, ?, ?)
                       ON CONFLICT(connection_name, table_name, COALESCE(column_name, ''))
                       DO UPDATE SET annotation = excluded.annotation,
                                     updated_at = datetime('now')",
                &[p(n.clone()), p(t.clone()), p(column.clone()), p(a)],
            )?;
            Ok(query_one(
                c,
                "SELECT * FROM business_annotations WHERE connection_name = ? AND table_name = ? AND column_name IS ?",
                &[p(n), p(t), p(column)],
            )?
            .unwrap_or_default())
        })
        .await
    }

    pub async fn delete(conn_name: &str, table: &str, column: Option<String>) -> anyhow::Result<bool> {
        let (n, t) = (conn_name.to_string(), table.to_string());
        run(move |c| {
            Ok(exec(
                c,
                "DELETE FROM business_annotations WHERE connection_name = ? AND table_name = ? AND column_name IS ?",
                &[p(n), p(t), p(column)],
            )? > 0)
        })
        .await
    }
}

// ─── ConversationStore ───────────────────────────────────────────────

pub mod conversations {
    use super::*;

    pub fn parse_connection_schemas(raw: Option<&Value>) -> Value {
        match raw {
            Some(Value::String(s)) if !s.is_empty() => match serde_json::from_str::<Value>(s) {
                Ok(Value::Array(a)) => Value::Array(a),
                _ => json!([]),
            },
            _ => json!([]),
        }
    }

    pub async fn create(
        connection_name: &str,
        llm_config_id: i64,
        title: &str,
        connection_schemas: String,
        skill_ids: String,
    ) -> anyhow::Result<Row> {
        let (n, t) = (connection_name.to_string(), title.to_string());
        run(move |c| {
            exec(
                c,
                "INSERT INTO conversations (title, connection_name, llm_config_id, connection_schemas, skill_ids) VALUES (?, ?, ?, ?, ?)",
                &[p(t), p(n), p(llm_config_id), p(connection_schemas), p(skill_ids)],
            )?;
            Ok(query_one(c, "SELECT * FROM conversations WHERE id = last_insert_rowid()", &[])?.unwrap_or_default())
        })
        .await
    }

    pub async fn list_all() -> anyhow::Result<Vec<Row>> {
        run(|c| {
            let mut results = query_rows(
                c,
                "SELECT c.*, COUNT(CASE WHEN cm.role = 'user' THEN 1 END) as message_count
                       FROM conversations c
                       LEFT JOIN conversation_messages cm ON cm.conversation_id = c.id
                       GROUP BY c.id
                       ORDER BY c.updated_at DESC",
                &[],
            )?;
            for r in results.iter_mut() {
                let cs = parse_connection_schemas(r.get("connection_schemas"));
                r.insert("connection_schemas".into(), cs);
            }
            let ids: Vec<i64> = results.iter().map(|r| i(r, "id")).collect();
            let mut skill_map: std::collections::HashMap<i64, std::collections::BTreeSet<i64>> = Default::default();
            if !ids.is_empty() {
                let placeholders = vec!["?"; ids.len()].join(",");
                let params: Vec<SqlParam> = ids.iter().map(|x| p(*x)).collect();
                let rows = query_rows(
                    c,
                    &format!(
                        "SELECT conversation_id, skill_ids
                            FROM conversation_messages
                            WHERE conversation_id IN ({placeholders})
                            AND skill_ids != '[]'"
                    ),
                    &params,
                )?;
                for sr in rows {
                    let cid = i(&sr, "conversation_id");
                    if let Some(Value::String(raw)) = sr.get("skill_ids") {
                        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
                            let set = skill_map.entry(cid).or_default();
                            for it in items {
                                if let Some(v) = it.as_i64() {
                                    set.insert(v);
                                }
                            }
                        }
                    }
                }
            }
            for r in results.iter_mut() {
                let bound = parse_skill_ids(r.get("skill_ids"));
                r.insert("bound_skill_ids".into(), json!(bound));
                let union: Vec<i64> = skill_map.get(&i(r, "id")).map(|s| s.iter().copied().collect()).unwrap_or_default();
                r.insert("skill_ids".into(), json!(union));
            }
            Ok(results)
        })
        .await
    }

    pub async fn get_by_id(id: i64) -> anyhow::Result<Option<Row>> {
        run(move |c| {
            let Some(mut result) = query_one(c, "SELECT * FROM conversations WHERE id = ?", &[p(id)])? else {
                return Ok(None);
            };
            let bound = parse_skill_ids(result.get("skill_ids"));
            result.insert("bound_skill_ids".into(), json!(bound));
            result.insert("skill_ids".into(), json!(skill_union(c, id)?));
            let cs = parse_connection_schemas(result.get("connection_schemas"));
            result.insert("connection_schemas".into(), cs);
            let msgs = query_rows(
                c,
                "SELECT * FROM conversation_messages WHERE conversation_id = ? ORDER BY id ASC",
                &[p(id)],
            )?;
            result.insert("messages".into(), Value::Array(msgs.into_iter().map(Value::Object).collect()));
            Ok(Some(result))
        })
        .await
    }

    pub async fn delete(id: i64) -> anyhow::Result<bool> {
        run(move |c| {
            exec(c, "DELETE FROM conversation_messages WHERE conversation_id = ?", &[p(id)])?;
            Ok(exec(c, "DELETE FROM conversations WHERE id = ?", &[p(id)])? > 0)
        })
        .await
    }

    pub async fn update_title(id: i64, title: &str) -> anyhow::Result<Option<Row>> {
        let t = title.to_string();
        run(move |c| {
            exec(c, "UPDATE conversations SET title = ?, updated_at = datetime('now') WHERE id = ?", &[p(t), p(id)])?;
            query_one(c, "SELECT * FROM conversations WHERE id = ?", &[p(id)])
        })
        .await
    }

    pub async fn update_skill_ids(id: i64, skill_ids: String) -> anyhow::Result<Option<Row>> {
        run(move |c| {
            if exec(c, "UPDATE conversations SET skill_ids = ? WHERE id = ?", &[p(skill_ids), p(id)])? == 0 {
                return Ok(None);
            }
            let Some(mut r) = query_one(c, "SELECT * FROM conversations WHERE id = ?", &[p(id)])? else {
                return Ok(None);
            };
            let bound = parse_skill_ids(r.get("skill_ids"));
            r.insert("bound_skill_ids".into(), json!(bound));
            Ok(Some(r))
        })
        .await
    }

    pub async fn remove_skill_id_everywhere(skill_id: i64) -> anyhow::Result<i64> {
        run(move |c| {
            let rows = query_rows(c, "SELECT id, skill_ids FROM conversations", &[])?;
            let mut changed = 0;
            for r in rows {
                let ids = parse_skill_ids(r.get("skill_ids"));
                if !ids.contains(&skill_id) {
                    continue;
                }
                let ids: Vec<i64> = ids.into_iter().filter(|x| *x != skill_id).collect();
                exec(c, "UPDATE conversations SET skill_ids = ? WHERE id = ?", &[p(ids_json(&ids)), p(i(&r, "id"))])?;
                changed += 1;
            }
            Ok(changed)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_message(
        conversation_id: i64,
        role: &str,
        question: &str,
        answer_blocks: String,
        llm_time_ms: Option<f64>,
        raw_messages: String,
        skill_ids: String,
    ) -> anyhow::Result<Row> {
        let (role, q) = (role.to_string(), question.to_string());
        run(move |c| {
            exec(
                c,
                "INSERT INTO conversation_messages
                       (conversation_id, role, question, answer_blocks, llm_time_ms, raw_messages, skill_ids)
                       VALUES (?, ?, ?, ?, ?, ?, ?)",
                &[
                    p(conversation_id),
                    p(role),
                    p(q),
                    p(answer_blocks),
                    llm_time_ms.map(SqlParam::Real).unwrap_or(SqlParam::Null),
                    p(raw_messages),
                    p(skill_ids),
                ],
            )?;
            exec(c, "UPDATE conversations SET updated_at = datetime('now') WHERE id = ?", &[p(conversation_id)])?;
            Ok(query_one(c, "SELECT * FROM conversation_messages WHERE id = last_insert_rowid()", &[])?.unwrap_or_default())
        })
        .await
    }

    /// Returns the parsed `raw_messages` of the latest message (or `[]`).
    /// A JSON parse failure is an error (Python `json.loads` raises).
    pub async fn get_latest_raw_messages(id: i64) -> anyhow::Result<Value> {
        let row = run(move |c| {
            query_one(
                c,
                "SELECT raw_messages FROM conversation_messages WHERE conversation_id = ? ORDER BY id DESC LIMIT 1",
                &[p(id)],
            )
        })
        .await?;
        match row.as_ref().and_then(|r| r.get("raw_messages")) {
            Some(Value::String(s)) if !s.is_empty() => Ok(serde_json::from_str(s)?),
            _ => Ok(json!([])),
        }
    }

    pub async fn get_all_user_questions() -> anyhow::Result<Vec<Row>> {
        run(|c| {
            let rows = query_rows(
                c,
                "SELECT id, question, conversation_id, created_at
                       FROM conversation_messages
                       WHERE role = 'user' AND question != ''
                       ORDER BY created_at DESC",
                &[],
            )?;
            let mut seen = std::collections::HashSet::new();
            Ok(rows.into_iter().filter(|r| seen.insert(s(r, "question"))).collect())
        })
        .await
    }
}

// ─── SavedQueryStore ─────────────────────────────────────────────────

pub mod saved_queries {
    use super::*;

    pub async fn list_by_connection(n: &str) -> anyhow::Result<Vec<Row>> {
        let n = n.to_string();
        run(move |c| query_rows(c, "SELECT * FROM saved_queries WHERE connection_name = ? ORDER BY updated_at DESC", &[p(n)]))
            .await
    }

    pub async fn get_by_id(id: i64) -> anyhow::Result<Option<Row>> {
        run(move |c| query_one(c, "SELECT * FROM saved_queries WHERE id = ?", &[p(id)])).await
    }

    pub async fn create(n: &str, name: &str, sql_text: &str) -> anyhow::Result<Row> {
        let (n, name, sql) = (n.to_string(), name.to_string(), sql_text.to_string());
        run(move |c| {
            exec(c, "INSERT INTO saved_queries (connection_name, name, sql_text) VALUES (?, ?, ?)", &[p(n), p(name), p(sql)])?;
            Ok(query_one(c, "SELECT * FROM saved_queries WHERE id = last_insert_rowid()", &[])?.unwrap_or_default())
        })
        .await
    }

    pub async fn update(id: i64, name: &str, sql_text: &str) -> anyhow::Result<Option<Row>> {
        let (name, sql) = (name.to_string(), sql_text.to_string());
        run(move |c| {
            if query_one(c, "SELECT * FROM saved_queries WHERE id = ?", &[p(id)])?.is_none() {
                return Ok(None);
            }
            exec(
                c,
                "UPDATE saved_queries SET name = ?, sql_text = ?, updated_at = datetime('now') WHERE id = ?",
                &[p(name), p(sql), p(id)],
            )?;
            query_one(c, "SELECT * FROM saved_queries WHERE id = ?", &[p(id)])
        })
        .await
    }

    pub async fn delete(id: i64) -> anyhow::Result<bool> {
        run(move |c| Ok(exec(c, "DELETE FROM saved_queries WHERE id = ?", &[p(id)])? > 0)).await
    }
}

// ─── SkillStore ──────────────────────────────────────────────────────

pub mod skills {
    use super::*;

    pub async fn list_all() -> anyhow::Result<Vec<Row>> {
        run(|c| query_rows(c, "SELECT * FROM skills ORDER BY created_at DESC", &[])).await
    }

    pub async fn get_by_id(id: i64) -> anyhow::Result<Option<Row>> {
        run(move |c| query_one(c, "SELECT * FROM skills WHERE id = ?", &[p(id)])).await
    }

    pub async fn get_by_name(name: &str) -> anyhow::Result<Option<Row>> {
        let n = name.to_string();
        run(move |c| query_one(c, "SELECT * FROM skills WHERE name = ?", &[p(n)])).await
    }

    pub async fn create(data: Row) -> anyhow::Result<Row> {
        run(move |c| {
            let (sql, params) = named(
                "INSERT INTO skills
                       (name, description, system_prompt, user_prompt_template, source_questions)
                       VALUES (:name, :description, :system_prompt, :user_prompt_template, :source_questions)",
                &data,
                &["name", "description", "system_prompt", "user_prompt_template", "source_questions"],
            );
            exec(c, &sql, &params)?;
            Ok(query_one(c, "SELECT * FROM skills WHERE id = last_insert_rowid()", &[])?.unwrap_or_default())
        })
        .await
    }

    pub async fn update(id: i64, data: Row) -> anyhow::Result<Option<Row>> {
        run(move |c| {
            let Some(existing) = query_one(c, "SELECT * FROM skills WHERE id = ?", &[p(id)])? else {
                return Ok(None);
            };
            let mut merged = existing;
            for (k, v) in &data {
                if !v.is_null() {
                    merged.insert(k.clone(), v.clone());
                }
            }
            merged.insert("id".into(), json!(id));
            let (sql, params) = named(
                "UPDATE skills SET
                       name=:name, description=:description,
                       system_prompt=:system_prompt, user_prompt_template=:user_prompt_template,
                       source_questions=:source_questions, updated_at=datetime('now')
                       WHERE id=:id",
                &merged,
                &["name", "description", "system_prompt", "user_prompt_template", "source_questions", "id"],
            );
            exec(c, &sql, &params)?;
            query_one(c, "SELECT * FROM skills WHERE id = ?", &[p(id)])
        })
        .await
    }

    pub async fn delete(id: i64) -> anyhow::Result<bool> {
        run(move |c| Ok(exec(c, "DELETE FROM skills WHERE id = ?", &[p(id)])? > 0)).await
    }

    pub async fn get_by_ids(ids: Vec<i64>) -> anyhow::Result<Vec<Row>> {
        run(move |c| {
            let placeholders = vec!["?"; ids.len()].join(",");
            let params: Vec<SqlParam> = ids.iter().map(|x| p(*x)).collect();
            query_rows(c, &format!("SELECT * FROM skills WHERE id IN ({placeholders})"), &params)
        })
        .await
    }
}

// ─── SettingsStore ───────────────────────────────────────────────────

pub mod settings {
    use super::*;

    pub async fn get_all(prefix: Option<&str>) -> anyhow::Result<Vec<(String, String)>> {
        let prefix = prefix.filter(|s| !s.is_empty()).map(|s| s.to_string());
        run(move |c| {
            let rows = match prefix {
                Some(pf) => query_rows(c, "SELECT key, value FROM app_settings WHERE key LIKE ?", &[p(format!("{pf}%"))])?,
                None => query_rows(c, "SELECT key, value FROM app_settings", &[])?,
            };
            Ok(rows.iter().map(|r| (s(r, "key"), s(r, "value"))).collect())
        })
        .await
    }

    pub async fn upsert_many(mapping: Vec<(String, String)>) -> anyhow::Result<()> {
        if mapping.is_empty() {
            return Ok(());
        }
        run(move |c| {
            for (k, v) in mapping {
                exec(
                    c,
                    "INSERT INTO app_settings (key, value, updated_at)
                       VALUES (?, ?, datetime('now'))
                       ON CONFLICT(key) DO UPDATE SET
                           value = excluded.value,
                           updated_at = datetime('now')",
                    &[p(k), p(v)],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub async fn delete_many(keys: Vec<String>) -> anyhow::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        run(move |c| {
            let placeholders = vec!["?"; keys.len()].join(",");
            let params: Vec<SqlParam> = keys.into_iter().map(SqlParam::Text).collect();
            exec(c, &format!("DELETE FROM app_settings WHERE key IN ({placeholders})"), &params).map(|_| ())
        })
        .await
    }
}
