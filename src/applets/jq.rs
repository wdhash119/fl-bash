//! A minimal `jq` (flash-sh's own, used only when no real jq is on PATH).
//!
//! Filters: `.`, `.a.b`, `."a"`, `.[N]`, `.["k"]`, `.[]`, postfix `?`, `|`, `,`, `( )`, literals
//! (numbers, strings, true/false/null), `[ ... ]`, `{k: v, "k": v, k}`, `$name`, comparisons
//! `== != < <= > >=`, `and` `or` `//`, `+ - * / %`, and the functions `keys`, `keys_unsorted`,
//! `length`, `select(f)`, `map(f)`, `not`, `empty`, `type`, `add`, `has(k)`, `to_entries`,
//! `from_entries`, `with_entries(f)`, and the update-assignment operators `|=` `=` `+=` `-=` `*=`
//! `/=` `%=` `//=` on path expressions (`.a`, `.[e]`, `.[]`, `?`, `|`, `,`, `select(f)`, `empty`).
//! Options: -r -j -c -e -n -s, --arg name value, --argjson name json (short flags combine: -rc).
//! Anything else is refused with "jq: error: unsupported ..." and exit status 3.
//!
//! Output follows jq 1.7: 2-space indent, object keys in insertion order, number literals from
//! the input printed as they were written (canonical decimal form), computed numbers in jq's
//! shortest form (1e+17, 1e-05).
use crate::shell::Io;
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;

// ------------------------------------------------------------------ values

#[derive(Clone, Debug, Default)]
pub struct JObj {
    pairs: Vec<(Rc<str>, J)>,
    index: Option<Box<crate::shell::HashMap<Rc<str>, usize>>>,
}

impl std::ops::Deref for JObj {
    type Target = [(Rc<str>, J)];
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.pairs
    }
}

impl JObj {
    const HASH_THRESHOLD: usize = 32;

    fn from_vec(pairs: Vec<(Rc<str>, J)>) -> Self {
        let index = if pairs.len() >= Self::HASH_THRESHOLD {
            let mut m: crate::shell::HashMap<Rc<str>, usize> =
                crate::shell::HashMap::with_capacity_and_hasher(pairs.len(), Default::default());
            for (i, (k, _)) in pairs.iter().enumerate() {
                m.insert(k.clone(), i);
            }
            Some(Box::new(m))
        } else {
            None
        };
        Self { pairs, index }
    }

    #[inline]
    fn get(&self, k: &str) -> Option<&J> {
        if let Some(ref idx) = self.index {
            idx.get(k).map(|&i| &self.pairs[i].1)
        } else {
            self.pairs.iter().find(|(x, _)| &**x == k).map(|(_, v)| v)
        }
    }

    #[inline]
    fn pos(&self, k: &str) -> Option<usize> {
        if let Some(ref idx) = self.index {
            idx.get(k).copied()
        } else {
            self.pairs.iter().position(|(x, _)| &**x == k)
        }
    }

    #[inline]
    fn insert(&mut self, k: Rc<str>, v: J) {
        if let Some(ref mut idx) = self.index {
            if let Some(&pos) = idx.get(&k) {
                self.pairs[pos].1 = v;
            } else {
                let pos = self.pairs.len();
                idx.insert(k.clone(), pos);
                self.pairs.push((k, v));
            }
            return;
        }
        if let Some(e) = self.pairs.iter_mut().find(|(x, _)| *x == k) {
            e.1 = v;
            return;
        }
        self.pairs.push((k, v));
        if self.pairs.len() == Self::HASH_THRESHOLD {
            let mut m: crate::shell::HashMap<Rc<str>, usize> =
                crate::shell::HashMap::with_capacity_and_hasher(Self::HASH_THRESHOLD * 2, Default::default());
            for (i, (ek, _)) in self.pairs.iter().enumerate() {
                m.insert(ek.clone(), i);
            }
            self.index = Some(Box::new(m));
        }
    }

    fn remove_at(&mut self, i: usize) {
        self.pairs.remove(i);
        if self.pairs.len() < Self::HASH_THRESHOLD {
            self.index = None;
        } else if let Some(ref mut idx) = self.index {
            idx.clear();
            for (j, (ek, _)) in self.pairs.iter().enumerate() {
                idx.insert(ek.clone(), j);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    /// value, and the literal text as written in the input (dropped by arithmetic)
    Num(f64, Option<Rc<str>>),
    Str(Rc<str>),
    Arr(Rc<Vec<J>>),
    Obj(Rc<JObj>),
}

impl J {
    fn num(x: f64) -> J {
        J::Num(x, None)
    }
    fn truthy(&self) -> bool {
        !matches!(self, J::Null | J::Bool(false))
    }
    fn kind(&self) -> &'static str {
        match self {
            J::Null => "null",
            J::Bool(_) => "boolean",
            J::Num(..) => "number",
            J::Str(_) => "string",
            J::Arr(_) => "array",
            J::Obj(_) => "object",
        }
    }
    fn rank(&self) -> u8 {
        match self {
            J::Null => 0,
            J::Bool(false) => 1,
            J::Bool(true) => 2,
            J::Num(..) => 3,
            J::Str(_) => 4,
            J::Arr(_) => 5,
            J::Obj(_) => 6,
        }
    }
    fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(o) => o.get(k),
            _ => None,
        }
    }
}

fn dec_parts(s: &str) -> Option<(bool, String, i64)> {
    let (neg, t) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(p) => (&t[..p], t[p + 1..].parse::<i64>().ok()?),
        None => (t, 0),
    };
    let (ip, fp) = match mant.find('.') {
        Some(p) => (&mant[..p], &mant[p + 1..]),
        None => (mant, ""),
    };
    let mut all = String::with_capacity(ip.len() + fp.len());
    all.push_str(ip);
    all.push_str(fp);
    let trimmed_lead = all.trim_start_matches('0');
    if trimmed_lead.is_empty() {
        return Some((false, String::new(), 0));
    }
    let e = exp.checked_sub(fp.len() as i64)?;
    let adj = e.checked_add(trimmed_lead.len() as i64 - 1)?;
    let sig = trimmed_lead.trim_end_matches('0').to_string();
    Some((neg, sig, adj))
}

#[cold]
#[inline(never)]
fn cmp_num_dec(x: f64, lx: Option<&str>, y: f64, ly: Option<&str>) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::*;
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let sx = lx.map(|s| s.to_string()).or_else(|| x.is_finite().then(|| format!("{:e}", x)))?;
    let sy = ly.map(|s| s.to_string()).or_else(|| y.is_finite().then(|| format!("{:e}", y)))?;
    let (na, sa, ea) = dec_parts(&sx)?;
    let (nb, sb, eb) = dec_parts(&sy)?;
    if sa.is_empty() && sb.is_empty() {
        return Some(Equal);
    }
    if sa.is_empty() {
        return Some(if nb { Greater } else { Less });
    }
    if sb.is_empty() {
        return Some(if na { Less } else { Greater });
    }
    if na != nb {
        return Some(if na { Less } else { Greater });
    }
    let mag = ea.cmp(&eb).then_with(|| sa.as_bytes().cmp(sb.as_bytes()));
    Some(if na { mag.reverse() } else { mag })
}

fn cmp_num(x: f64, lx: Option<&str>, y: f64, ly: Option<&str>) -> std::cmp::Ordering {
    if x < y {
        return std::cmp::Ordering::Less;
    }
    if x > y {
        return std::cmp::Ordering::Greater;
    }
    if lx != ly && (lx.is_some() || ly.is_some()) {
        if let Some(ord) = cmp_num_dec(x, lx, y, ly) {
            return ord;
        }
    }
    x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
}

/// jq's total order: null < false < true < numbers < strings < arrays < objects.
fn cmp(a: &J, b: &J) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (ra, rb) = (a.rank(), b.rank());
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (J::Num(x, lx), J::Num(y, ly)) => cmp_num(*x, lx.as_deref(), *y, ly.as_deref()),
        (J::Str(x), J::Str(y)) => x.as_bytes().cmp(y.as_bytes()),
        (J::Arr(x), J::Arr(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                let c = cmp(p, q);
                if c != Equal {
                    return c;
                }
            }
            x.len().cmp(&y.len())
        }
        (J::Obj(x), J::Obj(y)) => {
            // keys (sorted) first, then the values in key order
            let kx = sorted_keys(x);
            let ky = sorted_keys(y);
            let c = kx.iter().map(|k| k.as_bytes()).cmp(ky.iter().map(|k| k.as_bytes()));
            if c != Equal {
                return c;
            }
            for k in &kx {
                let c = cmp(a.get(k).unwrap(), b.get(k).unwrap());
                if c != Equal {
                    return c;
                }
            }
            Equal
        }
        _ => Equal,
    }
}

fn sorted_keys(o: &[(Rc<str>, J)]) -> Vec<Rc<str>> {
    let mut v: Vec<Rc<str>> = o.iter().map(|(k, _)| k.clone()).collect();
    crate::applets::sort_cold(&mut v, |a, b| a.cmp(b));
    v
}

