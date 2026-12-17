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

/// Resolve a path operand against the shell's current directory.
fn rp(s: &str) -> std::path::PathBuf {
    CWD.with(|c| crate::path::resolve(&c.borrow(), s))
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
                if j < c.len() && (c[j] == '^' || c[j] == '!') {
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
                // valid interval?
                let mut j = i + 1;
                while j < c.len() && (c[j].is_ascii_digit() || c[j] == ',') {
                    j += 1;
                }
                if j < c.len() && c[j] == '}' && j > i + 1 && c[i + 1].is_ascii_digit() && !o.is_empty() {
                    o.extend(c[i..=j].iter());
                    i = j + 1;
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
                if j < c.len() && (c[j] == '^' || c[j] == '!') {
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

struct GrepRegex {
    utf8: Regex,
    src: String,
    bytes_only: bool,
    word: bool,
    bytes: std::sync::OnceLock<Option<Regex>>,
    utf8_ml: Option<Regex>,
    lit: Option<memchr::memmem::Finder<'static>>,
    exact_lit: bool,
    whole_buf_ok: bool,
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
    fn new(
        src: String,
        bytes_only: bool,
        word: bool,
        lit: Option<memchr::memmem::Finder<'static>>,
        exact_lit: bool,
        allow_whole: bool,
    ) -> Result<Self, regex::Error> {
        let utf8 = regex::bytes::RegexBuilder::new(&src)
            .multi_line(false)
            .unicode(!bytes_only)
            .build()?;
        let can_ml = !src.is_empty()
            && !utf8.is_match(b"")
            && !src.as_bytes().contains(&b'\r')
            && !src.as_bytes().windows(2).any(|w| {
                matches!(
                    w,
                    b"[^" | b"(?" | b"[:" | b"\\s" | b"\\n" | b"\\W" | b"\\D"
                        | b"\\A" | b"\\z" | b"\\x" | b"\\u" | b"\\p" | b"\\P"
                )
            });
        let whole_buf_ok = allow_whole && (lit.is_some() || can_ml);
        let utf8_ml = if whole_buf_ok && lit.is_none() && (src.contains('^') || src.contains('$')) {
            regex::bytes::RegexBuilder::new(&src)
                .multi_line(true)
                .unicode(!bytes_only)
                .build()
                .ok()
        } else {
            None
        };
        Ok(Self { utf8, src, bytes_only, word, bytes: std::sync::OnceLock::new(), utf8_ml, lit, exact_lit, whole_buf_ok })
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
        let re = self.pick(line);
        let mut pos = 0usize;
        while pos <= line.len() {
            let Some(m) = re.find_at(line, pos) else { return false };
            let (s, e) = (m.start(), m.end());
            if !is_word_before(line, s) && !is_word_after(line, e) {
                return true;
            }
            pos = next_char_pos(line, s);
        }
        false
    }
    fn find_spans(&self, line: &[u8]) -> Vec<(usize, usize)> {
        let re = self.pick(line);
        if !self.word {
            return re.find_iter(line).map(|m| (m.start(), m.end())).collect();
        }
        let mut spans = Vec::new();
        let mut pos = 0usize;
        while pos <= line.len() {
            let Some(m) = re.find_at(line, pos) else { break };
            let (s, e) = (m.start(), m.end());
            if !is_word_before(line, s) && !is_word_after(line, e) {
                spans.push((s, e));
                pos = if e > s { e } else { next_char_pos(line, s) };
            } else {
                pos = next_char_pos(line, s);
            }
        }
        spans
    }
    #[inline]
    fn is_match_ascii(&self, line: &[u8], ascii_hint: bool) -> bool {
        if self.word {
            return self.has_word_match(line);
        }
        if let Some(ref f) = self.lit {
            return if self.exact_lit { line == f.needle() } else { f.find(line).is_some() };
        }
        if self.bytes_only || ascii_hint {
            self.utf8.is_match(line)
        } else {
            self.pick(line).is_match(line)
        }
    }
    #[inline]
    fn find_whole(&self, buf: &[u8], pos: usize, strip_cr: bool) -> Option<(usize, usize)> {
        if let Some(ref f) = self.lit {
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
    only: bool,
    word: bool,
    line: bool,
    with_name: Option<bool>,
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
    let st = run_inner(args, io);
    ERR.with(|e| *e.borrow_mut() = None);
    st
}

fn run_inner(args: Vec<String>, io: &crate::shell::Io) -> i32 {
    let mut o = Opts { mode: 'G', group_sep: Some("--".to_string()), ..Default::default() };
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
                "binary-files" | "include" | "exclude" | "exclude-dir" => {
                    let Some(v) = attached.map(str::to_owned).or_else(|| args.next()) else {
                        eprintln!("grep: option requires an argument -- '{}'", key);
                        return 2;
                    };
                    match key {
                        "include" => o.include.push(v),
                        "exclude" => o.exclude.push(v),
                        "exclude-dir" => o.exclude_dir.push(v),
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
                'r' | 'R' => o.recursive = true,
                'o' => o.only = true,
                'w' => o.word = true,
                'x' => o.line = true,
                'H' | 'h' => o.with_name = Some(c == 'H'),
                'E' | 'F' | 'G' | 'P' => o.mode = c,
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
                            match std::fs::read_to_string(rp(&v)) {
                                Ok(t) => {
                                    if !t.is_empty() {
                                        let trimmed = t.strip_suffix('\n').unwrap_or(&t);
                                        for line in trimmed.split('\n') {
                                            let p = if cfg!(windows) && !o.binary_raw {
                                                line.strip_suffix('\r').unwrap_or(line)
                                            } else {
                                                line
                                            };
                                            patterns.push(p.to_owned());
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
            eprintln!("Usage: grep [OPTION]... PATTERNS [FILE]...");
            return 2;
        }
        patterns.push(files.remove(0));
    }
    if o.max == Some(0) { return 1; }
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
    let mut src = String::new();
    if o.zero { src.push_str("(?s)"); }
    if o.icase { src.push_str("(?i)"); }
    if o.line { src.push_str("^(?:"); }
    let multi = patterns.len() > 1 || patterns.first().is_some_and(|p| p.contains('\n'));
    let mut first = true;
    for p in patterns.iter().flat_map(|p| p.split('\n')) {
        if !first { src.push('|'); }
        first = false;
        if multi { src.push_str("(?:"); }
        match o.mode {
            'F' => src.push_str(&regex::escape(p)),
            'E' => src.push_str(&ere_to_rust(p)),
            'P' => src.push_str(p),
            _ => src.push_str(&ere_to_rust(&bre_to_ere(p))),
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
    let (lit, exact_lit) = if !multi && !o.icase && !o.word {
        if let Some(p) = patterns.first() {
            if !o.line && !p.is_empty() && !p.contains('\r') && (o.mode == 'F' || is_plain_lit(p)) {
                (Some(memchr::memmem::Finder::new(p.as_bytes()).into_owned()), false)
            } else if o.line && !p.is_empty() && !p.contains('\r') && (o.mode == 'F' || is_plain_lit(p)) {
                (Some(memchr::memmem::Finder::new(p.as_bytes()).into_owned()), true)
            } else if !o.line && o.mode != 'F' {
                if let Some(inner) = p.strip_prefix('^').and_then(|s| s.strip_suffix('$')) {
                    if is_plain_lit(inner) {
                        (Some(memchr::memmem::Finder::new(inner.as_bytes()).into_owned()), true)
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
    let allow_whole = !o.zero && !o.invert && (!o.line || exact_lit) && !o.word && !o.icase && !o.initial_tab && !first;
    let re = match GrepRegex::new(src, bytes_only, o.word, lit, exact_lit, allow_whole) {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            let short = msg.lines().last().unwrap_or("invalid regular expression").trim().to_string();
            eprintln!("grep: {}", short.trim_start_matches("error: "));
            return 2;
        }
    };
    let implicit_dot = files.is_empty() && o.recursive;
    if files.is_empty() {
        files.push(if o.recursive { ".".into() } else { "-".into() });
    }
    let single_regular_file = files.len() == 1 && !implicit_dot && files[0] != "-" && !rp(&files[0]).is_dir();
    let multi = files.len() > 1 || (o.recursive && !single_regular_file);
    let show_name = o.with_name.unwrap_or(multi);
    let out_fd = match io.fds[1].clone() {
        Some(f) => f,
        None => return 2,
    };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, &*out_fd);
    let mut any = false;
    let mut any_printed = false;
    let mut err = false;
    let mut targets: Vec<String> = vec![];
    if o.recursive {
        for f in files {
            if f != "-" && rp(&f).is_dir() {
                walk(&f, implicit_dot, &o, &mut targets);
            } else {
                targets.push(f);
            }
        }
    } else {
        targets = files;
    }

    // Parallel scan for large multi-file searches (e.g. `grep -rn`): splits targets into
    // contiguous chunks so stdout and stderr are flushed in exact deterministic order.
    let nt = if targets.len() >= 16 && !o.quiet && !o.has_context && !targets.iter().any(|f| f == "-") {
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
                    for f in slice {
                        let p = crate::path::resolve(cwd, f);
                        let mut file = match open_grep_file(&p) {
                            Ok(fh) => fh,
                            Err(msg) => {
                                if !o.nomsg { let _ = writeln!(loc_err, "grep: {}: {}", f, msg); }
                                loc_err_flag = true;
                                continue;
                            }
                        };
                        let m = scan_regular_file(
                            re, &mut file, &p, f, show_name, o, &mut loc_printed,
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
        for f in targets {
            // r4: stream the input line by line instead of reading it all first, so
            // `producer | grep -q x` / `grep -m1` stop (and close the pipe) at the first match.
            let stdin = f == "-";
            let res = if stdin {
                let Some(fd) = io.fds[0].as_deref() else { continue };
                let mut inp = Input::Buf(std::io::BufReader::with_capacity(256 * 1024, fd));
                grep_stream(&re, &mut inp, "(standard input)", true, show_name, &o, &mut any_printed, &mut out, &mut err_sink)
            } else {
                let p = rp(&f);
                let mut file = match open_grep_file(&p) {
                    Ok(fh) => fh,
                    Err(msg) => {
                        if !o.nomsg { eprintln!("grep: {}: {}", f, msg); }
                        err = true;
                        continue;
                    }
                };
                scan_regular_file(&re, &mut file, &p, &f, show_name, &o, &mut any_printed, &mut out, &mut err_sink, &mut small_buf)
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

fn walk(dir: &str, strip_dot: bool, o: &Opts, out: &mut Vec<String>) {
    let p = rp(dir);
    let mut entries: Vec<_> = match std::fs::read_dir(&p) {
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
        let name = e.file_name().to_string_lossy().to_string();
        let full = if strip_dot && dir == "." {
            name.clone()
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
            if o.exclude_dir.iter().any(|g| crate::pattern::compile_str(g).matches(&name)) {
                continue;
            }
            walk(&full, false, o, out);
        } else if ft.is_file() {
            if !o.include.is_empty() && !o.include.iter().any(|g| crate::pattern::compile_str(g).matches(&name)) {
                continue;
            }
            if o.exclude.iter().any(|g| crate::pattern::compile_str(g).matches(&name)) {
                continue;
            }
            out.push(full);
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
                    let chunk_ascii = re.lit.is_some() || re.bytes_only || avail_s.is_ascii();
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
                        if let Some(ref f) = re.lit.as_ref().filter(|_| !re.exact_lit) {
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
                        } else if re.lit.is_some() || (chunk_ascii && (!strip_cr || memchr::memchr(b'\r', complete).is_none())) {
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
    name: &str,
    show_name: bool,
    o: &Opts,
    any_printed: &mut bool,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    small_buf: &mut Vec<u8>,
) -> Result<bool, ()> {
    let meta_len = file.metadata().ok().filter(|m| m.is_file()).map(|m| m.len());
    if let Some(len) = meta_len {
        if !o.quiet && o.max.is_none() && len <= 64 * 1024 {
            small_buf.clear();
            small_buf.reserve(len as usize + 1);
            if file.read_to_end(small_buf).is_ok() {
                let mut inp = Input::Slice(std::io::Cursor::new(&small_buf[..]));
                return grep_stream(re, &mut inp, name, false, show_name, o, any_printed, out, err_out);
            }
        }
        if len >= 4 * 1024 * 1024
            && o.count
            && !o.quiet
            && !o.list
            && !o.list_non
            && o.max.is_none()
            && re.whole_buf_ok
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
                self.before[self.before_head] = (cur, line_offset, raw.to_vec());
                self.before_head = (self.before_head + 1) % o.before;
            }
        }
        Ok(if self.stop_at.is_some() && self.pending_after == 0 { LineAct::Break } else { LineAct::Continue })
    }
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
    let skip_scan = binary && o.bin_mode == BinMode::WithoutMatch;
    let fast_plain = !binary && !o.zero && !o.color && !o.only && !show_name && !o.number
        && !o.byte_offset && !o.has_context && !o.count && !o.list && !o.list_non
        && !o.quiet && o.max.is_none();
    let whole_buf_mode = !binary && re.whole_buf_ok && !o.has_context && !o.only && !o.color
        && !o.byte_offset && o.max.is_none() && !o.list_non;
    let whole_file = rd.is_whole();
    let mut carry: Vec<u8> = Vec::new();
    let mut carry_ascii = true;
    if !skip_scan {
        loop {
            let avail = match rd.fill_buf() {
                Ok([]) => break,
                Ok(b) => b,
                Err(_) => break,
            };
            // Check ASCII once per buffer (skipped altogether for literal or byte-only patterns).
            let chunk_ascii = re.lit.is_some() || re.bytes_only || avail.is_ascii();
            let mut pos = 0usize;
            let mut stop: Option<Result<bool, ()>> = None;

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
                    if re.lit.is_some() || (chunk_ascii && (!strip_cr || memchr::memchr(b'\r', slice).is_none())) {
                        if whole_file && pos == 0 && re.find_whole(slice, 0, strip_cr).is_none() {
                            let n = avail.len();
                            rd.consume(n);
                            break;
                        }
                        if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                            let complete = &slice[..=last_nl];
                            let mut p = 0usize;
                            while p < complete.len() {
                                let Some((m_start, m_end)) = re.find_whole(complete, p, strip_cr) else {
                                    if o.number && (!whole_file || pos + last_nl + 1 < avail.len()) {
                                        state.ln += memchr::memchr_iter(b'\n', &complete[p..]).count();
                                    }
                                    p = complete.len();
                                    break;
                                };
                                let line_end = m_end + memchr::memchr(b'\n', &complete[m_end..]).unwrap_or(complete.len() - 1 - m_end);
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
                                    let wr = (|| -> std::io::Result<()> {
                                        if show_name { write!(out, "{}{}", name, sep)?; }
                                        if o.number { write!(out, "{}:", state.ln)?; }
                                        out.write_all(&complete[line_start..=line_end])
                                    })();
                                    if wr.is_err() {
                                        stop = Some(Err(()));
                                        p = line_end + 1;
                                        break;
                                    }
                                    *any_printed = true;
                                }
                                p = line_end + 1;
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
