//! PostgreSQL pools and value conversion (port of `app/database.py`).
//!
//! INTERFACE CONTRACT (used by routes/services owned by other modules):
//! - `Pools::new`, `create_from_rows`, `get`, `is_available`, `insert`,
//!   `destroy`, `rebuild`, `close_all`, `test`, `create_pool_from_row`.
//! - `Pool::fetch(sql, params)`, `Pool::fetch_readonly(sql)`.
//! - `QueryResult { columns, rows }` and `value::PgValue` serializers.
//! - `PgError: Display` renders like `str(asyncpg_exception)`.
//!
//! The pool is a small asyncpg-like implementation: LIFO idle stack,
//! `max_size` semaphore, `min_size` pre-warm, idle reaping after
//! `max_inactive_connection_lifetime`, per-query `command_timeout` and a
//! session reset on release.

pub mod tls;
pub mod value;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore};
use tokio_postgres::types::{FromSql, Format, IsNull, Kind, ToSql, Type, to_sql_checked};
use tokio_postgres::{CancelToken, Client, NoTls};

pub use value::PgValue;

use crate::store::Row;
use crate::tunnel::TunnelManager;

/// Timeout (seconds) for establishing a pool (one SSL attempt / one row).
pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
pub const POOL_TEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Budget for a WSS-tunnelled connection (tunnel probe + pool creation).
pub const TUNNEL_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
/// After a failed on-demand reconnect, return the cached error for this long.
pub const RECONNECT_COOLDOWN: Duration = Duration::from_secs(10);

pub const DIRECT_TIMEOUT_MESSAGE: &str = "连接超时：无法在 10 秒内连接到数据库，请检查网络或主机地址";
pub const TUNNEL_TIMEOUT_MESSAGE: &str =
    "连接超时：经 WSS 隧道在 30 秒内未能完成数据库连接（隧道已建立，可能是网络较慢或数据库无响应），请稍后重试";

pub fn is_tunnel_row(row: &Row) -> bool {
    crate::store::truthy(row.get("tunnel_mode"))
}

/// Total time allowed to establish a pool for this connection row.
pub fn connection_budget(row: &Row) -> Duration {
    if is_tunnel_row(row) { TUNNEL_CONNECTION_TIMEOUT } else { CONNECTION_TIMEOUT }
}

/// User-facing text for a failed connection attempt (same wording as the
/// connection test).
pub fn describe_connect_error(e: &PgError, tunnel: bool) -> String {
    if e.is_timeout() {
        return if tunnel { TUNNEL_TIMEOUT_MESSAGE } else { DIRECT_TIMEOUT_MESSAGE }.to_string();
    }
    let msg = format!("连接失败: {e}");
    let msg = crate::util::pystr::py_strip(&msg);
    if msg.is_empty() { "连接失败".to_string() } else { msg.to_string() }
}

const RESET_QUERY: &str =
    "SELECT pg_advisory_unlock_all();\nCLOSE ALL;\nUNLISTEN *;\nRESET ALL;";

/// A query outcome: `columns` is empty when no rows were returned
/// (mirrors `list(rows[0].keys()) if rows else []`). Duplicate column names
/// are kept (like `Record.keys()`).
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<PgValue>>,
}

impl QueryResult {
    /// `dict(record)` semantics: keys in first-appearance order, each mapped
    /// to the value of the LAST column bearing that name.
    pub fn dict_row(&self, i: usize) -> Vec<(&str, &PgValue)> {
        let row = &self.rows[i];
        let mut out: Vec<(&str, &PgValue)> = Vec::new();
        for (name, v) in self.columns.iter().zip(row.iter()) {
            if let Some(slot) = out.iter_mut().find(|(k, _)| *k == name.as_str()) {
                slot.1 = v;
            } else {
                out.push((name.as_str(), v));
            }
        }
        out
    }

    /// First column of the first row (`fetchval`).
    pub fn scalar(&self) -> Option<&PgValue> {
        self.rows.first().and_then(|r| r.first())
    }
}

#[derive(Debug, Clone)]
pub struct PgError(pub String);

impl PgError {
    /// `asyncio.TimeoutError` (whose `str()` is empty).
    pub fn is_timeout(&self) -> bool {
        self.0.is_empty()
    }
    /// asyncpg `DataError` (a `ValueError` subclass) raised while encoding
    /// query arguments.
    pub fn is_value_error(&self) -> bool {
        self.0.starts_with("invalid input for query argument $")
    }
}

impl std::fmt::Display for PgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for PgError {}

/// Query parameter (`$1`, `$2`, ...).
#[derive(Debug, Clone)]
pub enum PgParam {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
}

// ─── error formatting ────────────────────────────────────────────────

/// `str(asyncpg_exception)` for a tokio-postgres error.
pub fn format_pg_error(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        let mut s = db.message().to_string();
        if let Some(d) = db.detail() {
            s.push_str("\nDETAIL:  ");
            s.push_str(d);
        }
        if let Some(h) = db.hint() {
            s.push_str("\nHINT:  ");
            s.push_str(h);
        }
        return s;
    }
    if e.is_closed() {
        return "connection was closed in the middle of operation".into();
    }
    if let Some(src) = std::error::Error::source(e) {
        if let Some(io) = src.downcast_ref::<std::io::Error>() {
            return io_error_str(io);
        }
        return src.to_string();
    }
    e.to_string()
}

fn io_error_str(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionReset => "[Errno 104] Connection reset by peer".into(),
        BrokenPipe => "[Errno 32] Broken pipe".into(),
        UnexpectedEof => "connection was closed in the middle of operation".into(),
        _ => e.to_string(),
    }
}