// ------------------------------------------------------------------ JSON parsing

/// Nesting limits. JSON input: jq 1.7's MAX_PARSING_DEPTH. Output: jq prints values nested
/// deeper than this as `<skipped: too deep>`. Filter text and evaluation get limits of their own
/// so no input or program can run the recursive code off a 1 MiB (Windows main thread) stack.
const MAX_PARSE_DEPTH: usize = 256;
const MAX_PRINT_DEPTH: usize = 256;
const MAX_FILTER_DEPTH: usize = 256;
const MAX_EVAL_DEPTH: u32 = 512;
/// Longest filter accepted, in tokens: bounds how deep an operator chain (`1+1+1...`, `a|b|c...`)
/// can make the syntax tree, which is walked and dropped recursively.
const MAX_FILTER_TOKENS: usize = 10000;

thread_local! {
    static EVAL_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn line(&self) -> usize {
        1 + self.s[..self.i.min(self.s.len())].iter().filter(|&&b| b == b'\n').count()
    }
    fn err<T>(&self, msg: &str) -> Result<T, String> {
        Err(msg.to_string())
    }
    fn value(&mut self, depth: usize) -> Result<J, String> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err("Unfinished JSON term at EOF") };
        // like jq 1.7 (MAX_PARSING_DEPTH 256 on its parser stack, where an array takes 1 slot and
        // an object 2: itself and the key being filled): a `[` / `{` opened with 256 slots in
        // use is refused. Keeps the recursive parser well inside a 1 MiB Windows main stack.
        if depth >= MAX_PARSE_DEPTH && (c == b'[' || c == b'{') {
            self.i += 1;
            return self.err("Exceeds depth limit for parsing");
        }
        match c {
            b'{' => {
                self.i += 1;
                let mut v = JObj::default();
                self.ws();
                if self.s.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(J::Obj(Rc::new(v)));
                }
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return self.err("Object keys must be strings");
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    // jq's parser stack holds the object and then its pending key: 2 slots
                    let val = self.value(depth + 2)?;
                    // a repeated key keeps its first position and takes the last value (like jq)
                    v.insert(k, val);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(J::Obj(Rc::new(v)));
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = vec![];
                self.ws();
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(J::Arr(Rc::new(v)));
                }
                loop {
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(J::Arr(Rc::new(v)));
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            b'"' => Ok(J::Str(self.string()?)),
            b't' if self.s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(J::Bool(true))
            }
            b'f' if self.s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) => {
                self.i += 5;
                Ok(J::Bool(false))
            }
            b'n' if self.s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(J::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err("Invalid literal"),
        }
    }
    fn is_token_end(&self, pos: usize) -> bool {
        match self.s.get(pos) {
            None => true,
            Some(&b) => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b':' | b'"' | b'[' | b'{'),
        }
    }
    fn number(&mut self) -> Result<J, String> {
        let st = self.i;
        let s = self.s;
        let mut i = self.i;
        if s.get(i) == Some(&b'-') {
            i += 1;
        }
        let d0 = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        if i == d0 {
            return self.err("Invalid numeric literal");
        }
        if s.get(i) == Some(&b'.') {
            i += 1;
            let f0 = i;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if i == f0 {
                return self.err("Invalid numeric literal");
            }
        }
        if matches!(s.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(s.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            let e0 = i;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if i == e0 {
                return self.err("Invalid numeric literal");
            }
        }
        if !self.is_token_end(i) {
            return self.err("Invalid numeric literal");
        }
        self.i = i;
        let text = std::str::from_utf8(&s[st..i]).unwrap();
        let v: f64 = text.parse().unwrap_or(f64::NAN);
        Ok(J::Num(v, Some(canonical_literal(text).into())))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.i..self.i + 4).ok_or("Invalid escape")?;
        let t = std::str::from_utf8(h).map_err(|_| "Invalid escape")?;
        let v = u32::from_str_radix(t, 16).map_err(|_| "Invalid escape")?;
        self.i += 4;
        Ok(v)
    }
    fn string(&mut self) -> Result<Rc<str>, String> {
        self.i += 1; // opening quote
        let mut out: Vec<u8> = vec![];
        loop {
            let Some(&c) = self.s.get(self.i) else { return self.err("Unfinished string at EOF") };
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let Some(&e) = self.s.get(self.i) else { return self.err("Unfinished string at EOF") };
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                                }
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            } else if (0xDC00..0xE000).contains(&cp) {
                                return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut b = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                        }
                        _ => return self.err("Invalid escape"),
                    }
                }
                c if c < 0x20 => return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped"),
                _ => out.push(c),
            }
        }
        Ok(String::from_utf8_lossy(&out).into())
    }
}

/// decNumber's to-scientific-string for a JSON number literal (what jq 1.7 prints for numbers
/// it read and did not change): `1.50` -> `1.50`, `1e2` -> `1E+2`, `12e-1` -> `1.2`.
fn canonical_literal(t: &str) -> String {
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(p) => (&t[..p], t[p + 1..].parse::<i64>().unwrap_or(0)),
        None => (t, 0),
    };
    let (ip, fp) = match mant.find('.') {
        Some(p) => (&mant[..p], &mant[p + 1..]),
        None => (mant, ""),
    };
    let mut c: String = format!("{}{}", ip, fp).trim_start_matches('0').to_string();
    if c.is_empty() {
        c.push('0');
    }
    let e = exp - fp.len() as i64;
    let adj = e + c.len() as i64 - 1;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if e <= 0 && adj >= -6 {
        if e == 0 {
            out.push_str(&c);
        } else {
            let p = c.len() as i64 + e;
            if p > 0 {
                out.push_str(&c[..p as usize]);
                out.push('.');
                out.push_str(&c[p as usize..]);
            } else {
                out.push_str("0.");
                for _ in 0..(-p) {
                    out.push('0');
                }
                out.push_str(&c);
            }
        }
    } else {
        out.push_str(&c[..1]);
        if c.len() > 1 {
            out.push('.');
            out.push_str(&c[1..]);
        }
        out.push('E');
        out.push(if adj >= 0 { '+' } else { '-' });
        out.push_str(&adj.unsigned_abs().to_string());
    }
    out
}

