//! Zero-dependency Parrot S-Expr 1.0 (L0 DATA_ONLY) codec for Wire 1.0 `+datum`.
//!
//! Strict pure-data parsing and canonical rendering:
//! - Zero `eval`, no cyclic datum labels (`#0=` / `#0#`)
//! - Bounded nesting depth (default 64) and payload size (default 1 MiB - 28 B)
//! - Full support for booleans (`#t`/`#f`), integers, floats, exact rationals,
//!   UTF-8 strings with escapes, symbols, lists/dotted pairs, vectors `#(...)`,
//!   bytevectors `#vu8(...)`, `;` line comments, and nested `#| ... |#` block comments.

use std::fmt;

pub const MAX_DEPTH: usize = 64;
pub const MAX_PAYLOAD_BYTES: usize = (1024 * 1024) - 28;
pub const DATUM_SUFFIX: &str = "+datum";

#[derive(Debug, Clone, PartialEq)]
pub enum SExpr {
    Bool(bool),
    Int(i64),
    Float(f64),
    Rational(i64, i64),
    Str(String),
    Sym(String),
    Pair(Box<SExpr>, Box<SExpr>),
    List(Vec<SExpr>),
    Vector(Vec<SExpr>),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SExprError(pub String);

impl fmt::Display for SExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SExprError: {}", self.0)
    }
}

impl std::error::Error for SExprError {}

pub fn is_datum_type_key(type_key: &str) -> bool {
    type_key.ends_with(DATUM_SUFFIX)
}

pub fn strip_datum_suffix(type_key: &str) -> &str {
    type_key.strip_suffix(DATUM_SUFFIX).unwrap_or(type_key)
}

impl SExpr {
    /// Look up a key in an association list `((k . v) ...)`.
    pub fn alist_get(&self, key: &str) -> Option<&SExpr> {
        let items = match self {
            SExpr::List(v) => v,
            _ => return None,
        };
        for item in items {
            if let SExpr::Pair(k, v) = item {
                match k.as_ref() {
                    SExpr::Sym(s) | SExpr::Str(s) if s == key => return Some(v.as_ref()),
                    _ => {}
                }
            }
        }
        None
    }
}

pub fn parse(input: &str) -> Result<SExpr, SExprError> {
    parse_with_limits(input.as_bytes(), MAX_DEPTH, MAX_PAYLOAD_BYTES)
}

pub fn parse_with_limits(
    input: &[u8],
    max_depth: usize,
    max_bytes: usize,
) -> Result<SExpr, SExprError> {
    if input.len() > max_bytes {
        return Err(SExprError(format!(
            "Payload size {} exceeds max {} bytes",
            input.len(),
            max_bytes
        )));
    }
    let text = std::str::from_utf8(input).map_err(|e| SExprError(format!("Invalid UTF-8: {e}")))?;
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
        max_depth,
    };
    let val = parser.read_datum(0)?;
    parser.skip_ws()?;
    if parser.pos < parser.bytes.len() {
        return Err(SExprError("Trailing tokens after datum".into()));
    }
    Ok(val)
}