fn linux_errno(e: &std::io::Error) -> Option<(i32, &'static str)> {
    use std::io::ErrorKind::*;
    Some(match e.kind() {
        ConnectionRefused => (111, "Connection refused"),
        HostUnreachable => (113, "No route to host"),
        NetworkUnreachable => (101, "Network is unreachable"),
        TimedOut => (110, "Connection timed out"),
        AddrNotAvailable => (99, "Cannot assign requested address"),
        PermissionDenied => (13, "Permission denied"),
        _ => return None,
    })
}

fn sockaddr_repr(a: &std::net::SocketAddr) -> String {
    match a {
        std::net::SocketAddr::V4(v) => format!("('{}', {})", v.ip(), v.port()),
        std::net::SocketAddr::V6(v) => {
            format!("('{}', {}, {}, {})", v.ip(), v.port(), v.flowinfo(), v.scope_id())
        }
    }
}

/// asyncio `create_connection` error aggregation (Linux CPython texts).
fn aggregate_connect_errors(errs: Vec<String>) -> String {
    if errs.len() == 1 || errs.iter().all(|e| *e == errs[0]) {
        return errs.into_iter().next().unwrap_or_default();
    }
    format!("Multiple exceptions: {}", errs.join(", "))
}

// ─── DSN ─────────────────────────────────────────────────────────────

