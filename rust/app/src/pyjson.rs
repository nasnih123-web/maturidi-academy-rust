//! Python-`json`-compatible serialisation (ADR-190).
//!
//! The domain-event dispatcher must PUBLISH exactly the bytes the
//! Python dispatcher published: `json.dumps(message, ensure_ascii=False)`
//! over a dict whose `payload` came from `json.loads` of the stored
//! column. `serde_json` differs from CPython in three places that
//! matter here: separators (`", "` / `": "` in Python), float
//! formatting (`repr(float)`: `1e-05`, `1e+16`, `100.0`, `Infinity`)
//! and integers wider than 64 bits (Python keeps them exact). So the
//! payload is NOT round-tripped through `serde_json::Value`: the stored
//! JSON text is parsed here into a tree that keeps every number token
//! raw, and dumped back the way CPython would.
//!
//! Parsing follows `json.loads` (`json/decoder.py`, `scanner.py`):
//! duplicate object keys keep the FIRST position and the LAST value
//! (dict assignment), a number token with `.`, `e` or `E` is a float
//! (`float(token)`), anything else an exact int; `NaN`, `Infinity`,
//! `-Infinity` literals are accepted (Python accepts them by default).

use std::fmt::Write as _;

/// A JSON value as `json.loads` would build it.
#[derive(Debug, Clone, PartialEq)]
pub enum PyJson {
    Null,
    Bool(bool),
    /// Exact integer, kept as its decimal digits (optional leading `-`).
    Int(String),
    Float(f64),
    Str(String),
    List(Vec<PyJson>),
    /// Insertion-ordered (`dict` keeps the first position of a key).
    Dict(Vec<(String, PyJson)>),
}

impl PyJson {
    pub fn str(s: impl Into<String>) -> Self {
        PyJson::Str(s.into())
    }
    pub fn int(n: i64) -> Self {
        PyJson::Int(n.to_string())
    }
    pub fn opt_str(s: Option<&str>) -> Self {
        match s {
            Some(v) => PyJson::Str(v.to_string()),
            None => PyJson::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "json parse error: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// `json.loads(text)`.
pub fn loads(text: &str) -> Result<PyJson, ParseError> {
    let mut p = Parser {
        s: text.as_bytes(),
        src: text,
        i: 0,
    };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(ParseError(format!("extra data at {}", p.i)));
    }
    Ok(v)
}

/// Convert a `serde_json::Value` (already parsed elsewhere) into the
/// Python tree. Numbers keep serde's own text (exact for i64/u64).
pub fn from_value(v: &serde_json::Value) -> PyJson {
    match v {
        serde_json::Value::Null => PyJson::Null,
        serde_json::Value::Bool(b) => PyJson::Bool(*b),
        serde_json::Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                PyJson::Int(n.to_string())
            } else {
                PyJson::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => PyJson::Str(s.clone()),
        serde_json::Value::Array(a) => PyJson::List(a.iter().map(from_value).collect()),
        serde_json::Value::Object(m) => {
            PyJson::Dict(m.iter().map(|(k, v)| (k.clone(), from_value(v))).collect())
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    src: &'a str,
    i: usize,
}

impl Parser<'_> {
    fn err<T>(&self, what: &str) -> Result<T, ParseError> {
        Err(ParseError(format!("{what} at {}", self.i)))
    }

    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, lit: &str) -> bool {
        if self.src[self.i..].starts_with(lit) {
            self.i += lit.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Result<PyJson, ParseError> {
        let Some(&c) = self.s.get(self.i) else {
            return self.err("unexpected end");
        };
        match c {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(PyJson::Str(self.string()?)),
            b'n' if self.eat("null") => Ok(PyJson::Null),
            b't' if self.eat("true") => Ok(PyJson::Bool(true)),
            b'f' if self.eat("false") => Ok(PyJson::Bool(false)),
            b'N' if self.eat("NaN") => Ok(PyJson::Float(f64::NAN)),
            b'I' if self.eat("Infinity") => Ok(PyJson::Float(f64::INFINITY)),
            b'-' if self.src[self.i..].starts_with("-Infinity") => {
                self.i += "-Infinity".len();
                Ok(PyJson::Float(f64::NEG_INFINITY))
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err("unexpected character"),
        }
    }

    fn object(&mut self) -> Result<PyJson, ParseError> {
        self.i += 1;
        let mut items: Vec<(String, PyJson)> = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(PyJson::Dict(items));
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("expected key");
            }
            let key = self.string()?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("expected ':'");
            }
            self.i += 1;
            self.ws();
            let v = self.value()?;
            if let Some(slot) = items.iter_mut().find(|(k, _)| *k == key) {
                slot.1 = v;
            } else {
                items.push((key, v));
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(PyJson::Dict(items));
                }
                _ => return self.err("expected ',' or '}'"),
            }
        }
    }

    fn array(&mut self) -> Result<PyJson, ParseError> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(PyJson::List(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(PyJson::List(items));
                }
                _ => return self.err("expected ',' or ']'"),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let Some(h) = self.src.get(self.i..self.i + 4) else {
            return self.err("short \\u escape");
        };
        let v = u32::from_str_radix(h, 16).map_err(|_| ParseError("bad \\u escape".into()))?;
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let start = self.i;
            while self.i < self.s.len() && self.s[self.i] != b'"' && self.s[self.i] != b'\\' {
                self.i += 1;
            }
            out.push_str(&self.src[start..self.i]);
            match self.s.get(self.i) {
                None => return self.err("unterminated string"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(_) => {
                    self.i += 1;
                    let Some(&e) = self.s.get(self.i) else {
                        return self.err("bad escape");
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp)
                                && self.src[self.i..].starts_with("\\u")
                            {
                                let save = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                } else {
                                    self.i = save;
                                }
                            }
                            // A lone surrogate cannot be a Rust char; Python
                            // would keep it and then fail to UTF-8 encode it
                            // at PUBLISH. Use U+FFFD (documented gap).
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        _ => return self.err("bad escape"),
                    }
                }
            }
        }
    }

    fn number(&mut self) -> Result<PyJson, ParseError> {
        let start = self.i;
        if self.s.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        let digits_start = self.i;
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == digits_start {
            return self.err("bad number");
        }
        let mut is_float = false;
        if self.s.get(self.i) == Some(&b'.') {
            is_float = true;
            self.i += 1;
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        if matches!(self.s.get(self.i), Some(b'e' | b'E')) {
            is_float = true;
            self.i += 1;
            if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        let tok = &self.src[start..self.i];
        if is_float {
            let f: f64 = tok.parse().map_err(|_| ParseError("bad float".into()))?;
            return Ok(PyJson::Float(f));
        }
        // int(token): normalise "-0" and leading zeros like Python's int().
        let (neg, body) = match tok.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, tok),
        };
        let trimmed = body.trim_start_matches('0');
        let digits = if trimmed.is_empty() { "0" } else { trimmed };
        let text = if neg && digits != "0" {
            format!("-{digits}")
        } else {
            digits.to_string()
        };
        Ok(PyJson::Int(text))
    }
}