/// jq 1.7's format for a computed number (jvp_dtoa_fmt: shortest digits, exponent form when the
/// decimal point is far away, exponent with at least two digits).
fn fmt_num(x: f64) -> String {
    if x.is_nan() {
        return "null".into();
    }
    let x = if x.is_infinite() { f64::MAX.copysign(x) } else { x };
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let s = format!("{:e}", x.abs()); // shortest round-trip: "1.5e16"
    let (m, e) = s.split_once('e').unwrap();
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    let e: i64 = e.parse().unwrap();
    let nd = digits.len() as i64;
    let decpt = e + 1;
    let mut out = String::new();
    if x < 0.0 {
        out.push('-');
    }
    if decpt <= -4 || decpt > nd + 15 {
        out.push_str(&digits[..1]);
        if nd > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let ex = decpt - 1;
        out.push(if ex < 0 { '-' } else { '+' });
        use std::fmt::Write as _;
        let _ = write!(out, "{:02}", ex.unsigned_abs());
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decpt >= nd {
        out.push_str(&digits);
        for _ in 0..(decpt - nd) {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

// ------------------------------------------------------------------ output

fn put_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => { use std::fmt::Write as _; let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dump(out: &mut String, v: &J, indent: Option<usize>, level: usize) {
    if level > MAX_PRINT_DEPTH {
        out.push_str("<skipped: too deep>");
        return;
    }
    match v {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Num(x, lit) => match lit {
            Some(l) if !x.is_nan() => out.push_str(l),
            _ => out.push_str(&fmt_num(*x)),
        },
        J::Str(s) => put_str(out, s),
        J::Arr(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, indent, level + 1);
                dump(out, x, indent, level + 1);
            }
            newline(out, indent, level);
            out.push(']');
        }
        J::Obj(o) => {
            if o.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, indent, level + 1);
                put_str(out, k);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                dump(out, x, indent, level + 1);
            }
            newline(out, indent, level);
            out.push('}');
        }
    }
}

fn newline(out: &mut String, indent: Option<usize>, level: usize) {
    if let Some(n) = indent {
        out.push('\n');
        for _ in 0..n * level {
            out.push(' ');
        }
    }
}

// ------------------------------------------------------------------ filter language

#[derive(Debug, Clone)]
enum F {
    Identity,
    /// `.a`, `."a"`, `.["a"]`, `.[n]`: (target, key expression, optional `?`)
    Index(Box<F>, Box<F>, bool),
    Iterate(Box<F>, bool),
    Try(Box<F>),
    Lit(J),
    Var(String),
    Pipe(Box<F>, Box<F>),
    /// `a, b, c`: kept flat, so a long list neither recurses when run nor when dropped
    Comma(Vec<F>),
    Bin(&'static str, Box<F>, Box<F>),
    And(Box<F>, Box<F>),
    Or(Box<F>, Box<F>),
    Alt(Box<F>, Box<F>),
    Neg(Box<F>),
    Collect(Option<Box<F>>),
    /// `{k: v, ...}`: key expression and value expression
    Object(Vec<(F, F)>),
    Call(&'static str, Vec<F>),
    /// `lhs |= f`, `lhs = rhs`, `lhs += rhs` (and `-= *= /= %= //=`): operator, paths, value
    Update(&'static str, Box<F>, Box<F>),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Dot,
    Field(String),
    Num(f64, String),
    Str(String),
    Ident(String),
    Var(String),
    Op(&'static str),
}

impl std::fmt::Display for Tok {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Dot => f.write_str("'.'"),
            Tok::Field(s) => write!(f, "'.{}'", s),
            Tok::Num(_, raw) => write!(f, "'{}'", raw),
            Tok::Str(s) => write!(f, "\"{}\"", s),
            Tok::Ident(s) => write!(f, "'{}'", s),
            Tok::Var(s) => write!(f, "'${}'", s),
            Tok::Op(o) => write!(f, "'{}'", o),
        }
    }
}

#[cold]
#[inline(never)]
fn unsupported_err(what: &str) -> String {
    format!("unsupported: {}", what)
}

#[cold]
#[inline(never)]
fn unsupported_tok(what: &str) -> String {
    format!("unsupported: `{}`", what)
}

fn unsupported<T>(what: &str) -> Result<T, String> {
    Err(unsupported_err(what))
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = vec![];
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '.' {
            if i + 1 < cs.len() && cs[i + 1] == '.' {
                return unsupported("`..`");
            }
            if i + 1 < cs.len() && (cs[i + 1].is_alphabetic() || cs[i + 1] == '_') {
                let mut j = i + 1;
                while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                    j += 1;
                }
                out.push(Tok::Field(cs[i + 1..j].iter().collect()));
                i = j;
                continue;
            }
            if i + 1 < cs.len() && cs[i + 1].is_ascii_digit() {
                // `.5` number
            } else {
                out.push(Tok::Dot);
                i += 1;
                continue;
            }
        }
        if c.is_ascii_digit() || c == '.' {
            let mut j = i;
            while j < cs.len() && (cs[j].is_ascii_digit() || cs[j] == '.') {
                j += 1;
            }
            if j < cs.len() && (cs[j] == 'e' || cs[j] == 'E') {
                let mut k = j + 1;
                if k < cs.len() && (cs[k] == '+' || cs[k] == '-') {
                    k += 1;
                }
                if k < cs.len() && cs[k].is_ascii_digit() {
                    j = k;
                    while j < cs.len() && cs[j].is_ascii_digit() {
                        j += 1;
                    }
                }
            }
            let t: String = cs[i..j].iter().collect();
            let v: f64 = t.parse().map_err(|_| format!("syntax error: bad number {}", t))?;
            out.push(Tok::Num(v, t));
            i = j;
            continue;
        }
        if c == '"' {
            let mut j = i + 1;
            let mut s = String::new();
            loop {
                if j >= cs.len() {
                    return Err("syntax error: unterminated string".into());
                }
                let d = cs[j];
                if d == '"' {
                    j += 1;
                    break;
                }
                if d == '\\' {
                    j += 1;
                    let e = *cs.get(j).ok_or("syntax error: unterminated string")?;
                    match e {
                        '"' => s.push('"'),
                        '\\' => s.push('\\'),
                        '/' => s.push('/'),
                        'b' => s.push('\u{8}'),
                        'f' => s.push('\u{c}'),
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        'u' => {
                            let h: String = cs.get(j + 1..j + 5).ok_or("syntax error: bad \\u escape")?.iter().collect();
                            let cp = u32::from_str_radix(&h, 16).map_err(|_| "syntax error: bad \\u escape")?;
                            s.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                            j += 4;
                        }
                        '(' => return unsupported("string interpolation"),
                        _ => return Err(format!("syntax error: invalid escape \\{}", e)),
                    }
                    j += 1;
                    continue;
                }
                s.push(d);
                j += 1;
            }
            out.push(Tok::Str(s));
            i = j;
            continue;
        }
        if c == '$' {
            let mut j = i + 1;
            while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                j += 1;
            }
            if j == i + 1 {
                return Err("syntax error: `$` without a name".into());
            }
            out.push(Tok::Var(cs[i + 1..j].iter().collect()));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                j += 1;
            }
            if j < cs.len() && cs[j] == ':' && j + 1 < cs.len() && cs[j + 1] == ':' {
                return unsupported("module syntax");
            }
            out.push(Tok::Ident(cs[i..j].iter().collect()));
            i = j;
            continue;
        }
        const OPS: &[&str] = &["//=", "|=", "+=", "-=", "*=", "/=", "%=", "==", "!=", "<=", ">=", "//", "?//", "|", ",", "(", ")", "[", "]", "{", "}", ":", "?", "<", ">", "+", "-", "*", "/", "%", "=", ";", "@"];
        let rest: String = cs[i..(i + 3).min(cs.len())].iter().collect();
        match OPS.iter().find(|o| rest.starts_with(**o)) {
            Some(o) => {
                if matches!(*o, ";" | "@" | "?//") {
                    return Err(unsupported_tok(o));
                }
                out.push(Tok::Op(o));
                i += o.chars().count();
            }
            None => return Err(format!("syntax error: unexpected character '{}'", c)),
        }
    }
    Ok(out)
}

struct P {
    t: Vec<Tok>,
    i: usize,
    /// how many terms (parentheses, arrays, objects ...) are open around the current one
    depth: usize,
}

