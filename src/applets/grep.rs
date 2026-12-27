//! A self-written `grep` covering the commonly used GNU options, on top of the `regex` crate.
use regex::bytes::Regex;
use std::io::{BufRead, Read, Write};

// In-process support: the shell can run grep on its own thread (see fast.rs). Everything that
// would touch process-global state (cwd, stdin/stdout/stderr) goes through this context instead.
thread_local! {
    static CWD: std::cell::RefCell<std::path::PathBuf> = std::cell::RefCell::new(std::path::PathBuf::new());
    static ERR: std::cell::RefCell<Option<crate::shell::Fd>> = const { std::cell::RefCell::new(None) };
}

#[cold]
#[inline(never)]
fn err_fmt(args: std::fmt::Arguments<'_>) {
    ERR.with(|e| {
        if let Some(f) = e.borrow().as_ref() {
            let mut s = String::new();
            let _ = std::fmt::write(&mut s, args);
            s.push('\n');
            let _ = (&**f).write_all(s.as_bytes());
        }
    });
}

macro_rules! eprintln {
    ($($t:tt)*) => { err_fmt(format_args!($($t)*)) };
}

fn is_dev_stdin(p: &str) -> bool {
    matches!(p, "-" | "/dev/stdin" | "/dev/fd/0")
}

/// Resolve a path operand against the shell's current directory.
fn rp(s: &str) -> std::path::PathBuf {
    CWD.with(|c| crate::path::resolve(&c.borrow(), s))
}

