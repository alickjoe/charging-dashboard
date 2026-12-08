//! Pydantic-v2 / FastAPI compatible request validation (422 responses).

use serde_json::{Map, Value, json};

use crate::error::ApiError;

pub struct Body {
    pub obj: Map<String, Value>,
    pub errors: Vec<Value>,
    whole: Value,
}

fn err(ty: &str, loc: Vec<Value>, msg: String, input: &Value, ctx: Option<Value>) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!(ty));
    m.insert("loc".into(), Value::Array(loc));
    m.insert("msg".into(), json!(msg));
    m.insert("input".into(), input.clone());
    if let Some(c) = ctx {
        m.insert("ctx".into(), c);
    }
    Value::Object(m)
}

pub fn unprocessable(errors: Vec<Value>) -> ApiError {
    ApiError::new(422, Value::Array(errors))
}

/// A number literal as Pydantic prints it in messages / ctx.
#[derive(Clone, Copy)]
pub enum Bound {
    I(i64),
    F(f64),
}

impl Bound {
    fn msg(&self) -> String {
        match self {
            Bound::I(i) => i.to_string(),
            Bound::F(f) => {
                if f.fract() == 0.0 {
                    format!("{}", *f as i64)
                } else {
                    crate::json::py_float_repr(*f)
                }
            }
        }
    }
    fn ctx(&self) -> Value {
        match self {
            Bound::I(i) => json!(i),
            Bound::F(f) => crate::json::float(*f),
        }
    }
    fn as_f64(&self) -> f64 {
        match self {
            Bound::I(i) => *i as f64,
            Bound::F(f) => *f,
        }
    }
}

pub fn parse_lax_int(v: &Value) -> Result<i64, (&'static str, &'static str)> {
    match v {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.2e18 {
                    Ok(f as i64)
                } else if f.is_finite() && f.fract() != 0.0 {
                    Err(("int_from_float", "Input should be a valid integer, got a number with a fractional part"))
                } else {
                    Err(("int_parsing", "Input should be a valid integer, unable to parse string as an integer"))
                }
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| ("int_parsing", "Input should be a valid integer, unable to parse string as an integer")),
        _ => Err(("int_type", "Input should be a valid integer")),
    }
}

fn parse_lax_float(v: &Value) -> Result<f64, (&'static str, &'static str)> {
    match v {
        Value::Bool(b) => Ok(*b as i64 as f64),
        Value::Number(n) => Ok(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| ("float_parsing", "Input should be a valid number, unable to parse string as a number")),
        _ => Err(("float_type", "Input should be a valid number")),
    }
}

fn parse_lax_bool(v: &Value) -> Result<bool, (&'static str, &'static str)> {
    const MSG: &str = "Input should be a valid boolean, unable to interpret input";
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match n.as_f64() {
            Some(x) if x == 0.0 => Ok(false),
            Some(x) if x == 1.0 => Ok(true),
            _ => Err(("bool_parsing", MSG)),
        },
        Value::String(s) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err(("bool_parsing", MSG)),
        },
        _ => Err(("bool_type", "Input should be a valid boolean")),
    }
}

/// Parse a raw request body as a JSON object (FastAPI body model).
pub fn parse_body(bytes: &[u8]) -> Result<Body, ApiError> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(unprocessable(vec![err(
            "missing",
            vec![json!("body")],
            "Field required".into(),
            &Value::Null,
            None,
        )]));
    }
    let v: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            let pos = byte_offset(bytes, e.line(), e.column());
            return Err(unprocessable(vec![err(
                "json_invalid",
                vec![json!("body"), json!(pos)],
                "JSON decode error".into(),
                &json!({}),
                Some(json!({"error": e.to_string()})),
            )]));
        }
    };
    match v {
        Value::Object(obj) => Ok(Body { whole: Value::Object(obj.clone()), obj, errors: Vec::new() }),
        other => Err(unprocessable(vec![err(
            "model_attributes_type",
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from".into(),
            &other,
            None,
        )])),
    }
}

fn byte_offset(bytes: &[u8], line: usize, col: usize) -> usize {
    let mut l = 1;
    for (i, b) in bytes.iter().enumerate() {
        if l == line {
            return i + col.saturating_sub(1);
        }
        if *b == b'\n' {
            l += 1;
        }
    }
    bytes.len()
}

impl Body {
    pub fn has(&self, k: &str) -> bool {
        self.obj.contains_key(k)
    }

    fn loc(k: &str) -> Vec<Value> {
        vec![json!("body"), json!(k)]
    }

    fn missing(&mut self, k: &str) {
        let whole = self.whole.clone();
        self.errors.push(err("missing", Self::loc(k), "Field required".into(), &whole, None));
    }

    fn push(&mut self, ty: &str, k: &str, msg: String, input: &Value, ctx: Option<Value>) {
        self.errors.push(err(ty, Self::loc(k), msg, input, ctx));
    }