impl P {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(x)) if *x == o)
    }
    fn is_ident(&self, o: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(x)) if x == o)
    }
    fn expect(&mut self, o: &str) -> Result<(), String> {
        if self.is_op(o) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("syntax error: expected `{}`", o))
        }
    }
    fn pipe(&mut self) -> Result<F, String> {
        // `a | b | c ...` is read in a loop (a long chain must not recurse while parsing)
        let mut parts = vec![];
        loop {
            if self.is_ident("def") || self.is_ident("reduce") || self.is_ident("foreach") || self.is_ident("if") || self.is_ident("try") || self.is_ident("label") || self.is_ident("import") || self.is_ident("include") {
                if let Some(Tok::Ident(x)) = self.peek() {
                    return Err(unsupported_tok(x));
                }
            }
            let l = self.comma()?;
            if self.is_ident("as") {
                return unsupported("`as` bindings");
            }
            parts.push(l);
            if self.is_op("|") {
                self.i += 1;
                continue;
            }
            break;
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Pipe(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
    fn comma(&mut self) -> Result<F, String> {
        let l = self.alt()?;
        if !self.is_op(",") {
            return Ok(l);
        }
        let mut items = vec![l];
        while self.is_op(",") {
            self.i += 1;
            items.push(self.alt()?);
        }
        Ok(F::Comma(items))
    }
    fn alt(&mut self) -> Result<F, String> {
        // right-associative, read in a loop (a long `a // b // c ...` must not recurse)
        let mut parts = vec![self.assign()?];
        while self.is_op("//") {
            self.i += 1;
            parts.push(self.assign()?);
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Alt(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
    /// jq's update-assignment operators: tighter than `//`, looser than `or`, not chained.
    fn assign(&mut self) -> Result<F, String> {
        let l = self.or()?;
        for o in ["|=", "=", "+=", "-=", "*=", "/=", "%=", "//="] {
            if self.is_op(o) {
                self.i += 1;
                let r = self.or()?;
                if ["|=", "=", "+=", "-=", "*=", "/=", "%=", "//="].iter().any(|x| self.is_op(x)) {
                    return Err("syntax error: assignment operators do not chain".into());
                }
                return Ok(F::Update(o_static(o), Box::new(l), Box::new(r)));
            }
        }
        Ok(l)
    }
    fn or(&mut self) -> Result<F, String> {
        let mut l = self.and()?;
        while self.is_ident("or") {
            self.i += 1;
            let r = self.and()?;
            l = F::Or(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<F, String> {
        let mut l = self.cmp()?;
        while self.is_ident("and") {
            self.i += 1;
            let r = self.cmp()?;
            l = F::And(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn cmp(&mut self) -> Result<F, String> {
        let l = self.add()?;
        for o in ["==", "!=", "<=", ">=", "<", ">"] {
            if self.is_op(o) {
                self.i += 1;
                let r = self.add()?;
                if ["==", "!=", "<=", ">=", "<", ">"].iter().any(|x| self.is_op(x)) {
                    return Err("syntax error: comparison operators do not chain".into());
                }
                return Ok(F::Bin(o_static(o), Box::new(l), Box::new(r)));
            }
        }
        Ok(l)
    }
    fn add(&mut self) -> Result<F, String> {
        let mut l = self.mul()?;
        loop {
            let o = if self.is_op("+") {
                "+"
            } else if self.is_op("-") {
                "-"
            } else {
                break;
            };
            self.i += 1;
            let r = self.mul()?;
            l = F::Bin(o, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn mul(&mut self) -> Result<F, String> {
        let mut l = self.unary()?;
        loop {
            let o = if self.is_op("*") {
                "*"
            } else if self.is_op("/") {
                "/"
            } else if self.is_op("%") {
                "%"
            } else {
                break;
            };
            self.i += 1;
            let r = self.unary()?;
            l = F::Bin(o, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn unary(&mut self) -> Result<F, String> {
        if self.is_op("-") {
            self.i += 1;
            let e = self.postfix()?;
            return Ok(F::Neg(Box::new(e)));
        }
        self.postfix()
    }
    fn postfix(&mut self) -> Result<F, String> {
        let mut e = self.term()?;
        // `?` immediately after a postfix step (`.a?`, `.[0]?`, `[]?`) suppresses only that step's
        // indexing/iteration error, never errors from an earlier target (e.g. `.a[]?` on `5` fails on `.a`).
        let mut step_opt = matches!(e, F::Index(_, _, false));
        loop {
            match self.peek() {
                Some(Tok::Field(name)) => {
                    let k = F::Lit(J::Str(name.as_str().into()));
                    self.i += 1;
                    e = F::Index(Box::new(e), Box::new(k), false);
                    step_opt = true;
                }
                Some(Tok::Dot) if matches!(self.t.get(self.i + 1), Some(Tok::Str(_)) | Some(Tok::Op("["))) => {
                    self.i += 1;
                    if let Some(Tok::Str(s)) = self.peek().cloned() {
                        self.i += 1;
                        e = F::Index(Box::new(e), Box::new(F::Lit(J::Str(s.into()))), false);
                        step_opt = true;
                    }
                }
                Some(Tok::Op("[")) => {
                    self.i += 1;
                    if self.is_op("]") {
                        self.i += 1;
                        e = F::Iterate(Box::new(e), false);
                    } else {
                        let k = self.pipe()?;
                        if self.is_op(":") {
                            return unsupported("slices `[a:b]`");
                        }
                        self.expect("]")?;
                        e = F::Index(Box::new(e), Box::new(k), false);
                    }
                    step_opt = true;
                }
                Some(Tok::Op("?")) => {
                    self.i += 1;
                    if step_opt {
                        match &mut e {
                            F::Index(_, _, opt) | F::Iterate(_, opt) => *opt = true,
                            _ => e = F::Try(Box::new(e)),
                        }
                    } else {
                        e = F::Try(Box::new(e));
                    }
                    step_opt = false;
                }
                _ => break,
            }
        }
        Ok(e)
    }
    fn term(&mut self) -> Result<F, String> {
        if self.depth >= MAX_FILTER_DEPTH {
            return Err(format!("syntax error: filter nested too deeply (more than {} levels)", MAX_FILTER_DEPTH));
        }
        self.depth += 1;
        let r = self.term_inner();
        self.depth -= 1;
        r
    }
    fn term_inner(&mut self) -> Result<F, String> {
        let Some(t) = self.peek().cloned() else { return Err("syntax error: unexpected end of filter".into()) };
        self.i += 1;
        Ok(match t {
            Tok::Dot => {
                // `.` followed directly by a string: `."a"`
                if let Some(Tok::Str(s)) = self.peek().cloned() {
                    self.i += 1;
                    F::Index(Box::new(F::Identity), Box::new(F::Lit(J::Str(s.into()))), false)
                } else {
                    F::Identity
                }
            }
            Tok::Field(name) => F::Index(Box::new(F::Identity), Box::new(F::Lit(J::Str(name.into()))), false),
            Tok::Num(v, raw) => F::Lit(J::Num(v, Some(canonical_literal(&raw).into()))),
            Tok::Str(s) => F::Lit(J::Str(s.into())),
            Tok::Var(v) => F::Var(v),
            Tok::Op("(") => {
                let e = self.pipe()?;
                self.expect(")")?;
                e
            }
            Tok::Op("[") => {
                if self.is_op("]") {
                    self.i += 1;
                    F::Collect(None)
                } else {
                    let e = self.pipe()?;
                    self.expect("]")?;
                    F::Collect(Some(Box::new(e)))
                }
            }
            Tok::Op("{") => {
                let mut items = vec![];
                if !self.is_op("}") {
                    loop {
                        let (k, short) = match self.peek().cloned() {
                            Some(Tok::Ident(n)) => {
                                self.i += 1;
                                (F::Lit(J::Str(n.into())), true)
                            }
                            Some(Tok::Str(s)) => {
                                self.i += 1;
                                (F::Lit(J::Str(s.into())), true)
                            }
                            Some(Tok::Var(v)) => {
                                self.i += 1;
                                if self.is_op(":") {
                                    return unsupported("`$name: value` object keys");
                                }
                                items.push((F::Lit(J::Str(v.as_str().into())), F::Var(v)));
                                if self.is_op(",") {
                                    self.i += 1;
                                    continue;
                                }
                                break;
                            }
                            Some(Tok::Op("(")) => {
                                self.i += 1;
                                let e = self.pipe()?;
                                self.expect(")")?;
                                (e, false)
                            }
                            _ => return unsupported("this object key"),
                        };
                        let v = if self.is_op(":") {
                            self.i += 1;
                            self.objval()?
                        } else if short {
                            // `{a}` = `{a: .a}`
                            F::Index(Box::new(F::Identity), Box::new(k.clone()), false)
                        } else {
                            return Err("syntax error: expected `:`".into());
                        };
                        items.push((k, v));
                        if self.is_op(",") {
                            self.i += 1;
                            continue;
                        }
                        break;
                    }
                }
                self.expect("}")?;
                F::Object(items)
            }
            Tok::Ident(name) => match name.as_str() {
                "true" => F::Lit(J::Bool(true)),
                "false" => F::Lit(J::Bool(false)),
                "null" => F::Lit(J::Null),
                "keys" | "keys_unsorted" | "length" | "not" | "empty" | "type" | "add" | "to_entries" | "from_entries" => {
                    if self.is_op("(") {
                        return Err(format!("unsupported: `{}` with arguments", name));
                    }
                    F::Call(o_static(&name), vec![])
                }
                "select" | "map" | "has" | "with_entries" => {
                    self.expect("(")?;
                    let a = self.pipe()?;
                    if self.is_op(";") {
                        return unsupported("extra arguments");
                    }
                    self.expect(")")?;
                    F::Call(o_static(&name), vec![a])
                }
                other => return Err(unsupported_tok(other)),
            },
            Tok::Op(o) => return Err(format!("syntax error: unexpected `{}`", o)),
        })
    }
    /// An object value: like jq, `{a: 1, b: 2}` stops at `,`, so values are "alt" expressions
    /// (pipes need parentheses).
    fn objval(&mut self) -> Result<F, String> {
        let mut parts = vec![self.alt()?];
        while self.is_op("|") {
            self.i += 1;
            parts.push(self.alt()?);
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Pipe(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
}

fn o_static(s: &str) -> &'static str {
    const ALL: &[&str] = &["|=", "=", "+=", "-=", "*=", "/=", "%=", "//=", "==", "!=", "<=", ">=", "<", ">", "keys", "keys_unsorted", "length", "not", "empty", "type", "add", "select", "map", "has", "to_entries", "from_entries", "with_entries"];
    ALL.iter().find(|x| **x == s).copied().unwrap_or("?")
}

fn compile(src: &str) -> Result<F, String> {
    let toks = lex(src)?;
    if toks.len() > MAX_FILTER_TOKENS {
        return Err(format!("syntax error: filter too long (more than {} tokens)", MAX_FILTER_TOKENS));
    }
    if toks.is_empty() {
        return Ok(F::Identity);
    }
    let mut p = P { t: toks, i: 0, depth: 0 };
    let f = p.pipe()?;
    if p.i < p.t.len() {
        return Err(format!("syntax error: unexpected {}", p.t[p.i]));
    }
    Ok(f)
}

// ------------------------------------------------------------------ evaluation

struct Env {
    vars: Vec<(String, J)>,
    env_vars: Option<Rc<Vec<(String, String)>>>,
}

fn index(v: &J, k: &J) -> Result<J, String> {
    match (v, k) {
        (J::Obj(_), J::Str(s)) => Ok(v.get(s).cloned().unwrap_or(J::Null)),
        (J::Null, J::Str(_)) | (J::Null, J::Num(..)) | (J::Null, J::Null) => Ok(J::Null),
        (J::Arr(a), J::Num(n, _)) => {
            if n.is_nan() {
                return Ok(J::Null);
            }
            let n = n.floor();
            let i = if n < 0.0 { a.len() as f64 + n } else { n };
            if i < 0.0 || i >= a.len() as f64 {
                Ok(J::Null)
            } else {
                Ok(a[i as usize].clone())
            }
        }
        (_, J::Str(s)) => Err(format!("Cannot index {} with string \"{}\"", v.kind(), s)),
        _ => Err(format!("Cannot index {} with {}", v.kind(), k.kind())),
    }
}

fn arith(o: &str, a: &J, b: &J) -> Result<J, String> {
    let bad = |verb: &str| -> Result<J, String> {
        Err(format!("{} ({}) and {} ({}) cannot be {}", a.kind(), short(a), b.kind(), short(b), verb))
    };
    match o {
        "+" => match (a, b) {
            (J::Null, x) | (x, J::Null) => Ok(x.clone()),
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x + y)),
            (J::Str(x), J::Str(y)) => {
                let mut s = String::with_capacity(x.len() + y.len());
                s.push_str(x);
                s.push_str(y);
                Ok(J::Str(s.into()))
            }
            (J::Arr(x), J::Arr(y)) => Ok(J::Arr(Rc::new(x.iter().chain(y.iter()).cloned().collect()))),
            (J::Obj(x), J::Obj(y)) => {
                let mut m = (**x).clone();
                for (k, v) in y.iter() {
                    m.insert(k.clone(), v.clone());
                }
                Ok(J::Obj(Rc::new(m)))
            }
            _ => bad("added"),
        },
        "-" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x - y)),
            (J::Arr(x), J::Arr(y)) => Ok(J::Arr(Rc::new(x.iter().filter(|e| !y.iter().any(|f| cmp(e, f).is_eq())).cloned().collect()))),
            _ => bad("subtracted"),
        },
        "*" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x * y)),
            (J::Str(s), J::Num(n, _)) | (J::Num(n, _), J::Str(s)) => {
                const MAX_STR_MUL_BYTES: usize = 64 * 1024 * 1024;
                if *n <= 0.0 || n.is_nan() {
                    Ok(J::Null)
                } else if !n.is_finite() || *n > MAX_STR_MUL_BYTES as f64 {
                    Err("String repeat result too large".into())
                } else {
                    let k = if *n < 1.0 { 1 } else { *n as usize };
                    if s.len().saturating_mul(k) > MAX_STR_MUL_BYTES {
                        return Err("String repeat result too large".into());
                    }
                    Ok(J::Str(s.repeat(k).into()))
                }
            }
            _ => bad("multiplied"),
        },
        "/" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => {
                if *y == 0.0 {
                    return bad("divided because the divisor is zero");
                }
                Ok(J::num(x / y))
            }
            (J::Str(x), J::Str(y)) => {
                let parts: Vec<J> = if x.is_empty() {
                    vec![]
                } else {
                    x.split(&**y).map(|p| J::Str(p.into())).collect()
                };
                Ok(J::Arr(Rc::new(parts)))
            }
            _ => bad("divided"),
        },
        _ => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => {
                if x.is_nan() || y.is_nan() {
                    return Ok(J::num(f64::NAN));
                }
                let yi = y.trunc();
                if yi == 0.0 {
                    return bad("divided because the divisor is zero");
                }
                let xi = x.trunc();
                let r = if xi.is_finite() && yi.is_finite() && xi.abs() < 1e38 && yi.abs() < 1e38 {
                    ((xi as i128) % (yi as i128)) as f64
                } else {
                    xi % yi
                };
                Ok(J::num(r))
            }
            _ => bad("divided"),
        },
    }
}

/// Short rendering of a value for error messages (jq truncates long ones).
fn short(v: &J) -> String {
    let mut s = String::new();
    dump(&mut s, v, None, 0);
    if s.len() > 11 {
        let mut end = 10;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("...");
    }
    s
}

fn length(v: &J) -> Result<J, String> {
    Ok(match v {
        J::Null => J::num(0.0),
        J::Bool(_) => return Err(format!("boolean ({}) has no length", short(v))),
        J::Num(x, l) => {
            if *x < 0.0 {
                J::num(-x)
            } else {
                J::Num(*x, l.clone())
            }
        }
        J::Str(s) => J::num(s.chars().count() as f64),
        J::Arr(a) => J::num(a.len() as f64),
        J::Obj(o) => J::num(o.len() as f64),
    })
}

/// A runtime error. `pass` counts the `?` / try layers it has to go through untouched: an error
/// raised *after* a `?` in the pipeline (by a later filter) is not that `?`'s business.
struct JE {
    msg: String,
    pass: u32,
}

impl From<String> for JE {
    fn from(msg: String) -> JE {
        JE { msg, pass: 0 }
    }
}

type R = Result<(), JE>;

fn collect(f: &F, v: &J, env: &Env) -> Result<Vec<J>, JE> {
    let mut acc = vec![];
    eval(f, v, env, &mut |x| {
        acc.push(x);
        Ok(())
    })?;
    Ok(acc)
}

/// jq 1.7: `[keys_unsorted[] as $k | {key: $k, value: .[$k]}]`
fn to_entries(v: &J) -> Result<J, JE> {
    let ent = |k: J, val: J| J::Obj(Rc::new(JObj::from_vec(vec![("key".into(), k), ("value".into(), val)])));
    match v {
        J::Obj(o) => Ok(J::Arr(Rc::new(o.iter().map(|(k, x)| ent(J::Str(k.clone()), x.clone())).collect()))),
        J::Arr(a) => Ok(J::Arr(Rc::new(a.iter().enumerate().map(|(i, x)| ent(J::num(i as f64), x.clone())).collect()))),
        _ => Err(format!("{} ({}) has no keys", v.kind(), short(v)).into()),
    }
}

/// jq 1.7 (checked entry by entry against the real binary): each entry becomes
/// `{(.key // .name // .Name // .Key): .value}`, later keys win; the key must be a string
/// ("Cannot use number (1) as object key"). Unlike jq 1.6, `k`, `K` and a `.v` value are not read.
fn from_entries(v: &J) -> Result<J, JE> {
    let field = |x: &J, k: &str| -> Result<J, JE> {
        match x {
            J::Obj(_) => Ok(x.get(k).cloned().unwrap_or(J::Null)),
            J::Null => Ok(J::Null),
            _ => Err(format!("Cannot index {} with string \"{}\"", x.kind(), k).into()),
        }
    };
    let mut m = JObj::default();
    for x in iter_items(v)? {
        let mut key = J::Null;
        for k in ["key", "name", "Name", "Key"] {
            key = field(&x, k)?;
            if key.truthy() {
                break;
            }
        }
        let ks: Rc<str> = match &key {
            J::Str(s) => s.clone(),
            other => return Err(format!("Cannot use {} ({}) as object key", other.kind(), short(other)).into()),
        };
        let val = match &x {
            J::Obj(_) => x.get("value").or_else(|| x.get("Value")).cloned().unwrap_or(J::Null),
            _ => field(&x, "value")?,
        };
        m.insert(ks, val);
    }
    Ok(J::Obj(Rc::new(m)))
}

fn iter_items(v: &J) -> Result<Vec<J>, JE> {
    match v {
        J::Arr(a) => Ok(a.to_vec()),
        J::Obj(o) => Ok(o.iter().map(|(_, x)| x.clone()).collect()),
        _ => Err(format!("Cannot iterate over {}{}", v.kind(), if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }).into()),
    }
}

/// Run filter `f` on input `v`, handing each output to `out` as it is produced (so outputs made
/// before an error are still printed, like jq's generators).
fn eval(f: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    // every nested filter (and every stage of a pipe, which runs inside the one before it) is a
    // native stack frame: cap them so a long pipeline cannot overflow the stack
    let d = EVAL_DEPTH.with(|c| {
        let d = c.get() + 1;
        c.set(d);
        d
    });
    let r = if d > MAX_EVAL_DEPTH {
        Err(JE::from(format!("filter nested too deeply when evaluated (more than {} levels)", MAX_EVAL_DEPTH)))
    } else {
        eval_inner(f, v, env, out)
    };
    EVAL_DEPTH.with(|c| c.set(d - 1));
    r
}

fn eval_inner(f: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    match f {
        F::Identity => out(v.clone()),
        F::Lit(j) => out(j.clone()),
        F::Var(n) => match env.vars.iter().find(|(k, _)| k == n) {
            Some((_, j)) => out(j.clone()),
            None if n == "ENV" => {
                let o: Vec<(Rc<str>, J)> = match &env.env_vars {
                    Some(ev) => ev
                        .iter()
                        .map(|(k, v)| (Rc::from(k.as_str()), J::Str(v.as_str().into())))
                        .collect(),
                    None => std::env::vars()
                        .map(|(k, v)| (Rc::from(k.as_str()), J::Str(v.into())))
                        .collect(),
                };
                out(J::Obj(Rc::new(JObj::from_vec(o))))
            }
            None => Err(format!("${} is not defined", n).into()),
        },
        F::Index(t, k, opt) => {
            let ks = collect(k, v, env)?;
            eval(t, v, env, &mut |tv| {
                for kv in &ks {
                    match index(&tv, kv) {
                        Ok(val) => out(val)?,
                        Err(_) if *opt => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })
        }
        F::Iterate(t, opt) => eval(t, v, env, &mut |tv| {
            match iter_items(&tv) {
                Ok(items) => {
                    for x in items {
                        out(x)?;
                    }
                    Ok(())
                }
                Err(_) if *opt => Ok(()),
                Err(e) => Err(e),
            }
        }),
        F::Try(e) => {
            let r = eval(e, v, env, &mut |x| {
                out(x).map_err(|mut e| {
                    e.pass += 1;
                    e
                })
            });
            match r {
                Err(mut e) if e.pass > 0 => {
                    e.pass -= 1;
                    Err(e)
                }
                _ => Ok(()),
            }
        }
        F::Pipe(a, b) => eval(a, v, env, &mut |x| eval(b, &x, env, out)),
        F::Update(o, lhs, rhs) => update(o, lhs, rhs, v, env, out),
        F::Comma(items) => {
            for x in items {
                eval(x, v, env, out)?;
            }
            Ok(())
        }
        F::Bin(o, a, b) => {
            let rs = collect(b, v, env)?;
            let ls = collect(a, v, env)?;
            for r in &rs {
                for l in &ls {
                    out(match *o {
                        "==" => J::Bool(cmp(l, r).is_eq()),
                        "!=" => J::Bool(!cmp(l, r).is_eq()),
                        "<" => J::Bool(cmp(l, r).is_lt()),
                        "<=" => J::Bool(cmp(l, r).is_le()),
                        ">" => J::Bool(cmp(l, r).is_gt()),
                        ">=" => J::Bool(cmp(l, r).is_ge()),
                        _ => arith(o, l, r)?,
                    })?;
                }
            }
            Ok(())
        }
        F::And(a, b) => eval(a, v, env, &mut |l| {
            if !l.truthy() {
                return out(J::Bool(false));
            }
            eval(b, v, env, &mut |r| out(J::Bool(r.truthy())))
        }),
        F::Or(a, b) => eval(a, v, env, &mut |l| {
            if l.truthy() {
                return out(J::Bool(true));
            }
            eval(b, v, env, &mut |r| out(J::Bool(r.truthy())))
        }),
        F::Alt(a, b) => {
            let mut good = vec![];
            eval(a, v, env, &mut |x| {
                if x.truthy() {
                    good.push(x);
                }
                Ok(())
            })?;
            if good.is_empty() {
                eval(b, v, env, out)
            } else {
                for x in good {
                    out(x)?;
                }
                Ok(())
            }
        }
        F::Neg(e) => eval(e, v, env, &mut |x| match x {
            J::Num(n, lit) => {
                let nlit = lit.map(|l| {
                    l.strip_prefix('-')
                        .map(|r| Rc::from(r))
                        .unwrap_or_else(|| Rc::from(format!("-{}", l)))
                });
                out(J::Num(-n, nlit))
            }
            other => Err(format!("{} ({}) cannot be negated", other.kind(), short(&other)).into()),
        }),
        F::Collect(e) => {
            let items = match e {
                Some(e) => collect(e, v, env)?,
                None => vec![],
            };
            out(J::Arr(Rc::new(items)))
        }
        F::Object(items) => {
            // every combination of key and value outputs, like jq
            let mut acc: Vec<JObj> = vec![JObj::default()];
            for (kf, vf) in items {
                let ks = collect(kf, v, env)?;
                let vs = collect(vf, v, env)?;
                let mut next = vec![];
                for base in &acc {
                    for k in &ks {
                        let J::Str(ks) = k else {
                            return Err(format!("Object keys must be strings").into());
                        };
                        for val in &vs {
                            let mut m = base.clone();
                            m.insert(ks.clone(), val.clone());
                            next.push(m);
                        }
                    }
                }
                acc = next;
            }
            for m in acc {
                out(J::Obj(Rc::new(m)))?;
            }
            Ok(())
        }
        F::Call(name, args) => match *name {
            "empty" => Ok(()),
            "not" => out(J::Bool(!v.truthy())),
            "length" => out(length(v)?),
            "type" => out(J::Str(v.kind().into())),
            "keys" | "keys_unsorted" => match v {
                J::Obj(o) => {
                    let ks: Vec<Rc<str>> = if *name == "keys" { sorted_keys(o) } else { o.iter().map(|(k, _)| k.clone()).collect() };
                    out(J::Arr(Rc::new(ks.into_iter().map(J::Str).collect())))
                }
                J::Arr(a) => out(J::Arr(Rc::new((0..a.len()).map(|i| J::num(i as f64)).collect()))),
                _ => Err(format!("{} ({}) has no keys", v.kind(), short(v)).into()),
            },
            "add" => {
                let items = iter_items(v)?;
                let mut acc = J::Null;
                for x in &items {
                    acc = arith("+", &acc, x)?;
                }
                out(acc)
            }
            "has" => eval(&args[0], v, env, &mut |k| {
                let b = match (v, &k) {
                    (J::Null, J::Str(_)) | (J::Null, J::Num(..)) => false,
                    (J::Obj(_), J::Str(s)) => v.get(s).is_some(),
                    (J::Arr(a), J::Num(n, _)) => *n >= 0.0 && (*n as usize) < a.len(),
                    _ => return Err(format!("Cannot check whether {} has a {} key", v.kind(), k.kind()).into()),
                };
                out(J::Bool(b))
            }),
            "select" => eval(&args[0], v, env, &mut |c| if c.truthy() { out(v.clone()) } else { Ok(()) }),
            "to_entries" => out(to_entries(v)?),
            "from_entries" => out(from_entries(v)?),
            "with_entries" => {
                // to_entries | map(f) | from_entries
                let mut res = vec![];
                for x in &iter_items(&to_entries(v)?)? {
                    res.extend(collect(&args[0], x, env)?);
                }
                out(from_entries(&J::Arr(Rc::new(res)))?)
            }
            "map" => {
                let mut res = vec![];
                for x in &iter_items(v)? {
                    res.extend(collect(&args[0], x, env)?);
                }
                out(J::Arr(Rc::new(res)))
            }
            _ => Err(format!("unsupported: {}", name).into()),
        },
    }
}

// ------------------------------------------------------------------ the command

struct Opts {
    raw: bool,
    /// -j / --join-output: like -r, and no newline after each output
    join: bool,
    compact: bool,
    exit_status: bool,
    null_input: bool,
    slurp: bool,
}

pub fn run(args: Vec<String>, io: &Io, cwd: PathBuf) -> i32 {
    run_with_env(args, io, cwd, None)
}

pub fn run_with_env(args: Vec<String>, io: &Io, cwd: PathBuf, env_override: Option<Vec<(String, String)>>) -> i32 {
    let errw = |s: &str| io.write(2, s.as_bytes());
    let mut o = Opts { raw: false, join: false, compact: false, exit_status: false, null_input: false, slurp: false };
    let mut vars: Vec<(String, J)> = vec![];
    let mut filter: Option<String> = None;
    let mut files: Vec<String> = vec![];
    let mut i = 0;
    let mut opts_done = false;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if opts_done || !a.starts_with('-') || a == "-" {
            if filter.is_none() {
                filter = Some(a.clone());
            } else {
                files.push(a.clone());
            }
            continue;
        }
        match a.as_str() {
            "--" => opts_done = true,
            "--raw-output" => o.raw = true,
            "--join-output" => {
                o.raw = true;
                o.join = true
            }
            "--compact-output" => o.compact = true,
            "--exit-status" => o.exit_status = true,
            "--null-input" => o.null_input = true,
            "--slurp" => o.slurp = true,
            "--arg" | "--argjson" => {
                if i + 1 >= args.len() {
                    io.errf(format_args!("jq: {} takes two parameters (e.g. {} varname value)\n", a, a));
                    return 2;
                }
                let name = args[i].clone();
                let val = &args[i + 1];
                i += 2;
                let j = if a == "--arg" {
                    J::Str(val.as_str().into())
                } else {
                    let mut p = Parser { s: val.as_bytes(), i: 0 };
                    match p.value(0).and_then(|v| {
                        p.ws();
                        if p.i < p.s.len() {
                            Err("trailing data".into())
                        } else {
                            Ok(v)
                        }
                    }) {
                        Ok(v) => v,
                        Err(_) => {
                            io.err("jq: Invalid JSON text passed to --argjson\n");
                            return 2;
                        }
                    }
                };
                vars.push((name, j));
            }
            s if !s.starts_with("--") => {
                for c in s[1..].chars() {
                    match c {
                        'r' => o.raw = true,
                        'j' => {
                            o.raw = true;
                            o.join = true
                        }
                        'c' => o.compact = true,
                        'e' => o.exit_status = true,
                        'n' => o.null_input = true,
                        's' => o.slurp = true,
                        _ => {
                            io.errf(format_args!("jq: error: unsupported option -{}\n", c));
                            return 2;
                        }
                    }
                }
            }
            _ => {
                io.errf(format_args!("jq: error: unsupported option {}\n", a));
                return 2;
            }
        }
    }
    let Some(filter) = filter else {
        errw("Usage:\tjq [OPTIONS] FILTER [FILES...]\n");
        return 2;
    };
    let prog = match compile(&filter) {
        Ok(p) => p,
        Err(e) => {
            if e.starts_with("unsupported") {
                io.errf(format_args!("jq: error: {}\n", e));
            } else {
                io.errf(format_args!("jq: error: {}\njq: 1 compile error\n", e));
            }
            return 3;
        }
    };
    let env = Env { vars, env_vars: env_override.map(Rc::new) };
    let mut out = String::new();
    // jq 1.7: the exit status is that of the last input (5 if it hit an error); with -e, an input
    // without errors leaves it to the last value printed so far (none: 4, false/null: 1).
    let mut last_err = false;
    let mut open_err = false;
    let mut last: Option<bool> = None; // truthiness of the last output
    let mut broken = false;
    let mut run_one = |v: &J, loc: &str, out: &mut String| -> bool {
        let r = eval(&prog, v, &env, &mut |r| {
            last = Some(r.truthy());
            match (&r, o.raw) {
                (J::Str(s), true) => out.push_str(s),
                _ => dump(out, &r, if o.compact { None } else { Some(2) }, 0),
            }
            if !o.join {
                out.push('\n');
            }
            if out.len() > 64 * 1024 {
                if !io.write(1, out.as_bytes()) {
                    return Err(JE { msg: String::new(), pass: u32::MAX });
                }
                out.clear();
            }
            Ok(())
        });
        match r {
            Ok(()) => {
                last_err = false;
                true
            }
            Err(e) if e.pass == u32::MAX => false,
            Err(e) => {
                errw_flush(io, out);
                io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                last_err = true;
                true
            }
        }
    };
    let mut parse_failed = false;
    if o.null_input {
        broken = !run_one(&J::Null, "<unknown>", &mut out);
    } else {
        let stdin_only = files.is_empty();
        if stdin_only {
            files.push("-".into());
        }
        let mut all = vec![];
        'files: for f in &files {
            let (name, data) = if f == "-" {
                let mut data = vec![];
                if let Some(mut h) = io.fds[0].as_deref() {
                    let _ = h.read_to_end(&mut data);
                }
                ("<stdin>", data)
            } else {
                let p = crate::path::resolve(&cwd, f);
                match std::fs::read(&p) {
                    Ok(d) => (f.as_str(), d),
                    Err(e) => {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error: Could not open file {}: {}\n", f, crate::shell::io_err_text(&e)));
                        open_err = true;
                        continue;
                    }
                }
            };
            let mut p = Parser { s: &data, i: 0 };
            // a UTF-8 byte order mark is skipped
            if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                p.i = 3;
            }
            // jq reports the line count of what it has read so far (small inputs: all of it)
            let loc = format!("{}:{}", name, data.iter().filter(|&&b| b == b'\n').count());
            loop {
                p.ws();
                if p.i >= p.s.len() {
                    break;
                }
                match p.value(0) {
                    Ok(v) => {
                        if o.slurp {
                            all.push(v);
                        } else if !run_one(&v, &loc, &mut out) {
                            broken = true;
                            break 'files;
                        }
                    }
                    Err(e) => {
                        errw_flush(io, &mut out);
                        let line = p.line();
                        let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                        errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                        parse_failed = true;
                        break 'files;
                    }
                }
            }
        }
        if o.slurp && !parse_failed {
            let v = J::Arr(Rc::new(all));
            broken = !run_one(&v, "<unknown>", &mut out);
        }
    }
    if broken {
        return 141;
    }
    if !out.is_empty() && !io.write(1, out.as_bytes()) {
        return 141;
    }
    if parse_failed || last_err {
        return 5;
    }
    if open_err {
        return 2;
    }
    if o.exit_status {
        return match last {
            None => 4,
            Some(true) => 0,
            Some(false) => 1,
        };
    }
    0
}

/// Write pending stdout before an error message, so the two interleave like jq's.
fn errw_flush(io: &Io, out: &mut String) {
    if !out.is_empty() {
        io.write(1, out.as_bytes());
        out.clear();
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let io = Io::from_std();
    let r = run(args, &io, std::env::current_dir().unwrap_or_default());
    crate::shell::flush_out();
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literals_and_numbers() {
        assert_eq!(canonical_literal("1.50"), "1.50");
        assert_eq!(canonical_literal("1e2"), "1E+2");
        assert_eq!(canonical_literal("12e-1"), "1.2");
        assert_eq!(canonical_literal("0.0000001"), "1E-7");
        assert_eq!(canonical_literal("123e-8"), "0.00000123");
        assert_eq!(canonical_literal("-0"), "-0");
        assert_eq!(canonical_literal("100000000000000000000"), "100000000000000000000");
        assert_eq!(fmt_num(1e17), "1e+17");
        assert_eq!(fmt_num(1e16), "1e+16");
        assert_eq!(fmt_num(1.5e16), "15000000000000000");
        assert_eq!(fmt_num(0.00001), "1e-05");
        assert_eq!(fmt_num(0.0001), "0.0001");
        assert_eq!(fmt_num(1.0 / 3.0), "0.3333333333333333");
        assert_eq!(fmt_num(12345678901234567890.0), "12345678901234567000");
    }

    fn parse(src: &str) -> Result<J, String> {
        Parser { s: src.as_bytes(), i: 0 }.value(0)
    }

    #[test]
    fn nesting_limits() {
        // JSON input: 256 levels like jq 1.7, the 257th is refused (no stack overflow at any depth)
        assert!(parse(&format!("{}{}", "[".repeat(256), "]".repeat(256))).is_ok());
        assert_eq!(parse(&format!("{}{}", "[".repeat(257), "]".repeat(257))).unwrap_err(), "Exceeds depth limit for parsing");
        assert!(parse(&"[".repeat(1_000_000)).is_err());
        assert!(parse(&format!("{}1{}", "{\"a\":".repeat(128), "}".repeat(128))).is_ok());
        assert!(parse(&format!("{}1{}", "{\"a\":".repeat(129), "}".repeat(129))).is_err());
        assert!(parse(&format!("{}[[]]{}", "{\"a\":".repeat(127), "}".repeat(127))).is_ok());
        assert!(parse(&format!("{}[[[]]]{}", "{\"a\":".repeat(127), "}".repeat(127))).is_err());
        // output deeper than 256 levels is elided like jq
        let mut v = J::Null;
        for _ in 0..300 {
            v = J::Arr(Rc::new(vec![v]));
        }
        let mut s = String::new();
        dump(&mut s, &v, None, 0);
        assert_eq!(s, format!("{}<skipped: too deep>{}", "[".repeat(257), "]".repeat(257)));
        // filter text: nesting capped, long flat chains fine, very long filters refused
        assert!(compile(&format!("{}.{}", "(".repeat(255), ")".repeat(255))).is_ok());
        assert!(compile(&format!("{}.{}", "(".repeat(300), ")".repeat(300))).unwrap_err().contains("nested too deeply"));
        assert!(compile(&format!("{}.{}", "[".repeat(100_000), "]".repeat(100_000))).is_err());
        assert!(compile(&vec!["1"; 4000].join(",")).is_ok());
        assert!(compile(&vec!["."; 4000].join("|")).is_ok());
        assert!(compile(&vec!["null"; 4000].join(" // ")).is_ok());
        assert!(compile(&vec!["1"; 6000].join("+")).unwrap_err().contains("too long"));
        // evaluation: a pipeline deeper than the limit is an error, not a stack overflow
        let env = Env { vars: vec![], env_vars: None };
        let deep = compile(&format!("{}length", "[.]|".repeat(600))).unwrap();
        let r = collect(&deep, &J::Null, &env);
        assert!(r.err().unwrap().msg.contains("nested too deeply"));
        let ok = compile(&format!("{}length", "[.]|".repeat(200))).unwrap();
        assert_eq!(collect(&ok, &J::Null, &env).ok().unwrap().len(), 1);
        assert_eq!(collect(&compile(&vec!["1"; 3000].join(",")).unwrap(), &J::Null, &env).ok().unwrap().len(), 3000);
    }
}

// ------------------------------------------------------------------ update-assignment

/// One step of a path: an object key or an array index.
type Path = Vec<J>;

/// The paths `f` refers to (jq's `path(f)`), each with the value found there. Only path
/// expressions: `.`, `.a`, `.[e]`, `.[]`, `?`, `|`, `,`, `select(f)`, `empty`.
fn paths(f: &F, v: &J, cur: &Path, env: &Env, out: &mut dyn FnMut(Path, J) -> R) -> R {
    let d = EVAL_DEPTH.with(|c| {
        let d = c.get() + 1;
        c.set(d);
        d
    });
    let r = if d > MAX_EVAL_DEPTH {
        Err(JE::from(format!("filter nested too deeply when evaluated (more than {} levels)", MAX_EVAL_DEPTH)))
    } else {
        paths_inner(f, v, cur, env, out)
    };
    EVAL_DEPTH.with(|c| c.set(d - 1));
    r
}

fn paths_inner(f: &F, v: &J, cur: &Path, env: &Env, out: &mut dyn FnMut(Path, J) -> R) -> R {
    match f {
        F::Identity => out(cur.clone(), v.clone()),
        F::Index(t, k, opt) => {
            let ks = collect(k, v, env)?;
            paths(t, v, cur, env, &mut |p, tv| {
                for kv in &ks {
                    match index(&tv, kv) {
                        Ok(x) => {
                            let mut q = p.clone();
                            q.push(kv.clone());
                            out(q, x)?;
                        }
                        Err(_) if *opt => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })
        }
        F::Iterate(t, opt) => paths(t, v, cur, env, &mut |p, tv| {
            match &tv {
                J::Arr(a) => {
                    for (i, x) in a.iter().enumerate() {
                        let mut q = p.clone();
                        q.push(J::num(i as f64));
                        out(q, x.clone())?;
                    }
                }
                J::Obj(o) => {
                    for (k, x) in o.iter() {
                        let mut q = p.clone();
                        q.push(J::Str(k.clone()));
                        out(q, x.clone())?;
                    }
                }
                _ if *opt => {}
                _ => {
                    iter_items(&tv)?;
                }
            }
            Ok(())
        }),
        F::Try(e) => {
            let r = paths(e, v, cur, env, &mut |p, x| {
                out(p, x).map_err(|mut e| {
                    e.pass += 1;
                    e
                })
            });
            match r {
                Err(mut e) if e.pass > 0 => {
                    e.pass -= 1;
                    Err(e)
                }
                _ => Ok(()),
            }
        }
        F::Pipe(a, b) => paths(a, v, cur, env, &mut |p, x| paths(b, &x, &p, env, out)),
        F::Comma(items) => {
            for x in items {
                paths(x, v, cur, env, out)?;
            }
            Ok(())
        }
        F::Call("select", args) if args.len() == 1 => eval(&args[0], v, env, &mut |c| if c.truthy() { out(cur.clone(), v.clone()) } else { Ok(()) }),
        F::Call("empty", args) if args.is_empty() => Ok(()),
        _ => {
            // jq evaluates the expression and complains about its first result
            let mut first = None;
            let _ = eval(f, v, env, &mut |x| {
                if first.is_none() {
                    first = Some(x);
                }
                Ok(())
            });
            match first {
                Some(x) => Err(format!("Invalid path expression with result {}", short(&x)).into()),
                None => Ok(()),
            }
        }
    }
}

fn getpath(v: &J, p: &[J]) -> Result<J, JE> {
    let mut cur = v.clone();
    for k in p {
        if matches!(cur, J::Null) {
            return Ok(J::Null);
        }
        cur = index(&cur, k)?;
    }
    Ok(cur)
}

fn setpath(v: &J, p: &[J], new: J) -> Result<J, JE> {
    let Some((k, rest)) = p.split_first() else { return Ok(new) };
    match (v, k) {
        (J::Obj(o), J::Str(s)) => {
            let mut m = (**o).clone();
            match m.pos(s) {
                Some(i) => {
                    let x = setpath(&m.pairs[i].1, rest, new)?;
                    m.pairs[i].1 = x;
                }
                None => {
                    let x = setpath(&J::Null, rest, new)?;
                    m.insert(s.clone(), x);
                }
            }
            Ok(J::Obj(Rc::new(m)))
        }
        (J::Null, J::Str(s)) => Ok(J::Obj(Rc::new(JObj::from_vec(vec![(s.clone(), setpath(&J::Null, rest, new)?)])))),
        (J::Arr(_), J::Num(..)) | (J::Null, J::Num(..)) => {
            let mut a: Vec<J> = match v {
                J::Arr(a) => (**a).clone(),
                _ => vec![],
            };
            let J::Num(n, _) = k else { unreachable!() };
            if !n.is_finite() {
                return Err("Array index too large".to_string().into());
            }
            let n = n.floor();
            let i = if n < 0.0 { a.len() as f64 + n } else { n };
            if i < 0.0 {
                return Err("Out of bounds negative array index".to_string().into());
            }
            const MAX_JQ_ARRAY_IDX: f64 = 1_000_000.0;
            if i > MAX_JQ_ARRAY_IDX {
                return Err("Array index too large".to_string().into());
            }
            let i = i as usize;
            if i >= a.len() {
                a.resize(i + 1, J::Null);
            }
            let x = setpath(&a[i], rest, new)?;
            a[i] = x;
            Ok(J::Arr(Rc::new(a)))
        }
        _ => Err(JE::from(index(v, k).err().unwrap_or_else(|| format!("Cannot update field at object index of {}", v.kind())))),
    }
}

/// Normalize negative array indices along a path against `v` so duplicate paths (e.g. `.[0]` and
/// `.[-3]`, or repeated `.[0]`) deduplicate cleanly before reverse-order deletion.
fn normalize_path(v: &J, p: &[J]) -> Path {
    let mut out = Vec::with_capacity(p.len());
    let mut cur = v;
    for k in p {
        match (cur, k) {
            (J::Arr(a), J::Num(n, _)) if n.is_finite() => {
                let nf = n.floor();
                let idx = if nf < 0.0 { a.len() as f64 + nf } else { nf };
                out.push(J::num(idx));
                if idx >= 0.0 && (idx as usize) < a.len() {
                    cur = &a[idx as usize];
                } else {
                    cur = &J::Null;
                }
            }
            (J::Obj(_), J::Str(s)) => {
                out.push(k.clone());
                cur = cur.get(s).unwrap_or(&J::Null);
            }
            _ => {
                out.push(k.clone());
                cur = &J::Null;
            }
        }
    }
    out
}

/// jq's `delpaths`: longest / last paths first, so earlier indices stay valid.
fn delpaths(v: &J, ps: Vec<Path>) -> Result<J, JE> {
    let mut ps: Vec<Path> = ps.into_iter().map(|p| normalize_path(v, &p)).collect();
    crate::applets::sort_cold(&mut ps, |a, b| {
        for (x, y) in a.iter().zip(b.iter()) {
            let c = cmp(x, y);
            if !c.is_eq() {
                return c;
            }
        }
        a.len().cmp(&b.len())
    });
    ps.dedup_by(|a, b| a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| cmp(x, y).is_eq()));
    let mut cur = v.clone();
    for p in ps.iter().rev() {
        cur = delpath(&cur, p)?;
    }
    Ok(cur)
}

fn delpath(v: &J, p: &[J]) -> Result<J, JE> {
    let Some((k, rest)) = p.split_first() else { return Ok(J::Null) };
    match (v, k) {
        (J::Null, _) => Ok(J::Null),
        (J::Obj(o), J::Str(s)) => {
            let mut m = (**o).clone();
            if let Some(i) = m.pos(s) {
                if rest.is_empty() {
                    m.remove_at(i);
                } else {
                    let x = delpath(&m.pairs[i].1, rest)?;
                    m.pairs[i].1 = x;
                }
            }
            Ok(J::Obj(Rc::new(m)))
        }
        (J::Arr(a), J::Num(n, _)) => {
            let mut a: Vec<J> = (**a).clone();
            let n = n.floor();
            let i = if n < 0.0 { a.len() as f64 + n } else { n };
            if i < 0.0 || i as usize >= a.len() {
                return Ok(J::Arr(Rc::new(a)));
            }
            let i = i as usize;
            if rest.is_empty() {
                a.remove(i);
            } else {
                let x = delpath(&a[i], rest)?;
                a[i] = x;
            }
            Ok(J::Arr(Rc::new(a)))
        }
        _ => Err(JE::from(index(v, k).err().unwrap_or_else(|| format!("Cannot delete field at index of {}", v.kind())))),
    }
}

fn all_paths(lhs: &F, v: &J, env: &Env) -> Result<Vec<Path>, JE> {
    let mut ps = vec![];
    paths(lhs, v, &vec![], env, &mut |p, _| {
        ps.push(p);
        Ok(())
    })?;
    Ok(ps)
}

/// jq 1.7's definitions: `lhs |= f` updates each path with the first output of `f` (no output:
/// the path is deleted); `lhs = rhs` and `lhs op= rhs` run once per output `$x` of `rhs` (taken
/// on the original input) and set each path to `$x` / `getpath op $x` / `getpath // $x`.
fn update(o: &str, lhs: &F, rhs: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    let ps = all_paths(lhs, v, env)?;
    if o == "|=" {
        let mut cur = v.clone();
        let mut gone = vec![];
        for p in ps {
            let old = getpath(&cur, &p)?;
            let mut first = None;
            // stop after the first output (an error that every `?` on the way lets through)
            const STOP: &str = "\u{0}first output";
            let r = eval(rhs, &old, env, &mut |x| {
                if first.is_none() {
                    first = Some(x);
                }
                Err(JE { msg: STOP.into(), pass: 1 << 30 })
            });
            match r {
                Err(e) if e.msg == STOP => {}
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            match first {
                Some(x) => cur = setpath(&cur, &p, x)?,
                None => gone.push(p),
            }
        }
        if !gone.is_empty() {
            cur = delpaths(&cur, gone)?;
        }
        return out(cur);
    }
    let xs = collect(rhs, v, env)?;
    for x in xs {
        let mut cur = v.clone();
        for p in &ps {
            let new = match o {
                "=" => x.clone(),
                "//=" => {
                    let old = getpath(&cur, p)?;
                    if old.truthy() {
                        old
                    } else {
                        x.clone()
                    }
                }
                _ => {
                    let old = getpath(&cur, p)?;
                    arith(&o[..o.len() - 1], &old, &x)?
                }
            };
            cur = setpath(&cur, p, new)?;
        }
        out(cur)?;
    }
    Ok(())
}
