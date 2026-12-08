//! Python-compatible JSON encoding (`json.dumps`) for `serde_json::Value`.
//!
//! - floats use Python `repr` (shortest round-trip, `1e+16`, `1e-05`, `2.0`)
//! - `ensure_ascii` escapes everything outside 0x20..=0x7e as `\uXXXX`
//! - separators: compact (`,`/`:`) or Python default (`, `/`: `)

use serde_json::{Map, Number, Value};

#[derive(Clone, Copy)]
pub struct Style {
    pub ensure_ascii: bool,
    pub spaced: bool,
}

/// Starlette `JSONResponse`: `ensure_ascii=False`, compact.
pub const RESPONSE: Style = Style { ensure_ascii: false, spaced: false };
/// `json.dumps(x, ensure_ascii=False)`.
pub const SPACED_UTF8: Style = Style { ensure_ascii: false, spaced: true };
/// `json.dumps(x)`.
pub const SPACED_ASCII: Style = Style { ensure_ascii: true, spaced: true };

pub fn dumps(v: &Value, style: Style) -> String {
    let mut out = String::new();
    write_value(&mut out, v, style);
    out
}

pub fn dumps_utf8_spaced(v: &Value) -> String {
    dumps(v, SPACED_UTF8)
}

fn write_value(out: &mut String, v: &Value, style: Style) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_repr(n)),
        Value::String(s) => write_str(out, s, style.ensure_ascii),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(if style.spaced { ", " } else { "," });
                }
                write_value(out, item, style);
            }
            out.push(']');
        }
        Value::Object(m) => write_map(out, m, style),
    }
}

fn write_map(out: &mut String, m: &Map<String, Value>, style: Style) {
    out.push('{');
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            out.push_str(if style.spaced { ", " } else { "," });
        }
        write_str(out, k, style.ensure_ascii);
        out.push_str(if style.spaced { ": " } else { ":" });
        write_value(out, v, style);
    }
    out.push('}');
}

pub fn write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ensure_ascii && !(' '..='~').contains(&c) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn number_repr(n: &Number) -> String {
    let s = n.to_string();
    if s.contains(['.', 'e', 'E']) || s.contains("inf") || s.contains("NaN") {
        match s.parse::<f64>() {
            Ok(f) => py_float_repr(f),
            Err(_) => s,
        }
    } else {
        // Integers keep arbitrary precision; normalise "-0" like Python int.
        if s == "-0" { "0".to_string() } else { s }
    }
}

/// Python `repr(float)` / `json.dumps(float)`.
pub fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let sign = if f < 0.0 { "-" } else { "" };
    let nd = digits.len() as i32;
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = exp + 1;
            if nd <= int_len {
                format!("{sign}{}{}.0", digits, "0".repeat((int_len - nd) as usize))
            } else {
                let (a, b) = digits.split_at(int_len as usize);
                format!("{sign}{a}.{b}")
            }
        } else {
            format!("{sign}0.{}{}", "0".repeat((-exp - 1) as usize), digits)
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let frac = if rest.is_empty() { String::new() } else { format!(".{rest}") };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{first}{frac}e{esign}{:02}", exp.abs())
    }
}

/// Build a JSON number from an f64 (non-finite → null).
pub fn float(f: f64) -> Value {
    Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
}

/// Python `round(x, 2)` approximation for timing values.
pub fn round2(f: f64) -> f64 {
    let r = (f * 100.0).round() / 100.0;
    // Use the shortest representation to avoid 0.30000000000000004 artefacts.
    format!("{r:.2}").parse().unwrap_or(r)
}

/// Python `round(x, 1)`.
pub fn round1(f: f64) -> f64 {
    let r = (f * 10.0).round() / 10.0;
    format!("{r:.1}").parse().unwrap_or(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats() {
        for (f, s) in [
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (2.0, "2.0"),
            (0.1, "0.1"),
            (123.456, "123.456"),
            (-1.5e-7, "-1.5e-07"),
            (1.2345678901234568e17, "1.2345678901234568e+17"),
            (1e300, "1e+300"),
        ] {
            assert_eq!(py_float_repr(f), s);
        }
    }

    #[test]
    fn dumps_styles() {
        let v = json!({"a": [1, 2.0, "中"], "b": null});
        assert_eq!(dumps(&v, RESPONSE), "{\"a\":[1,2.0,\"中\"],\"b\":null}");
        assert_eq!(dumps(&v, SPACED_ASCII), "{\"a\": [1, 2.0, \"\\u4e2d\"], \"b\": null}");
        assert_eq!(dumps(&json!("\u{7f}\u{1F600}"), SPACED_ASCII), "\"\\u007f\\ud83d\\ude00\"");
    }
}