/// Fast zero-compile matcher for ERE patterns containing no regex metacharacters
/// other than optional start (`^`) and/or end (`$`) anchors.
#[derive(Clone, Copy)]
pub enum SimpleRe<'a> {
    Exact(&'a str),
    Prefix(&'a str),
    Suffix(&'a str),
    Contains(&'a str),
}

#[inline]
pub fn parse_simple_re(pat: &str) -> Option<SimpleRe<'_>> {
    let b = pat.as_bytes();
    let anchored_start = b.first() == Some(&b'^');
    let start = usize::from(anchored_start);
    let anchored_end = b.len() > start && b.last() == Some(&b'$');
    let end = if anchored_end { b.len() - 1 } else { b.len() };
    let lit = &pat[start..end];
    if lit.bytes().any(|c| {
        matches!(
            c,
            b'.' | b'^' | b'$' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'|' | b'\\'
        )
    }) {
        return None;
    }
    Some(match (anchored_start, anchored_end) {
        (true, true) => SimpleRe::Exact(lit),
        (true, false) => SimpleRe::Prefix(lit),
        (false, true) => SimpleRe::Suffix(lit),
        (false, false) => SimpleRe::Contains(lit),
    })
}

impl<'a> SimpleRe<'a> {
    /// Returns `Some(span)` when handled without compiling a full regex, or `None` when
    /// Unicode case-folding requires falling back to `regex::Regex`.
    #[inline]
    pub fn find(&self, hay: &str, icase: bool) -> Option<Option<(usize, usize)>> {
        let lit = match *self {
            SimpleRe::Exact(s) | SimpleRe::Prefix(s) | SimpleRe::Suffix(s) | SimpleRe::Contains(s) => s,
        };
        if icase && (!hay.is_ascii() || !lit.is_ascii()) {
            return None;
        }
        Some(match *self {
            SimpleRe::Exact(s) => {
                let ok = if icase { hay.eq_ignore_ascii_case(s) } else { hay == s };
                if ok { Some((0, hay.len())) } else { None }
            }
            SimpleRe::Prefix(s) => {
                let ok = if icase {
                    hay.len() >= s.len() && hay.as_bytes()[..s.len()].eq_ignore_ascii_case(s.as_bytes())
                } else {
                    hay.starts_with(s)
                };
                if ok { Some((0, s.len())) } else { None }
            }
            SimpleRe::Suffix(s) => {
                let ok = if icase {
                    hay.len() >= s.len()
                        && hay.as_bytes()[hay.len() - s.len()..].eq_ignore_ascii_case(s.as_bytes())
                } else {
                    hay.ends_with(s)
                };
                if ok { Some((hay.len() - s.len(), hay.len())) } else { None }
            }
            SimpleRe::Contains(s) => {
                if s.is_empty() {
                    Some((0, 0))
                } else if icase {
                    hay.as_bytes()
                        .windows(s.len())
                        .position(|w| w.eq_ignore_ascii_case(s.as_bytes()))
                        .map(|i| (i, i + s.len()))
                } else {
                    memchr::memmem::find(hay.as_bytes(), s.as_bytes()).map(|i| (i, i + s.len()))
                }
            }
        })
    }

    #[inline]
    pub fn is_match(&self, hay: &str, icase: bool) -> Option<bool> {
        self.find(hay, icase).map(|m| m.is_some())
    }
}

/// Bounded O(1) regex cache partitioned by case-sensitivity so cache hits never allocate.
pub struct BoundedReCache<V> {
    cs_map: rustc_hash::FxHashMap<std::rc::Rc<str>, V>,
    cs_ring: std::collections::VecDeque<std::rc::Rc<str>>,
    ci_map: rustc_hash::FxHashMap<std::rc::Rc<str>, V>,
    ci_ring: std::collections::VecDeque<std::rc::Rc<str>>,
    cap: usize,
}

impl<V: Clone> BoundedReCache<V> {
    pub fn new(cap: usize) -> Self {
        Self {
            cs_map: rustc_hash::FxHashMap::default(),
            cs_ring: std::collections::VecDeque::new(),
            ci_map: rustc_hash::FxHashMap::default(),
            ci_ring: std::collections::VecDeque::new(),
            cap: cap.max(1),
        }
    }

    #[inline]
    pub fn get(&self, src: &str, icase: bool) -> Option<V> {
        let map = if icase { &self.ci_map } else { &self.cs_map };
        map.get(src).cloned()
    }

    pub fn insert(&mut self, src: &str, icase: bool, val: V) {
        let (map, ring) = if icase {
            (&mut self.ci_map, &mut self.ci_ring)
        } else {
            (&mut self.cs_map, &mut self.cs_ring)
        };
        if map.contains_key(src) {
            return;
        }
        if map.len() >= self.cap {
            if let Some(old) = ring.pop_front() {
                map.remove(&old);
            }
        }
        let k: std::rc::Rc<str> = std::rc::Rc::from(src);
        ring.push_back(k.clone());
        map.insert(k, val);
    }
}

/// Fast check for PUA raw-byte tunnel sentinels (`RAW_BYTE_ESC` or `U+10FF80..=U+10FFFF`).
#[inline]
fn has_raw_tunnel(s: &str) -> bool {
    crate::shell::has_raw_tunnel(s)
}

/// Escape a `-F` literal pattern for `regex::bytes::Regex`, restoring any tunneled raw bytes
/// (`U+10FF80..=U+10FFFF`) to exact single-byte `\xHH` escapes inside `(?-u:...)` while keeping
/// escaped literal Unicode scalars (`RAW_BYTE_ESC + c`) as valid UTF-8 characters.
fn escape_fixed_raw(p: &str) -> String {
    if !has_raw_tunnel(p) {
        return regex::escape(p);
    }
    let raw = crate::shell::decode_raw_bytes(p);
    if let Ok(s) = std::str::from_utf8(raw.as_ref()) {
        return regex::escape(s);
    }
    let mut out = String::with_capacity(raw.len() * 4 + 8);
    out.push_str("(?-u:");
    for &b in raw.as_ref() {
        if (0x20..0x7f).contains(&b) {
            if matches!(
                b,
                b'\\' | b'.' | b'+' | b'*' | b'?' | b'(' | b')' | b'|' | b'[' | b']' | b'{'
                    | b'}' | b'^' | b'$' | b'#' | b'&' | b'-' | b'~'
            ) {
                out.push('\\');
            }
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{:02x}", b);
        }
    }
    out.push(')');
    out
}

/// Rewrite any PUA raw-byte tunnel sentinels inside a Rust regex string:
/// - Escaped `RAW_BYTE_ESC + c` (`c in U+10FF7F..=U+10FFFF`) emits the literal Unicode char `c`.
/// - Unescaped `U+10FF80..=U+10FFFF` emits `regex::bytes` single-byte escapes `(?-u:\xHH)`
///   (and byte-mode character classes).
pub(crate) fn rewrite_raw_tunnel_in_regex(s: &str) -> String {
    if !has_raw_tunnel(s) {
        return s.to_owned();
    }
    use std::fmt::Write as _;
    let cs: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    let mut i = 0usize;
    while i < cs.len() {
        let ch = cs[i];
        if ch == crate::shell::RAW_BYTE_ESC {
            if i + 1 < cs.len() && (0x10FF7F..=0x10FFFF).contains(&(cs[i + 1] as u32)) {
                out.push(cs[i + 1]);
                i += 2;
            } else {
                out.push(ch);
                i += 1;
            }
            continue;
        }
        if ch == '\\' && i + 1 < cs.len() {
            if cs[i + 1] == crate::shell::RAW_BYTE_ESC
                && i + 2 < cs.len()
                && (0x10FF7F..=0x10FFFF).contains(&(cs[i + 2] as u32))
            {
                out.push(cs[i + 2]);
                i += 3;
                continue;
            }
            let nx = cs[i + 1] as u32;
            if (0x10FF80..=0x10FFFF).contains(&nx) {
                let _ = write!(out, "(?-u:\\x{:02x})", (nx - crate::shell::RAW_BYTE_BASE) as u8);
            } else {
                out.push('\\');
                out.push(cs[i + 1]);
            }
            i += 2;
            continue;
        }
        if ch == '[' {
            // Find matching closing `]` of this Rust regex character class.
            let start = i;
            let mut j = i + 1;
            let mut neg = false;
            if j < cs.len() && cs[j] == '^' {
                neg = true;
                j += 1;
            }
            let mut has_raw = false;
            let mut has_esc = false;
            let mut closed = false;
            while j < cs.len() {
                if cs[j] == crate::shell::RAW_BYTE_ESC {
                    if j + 1 < cs.len() && (0x10FF7F..=0x10FFFF).contains(&(cs[j + 1] as u32)) {
                        has_esc = true;
                        j += 2;
                        continue;
                    }
                    j += 1;
                    continue;
                }
                if cs[j] == '\\' && j + 1 < cs.len() {
                    if cs[j + 1] == crate::shell::RAW_BYTE_ESC
                        && j + 2 < cs.len()
                        && (0x10FF7F..=0x10FFFF).contains(&(cs[j + 2] as u32))
                    {
                        has_esc = true;
                        j += 3;
                        continue;
                    }
                    if (0x10FF80..=0x10FFFF).contains(&(cs[j + 1] as u32)) {
                        has_raw = true;
                    }
                    j += 2;
                    continue;
                }
                if cs[j] == '[' && j + 1 < cs.len() && cs[j + 1] == ':' {
                    j += 2;
                    while j + 1 < cs.len() && !(cs[j] == ':' && cs[j + 1] == ']') {
                        j += 1;
                    }
                    j = (j + 2).min(cs.len());
                    continue;
                }
                if cs[j] == ']' && j > start + 1 + usize::from(neg) {
                    closed = true;
                    j += 1;
                    break;
                }
                if (0x10FF80..=0x10FFFF).contains(&(cs[j] as u32)) {
                    has_raw = true;
                }
                j += 1;
            }
            if closed && (has_raw || has_esc) {
                let inner_start = start + 1 + usize::from(neg);
                let inner_end = j - 1;
                if !has_raw {
                    out.push('[');
                    if neg {
                        out.push('^');
                    }
                    let mut k = inner_start;
                    while k < inner_end {
                        let c = cs[k];
                        if c == crate::shell::RAW_BYTE_ESC
                            && k + 1 < inner_end
                            && (0x10FF7F..=0x10FFFF).contains(&(cs[k + 1] as u32))
                        {
                            out.push(cs[k + 1]);
                            k += 2;
                        } else if c == '\\'
                            && k + 2 < inner_end
                            && cs[k + 1] == crate::shell::RAW_BYTE_ESC
                            && (0x10FF7F..=0x10FFFF).contains(&(cs[k + 2] as u32))
                        {
                            out.push(cs[k + 2]);
                            k += 3;
                        } else if c == '\\' && k + 1 < inner_end {
                            out.push('\\');
                            out.push(cs[k + 1]);
                            k += 2;
                        } else {
                            out.push(c);
                            k += 1;
                        }
                    }
                    out.push(']');
                    i = j;
                    continue;
                }
                let mut byte_items = String::new();
                let mut utf8_items = String::new();
                let mut k = inner_start;
                while k < inner_end {
                    let c = cs[k];
                    if c == crate::shell::RAW_BYTE_ESC
                        && k + 1 < inner_end
                        && (0x10FF7F..=0x10FFFF).contains(&(cs[k + 1] as u32))
                    {
                        let lit = cs[k + 1];
                        if neg {
                            let mut tmp = [0u8; 4];
                            for &b in lit.encode_utf8(&mut tmp).as_bytes() {
                                let _ = write!(byte_items, "\\x{:02x}", b);
                            }
                        } else {
                            utf8_items.push(lit);
                        }
                        k += 2;
                        continue;
                    }
                    if c == '\\' && k + 1 < inner_end {
                        if cs[k + 1] == crate::shell::RAW_BYTE_ESC
                            && k + 2 < inner_end
                            && (0x10FF7F..=0x10FFFF).contains(&(cs[k + 2] as u32))
                        {
                            let lit = cs[k + 2];
                            if neg {
                                let mut tmp = [0u8; 4];
                                for &b in lit.encode_utf8(&mut tmp).as_bytes() {
                                    let _ = write!(byte_items, "\\x{:02x}", b);
                                }
                            } else {
                                utf8_items.push(lit);
                            }
                            k += 3;
                            continue;
                        }
                        let nx = cs[k + 1] as u32;
                        if (0x10FF80..=0x10FFFF).contains(&nx) {
                            let _ = write!(byte_items, "\\x{:02x}", (nx - crate::shell::RAW_BYTE_BASE) as u8);
                        } else {
                            byte_items.push('\\');
                            byte_items.push(cs[k + 1]);
                        }
                        k += 2;
                        continue;
                    }
                    if c == '[' && k + 1 < inner_end && cs[k + 1] == ':' {
                        let cstart = k;
                        k += 2;
                        while k + 1 < inner_end && !(cs[k] == ':' && cs[k + 1] == ']') {
                            k += 1;
                        }
                        k = (k + 2).min(inner_end);
                        byte_items.extend(cs[cstart..k].iter());
                        continue;
                    }
                    let u = c as u32;
                    if (0x10FF80..=0x10FFFF).contains(&u) {
                        let _ = write!(byte_items, "\\x{:02x}", (u - crate::shell::RAW_BYTE_BASE) as u8);
                    } else if c.is_ascii() {
                        byte_items.push(c);
                    } else if neg {
                        let mut tmp = [0u8; 4];
                        for &b in c.encode_utf8(&mut tmp).as_bytes() {
                            let _ = write!(byte_items, "\\x{:02x}", b);
                        }
                    } else {
                        utf8_items.push(c);
                    }
                    k += 1;
                }
                if !neg && !utf8_items.is_empty() && !byte_items.is_empty() {
                    let _ = write!(out, "(?:(?-u:[{}])|[{}])", byte_items, utf8_items);
                } else if !neg && byte_items.is_empty() {
                    let _ = write!(out, "[{}]", utf8_items);
                } else {
                    let _ = write!(out, "(?-u:[{}{}])", if neg { "^" } else { "" }, byte_items);
                }
                i = j;
                continue;
            }
        }
        let u = ch as u32;
        if (0x10FF80..=0x10FFFF).contains(&u) {
            let _ = write!(out, "(?-u:\\x{:02x})", (u - crate::shell::RAW_BYTE_BASE) as u8);
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

/// GNU grep BRE/ERE -> Rust regex syntax: unlike `awk`/`sed`, GNU grep BRE/ERE treats
/// `\t`, `\n`, `\r`, `\f`, `\v`, `\a` outside bracket expressions as literal letters rather
/// than control characters (only `-P` interprets them as C/Perl escapes).
fn grep_ere_to_rust(ere: &str) -> String {
    let mut cleaned = String::with_capacity(ere.len());
    let cs: Vec<char> = ere.chars().collect();
    let mut i = 0usize;
    while i < cs.len() {
        let ch = cs[i];
        if ch == '\\' && i + 1 < cs.len() {
            let nx = cs[i + 1];
            if matches!(nx, 't' | 'n' | 'r' | 'f' | 'v' | 'a') {
                cleaned.push(nx);
            } else {
                cleaned.push('\\');
                cleaned.push(nx);
            }
            i += 2;
            continue;
        }
        if ch == '[' {
            let st = i;
            let mut j = i + 1;
            if j < cs.len() && cs[j] == '^' {
                j += 1;
            }
            if j < cs.len() && cs[j] == ']' {
                j += 1;
            }
            while j < cs.len() && cs[j] != ']' {
                if cs[j] == '[' && j + 1 < cs.len() && matches!(cs[j + 1], ':' | '.' | '=') {
                    let kind = cs[j + 1];
                    j += 2;
                    while j + 1 < cs.len() && !(cs[j] == kind && cs[j + 1] == ']') {
                        j += 1;
                    }
                    j = (j + 2).min(cs.len());
                    continue;
                }
                j += 1;
            }
            let end = if j < cs.len() { j + 1 } else { cs.len() };
            cleaned.extend(cs[st..end].iter());
            i = end;
            continue;
        }
        cleaned.push(ch);
        i += 1;
    }
    rewrite_raw_tunnel_in_regex(&ere_to_rust(&cleaned))
}

/// POSIX ERE -> Rust regex syntax (bracket expressions, `\<` `\>`, literal `{`).
pub fn ere_to_rust(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut o = String::new();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '\\' if i + 1 < c.len() => {
                match c[i + 1] {
                    '<' | '>' => o.push_str("\\b"),
                    d if d.is_ascii_digit() && d != '0' => o.push_str(&format!("\\{}", d)), // backref: unsupported, regex will error
                    x => {
                        o.push('\\');
                        o.push(x);
                    }
                }
                i += 2;
            }
            '[' => {
                // bracket expression
                let mut j = i + 1;
                let mut cls = String::from("[");
                if j < c.len() && c[j] == '^' {
                    cls.push('^');
                    j += 1;
                }
                if j < c.len() && c[j] == ']' {
                    cls.push_str("\\]");
                    j += 1;
                }
                let mut closed = false;
                while j < c.len() {
                    if c[j] == ']' {
                        closed = true;
                        j += 1;
                        break;
                    }
                    if c[j] == '[' && j + 1 < c.len() && (c[j + 1] == ':' || c[j + 1] == '.' || c[j + 1] == '=') {
                        let kind = c[j + 1];
                        let mut k = j + 2;
                        while k + 1 < c.len() && !(c[k] == kind && c[k + 1] == ']') {
                            k += 1;
                        }
                        let inner: String = c[j + 2..k.min(c.len())].iter().collect();
                        if kind == ':' {
                            cls.push_str(&format!("[:{}:]", inner));
                        } else {
                            cls.push_str(&regex::escape(&inner));
                        }
                        j = k + 2;
                        continue;
                    }
                    match c[j] {
                        '\\' | '[' | '&' | '~' => {
                            cls.push('\\');
                            cls.push(c[j]);
                        }
                        x => cls.push(x),
                    }
                    j += 1;
                }
                if closed {
                    cls.push(']');
                    o.push_str(&cls);
                    i = j;
                } else {
                    o.push('[');
                    i += 1;
                }
            }
            '{' => {
                // valid interval? `{m}`, `{m,}`, `{m,n}`, or GNU `{,n}` (equivalent to `{0,n}`)
                let mut j = i + 1;
                while j < c.len() && (c[j].is_ascii_digit() || c[j] == ',') {
                    j += 1;
                }
                if j < c.len() && c[j] == '}' && j > i + 1 && !o.is_empty() {
                    let inner = &c[i + 1..j];
                    let comma_cnt = inner.iter().filter(|&&ch| ch == ',').count();
                    if comma_cnt <= 1 && inner[0].is_ascii_digit() {
                        o.extend(c[i..=j].iter());
                        i = j + 1;
                    } else if comma_cnt == 1
                        && inner[0] == ','
                        && inner.len() >= 2
                        && inner[1..].iter().all(|ch| ch.is_ascii_digit())
                    {
                        o.push('{');
                        o.push('0');
                        o.extend(inner.iter());
                        o.push('}');
                        i = j + 1;
                    } else {
                        o.push_str("\\{");
                        i += 1;
                    }
                } else {
                    o.push_str("\\{");
                    i += 1;
                }
            }
            '}' => {
                o.push_str("\\}");
                i += 1;
            }
            x => {
                o.push(x);
                i += 1;
            }
        }
    }
    o
}

/// POSIX BRE -> ERE.
pub fn bre_to_ere(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut o = String::new();
    let mut i = 0;
    let mut at_start = true;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && i + 1 < c.len() {
            let n = c[i + 1];
            match n {
                '(' | ')' | '{' | '}' | '|' | '+' | '?' => o.push(n),
                _ => {
                    o.push('\\');
                    o.push(n);
                }
            }
            at_start = n == '(' || n == '|';
            i += 2;
            continue;
        }
        match ch {
            '(' | ')' | '{' | '}' | '|' | '+' | '?' => {
                o.push('\\');
                o.push(ch);
            }
            '*' if at_start => o.push_str("\\*"),
            '^' if !at_start => o.push_str("\\^"),
            '$' if i + 1 < c.len() && !(c[i + 1] == '\\' && i + 2 < c.len() && (c[i + 2] == ')' || c[i + 2] == '|')) => o.push_str("\\$"),
            '[' => {
                // copy bracket expression verbatim
                let st = i;
                let mut j = i + 1;
                if j < c.len() && c[j] == '^' {
                    j += 1;
                }
                if j < c.len() && c[j] == ']' {
                    j += 1;
                }
                while j < c.len() && c[j] != ']' {
                    if c[j] == '[' && j + 1 < c.len() && c[j + 1] == ':' {
                        while j + 1 < c.len() && !(c[j] == ':' && c[j + 1] == ']') {
                            j += 1;
                        }
                        j += 1;
                    }
                    j += 1;
                }
                let end = j.min(c.len() - 1);
                o.extend(c[st..=end].iter());
                i = end + 1;
                at_start = false;
                continue;
            }
            _ => o.push(ch),
        }
        at_start = ch == '^' && at_start;
        i += 1;
    }
    o
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum BinMode {
    #[default]
    Binary,
    Text,
    WithoutMatch,
}

struct IcaseLit {
    lower: Vec<u8>,
    anchor: usize,
    a_lo: u8,
    a_hi: u8,
}

impl IcaseLit {
    fn new(pat: &[u8]) -> Self {
        let lower: Vec<u8> = pat.iter().map(|b| b.to_ascii_lowercase()).collect();
        let rank = |b: u8| -> (u8, bool) {
            let r = match b {
                b'!' | b'@' | b'#' | b'$' | b'%' | b'^' | b'&' | b'*' | b'?' | b'~'
                | b';' | b'+' | b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b'|' | b'\\'
                | b'\'' | b'"' | b'`' => 0,
                b'2'..=b'9' | b'z' | b'q' | b'x' | b'j' => 1,
                b'0' | b'1' | b'k' | b'v' | b'w' | b'y' | b'f' | b'b' | b'g' | b'p' => 2,
                b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b',' | b'(' | b')' => 3,
                b'm' | b'h' | b'c' | b'd' | b'u' | b'l' => 4,
                b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' | b' ' | b'\t' => 5,
                _ => 0,
            };
            (r, b.is_ascii_alphabetic())
        };
        let mut anchor = 0usize;
        let mut best = rank(lower[0]);
        for (i, &b) in lower.iter().enumerate().skip(1) {
            let r = rank(b);
            if r < best {
                best = r;
                anchor = i;
                if best == (0, false) {
                    break;
                }
            }
        }
        let a_lo = lower[anchor];
        let a_hi = a_lo.to_ascii_uppercase();
        Self { lower, anchor, a_lo, a_hi }
    }

    #[inline]
    fn find(&self, buf: &[u8], pos: usize, word: bool) -> Option<(usize, usize)> {
        let nlen = self.lower.len();
        if buf.len().saturating_sub(pos) < nlen {
            return None;
        }
        let mut p = pos;
        let end_limit = buf.len() - nlen;
        while p <= end_limit {
            let scan_start = p + self.anchor;
            let scan_end = end_limit + self.anchor + 1;
            let rel = if self.a_lo == self.a_hi {
                memchr::memchr(self.a_lo, &buf[scan_start..scan_end])?
            } else {
                memchr::memchr2(self.a_lo, self.a_hi, &buf[scan_start..scan_end])?
            };
            let ms = p + rel;
            let me = ms + nlen;
            if buf[ms..me].eq_ignore_ascii_case(&self.lower)
                && (!word || (!is_word_before(buf, ms) && !is_word_after(buf, me)))
            {
                return Some((ms, me));
            }
            p = ms + 1;
        }
        None
    }
}

/// Fallback lookup for multi-pattern `grep -wF`: when the longest fixed pattern matching at
/// offset `s` fails the right word boundary (`is_word_after(line, e)`), any shorter fixed pattern
/// matching at `s` must be a strict prefix of `line[s..e]` ending at a valid right word boundary.
struct FixedWordFallback {
    icase: bool,
    set: rustc_hash::FxHashSet<Vec<u8>>,
    min_len: usize,
    unicode_icase: Vec<String>,
}

impl FixedWordFallback {
    fn new(pats: &[&str], icase: bool) -> Self {
        let mut set = rustc_hash::FxHashSet::default();
        let mut min_len = usize::MAX;
        let mut unicode_icase = Vec::new();
        for &p in pats {
            if icase {
                if p.is_ascii() {
                    let v = p.as_bytes().to_ascii_lowercase();
                    min_len = min_len.min(v.len());
                    set.insert(v);
                } else {
                    min_len = 0;
                    let raw = crate::shell::decode_raw_bytes(p);
                    if let Ok(s) = std::str::from_utf8(raw.as_ref()) {
                        unicode_icase.push(s.to_lowercase());
                    } else {
                        set.insert(raw.into_owned());
                    }
                }
            } else {
                let raw = crate::shell::decode_raw_bytes(p).into_owned();
                min_len = min_len.min(raw.len());
                set.insert(raw);
            }
        }
        Self { icase, set, min_len, unicode_icase }
    }

    fn find_shorter_word(&self, line: &[u8], s: usize, max_end: usize) -> Option<usize> {
        if max_end <= s || s + self.min_len >= max_end {
            return None;
        }
        let low = s + self.min_len;
        if !self.icase {
            for end in (low..max_end).rev() {
                if !is_word_after(line, end) && self.set.contains(&line[s..end]) {
                    return Some(end);
                }
            }
            return None;
        }
        let slice = &line[s..max_end];
        if slice.is_ascii() && self.unicode_icase.is_empty() {
            let mut lower = Vec::with_capacity(slice.len());
            lower.extend(slice.iter().map(|b| b.to_ascii_lowercase()));
            for end in (low..max_end).rev() {
                if !is_word_after(line, end) && self.set.contains(&lower[..end - s]) {
                    return Some(end);
                }
            }
            return None;
        }
        for end in (low..max_end).rev() {
            if is_word_after(line, end) {
                continue;
            }
            let cand = &line[s..end];
            if cand.is_ascii() {
                let lower: Vec<u8> = cand.iter().map(|b| b.to_ascii_lowercase()).collect();
                if self.set.contains(&lower) {
                    return Some(end);
                }
            } else if let Ok(st) = std::str::from_utf8(cand) {
                let lc = st.to_lowercase();
                if self.unicode_icase.iter().any(|u| u == &lc) {
                    return Some(end);
                }
            }
        }
        None
    }
}

struct PrefixClass {
    prefix: Option<memchr::memmem::Finder<'static>>,
    class: Box<[bool; 256]>,
    suffix: Vec<u8>,
}

impl PrefixClass {
    #[inline]
    fn find_at(&self, buf: &[u8], mut pos: usize) -> Option<(usize, usize)> {
        let slen = self.suffix.len();
        if let Some(ref finder) = self.prefix {
            let plen = finder.needle().len();
            while pos < buf.len() {
                let rel = finder.find(&buf[pos..])?;
                let hit = pos + rel;
                let cls_s = hit + plen;
                let mut end = cls_s;
                while end < buf.len() && self.class[buf[end] as usize] {
                    end += 1;
                }
                if end > cls_s && (slen == 0 || buf[end..].starts_with(&self.suffix)) {
                    return Some((hit, end + slen));
                }
                pos = hit + 1;
            }
            None
        } else {
            let n = buf.len();
            while pos < n && !self.class[buf[pos] as usize] {
                pos += 1;
            }
            if pos >= n {
                return None;
            }
            let s = pos;
            pos += 1;
            while pos < n && self.class[buf[pos] as usize] {
                pos += 1;
            }
            Some((s, pos))
        }
    }
}

/// Recognize non-backtracking ASCII `PREFIX[class]+SUFFIX` or `[class]+` patterns for SIMD
/// whole-buffer scanning in `grep -Eo` and `grep -E`.
fn parse_grep_prefix_class(src: &str, word: bool, line_match: bool) -> Option<PrefixClass> {
    if word || line_match || src.is_empty() || src.starts_with("(?") {
        return None;
    }
    let bs = src.as_bytes();
    let is_meta = |b: u8| b < 0x20 || b >= 0x80 || b"^$.[]|()*+?{}\\".contains(&b);
    let mut i = 0usize;
    let mut prefix = Vec::new();
    while i < bs.len() && bs[i] != b'[' {
        if is_meta(bs[i]) {
            return None;
        }
        prefix.push(bs[i]);
        i += 1;
    }
    if i >= bs.len() || bs[i] != b'[' {
        return None;
    }
    i += 1;
    let neg = if bs.get(i) == Some(&b'^') {
        i += 1;
        true
    } else {
        false
    };
    let mut lut = [false; 256];
    let body_start = i;
    while i < bs.len() {
        let b = bs[i];
        if b == b']' && i > body_start {
            break;
        }
        if b == b'\\' || b >= 0x80 || (b == b'[' && bs.get(i + 1) == Some(&b':')) {
            return None;
        }
        if bs.get(i + 1) == Some(&b'-') && bs.get(i + 2).is_some_and(|&hi| hi != b']' && hi < 0x80 && hi != b'\\') {
            let hi = bs[i + 2];
            if b > hi {
                return None;
            }
            for c in b..=hi {
                lut[c as usize] = true;
            }
            i += 3;
        } else {
            lut[b as usize] = true;
            i += 1;
        }
    }
    if i >= bs.len() || bs[i] != b']' || bs.get(i + 1) != Some(&b'+') {
        return None;
    }
    i += 2;
    let mut suffix = Vec::new();
    while i < bs.len() {
        if is_meta(bs[i]) {
            return None;
        }
        suffix.push(bs[i]);
        i += 1;
    }
    if neg {
        // Negated class matches high bytes / newlines in regex, so restrict to non-negated ASCII classes
        // (guaranteed never to match `\n`, `\r`, or non-ASCII UTF-8 lead/continuation bytes).
        return None;
    }
    if lut[b'\n' as usize] || lut[b'\r' as usize] || !lut.iter().any(|&v| v) {
        return None;
    }
    if !suffix.is_empty() && lut[suffix[0] as usize] {
        return None;
    }
    if prefix.is_empty() && !suffix.is_empty() {
        return None;
    }
    let finder = if prefix.is_empty() {
        None
    } else {
        Some(memchr::memmem::Finder::new(&prefix).into_owned())
    };
    Some(PrefixClass { prefix: finder, class: Box::new(lut), suffix })
}

enum MultiLitKind {
    SmallFirst {
        lits: Vec<Vec<u8>>,
        firsts: [u8; 3],
        n_first: u8,
    },
    CommonPrefix {
        finder: memchr::memmem::Finder<'static>,
        pfx_len: usize,
        buckets: Box<[(u16, u16); 256]>,
        sufs_buf: Vec<u8>,
        sufs_span: Vec<(u32, u32)>,
        has_empty: bool,
    },
}

struct MultiLit(MultiLitKind);

impl MultiLit {
    fn new(mut lits: Vec<Vec<u8>>) -> Option<Self> {
        if lits.len() < 2 || lits.len() > 4096 {
            return None;
        }
        lits.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        lits.dedup();
        if lits.len() < 2 {
            return None;
        }
        let mut firsts = [0u8; 3];
        let mut n_first = 0u8;
        for lit in &lits {
            if lit.is_empty() || !lit.is_ascii() || lit.contains(&b'\r') || lit.contains(&b'\n') {
                return None;
            }
            let f = lit[0];
            if n_first <= 3 && !firsts[..(n_first as usize).min(3)].contains(&f) {
                if n_first < 3 {
                    firsts[n_first as usize] = f;
                }
                n_first += 1;
            }
        }
        if lits.len() <= 8 && n_first <= 3 {
            return Some(Self(MultiLitKind::SmallFirst { lits, firsts, n_first }));
        }
        // Strategy 2: longest common prefix >= 2 with memmem::Finder + bucketed suffixes
        // (avoids regex Teddy saturation when many patterns share a common prefix).
        let mut pfx_len = lits[0].len();
        for lit in &lits[1..] {
            let lim = pfx_len.min(lit.len());
            let mut k = 0usize;
            while k < lim && lits[0][k] == lit[k] {
                k += 1;
            }
            pfx_len = k;
            if pfx_len < 2 {
                break;
            }
        }
        if pfx_len >= 2 {
            let mut has_empty = false;
            let mut non_empty: Vec<(u8, &[u8])> = Vec::with_capacity(lits.len());
            let mut total_tail_bytes = 0usize;
            for lit in &lits {
                if lit.len() == pfx_len {
                    has_empty = true;
                } else {
                    let tail = &lit[pfx_len + 1..];
                    total_tail_bytes += tail.len();
                    non_empty.push((lit[pfx_len], tail));
                }
            }
            if total_tail_bytes <= u32::MAX as usize {
                non_empty.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| b.1.len().cmp(&a.1.len()))
                        .then_with(|| a.1.cmp(b.1))
                });
                let mut buckets: Box<[(u16, u16); 256]> =
                    vec![(0u16, 0u16); 256].into_boxed_slice().try_into().ok()?;
                let mut sufs_buf = Vec::with_capacity(total_tail_bytes);
                let mut sufs_span = Vec::with_capacity(non_empty.len());
                let mut idx = 0usize;
                while idx < non_empty.len() {
                    let b = non_empty[idx].0;
                    let start = idx as u16;
                    while idx < non_empty.len() && non_empty[idx].0 == b {
                        let tail = non_empty[idx].1;
                        let so = sufs_buf.len() as u32;
                        sufs_buf.extend_from_slice(tail);
                        let se = sufs_buf.len() as u32;
                        sufs_span.push((so, se));
                        idx += 1;
                    }
                    buckets[b as usize] = (start, (idx as u16) - start);
                }
                let finder = memchr::memmem::Finder::new(&lits[0][..pfx_len]).into_owned();
                return Some(Self(MultiLitKind::CommonPrefix {
                    finder,
                    pfx_len,
                    buckets,
                    sufs_buf,
                    sufs_span,
                    has_empty,
                }));
            }
        }
        None
    }

    #[inline]
    fn find(&self, buf: &[u8], mut pos: usize, word: bool) -> Option<(usize, usize)> {
        match &self.0 {
            MultiLitKind::SmallFirst { lits, firsts, n_first } => {
                let n = buf.len();
                let (b0, b1, b2) = (firsts[0], firsts[1], firsts[2]);
                while pos < n {
                    let rel = match *n_first {
                        1 => memchr::memchr(b0, &buf[pos..])?,
                        2 => memchr::memchr2(b0, b1, &buf[pos..])?,
                        _ => memchr::memchr3(b0, b1, b2, &buf[pos..])?,
                    };
                    let idx = pos + rel;
                    let fb = buf[idx];
                    if !word || !is_word_before(buf, idx) {
                        let tail = &buf[idx..];
                        for lit in lits {
                            if lit[0] == fb && tail.starts_with(lit) {
                                let end = idx + lit.len();
                                if !word || !is_word_after(buf, end) {
                                    return Some((idx, end));
                                }
                            }
                        }
                    }
                    pos = idx + 1;
                }
                None
            }
            MultiLitKind::CommonPrefix {
                finder,
                pfx_len,
                buckets,
                sufs_buf,
                sufs_span,
                has_empty,
            } => {
                let plen = *pfx_len;
                let n = buf.len();
                while pos < n {
                    let rel = finder.find(&buf[pos..])?;
                    let hit = pos + rel;
                    if !word || !is_word_before(buf, hit) {
                        let after_pfx = hit + plen;
                        if after_pfx < n {
                            let (bo, bl) = buckets[buf[after_pfx] as usize];
                            if bl != 0 {
                                let rem1 = &buf[after_pfx + 1..];
                                let s = bo as usize;
                                let e = s + bl as usize;
                                for &(so, se) in &sufs_span[s..e] {
                                    let tail = &sufs_buf[so as usize..se as usize];
                                    if rem1.starts_with(tail) {
                                        let mend = after_pfx + 1 + tail.len();
                                        if !word || !is_word_after(buf, mend) {
                                            return Some((hit, mend));
                                        }
                                    }
                                }
                            }
                        }
                        if *has_empty && (!word || !is_word_after(buf, after_pfx)) {
                            return Some((hit, after_pfx));
                        }
                    }
                    pos = hit + 1;
                }
                None
            }
        }
    }
}