fn is_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'[' | b']' | b'"' | b';')
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    max_depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) -> Result<(), SExprError> {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b';' {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else if b == b'#' && self.pos + 1 < self.bytes.len() && self.bytes[self.pos + 1] == b'|'
            {
                self.skip_block_comment()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_block_comment(&mut self) -> Result<(), SExprError> {
        self.pos += 2;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            if self.bytes[self.pos] == b'#'
                && self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos + 1] == b'|'
            {
                depth += 1;
                self.pos += 2;
            } else if self.bytes[self.pos] == b'|'
                && self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos + 1] == b'#'
            {
                depth -= 1;
                self.pos += 2;
            } else {
                self.pos += 1;
            }
        }
        if depth != 0 {
            return Err(SExprError("Unterminated #| ... |# block comment".into()));
        }
        Ok(())
    }

    fn read_datum(&mut self, depth: usize) -> Result<SExpr, SExprError> {
        if depth > self.max_depth {
            return Err(SExprError(format!(
                "S-Expr nesting exceeds max depth {}",
                self.max_depth
            )));
        }
        self.skip_ws()?;
        if self.pos >= self.bytes.len() {
            return Err(SExprError("Unexpected end of input".into()));
        }
        match self.bytes[self.pos] {
            b'(' => self.read_list(depth + 1, b')'),
            b'[' => self.read_list(depth + 1, b']'),
            b'"' => self.read_string(),
            b'#' => self.read_hash(depth),
            b')' | b']' => Err(SExprError("Unexpected closing delimiter".into())),
            _ => self.read_atom(),
        }
    }

    fn read_list(&mut self, depth: usize, closer: u8) -> Result<SExpr, SExprError> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws()?;
            if self.pos >= self.bytes.len() {
                return Err(SExprError("Unterminated list".into()));
            }
            if self.bytes[self.pos] == closer {
                self.pos += 1;
                return Ok(SExpr::List(items));
            }
            if self.bytes[self.pos] == b'.'
                && (self.pos + 1 >= self.bytes.len() || is_delim(self.bytes[self.pos + 1]))
            {
                if items.is_empty() {
                    return Err(SExprError("Unexpected '.' at start of list".into()));
                }
                self.pos += 1;
                let tail = self.read_datum(depth)?;
                self.skip_ws()?;
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != closer {
                    return Err(SExprError("Expected closing delimiter after dotted tail".into()));
                }
                self.pos += 1;
                let mut acc = tail;
                while let Some(item) = items.pop() {
                    acc = SExpr::Pair(Box::new(item), Box::new(acc));
                }
                return Ok(acc);
            }
            items.push(self.read_datum(depth)?);
        }
    }

    fn read_string(&mut self) -> Result<SExpr, SExprError> {
        self.pos += 1;
        let mut out = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                let s = String::from_utf8(out)
                    .map_err(|e| SExprError(format!("Invalid UTF-8 in string: {e}")))?;
                return Ok(SExpr::Str(s));
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return Err(SExprError("Unterminated escape sequence".into()));
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    other => return Err(SExprError(format!("Unsupported escape \\{}", other as char))),
                }
            } else {
                out.push(b);
                self.pos += 1;
            }
        }
        Err(SExprError("Unterminated string literal".into()))
    }

    fn read_hash(&mut self, depth: usize) -> Result<SExpr, SExprError> {
        self.pos += 1;
        if self.pos >= self.bytes.len() {
            return Err(SExprError("Unexpected EOF after '#'".into()));
        }
        if self.bytes[self.pos].is_ascii_digit() {
            return Err(SExprError("Datum labels (#n= / #n#) are forbidden".into()));
        }
        if self.bytes[self.pos..].starts_with(b"vu8(") {
            self.pos += 4;
            let mut raw = Vec::new();
            loop {
                self.skip_ws()?;
                if self.pos >= self.bytes.len() {
                    return Err(SExprError("Unterminated #vu8(...)".into()));
                }
                if self.bytes[self.pos] == b')' {
                    self.pos += 1;
                    return Ok(SExpr::Bytes(raw));
                }
                match self.read_datum(depth + 1)? {
                    SExpr::Int(v) if (0..=255).contains(&v) => raw.push(v as u8),
                    other => {
                        return Err(SExprError(format!("Bytevector element out of range: {other:?}")))
                    }
                }
            }
        }
        if self.bytes[self.pos] == b'(' {
            return match self.read_list(depth + 1, b')')? {
                SExpr::List(v) => Ok(SExpr::Vector(v)),
                _ => Err(SExprError("Dotted pair is not allowed inside vector".into())),
            };
        }
        let start = self.pos;
        while self.pos < self.bytes.len() && !is_delim(self.bytes[self.pos]) {
            self.pos += 1;
        }
        let tok = std::str::from_utf8(&self.bytes[start..self.pos])
            .unwrap_or("")
            .to_ascii_lowercase();
        match tok.as_str() {
            "t" | "true" => Ok(SExpr::Bool(true)),
            "f" | "false" => Ok(SExpr::Bool(false)),
            _ => Err(SExprError(format!("Unsupported # syntax: #{tok}"))),
        }
    }

    fn read_atom(&mut self) -> Result<SExpr, SExprError> {
        let start = self.pos;
        while self.pos < self.bytes.len() && !is_delim(self.bytes[self.pos]) {
            self.pos += 1;
        }
        let tok = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|e| SExprError(format!("Invalid UTF-8 atom: {e}")))?;
        if tok.is_empty() {
            return Err(SExprError("Empty atom".into()));
        }
        if let Some((num_s, den_s)) = tok.split_once('/') {
            if !den_s.contains('/') {
                if let (Ok(n), Ok(d)) = (num_s.parse::<i64>(), den_s.parse::<i64>()) {
                    if d <= 0 {
                        return Err(SExprError(format!("Invalid rational denominator: {tok}")));
                    }
                    return Ok(SExpr::Rational(n, d));
                }
            }
        }
        if let Ok(i) = tok.parse::<i64>() {
            return Ok(SExpr::Int(i));
        }
        if tok.contains('.') || tok.contains('e') || tok.contains('E') {
            if let Ok(f) = tok.parse::<f64>() {
                if f.is_finite() {
                    return Ok(SExpr::Float(f));
                }
            }
        }
        Ok(SExpr::Sym(tok.to_string()))
    }
}