/// `float.__repr__` — the shortest round-trip digits, laid out like
/// CPython's `float_repr_style = 'short'` (`repr` / `format(x, 'r')`):
/// fixed notation when the decimal exponent is in `[-4, 16)`, else
/// `d[.ddd]e±XX` with at least two exponent digits. JSON spellings for
/// the non-finite values (`json.dumps(allow_nan=True)`).
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    // Rust's `{:e}` is the shortest round-trip representation too.
    let sci = format!("{:e}", f);
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let mant = mant.trim_start_matches('-');
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = (exp + 1) as usize;
            if digits.len() <= int_len {
                out.push_str(&digits);
                for _ in digits.len()..int_len {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&digits[..int_len]);
                out.push('.');
                out.push_str(&digits[int_len..]);
            }
        } else {
            out.push_str("0.");
            for _ in 0..(-exp - 1) {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    out
}

/// `json.encoder.py_encode_basestring` (the `ensure_ascii=False` path).
fn encode_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dump_into(out: &mut String, v: &PyJson) {
    match v {
        PyJson::Null => out.push_str("null"),
        PyJson::Bool(true) => out.push_str("true"),
        PyJson::Bool(false) => out.push_str("false"),
        PyJson::Int(s) => out.push_str(s),
        PyJson::Float(f) => out.push_str(&float_repr(*f)),
        PyJson::Str(s) => encode_str(out, s),
        PyJson::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_into(out, item);
            }
            out.push(']');
        }
        PyJson::Dict(items) => {
            out.push('{');
            for (i, (k, item)) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                encode_str(out, k);
                out.push_str(": ");
                dump_into(out, item);
            }
            out.push('}');
        }
    }
}

/// `json.dumps(v, ensure_ascii=False)` with the default separators.
pub fn dumps(v: &PyJson) -> String {
    let mut out = String::new();
    dump_into(&mut out, v);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_matches_cpython() {
        // Expected strings are CPython 3.12 `repr(float)`.
        let cases: &[(f64, &str)] = &[
            (0.1, "0.1"),
            (100.0, "100.0"),
            (1.5, "1.5"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (9999999999999998.0, "9999999999999998.0"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (0.00012345, "0.00012345"),
            (-2.5e-7, "-2.5e-07"),
            (123456789.125, "123456789.125"),
            (1e300, "1e+300"),
            (-0.0, "-0.0"),
            (f64::INFINITY, "Infinity"),
        ];
        for (f, want) in cases {
            assert_eq!(float_repr(*f), *want, "repr({f:?})");
        }
    }

    #[test]
    fn dumps_matches_python_layout() {
        let v =
            loads(r#"{"b": 1, "a": [1.0, 2e3, "x\u00e9\n", null, true], "c": {"d": -0}, "b": 7}"#)
                .unwrap();
        assert_eq!(
            dumps(&v),
            "{\"b\": 7, \"a\": [1.0, 2000.0, \"xé\\n\", null, true], \"c\": {\"d\": 0}}"
        );
    }

    #[test]
    fn big_ints_stay_exact_and_control_chars_escape() {
        let v = loads("[123456789012345678901234567890, \"\\u0001\\u001f\u{2028}\"]").unwrap();
        assert_eq!(
            dumps(&v),
            "[123456789012345678901234567890, \"\\u0001\\u001f\u{2028}\"]"
        );
    }

    #[test]
    fn surrogate_pairs_combine() {
        let v = loads(r#""\ud83d\ude00""#).unwrap();
        assert_eq!(dumps(&v), "\"😀\"");
    }
}