struct GrepRegex {
    utf8: Regex,
    src: String,
    bytes_only: bool,
    word: bool,
    line_match: bool,
    bytes: std::sync::OnceLock<Option<Regex>>,
    utf8_ml: Option<Regex>,
    lit: Option<memchr::memmem::Finder<'static>>,
    multi_lit: Option<MultiLit>,
    icase_lit: Option<IcaseLit>,
    prefix_class: Option<PrefixClass>,
    exact_lit: bool,
    whole_buf_ok: bool,
    whole_only_ok: bool,
    posix_alts: Option<Vec<Regex>>,
    fixed_word: Option<FixedWordFallback>,
    backref: Option<Vec<crate::applets::sed::BackrefRegex>>,
    /// Top-level PCRE `prefix\Ksuffix` fast path: fixed byte length of plain-literal `prefix`.
    reset_k_prefix_len: Option<usize>,
    /// Top-level PCRE `prefix\Ksuffix` fast path: capture group index for `(suffix)`.
    reset_k_cap: Option<usize>,
}

/// Split a single-alternative PCRE pattern containing exactly one top-level `\K` (outside
/// parentheses and character classes, with no top-level `|`) into `(prefix, suffix)`.
fn split_simple_reset_k(p: &str) -> Option<(&str, &str)> {
    let bs = p.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut k_pos: Option<usize> = None;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            if !in_class && bs.get(i + 1) == Some(&b'K') {
                if depth != 0 || k_pos.is_some() {
                    return None;
                }
                k_pos = Some(i);
            }
            i += 2;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                i += 1;
                if bs.get(i) == Some(&b'^') {
                    i += 1;
                }
                if bs.get(i) == Some(&b']') {
                    i += 1;
                }
                continue;
            }
            b'(' => {
                // Reject extended free-spacing mode `(?x...)` where whitespace/comments alter parsing.
                if bs.get(i + 1) == Some(&b'?') {
                    let mut j = i + 2;
                    while j < bs.len() && bs[j].is_ascii_alphabetic() {
                        if bs[j] == b'x' {
                            return None;
                        }
                        j += 1;
                    }
                }
                depth += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
            }
            b'|' if depth == 0 => return None,
            _ => {}
        }
        i += 1;
    }
    let k = k_pos?;
    Some((&p[..k], &p[k + 2..]))
}

/// Expand top-level and non-repeated parenthesized alternations in a POSIX ERE into individual
/// candidate ERE patterns (up to `max` branches) while keeping capture group numbering intact.
/// Returns `None` if there is no `|`, if any alternation is inside a repeating quantifier
/// (`*`, `+`, `{`), or if the expansion exceeds `max`.
pub(crate) fn expand_posix_alts(ere: &str, max: usize) -> Option<Vec<String>> {
    let (_, branches) = expand_posix_alts_caps(ere, max)?;
    Some(branches.into_iter().map(|(p, _)| p).collect())
}

/// Expand top-level and non-repeating grouped `|` alternations into individual branches,
/// preserving the original 1-based capture group numbers of the full ERE.
/// Returns `(total_caps, Vec<(branch_ere, cap_map)>)` where `total_caps = 1 + total_groups`
/// and `cap_map[local_idx]` is the original group index in `0..total_caps` (`cap_map[0] == 0`).
pub(crate) fn expand_posix_alts_caps(ere: &str, max: usize) -> Option<(usize, Vec<(String, Vec<usize>)>)> {
    if !ere.contains('|') {
        return None;
    }
    let mut next_g = 1usize;
    let expanded = expand_alts_caps_rec(ere, max, &mut next_g)?;
    if expanded.len() <= 1 {
        return None;
    }
    let total_caps = next_g;
    let mapped = expanded
        .into_iter()
        .map(|(p, mut m)| {
            m.insert(0, 0);
            (p, m)
        })
        .collect();
    Some((total_caps, mapped))
}

fn count_ere_groups(s: &str) -> usize {
    let bs = s.as_bytes();
    let mut n = 0usize;
    let mut in_class = false;
    let mut i = 0usize;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'[' && bs.get(i + 1) == Some(&b':') {
                i += 2;
                while i + 1 < bs.len() && !(bs[i] == b':' && bs[i + 1] == b']') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            if b == b']' {
                in_class = false;
            }
        } else if b == b'[' {
            in_class = true;
            if bs.get(i + 1) == Some(&b'^') {
                i += 1;
            }
            if bs.get(i + 1) == Some(&b']') {
                i += 1;
            }
        } else if b == b'(' {
            n += 1;
        }
        i += 1;
    }
    n
}