/// `urllib.parse.quote(s, safe='')`.
pub fn py_quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urllib.parse.unquote` (UTF-8, replacement on invalid sequences).
pub fn py_unquote(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = h {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `_build_dsn(row)`.
pub fn build_dsn(user: &str, password: &str, host: &str, port: &str, database: &str) -> String {
    format!("postgresql://{}:{}@{}:{}/{}", py_quote(user), py_quote(password), host, port, database)
}

/// Connection parameters parsed back from a DSN the way asyncpg would
/// (query parameters are ignored).
#[derive(Debug, Clone, PartialEq)]
pub struct DsnParts {
    pub user: String,
    pub password: String,
    pub host: String,
    pub port: String,
    pub database: String,
}

pub fn parse_dsn(dsn: &str) -> DsnParts {
    let rest = dsn.split_once("://").map(|(_, r)| r).unwrap_or(dsn);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    let after = &rest[end..];
    let path = if after.starts_with('/') {
        let p = &after[1..];
        &p[..p.find(['?', '#']).unwrap_or(p.len())]
    } else {
        ""
    };
    let (auth, hostspec) = match netloc.rfind('@') {
        Some(i) => (&netloc[..i], &netloc[i + 1..]),
        None => ("", netloc),
    };
    let (user, password) = match auth.split_once(':') {
        Some((u, p)) => (py_unquote(u), py_unquote(p)),
        None => (py_unquote(auth), String::new()),
    };
    let (host, port) = if let Some(stripped) = hostspec.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((h, r)) => (h.to_string(), r.trim_start_matches(':').to_string()),
            None => (stripped.to_string(), String::new()),
        }
    } else {
        match hostspec.split_once(':') {
            Some((h, p)) => (h.to_string(), p.to_string()),
            None => (hostspec.to_string(), String::new()),
        }
    };
    DsnParts { user, password, host: py_unquote(&host), port, database: py_unquote(path) }
}

/// `_ssl_attempt_order(ssl_mode)`; `None` models a NULL `ssl_mode`.
pub fn ssl_attempt_order(ssl_mode: Option<&str>) -> Vec<bool> {
    match ssl_mode {
        Some("prefer") => vec![true, false],
        Some("allow") => vec![false, true],
        Some("require") => vec![true],
        _ => vec![false],
    }
}

// ─── connections ─────────────────────────────────────────────────────

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Stream = Box<dyn Io>;

#[derive(Clone, Debug)]
struct Target {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
    ssl: bool,
}

async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let addrs: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((host, port)).await {
        Ok(a) => a.collect(),
        Err(_) => return Err("[Errno -2] Name or service not known".into()),
    };
    if addrs.is_empty() {
        return Err("[Errno -2] Name or service not known".into());
    }
    let mut errs = Vec::new();
    for a in addrs {
        match TcpStream::connect(a).await {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => errs.push(match linux_errno(&e) {
                Some((n, _)) => format!("[Errno {n}] Connect call failed {}", sockaddr_repr(&a)),
                None => e.to_string(),
            }),
        }
    }
    Err(aggregate_connect_errors(errs))
}

async fn open_stream(t: &Target) -> Result<Stream, String> {
    let mut tcp = tcp_connect(&t.host, t.port).await?;
    if !t.ssl {
        return Ok(Box::new(tcp));
    }
    // SSLRequest
    tcp.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]).await.map_err(|e| io_error_str(&e))?;
    let mut b = [0u8; 1];
    tcp.read_exact(&mut b).await.map_err(|e| io_error_str(&e))?;
    if b[0] != b'S' {
        return Err(format!("PostgreSQL server at \"{}:{}\" rejected SSL upgrade", t.host, t.port));
    }
    let connector = tokio_rustls::TlsConnector::from(tls::insecure_client_config());
    let s = connector.connect(tls::server_name(&t.host), tcp).await.map_err(|e| e.to_string())?;
    Ok(Box::new(s))
}

struct Conn {
    client: Client,
    cancel: CancelToken,
}

async fn connect(t: &Target) -> Result<Conn, PgError> {
    let stream = open_stream(t).await.map_err(PgError)?;
    let mut cfg = tokio_postgres::Config::new();
    cfg.ssl_mode(tokio_postgres::config::SslMode::Disable);
    if !t.user.is_empty() {
        cfg.user(t.user.clone());
    }
    if !t.password.is_empty() {
        cfg.password(t.password.clone());
    }
    if !t.database.is_empty() {
        cfg.dbname(t.database.clone());
    }
    let (client, connection) = cfg
        .connect_raw(stream, NoTls)
        .await
        .map_err(|e| PgError(format_pg_error(&e)))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let cancel = client.cancel_token();
    Ok(Conn { client, cancel })
}

fn spawn_cancel(t: Target, token: CancelToken) {
    tokio::spawn(async move {
        if let Ok(s) = open_stream(&t).await {
            let _ = token.cancel_query_raw(s, NoTls).await;
        }
    });
}

// ─── parameters ──────────────────────────────────────────────────────

fn base_type(ty: &Type) -> &Type {
    match ty.kind() {
        Kind::Domain(b) => base_type(b),
        _ => ty,
    }
}

fn py_type_name(p: &PgParam) -> &'static str {
    match p {
        PgParam::Text(_) => "str",
        PgParam::Int(_) => "int",
        PgParam::Float(_) => "float",
        PgParam::Bool(_) => "bool",
        PgParam::Null => "NoneType",
    }
}

fn param_repr(p: &PgParam) -> String {
    match p {
        PgParam::Text(s) => crate::util::pystr::py_repr_str(s),
        PgParam::Int(i) => i.to_string(),
        PgParam::Float(f) => crate::json::py_float_repr(*f),
        PgParam::Bool(b) => if *b { "True" } else { "False" }.into(),
        PgParam::Null => "None".into(),
    }
}

fn param_str(p: &PgParam) -> String {
    match p {
        PgParam::Text(s) => s.clone(),
        _ => param_repr(p),
    }
}

const TEXT_OIDS: &[u32] = &[25, 1043, 1042, 19, 705, 142, 114, 3802, 4072, 2275, 18];
const INT_OIDS: &[u32] = &[20, 21, 23];

/// How a parameter is sent: binary, text, or an asyncpg encoding error.
#[derive(Debug, PartialEq)]
enum Enc {
    Null,
    Text(String),
    I16(i16),
    I32(i32),
    I64(i64),
    U32(u32),
    F32(f32),
    F64(f64),
    Bool(bool),
}

fn int_value(p: &PgParam) -> Option<i64> {
    match p {
        PgParam::Int(i) => Some(*i),
        PgParam::Float(f) => Some(f.trunc() as i64),
        PgParam::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

/// asyncpg codec semantics: returns the encoding or the codec error message.
fn encode_param(p: &PgParam, ty: &Type) -> Result<Enc, String> {
    if let PgParam::Null = p {
        return Ok(Enc::Null);
    }
    let bt = base_type(ty);
    let oid = bt.oid();
    let tn = py_type_name(p);
    let is_text = matches!(p, PgParam::Text(_));
    if matches!(bt.kind(), Kind::Enum(_)) || TEXT_OIDS.contains(&oid) {
        return if is_text { Ok(Enc::Text(param_str(p))) } else { Err(format!("expected str, got {tn}")) };
    }
    match oid {
        21 | 23 | 20 => {
            let Some(v) = int_value(p) else {
                return Err(format!("'{tn}' object cannot be interpreted as an integer"));
            };
            match oid {
                21 => i16::try_from(v).map(Enc::I16).map_err(|_| "value out of int16 range".into()),
                23 => i32::try_from(v).map(Enc::I32).map_err(|_| "value out of int32 range".into()),
                _ => Ok(Enc::I64(v)),
            }
        }
        26 => match p {
            PgParam::Int(_) | PgParam::Bool(_) => {
                let v = int_value(p).unwrap_or(0);
                u32::try_from(v).map(Enc::U32).map_err(|_| "value out of uint32 range".into())
            }
            _ => Err("an integer is required".into()),
        },
        700 | 701 => {
            let f = match p {
                PgParam::Int(i) => *i as f64,
                PgParam::Float(f) => *f,
                PgParam::Bool(b) => *b as i64 as f64,
                _ => return Err(format!("must be real number, not {tn}")),
            };
            Ok(if oid == 700 { Enc::F32(f as f32) } else { Enc::F64(f) })
        }
        1700 => Ok(Enc::Text(match p {
            PgParam::Bool(b) => (*b as i64).to_string(),
            _ => param_str(p),
        })),
        16 => match p {
            PgParam::Bool(b) => Ok(Enc::Bool(*b)),
            _ => Err(format!("a boolean is required (got type {tn})")),
        },
        1082 => Err(format!("'{tn}' object has no attribute 'toordinal'")),
        1114 | 1184 => Err(format!(
            "expected a datetime.date or datetime.datetime instance, got '{tn}'"
        )),
        1083 | 1266 => Err(format!("'{tn}' object has no attribute 'hour'")),
        1186 => Err(format!("'{tn}' object has no attribute 'days'")),
        17 => Err(format!("a bytes-like object is required, not '{tn}'")),
        2950 => {
            if is_text {
                Ok(Enc::Text(param_str(p)))
            } else {
                Err(format!("'{tn}' object has no attribute 'bytes'"))
            }
        }
        869 | 650 => Ok(Enc::Text(param_str(p))),
        _ => {
            if is_text || matches!(bt.kind(), Kind::Array(_)) {
                Ok(Enc::Text(param_str(p)))
            } else {
                Err(format!("expected str, got {tn}"))
            }
        }
    }
}

fn data_error(idx: usize, p: &PgParam, msg: &str) -> String {
    let mut r = param_repr(p);
    if crate::util::pystr::py_len(&r) > 40 {
        r = crate::util::pystr::py_head(&r, 40) + "...";
    }
    format!("invalid input for query argument ${}: {} ({})", idx + 1, r, msg)
}

#[derive(Debug)]
struct EncParam(Enc);

impl ToSql for EncParam {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        use bytes::BufMut;
        match &self.0 {
            Enc::Null => return Ok(IsNull::Yes),
            Enc::Text(s) => out.put_slice(s.as_bytes()),
            Enc::I16(v) => out.put_i16(*v),
            Enc::I32(v) => out.put_i32(*v),
            Enc::I64(v) => out.put_i64(*v),
            Enc::U32(v) => out.put_u32(*v),
            Enc::F32(v) => out.put_f32(*v),
            Enc::F64(v) => out.put_f64(*v),
            Enc::Bool(b) => out.put_u8(*b as u8),
        }
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        match self.0 {
            Enc::Text(_) => Format::Text,
            _ => Format::Binary,
        }
    }

    to_sql_checked!();
}

struct RawCell<'a>(Option<&'a [u8]>);

impl<'a> FromSql<'a> for RawCell<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(RawCell(Some(raw)))
    }
    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(RawCell(None))
    }
    fn accepts(_ty: &Type) -> bool {
        true
    }
}

async fn run_query(client: &Client, sql: &str, params: &[PgParam]) -> Result<QueryResult, PgError> {
    let stmt = client.prepare(sql).await.map_err(|e| PgError(format_pg_error(&e)))?;
    let ptypes = stmt.params();
    if ptypes.len() != params.len() {
        return Err(PgError(format!(
            "the server expects {} argument{} for this query, {} {} passed",
            ptypes.len(),
            if ptypes.len() == 1 { "" } else { "s" },
            params.len(),
            if params.len() == 1 { "was" } else { "were" }
        )));
    }
    let mut enc = Vec::with_capacity(params.len());
    for (i, (p, ty)) in params.iter().zip(ptypes.iter()).enumerate() {
        match encode_param(p, ty) {
            Ok(e) => enc.push(EncParam(e)),
            Err(m) => return Err(PgError(data_error(i, p, &m))),
        }
    }
    let refs: Vec<&(dyn ToSql + Sync)> = enc.iter().map(|e| e as &(dyn ToSql + Sync)).collect();
    let rows = client.query(&stmt, &refs).await.map_err(|e| PgError(format_pg_error(&e)))?;
    let cols = stmt.columns();
    let mut out = QueryResult::default();
    if !rows.is_empty() {
        out.columns = cols.iter().map(|c| c.name().to_string()).collect();
    }
    for row in &rows {
        let mut vals = Vec::with_capacity(cols.len());
        for (i, c) in cols.iter().enumerate() {
            let raw: RawCell = row.try_get(i).map_err(|e| PgError(e.to_string()))?;
            vals.push(value::decode(c.type_(), raw.0).map_err(PgError)?);
        }
        out.rows.push(vals);
    }
    Ok(out)
}

// ─── pool ────────────────────────────────────────────────────────────

struct IdleConn {
    conn: Conn,
    since: Instant,
}

struct PoolInner {
    target: Target,
    idle_lifetime: Option<Duration>,
    command_timeout: Result<Option<Duration>, String>,
    sem: Arc<Semaphore>,
    idle: StdMutex<Vec<IdleConn>>,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct Pool {
    inner: Arc<PoolInner>,
}

/// Pool sizing / timeout settings (`create_pool` kwargs).
#[derive(Debug, Clone, Copy)]
pub struct PoolSettings {
    pub min_size: i64,
    pub max_size: i64,
    pub max_inactive_lifetime: f64,
    /// `None` = no command timeout.
    pub command_timeout: Option<f64>,
}

impl PoolSettings {
    /// asyncpg `Pool.__init__` validation.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_size <= 0 {
            return Err("max_size is expected to be greater than zero".into());
        }
        if self.min_size < 0 {
            return Err("min_size is expected to be greater or equal to zero".into());
        }
        if self.min_size > self.max_size {
            return Err("min_size is greater than max_size".into());
        }
        if self.max_inactive_lifetime < 0.0 {
            return Err(
                "max_inactive_connection_lifetime is expected to be greater or equal to zero".into(),
            );
        }
        Ok(())
    }

    fn command_timeout(&self) -> Result<Option<Duration>, String> {
        match self.command_timeout {
            None => Ok(None),
            Some(t) if t > 0.0 && t.is_finite() => Ok(Some(Duration::from_secs_f64(t))),
            Some(t) if t > 0.0 => Ok(None),
            Some(t) => Err(format!(
                "invalid command_timeout value: expected greater than 0 float (got {})",
                crate::json::py_float_repr(t)
            )),
        }
    }
}

struct Lease {
    pool: Arc<PoolInner>,
    conn: Option<Conn>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Lease {
    fn client(&self) -> &Client {
        &self.conn.as_ref().expect("leased connection").client
    }

    /// Return the connection to the pool after resetting the session.
    fn release(mut self) {
        let conn = self.conn.take();
        let permit = self.permit.take();
        let pool = self.pool.clone();
        tokio::spawn(async move {
            let Some(conn) = conn else { return };
            if conn.client.is_closed() || pool.closed.load(Ordering::SeqCst) {
                drop(permit);
                return;
            }
            let ok = tokio::time::timeout(Duration::from_secs(10), conn.client.batch_execute(RESET_QUERY))
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false);
            if ok && !pool.closed.load(Ordering::SeqCst) {
                pool.idle.lock().unwrap().push(IdleConn { conn, since: Instant::now() });
            }
            drop(permit);
        });
    }

    /// Drop the connection (after a timeout), cancelling the running query.
    fn discard(mut self) {
        if let Some(c) = self.conn.take() {
            spawn_cancel(self.pool.target.clone(), c.cancel.clone());
        }
    }
}

impl PoolInner {
    fn pop_idle(&self) -> Option<Conn> {
        let mut idle = self.idle.lock().unwrap();
        while let Some(ic) = idle.pop() {
            let stale = self.idle_lifetime.map(|l| ic.since.elapsed() >= l).unwrap_or(false);
            if stale || ic.conn.client.is_closed() {
                continue;
            }
            return Some(ic.conn);
        }
        None
    }

    async fn new_conn(&self) -> Result<Conn, PgError> {
        if let Err(e) = &self.command_timeout {
            return Err(PgError(e.clone()));
        }
        connect(&self.target).await
    }
}

impl Pool {
    async fn create(target: Target, s: PoolSettings) -> Result<Pool, PgError> {
        s.validate().map_err(PgError)?;
        let idle_lifetime =
            if s.max_inactive_lifetime > 0.0 { Some(Duration::from_secs_f64(s.max_inactive_lifetime)) } else { None };
        let inner = Arc::new(PoolInner {
            target,
            idle_lifetime,
            command_timeout: s.command_timeout(),
            sem: Arc::new(Semaphore::new(s.max_size as usize)),
            idle: StdMutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        if s.min_size > 0 {
            let first = inner.new_conn().await?;
            let rest = futures::future::join_all((1..s.min_size).map(|_| inner.new_conn())).await;
            let mut conns = vec![first];
            let mut err = None;
            for r in rest {
                match r {
                    Ok(c) => conns.push(c),
                    Err(e) => {
                        if err.is_none() {
                            err = Some(e)
                        }
                    }
                }
            }
            if let Some(e) = err {
                return Err(e);
            }
            let now = Instant::now();
            inner.idle.lock().unwrap().extend(conns.into_iter().map(|conn| IdleConn { conn, since: now }));
        }
        if let Some(l) = idle_lifetime {
            let weak: Weak<PoolInner> = Arc::downgrade(&inner);
            let tick = l.min(Duration::from_secs(5)).max(Duration::from_millis(200));
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(tick).await;
                    let Some(p) = weak.upgrade() else { break };
                    if p.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    p.idle.lock().unwrap().retain(|ic| ic.since.elapsed() < l && !ic.conn.client.is_closed());
                }
            });
        }
        Ok(Pool { inner })
    }

    async fn acquire(&self) -> Result<Lease, PgError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(PgError("pool is closed".into()));
        }
        let permit = self
            .inner
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| PgError("pool is closed".into()))?;
        let conn = match self.inner.pop_idle() {
            Some(c) => c,
            None => self.inner.new_conn().await?,
        };
        Ok(Lease { pool: self.inner.clone(), conn: Some(conn), permit: Some(permit) })
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.command_timeout.clone().ok().flatten()
    }

    async fn run_on(&self, lease: &Lease, sql: &str, params: &[PgParam]) -> Option<Result<QueryResult, PgError>> {
        match self.timeout() {
            Some(t) => tokio::time::timeout(t, run_query(lease.client(), sql, params)).await.ok(),
            None => Some(run_query(lease.client(), sql, params).await),
        }
    }

    fn finish(lease: Lease, res: Option<Result<QueryResult, PgError>>) -> Result<QueryResult, PgError> {
        match res {
            None => {
                lease.discard();
                Err(PgError(String::new()))
            }
            Some(r) => {
                lease.release();
                r
            }
        }
    }

    /// `conn.fetch(sql, *params)` with the pool's `command_timeout`.
    pub async fn fetch(&self, sql: &str, params: &[PgParam]) -> Result<QueryResult, PgError> {
        let lease = self.acquire().await?;
        let res = self.run_on(&lease, sql, params).await;
        Self::finish(lease, res)
    }

    /// `SET TRANSACTION READ ONLY` then `conn.fetch(sql)` on the same connection.
    pub async fn fetch_readonly(&self, sql: &str) -> Result<QueryResult, PgError> {
        let lease = self.acquire().await?;
        let set = lease.client().batch_execute("SET TRANSACTION READ ONLY");
        let r = match self.timeout() {
            Some(t) => tokio::time::timeout(t, set).await.ok(),
            None => Some(set.await),
        };
        match r {
            None => return Self::finish(lease, None),
            Some(Err(e)) => return Self::finish(lease, Some(Err(PgError(format_pg_error(&e))))),
            Some(Ok(())) => {}
        }
        let res = self.run_on(&lease, sql, &[]).await;
        Self::finish(lease, res)
    }

    pub async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.idle.lock().unwrap().clear();
    }
}

// ─── row helpers ─────────────────────────────────────────────────────

fn row_str(row: &Row, k: &str) -> String {
    match row.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => crate::util::pyval::py_str(v),
    }
}

fn row_num(row: &Row, k: &str, default: f64) -> Option<f64> {
    match row.get(k) {
        None => Some(default),
        Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(*b as i64 as f64),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(_) => None,
    }
}

fn settings_from_row(row: &Row) -> PoolSettings {
    PoolSettings {
        min_size: row_num(row, "pool_min", 2.0).unwrap_or(2.0) as i64,
        max_size: row_num(row, "pool_max", 10.0).unwrap_or(10.0) as i64,
        max_inactive_lifetime: row_num(row, "pool_idle", 300.0).unwrap_or(300.0),
        command_timeout: row_num(row, "query_timeout", 30.0),
    }
}

// ─── pools registry ──────────────────────────────────────────────────

/// Per-connection reconnect slot: the mutex makes reconnects single-flight,
/// the value caches the last failure for `RECONNECT_COOLDOWN`.
type Slot = Arc<tokio::sync::Mutex<Option<(Instant, String)>>>;

#[derive(Clone)]
pub struct Pools {
    inner: Arc<RwLock<HashMap<String, Option<Pool>>>>,
    slots: Arc<StdMutex<HashMap<String, Slot>>>,
    tunnels: TunnelManager,
}

fn log_pool_created(name: &str, row: &Row, started: Instant) {
    tracing::info!(
        "Pool created: {} -> {}:{}/{} ({}, {:.1}s)",
        name,
        row_str(row, "host"),
        row_str(row, "port"),
        row_str(row, "database"),
        if is_tunnel_row(row) { "tunnel" } else { "direct" },
        started.elapsed().as_secs_f64()
    );
}

impl Pools {
    pub fn new(tunnels: TunnelManager) -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            slots: Arc::new(StdMutex::new(HashMap::new())),
            tunnels,
        }
    }

    pub fn tunnels(&self) -> &TunnelManager {
        &self.tunnels
    }

    fn slot(&self, name: &str) -> Slot {
        self.slots.lock().unwrap().entry(name.to_string()).or_default().clone()
    }

    /// Create a pool within the connection's budget, logging the outcome.
    async fn create_logged(&self, name: &str, row: &Row) -> Result<Pool, PgError> {
        let started = Instant::now();
        let budget = connection_budget(row);
        match tokio::time::timeout(budget, self.create_pool_from_row(row)).await {
            Ok(Ok(p)) => {
                log_pool_created(name, row, started);
                Ok(p)
            }
            Ok(Err(e)) if !e.is_timeout() => {
                tracing::error!("Failed to create pool for {}: {}", name, e);
                Err(e)
            }
            _ => {
                tracing::error!(
                    "Timeout creating pool for {} ({}:{}, {}, budget {}s)",
                    name,
                    row_str(row, "host"),
                    row_str(row, "port"),
                    if is_tunnel_row(row) { "tunnel" } else { "direct" },
                    budget.as_secs()
                );
                Err(PgError(String::new()))
            }
        }
    }

    /// `create_pools_from_rows` (rows must have decrypted passwords).
    /// Direct connections are created before returning; tunnelled ones are
    /// created in the background so a slow tunnel does not delay startup.
    pub async fn create_from_rows(&self, rows: Vec<Row>) {
        let (tunnel_rows, direct_rows): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(is_tunnel_row);
        for row in tunnel_rows {
            let this = self.clone();
            let name = row_str(&row, "name");
            let slot = self.slot(&name);
            tokio::spawn(async move {
                let _g = slot.lock().await;
                if this.is_available(&name).await {
                    return;
                }
                if let Ok(p) = this.create_logged(&name, &row).await {
                    this.inner.write().await.insert(name, Some(p));
                }
            });
        }
        let futs = direct_rows.into_iter().map(|row| async move {
            let name = row_str(&row, "name");
            let pool = self.create_logged(&name, &row).await.ok();
            self.inner.write().await.insert(name, pool);
        });
        futures::future::join_all(futs).await;
    }

    /// `get_pool`: error text `Connection '{name}' not found or unavailable`.
    pub async fn get(&self, name: &str) -> Result<Pool, String> {
        self.inner
            .read()
            .await
            .get(name)
            .cloned()
            .flatten()
            .ok_or_else(|| format!("Connection '{name}' not found or unavailable"))
    }

    /// Like `get`, but (re)creates the pool from the saved connection when it
    /// is missing. Single-flight per connection; failures are cached for
    /// `RECONNECT_COOLDOWN`.
    pub async fn get_or_connect(&self, name: &str) -> Result<Pool, String> {
        self.connect_inner(name, true).await
    }

    /// `get_or_connect` without the failure cool-down (explicit user test).
    pub async fn connect_now(&self, name: &str) -> Result<Pool, String> {
        self.connect_inner(name, false).await
    }

    async fn connect_inner(&self, name: &str, use_cooldown: bool) -> Result<Pool, String> {
        if let Ok(p) = self.get(name).await {
            return Ok(p);
        }
        let slot = self.slot(name);
        let mut last = slot.lock().await;
        if let Ok(p) = self.get(name).await {
            return Ok(p);
        }
        if use_cooldown {
            if let Some((at, err)) = last.as_ref() {
                if at.elapsed() < RECONNECT_COOLDOWN {
                    return Err(err.clone());
                }
            }
        }
        let not_found = || format!("Connection '{name}' not found or unavailable");
        let row = match crate::store::connections::get_by_name(name).await {
            Ok(Some(r)) => crate::store::connections::decrypt_password(r),
            Ok(None) => return Err(not_found()),
            Err(e) => {
                tracing::error!("Failed to load connection {}: {}", name, e);
                return Err(not_found());
            }
        };
        match self.create_logged(name, &row).await {
            Ok(p) => {
                self.inner.write().await.insert(name.to_string(), Some(p.clone()));
                *last = None;
                tracing::info!("Reconnected: {}", name);
                Ok(p)
            }
            Err(e) => {
                let msg = describe_connect_error(&e, is_tunnel_row(&row));
                tracing::warn!("Reconnect failed for {}: {}", name, msg);
                *last = Some((Instant::now(), msg.clone()));
                Err(msg)
            }
        }
    }

    /// `pools.get(name) is not None`.
    pub async fn is_available(&self, name: &str) -> bool {
        matches!(self.inner.read().await.get(name), Some(Some(_)))
    }

    /// Snapshot of `pools.items()` (insertion order not guaranteed).
    pub async fn snapshot(&self) -> Vec<(String, Option<Pool>)> {
        self.inner.read().await.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    pub async fn insert(&self, name: &str, pool: Option<Pool>) {
        self.inner.write().await.insert(name.to_string(), pool);
    }

    /// `destroy_pool`: pop and close.
    pub async fn destroy(&self, name: &str) {
        let pool = self.inner.write().await.remove(name).flatten();
        if let Some(p) = pool {
            p.close().await;
            tracing::info!("Pool destroyed: {}", name);
        }
    }

    /// `rebuild_pool`: destroy, create, insert (key stays absent on failure).
    pub async fn rebuild(&self, name: &str, row: &Row) -> Result<Pool, PgError> {
        let slot = self.slot(name);
        let mut last = slot.lock().await;
        *last = None;
        self.destroy(name).await;
        let started = Instant::now();
        let pool = self.create_pool_from_row(row).await?;
        self.insert(name, Some(pool.clone())).await;
        tracing::info!("Pool rebuilt: {} ({:.1}s)", name, started.elapsed().as_secs_f64());
        Ok(pool)
    }

    pub async fn close_all(&self) {
        for (name, pool) in self.snapshot().await {
            if let Some(p) = pool {
                p.close().await;
                tracing::info!("Pool closed: {}", name);
            }
        }
    }

    /// `test_pool`: `SELECT 1` within 5 s.
    pub async fn test(&self, name: &str) -> bool {
        let pool = match self.inner.read().await.get(name).cloned().flatten() {
            Some(p) => p,
            None => return false,
        };
        matches!(tokio::time::timeout(POOL_TEST_TIMEOUT, pool.fetch("SELECT 1", &[])).await, Ok(Ok(_)))
    }

    /// `create_pool_from_row` (with tunnel + SSL attempts). Tunnelled rows
    /// get `TUNNEL_CONNECTION_TIMEOUT` for probe + pool creation as a whole;
    /// a timeout is reported as an empty `PgError` (`is_timeout`).
    pub async fn create_pool_from_row(&self, row: &Row) -> Result<Pool, PgError> {
        if !is_tunnel_row(row) {
            return self.create_pool_inner(row.clone(), false).await;
        }
        match tokio::time::timeout(TUNNEL_CONNECTION_TIMEOUT, self.create_pool_inner(row.clone(), true)).await {
            Ok(r) => r,
            Err(_) => Err(PgError(String::new())),
        }
    }

    /// Create a pool for a row whose host/port already point at a local
    /// tunnel endpoint (connection test with an ephemeral bridge): tunnel
    /// timeouts and warm-up apply. The caller enforces the total budget.
    pub async fn create_pool_via_local_tunnel(&self, row: &Row) -> Result<Pool, PgError> {
        let mut row = row.clone();
        row.insert("tunnel_mode".into(), Value::from(0));
        self.create_pool_inner(row, true).await
    }

    async fn create_pool_inner(&self, row: Row, via_tunnel: bool) -> Result<Pool, PgError> {
        let row = &row;
        let mut host = row_str(row, "host");
        let mut port = row_str(row, "port");
        let mut ssl_mode: Option<String> = match row.get("ssl_mode") {
            None => Some("prefer".into()),
            Some(Value::Null) => None,
            Some(v) => Some(crate::util::pyval::py_str(v)),
        };
        if is_tunnel_row(row) {
            let key = match row.get("name") {
                Some(v) if crate::util::pyval::py_truthy(v) => crate::util::pyval::py_str(v),
                _ => format!("tunnel-{host}"),
            };
            let tport = row_num(row, "tunnel_port", 443.0).filter(|p| *p != 0.0).unwrap_or(443.0) as u16;
            let tpath = match row.get("tunnel_path") {
                Some(v) if crate::util::pyval::py_truthy(v) => crate::util::pyval::py_str(v),
                _ => "/pgwss".to_string(),
            };
            let local = self
                .tunnels
                .ensure(
                    &key,
                    &host,
                    tport,
                    &tpath,
                    crate::store::opt_s(row, "tunnel_auth_user"),
                    crate::store::opt_s(row, "tunnel_auth_password"),
                )
                .await
                .map_err(|e| PgError(e.to_string()))?;
            host = "127.0.0.1".into();
            port = local.to_string();
            ssl_mode = Some("disable".into());
        }

        let dsn = build_dsn(&row_str(row, "username"), &row_str(row, "password"), &host, &port, &row_str(row, "database"));
        let parts = parse_dsn(&dsn);
        let mut settings = settings_from_row(row);
        let attempt_timeout = if via_tunnel {
            // Every tunnelled connection opens its own WSS session; warm up
            // only one and create the rest on demand.
            settings.min_size = settings.min_size.min(1);
            TUNNEL_CONNECTION_TIMEOUT
        } else {
            CONNECTION_TIMEOUT
        };

        let mut last_error = PgError("no connection attempt was made".into());
        for use_ssl in ssl_attempt_order(ssl_mode.as_deref()) {
            let attempt = async {
                let port: u16 = parts
                    .port
                    .parse()
                    .map_err(|_| PgError(format!("invalid literal for int() with base 10: '{}'", parts.port)))?;
                let target = Target {
                    host: parts.host.clone(),
                    port,
                    user: parts.user.clone(),
                    password: parts.password.clone(),
                    database: parts.database.clone(),
                    ssl: use_ssl,
                };
                Pool::create(target, settings).await
            };
            match tokio::time::timeout(attempt_timeout, attempt).await {
                Ok(Ok(p)) => return Ok(p),
                Ok(Err(e)) => last_error = e,
                Err(_) => last_error = PgError(String::new()),
            }
        }
        Err(last_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssl_order() {
        assert_eq!(ssl_attempt_order(Some("prefer")), vec![true, false]);
        assert_eq!(ssl_attempt_order(Some("allow")), vec![false, true]);
        assert_eq!(ssl_attempt_order(Some("require")), vec![true]);
        assert_eq!(ssl_attempt_order(Some("disable")), vec![false]);
        assert_eq!(ssl_attempt_order(Some("verify-full")), vec![false]);
        assert_eq!(ssl_attempt_order(None), vec![false]);
    }

    #[test]
    fn tunnel_budget_and_messages() {
        let tunnel: Row = serde_json::from_value(serde_json::json!({"tunnel_mode": 1})).unwrap();
        let direct: Row = serde_json::from_value(serde_json::json!({"tunnel_mode": 0})).unwrap();
        assert_eq!(connection_budget(&tunnel), TUNNEL_CONNECTION_TIMEOUT);
        assert_eq!(connection_budget(&direct), CONNECTION_TIMEOUT);
        let timeout = PgError(String::new());
        assert_eq!(describe_connect_error(&timeout, true), TUNNEL_TIMEOUT_MESSAGE);
        assert_eq!(describe_connect_error(&timeout, false), DIRECT_TIMEOUT_MESSAGE);
        assert_eq!(describe_connect_error(&PgError("boom".into()), true), "连接失败: boom");
    }

    #[test]
    fn dsn_roundtrip() {
        let dsn = build_dsn("us@er", "p?a%s}s:w/d", "db.example.com", "5432", "mydb");
        assert_eq!(dsn, "postgresql://us%40er:p%3Fa%25s%7Ds%3Aw%2Fd@db.example.com:5432/mydb");
        let p = parse_dsn(&dsn);
        assert_eq!(p.user, "us@er");
        assert_eq!(p.password, "p?a%s}s:w/d");
        assert_eq!(p.host, "db.example.com");
        assert_eq!(p.port, "5432");
        assert_eq!(p.database, "mydb");
        assert_eq!(py_quote("a b~_.-ü"), "a%20b~_.-%C3%BC");
        let p = parse_dsn(&build_dsn("u", "", "h", "1", "d%20b?x=1"));
        assert_eq!(p.database, "d b");
        assert_eq!(p.password, "");
    }

    #[test]
    fn pool_settings_validation() {
        let mut s = PoolSettings { min_size: 2, max_size: 10, max_inactive_lifetime: 300.0, command_timeout: Some(30.0) };
        assert!(s.validate().is_ok());
        s.max_size = 0;
        assert_eq!(s.validate().unwrap_err(), "max_size is expected to be greater than zero");
        s.max_size = 1;
        assert_eq!(s.validate().unwrap_err(), "min_size is greater than max_size");
        s.min_size = -1;
        assert_eq!(s.validate().unwrap_err(), "min_size is expected to be greater or equal to zero");
        s.min_size = 0;
        s.max_inactive_lifetime = -1.0;
        assert!(s.validate().unwrap_err().starts_with("max_inactive_connection_lifetime"));
        s.command_timeout = Some(0.0);
        assert_eq!(
            s.command_timeout().unwrap_err(),
            "invalid command_timeout value: expected greater than 0 float (got 0.0)"
        );
    }

    #[test]
    fn param_encoding_errors() {
        let ts = Type::TIMESTAMPTZ;
        let p = PgParam::Text("2024-01-01".into());
        let e = encode_param(&p, &ts).unwrap_err();
        assert_eq!(
            data_error(0, &p, &e),
            "invalid input for query argument $1: '2024-01-01' (expected a datetime.date or datetime.datetime instance, got 'str')"
        );
        let long = PgParam::Text("x".repeat(50));
        assert_eq!(
            data_error(1, &long, "m"),
            format!("invalid input for query argument $2: '{}... (m)", "x".repeat(39))
        );
        assert_eq!(encode_param(&PgParam::Int(5), &Type::TEXT).unwrap_err(), "expected str, got int");
        assert_eq!(encode_param(&PgParam::Text("a".into()), &Type::NAME).unwrap(), Enc::Text("a".into()));
        assert_eq!(encode_param(&PgParam::Int(70000), &Type::INT2).unwrap_err(), "value out of int16 range");
        assert_eq!(encode_param(&PgParam::Int(7), &Type::INT8).unwrap(), Enc::I64(7));
        assert_eq!(encode_param(&PgParam::Null, &Type::DATE).unwrap(), Enc::Null);
    }

    #[test]
    fn connect_error_aggregation() {
        let a: std::net::SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let b: std::net::SocketAddr = "[::1]:5432".parse().unwrap();
        assert_eq!(sockaddr_repr(&a), "('127.0.0.1', 5432)");
        assert_eq!(sockaddr_repr(&b), "('::1', 5432, 0, 0)");
        assert_eq!(aggregate_connect_errors(vec!["x".into(), "x".into()]), "x");
        assert_eq!(aggregate_connect_errors(vec!["x".into(), "y".into()]), "Multiple exceptions: x, y");
    }

    #[test]
    fn dict_row_duplicates() {
        let q = QueryResult {
            columns: vec!["a".into(), "b".into(), "a".into()],
            rows: vec![vec![PgValue::Int(1), PgValue::Int(2), PgValue::Int(3)]],
        };
        let d = q.dict_row(0);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "a");
        assert!(matches!(d[0].1, PgValue::Int(3)));
    }
}