    fn check_str(&mut self, k: &str, v: &Value, min_len: Option<usize>, max_len: Option<usize>) -> Option<String> {
        match v {
            Value::String(s) => {
                let n = s.chars().count();
                if let Some(min) = min_len {
                    if n < min {
                        let plural = if min == 1 { "character" } else { "characters" };
                        self.push(
                            "string_too_short",
                            k,
                            format!("String should have at least {min} {plural}"),
                            v,
                            Some(json!({"min_length": min})),
                        );
                        return None;
                    }
                }
                if let Some(max) = max_len {
                    if n > max {
                        let plural = if max == 1 { "character" } else { "characters" };
                        self.push(
                            "string_too_long",
                            k,
                            format!("String should have at most {max} {plural}"),
                            v,
                            Some(json!({"max_length": max})),
                        );
                        return None;
                    }
                }
                Some(s.clone())
            }
            _ => {
                self.push("string_type", k, "Input should be a valid string".into(), v, None);
                None
            }
        }
    }

    /// Required `str` field.
    pub fn req_str(&mut self, k: &str, min_len: Option<usize>, max_len: Option<usize>) -> String {
        match self.obj.get(k).cloned() {
            None => {
                self.missing(k);
                String::new()
            }
            Some(v) => self.check_str(k, &v, min_len, max_len).unwrap_or_default(),
        }
    }

    /// `str` field with default.
    pub fn str_or(&mut self, k: &str, default: &str) -> String {
        match self.obj.get(k).cloned() {
            None => default.to_string(),
            Some(v) => self.check_str(k, &v, None, None).unwrap_or_default(),
        }
    }

    /// `Optional[str] = None`.
    pub fn opt_str(&mut self, k: &str) -> Option<String> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(v) => self.check_str(k, &v, None, None),
        }
    }

    fn check_int(&mut self, k: &str, v: &Value, ge: Option<i64>, le: Option<i64>) -> Option<i64> {
        match parse_lax_int(v) {
            Ok(i) => {
                if let Some(g) = ge {
                    if i < g {
                        self.push(
                            "greater_than_equal",
                            k,
                            format!("Input should be greater than or equal to {g}"),
                            v,
                            Some(json!({"ge": g})),
                        );
                        return None;
                    }
                }
                if let Some(l) = le {
                    if i > l {
                        self.push(
                            "less_than_equal",
                            k,
                            format!("Input should be less than or equal to {l}"),
                            v,
                            Some(json!({"le": l})),
                        );
                        return None;
                    }
                }
                Some(i)
            }
            Err((ty, msg)) => {
                self.push(ty, k, msg.into(), v, None);
                None
            }
        }
    }

    pub fn req_int(&mut self, k: &str) -> i64 {
        match self.obj.get(k).cloned() {
            None => {
                self.missing(k);
                0
            }
            Some(v) => self.check_int(k, &v, None, None).unwrap_or(0),
        }
    }

    pub fn int_or(&mut self, k: &str, default: i64, ge: Option<i64>, le: Option<i64>) -> i64 {
        match self.obj.get(k).cloned() {
            None => default,
            Some(v) => self.check_int(k, &v, ge, le).unwrap_or(default),
        }
    }

    pub fn opt_int(&mut self, k: &str, ge: Option<i64>, le: Option<i64>) -> Option<i64> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(v) => self.check_int(k, &v, ge, le),
        }
    }

    fn check_float(&mut self, k: &str, v: &Value, ge: Option<Bound>, le: Option<Bound>) -> Option<f64> {
        match parse_lax_float(v) {
            Ok(f) => {
                if let Some(g) = ge {
                    if f < g.as_f64() {
                        self.push(
                            "greater_than_equal",
                            k,
                            format!("Input should be greater than or equal to {}", g.msg()),
                            v,
                            Some(json!({"ge": g.ctx()})),
                        );
                        return None;
                    }
                }
                if let Some(l) = le {
                    if f > l.as_f64() {
                        self.push(
                            "less_than_equal",
                            k,
                            format!("Input should be less than or equal to {}", l.msg()),
                            v,
                            Some(json!({"le": l.ctx()})),
                        );
                        return None;
                    }
                }
                Some(f)
            }
            Err((ty, msg)) => {
                self.push(ty, k, msg.into(), v, None);
                None
            }
        }
    }

    pub fn float_or(&mut self, k: &str, default: f64, ge: Option<Bound>, le: Option<Bound>) -> f64 {
        match self.obj.get(k).cloned() {
            None => default,
            Some(v) => self.check_float(k, &v, ge, le).unwrap_or(default),
        }
    }

    pub fn opt_float(&mut self, k: &str, ge: Option<Bound>, le: Option<Bound>) -> Option<f64> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(v) => self.check_float(k, &v, ge, le),
        }
    }

    fn check_bool(&mut self, k: &str, v: &Value) -> Option<bool> {
        match parse_lax_bool(v) {
            Ok(b) => Some(b),
            Err((ty, msg)) => {
                self.push(ty, k, msg.into(), v, None);
                None
            }
        }
    }

    pub fn bool_or(&mut self, k: &str, default: bool) -> bool {
        match self.obj.get(k).cloned() {
            None => default,
            Some(v) => self.check_bool(k, &v).unwrap_or(default),
        }
    }

    pub fn opt_bool(&mut self, k: &str) -> Option<bool> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(v) => self.check_bool(k, &v),
        }
    }

    fn check_literal(&mut self, k: &str, v: &Value, options: &[&str]) -> Option<String> {
        if let Value::String(s) = v {
            if options.contains(&s.as_str()) {
                return Some(s.clone());
            }
        }
        let quoted: Vec<String> = options.iter().map(|o| format!("'{o}'")).collect();
        let expected = if quoted.len() <= 1 {
            quoted.join("")
        } else {
            format!("{} or {}", quoted[..quoted.len() - 1].join(", "), quoted[quoted.len() - 1])
        };
        self.push(
            "literal_error",
            k,
            format!("Input should be {expected}"),
            v,
            Some(json!({"expected": expected})),
        );
        None
    }

    pub fn req_literal(&mut self, k: &str, options: &[&str]) -> String {
        match self.obj.get(k).cloned() {
            None => {
                self.missing(k);
                String::new()
            }
            Some(v) => self.check_literal(k, &v, options).unwrap_or_default(),
        }
    }

    pub fn literal_or(&mut self, k: &str, default: &str, options: &[&str]) -> String {
        match self.obj.get(k).cloned() {
            None => default.to_string(),
            Some(v) => self.check_literal(k, &v, options).unwrap_or_else(|| default.to_string()),
        }
    }

    pub fn opt_literal(&mut self, k: &str, options: &[&str]) -> Option<String> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(v) => self.check_literal(k, &v, options),
        }
    }

    /// `list[int]` field. Returns None when absent / null (caller decides default).
    pub fn opt_int_list(&mut self, k: &str) -> Option<Vec<i64>> {
        match self.obj.get(k).cloned() {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    match parse_lax_int(item) {
                        Ok(n) => out.push(n),
                        Err((ty, msg)) => self.errors.push(err(
                            ty,
                            vec![json!("body"), json!(k), json!(i)],
                            msg.into(),
                            item,
                            None,
                        )),
                    }
                }
                Some(out)
            }
            Some(v) => {
                self.push("list_type", k, "Input should be a valid list".into(), &v, None);
                None
            }
        }
    }

    /// Raw access to a value (for nested models).
    pub fn raw(&self, k: &str) -> Option<&Value> {
        self.obj.get(k)
    }

    pub fn push_raw(&mut self, e: Value) {
        self.errors.push(e);
    }

    pub fn finish(self) -> Result<(), ApiError> {
        if self.errors.is_empty() { Ok(()) } else { Err(unprocessable(self.errors)) }
    }

    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn whole(&self) -> &Value {
        &self.whole
    }
}