fn split_top_alts(s: &str) -> Vec<&str> {
    let bs = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut i = 0usize;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'[' && bs.get(i + 1) == Some(&b':') {
                i += 2;
                while i + 1 < bs.len() && !(bs[i] == b':' && bs[i + 1] == b']') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            if b == b']' {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    if bs.get(i + 1) == Some(&b'^') {
                        i += 1;
                    }
                    if bs.get(i + 1) == Some(&b']') {
                        i += 1;
                    }
                }
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'|' if depth == 0 => {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

fn expand_alts_caps_rec(s: &str, max: usize, next_g: &mut usize) -> Option<Vec<(String, Vec<usize>)>> {
    let top = split_top_alts(s);
    if top.len() > 1 {
        let mut out = Vec::new();
        for branch in top {
            let sub = expand_alts_caps_rec(branch, max, next_g)?;
            if out.len() + sub.len() > max {
                return None;
            }
            out.extend(sub);
        }
        return Some(out);
    }
    if !s.contains('|') {
        let ng = count_ere_groups(s);
        let start = *next_g;
        *next_g += ng;
        return Some(vec![(s.to_string(), (start..start + ng).collect())]);
    }
    let bs = s.as_bytes();
    let mut acc: Vec<(String, Vec<usize>)> = vec![(String::new(), Vec::new())];
    let mut lit_start = 0usize;
    let mut in_class = false;
    let mut i = 0usize;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'[' && bs.get(i + 1) == Some(&b':') {
                i += 2;
                while i + 1 < bs.len() && !(bs[i] == b':' && bs[i + 1] == b']') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        if b == b'[' {
            in_class = true;
            if bs.get(i + 1) == Some(&b'^') {
                i += 1;
            }
            if bs.get(i + 1) == Some(&b']') {
                i += 1;
            }
            i += 1;
            continue;
        }
        if b == b'(' {
            // Find matching ')'
            let mut depth = 1usize;
            let mut j = i + 1;
            let mut ic = false;
            while j < bs.len() && depth > 0 {
                let c = bs[j];
                if c == b'\\' {
                    j += 2;
                    continue;
                }
                if ic {
                    if c == b'[' && bs.get(j + 1) == Some(&b':') {
                        j += 2;
                        while j + 1 < bs.len() && !(bs[j] == b':' && bs[j + 1] == b']') {
                            j += 1;
                        }
                        j += 2;
                        continue;
                    }
                    if c == b']' {
                        ic = false;
                    }
                } else {
                    match c {
                        b'[' => {
                            ic = true;
                            if bs.get(j + 1) == Some(&b'^') { j += 1; }
                            if bs.get(j + 1) == Some(&b']') { j += 1; }
                        }
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                }
                j += 1;
            }
            if depth != 0 {
                return None;
            }
            let close = j - 1;
            let inner = &s[i + 1..close];
            if inner.contains('|') {
                // Reject (?...) special groups; keep repeating alternating sub-groups intact
                // so outer alternations (e.g. gawk CSV FPAT `([^,]*)|("([^"]|"")+")`) still expand.
                if inner.starts_with('?') {
                    return None;
                }
                let q = bs.get(j).copied();
                if matches!(q, Some(b'*' | b'+' | b'{')) {
                    i = j;
                    continue;
                }
                let has_opt = q == Some(b'?');
                let suffix = if has_opt { ")?" } else { ")" };
                let end_pos = if has_opt { j + 1 } else { j };
                let prefix = &s[lit_start..i];
                let pn = count_ere_groups(prefix);
                let pstart = *next_g;
                *next_g += pn;
                let outer_g = *next_g;
                *next_g += 1;
                let inner_alts = expand_alts_caps_rec(inner, max, next_g)?;
                if acc.len().saturating_mul(inner_alts.len()) > max {
                    return None;
                }
                let mut next = Vec::with_capacity(acc.len() * inner_alts.len());
                for (base, bmap) in &acc {
                    for (ia, imap) in &inner_alts {
                        let mut item = String::with_capacity(base.len() + prefix.len() + ia.len() + 3);
                        item.push_str(base);
                        item.push_str(prefix);
                        item.push('(');
                        item.push_str(ia);
                        item.push_str(suffix);
                        let mut nmap = Vec::with_capacity(bmap.len() + pn + 1 + imap.len());
                        nmap.extend_from_slice(bmap);
                        nmap.extend(pstart..pstart + pn);
                        nmap.push(outer_g);
                        nmap.extend_from_slice(imap);
                        next.push((item, nmap));
                    }
                }
                acc = next;
                lit_start = end_pos;
                i = end_pos;
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    if lit_start < s.len() {
        let tail = &s[lit_start..];
        let tn = count_ere_groups(tail);
        let tstart = *next_g;
        *next_g += tn;
        for (item, map) in &mut acc {
            item.push_str(tail);
            map.extend(tstart..tstart + tn);
        }
    }
    Some(acc)
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_word_before(hay: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return false;
    }
    let b = hay[pos - 1];
    if b < 0x80 {
        return is_word_byte(b);
    }
    let mut s = pos - 1;
    while s > 0 && (hay[s] & 0xc0) == 0x80 && pos - s < 4 {
        s -= 1;
    }
    std::str::from_utf8(&hay[s..pos])
        .ok()
        .and_then(|t| t.chars().next_back())
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

#[inline]
fn is_word_after(hay: &[u8], pos: usize) -> bool {
    if pos >= hay.len() {
        return false;
    }
    let b = hay[pos];
    if b < 0x80 {
        return is_word_byte(b);
    }
    let end = (pos + 4).min(hay.len());
    for l in 1..=(end - pos) {
        if let Ok(t) = std::str::from_utf8(&hay[pos..pos + l]) {
            return t.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
        }
    }
    false
}

#[inline]
fn next_char_pos(hay: &[u8], pos: usize) -> usize {
    if pos >= hay.len() {
        return hay.len() + 1;
    }
    let b = hay[pos];
    if b < 0x80 {
        return pos + 1;
    }
    let end = (pos + 4).min(hay.len());
    for l in 1..=(end - pos) {
        if std::str::from_utf8(&hay[pos..pos + l]).is_ok() {
            return pos + l;
        }
    }
    pos + 1
}

impl GrepRegex {
    #[allow(clippy::too_many_arguments)]
    fn new(
        src: String,
        bytes_only: bool,
        word: bool,
        lit: Option<memchr::memmem::Finder<'static>>,
        multi_lit: Option<MultiLit>,
        icase_lit: Option<IcaseLit>,
        exact_lit: bool,
        all_fixed_no_nl: bool,
        allow_whole: bool,
        posix_alts: Option<Vec<Regex>>,
        fixed_word: Option<FixedWordFallback>,
    ) -> Result<Self, regex::Error> {
        let utf8 = regex::bytes::RegexBuilder::new(&src)
            .multi_line(false)
            .unicode(!bytes_only)
            .build()?;
        let bs = src.as_bytes();
        let can_ml = !src.is_empty()
            && !utf8.is_match(b"")
            && !bs.contains(&b'\r')
            && !bs.windows(2).enumerate().any(|(idx, w)| match w {
                b"(?" => bs.get(idx + 2) != Some(&b':'),
                b"[^" | b"[:" | b"\\s" | b"\\n" | b"\\W" | b"\\D"
                | b"\\A" | b"\\z" | b"\\x" | b"\\u" | b"\\p" | b"\\P" => true,
                _ => false,
            });
        let prefix_class = if lit.is_none() && multi_lit.is_none() && icase_lit.is_none() && posix_alts.is_none() && !exact_lit {
            parse_grep_prefix_class(&src, word, false)
        } else {
            None
        };
        let whole_buf_ok = allow_whole && (lit.is_some() || multi_lit.is_some() || icase_lit.is_some() || prefix_class.is_some() || all_fixed_no_nl || can_ml);
        let whole_only_ok = whole_buf_ok
            && !word
            && icase_lit.is_none()
            && posix_alts.is_none()
            && !exact_lit
            && !src.contains('^')
            && !src.contains('$')
            && !utf8.is_match(b"\n")
            && !src.as_bytes().iter().any(|&b| b < 0x20);
        let utf8_ml = if whole_buf_ok && lit.is_none() && multi_lit.is_none() && icase_lit.is_none() && prefix_class.is_none() && (src.contains('^') || src.contains('$')) {
            regex::bytes::RegexBuilder::new(&src)
                .multi_line(true)
                .unicode(!bytes_only)
                .build()
                .ok()
        } else {
            None
        };
        Ok(Self {
            utf8,
            src,
            bytes_only,
            word,
            line_match: false,
            bytes: std::sync::OnceLock::new(),
            utf8_ml,
            lit,
            multi_lit,
            icase_lit,
            prefix_class,
            exact_lit,
            whole_buf_ok,
            whole_only_ok,
            posix_alts,
            fixed_word,
            backref: None,
            reset_k_prefix_len: None,
            reset_k_cap: None,
        })
    }
    fn from_backref(brs: Vec<crate::applets::sed::BackrefRegex>, word: bool, line_match: bool, allow_whole: bool) -> Self {
        let utf8 = Regex::new(r"\b\B").unwrap();
        let whole_buf_ok = allow_whole && brs.len() == 1 && brs[0].best_req_finder().is_some();
        let whole_only_ok = whole_buf_ok && !line_match;
        Self {
            utf8,
            src: String::new(),
            bytes_only: false,
            word,
            line_match,
            bytes: std::sync::OnceLock::new(),
            utf8_ml: None,
            lit: None,
            multi_lit: None,
            icase_lit: None,
            prefix_class: None,
            exact_lit: false,
            whole_buf_ok,
            whole_only_ok,
            posix_alts: None,
            fixed_word: None,
            backref: Some(brs),
            reset_k_prefix_len: None,
            reset_k_cap: None,
        }
    }
    #[inline]
    fn has_backref_prefilter(&self) -> bool {
        self.backref.as_ref().is_some_and(|b| b.len() == 1 && b[0].best_req_finder().is_some())
    }
    fn is_backref_match(&self, brs: &[crate::applets::sed::BackrefRegex], line: &[u8]) -> bool {
        if self.line_match {
            brs.iter().any(|br| br.matches_full(line).unwrap_or(false))
        } else {
            brs.iter().any(|br| br.find_span_at(line, 0, self.word, false).ok().flatten().is_some())
        }
    }
    fn find_backref_spans(&self, brs: &[crate::applets::sed::BackrefRegex], line: &[u8]) -> Vec<(usize, usize)> {
        if self.line_match {
            return if brs.iter().any(|br| br.matches_full(line).unwrap_or(false)) {
                vec![(0, line.len())]
            } else {
                Vec::new()
            };
        }
        let mut spans = Vec::new();
        let mut pos = 0usize;
        while pos <= line.len() {
            let mut best: Option<(usize, usize)> = None;
            for br in brs {
                if let Ok(Some((s, e))) = br.find_span_at(line, pos, self.word, true) {
                    best = match best {
                        None => Some((s, e)),
                        Some((bs, be)) if s < bs || (s == bs && e > be) => Some((s, e)),
                        other => other,
                    };
                }
            }
            let Some((s, e)) = best else { break };
            spans.push((s, e));
            pos = if e > s { e } else { next_char_pos(line, s) };
        }
        spans
    }
    #[inline]
    fn pick(&self, line: &[u8]) -> &Regex {
        if self.bytes_only || line.is_ascii() || std::str::from_utf8(line).is_ok() {
            &self.utf8
        } else {
            self.bytes
                .get_or_init(|| {
                    regex::bytes::RegexBuilder::new(&self.src)
                        .multi_line(false)
                        .unicode(false)
                        .build()
                        .ok()
                })
                .as_ref()
                .unwrap_or(&self.utf8)
        }
    }
    fn has_word_match(&self, line: &[u8]) -> bool {
        if let Some(ref f) = self.lit {
            let needle = f.needle();
            let mut pos = 0usize;
            while pos < line.len() {
                let Some(rel) = f.find(&line[pos..]) else { return false };
                let s = pos + rel;
                let e = s + needle.len();
                if !is_word_before(line, s) && !is_word_after(line, e) {
                    return true;
                }
                pos = next_char_pos(line, s);
            }
            return false;
        }
        if let Some(ref ml) = self.multi_lit {
            return ml.find(line, 0, true).is_some();
        }
        if let Some(ref alts) = self.posix_alts {
            for alt in alts {
                let mut pos = 0usize;
                while pos <= line.len() {
                    let Some(m) = alt.find_at(line, pos) else { break };
                    if !is_word_before(line, m.start()) && !is_word_after(line, m.end()) {
                        return true;
                    }
                    pos = next_char_pos(line, m.start());
                }
            }
            return false;
        }
        let re = self.pick(line);
        let mut pos = 0usize;
        while pos <= line.len() {
            let Some(m) = re.find_at(line, pos) else { return false };
            let (s, e) = (m.start(), m.end());
            if !is_word_before(line, s) {
                if !is_word_after(line, e) {
                    return true;
                }
                if let Some(ref fw) = self.fixed_word {
                    if fw.find_shorter_word(line, s, e).is_some() {
                        return true;
                    }
                }
            }
            pos = next_char_pos(line, s);
        }
        false
    }
    fn find_spans(&self, line: &[u8]) -> Vec<(usize, usize)> {
        if let Some(ref brs) = self.backref {
            return self.find_backref_spans(brs, line);
        }
        if let Some(ref alts) = self.posix_alts {
            let mut spans = Vec::new();
            let mut pos = 0usize;
            while pos <= line.len() {
                let mut best: Option<(usize, usize)> = None;
                for alt in alts {
                    let mut p = pos;
                    while p <= line.len() {
                        let Some(m) = alt.find_at(line, p) else { break };
                        let (s, e) = (m.start(), m.end());
                        if self.word && (is_word_before(line, s) || is_word_after(line, e)) {
                            p = next_char_pos(line, s);
                            continue;
                        }
                        let better = match best {
                            None => true,
                            Some((bs, be)) => s < bs || (s == bs && e > be),
                        };
                        if better {
                            best = Some((s, e));
                        }
                        break;
                    }
                }
                let Some((s, e)) = best else { break };
                spans.push((s, e));
                pos = if e > s { e } else { next_char_pos(line, s) };
            }
            return spans;
        }
        let re = self.pick(line);
        if let Some(kpre) = self.reset_k_prefix_len {
            return re.find_iter(line).map(|m| (m.start() + kpre, m.end())).collect();
        }
        if let Some(g) = self.reset_k_cap {
            let mut spans = Vec::new();
            let mut locs = re.capture_locations();
            let mut pos = 0usize;
            while pos <= line.len() {
                let Some(m) = re.captures_read_at(&mut locs, line, pos) else { break };
                if let Some((gs, ge)) = locs.get(g) {
                    spans.push((gs, ge));
                }
                pos = if m.end() > m.start() { m.end() } else { next_char_pos(line, m.start()) };
            }
            return spans;
        }
        if !self.word {
            return re.find_iter(line).map(|m| (m.start(), m.end())).collect();
        }
        let mut spans = Vec::new();
        let mut pos = 0usize;
        while pos <= line.len() {
            let Some(m) = re.find_at(line, pos) else { break };
            let (s, e) = (m.start(), m.end());
            if !is_word_before(line, s) {
                if !is_word_after(line, e) {
                    spans.push((s, e));
                    pos = if e > s { e } else { next_char_pos(line, s) };
                    continue;
                }
                if let Some(ref fw) = self.fixed_word {
                    if let Some(se) = fw.find_shorter_word(line, s, e) {
                        spans.push((s, se));
                        pos = if se > s { se } else { next_char_pos(line, s) };
                        continue;
                    }
                }
            }
            pos = next_char_pos(line, s);
        }
        spans
    }
    #[inline]
    fn is_match_ascii(&self, line: &[u8], ascii_hint: bool) -> bool {
        if let Some(ref brs) = self.backref {
            return self.is_backref_match(brs, line);
        }
        if ascii_hint {
            if let Some(ref il) = self.icase_lit {
                return il.find(line, 0, self.word).is_some();
            }
        }
        if self.word {
            return self.has_word_match(line);
        }
        if let Some(ref f) = self.lit {
            return if self.exact_lit { line == f.needle() } else { f.find(line).is_some() };
        }
        if let Some(ref ml) = self.multi_lit {
            return ml.find(line, 0, false).is_some();
        }
        if self.bytes_only || ascii_hint {
            self.utf8.is_match(line)
        } else {
            self.pick(line).is_match(line)
        }
    }
    #[inline]
    fn find_whole(&self, buf: &[u8], pos: usize, strip_cr: bool) -> Option<(usize, usize)> {
        if let Some(ref brs) = self.backref {
            if brs.len() == 1 {
                if let Some(finder) = brs[0].best_req_finder() {
                    let mut p = pos;
                    while p < buf.len() {
                        let rel = finder.find(&buf[p..])?;
                        let hit = p + rel;
                        let ls = memchr::memrchr(b'\n', &buf[p..hit]).map_or(p, |r| p + r + 1);
                        let le = memchr::memchr(b'\n', &buf[hit..]).map_or(buf.len(), |r| hit + r);
                        let raw = &buf[ls..le];
                        let line = if strip_cr { raw.strip_suffix(b"\r").unwrap_or(raw) } else { raw };
                        if self.is_backref_match(brs, line) {
                            return Some((ls, le));
                        }
                        p = if le < buf.len() { le + 1 } else { buf.len() };
                    }
                    return None;
                }
            }
            return None;
        }
        if let Some(ref il) = self.icase_lit {
            return il.find(buf, pos, self.word);
        }
        if let Some(ref f) = self.lit {
            if self.word {
                let needle = f.needle();
                let mut p = pos;
                while p < buf.len() {
                    let rel = f.find(&buf[p..])?;
                    let ms = p + rel;
                    let me = ms + needle.len();
                    if !is_word_before(buf, ms) && !is_word_after(buf, me) {
                        return Some((ms, me));
                    }
                    p = next_char_pos(buf, ms);
                }
                return None;
            }
            if !self.exact_lit {
                return f.find(&buf[pos..]).map(|r| (pos + r, pos + r + f.needle().len()));
            }
            let needle = f.needle();
            let mut p = pos;
            while p < buf.len() {
                let rel = if needle.len() == 1 {
                    memchr::memchr(needle[0], &buf[p..])?
                } else {
                    f.find(&buf[p..])?
                };
                let ms = p + rel;
                let me = ms + needle.len();
                let left_ok = ms == 0 || buf[ms - 1] == b'\n';
                let right_ok = me == buf.len()
                    || buf[me] == b'\n'
                    || (strip_cr && buf[me] == b'\r' && (me + 1 == buf.len() || buf[me + 1] == b'\n'));
                if left_ok && right_ok {
                    return Some((ms, me));
                }
                match memchr::memchr(b'\n', &buf[me..]) {
                    Some(nl) => p = me + nl + 1,
                    None => return None,
                }
            }
            return None;
        }
        if let Some(ref ml) = self.multi_lit {
            return ml.find(buf, pos, self.word);
        }
        if let Some(ref pc) = self.prefix_class {
            return pc.find_at(buf, pos);
        }
        let re = self.utf8_ml.as_ref().unwrap_or(&self.utf8);
        re.find_at(buf, pos).map(|m| (m.start(), m.end()))
    }
}

#[derive(Default)]
struct Opts {
    invert: bool,
    icase: bool,
    number: bool,
    byte_offset: bool,
    count: bool,
    list: bool,
    list_non: bool,
    quiet: bool,
    nomsg: bool,
    recursive: bool,
    dir_skip: bool,
    only: bool,
    word: bool,
    line: bool,
    with_name: Option<bool>,
    label: Option<String>,
    after: usize,
    before: usize,
    has_context: bool,
    group_sep: Option<String>,
    initial_tab: bool,
    max: Option<usize>,
    mode: char, // G E F P
    include: Vec<String>,
    exclude: Vec<String>,
    exclude_dir: Vec<String>,
    bin_mode: BinMode,
    binary_raw: bool,
    color: bool,
    null: bool, // -Z: filename terminator
    zero: bool, // -z: record terminator
}

/// Run grep with the given file descriptors and working directory (process or in-process).
pub fn run(args: Vec<String>, io: &crate::shell::Io, cwd: std::path::PathBuf) -> i32 {
    CWD.with(|c| *c.borrow_mut() = cwd);
    ERR.with(|e| *e.borrow_mut() = io.fds[2].clone());
    let st = run_inner(args, io, None);
    ERR.with(|e| *e.borrow_mut() = None);
    st
}

/// Zero-pipe / zero-thread in-memory `grep`/`egrep`/`fgrep` for stdin-only pipelines.
/// Returns `None` if file operands, `-r`, or `-f` appear (caller falls back to `run`).
pub fn run_in_mem(args: Vec<String>, input: &[u8], io: &crate::shell::Io, cwd: std::path::PathBuf) -> Option<(Vec<u8>, i32)> {
    if args.iter().any(|a| {
        a == "-f"
            || a.starts_with("-f")
            || a == "--file"
            || a.starts_with("--file=")
            || a == "-r"
            || a == "-R"
            || a == "--recursive"
            || a == "--dereference-recursive"
    }) {
        return None;
    }
    CWD.with(|c| *c.borrow_mut() = cwd);
    ERR.with(|e| *e.borrow_mut() = io.fds[2].clone());
    let mut out_vec = Vec::with_capacity(input.len().min(4096));
    let st = run_inner(args, io, Some((input, &mut out_vec)));
    ERR.with(|e| *e.borrow_mut() = None);
    if st == i32::MIN {
        None
    } else {
        Some((out_vec, st))
    }
}

thread_local! {
    #[allow(clippy::type_complexity)]
    static GREP_RE_CACHE: std::cell::RefCell<Vec<((String, char, u8), std::sync::Arc<GrepRegex>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn run_inner(args: Vec<String>, io: &crate::shell::Io, mem: Option<(&[u8], &mut Vec<u8>)>) -> i32 {
    let mut o = Opts { mode: 'G', group_sep: Some("--".to_string()), ..Default::default() };
    let mut mode_set: Option<char> = None;
    let mut patterns = Vec::new();
    let mut files = Vec::new();
    let mut explicit = false;
    let mut context = 0;
    let (mut before, mut after) = (None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            files.extend(args);
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            files.push(arg);
            continue;
        }
        // Translate long names once, then share the short option/argument parser.
        let mut attached = None;
        let mut opts = if let Some(long) = arg.strip_prefix("--") {
            let key = match long.split_once('=') {
                Some((k, v)) => { attached = Some(v); k }
                None => long,
            };
            let opt = match key {
                "invert-match" => "v", "ignore-case" => "i", "line-number" => "n",
                "count" => "c", "files-with-matches" => "l", "files-without-match" => "L",
                "quiet" | "silent" => "q", "no-messages" => "s",
                "recursive" | "dereference-recursive" => "r", "only-matching" => "o",
                "word-regexp" => "w", "line-regexp" => "x", "with-filename" => "H",
                "no-filename" => "h", "extended-regexp" => "E", "fixed-strings" => "F",
                "basic-regexp" => "G", "perl-regexp" => "P", "text" => "a", "binary" => "U",
                "byte-offset" => "b", "null" => "Z", "null-data" => "z",
                "initial-tab" => "T",
                "line-buffered" | "unix-byte-offsets" => "u",
                "regexp" => "e", "file" => "f", "max-count" => "m",
                "after-context" => "A", "before-context" => "B", "context" => "C",
                "no-group-separator" => {
                    if attached.is_some() {
                        eprintln!("grep: option '--no-group-separator' doesn't allow an argument");
                        return 2;
                    }
                    o.group_sep = None;
                    continue;
                }
                "group-separator" => {
                    let Some(v) = attached.map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- 'group-separator'");
                        return 2;
                    };
                    o.group_sep = Some(v);
                    continue;
                }
                "label" => {
                    let Some(v) = attached.map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- 'label'");
                        return 2;
                    };
                    o.label = Some(v);
                    continue;
                }
                "color" | "colour" => {
                    o.color = match attached {
                        None | Some("always" | "yes" | "force") => true,
                        Some("never" | "no" | "none" | "auto" | "tty" | "if-tty") => false,
                        Some(bad) => {
                            eprintln!("grep: invalid argument '{}' for '--{}'", bad, key);
                            return 2;
                        }
                    };
                    continue;
                }
                "binary-files" | "directories" | "include" | "exclude" | "exclude-dir" => {
                    let Some(v) = attached.map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- '{}'", key);
                        return 2;
                    };
                    match key {
                        "include" => o.include.push(v),
                        "exclude" => o.exclude.push(v),
                        "exclude-dir" => o.exclude_dir.push(v),
                        "directories" => match v.as_str() {
                            "read" => { o.recursive = false; o.dir_skip = false; }
                            "skip" => { o.recursive = false; o.dir_skip = true; }
                            "recurse" => { o.recursive = true; o.dir_skip = false; }
                            _ => {
                                eprintln!("grep: invalid argument '{}' for '--directories'", v);
                                return 2;
                            }
                        },
                        _ => o.bin_mode = match v.as_str() {
                            "binary" => BinMode::Binary,
                            "text" => BinMode::Text,
                            "without-match" => BinMode::WithoutMatch,
                            _ => {
                                eprintln!("grep: unknown binary-files type '{}'", v);
                                return 2;
                            }
                        },
                    }
                    continue;
                }
                _ => {
                    eprintln!("grep: unrecognized option '{}'", arg);
                    return 2;
                }
            };
            if attached.is_some() && !"efmABC".contains(opt) {
                eprintln!("grep: option '--{}' doesn't allow an argument", key);
                return 2;
            }
            opt
        } else {
            &arg[1..]
        };
        while let Some(c) = opts.chars().next() {
            if c.is_ascii_digit() {
                let n = opts.bytes().take_while(u8::is_ascii_digit).count();
                context = opts[..n].parse().unwrap_or(0);
                o.has_context = true;
                opts = &opts[n..];
                continue;
            }
            opts = &opts[c.len_utf8()..];
            match c {
                'i' | 'y' => o.icase = true,
                'v' => o.invert = true,
                'n' => o.number = true,
                'c' => o.count = true,
                'l' | 'L' => { o.list = c == 'l'; o.list_non = !o.list; }
                'q' => o.quiet = true,
                's' => o.nomsg = true,
                'r' | 'R' => { o.recursive = true; o.dir_skip = false; }
                'o' => o.only = true,
                'w' => o.word = true,
                'x' => o.line = true,
                'H' | 'h' => o.with_name = Some(c == 'H'),
                'E' | 'F' | 'G' | 'P' => {
                    if let Some(prev) = mode_set {
                        if prev != c {
                            eprintln!("grep: conflicting matchers specified");
                            return 2;
                        }
                    }
                    mode_set = Some(c);
                    o.mode = c;
                }
                'd' => {
                    let Some(v) = attached.or_else(|| (!opts.is_empty()).then_some(opts))
                        .map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- 'd'");
                        return 2;
                    };
                    match v.as_str() {
                        "read" => { o.recursive = false; o.dir_skip = false; }
                        "skip" => { o.recursive = false; o.dir_skip = true; }
                        "recurse" => { o.recursive = true; o.dir_skip = false; }
                        _ => {
                            eprintln!("grep: invalid argument '{}' for '--directories'", v);
                            return 2;
                        }
                    }
                    break;
                }
                'a' => o.bin_mode = BinMode::Text,
                'I' => o.bin_mode = BinMode::WithoutMatch,
                'b' => o.byte_offset = true,
                'U' => o.binary_raw = true,
                'u' => {}
                'Z' => o.null = true,
                'z' => o.zero = true,
                'T' => o.initial_tab = true,
                'e' | 'f' | 'm' | 'A' | 'B' | 'C' => {
                    let Some(v) = attached.or_else(|| (!opts.is_empty()).then_some(opts))
                        .map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- '{}'", c);
                        return 2;
                    };
                    match c {
                        'e' => { patterns.push(v); explicit = true; }
                        'f' => {
                            explicit = true;
                            let read_res: std::io::Result<Vec<u8>> = if is_dev_stdin(&v) {
                                if let Some(mut h) = io.fds[0].as_deref() {
                                    let mut buf = Vec::new();
                                    h.read_to_end(&mut buf).map(|_| buf)
                                } else {
                                    Ok(Vec::new())
                                }
                            } else {
                                std::fs::read(rp(&v))
                            };
                            match read_res {
                                Ok(raw) => {
                                    if !raw.is_empty() {
                                        let trimmed = raw.strip_suffix(b"\n").unwrap_or(&raw);
                                        for line in trimmed.split(|&b| b == b'\n') {
                                            let p = if cfg!(windows) && !o.binary_raw {
                                                line.strip_suffix(b"\r").unwrap_or(line)
                                            } else {
                                                line
                                            };
                                            patterns.push(crate::shell::encode_raw_bytes(p));
                                        }
                                    }
                                }
                                Err(e) => {
                                    eprintln!("grep: {}: {}", v, crate::shell::io_err_text(&e));
                                    return 2;
                                }
                            }
                        }
                        'm' if v == "-1" => o.max = None,
                        _ => match v.parse::<usize>() {
                            Ok(n) => match c {
                                'm' => o.max = Some(n),
                                'A' => { after = Some(n); o.has_context = true; }
                                'B' => { before = Some(n); o.has_context = true; }
                                _ => { context = n; o.has_context = true; }
                            },
                            Err(_) => {
                                if c == 'm' { eprintln!("grep: invalid max count '{}'", v); }
                                else { eprintln!("grep: {}: invalid context length argument", v); }
                                return 2;
                            }
                        },
                    }
                    break;
                }
                _ => {
                    eprintln!("grep: invalid option -- '{}'", c);
                    eprintln!("Usage: grep [OPTION]... PATTERNS [FILE]...");
                    return 2;
                }
            }
        }
    }
    if !explicit {
        if files.is_empty() {
            if mem.is_some() {
                return i32::MIN;
            }
            eprintln!("Usage: grep [OPTION]... PATTERNS [FILE]...");
            return 2;
        }
        patterns.push(files.remove(0));
    }
    if mem.is_some() && (o.recursive || !(files.is_empty() || (files.len() == 1 && is_dev_stdin(&files[0])))) {
        return i32::MIN;
    }
    if o.max == Some(0) && !o.list_non { return 1; }
    if o.invert && !o.line && !o.word && !o.list_non && patterns.len() == 1 && patterns[0].is_empty() {
        return 1;
    }
    if o.only || o.count || o.list || o.list_non || o.quiet {
        o.has_context = false;
    } else {
        o.before = before.unwrap_or(context);
        o.after = after.unwrap_or(context);
    }
    // An empty -f file means no patterns, not one empty pattern. A newline in
    // a command-line pattern separates alternatives, including empty ones.
    let pcre_pre: Vec<String> = if o.mode == 'P' {
        patterns.iter().map(|p| crate::applets::sed::pcre_preprocess(p)).collect()
    } else {
        Vec::new()
    };
    let pat_src: &[String] = if o.mode == 'P' { &pcre_pre } else { &patterns };
    let pat_lines: Vec<&str> = pat_src.iter().flat_map(|p| p.split('\n')).collect();
    let use_backref = o.mode != 'F' && !pat_lines.is_empty() && pat_lines.iter().any(|p| match o.mode {
        'E' => crate::applets::sed::has_backref(p),
        'P' => {
            crate::applets::sed::has_backref(p)
                || crate::applets::sed::has_pcre_reset_k(p)
                || p.contains("(?=")
                || p.contains("(?!")
                || p.contains("(?<=")
                || p.contains("(?<!")
        }
        _ => crate::applets::sed::has_backref(&bre_to_ere(p)),
    });
    let pcre_word_brs = if !use_backref && o.mode == 'P' && o.word && !o.zero && !pat_lines.is_empty() {
        let mut brs = Vec::with_capacity(pat_lines.len());
        let mut ok = true;
        for p in &pat_lines {
            match crate::applets::sed::BackrefRegex::compile_ere(p, o.icase, false, true) {
                Ok(br) => brs.push(br),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok { Some(brs) } else { None }
    } else {
        None
    };
    let allow_br_whole = !o.zero && !o.invert && !o.initial_tab;
    // Fast DFA rewrite for single top-level PCRE `prefix\Ksuffix` without backrefs or lookarounds.
    let fast_reset_k: Option<GrepRegex> = if use_backref
        && o.mode == 'P'
        && pat_lines.len() == 1
        && !has_raw_tunnel(pat_lines[0])
        && !o.line
        && !o.word
        && !o.zero
    {
        let p = pat_lines[0];
        let has_other_pcre = crate::applets::sed::has_backref(p)
            || p.contains("(?=")
            || p.contains("(?!")
            || p.contains("(?<=")
            || p.contains("(?<!");
        if !has_other_pcre {
            split_simple_reset_k(p).and_then(|(pre, suf)| {
                let is_fixed_lit = !o.icase
                    && !pre.contains('\r')
                    && !pre.as_bytes().iter().any(|&b| b < 0x20 || b"^$.[]|()*+?{}\\".contains(&b));
                let allow_whole = !o.zero && !o.invert && !o.line && !o.word && !o.icase && !o.initial_tab;
                if is_fixed_lit {
                    let src = format!("{}{}", pre, suf);
                    let mut gr = GrepRegex::new(src, false, false, None, None, None, false, false, allow_whole, None, None).ok()?;
                    gr.reset_k_prefix_len = Some(pre.len());
                    Some(gr)
                } else {
                    let mut src = String::with_capacity(pre.len() + suf.len() + 20);
                    if o.icase {
                        src.push_str("(?i)");
                    }
                    src.push_str(pre);
                    src.push_str("(?P<__fl_k>");
                    src.push_str(suf);
                    src.push(')');
                    let mut gr = GrepRegex::new(src, false, false, None, None, None, false, false, allow_whole, None, None).ok()?;
                    let g_idx = gr
                        .utf8
                        .capture_names()
                        .enumerate()
                        .find(|(_, name)| *name == Some("__fl_k"))
                        .map(|(idx, _)| idx)?;
                    gr.reset_k_cap = Some(g_idx);
                    Some(gr)
                }
            })
        } else {
            None
        }
    } else {
        None
    };
    let cache_key: Option<(String, char, u8)> = if !use_backref
        && fast_reset_k.is_none()
        && pcre_word_brs.is_none()
        && patterns.len() == 1
        && patterns[0].len() <= 256
        && !patterns[0].contains('\n')
    {
        let fb = (o.icase as u8)
            | ((o.word as u8) << 1)
            | ((o.line as u8) << 2)
            | ((o.zero as u8) << 3)
            | ((o.invert as u8) << 4)
            | ((o.only as u8) << 5)
            | ((o.color as u8) << 6)
            | ((o.initial_tab as u8) << 7);
        Some((patterns[0].clone(), o.mode, fb))
    } else {
        None
    };
    let cached_re = cache_key.as_ref().and_then(|k| {
        GREP_RE_CACHE.with(|c| {
            c.borrow().iter().find(|(ck, _)| ck == k).map(|(_, v)| std::sync::Arc::clone(v))
        })
    });
    let re: std::sync::Arc<GrepRegex> = if let Some(hit) = cached_re {
        hit
    } else if let Some(gr) = fast_reset_k {
        std::sync::Arc::new(gr)
    } else if use_backref {
        let mut brs = Vec::with_capacity(pat_lines.len());
        for p in &pat_lines {
            let ere = match o.mode {
                'E' | 'P' => (*p).to_string(),
                _ => bre_to_ere(p),
            };
            match crate::applets::sed::BackrefRegex::compile_ere(&ere, o.icase, false, o.mode == 'P') {
                Ok(br) => brs.push(br),
                Err(e) => {
                    eprintln!("grep: {}", e);
                    return 2;
                }
            }
        }
        std::sync::Arc::new(GrepRegex::from_backref(brs, o.word, o.line, allow_br_whole))
    } else if let Some(brs) = pcre_word_brs {
        std::sync::Arc::new(GrepRegex::from_backref(brs, o.word, o.line, allow_br_whole))
    } else {
        let mut src = String::new();
        if o.zero { src.push_str("(?s)"); }
        if o.icase { src.push_str("(?i)"); }
        if o.line { src.push_str("^(?:"); }
        let multi = patterns.len() > 1 || patterns.first().is_some_and(|p| p.contains('\n'));
        // GNU `grep -F` uses leftmost-longest matching across patterns: sort multi-pattern `-F`
        // inputs by decoded raw byte length descending and deduplicate so Rust regex's
        // leftmost-first alternation selects the longest match at each start offset.
        let ordered_fixed: Vec<&str> = if o.mode == 'F' && multi {
            let mut seen = rustc_hash::FxHashSet::default();
            let mut dedup: Vec<(&str, usize)> = Vec::with_capacity(pat_lines.len());
            for &p in &pat_lines {
                if seen.insert(p) {
                    let len = crate::shell::decode_raw_bytes(p).len();
                    dedup.push((p, len));
                }
            }
            dedup.sort_by(|a, b| b.1.cmp(&a.1));
            dedup.into_iter().map(|(p, _)| p).collect()
        } else {
            Vec::new()
        };
        let active_pats: &[&str] = if o.mode == 'F' && multi { &ordered_fixed } else { &pat_lines };
        let mut first = true;
        for p in active_pats {
            if !first { src.push('|'); }
            first = false;
            if multi { src.push_str("(?:"); }
            match o.mode {
                'F' => src.push_str(&escape_fixed_raw(p)),
                'E' => src.push_str(&grep_ere_to_rust(p)),
                'P' => src.push_str(&rewrite_raw_tunnel_in_regex(p)),
                _ => src.push_str(&grep_ere_to_rust(&bre_to_ere(p))),
            }
            if multi { src.push(')'); }
        }
        if first { src.push_str(r"\b\B"); }
        if o.line { src.push_str(")$"); }
        let bytes_only = !o.icase && !o.word && (o.mode == 'F' || (src.is_ascii()
            && !src.contains('.') && !src.contains("[^") && !src.contains('\\') && !src.contains("[:")));
        let is_plain_lit = |p: &str| {
            !p.is_empty()
                && !p.contains('\r')
                && p.bytes().all(|b| b >= 0x80 || b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'/' | b'=' | b',' | b' '))
        };
        let (lit, exact_lit) = if !multi && !o.icase {
            if let Some(p) = patterns.first() {
                if !o.line && !p.is_empty() && !p.contains('\r') && (o.mode == 'F' || is_plain_lit(p)) {
                    let raw = crate::shell::decode_raw_bytes(p);
                    (Some(memchr::memmem::Finder::new(raw.as_ref()).into_owned()), false)
                } else if !o.word && o.line && !p.is_empty() && !p.contains('\r') && (o.mode == 'F' || is_plain_lit(p)) {
                    let raw = crate::shell::decode_raw_bytes(p);
                    (Some(memchr::memmem::Finder::new(raw.as_ref()).into_owned()), true)
                } else if !o.word && !o.line && o.mode != 'F' {
                    if let Some(inner) = p.strip_prefix('^').and_then(|s| s.strip_suffix('$')) {
                        if is_plain_lit(inner) {
                            let raw = crate::shell::decode_raw_bytes(inner);
                            (Some(memchr::memmem::Finder::new(raw.as_ref()).into_owned()), true)
                        } else {
                            (None, false)
                        }
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };
        let icase_lit = if !multi && o.icase && !o.line {
            patterns.first().and_then(|p| {
                if !p.is_empty() && p.is_ascii() && !p.contains('\r') && (o.mode == 'F' || is_plain_lit(p)) {
                    Some(IcaseLit::new(p.as_bytes()))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let multi_lit = if !o.icase && !o.line && !o.zero && lit.is_none() && !active_pats.is_empty() && active_pats.len() <= 4096 {
            let mut branches: Vec<Vec<u8>> = Vec::new();
            let mut ok = true;
            match o.mode {
                'F' => {
                    for &p in active_pats {
                        let raw = crate::shell::decode_raw_bytes(p);
                        if raw.is_empty() || !raw.is_ascii() || raw.contains(&b'\r') || raw.contains(&b'\n') {
                            ok = false;
                            break;
                        }
                        branches.push(raw.into_owned());
                    }
                }
                'E' | 'P' => {
                    for &p in active_pats {
                        let inner = if p.starts_with('(') && p.ends_with(')') && !p[1..p.len() - 1].contains(['(', ')']) {
                            &p[1..p.len() - 1]
                        } else {
                            p
                        };
                        for part in inner.split('|') {
                            if !is_plain_lit(part) || !part.is_ascii() || branches.len() >= 4096 {
                                ok = false;
                                break;
                            }
                            branches.push(part.as_bytes().to_vec());
                        }
                        if !ok {
                            break;
                        }
                    }
                }
                _ => ok = false,
            }
            if ok { MultiLit::new(branches) } else { None }
        } else {
            None
        };
        let all_fixed_no_nl = o.mode == 'F'
            && !o.zero
            && !o.icase
            && !o.line
            && !o.word
            && !pat_lines.is_empty()
            && pat_lines.iter().all(|p| {
                let raw = crate::shell::decode_raw_bytes(p);
                !raw.is_empty() && !raw.contains(&b'\r') && !raw.contains(&b'\n')
            });
        let allow_whole = !o.zero
            && !o.invert
            && (!o.line || exact_lit)
            && (!o.word || lit.is_some() || multi_lit.is_some() || icase_lit.is_some())
            && (!o.icase || icase_lit.is_some())
            && !o.initial_tab
            && !first;
        // POSIX ERE/BRE leftmost-longest alternation for `-o` / `--color`: expand `|` branches
        // into separate compiled candidates so `a|aa` or `a(b|bc)` picks the longest match at
        // the leftmost start position instead of Rust regex's Perl leftmost-first branch.
        let posix_alts = if (o.only || o.color || o.word) && !matches!(o.mode, 'F' | 'P') && !first {
            let mut branches: Vec<String> = Vec::new();
            let mut ok = true;
            for p in &pat_lines {
                let ere = if o.mode == 'E' { (*p).to_string() } else { bre_to_ere(p) };
                if let Some(exp) = expand_posix_alts(&ere, 64) {
                    if branches.len() + exp.len() > 64 {
                        ok = false;
                        break;
                    }
                    branches.extend(exp);
                } else {
                    if branches.len() + 1 > 64 {
                        ok = false;
                        break;
                    }
                    branches.push(ere);
                }
            }
            if ok && branches.len() > 1 {
                let mut compiled = Vec::with_capacity(branches.len());
                for b in branches {
                    let mut bsrc = String::new();
                    if o.zero { bsrc.push_str("(?s)"); }
                    if o.icase { bsrc.push_str("(?i)"); }
                    if o.line { bsrc.push_str("^(?:"); }
                    bsrc.push_str(&grep_ere_to_rust(&b));
                    if o.line { bsrc.push_str(")$"); }
                    match regex::bytes::RegexBuilder::new(&bsrc).multi_line(false).unicode(!bytes_only).build() {
                        Ok(r) => compiled.push(r),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok { Some(compiled) } else { None }
            } else {
                None
            }
        } else {
            None
        };
        let fixed_word = if o.mode == 'F' && o.word && multi && !o.line && active_pats.len() > 1 {
            Some(FixedWordFallback::new(active_pats, o.icase))
        } else {
            None
        };
        match GrepRegex::new(src, bytes_only, o.word, lit, multi_lit, icase_lit, exact_lit, all_fixed_no_nl, allow_whole, posix_alts, fixed_word) {
            Ok(r) => {
                let arc = std::sync::Arc::new(r);
                if let Some(k) = cache_key {
                    GREP_RE_CACHE.with(|c| {
                        let mut v = c.borrow_mut();
                        if v.len() >= 16 {
                            v.remove(0);
                        }
                        v.push((k, std::sync::Arc::clone(&arc)));
                    });
                }
                arc
            }
            Err(e) => {
                let msg = e.to_string();
                let short = msg.lines().last().unwrap_or("invalid regular expression").trim().to_string();
                eprintln!("grep: {}", short.trim_start_matches("error: "));
                return 2;
            }
        }
    };
    if let Some((mem_in, mem_out)) = mem {
        let show_name = o.with_name.unwrap_or(false);
        let mut any_printed = false;
        let mut err_sink = ErrSink(io.fds[2].as_deref());
        let mut inp = Input::Slice(std::io::Cursor::new(mem_in));
        let stdin_label = match files.first().map(String::as_str) {
            None | Some("-") => o.label.as_deref().unwrap_or("(standard input)"),
            Some(f) => f,
        };
        let m = match grep_stream(&re, &mut inp, stdin_label, true, show_name, &o, &mut any_printed, mem_out, &mut err_sink) {
            Ok(m) => m,
            Err(()) => return 141,
        };
        return if m { 0 } else { 1 };
    }
    let implicit_dot = files.is_empty() && o.recursive;
    if files.is_empty() {
        files.push(if o.recursive { ".".into() } else { "-".into() });
    }
    let single_regular_file = files.len() == 1 && !implicit_dot && !is_dev_stdin(&files[0]) && !rp(&files[0]).is_dir();
    let multi = files.len() > 1 || (o.recursive && !single_regular_file);
    let show_name = o.with_name.unwrap_or(multi);
    let out_fd = match io.fds[1].clone() {
        Some(f) => f,
        None => return 2,
    };
    let out_id = if !o.quiet && !o.count && !o.list && !o.list_non {
        grep_file_id(&out_fd)
    } else {
        None
    };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, &*out_fd);
    let mut any = false;
    let mut any_printed = false;
    let mut err = false;
    let mut targets: Vec<(String, Option<std::path::PathBuf>, Option<u64>)> = vec![];
    if o.recursive {
        let inc_pats: Vec<crate::pattern::Pattern> = o.include.iter().map(|g| crate::pattern::compile_str(g)).collect();
        let exc_pats: Vec<crate::pattern::Pattern> = o.exclude.iter().map(|g| crate::pattern::compile_str(g)).collect();
        let exc_dir_pats: Vec<crate::pattern::Pattern> = o.exclude_dir.iter().map(|g| crate::pattern::compile_str(g)).collect();
        for f in files {
            if !is_dev_stdin(&f) {
                let p = rp(&f);
                if p.is_dir() {
                    walk(&f, &p, implicit_dot, &o, &inc_pats, &exc_pats, &exc_dir_pats, &mut targets);
                    continue;
                }
            }
            targets.push((f, None, None));
        }
    } else if o.dir_skip {
        for f in files {
            if !is_dev_stdin(&f) && rp(&f).is_dir() {
                continue;
            }
            targets.push((f, None, None));
        }
    } else {
        targets = files.into_iter().map(|f| (f, None, None)).collect();
    }

    // Parallel scan for large multi-file searches (e.g. `grep -rn`): splits targets into
    // contiguous chunks so stdout and stderr are flushed in exact deterministic order.
    let nt = if targets.len() >= 16 && !o.quiet && !o.has_context && !targets.iter().any(|(f, _, _)| is_dev_stdin(f)) {
        std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8).min(targets.len() / 8)
    } else {
        1
    };
    if nt > 1 {
        let cwd = CWD.with(|c| c.borrow().clone());
        let chunk_sz = targets.len().div_ceil(nt);
        let chunks: Vec<(Vec<u8>, Vec<u8>, bool, bool)> = std::thread::scope(|s| {
            let mut jhs = Vec::with_capacity(nt);
            for slice in targets.chunks(chunk_sz) {
                let re = &re;
                let o = &o;
                let cwd = &cwd;
                jhs.push(s.spawn(move || {
                    let mut loc_out: Vec<u8> = Vec::new();
                    let mut loc_err: Vec<u8> = Vec::new();
                    let mut small_buf: Vec<u8> = Vec::new();
                    let mut loc_any = false;
                    let mut loc_err_flag = false;
                    let mut loc_printed = false;
                    for (f, p_opt, known_len) in slice {
                        let p_owned;
                        let p: &std::path::Path = match p_opt {
                            Some(pb) => pb.as_path(),
                            None => {
                                p_owned = crate::path::resolve(cwd, f);
                                p_owned.as_path()
                            }
                        };
                        let mut file = match open_grep_file(p) {
                            Ok(fh) => fh,
                            Err(msg) => {
                                if !o.nomsg { let _ = writeln!(loc_err, "grep: {}: {}", f, msg); }
                                loc_err_flag = true;
                                continue;
                            }
                        };
                        if out_id.is_some() && grep_file_id(&file) == out_id {
                            if !o.nomsg {
                                let _ = writeln!(loc_err, "grep: input file '{}' is also the output", f);
                            }
                            loc_err_flag = true;
                            continue;
                        }
                        let m = scan_regular_file(
                            re, &mut file, p, *known_len, f, show_name, o, &mut loc_printed,
                            &mut loc_out, &mut loc_err, &mut small_buf,
                        );
                        if let Ok(true) = m { loc_any = true; }
                    }
                    (loc_out, loc_err, loc_any, loc_err_flag)
                }));
            }
            jhs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        for (loc_out, loc_err, loc_any, loc_err_flag) in chunks {
            if !loc_out.is_empty() && out.write_all(&loc_out).is_err() {
                return 141;
            }
            if !loc_err.is_empty() {
                let _ = out.flush();
                if let Some(efd) = io.fds[2].as_deref() {
                    let _ = (&*efd).write_all(&loc_err);
                }
            }
            any |= loc_any;
            err |= loc_err_flag;
        }
    } else {
        let mut small_buf: Vec<u8> = Vec::new();
        let mut err_sink = ErrSink(io.fds[2].as_deref());
        for (f, p_opt, known_len) in targets {
            // r4: stream the input line by line instead of reading it all first, so
            // `producer | grep -q x` / `grep -m1` stop (and close the pipe) at the first match.
            let stdin = is_dev_stdin(&f);
            let res = if stdin {
                let Some(fd) = io.fds[0].as_deref() else { continue };
                let stdin_label = if f == "-" {
                    o.label.as_deref().unwrap_or("(standard input)")
                } else {
                    f.as_str()
                };
                if out_id.is_some() && grep_file_id(fd) == out_id {
                    let _ = out.flush();
                    if !o.nomsg {
                        let _ = writeln!(err_sink, "grep: input file '{}' is also the output", stdin_label);
                    }
                    err = true;
                    continue;
                }
                let mut inp = Input::Buf(std::io::BufReader::with_capacity(256 * 1024, fd));
                grep_stream(&re, &mut inp, stdin_label, true, show_name, &o, &mut any_printed, &mut out, &mut err_sink)
            } else {
                let p = p_opt.unwrap_or_else(|| rp(&f));
                let mut file = match open_grep_file(&p) {
                    Ok(fh) => fh,
                    Err(msg) => {
                        if !o.nomsg { eprintln!("grep: {}: {}", f, msg); }
                        err = true;
                        continue;
                    }
                };
                if out_id.is_some() && grep_file_id(&file) == out_id {
                    let _ = out.flush();
                    if !o.nomsg {
                        let _ = writeln!(err_sink, "grep: input file '{}' is also the output", f);
                    }
                    err = true;
                    continue;
                }
                scan_regular_file(&re, &mut file, &p, known_len, &f, show_name, &o, &mut any_printed, &mut out, &mut err_sink, &mut small_buf)
            };
            let m = match res {
                Ok(m) => m,
                Err(()) => return 141, // reader of our output went away (SIGPIPE in bash)
            };
            if m {
                any = true;
                if o.quiet {
                    let _ = out.flush();
                    return 0;
                }
            }
        }
    }
    if let Err(e) = out.flush() {
        if e.kind() == std::io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232) {
            return 141;
        }
    }
    if err && !(o.quiet && any) {
        return 2;
    }
    if any {
        0
    } else {
        1
    }
}

fn walk(
    dir: &str,
    dir_path: &std::path::Path,
    strip_dot: bool,
    o: &Opts,
    inc_pats: &[crate::pattern::Pattern],
    exc_pats: &[crate::pattern::Pattern],
    exc_dir_pats: &[crate::pattern::Pattern],
    out: &mut Vec<(String, Option<std::path::PathBuf>, Option<u64>)>,
) {
    let mut entries: Vec<_> = match std::fs::read_dir(dir_path) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(e) => {
            if !o.nomsg {
                eprintln!("grep: {}: {}", dir, crate::shell::io_err_text(&e));
            }
            return;
        }
    };
    crate::applets::sort_dir_entries(&mut entries);
    for e in entries {
        let os_name = e.file_name();
        let name = os_name.to_string_lossy();
        let full = if strip_dot && dir == "." {
            name.to_string()
        } else if dir.ends_with('/') {
            format!("{}{}", dir, name)
        } else {
            format!("{}/{}", dir, name)
        };
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_dir() {
            if exc_dir_pats.iter().any(|g| g.matches(&name)) {
                continue;
            }
            let sub_path = crate::path::win_verbatim_if_trailing(dir_path.join(&os_name));
            walk(&full, &sub_path, false, o, inc_pats, exc_pats, exc_dir_pats, out);
        } else if ft.is_file() {
            if !inc_pats.is_empty() && !inc_pats.iter().any(|g| g.matches(&name)) {
                continue;
            }
            if exc_pats.iter().any(|g| g.matches(&name)) {
                continue;
            }
            out.push((full, Some(crate::path::win_verbatim_if_trailing(dir_path.join(&os_name))), e.metadata().ok().map(|m| m.len())));
        }
    }
}

struct ErrSink<'a>(Option<&'a std::fs::File>);

impl Write for ErrSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(mut f) = self.0 { let _ = f.write_all(buf); }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[inline]
fn grep_file_id(f: &std::fs::File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata().ok()?;
        if !m.is_file() {
            return None;
        }
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION};
        let h = f.as_raw_handle() as _;
        if unsafe { GetFileType(h) } != 1 /* FILE_TYPE_DISK */ {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
            return None;
        }
        let idx = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Some((info.dwVolumeSerialNumber as u64, idx))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        None
    }
}

#[inline(never)]
fn open_grep_file(p: &std::path::Path) -> Result<std::fs::File, String> {
    match std::fs::File::open(p) {
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && p.is_dir() => Err("Is a directory".into()),
        #[cfg(not(windows))]
        Ok(fh) if fh.metadata().is_ok_and(|m| m.is_dir()) => Err("Is a directory".into()),
        Ok(fh) => Ok(fh),
        Err(e) => Err(crate::shell::io_err_text(&e)),
    }
}

enum Input<'a> {
    Buf(std::io::BufReader<&'a std::fs::File>),
    Slice(std::io::Cursor<&'a [u8]>),
}

impl Input<'_> {
    #[inline]
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Input::Buf(r) => r.fill_buf(),
            Input::Slice(c) => c.fill_buf(),
        }
    }
    #[inline]
    fn consume(&mut self, n: usize) {
        match self {
            Input::Buf(r) => r.consume(n),
            Input::Slice(c) => c.consume(n),
        }
    }
    #[inline]
    fn is_whole(&self) -> bool {
        matches!(self, Input::Slice(_))
    }
    fn rewind_unread(&mut self, extra: u64) {
        if let Input::Buf(r) = self {
            use std::io::{Seek, SeekFrom};
            let back = extra + r.buffer().len() as u64;
            if back != 0 { let _ = r.get_mut().seek(SeekFrom::Current(-(back as i64))); }
        }
    }
}

/// Parallel newline-aligned `grep -c` for large regular files (`>= 4 MiB`), keeping constant ~1 MiB RAM.
#[inline(never)]
fn parallel_count_file(re: &GrepRegex, path: &std::path::Path, file_len: u64, o: &Opts) -> Option<usize> {
    use std::io::{Seek, SeekFrom};
    let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
    let nt = if file_len >= 16 * 1024 * 1024 { avail.clamp(1, 8) } else { avail.clamp(1, 4) };
    if nt <= 1 {
        return None;
    }
    let mut probe = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8192];
    let hn = probe.read(&mut head).ok()?;
    if o.bin_mode != BinMode::Text && memchr::memchr(0, &head[..hn]).is_some() {
        return None;
    }
    let mut pts = Vec::with_capacity(nt + 1);
    pts.push(0u64);
    let mut scan_buf = [0u8; 16 * 1024];
    for t in 1..nt {
        let target = file_len * (t as u64) / (nt as u64);
        if target <= *pts.last().unwrap() {
            continue;
        }
        probe.seek(SeekFrom::Start(target)).ok()?;
        let n = probe.read(&mut scan_buf).ok()?;
        let Some(nl) = memchr::memchr(b'\n', &scan_buf[..n]) else {
            return None;
        };
        let split = target + nl as u64 + 1;
        if split < file_len && split > *pts.last().unwrap() {
            pts.push(split);
        }
    }
    pts.push(file_len);
    if pts.len() <= 2 {
        return None;
    }
    let strip_cr = cfg!(windows) && !o.binary_raw && !o.zero;
    let total: Result<usize, ()> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(pts.len() - 1);
        for w in pts.windows(2) {
            let (start, end) = (w[0], w[1]);
            handles.push(s.spawn(move || -> Result<usize, ()> {
                let mut f = std::fs::File::open(path).map_err(|_| ())?;
                f.seek(SeekFrom::Start(start)).map_err(|_| ())?;
                let mut rem = (end - start) as usize;
                let mut buf = vec![0u8; 256 * 1024];
                let mut carry: Vec<u8> = Vec::new();
                let mut carry_ascii = true;
                let mut count = 0usize;
                while rem > 0 {
                    let want = buf.len().min(rem);
                    let n = match f.read(&mut buf[..want]) {
                        Ok(0) => break,
                        Ok(k) => k,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return Err(()),
                    };
                    rem -= n;
                    let avail_s = &buf[..n];
                    let chunk_ascii = re.lit.is_some() || re.multi_lit.is_some() || re.bytes_only || avail_s.is_ascii();
                    let mut pos = 0usize;
                    if !carry.is_empty() {
                        if let Some(rel) = memchr::memchr(b'\n', avail_s) {
                            carry.extend_from_slice(&avail_s[..rel]);
                            let line = if strip_cr { carry.strip_suffix(b"\r").unwrap_or(&carry) } else { &carry };
                            if re.is_match_ascii(line, carry_ascii && chunk_ascii) {
                                count += 1;
                            }
                            carry.clear();
                            carry_ascii = true;
                            pos = rel + 1;
                        } else {
                            carry_ascii &= chunk_ascii;
                            carry.extend_from_slice(avail_s);
                            continue;
                        }
                    }
                    let slice = &avail_s[pos..];
                    if slice.is_empty() {
                        continue;
                    }
                    if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                        let complete = &slice[..=last_nl];
                        if let Some(ref f) = re.lit.as_ref().filter(|_| !re.exact_lit && !re.word) {
                            let nlen = f.needle().len();
                            let mut p = 0usize;
                            for ms in f.find_iter(complete) {
                                if ms < p {
                                    continue;
                                }
                                count += 1;
                                let m_end = ms + nlen;
                                p = if m_end < complete.len() && complete[m_end] == b'\n' {
                                    m_end + 1
                                } else {
                                    m_end + memchr::memchr(b'\n', &complete[m_end..]).unwrap_or(complete.len() - 1 - m_end) + 1
                                };
                            }
                        } else if re.lit.is_some()
                            || re.multi_lit.is_some()
                            || re.has_backref_prefilter()
                            || (re.icase_lit.is_some() && chunk_ascii)
                            || (re.icase_lit.is_none()
                                && re.backref.is_none()
                                && chunk_ascii
                                && (!strip_cr || memchr::memchr(b'\r', complete).is_none()))
                        {
                            let mut p = 0usize;
                            while p < complete.len() {
                                let Some((_, m_end)) = re.find_whole(complete, p, strip_cr) else { break };
                                count += 1;
                                p = if m_end < complete.len() && complete[m_end] == b'\n' {
                                    m_end + 1
                                } else {
                                    m_end + memchr::memchr(b'\n', &complete[m_end..]).unwrap_or(complete.len() - 1 - m_end) + 1
                                };
                            }
                        } else {
                            let mut p = 0usize;
                            while p < complete.len() {
                                let rel = memchr::memchr(b'\n', &complete[p..]).unwrap();
                                let raw = &complete[p..p + rel];
                                let line = if strip_cr { raw.strip_suffix(b"\r").unwrap_or(raw) } else { raw };
                                if re.is_match_ascii(line, chunk_ascii) {
                                    count += 1;
                                }
                                p += rel + 1;
                            }
                        }
                        if last_nl + 1 < slice.len() {
                            carry_ascii = chunk_ascii;
                            carry.extend_from_slice(&slice[last_nl + 1..]);
                        }
                    } else {
                        carry_ascii = chunk_ascii;
                        carry.extend_from_slice(slice);
                    }
                }
                if !carry.is_empty() {
                    let line = if strip_cr { carry.strip_suffix(b"\r").unwrap_or(&carry) } else { &carry };
                    if re.is_match_ascii(line, carry_ascii) {
                        count += 1;
                    }
                }
                Ok(count)
            }));
        }
        let mut sum = 0usize;
        for h in handles {
            sum += h.join().map_err(|_| ())??;
        }
        Ok(sum)
    });
    total.ok()
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn scan_regular_file(
    re: &GrepRegex,
    file: &mut std::fs::File,
    path: &std::path::Path,
    known_len: Option<u64>,
    name: &str,
    show_name: bool,
    o: &Opts,
    any_printed: &mut bool,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    small_buf: &mut Vec<u8>,
) -> Result<bool, ()> {
    let meta_len = known_len.or_else(|| file.metadata().ok().filter(|m| m.is_file()).map(|m| m.len()));
    if let Some(len) = meta_len {
        if !o.quiet && o.max.is_none() && len <= 64 * 1024 {
            let n_expect = len as usize;
            small_buf.resize(n_expect, 0);
            let mut got = 0usize;
            let mut read_ok = true;
            while got < n_expect {
                match file.read(&mut small_buf[got..]) {
                    Ok(0) => break,
                    Ok(k) => got += k,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        read_ok = false;
                        break;
                    }
                }
            }
            if read_ok {
                small_buf.truncate(got);
                // Fast whole-file rejection (and direct `-l` acceptance) for small files:
                // skips binary check, StreamState setup, and line splitting when needle is
                // absent, or emits filename immediately on exact single-line literal `-l` hit.
                if !o.invert && !o.list_non && !o.count && !o.zero {
                    if let Some(ref finder) = re.lit {
                        if finder.find(small_buf).is_none() {
                            return Ok(false);
                        }
                        if o.list
                            && re.exact_lit
                            && !re.word
                            && !re.line_match
                            && !o.only
                            && !o.quiet
                            && o.max.is_none()
                            && !small_buf.is_empty()
                            && !finder.needle().is_empty()
                            && !finder.needle().contains(&b'\n')
                            && !finder.needle().contains(&b'\r')
                        {
                            if o.bin_mode == BinMode::WithoutMatch && memchr::memchr(0, small_buf).is_some() {
                                return Ok(false);
                            }
                            let term = if o.null { b"\0".as_slice() } else { b"\n".as_slice() };
                            if out.write_all(name.as_bytes()).is_err() || out.write_all(term).is_err() {
                                return Err(());
                            }
                            return Ok(true);
                        }
                    } else if let Some(ref ml) = re.multi_lit {
                        if ml.find(small_buf, 0, false).is_none() {
                            return Ok(false);
                        }
                    } else if let Some(ref il) = re.icase_lit {
                        if small_buf.is_ascii() && il.find(small_buf, 0, false).is_none() {
                            return Ok(false);
                        }
                    } else if let Some(ref brs) = re.backref {
                        if brs.len() == 1 {
                            if let Some(finder) = brs[0].best_req_finder() {
                                if finder.find(small_buf).is_none() {
                                    return Ok(false);
                                }
                            }
                        }
                    }
                }
                let mut inp = Input::Slice(std::io::Cursor::new(&small_buf[..]));
                return grep_stream(re, &mut inp, name, false, show_name, o, any_printed, out, err_out);
            }
            small_buf.clear();
        }
        if len >= 4 * 1024 * 1024
            && o.count
            && !o.quiet
            && !o.list
            && !o.list_non
            && o.max.is_none()
            && (re.whole_buf_ok || re.backref.is_some())
            && !o.zero
            && !o.invert
            && !o.has_context
            && !o.only
            && !o.byte_offset
        {
            if let Some(cnt) = parallel_count_file(re, path, len, o) {
                let sep = if o.null { "\0" } else { ":" };
                let r = if show_name { writeln!(out, "{}{}{}", name, sep, cnt) } else { writeln!(out, "{}", cnt) };
                if r.is_err() {
                    return Err(());
                }
                return Ok(cnt > 0);
            }
        }
    }
    let mut inp = Input::Buf(std::io::BufReader::with_capacity(256 * 1024, &*file));
    grep_stream(re, &mut inp, name, false, show_name, o, any_printed, out, err_out)
}

fn is_broken(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232)
}

enum LineAct {
    Continue,
    Break,
    Return(bool),
}

struct StreamState {
    binary: bool,
    count: usize,
    last_printed: Option<usize>,
    pending_after: usize,
    before: Vec<(usize, u64, Vec<u8>)>,
    before_head: usize,
    ln: usize,
    offset: u64,
    stop_at: Option<u64>,
}

impl StreamState {
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn feed_line(
        &mut self,
        raw: &[u8],
        nread: usize,
        ascii_hint: bool,
        re: &GrepRegex,
        name: &str,
        show_name: bool,
        o: &Opts,
        any_printed: &mut bool,
        out: &mut dyn Write,
        err_out: &mut dyn Write,
    ) -> Result<LineAct, ()> {
        let line_offset = self.offset;
        self.offset += nread as u64;
        let cur = self.ln;
        self.ln += 1;
        let strip_cr = cfg!(windows) && !o.binary_raw && !o.zero;
        let line = if strip_cr { raw.strip_suffix(b"\r").unwrap_or(raw) } else { raw };
        let is_match = if self.binary && !o.zero && memchr::memchr(0, line).is_some() {
            line.split(|&b| b == 0).any(|seg| re.is_match_ascii(seg, ascii_hint) != o.invert)
        } else {
            re.is_match_ascii(line, ascii_hint) != o.invert
        };
        // -m with -A emits only non-selected trailing records, never the next match.
        if self.stop_at.is_some() && is_match { return Ok(LineAct::Break); }
        if is_match {
            self.count += 1;
            if o.quiet {
                return Ok(LineAct::Return(true));
            }
            if o.list || o.list_non { return Ok(LineAct::Break); }
            if o.max == Some(self.count) { self.stop_at = Some(self.offset); }
            if o.count {
                return Ok(if self.stop_at.is_some() { LineAct::Break } else { LineAct::Continue });
            }
            if self.binary {
                let _ = out.flush();
                let _ = writeln!(err_out, "grep: {}: binary file matches", name);
                return Ok(LineAct::Return(true));
            }
            if o.has_context {
                let start = cur.saturating_sub(o.before);
                let gap = match self.last_printed {
                    Some(lp) => lp + 1 < start,
                    None => *any_printed,
                };
                if gap {
                    if let Some(ref gs) = o.group_sep {
                        writeln!(out, "{}", gs).map_err(|_| ())?;
                    }
                }
                let blen = self.before.len();
                for idx in 0..blen {
                    let (c, off, l) = &self.before[(self.before_head + idx) % blen];
                    if *c >= start && self.last_printed.is_none_or(|lp| *c > lp) {
                        print_line(out, name, show_name, o, c + 1, *off, l, '-', None).map_err(|_| ())?;
                        *any_printed = true;
                    }
                }
                self.before.clear();
                self.before_head = 0;
            }
            if o.only && !o.invert {
                for (ms, me) in re.find_spans(line) {
                    if ms == me {
                        continue;
                    }
                    let r = print_line(out, name, show_name, o, cur + 1, line_offset + ms as u64, &line[ms..me], ':', None);
                    r.map_err(|_| ())?;
                    *any_printed = true;
                }
            } else if !o.only {
                let hl = if o.color && !o.invert { Some(re) } else { None };
                print_line(out, name, show_name, o, cur + 1, line_offset, raw, ':', hl).map_err(|_| ())?;
                *any_printed = true;
            }
            self.last_printed = Some(cur);
            self.pending_after = o.after;
        } else if self.pending_after > 0 {
            print_line(out, name, show_name, o, cur + 1, line_offset, raw, '-', None).map_err(|_| ())?;
            *any_printed = true;
            self.last_printed = Some(cur);
            self.pending_after -= 1;
        } else if o.before > 0 {
            if self.before.len() < o.before {
                self.before.push((cur, line_offset, raw.to_vec()));
            } else {
                let slot = &mut self.before[self.before_head];
                slot.0 = cur;
                slot.1 = line_offset;
                slot.2.clear();
                slot.2.extend_from_slice(raw);
                self.before_head = (self.before_head + 1) % o.before;
            }
        }
        Ok(if self.stop_at.is_some() && self.pending_after == 0 { LineAct::Break } else { LineAct::Continue })
    }
}

#[inline]
fn push_usize_dec(dst: &mut Vec<u8>, mut n: usize) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    dst.extend_from_slice(&tmp[i..]);
}

/// Grep one input. Ok(matched) or Err(()) when writing hit a closed pipe.
#[allow(clippy::too_many_arguments)]
fn grep_stream(
    re: &GrepRegex,
    rd: &mut Input<'_>,
    name: &str,
    stdin: bool,
    show_name: bool,
    o: &Opts,
    any_printed: &mut bool,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> Result<bool, ()> {
    let delim = if o.zero { 0 } else { b'\n' };
    let binary = !o.zero && o.bin_mode != BinMode::Text && rd.fill_buf()
        .map(|b| memchr::memchr(0, &b[..b.len().min(8192)]).is_some())
        .unwrap_or(false);
    let sep = if o.null { "\0" } else { ":" };
    let mut state = StreamState {
        binary,
        count: 0,
        last_printed: None,
        pending_after: 0,
        before: Vec::new(),
        before_head: 0,
        ln: 0,
        offset: 0,
        stop_at: None,
    };
    let skip_scan = (binary && o.bin_mode == BinMode::WithoutMatch) || o.max == Some(0);
    let fast_plain = !binary && !o.zero && !o.color && !o.only && !show_name && !o.number
        && !o.byte_offset && !o.has_context && !o.count && !o.list && !o.list_non
        && !o.quiet && o.max.is_none();
    let whole_buf_mode = !binary && re.whole_buf_ok && !o.has_context && !o.only && !o.color
        && !o.byte_offset && o.max.is_none() && !o.list_non;
    let whole_only_mode = !binary && o.only && !o.invert && !o.color && !o.has_context
        && !o.byte_offset && !o.number && !show_name && !o.zero && o.max.is_none()
        && !o.count && !o.list && !o.list_non && !o.quiet && re.whole_only_ok;
    let whole_ctx_skip = !binary && re.whole_buf_ok && o.has_context && !o.invert
        && !o.zero && !o.byte_offset && o.max.is_none() && !o.list_non && o.before <= 64;
    let whole_file = rd.is_whole();
    let mut carry: Vec<u8> = Vec::new();
    let mut carry_ascii = true;
    let mut only_buf: Vec<u8> = if whole_only_mode { Vec::with_capacity(64 * 1024 + 256) } else { Vec::new() };
    let mut out_buf: Vec<u8> = if whole_buf_mode && !o.count && !o.quiet && !o.list {
        Vec::with_capacity(64 * 1024 + 256)
    } else {
        Vec::new()
    };
    if !skip_scan {
        loop {
            let avail = match rd.fill_buf() {
                Ok([]) => break,
                Ok(b) => b,
                Err(_) => break,
            };
            // Check ASCII once per buffer (skipped altogether for literal or byte-only patterns).
            let chunk_ascii = re.lit.is_some() || re.multi_lit.is_some() || re.bytes_only || avail.is_ascii();
            let mut pos = 0usize;
            let mut stop: Option<Result<bool, ()>> = None;

            // Whole-buffer SIMD fast path for `grep -o` (streams 256 KiB chunks directly via
            // `find_iter` without per-line splitting or per-line Vec allocation).
            if whole_only_mode {
                if !carry.is_empty() {
                    if let Some(rel) = memchr::memchr(b'\n', avail) {
                        carry.extend_from_slice(&avail[..rel]);
                        let nread = carry.len() + 1;
                        let asc = carry_ascii && chunk_ascii;
                        let act = state.feed_line(&carry, nread, asc, re, name, show_name, o, any_printed, out, err_out);
                        carry.clear();
                        carry_ascii = true;
                        pos = rel + 1;
                        match act {
                            Ok(LineAct::Continue) => {}
                            Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                            Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                            Err(()) => { stop = Some(Err(())); }
                        }
                    } else {
                        carry_ascii &= chunk_ascii;
                        carry.extend_from_slice(avail);
                        pos = avail.len();
                    }
                }
                if stop.is_none() && pos < avail.len() && carry.is_empty() {
                    let slice = &avail[pos..];
                    let strip_cr = cfg!(windows) && !o.binary_raw && !o.zero;
                    let use_multi_lit_only = re.multi_lit.is_some()
                        && o.mode != 'P'
                        && re.reset_k_cap.is_none()
                        && re.reset_k_prefix_len.is_none();
                    if re.lit.is_some()
                        || use_multi_lit_only
                        || re.has_backref_prefilter()
                        || (chunk_ascii && (!strip_cr || memchr::memchr(b'\r', slice).is_none()))
                    {
                        if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                            let complete = &slice[..=last_nl];
                            only_buf.clear();
                            if let Some(ref finder) = re.lit {
                                let needle = finder.needle();
                                for _ in finder.find_iter(complete) {
                                    state.count += 1;
                                    only_buf.extend_from_slice(needle);
                                    only_buf.push(b'\n');
                                    if only_buf.len() >= 64 * 1024 {
                                        if out.write_all(&only_buf).is_err() {
                                            stop = Some(Err(()));
                                            break;
                                        }
                                        only_buf.clear();
                                        *any_printed = true;
                                    }
                                }
                            } else if let Some(ref ml) = re.multi_lit.as_ref().filter(|_| use_multi_lit_only) {
                                let mut p = 0usize;
                                while p < complete.len() {
                                    let Some((ms, me)) = ml.find(complete, p, false) else { break };
                                    state.count += 1;
                                    only_buf.extend_from_slice(&complete[ms..me]);
                                    only_buf.push(b'\n');
                                    if only_buf.len() >= 64 * 1024 {
                                        if out.write_all(&only_buf).is_err() {
                                            stop = Some(Err(()));
                                            break;
                                        }
                                        only_buf.clear();
                                        *any_printed = true;
                                    }
                                    p = me;
                                }
                            } else if let Some(ref pc) = re.prefix_class.as_ref().filter(|_| re.reset_k_cap.is_none()) {
                                let kpre = re.reset_k_prefix_len.unwrap_or(0);
                                let slen = pc.suffix.len();
                                if let Some(ref finder) = pc.prefix {
                                    let plen = finder.needle().len();
                                    let mut p = 0usize;
                                    while p < complete.len() {
                                        let Some(rel) = finder.find(&complete[p..]) else { break };
                                        let hit = p + rel;
                                        let cls_s = hit + plen;
                                        let mut end = cls_s;
                                        while end < complete.len() && pc.class[complete[end] as usize] {
                                            end += 1;
                                        }
                                        if end > cls_s && (slen == 0 || complete[end..].starts_with(&pc.suffix)) {
                                            let me = end + slen;
                                            state.count += 1;
                                            let ms = hit + kpre;
                                            if ms < me {
                                                only_buf.extend_from_slice(&complete[ms..me]);
                                                only_buf.push(b'\n');
                                                if only_buf.len() >= 64 * 1024 {
                                                    if out.write_all(&only_buf).is_err() {
                                                        stop = Some(Err(()));
                                                        break;
                                                    }
                                                    only_buf.clear();
                                                    *any_printed = true;
                                                }
                                            }
                                            p = me;
                                        } else {
                                            p = hit + 1;
                                        }
                                    }
                                } else {
                                    let mut p = 0usize;
                                    let n = complete.len();
                                    while p < n {
                                        while p < n && !pc.class[complete[p] as usize] {
                                            p += 1;
                                        }
                                        if p >= n {
                                            break;
                                        }
                                        let s = p;
                                        p += 1;
                                        while p < n && pc.class[complete[p] as usize] {
                                            p += 1;
                                        }
                                        state.count += 1;
                                        let ms = s + kpre;
                                        if ms < p {
                                            only_buf.extend_from_slice(&complete[ms..p]);
                                            only_buf.push(b'\n');
                                            if only_buf.len() >= 64 * 1024 {
                                                if out.write_all(&only_buf).is_err() {
                                                    stop = Some(Err(()));
                                                    break;
                                                }
                                                only_buf.clear();
                                                *any_printed = true;
                                            }
                                        }
                                    }
                                }
                            } else if let Some(ref brs) = re.backref {
                                if let Some(finder) = brs[0].best_req_finder() {
                                    let mut p = 0usize;
                                    while p < complete.len() {
                                        let Some(rel) = finder.find(&complete[p..]) else { break };
                                        let hit = p + rel;
                                        let ls = memchr::memrchr(b'\n', &complete[p..hit]).map_or(p, |r| p + r + 1);
                                        let le = memchr::memchr(b'\n', &complete[hit..]).map_or(complete.len(), |r| hit + r);
                                        let raw = &complete[ls..le];
                                        let line = if strip_cr { raw.strip_suffix(b"\r").unwrap_or(raw) } else { raw };
                                        let spans = re.find_backref_spans(brs, line);
                                        if !spans.is_empty() {
                                            state.count += 1;
                                            for (ms, me) in spans {
                                                if ms < me {
                                                    only_buf.extend_from_slice(&line[ms..me]);
                                                    only_buf.push(b'\n');
                                                    if only_buf.len() >= 64 * 1024 {
                                                        if out.write_all(&only_buf).is_err() {
                                                            stop = Some(Err(()));
                                                            break;
                                                        }
                                                        only_buf.clear();
                                                        *any_printed = true;
                                                    }
                                                }
                                            }
                                            if stop.is_some() {
                                                break;
                                            }
                                        }
                                        p = if le < complete.len() { le + 1 } else { complete.len() };
                                    }
                                }
                            } else if let Some(kpre) = re.reset_k_prefix_len {
                                for m in re.utf8.find_iter(complete) {
                                    state.count += 1;
                                    let ms = m.start() + kpre;
                                    let me = m.end();
                                    if ms < me {
                                        only_buf.extend_from_slice(&complete[ms..me]);
                                        only_buf.push(b'\n');
                                        if only_buf.len() >= 64 * 1024 {
                                            if out.write_all(&only_buf).is_err() {
                                                stop = Some(Err(()));
                                                break;
                                            }
                                            only_buf.clear();
                                            *any_printed = true;
                                        }
                                    }
                                }
                            } else if let Some(g) = re.reset_k_cap {
                                let mut locs = re.utf8.capture_locations();
                                let mut p = 0usize;
                                while p <= complete.len() {
                                    let Some(m) = re.utf8.captures_read_at(&mut locs, complete, p) else { break };
                                    state.count += 1;
                                    if let Some((ms, me)) = locs.get(g) {
                                        if ms < me {
                                            only_buf.extend_from_slice(&complete[ms..me]);
                                            only_buf.push(b'\n');
                                            if only_buf.len() >= 64 * 1024 {
                                                if out.write_all(&only_buf).is_err() {
                                                    stop = Some(Err(()));
                                                    break;
                                                }
                                                only_buf.clear();
                                                *any_printed = true;
                                            }
                                        }
                                    }
                                    p = if m.end() > m.start() { m.end() } else { next_char_pos(complete, m.start()) };
                                }
                            } else {
                                for m in re.utf8.find_iter(complete) {
                                    state.count += 1;
                                    only_buf.extend_from_slice(m.as_bytes());
                                    only_buf.push(b'\n');
                                    if only_buf.len() >= 64 * 1024 {
                                        if out.write_all(&only_buf).is_err() {
                                            stop = Some(Err(()));
                                            break;
                                        }
                                        only_buf.clear();
                                        *any_printed = true;
                                    }
                                }
                            }
                            if stop.is_none() && !only_buf.is_empty() {
                                if out.write_all(&only_buf).is_err() {
                                    stop = Some(Err(()));
                                } else {
                                    *any_printed = true;
                                }
                                only_buf.clear();
                            }
                            pos += last_nl + 1;
                            if stop.is_none() && pos < avail.len() {
                                carry_ascii = chunk_ascii;
                                carry.extend_from_slice(&avail[pos..]);
                                pos = avail.len();
                            }
                            rd.consume(pos);
                            if let Some(Err(())) = stop {
                                return Err(());
                            }
                            continue;
                        }
                    }
                }
            }

            // Whole-buffer SIMD jump path for `-C`/`-A`/`-B` context mode: skips non-matching
            // spans inside 256 KiB chunks via `find_whole` and only extracts the last `o.before`
            // lines before each hit (or chunk end).
            if whole_ctx_skip {
                if !carry.is_empty() {
                    if let Some(rel) = memchr::memchr(b'\n', avail) {
                        carry.extend_from_slice(&avail[..rel]);
                        let nread = carry.len() + 1;
                        let asc = carry_ascii && chunk_ascii;
                        let act = state.feed_line(&carry, nread, asc, re, name, show_name, o, any_printed, out, err_out);
                        carry.clear();
                        carry_ascii = true;
                        pos = rel + 1;
                        match act {
                            Ok(LineAct::Continue) => {}
                            Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                            Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                            Err(()) => { stop = Some(Err(())); }
                        }
                    } else {
                        carry_ascii &= chunk_ascii;
                        carry.extend_from_slice(avail);
                        pos = avail.len();
                    }
                }
                if stop.is_none() && pos < avail.len() && carry.is_empty() {
                    let slice = &avail[pos..];
                    let strip_cr = cfg!(windows) && !o.binary_raw && !o.zero;
                    if re.lit.is_some()
                        || re.multi_lit.is_some()
                        || re.has_backref_prefilter()
                        || (re.icase_lit.is_some() && chunk_ascii)
                        || (re.icase_lit.is_none() && chunk_ascii && (!strip_cr || memchr::memchr(b'\r', slice).is_none()))
                    {
                        if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                            let complete = &slice[..=last_nl];
                            let mut p = 0usize;
                            let mut ends = [0usize; 64];
                            let mut starts = [0usize; 64];
                            while stop.is_none() && p < complete.len() {
                                if state.pending_after > 0 {
                                    let rel = memchr::memchr(b'\n', &complete[p..]).unwrap();
                                    let act = state.feed_line(&complete[p..p + rel], rel + 1, chunk_ascii, re, name, show_name, o, any_printed, out, err_out);
                                    p += rel + 1;
                                    match act {
                                        Ok(LineAct::Continue) => {}
                                        Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                                        Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                                        Err(()) => { stop = Some(Err(())); }
                                    }
                                    continue;
                                }
                                match re.find_whole(complete, p, strip_cr) {
                                    None => {
                                        let n_lines = memchr::memchr_iter(b'\n', &complete[p..]).count();
                                        if n_lines >= o.before {
                                            if o.before > 0 {
                                                let mut scan_end = complete.len();
                                                let mut found = 0usize;
                                                while found < o.before && scan_end > p {
                                                    let line_end = scan_end - 1;
                                                    let line_start = memchr::memrchr(b'\n', &complete[p..line_end])
                                                        .map_or(p, |r| p + r + 1);
                                                    ends[found] = line_end;
                                                    starts[found] = line_start;
                                                    scan_end = line_start;
                                                    found += 1;
                                                }
                                                state.before.resize_with(found, || (0, 0, Vec::new()));
                                                state.before.truncate(found);
                                                state.before_head = 0;
                                                let base_ln = state.ln + n_lines - found;
                                                for k in 0..found {
                                                    let rev = found - 1 - k;
                                                    let slot = &mut state.before[k];
                                                    slot.0 = base_ln + k;
                                                    slot.1 = 0;
                                                    slot.2.clear();
                                                    slot.2.extend_from_slice(&complete[starts[rev]..ends[rev]]);
                                                }
                                            }
                                            state.ln += n_lines;
                                            p = complete.len();
                                        } else {
                                            while stop.is_none() && p < complete.len() {
                                                let rel = memchr::memchr(b'\n', &complete[p..]).unwrap();
                                                let act = state.feed_line(&complete[p..p + rel], rel + 1, chunk_ascii, re, name, show_name, o, any_printed, out, err_out);
                                                p += rel + 1;
                                                match act {
                                                    Ok(LineAct::Continue) => {}
                                                    Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                                                    Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                                                    Err(()) => { stop = Some(Err(())); }
                                                }
                                            }
                                        }
                                        break;
                                    }
                                    Some((m_start, _m_end)) => {
                                        let match_line_start = memchr::memrchr(b'\n', &complete[p..m_start])
                                            .map_or(p, |r| p + r + 1);
                                        if match_line_start > p {
                                            let n_skip = memchr::memchr_iter(b'\n', &complete[p..match_line_start]).count();
                                            if n_skip >= o.before {
                                                if o.before > 0 {
                                                    let mut scan_end = match_line_start;
                                                    let mut found = 0usize;
                                                    while found < o.before && scan_end > p {
                                                        let line_end = scan_end - 1;
                                                        let line_start = memchr::memrchr(b'\n', &complete[p..line_end])
                                                            .map_or(p, |r| p + r + 1);
                                                        ends[found] = line_end;
                                                        starts[found] = line_start;
                                                        scan_end = line_start;
                                                        found += 1;
                                                    }
                                                    state.before.resize_with(found, || (0, 0, Vec::new()));
                                                    state.before.truncate(found);
                                                    state.before_head = 0;
                                                    let base_ln = state.ln + n_skip - found;
                                                    for k in 0..found {
                                                        let rev = found - 1 - k;
                                                        let slot = &mut state.before[k];
                                                        slot.0 = base_ln + k;
                                                        slot.1 = 0;
                                                        slot.2.clear();
                                                        slot.2.extend_from_slice(&complete[starts[rev]..ends[rev]]);
                                                    }
                                                }
                                                state.ln += n_skip;
                                                p = match_line_start;
                                            } else {
                                                while stop.is_none() && p < match_line_start {
                                                    let rel = memchr::memchr(b'\n', &complete[p..]).unwrap();
                                                    let act = state.feed_line(&complete[p..p + rel], rel + 1, chunk_ascii, re, name, show_name, o, any_printed, out, err_out);
                                                    p += rel + 1;
                                                    match act {
                                                        Ok(LineAct::Continue) => {}
                                                        Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                                                        Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                                                        Err(()) => { stop = Some(Err(())); }
                                                    }
                                                }
                                            }
                                        }
                                        if stop.is_none() && p < complete.len() {
                                            let rel = memchr::memchr(b'\n', &complete[p..]).unwrap();
                                            let act = state.feed_line(&complete[p..p + rel], rel + 1, chunk_ascii, re, name, show_name, o, any_printed, out, err_out);
                                            p += rel + 1;
                                            match act {
                                                Ok(LineAct::Continue) => {}
                                                Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                                                Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                                                Err(()) => { stop = Some(Err(())); }
                                            }
                                        }
                                    }
                                }
                            }
                            pos += if stop.is_some() { p } else { last_nl + 1 };
                            if stop.is_none() && pos < avail.len() {
                                carry_ascii = chunk_ascii;
                                carry.extend_from_slice(&avail[pos..]);
                                pos = avail.len();
                            }
                            rd.consume(pos);
                            if let Some(res) = stop {
                                match res {
                                    Ok(true) => return Ok(true),
                                    Ok(false) => break,
                                    Err(()) => return Err(()),
                                }
                            }
                            continue;
                        }
                    }
                }
            }

            // Whole-buffer SIMD fast path: scan entire newline-terminated chunk without
            // splitting non-matching lines; computes line numbers only on matching hits.
            if whole_buf_mode {
                if !carry.is_empty() {
                    if let Some(rel) = memchr::memchr(b'\n', avail) {
                        carry.extend_from_slice(&avail[..rel]);
                        let nread = carry.len() + 1;
                        let asc = carry_ascii && chunk_ascii;
                        let act = state.feed_line(&carry, nread, asc, re, name, show_name, o, any_printed, out, err_out);
                        carry.clear();
                        carry_ascii = true;
                        pos = rel + 1;
                        match act {
                            Ok(LineAct::Continue) => {}
                            Ok(LineAct::Break) => { stop = Some(Ok(false)); }
                            Ok(LineAct::Return(v)) => { stop = Some(Ok(v)); }
                            Err(()) => { stop = Some(Err(())); }
                        }
                    } else {
                        carry_ascii &= chunk_ascii;
                        carry.extend_from_slice(avail);
                        pos = avail.len();
                    }
                }
                if stop.is_none() && pos < avail.len() && carry.is_empty() {
                    let slice = &avail[pos..];
                    let strip_cr = cfg!(windows) && !o.binary_raw && !o.zero;
                    if re.lit.is_some()
                        || re.multi_lit.is_some()
                        || re.has_backref_prefilter()
                        || (re.icase_lit.is_some() && chunk_ascii)
                        || (re.icase_lit.is_none() && chunk_ascii && (!strip_cr || memchr::memchr(b'\r', slice).is_none()))
                    {
                        if whole_file && pos == 0 && re.find_whole(slice, 0, strip_cr).is_none() {
                            let n = avail.len();
                            rd.consume(n);
                            break;
                        }
                        if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                            let complete = &slice[..=last_nl];
                            let mut p = 0usize;
                            let name_bytes = name.as_bytes();
                            let sep_byte = if o.null { 0u8 } else { b':' };
                            out_buf.clear();
                            while p < complete.len() {
                                let Some((m_start, m_end)) = re.find_whole(complete, p, strip_cr) else {
                                    if o.number && (!whole_file || pos + last_nl + 1 < avail.len()) {
                                        state.ln += memchr::memchr_iter(b'\n', &complete[p..]).count();
                                    }
                                    p = complete.len();
                                    break;
                                };
                                let line_end = if m_end < complete.len() && complete[m_end] == b'\n' {
                                    m_end
                                } else {
                                    m_end + memchr::memchr(b'\n', &complete[m_end..]).unwrap_or(complete.len() - 1 - m_end)
                                };
                                if o.quiet {
                                    stop = Some(Ok(true));
                                    p = line_end + 1;
                                    break;
                                }
                                state.count += 1;
                                if o.list {
                                    stop = Some(Ok(false));
                                    p = line_end + 1;
                                    break;
                                }
                                if !o.count {
                                    let line_start = memchr::memrchr(b'\n', &complete[p..m_start])
                                        .map_or(p, |rel| p + rel + 1);
                                    if o.number {
                                        state.ln += memchr::memchr_iter(b'\n', &complete[p..line_start]).count() + 1;
                                    }
                                    if show_name {
                                        out_buf.extend_from_slice(name_bytes);
                                        out_buf.push(sep_byte);
                                    }
                                    if o.number {
                                        push_usize_dec(&mut out_buf, state.ln);
                                        out_buf.push(b':');
                                    }
                                    out_buf.extend_from_slice(&complete[line_start..=line_end]);
                                    if out_buf.len() >= 64 * 1024 {
                                        if out.write_all(&out_buf).is_err() {
                                            out_buf.clear();
                                            stop = Some(Err(()));
                                            p = line_end + 1;
                                            break;
                                        }
                                        out_buf.clear();
                                        *any_printed = true;
                                    }
                                }
                                p = line_end + 1;
                            }
                            if !matches!(stop, Some(Err(()))) && !out_buf.is_empty() {
                                if out.write_all(&out_buf).is_err() {
                                    stop = Some(Err(()));
                                } else {
                                    *any_printed = true;
                                }
                                out_buf.clear();
                            }
                            pos += if stop.is_some() { p } else { last_nl + 1 };
                            if stop.is_none() && pos < avail.len() {
                                carry_ascii = chunk_ascii;
                                carry.extend_from_slice(&avail[pos..]);
                                pos = avail.len();
                            }
                            rd.consume(pos);
                            if let Some(res) = stop {
                                match res {
                                    Ok(true) => return Ok(true),
                                    Ok(false) => break,
                                    Err(()) => return Err(()),
                                }
                            }
                            continue;
                        }
                    }
                }
            }

            while stop.is_none() && pos < avail.len() {
                if let Some(rel) = memchr::memchr(delim, &avail[pos..]) {
                    let end = pos + rel;
                    if fast_plain && carry.is_empty() {
                        let raw = &avail[pos..end];
                        let line = if cfg!(windows) && !o.binary_raw { raw.strip_suffix(b"\r").unwrap_or(raw) } else { raw };
                        if re.is_match_ascii(line, chunk_ascii) != o.invert {
                            state.count += 1;
                            if out.write_all(&avail[pos..=end]).is_err() {
                                stop = Some(Err(()));
                                break;
                            }
                            *any_printed = true;
                        }
                        pos = end + 1;
                        continue;
                    }
                    let act = if carry.is_empty() {
                        state.feed_line(&avail[pos..end], rel + 1, chunk_ascii, re, name, show_name, o, any_printed, out, err_out)
                    } else {
                        carry.extend_from_slice(&avail[pos..end]);
                        let nread = carry.len() + 1;
                        let asc = carry_ascii && chunk_ascii;
                        let act = state.feed_line(&carry, nread, asc, re, name, show_name, o, any_printed, out, err_out);
                        carry.clear();
                        carry_ascii = true;
                        act
                    };
                    pos = end + 1;
                    match act {
                        Ok(LineAct::Continue) => {}
                        Ok(LineAct::Break) => {
                            stop = Some(Ok(false));
                            break;
                        }
                        Ok(LineAct::Return(v)) => {
                            stop = Some(Ok(v));
                            break;
                        }
                        Err(()) => {
                            stop = Some(Err(()));
                            break;
                        }
                    }
                } else {
                    if carry.is_empty() {
                        carry_ascii = chunk_ascii;
                    } else {
                        carry_ascii &= chunk_ascii;
                    }
                    carry.extend_from_slice(&avail[pos..]);
                    pos = avail.len();
                }
            }
            rd.consume(pos);
            if let Some(res) = stop {
                match res {
                    Ok(true) => return Ok(true),
                    Ok(false) => break,
                    Err(()) => return Err(()),
                }
            }
        }
    }
    if !skip_scan && !carry.is_empty() {
        let nread = carry.len();
        match state.feed_line(&carry, nread, carry_ascii, re, name, show_name, o, any_printed, out, err_out) {
            Ok(LineAct::Return(v)) => return Ok(v),
            Err(()) => return Err(()),
            _ => {}
        }
    }
    if stdin {
        if let Some(end) = state.stop_at {
            // A regular stdin may be shared with the next command. Rewind both
            // buffered read-ahead and -A context; a pipe is not seekable.
            rd.rewind_unread(state.offset - end);
        }
    }
    let count = state.count;
    let r: std::io::Result<()> = (|| {
        if !o.quiet {
            if o.list || o.list_non {
                if o.list == (count > 0) {
                    write!(out, "{}{}", name, if o.null { "\0" } else { "\n" })?;
                }
            } else if o.count {
                if show_name { write!(out, "{}{}", name, sep)?; }
                writeln!(out, "{}", count)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        if is_broken(&e) {
            return Err(());
        }
    }
    Ok(count > 0)
}

#[allow(clippy::too_many_arguments)]
fn print_line(
    out: &mut dyn Write,
    name: &str,
    show_name: bool,
    o: &Opts,
    ln: usize,
    off: u64,
    line: &[u8],
    sepc: char,
    color_re: Option<&GrepRegex>,
) -> std::io::Result<()> {
    if show_name {
        write!(out, "{}{}", name, if o.null { '\0' } else { sepc })?;
    }
    if o.number { write!(out, "{}{}", ln, sepc)?; }
    if o.byte_offset { write!(out, "{}{}", off, sepc)?; }
    if o.initial_tab && (show_name || o.number || o.byte_offset) {
        out.write_all(b"\t")?;
    }
    if let Some(re) = color_re {
        let mut last = 0usize;
        let body = if cfg!(windows) && !o.binary_raw && !o.zero { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
        for (ms, me) in re.find_spans(body) {
            if ms == me {
                continue;
            }
            out.write_all(&line[last..ms])?;
            out.write_all(b"\x1b[01;31m\x1b[K")?;
            out.write_all(&line[ms..me])?;
            out.write_all(b"\x1b[m\x1b[K")?;
            last = me;
        }
        out.write_all(&line[last..])?;
    } else if o.only && o.color {
        out.write_all(b"\x1b[01;31m\x1b[K")?;
        out.write_all(line)?;
        out.write_all(b"\x1b[m\x1b[K")?;
    } else {
        out.write_all(line)?;
    }
    out.write_all(if o.zero { b"\0" } else { b"\n" })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conv() {
        assert_eq!(bre_to_ere(r"a\(b\)\{2\}"), "a(b){2}");
        assert_eq!(bre_to_ere("a+b?"), r"a\+b\?");
        assert_eq!(bre_to_ere("^*x"), r"^\*x");
        assert!(Regex::new(&ere_to_rust("[[:digit:]]+")).unwrap().is_match(b"a12"));
        assert!(Regex::new(&ere_to_rust(r"\<foo\>")).unwrap().is_match(b"a foo b"));
        assert!(Regex::new(&ere_to_rust("a{")).is_ok());
        assert!(Regex::new(&ere_to_rust(r"[\]")).is_ok());
    }
}