pub fn render(value: &SExpr) -> String {
    let mut out = String::new();
    render_into(value, &mut out);
    out
}

fn render_into(value: &SExpr, out: &mut String) {
    match value {
        SExpr::Bool(true) => out.push_str("#t"),
        SExpr::Bool(false) => out.push_str("#f"),
        SExpr::Int(i) => out.push_str(&i.to_string()),
        SExpr::Float(f) => out.push_str(&f.to_string()),
        SExpr::Rational(n, d) => {
            out.push_str(&n.to_string());
            out.push('/');
            out.push_str(&d.to_string());
        }
        SExpr::Sym(s) => out.push_str(s),
        SExpr::Str(s) => {
            out.push('"');
            for ch in s.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        SExpr::Pair(a, b) => {
            out.push('(');
            render_into(a, out);
            out.push_str(" . ");
            render_into(b, out);
            out.push(')');
        }
        SExpr::List(items) => {
            out.push('(');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                render_into(item, out);
            }
            out.push(')');
        }
        SExpr::Vector(items) => {
            out.push_str("#(");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                render_into(item, out);
            }
            out.push(')');
        }
        SExpr::Bytes(raw) => {
            out.push_str("#vu8(");
            for (idx, b) in raw.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                out.push_str(&b.to_string());
            }
            out.push(')');
        }
    }
}

impl fmt::Display for SExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&render(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("../../../interop/golden-vectors.sexp");

    #[test]
    fn shared_golden_vectors_parse_and_round_trip() {
        let parsed = parse(GOLDEN).expect("golden vectors must parse");
        assert_eq!(parsed.alist_get("spec"), Some(&SExpr::Str("parrot-sexpr-1.0".into())));

        let scalars = parsed.alist_get("scalars").expect("scalars");
        assert_eq!(scalars.alist_get("bool-t"), Some(&SExpr::Bool(true)));
        assert_eq!(scalars.alist_get("bool-f"), Some(&SExpr::Bool(false)));
        assert_eq!(scalars.alist_get("int-pos"), Some(&SExpr::Int(42)));
        assert_eq!(scalars.alist_get("int-neg"), Some(&SExpr::Int(-1024)));
        assert_eq!(
            scalars.alist_get("str-esc"),
            Some(&SExpr::Str("line1\nline2\t\"quoted\"\\slash".into()))
        );
        assert_eq!(scalars.alist_get("sym-val"), Some(&SExpr::Sym("risk-check".into())));
        assert_eq!(scalars.alist_get("null-val"), Some(&SExpr::Sym("null".into())));

        let cols = parsed.alist_get("collections").expect("collections");
        assert_eq!(
            cols.alist_get("list-val"),
            Some(&SExpr::List(vec![SExpr::Int(1), SExpr::Int(2), SExpr::Int(3)]))
        );
        assert_eq!(cols.alist_get("empty-list"), Some(&SExpr::List(vec![])));
        assert_eq!(
            cols.alist_get("vec-val"),
            Some(&SExpr::Vector(vec![SExpr::Int(10), SExpr::Int(20), SExpr::Int(30)]))
        );
        assert_eq!(cols.alist_get("bytes-val"), Some(&SExpr::Bytes(vec![0, 127, 255])));

        let rendered = render(&parsed);
        let reparsed = parse(&rendered).expect("rendered golden must reparse");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn rationals_and_type_key_helpers_work() {
        assert!(is_datum_type_key("bin:merak.eval.Run#v1+datum"));
        assert!(!is_datum_type_key("bin:merak.eval.Run#v1"));
        assert_eq!(strip_datum_suffix("bin:merak.eval.Run#v1+datum"), "bin:merak.eval.Run#v1");

        let v = parse("((price . 1/10) (delta . -3/4))").unwrap();
        assert_eq!(v.alist_get("price"), Some(&SExpr::Rational(1, 10)));
        assert_eq!(v.alist_get("delta"), Some(&SExpr::Rational(-3, 4)));
        assert_eq!(parse(&render(&v)).unwrap(), v);
    }

    #[test]
    fn security_limits_and_malformed_inputs_rejected() {
        assert!(parse("#0=(1 . #0#)").is_err());
        let deep = format!("{}1{}", "(".repeat(70), ")".repeat(70));
        assert!(parse(&deep).is_err());
        assert!(parse_with_limits(b"1234567890", MAX_DEPTH, 4).is_err());
        for bad in ["#vu8(256)", "#vu8(-1)", "(1 2) extra", "#| open", "\"open", ")", "(. 1)"] {
            assert!(parse(bad).is_err(), "expected error for {bad}");
        }
    }
}
