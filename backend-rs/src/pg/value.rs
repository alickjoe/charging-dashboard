//! PostgreSQL value model and the three Python-compatible serializers (spec §5.3).
//!
//! Values are decoded from the binary wire format the same way asyncpg 0.30
//! builds its Python objects, then rendered like:
//! - `to_jsonable`: FastAPI `jsonable_encoder` (+ Starlette `allow_nan=False`);
//! - `to_pydantic`: Pydantic v2 `mode="json"` for `Any` fields;
//! - `to_py_json`: `json.dumps(..., default=str)`;
//! - `py_str`: Python `str(value)`.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike};
use serde_json::{Map, Number, Value};
use tokio_postgres::types::{Kind, Type};

use crate::json::{float, py_float_repr};
use crate::util::pystr::py_repr_str;

/// Python `decimal.Decimal` as produced by asyncpg (exponent is always `-dscale`).
#[derive(Debug, Clone, PartialEq)]
pub enum Numeric {
    Finite { neg: bool, coef: String, exp: i32 },
    NaN,
    Inf,
    NegInf,
}

impl Numeric {
    /// `str(Decimal)` (`Decimal.__str__`, scientific notation rules included).
    pub fn py_str(&self) -> String {
        match self {
            Numeric::NaN => "NaN".into(),
            Numeric::Inf => "Infinity".into(),
            Numeric::NegInf => "-Infinity".into(),
            Numeric::Finite { neg, coef, exp } => {
                let sign = if *neg { "-" } else { "" };
                let exp = *exp as i64;
                let n = coef.len() as i64;
                let leftdigits = exp + n;
                let dotplace = if exp <= 0 && leftdigits > -6 { leftdigits } else { 1 };
                let (intpart, fracpart) = if dotplace <= 0 {
                    ("0".to_string(), format!(".{}{}", "0".repeat((-dotplace) as usize), coef))
                } else if dotplace >= n {
                    (format!("{}{}", coef, "0".repeat((dotplace - n) as usize)), String::new())
                } else {
                    (coef[..dotplace as usize].to_string(), format!(".{}", &coef[dotplace as usize..]))
                };
                let e = if leftdigits == dotplace {
                    String::new()
                } else {
                    format!("E{:+}", leftdigits - dotplace)
                };
                format!("{sign}{intpart}{fracpart}{e}")
            }
        }
    }

    /// `float(Decimal)`.
    pub fn to_f64(&self) -> f64 {
        match self {
            Numeric::NaN => f64::NAN,
            Numeric::Inf => f64::INFINITY,
            Numeric::NegInf => f64::NEG_INFINITY,
            Numeric::Finite { .. } => self.py_str().parse().unwrap_or(f64::NAN),
        }
    }
}

/// Kind of `ipaddress` object asyncpg returns for inet/cidr.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IpKind {
    Address,
    Interface,
    Network,
}

/// A decoded PostgreSQL value (asyncpg's Python object, modelled).
#[derive(Debug, Clone, PartialEq)]
pub enum PgValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Numeric(Numeric),
    Text(String),
    Bytes(Vec<u8>),
    Date(NaiveDate),
    /// `datetime.time`; `tz` is the UTC offset in minutes (timetz).
    Time { micros: i64, tz: Option<i32> },
    /// `datetime.datetime`; `utc` = aware with `timezone.utc` (timestamptz).
    DateTime { dt: NaiveDateTime, utc: bool },
    /// `datetime.timedelta` in microseconds.
    Interval(i128),
    Uuid(String),
    Ip { text: String, v6: bool, kind: IpKind },
    /// Python list (arrays).
    Array(Vec<PgValue>),
    /// Python tuple (anonymous records, geometric types, tid).
    Tuple(Vec<PgValue>),
    /// `asyncpg.Record` (named composite types).
    Record(Vec<(String, PgValue)>),
}

const PG_EPOCH_DAYS_FROM_CE: i32 = 730_120; // NaiveDate(2000,1,1).num_days_from_ce()

fn pg_epoch() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2000, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()
}

fn max_datetime() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(9999, 12, 31).unwrap().and_hms_micro_opt(23, 59, 59, 999_999).unwrap()
}

