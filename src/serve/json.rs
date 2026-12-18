//! Minimal zero-dependency JSON parser/serializer, base64, and SHA-256 helpers for `flash-sh --serve`.

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            JsonVal::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonVal::Num(n) if n.is_finite() && *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_usize(&self) -> Option<usize> {
        self.as_u64().and_then(|v| usize::try_from(v).ok())
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_u64().and_then(|v| u32::try_from(v).ok())
    }

    pub fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&[(String, JsonVal)]> {
        match self {
            JsonVal::Obj(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(JsonVal::as_str)
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(JsonVal::as_bool)
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(JsonVal::as_u64)
    }

    pub fn get_usize(&self, key: &str) -> Option<usize> {
        self.get(key).and_then(JsonVal::as_usize)
    }

    pub fn get_u32(&self, key: &str) -> Option<u32> {
        self.get(key).and_then(JsonVal::as_u32)
    }
}

struct Parser<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            b: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.b.len() && matches!(self.b[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.b.get(self.pos).copied()
    }

    fn parse_val(&mut self, depth: usize) -> Result<JsonVal, String> {
        if depth > 64 {
            return Err("JSON nesting too deep".into());
        }
        let Some(c) = self.peek() else {
            return Err("unexpected end of JSON".into());
        };
        match c {
            b'n' => {
                self.expect_lit(b"null")?;
                Ok(JsonVal::Null)
            }
            b't' => {
                self.expect_lit(b"true")?;
                Ok(JsonVal::Bool(true))
            }
            b'f' => {
                self.expect_lit(b"false")?;
                Ok(JsonVal::Bool(false))
            }
            b'"' => self.parse_str().map(JsonVal::Str),
            b'[' => self.parse_arr(depth + 1),
            b'{' => self.parse_obj(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => Err(format!("unexpected JSON byte at offset {}", self.pos)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.b.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let Some(slice) = self.b.get(self.pos..self.pos + 4) else {
            return Err("truncated \\u escape".into());
        };
        let s = std::str::from_utf8(slice).map_err(|_| "invalid \\u escape")?;
        let v = u16::from_str_radix(s, 16).map_err(|_| "invalid hex in \\u escape")?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_str(&mut self) -> Result<String, String> {
        if self.b.get(self.pos) != Some(&b'"') {
            return Err("expected '\"'".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.b.len() {
            let start = self.pos;
            while self.pos < self.b.len()
                && self.b[self.pos] != b'"'
                && self.b[self.pos] != b'\\'
                && self.b[self.pos] >= 0x20
            {
                self.pos += 1;
            }
            if self.pos > start {
                let s = std::str::from_utf8(&self.b[start..self.pos])
                    .map_err(|_| "invalid UTF-8 in JSON string")?;
                out.push_str(s);
            }
            if self.pos >= self.b.len() {
                return Err("unterminated JSON string".into());
            }
            let c = self.b[self.pos];
            if c == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if c < 0x20 {
                return Err("unescaped control character in JSON string".into());
            }
            self.pos += 1;
            let Some(&esc) = self.b.get(self.pos) else {
                return Err("unterminated escape in JSON string".into());
            };
            self.pos += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000C}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let u1 = self.parse_hex4()?;
                    if (0xD800..=0xDBFF).contains(&u1) {
                        if self.b.get(self.pos..self.pos + 2) != Some(b"\\u") {
                            return Err("unpaired high surrogate in JSON string".into());
                        }
                        self.pos += 2;
                        let u2 = self.parse_hex4()?;
                        if !(0xDC00..=0xDFFF).contains(&u2) {
                            return Err("invalid low surrogate in JSON string".into());
                        }
                        let cp = 0x10000 + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                        let ch = char::from_u32(cp).ok_or("invalid Unicode scalar")?;
                        out.push(ch);
                    } else if (0xDC00..=0xDFFF).contains(&u1) {
                        return Err("unpaired low surrogate in JSON string".into());
                    } else {
                        let ch = char::from_u32(u1 as u32).ok_or("invalid Unicode scalar")?;
                        out.push(ch);
                    }
                }
                _ => return Err(format!("invalid JSON escape \\{}", esc as char)),
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_num(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.b.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.b.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.b.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.b.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.pos]).map_err(|_| "invalid number")?;
        let n: f64 = s.parse().map_err(|_| format!("invalid JSON number: {}", s))?;
        Ok(JsonVal::Num(n))
    }

    fn parse_arr(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_val(depth)?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn parse_obj(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at offset {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_val(depth)?;
            entries.push((key, val));
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }
}

pub fn parse_json(input: &str) -> Result<JsonVal, String> {
    if input.trim().is_empty() {
        return Ok(JsonVal::Obj(Vec::new()));
    }
    let mut p = Parser::new(input);
    let val = p.parse_val(0)?;
    p.skip_ws();
    if p.pos != p.b.len() {
        return Err(format!("trailing bytes after JSON at offset {}", p.pos));
    }
    Ok(val)
}

pub fn escape_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub struct JsonBuf {
    pub buf: String,
}

impl JsonBuf {
    pub fn new() -> Self {
        Self {
            buf: String::with_capacity(256),
        }
    }

    pub fn obj<F: FnOnce(&mut JsonObj)>(&mut self, f: F) {
        self.buf.push('{');
        let mut obj = JsonObj {
            buf: &mut self.buf,
            first: true,
        };
        f(&mut obj);
        self.buf.push('}');
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf.into_bytes()
    }
}

pub struct JsonObj<'a> {
    buf: &'a mut String,
    first: bool,
}

impl<'a> JsonObj<'a> {
    fn key(&mut self, k: &str) {
        if !self.first {
            self.buf.push(',');
        }
        self.first = false;
        escape_json_str(k, self.buf);
        self.buf.push(':');
    }

    pub fn str(&mut self, k: &str, v: &str) {
        self.key(k);
        escape_json_str(v, self.buf);
    }

    pub fn opt_str(&mut self, k: &str, v: Option<&str>) {
        self.key(k);
        match v {
            Some(s) => escape_json_str(s, self.buf),
            None => self.buf.push_str("null"),
        }
    }

    pub fn bool(&mut self, k: &str, v: bool) {
        self.key(k);
        self.buf.push_str(if v { "true" } else { "false" });
    }

    pub fn i64(&mut self, k: &str, v: i64) {
        use std::fmt::Write;
        self.key(k);
        let _ = write!(self.buf, "{}", v);
    }

    pub fn u64(&mut self, k: &str, v: u64) {
        use std::fmt::Write;
        self.key(k);
        let _ = write!(self.buf, "{}", v);
    }

    pub fn opt_u64(&mut self, k: &str, v: Option<u64>) {
        use std::fmt::Write;
        self.key(k);
        match v {
            Some(n) => {
                let _ = write!(self.buf, "{}", n);
            }
            None => self.buf.push_str("null"),
        }
    }

    pub fn arr<F: FnOnce(&mut JsonArr)>(&mut self, k: &str, f: F) {
        self.key(k);
        self.buf.push('[');
        let mut arr = JsonArr {
            buf: self.buf,
            first: true,
        };
        f(&mut arr);
        self.buf.push(']');
    }
}

pub struct JsonArr<'a> {
    buf: &'a mut String,
    first: bool,
}

impl<'a> JsonArr<'a> {
    fn sep(&mut self) {
        if !self.first {
            self.buf.push(',');
        }
        self.first = false;
    }

    pub fn str(&mut self, v: &str) {
        self.sep();
        escape_json_str(v, self.buf);
    }

    pub fn obj<F: FnOnce(&mut JsonObj)>(&mut self, f: F) {
        self.sep();
        self.buf.push('{');
        let mut obj = JsonObj {
            buf: self.buf,
            first: true,
        };
        f(&mut obj);
        self.buf.push('}');
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{:02x}", b);
    }
    out
}

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_ENC[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut pad = 0u8;
    for &b in input.as_bytes() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return Err("invalid base64 padding".into());
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte: {}", b)),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}