pub fn make_err(ty: &str, loc: Vec<Value>, msg: String, input: &Value, ctx: Option<Value>) -> Value {
    err(ty, loc, msg, input, ctx)
}

/// Query/path parameter int parsing (422 with loc ["query"|"path", name]).
pub fn param_int(kind: &str, name: &str, raw: Option<&str>, default: Option<i64>, ge: Option<i64>, le: Option<i64>, errors: &mut Vec<Value>) -> i64 {
    let Some(raw) = raw else {
        if let Some(d) = default {
            return d;
        }
        errors.push(err("missing", vec![json!(kind), json!(name)], "Field required".into(), &Value::Null, None));
        return 0;
    };
    let input = json!(raw);
    match raw.trim().parse::<i64>() {
        Ok(i) => {
            if let Some(g) = ge {
                if i < g {
                    errors.push(err(
                        "greater_than_equal",
                        vec![json!(kind), json!(name)],
                        format!("Input should be greater than or equal to {g}"),
                        &input,
                        Some(json!({"ge": g})),
                    ));
                    return 0;
                }
            }
            if let Some(l) = le {
                if i > l {
                    errors.push(err(
                        "less_than_equal",
                        vec![json!(kind), json!(name)],
                        format!("Input should be less than or equal to {l}"),
                        &input,
                        Some(json!({"le": l})),
                    ));
                    return 0;
                }
            }
            i
        }
        Err(_) => {
            let (ty, msg) = match raw.trim().parse::<f64>() {
                Ok(f) if f.is_finite() && f.fract() == 0.0 => return f as i64,
                Ok(f) if f.is_finite() => ("int_from_float", "Input should be a valid integer, got a number with a fractional part"),
                _ => ("int_parsing", "Input should be a valid integer, unable to parse string as an integer"),
            };
            errors.push(err(ty, vec![json!(kind), json!(name)], msg.into(), &input, None));
            0
        }
    }
}

pub fn param_missing(kind: &str, name: &str, errors: &mut Vec<Value>) {
    errors.push(err("missing", vec![json!(kind), json!(name)], "Field required".into(), &Value::Null, None));
}