fn min_datetime() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(1, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn fmt_date(d: &NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn fmt_hms(h: u32, m: u32, s: u32, us: u32) -> String {
    if us != 0 {
        format!("{h:02}:{m:02}:{s:02}.{us:06}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

fn split_time(micros: i64) -> (u32, u32, u32, u32) {
    let us = (micros % 1_000_000) as u32;
    let secs = micros / 1_000_000;
    ((secs / 3600) as u32, ((secs / 60) % 60) as u32, (secs % 60) as u32, us)
}

fn fmt_offset(minutes: i32, z_for_utc: bool) -> String {
    if minutes == 0 && z_for_utc {
        return "Z".into();
    }
    let sign = if minutes < 0 { '-' } else { '+' };
    let a = minutes.abs();
    format!("{sign}{:02}:{:02}", a / 60, a % 60)
}

fn fmt_datetime(dt: &NaiveDateTime, utc: bool, sep: char, z: bool) -> String {
    let mut s = format!(
        "{}{}{}",
        fmt_date(&dt.date()),
        sep,
        fmt_hms(dt.hour(), dt.minute(), dt.second(), dt.nanosecond() / 1000)
    );
    if utc {
        s.push_str(&fmt_offset(0, z));
    }
    s
}

fn fmt_time(micros: i64, tz: Option<i32>, z: bool) -> String {
    let (h, m, s, us) = split_time(micros);
    let mut out = fmt_hms(h, m, s, us);
    if let Some(off) = tz {
        out.push_str(&fmt_offset(off, z));
    }
    out
}

/// Python timedelta normalisation: (days, seconds, microseconds).
fn td_parts(total: i128) -> (i128, i128, i128) {
    let day = 86_400_000_000i128;
    let days = total.div_euclid(day);
    let rem = total.rem_euclid(day);
    (days, rem / 1_000_000, rem % 1_000_000)
}

/// `str(timedelta)`.
pub fn timedelta_str(total: i128) -> String {
    let (days, secs, us) = td_parts(total);
    let mut s = format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60);
    if days != 0 {
        let plural = if days.abs() != 1 { "s" } else { "" };
        s = format!("{days} day{plural}, {s}");
    }
    if us != 0 {
        s.push_str(&format!(".{us:06}"));
    }
    s
}

/// Pydantic v2 ISO 8601 duration.
pub fn timedelta_iso(total: i128) -> String {
    if total == 0 {
        return "PT0S".into();
    }
    let neg = total < 0;
    let a = total.abs();
    let day = 86_400_000_000i128;
    let days = a / day;
    let rem = a % day;
    let (years, days) = (days / 365, days % 365);
    let secs = rem / 1_000_000;
    let us = rem % 1_000_000;
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push('P');
    if years != 0 {
        s.push_str(&format!("{years}Y"));
    }
    if days != 0 {
        s.push_str(&format!("{days}D"));
    }
    if rem != 0 {
        s.push('T');
        let (h, m, sec) = (secs / 3600, (secs / 60) % 60, secs % 60);
        if h != 0 {
            s.push_str(&format!("{h}H"));
        }
        if m != 0 {
            s.push_str(&format!("{m}M"));
        }
        if sec != 0 || us != 0 {
            if us != 0 {
                let frac = format!("{us:06}");
                s.push_str(&format!("{sec}.{}S", frac.trim_end_matches('0')));
            } else {
                s.push_str(&format!("{sec}S"));
            }
        }
    }
    s
}

/// `timedelta.total_seconds()`.
fn timedelta_seconds(total: i128) -> f64 {
    total as f64 / 1e6
}

fn timedelta_repr(total: i128) -> String {
    let (days, secs, us) = td_parts(total);
    let mut parts = Vec::new();
    if days != 0 {
        parts.push(format!("days={days}"));
    }
    if secs != 0 {
        parts.push(format!("seconds={secs}"));
    }
    if us != 0 {
        parts.push(format!("microseconds={us}"));
    }
    if parts.is_empty() {
        "datetime.timedelta(0)".into()
    } else {
        format!("datetime.timedelta({})", parts.join(", "))
    }
}

/// Python `repr(bytes)`.
pub fn bytes_repr(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') { '"' } else { '\'' };
    let mut s = String::from("b");
    s.push(quote);
    for &c in b {
        match c {
            b'\\' => s.push_str("\\\\"),
            b'\t' => s.push_str("\\t"),
            b'\n' => s.push_str("\\n"),
            b'\r' => s.push_str("\\r"),
            c if c as char == quote => {
                s.push('\\');
                s.push(quote);
            }
            0x20..=0x7e => s.push(c as char),
            c => s.push_str(&format!("\\x{c:02x}")),
        }
    }
    s.push(quote);
    s
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|c| format!("{c:02x}")).collect()
}

fn py_float_str(f: f64) -> String {
    if f.is_nan() {
        "nan".into()
    } else if f.is_infinite() {
        if f > 0.0 { "inf".into() } else { "-inf".into() }
    } else {
        py_float_repr(f)
    }
}

/// A JSON number holding a `NaN`/`Infinity` literal (for `json.dumps` with
/// `allow_nan=True`), when serde_json's arbitrary-precision mode allows it.
fn special_number(f: f64) -> Value {
    let lit = if f.is_nan() {
        "NaN"
    } else if f > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    };
    let mut m = Map::new();
    m.insert("$serde_json::private::Number".into(), Value::String(lit.into()));
    serde_json::from_value::<Number>(Value::Object(m)).map(Value::Number).unwrap_or(Value::Null)
}

fn big_int(neg: bool, coef: &str) -> Value {
    let s = if neg && coef != "0" { format!("-{coef}") } else { coef.to_string() };
    serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// Serializers
// ---------------------------------------------------------------------------

impl PgValue {
    /// FastAPI `jsonable_encoder` (no response_model): used by `/data`, `/schemas`, ...
    /// Values Python cannot render (NaN floats, non-finite Decimals,
    /// non-UTF-8 bytes) become `null` here; use [`Self::try_jsonable`] to
    /// detect them (Python answers HTTP 500).
    pub fn to_jsonable(&self) -> Value {
        self.try_jsonable().unwrap_or(Value::Null)
    }

    /// `jsonable_encoder` + Starlette `json.dumps(allow_nan=False)`; `Err`
    /// where Python raises (→ 500).
    pub fn try_jsonable(&self) -> Result<Value, String> {
        Ok(match self {
            PgValue::Null => Value::Null,
            PgValue::Bool(b) => Value::Bool(*b),
            PgValue::Int(i) => Value::from(*i),
            PgValue::Float(f) => {
                if !f.is_finite() {
                    return Err("Out of range float values are not JSON compliant".into());
                }
                float(*f)
            }
            PgValue::Numeric(n) => match n {
                Numeric::Finite { neg, coef, exp } => {
                    if *exp >= 0 {
                        let c = format!("{}{}", coef, "0".repeat(*exp as usize));
                        big_int(*neg, &c)
                    } else {
                        float(n.to_f64())
                    }
                }
                _ => return Err("'>=' not supported between instances of 'str' and 'int'".into()),
            },
            PgValue::Text(s) => Value::String(s.clone()),
            PgValue::Bytes(b) => Value::String(
                String::from_utf8(b.clone()).map_err(|_| "'utf-8' codec can't decode bytes".to_string())?,
            ),
            PgValue::Date(d) => Value::String(fmt_date(d)),
            PgValue::Time { micros, tz } => Value::String(fmt_time(*micros, *tz, false)),
            PgValue::DateTime { dt, utc } => Value::String(fmt_datetime(dt, *utc, 'T', false)),
            PgValue::Interval(t) => float(timedelta_seconds(*t)),
            PgValue::Uuid(s) => Value::String(s.clone()),
            PgValue::Ip { text, .. } => Value::String(text.clone()),
            PgValue::Array(items) | PgValue::Tuple(items) => {
                Value::Array(items.iter().map(|v| v.try_jsonable()).collect::<Result<_, _>>()?)
            }
            PgValue::Record(fields) => {
                let mut m = Map::new();
                for (k, v) in fields {
                    m.insert(k.clone(), v.try_jsonable()?);
                }
                Value::Object(m)
            }
        })
    }

    /// Pydantic `mode="json"` (response_model with `Any`): `/query`, nl-query.
    pub fn to_pydantic(&self) -> Value {
        self.try_pydantic().unwrap_or(Value::Null)
    }

    /// Pydantic serialization; `Err` where pydantic raises (→ 500).
    pub fn try_pydantic(&self) -> Result<Value, String> {
        Ok(match self {
            PgValue::Float(f) => float(*f),
            PgValue::Numeric(n) => Value::String(n.py_str()),
            PgValue::Bytes(b) => Value::String(
                String::from_utf8(b.clone()).map_err(|_| "Error serializing to JSON: invalid utf-8 sequence".to_string())?,
            ),
            PgValue::Time { micros, tz } => Value::String(fmt_time(*micros, *tz, true)),
            PgValue::DateTime { dt, utc } => Value::String(fmt_datetime(dt, *utc, 'T', true)),
            PgValue::Interval(t) => Value::String(timedelta_iso(*t)),
            PgValue::Array(items) | PgValue::Tuple(items) => {
                Value::Array(items.iter().map(|v| v.try_pydantic()).collect::<Result<_, _>>()?)
            }
            PgValue::Record(_) => return Err("Unable to serialize unknown type: <class 'asyncpg.Record'>".into()),
            other => other.try_jsonable()?,
        })
    }

    /// `json.dumps(..., default=str)`: SSE result events and agent tool payloads.
    pub fn to_py_json(&self) -> Value {
        match self {
            PgValue::Null => Value::Null,
            PgValue::Bool(b) => Value::Bool(*b),
            PgValue::Int(i) => Value::from(*i),
            PgValue::Float(f) => {
                if f.is_finite() {
                    float(*f)
                } else {
                    special_number(*f)
                }
            }
            PgValue::Text(s) => Value::String(s.clone()),
            PgValue::Array(items) | PgValue::Tuple(items) => {
                Value::Array(items.iter().map(|v| v.to_py_json()).collect())
            }
            other => Value::String(other.py_str()),
        }
    }

    /// Python `str(value)`.
    pub fn py_str(&self) -> String {
        match self {
            PgValue::Text(s) => s.clone(),
            PgValue::Numeric(n) => n.py_str(),
            PgValue::Date(d) => fmt_date(d),
            PgValue::Time { micros, tz } => fmt_time(*micros, *tz, false),
            PgValue::DateTime { dt, utc } => fmt_datetime(dt, *utc, ' ', false),
            PgValue::Interval(t) => timedelta_str(*t),
            PgValue::Uuid(s) => s.clone(),
            PgValue::Ip { text, .. } => text.clone(),
            PgValue::Record(fields) => {
                let mut s = String::from("<Record");
                for (k, v) in fields {
                    s.push_str(&format!(" {k}={}", v.py_repr()));
                }
                s.push('>');
                s
            }
            other => other.py_repr(),
        }
    }

    /// Python `repr(value)`.
    pub fn py_repr(&self) -> String {
        match self {
            PgValue::Null => "None".into(),
            PgValue::Bool(b) => if *b { "True".into() } else { "False".into() },
            PgValue::Int(i) => i.to_string(),
            PgValue::Float(f) => py_float_str(*f),
            PgValue::Numeric(n) => format!("Decimal('{}')", n.py_str()),
            PgValue::Text(s) => py_repr_str(s),
            PgValue::Bytes(b) => bytes_repr(b),
            PgValue::Date(d) => format!("datetime.date({}, {}, {})", d.year(), d.month(), d.day()),
            PgValue::Time { micros, tz } => {
                let (h, m, s, us) = split_time(*micros);
                let mut args = vec![h.to_string(), m.to_string()];
                if s != 0 || us != 0 {
                    args.push(s.to_string());
                }
                if us != 0 {
                    args.push(us.to_string());
                }
                if let Some(off) = tz {
                    args.push(format!("tzinfo={}", tz_repr(*off)));
                }
                format!("datetime.time({})", args.join(", "))
            }
            PgValue::DateTime { dt, utc } => {
                let mut args = vec![
                    dt.year().to_string(),
                    dt.month().to_string(),
                    dt.day().to_string(),
                    dt.hour().to_string(),
                    dt.minute().to_string(),
                ];
                let us = dt.nanosecond() / 1000;
                if dt.second() != 0 || us != 0 {
                    args.push(dt.second().to_string());
                }
                if us != 0 {
                    args.push(us.to_string());
                }
                if *utc {
                    args.push("tzinfo=datetime.timezone.utc".into());
                }
                format!("datetime.datetime({})", args.join(", "))
            }
            PgValue::Interval(t) => timedelta_repr(*t),
            PgValue::Uuid(s) => format!("UUID('{s}')"),
            PgValue::Ip { text, v6, kind } => {
                let v = if *v6 { "6" } else { "4" };
                let k = match kind {
                    IpKind::Address => "Address",
                    IpKind::Interface => "Interface",
                    IpKind::Network => "Network",
                };
                format!("IPv{v}{k}('{text}')")
            }
            PgValue::Array(items) => {
                format!("[{}]", items.iter().map(|v| v.py_repr()).collect::<Vec<_>>().join(", "))
            }
            PgValue::Tuple(items) => {
                let inner: Vec<String> = items.iter().map(|v| v.py_repr()).collect();
                if inner.len() == 1 {
                    format!("({},)", inner[0])
                } else {
                    format!("({})", inner.join(", "))
                }
            }
            PgValue::Record(_) => self.py_str(),
        }
    }

    /// Python `float(value)` (used by chart data); `Err` mirrors the Python exception text.
    pub fn py_float(&self) -> Result<f64, String> {
        match self {
            PgValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            PgValue::Int(i) => Ok(*i as f64),
            PgValue::Float(f) => Ok(*f),
            PgValue::Numeric(n) => Ok(n.to_f64()),
            PgValue::Text(s) => parse_py_float(s)
                .ok_or_else(|| format!("could not convert string to float: {}", py_repr_str(s))),
            PgValue::Null => Err("float() argument must be a string or a real number, not 'NoneType'".into()),
            other => Err(format!(
                "float() argument must be a string or a real number, not '{}'",
                other.py_type_name()
            )),
        }
    }

    /// Python truthiness (`value or 0`).
    pub fn py_truthy(&self) -> bool {
        match self {
            PgValue::Null => false,
            PgValue::Bool(b) => *b,
            PgValue::Int(i) => *i != 0,
            PgValue::Float(f) => *f != 0.0,
            PgValue::Numeric(Numeric::Finite { coef, .. }) => coef != "0",
            PgValue::Numeric(_) => true,
            PgValue::Text(s) => !s.is_empty(),
            PgValue::Bytes(b) => !b.is_empty(),
            PgValue::Interval(t) => *t != 0,
            PgValue::Array(v) | PgValue::Tuple(v) => !v.is_empty(),
            PgValue::Record(v) => !v.is_empty(),
            _ => true,
        }
    }

    fn py_type_name(&self) -> &'static str {
        match self {
            PgValue::Null => "NoneType",
            PgValue::Bool(_) => "bool",
            PgValue::Int(_) => "int",
            PgValue::Float(_) => "float",
            PgValue::Numeric(_) => "decimal.Decimal",
            PgValue::Text(_) => "str",
            PgValue::Bytes(_) => "bytes",
            PgValue::Date(_) => "datetime.date",
            PgValue::Time { .. } => "datetime.time",
            PgValue::DateTime { .. } => "datetime.datetime",
            PgValue::Interval(_) => "datetime.timedelta",
            PgValue::Uuid(_) => "UUID",
            PgValue::Ip { .. } => "IPv4Address",
            PgValue::Array(_) => "list",
            PgValue::Tuple(_) => "tuple",
            PgValue::Record(_) => "asyncpg.Record",
        }
    }
}

fn tz_repr(minutes: i32) -> String {
    if minutes == 0 {
        return "datetime.timezone.utc".into();
    }
    let secs = minutes as i64 * 60;
    let (days, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    if days != 0 {
        format!("datetime.timezone(datetime.timedelta(days={days}, seconds={s}))")
    } else {
        format!("datetime.timezone(datetime.timedelta(seconds={s}))")
    }
}

/// Python `float(str)` (subset: decimal / scientific literals, inf, nan, underscores not allowed).
fn parse_py_float(s: &str) -> Option<f64> {
    let t = crate::util::pystr::py_strip(s);
    let lower = t.to_ascii_lowercase();
    let body = lower.trim_start_matches(['+', '-']);
    if matches!(body, "inf" | "infinity" | "nan") {
        return lower.parse::<f64>().ok();
    }
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')) {
        return None;
    }
    t.parse::<f64>().ok()
}

// ---------------------------------------------------------------------------
// Binary decoding (asyncpg codecs)
// ---------------------------------------------------------------------------

struct Rd<'a> {
    b: &'a [u8],
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.b.len() < n {
            return Err("insufficient data in buffer".into());
        }
        let (a, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(a)
    }
    fn i16(&mut self) -> Result<i16, String> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn done(&self) -> Result<(), String> {
        if self.b.is_empty() {
            Ok(())
        } else {
            Err(format!("unexpected trailing {} bytes in buffer", self.b.len()))
        }
    }
}

fn utf8(b: &[u8]) -> Result<String, String> {
    String::from_utf8(b.to_vec()).map_err(|e| {
        let pos = e.utf8_error().valid_up_to();
        format!(
            "'utf-8' codec can't decode byte 0x{:02x} in position {pos}: invalid start byte",
            b.get(pos).copied().unwrap_or(0)
        )
    })
}

/// Decode one column value (`None` = SQL NULL) of type `ty`.
pub fn decode(ty: &Type, raw: Option<&[u8]>) -> Result<PgValue, String> {
    let Some(buf) = raw else { return Ok(PgValue::Null) };
    match ty.kind() {
        Kind::Domain(base) => decode(base, Some(buf)),
        Kind::Enum(_) => Ok(PgValue::Text(utf8(buf)?)),
        Kind::Array(elem) => decode_array(buf, &|oid, b| {
            if oid == elem.oid() || oid == 0 {
                decode(elem, Some(b))
            } else {
                decode_oid(oid, b)
            }
        }),
        Kind::Composite(fields) => {
            let mut r = Rd { b: buf };
            let n = r.i32()?;
            let mut out = Vec::new();
            for i in 0..n.max(0) as usize {
                let oid = r.u32()?;
                let len = r.i32()?;
                let v = if len < 0 { None } else { Some(r.take(len as usize)?) };
                let val = match fields.get(i) {
                    Some(f) if f.type_().oid() == oid => decode(f.type_(), v)?,
                    _ => match v {
                        None => PgValue::Null,
                        Some(b) => decode_oid(oid, b)?,
                    },
                };
                let name = fields.get(i).map(|f| f.name().to_string()).unwrap_or_default();
                out.push((name, val));
            }
            Ok(PgValue::Record(out))
        }
        Kind::Range(sub) => decode_range(buf, sub),
        _ => decode_oid(ty.oid(), buf),
    }
}

fn decode_array(buf: &[u8], elem: &dyn Fn(u32, &[u8]) -> Result<PgValue, String>) -> Result<PgValue, String> {
    let mut r = Rd { b: buf };
    let ndim = r.i32()?;
    let _flags = r.i32()?;
    let oid = r.u32()?;
    if ndim <= 0 {
        return Ok(PgValue::Array(vec![]));
    }
    let mut dims = Vec::new();
    for _ in 0..ndim {
        let len = r.i32()?;
        let _lb = r.i32()?;
        dims.push(len.max(0) as usize);
    }
    fn build(
        r: &mut Rd<'_>,
        dims: &[usize],
        oid: u32,
        elem: &dyn Fn(u32, &[u8]) -> Result<PgValue, String>,
    ) -> Result<PgValue, String> {
        let mut out = Vec::with_capacity(dims[0]);
        for _ in 0..dims[0] {
            if dims.len() > 1 {
                out.push(build(r, &dims[1..], oid, elem)?);
            } else {
                let len = r.i32()?;
                if len < 0 {
                    out.push(PgValue::Null);
                } else {
                    let b = r.take(len as usize)?;
                    out.push(elem(oid, b)?);
                }
            }
        }
        Ok(PgValue::Array(out))
    }
    build(&mut r, &dims, oid, elem)
}

fn decode_range(buf: &[u8], sub: &Type) -> Result<PgValue, String> {
    // asyncpg returns an `asyncpg.Range`; rendered here as its PostgreSQL text form.
    let mut r = Rd { b: buf };
    let flags = r.take(1)?[0];
    if flags & 0x01 != 0 {
        return Ok(PgValue::Text("empty".into()));
    }
    let mut lower = String::new();
    let mut upper = String::new();
    if flags & 0x08 == 0 {
        let len = r.i32()?;
        lower = decode(sub, Some(r.take(len.max(0) as usize)?))?.py_str();
    }
    if flags & 0x10 == 0 {
        let len = r.i32()?;
        upper = decode(sub, Some(r.take(len.max(0) as usize)?))?.py_str();
    }
    let lb = if flags & 0x02 != 0 { '[' } else { '(' };
    let ub = if flags & 0x04 != 0 { ']' } else { ')' };
    Ok(PgValue::Text(format!("{lb}{lower},{upper}{ub}")))
}

fn decode_numeric(buf: &[u8]) -> Result<Numeric, String> {
    let mut r = Rd { b: buf };
    let ndigits = r.u16()? as usize;
    let weight = r.i16()? as i64;
    let sign = r.u16()?;
    let dscale = r.u16()? as i64;
    match sign {
        0xC000 => return Ok(Numeric::NaN),
        0xD000 => return Ok(Numeric::Inf),
        0xF000 => return Ok(Numeric::NegInf),
        _ => {}
    }
    if ndigits == 0 {
        return Ok(Numeric::Finite { neg: false, coef: "0".into(), exp: -(dscale as i32) });
    }
    let mut full = String::with_capacity(ndigits * 4);
    for _ in 0..ndigits {
        full.push_str(&format!("{:04}", r.u16()?));
    }
    let frac_count = 4 * ndigits as i64 - 4 * (weight + 1);
    let adj = dscale - frac_count;
    if adj > 0 {
        full.push_str(&"0".repeat(adj as usize));
    } else if adj < 0 {
        let keep = (full.len() as i64 + adj).max(0) as usize;
        full.truncate(keep);
    }
    let coef = full.trim_start_matches('0');
    let coef = if coef.is_empty() { "0".to_string() } else { coef.to_string() };
    Ok(Numeric::Finite { neg: sign == 0x4000, coef, exp: -(dscale as i32) })
}

fn decode_ts(micros: i64, utc: bool) -> Result<PgValue, String> {
    if micros == i64::MAX {
        return Ok(PgValue::DateTime { dt: max_datetime(), utc: false });
    }
    if micros == i64::MIN {
        return Ok(PgValue::DateTime { dt: min_datetime(), utc: false });
    }
    let dt = pg_epoch()
        .checked_add_signed(Duration::microseconds(micros))
        .filter(|d| (1..=9999).contains(&d.year()))
        .ok_or_else(|| "date value out of range".to_string())?;
    Ok(PgValue::DateTime { dt, utc })
}

fn decode_time(micros: i64, tz: Option<i32>) -> Result<PgValue, String> {
    if micros >= 24 * 3_600_000_000 {
        return Err("hour must be in 0..23".into());
    }
    Ok(PgValue::Time { micros, tz })
}

fn fmt_ipv6(b: &[u8]) -> String {
    let h: Vec<u16> = b.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
    // Python ipaddress._compress_hextets: longest run (>1) of zeros, leftmost on ties.
    let (mut best_start, mut best_len) = (usize::MAX, 0usize);
    let (mut cur_start, mut cur_len) = (0usize, 0usize);
    for (i, &x) in h.iter().enumerate() {
        if x == 0 {
            if cur_len == 0 {
                cur_start = i;
            }
            cur_len += 1;
            if cur_len > best_len {
                best_len = cur_len;
                best_start = cur_start;
            }
        } else {
            cur_len = 0;
        }
    }
    let parts: Vec<String> = h.iter().map(|x| format!("{x:x}")).collect();
    if best_len > 1 {
        let left = parts[..best_start].join(":");
        let right = parts[best_start + best_len..].join(":");
        format!("{left}::{right}")
    } else {
        parts.join(":")
    }
}

fn decode_inet(buf: &[u8], cidr: bool) -> Result<PgValue, String> {
    let mut r = Rd { b: buf };
    let fam = r.take(1)?[0];
    let bits = r.take(1)?[0];
    let _is_cidr = r.take(1)?[0];
    let n = r.take(1)?[0] as usize;
    let addr = r.take(n)?;
    let (text, v6, max) = if fam == 3 || n == 16 {
        (fmt_ipv6(addr), true, 128u8)
    } else {
        (addr.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("."), false, 32u8)
    };
    let (text, kind) = if cidr {
        (format!("{text}/{bits}"), IpKind::Network)
    } else if bits != max {
        (format!("{text}/{bits}"), IpKind::Interface)
    } else {
        (text, IpKind::Address)
    };
    Ok(PgValue::Ip { text, v6, kind })
}

fn money_str(cents: i64) -> String {
    let neg = cents < 0;
    let a = (cents as i128).abs();
    let int = (a / 100).to_string();
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{}${}.{:02}", if neg { "-" } else { "" }, grouped, a % 100)
}

fn point(r: &mut Rd<'_>) -> Result<PgValue, String> {
    Ok(PgValue::Tuple(vec![PgValue::Float(r.f64()?), PgValue::Float(r.f64()?)]))
}

/// Decode a value of a (built-in or unknown) type identified only by OID.
pub fn decode_oid(oid: u32, buf: &[u8]) -> Result<PgValue, String> {
    let mut r = Rd { b: buf };
    let v = match oid {
        16 => PgValue::Bool(r.take(1)?[0] != 0),
        21 => PgValue::Int(r.i16()? as i64),
        23 => PgValue::Int(r.i32()? as i64),
        20 => PgValue::Int(r.i64()?),
        26 | 28 | 29 => PgValue::Int(r.u32()? as i64),
        // reg* OID aliases (asyncpg renders the name via text I/O; we only have the OID)
        24 | 2202 | 2203 | 2204 | 2205 | 2206 | 3734 | 3769 | 4089 | 4096 | 4191 => PgValue::Int(r.u32()? as i64),
        5069 => {
            let x = u64::from_be_bytes(r.take(8)?.try_into().unwrap());
            match i64::try_from(x) {
                Ok(i) => PgValue::Int(i),
                Err(_) => PgValue::Numeric(Numeric::Finite { neg: false, coef: x.to_string(), exp: 0 }),
            }
        }
        700 => PgValue::Float(f32::from_be_bytes(r.take(4)?.try_into().unwrap()) as f64),
        701 => PgValue::Float(r.f64()?),
        1700 => return Ok(PgValue::Numeric(decode_numeric(buf)?)),
        790 => PgValue::Text(money_str(r.i64()?)),
        // text-likes: text, varchar, bpchar, name, unknown, xml, json, cstring, "char"
        25 | 1043 | 1042 | 19 | 705 | 142 | 114 | 2275 | 18 => return Ok(PgValue::Text(utf8(buf)?)),
        3802 | 4072 => {
            let rest = r.take(buf.len())?;
            return Ok(PgValue::Text(utf8(rest.get(1..).unwrap_or(&[]))?));
        }
        17 => return Ok(PgValue::Bytes(buf.to_vec())),
        2950 => {
            let b = r.take(16)?;
            let h = hex(b);
            PgValue::Uuid(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
        }
        1082 => {
            let d = r.i32()?;
            let date = if d == i32::MAX {
                NaiveDate::from_ymd_opt(9999, 12, 31).unwrap()
            } else if d == i32::MIN {
                NaiveDate::from_ymd_opt(1, 1, 1).unwrap()
            } else {
                let ord = d as i64 + PG_EPOCH_DAYS_FROM_CE as i64;
                if ord < 1 {
                    return Err("ordinal must be >= 1".into());
                }
                NaiveDate::from_num_days_from_ce_opt(ord as i32)
                    .filter(|x| x.year() <= 9999)
                    .ok_or_else(|| "year is out of range".to_string())?
            };
            PgValue::Date(date)
        }
        1083 => decode_time(r.i64()?, None)?,
        1266 => {
            let t = r.i64()?;
            let off = r.i32()?;
            decode_time(t, Some(-(off / 60)))?
        }
        1114 => decode_ts(r.i64()?, false)?,
        1184 => decode_ts(r.i64()?, true)?,
        1186 => {
            let t = r.i64()?;
            let days = r.i32()?;
            let months = r.i32()?;
            let (years, months) = (months / 12, months % 12);
            let total_days = days as i128 + months as i128 * 30 + years as i128 * 365;
            PgValue::Interval(total_days * 86_400_000_000 + t as i128)
        }
        869 => return decode_inet(buf, false),
        650 => return decode_inet(buf, true),
        829 | 774 => {
            let b = r.take(buf.len())?;
            PgValue::Text(b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":"))
        }
        1560 | 1562 => {
            let nbits = r.i32()?.max(0) as usize;
            let bytes = r.take(buf.len() - 4)?;
            let s: String =
                (0..nbits).map(|i| if bytes[i / 8] & (0x80 >> (i % 8)) != 0 { '1' } else { '0' }).collect();
            PgValue::Text(s)
        }
        27 => {
            let block = r.u32()?;
            let off = r.u16()?;
            PgValue::Tuple(vec![PgValue::Int(block as i64), PgValue::Int(off as i64)])
        }
        3220 => {
            let x = u64::from_be_bytes(r.take(8)?.try_into().unwrap());
            PgValue::Text(format!("{:X}/{:X}", x >> 32, x & 0xffff_ffff))
        }
        2278 => return Ok(PgValue::Null),
        600 => point(&mut r)?,
        628 => PgValue::Tuple(vec![PgValue::Float(r.f64()?), PgValue::Float(r.f64()?), PgValue::Float(r.f64()?)]),
        601 | 603 => PgValue::Tuple(vec![point(&mut r)?, point(&mut r)?]),
        718 => PgValue::Tuple(vec![point(&mut r)?, PgValue::Float(r.f64()?)]),
        2249 => {
            let n = r.i32()?;
            let mut out = Vec::new();
            for _ in 0..n.max(0) {
                let oid = r.u32()?;
                let len = r.i32()?;
                out.push(if len < 0 { PgValue::Null } else { decode_oid(oid, r.take(len as usize)?)? });
            }
            PgValue::Tuple(out)
        }
        _ => {
            if let Some(t) = Type::from_oid(oid) {
                if !matches!(t.kind(), Kind::Simple | Kind::Pseudo) {
                    return decode(&t, Some(buf));
                }
            }
            return Ok(match String::from_utf8(buf.to_vec()) {
                Ok(s) => PgValue::Text(s),
                Err(_) => PgValue::Text(hex(buf)),
            });
        }
    };
    r.done()?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{RESPONSE, dumps};

    fn num(s: &str) -> Numeric {
        // build from a plain decimal literal like "-12.30"
        let neg = s.starts_with('-');
        let s = s.trim_start_matches('-');
        let (i, f) = s.split_once('.').unwrap_or((s, ""));
        let coef = format!("{i}{f}").trim_start_matches('0').to_string();
        Numeric::Finite { neg, coef: if coef.is_empty() { "0".into() } else { coef }, exp: -(f.len() as i32) }
    }

    fn pg_numeric(ndigits: &[u16], weight: i16, sign: u16, dscale: u16) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend((ndigits.len() as u16).to_be_bytes());
        b.extend(weight.to_be_bytes());
        b.extend(sign.to_be_bytes());
        b.extend(dscale.to_be_bytes());
        for d in ndigits {
            b.extend(d.to_be_bytes());
        }
        b
    }

    fn d(v: &PgValue, f: fn(&PgValue) -> Value) -> String {
        dumps(&f(v), RESPONSE)
    }

    #[test]
    fn decimal_str() {
        assert_eq!(num("12.30").py_str(), "12.30");
        assert_eq!(num("1000").py_str(), "1000");
        assert_eq!(num("0.00").py_str(), "0.00");
        assert_eq!(num("0.0000000").py_str(), "0E-7");
        assert_eq!(num("0.0000001").py_str(), "1E-7");
        assert_eq!(num("0.00000010").py_str(), "1.0E-7");
        assert_eq!(num("0.000001").py_str(), "0.000001");
        assert_eq!(num("-0.5").py_str(), "-0.5");
    }

    #[test]
    fn numeric_binary() {
        // 12.30 → digits [12, 3000], weight 0, dscale 2
        let n = decode_numeric(&pg_numeric(&[12, 3000], 0, 0, 2)).unwrap();
        assert_eq!(n.py_str(), "12.30");
        // 1000000 → [100], weight 1, dscale 0
        assert_eq!(decode_numeric(&pg_numeric(&[100], 1, 0, 0)).unwrap().py_str(), "1000000");
        // 0.05 → [500], weight -1, dscale 2
        assert_eq!(decode_numeric(&pg_numeric(&[500], -1, 0, 2)).unwrap().py_str(), "0.05");
        // 0.0000001 → [10], weight -2, dscale 7
        assert_eq!(decode_numeric(&pg_numeric(&[10], -2, 0x4000, 7)).unwrap().py_str(), "-1E-7");
        assert_eq!(decode_numeric(&pg_numeric(&[], 0, 0, 2)).unwrap().py_str(), "0.00");
        assert_eq!(decode_numeric(&pg_numeric(&[], 0, 0xC000, 0)).unwrap(), Numeric::NaN);
    }

    #[test]
    fn numeric_serializers() {
        let v = PgValue::Numeric(num("12.30"));
        assert_eq!(d(&v, PgValue::to_jsonable), "12.3");
        assert_eq!(d(&v, PgValue::to_pydantic), "\"12.30\"");
        assert_eq!(d(&v, PgValue::to_py_json), "\"12.30\"");
        let big = PgValue::Numeric(num("123456789012345678901234567890"));
        assert_eq!(d(&big, PgValue::to_jsonable), "123456789012345678901234567890");
        assert_eq!(d(&PgValue::Numeric(num("0.00")), PgValue::to_jsonable), "0.0");
        assert_eq!(d(&PgValue::Numeric(num("0.0000001")), PgValue::to_jsonable), "1e-07");
        assert!(PgValue::Numeric(Numeric::NaN).try_jsonable().is_err());
        assert_eq!(d(&PgValue::Numeric(Numeric::Inf), PgValue::to_pydantic), "\"Infinity\"");
    }

    #[test]
    fn datetime_formats() {
        let dt = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap().and_hms_micro_opt(3, 4, 5, 120_000).unwrap();
        let naive = PgValue::DateTime { dt, utc: false };
        assert_eq!(d(&naive, PgValue::to_jsonable), "\"2024-01-02T03:04:05.120000\"");
        assert_eq!(d(&naive, PgValue::to_pydantic), "\"2024-01-02T03:04:05.120000\"");
        assert_eq!(naive.py_str(), "2024-01-02 03:04:05.120000");
        let dt = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap().and_hms_opt(3, 4, 5).unwrap();
        let aware = PgValue::DateTime { dt, utc: true };
        assert_eq!(d(&aware, PgValue::to_jsonable), "\"2024-01-02T03:04:05+00:00\"");
        assert_eq!(d(&aware, PgValue::to_pydantic), "\"2024-01-02T03:04:05Z\"");
        assert_eq!(aware.py_str(), "2024-01-02 03:04:05+00:00");
        assert_eq!(aware.py_repr(), "datetime.datetime(2024, 1, 2, 3, 4, 5, tzinfo=datetime.timezone.utc)");
        // timestamptz decode of 0 = 2000-01-01 UTC
        assert_eq!(decode_oid(1184, &0i64.to_be_bytes()).unwrap().py_str(), "2000-01-01 00:00:00+00:00");
        // infinity → naive datetime.max
        assert_eq!(decode_oid(1184, &i64::MAX.to_be_bytes()).unwrap().py_str(), "9999-12-31 23:59:59.999999");
        assert_eq!(decode_oid(1082, &1i32.to_be_bytes()).unwrap().py_str(), "2000-01-02");
        assert_eq!(decode_oid(1082, &(-730_119i32).to_be_bytes()).unwrap().py_str(), "0001-01-01");
    }

    #[test]
    fn time_formats() {
        let t = PgValue::Time { micros: 3_723_500_000, tz: None };
        assert_eq!(t.py_str(), "01:02:03.500000");
        let mut b = 3_723_000_000i64.to_be_bytes().to_vec();
        b.extend((-19800i32).to_be_bytes());
        let tz = decode_oid(1266, &b).unwrap();
        assert_eq!(d(&tz, PgValue::to_jsonable), "\"01:02:03+05:30\"");
        let mut b = 3_723_000_000i64.to_be_bytes().to_vec();
        b.extend(0i32.to_be_bytes());
        let utc = decode_oid(1266, &b).unwrap();
        assert_eq!(d(&utc, PgValue::to_jsonable), "\"01:02:03+00:00\"");
        assert_eq!(d(&utc, PgValue::to_pydantic), "\"01:02:03Z\"");
    }

    #[test]
    fn interval_formats() {
        let s = 1_000_000i128;
        let day = 86_400 * s;
        let cases: &[(i128, &str, &str, &str)] = &[
            (0, "0.0", "PT0S", "0:00:00"),
            (65 * s, "65.0", "PT1M5S", "0:01:05"),
            (day + 3600 * s, "90000.0", "P1DT1H", "1 day, 1:00:00"),
            (-day, "-86400.0", "-P1D", "-1 day, 0:00:00"),
            (-s, "-1.0", "-PT1S", "-1 day, 23:59:59"),
            (s + 500_000, "1.5", "PT1.5S", "0:00:01.500000"),
            (30 * day + 3723 * s + 4, "2595723.000004", "P30DT1H2M3.000004S", "30 days, 1:02:03.000004"),
            (400 * day, "34560000.0", "P1Y35D", "400 days, 0:00:00"),
            (-400 * day + 5 * s, "-34559995.0", "-P1Y34DT23H59M55S", "-400 days, 0:00:05"),
            (3605 * s, "3605.0", "PT1H5S", "1:00:05"),
            (730 * day + 10, "63072000.00001", "P2YT0.00001S", "730 days, 0:00:00.000010"),
        ];
        for (t, j, p, st) in cases {
            let v = PgValue::Interval(*t);
            assert_eq!(d(&v, PgValue::to_jsonable), *j, "{t}");
            assert_eq!(d(&v, PgValue::to_pydantic), format!("\"{p}\""));
            assert_eq!(v.py_str(), *st);
        }
        // 1 year 2 months 3 days → 365 + 60 + 3 days
        let mut b = 0i64.to_be_bytes().to_vec();
        b.extend(3i32.to_be_bytes());
        b.extend(14i32.to_be_bytes());
        assert_eq!(decode_oid(1186, &b).unwrap().py_str(), "428 days, 0:00:00");
        let mut b = 0i64.to_be_bytes().to_vec();
        b.extend(0i32.to_be_bytes());
        b.extend((-14i32).to_be_bytes());
        assert_eq!(decode_oid(1186, &b).unwrap().py_str(), "-425 days, 0:00:00");
    }

    #[test]
    fn misc_types() {
        let u = decode_oid(2950, &[0x12, 0x34, 0x56, 0x78, 0x12, 0x34, 0x56, 0x78, 0x12, 0x34, 0x56, 0x78, 0x12, 0x34, 0x56, 0x78])
            .unwrap();
        assert_eq!(u.py_str(), "12345678-1234-5678-1234-567812345678");
        let b = PgValue::Bytes(b"abc".to_vec());
        assert_eq!(d(&b, PgValue::to_jsonable), "\"abc\"");
        assert_eq!(d(&b, PgValue::to_py_json), "\"b'abc'\"");
        assert_eq!(bytes_repr(b"a'\x00\xff\n"), "b\"a'\\x00\\xff\\n\"");
        assert!(PgValue::Bytes(vec![0xff]).try_pydantic().is_err());
        assert_eq!(d(&PgValue::Float(f32::from_bits(0x3f8c_cccd) as f64), PgValue::to_jsonable), "1.100000023841858");
        assert!(PgValue::Float(f64::NAN).try_jsonable().is_err());
        assert_eq!(d(&PgValue::Float(f64::NAN), PgValue::to_pydantic), "null");
        let inet = decode_inet(&[2, 24, 0, 4, 10, 0, 0, 1], false).unwrap();
        assert_eq!(inet.py_str(), "10.0.0.1/24");
        let mut v6 = vec![3, 128, 0, 16];
        v6.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3, 4]);
        assert_eq!(decode_inet(&v6, false).unwrap().py_str(), "::ffff:102:304");
        assert_eq!(fmt_ipv6(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1]), "2001:db8::1:0:0:1");
        assert_eq!(decode_inet(&[2, 8, 1, 4, 10, 0, 0, 0], true).unwrap().py_str(), "10.0.0.0/8");
        let arr = PgValue::Array(vec![PgValue::Int(1), PgValue::Array(vec![PgValue::Numeric(num("1.5")), PgValue::Null])]);
        assert_eq!(d(&arr, PgValue::to_jsonable), "[1,[1.5,null]]");
        assert_eq!(d(&arr, PgValue::to_pydantic), "[1,[\"1.5\",null]]");
        assert_eq!(arr.py_str(), "[1, [Decimal('1.5'), None]]");
        assert_eq!(money_str(-123456), "-$1,234.56");
    }

    #[test]
    fn array_binary() {
        // int4[] {1,NULL,3}
        let mut b = Vec::new();
        b.extend(1i32.to_be_bytes());
        b.extend(1i32.to_be_bytes());
        b.extend(23u32.to_be_bytes());
        b.extend(3i32.to_be_bytes());
        b.extend(1i32.to_be_bytes());
        for v in [Some(1i32), None, Some(3)] {
            match v {
                Some(x) => {
                    b.extend(4i32.to_be_bytes());
                    b.extend(x.to_be_bytes());
                }
                None => b.extend((-1i32).to_be_bytes()),
            }
        }
        let v = decode(&Type::INT4_ARRAY, Some(&b)).unwrap();
        assert_eq!(v, PgValue::Array(vec![PgValue::Int(1), PgValue::Null, PgValue::Int(3)]));
        let empty = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23];
        assert_eq!(decode(&Type::INT4_ARRAY, Some(&empty)).unwrap(), PgValue::Array(vec![]));
    }

    #[test]
    fn py_json_nan() {
        let v = PgValue::Float(f64::NAN).to_py_json();
        // either a NaN literal (preferred) or null
        let s = dumps(&v, RESPONSE);
        assert!(s == "NaN" || s == "null", "{s}");
    }

    #[test]
    fn unknown_types() {
        assert_eq!(decode_oid(99999, b"abc").unwrap(), PgValue::Text("abc".into()));
        assert_eq!(decode_oid(99999, &[0xff, 0x01]).unwrap(), PgValue::Text("ff01".into()));
        assert_eq!(decode_oid(3802, b"\x01{\"a\": 1}").unwrap(), PgValue::Text("{\"a\": 1}".into()));
    }
}
