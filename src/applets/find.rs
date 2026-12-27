//! A self-written subset of GNU `find`. Paths are always printed with `/` separators.
use crate::pattern;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone)]
enum Cmp {
    Lt(f64),
    Gt(f64),
    Eq(f64),
}

impl Cmp {
    fn parse(s: &str) -> Option<Cmp> {
        if let Some(r) = s.strip_prefix('+') {
            r.parse().ok().map(Cmp::Gt)
        } else if let Some(r) = s.strip_prefix('-') {
            r.parse().ok().map(Cmp::Lt)
        } else {
            s.parse().ok().map(Cmp::Eq)
        }
    }
    fn test(&self, v: f64) -> bool {
        match self {
            Cmp::Lt(n) => v < *n,
            Cmp::Gt(n) => v > *n,
            Cmp::Eq(n) => v == *n,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermMatch {
    Exact, // mode == target
    All,   // (mode & target) == target   (-MODE)
    Any,   // target == 0 || (mode & target) != 0  (/MODE, legacy +MODE)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum E {
    Comma(Box<E>, Box<E>),
    And(Box<E>, Box<E>),
    Or(Box<E>, Box<E>),
    Not(Box<E>),
    True,
    False,
    Name(pattern::Pattern, bool),
    Path(pattern::Pattern, bool),
    Regex(regex::bytes::Regex),
    Type(Vec<char>),
    XType(Vec<char>),
    Size(Cmp, u64),
    Time(Cmp, u64 /*unit secs*/, char /* m a c */),
    Newer(char /* m a c B */, (i64, u32) /* (secs, nanos) */),
    Perm(PermMatch, u32 /* file target */, u32 /* dir target */),
    Readable,
    Writable,
    Executable,
    Empty,
    Print(bool /*0*/),
    Printf(String),
    Delete,
    Exec { cmd: Vec<String>, plus: bool, confirm: bool, in_dir: bool },
    Prune,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowMode {
    Never,      // -P (default)
    CommandLine, // -H
    Always,     // -L / -follow
}

#[cfg(unix)]
type FsDev = u64;
#[cfg(not(unix))]
type FsDev = Option<std::ffi::OsString>;

fn fs_dev_of(native: &str, meta: &std::fs::Metadata) -> FsDev {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = native;
        meta.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        let canon = std::fs::canonicalize(native).unwrap_or_else(|_| PathBuf::from(native));
        canon.components().next().map(|c| c.as_os_str().to_os_string())
    }
}

fn allocated_kib(native: &str, m: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = native;
        (m.blocks() + 1) / 2
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
        };
        if !m.file_type().is_symlink() && !m.is_dir() {
            if let Ok(f) = std::fs::File::open(native) {
                let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
                let ok = unsafe {
                    GetFileInformationByHandleEx(
                        f.as_raw_handle() as _,
                        FileStandardInfo,
                        (&mut info as *mut FILE_STANDARD_INFO).cast(),
                        std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
                    )
                };
                if ok != 0 {
                    let alloc = info.AllocationSize.max(0) as u64;
                    return alloc.div_ceil(1024);
                }
            }
        }
        let sz = m.len();
        sz.div_ceil(1024)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = native;
        let sz = m.len();
        sz.div_ceil(1024)
    }
}

struct Ctx<'a> {
    out: std::io::BufWriter<&'a std::fs::File>,
    io: &'a crate::shell::Io,
    status: i32,
    quit: bool,
    plus_batches: Vec<(Vec<String>, Vec<String>, Option<PathBuf> /* in_dir */)>,
    now: SystemTime,
    follow: FollowMode,
    xdev: bool,
    root_dev: Option<FsDev>,
    ancestors: Vec<PathBuf>,
    tz: Option<String>,
    #[cfg(windows)]
    want_win_meta: bool,
}

struct EntryMeta {
    ft: Option<std::fs::FileType>,
    meta: Option<std::io::Result<std::fs::Metadata>>,
}

impl EntryMeta {
    fn from_meta(m: std::fs::Metadata) -> Self {
        let ft = Some(m.file_type());
        Self { ft, meta: Some(Ok(m)) }
    }
    fn file_type(&mut self, native: &str, depth: usize, ctx: &Ctx<'_>) -> Option<std::fs::FileType> {
        if let Some(ft) = self.ft {
            if !ctx.follow_at(depth) || !ft.is_symlink() {
                return Some(ft);
            }
        }
        self.meta(native, depth, ctx).ok().map(|m| m.file_type())
    }
    fn meta(&mut self, native: &str, depth: usize, ctx: &Ctx<'_>) -> Result<&std::fs::Metadata, &std::io::Error> {
        if self.meta.is_none() {
            self.meta = Some(ctx.meta(native, depth));
        }
        self.meta.as_ref().unwrap().as_ref()
    }
    fn is_dir(&mut self, native: &str, depth: usize, ctx: &Ctx<'_>) -> bool {
        self.file_type(native, depth, ctx).is_some_and(|ft| ft.is_dir())
    }
}

#[cfg(windows)]
fn printf_needs_meta(fmt: &str) -> bool {
    let b = fmt.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'%' && i + 1 < b.len() {
            if matches!(b[i + 1], b's' | b'k' | b'T' | b't') {
                return true;
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

#[cfg(windows)]
fn expr_needs_meta(e: &E) -> bool {
    match e {
        E::Comma(a, b) | E::And(a, b) | E::Or(a, b) => expr_needs_meta(a) || expr_needs_meta(b),
        E::Not(a) => expr_needs_meta(a),
        E::Size(..) | E::Time(..) | E::Newer(..) | E::Perm(..) | E::Readable | E::Writable | E::Executable | E::Empty => true,
        E::Printf(fmt) => printf_needs_meta(fmt),
        _ => false,
    }
}

impl Ctx<'_> {
    fn errf(&self, args: std::fmt::Arguments<'_>) {
        self.io.errf(args);
    }
    fn follow_at(&self, depth: usize) -> bool {
        match self.follow {
            FollowMode::Always => true,
            FollowMode::CommandLine => depth == 0,
            FollowMode::Never => false,
        }
    }
    fn meta(&self, native: &str, depth: usize) -> std::io::Result<std::fs::Metadata> {
        if self.follow_at(depth) {
            std::fs::metadata(native).or_else(|_| std::fs::symlink_metadata(native))
        } else {
            std::fs::symlink_metadata(native)
        }
    }
    fn confirm(&mut self, prompt: std::fmt::Arguments<'_>) -> bool {
        let _ = self.out.flush();
        crate::shell::flush_out();
        self.io.errf(prompt);
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        if let Some(mut f) = self.io.fds[0].as_deref() {
            loop {
                match f.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                }
            }
        }
        matches!(line.first(), Some(b'y' | b'Y'))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegexType {
    Emacs,
    Bre,
    Ere,
}

fn emacs_to_ere(pat: &str) -> String {
    let bs = pat.as_bytes();
    let mut out = Vec::with_capacity(bs.len() + 8);
    let mut i = 0;
    let mut in_bracket = false;
    let mut bracket_start = 0;
    while i < bs.len() {
        let c = bs[i];
        if in_bracket {
            if c == b'[' && bs.get(i + 1) == Some(&b':') {
                out.extend_from_slice(b"[:");
                i += 2;
                while i + 1 < bs.len() && !(bs[i] == b':' && bs[i + 1] == b']') {
                    out.push(bs[i]);
                    i += 1;
                }
                if i + 1 < bs.len() {
                    out.extend_from_slice(b":]");
                    i += 2;
                }
                continue;
            }
            out.push(c);
            if c == b']' && i > bracket_start && !(i == bracket_start + 1 && bs[bracket_start] == b'^') {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        if c == b'[' {
            in_bracket = true;
            bracket_start = i + 1;
            out.push(b'[');
            i += 1;
        } else if c == b'\\' && i + 1 < bs.len() {
            let nx = bs[i + 1];
            if !matches!(nx, b'|' | b'(' | b')') {
                out.push(b'\\');
            }
            out.push(nx);
            i += 2;
        } else {
            if matches!(c, b'|' | b'(' | b')' | b'{' | b'}') {
                out.push(b'\\');
            }
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| pat.to_string())
}

fn parse_find_types(v: &str, opt: &str) -> Result<Vec<char>, String> {
    if v.is_empty() {
        return Err(format!("missing argument to {}", opt));
    }
    let mut out = Vec::new();
    for part in v.split(',') {
        let mut cs = part.chars();
        let Some(ch) = cs.next() else {
            return Err(format!("invalid argument to {}", opt));
        };
        if cs.next().is_some() || !matches!(ch, 'b' | 'c' | 'd' | 'p' | 'f' | 'l' | 's' | 'D') {
            return Err(format!("invalid argument `{}' to {}", v, opt));
        }
        out.push(ch);
    }
    Ok(out)
}

fn parse_size_cmp(v: &str) -> Result<(Cmp, u64), String> {
    let (num, unit) = match v.as_bytes().last().copied() {
        Some(c) if c.is_ascii_alphabetic() => (&v[..v.len() - 1], c),
        _ => (v, b'b'),
    };
    let u = match unit {
        b'b' => 512,
        b'c' => 1,
        b'w' => 2,
        b'k' => 1024,
        b'M' => 1024 * 1024,
        b'G' => 1024 * 1024 * 1024,
        _ => return Err(format!("invalid -size type `{}'", unit as char)),
    };
    let (kind, digits) = if let Some(r) = num.strip_prefix('+') {
        (1u8, r)
    } else if let Some(r) = num.strip_prefix('-') {
        (2u8, r)
    } else {
        (0u8, num)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid argument `{}' to -size", v));
    }
    let n = digits.parse::<u64>().map_err(|_| format!("Invalid argument `{}' to -size", v))? as f64;
    Ok((match kind { 1 => Cmp::Gt(n), 2 => Cmp::Lt(n), _ => Cmp::Eq(n) }, u))
}

fn ctime_of(m: &std::fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = m.ctime();
        let nsec = m.ctime_nsec().clamp(0, 999_999_999) as u32;
        if secs >= 0 {
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(secs as u64, nsec))
        } else {
            let abs = secs.unsigned_abs();
            if nsec == 0 {
                SystemTime::UNIX_EPOCH.checked_sub(std::time::Duration::new(abs, 0))
            } else {
                SystemTime::UNIX_EPOCH.checked_sub(std::time::Duration::new(abs - 1, 1_000_000_000 - nsec))
            }
        }
    }
    #[cfg(not(unix))]
    {
        m.modified().ok()
    }
}

fn systime_to_epoch(t: SystemTime) -> (i64, u32) {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let ns = d.subsec_nanos();
            if ns == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - ns)
            }
        }
    }
}

fn meta_time_epoch(m: &std::fs::Metadata, kind: char) -> Option<(i64, u32)> {
    match kind {
        'a' => m.accessed().ok().map(systime_to_epoch),
        'c' => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let secs = m.ctime();
                let nsec = m.ctime_nsec().clamp(0, 999_999_999) as u32;
                Some((secs, nsec))
            }
            #[cfg(not(unix))]
            {
                m.modified().ok().map(systime_to_epoch)
            }
        }
        'B' => m.created().ok().map(systime_to_epoch),
        _ => m.modified().ok().map(systime_to_epoch),
    }
}

fn parse_perm_spec_bits(spec: &str) -> Result<(u32, u32), String> {
    if spec.is_empty() {
        return Err("invalid mode".into());
    }
    if spec.bytes().all(|b| b.is_ascii_digit()) {
        if !spec.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err("invalid mode".into());
        }
        let val = u32::from_str_radix(spec, 8)
            .ok()
            .filter(|&m| m <= 0o7777)
            .ok_or_else(|| "invalid mode".to_string())?;
        return Ok((val, val));
    }
    let fm = crate::builtins::apply_symbolic_mode(0, spec, 0, false)?;
    let dm = crate::builtins::apply_symbolic_mode(0, spec, 0, true)?;
    Ok((fm & 0o7777, dm & 0o7777))
}

fn parse_perm_arg(v: &str) -> Result<(PermMatch, u32, u32), String> {
    let err = || format!("invalid mode `{}'", v);
    if let Some(rest) = v.strip_prefix('-') {
        let (fm, dm) = parse_perm_spec_bits(rest).map_err(|_| err())?;
        Ok((PermMatch::All, fm, dm))
    } else if let Some(rest) = v.strip_prefix('/') {
        let (fm, dm) = parse_perm_spec_bits(rest).map_err(|_| err())?;
        Ok((PermMatch::Any, fm, dm))
    } else if let Some(rest) = v.strip_prefix('+') {
        if let Ok((fm, dm)) = parse_perm_spec_bits(rest) {
            Ok((PermMatch::Any, fm, dm))
        } else {
            let (fm, dm) = parse_perm_spec_bits(v).map_err(|_| err())?;
            Ok((PermMatch::Exact, fm, dm))
        }
    } else {
        let (fm, dm) = parse_perm_spec_bits(v).map_err(|_| err())?;
        Ok((PermMatch::Exact, fm, dm))
    }
}

#[cfg(unix)]
fn unix_access(native: &str, mode: libc::c_int) -> bool {
    let Ok(cpath) = std::ffi::CString::new(native.as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), mode) == 0 }
}

#[cfg(not(unix))]
fn win_is_exec_file(native: &str, m: &std::fs::Metadata) -> bool {
    if m.is_dir() {
        return true;
    }
    if let Some(ext) = Path::new(native).extension().and_then(|e| e.to_str()) {
        if matches!(
            ext.to_ascii_lowercase().as_str(),
            "exe" | "cmd" | "bat" | "com" | "ps1" | "sh"
        ) {
            return true;
        }
    }
    if m.is_file() && m.len() >= 2 {
        if let Ok(mut f) = std::fs::File::open(native) {
            let mut hdr = [0u8; 2];
            if f.read_exact(&mut hdr).is_ok() && hdr == *b"#!" {
                return true;
            }
        }
    }
    false
}

#[cfg(not(unix))]
fn win_synth_mode(native: &str, m: &std::fs::Metadata) -> u32 {
    let ro = m.permissions().readonly();
    if m.is_dir() {
        if ro { 0o555 } else { 0o755 }
    } else {
        let mut mode = 0o444;
        if !ro {
            mode |= 0o200;
        }
        if win_is_exec_file(native, m) {
            mode |= 0o111;
        }
        mode
    }
}

#[cfg(not(unix))]
fn win_access_check<F: FnOnce(&std::fs::Metadata) -> bool>(
    native: &str,
    depth: usize,
    info: &mut EntryMeta,
    ctx: &Ctx<'_>,
    f: F,
) -> bool {
    if info.ft.is_some_and(|ft| ft.is_symlink()) {
        return std::fs::metadata(native).ok().is_some_and(|m| f(&m));
    }
    let Ok(m) = info.meta(native, depth, ctx) else {
        return false;
    };
    if m.file_type().is_symlink() {
        return std::fs::metadata(native).ok().is_some_and(|tm| f(&tm));
    }
    f(m)
}

struct Parser<'a> {
    a: &'a [String],
    i: usize,
    cwd: &'a Path,
    tz: Option<&'a str>,
    maxdepth: Option<usize>,
    mindepth: usize,
    depth_first: bool,
    has_action: bool,
    follow: FollowMode,
    xdev: bool,
    regextype: RegexType,
    c_locale: bool,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn comma(&mut self) -> Result<E, String> {
        let mut l = self.or()?;
        while self.i < self.a.len() && self.a[self.i] == "," {
            self.i += 1;
            let r = self.or()?;
            l = E::Comma(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn or(&mut self) -> Result<E, String> {
        let mut l = self.and()?;
        while self.i < self.a.len() && (self.a[self.i] == "-o" || self.a[self.i] == "-or") {
            self.i += 1;
            let r = self.and()?;
            l = E::Or(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<E, String> {
        let mut l = self.not()?;
        loop {
            if self.i >= self.a.len() || self.a[self.i] == "-o" || self.a[self.i] == "-or" || self.a[self.i] == "," || self.a[self.i] == ")" {
                break;
            }
            if self.a[self.i] == "-a" || self.a[self.i] == "-and" {
                self.i += 1;
            }
            let r = self.not()?;
            l = E::And(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn not(&mut self) -> Result<E, String> {
        if self.depth >= 128 {
            return Err("expression nested too deeply".into());
        }
        if self.i < self.a.len() && (self.a[self.i] == "!" || self.a[self.i] == "-not") {
            self.i += 1;
            self.depth += 1;
            let e = self.not();
            self.depth -= 1;
            return Ok(E::Not(Box::new(e?)));
        }
        self.prim()
    }
    fn arg(&mut self, name: &str) -> Result<String, String> {
        self.i += 1;
        self.a.get(self.i).cloned().ok_or_else(|| format!("missing argument to `{}'", name))
    }
    fn prim(&mut self) -> Result<E, String> {
        let t = match self.a.get(self.i) {
            Some(t) => t.clone(),
            None => return Err("expected an expression".into()),
        };
        let e = match t.as_str() {
            "(" => {
                if self.depth >= 128 {
                    return Err("expression nested too deeply".into());
                }
                self.i += 1;
                self.depth += 1;
                let e = self.comma();
                self.depth -= 1;
                let e = e?;
                if self.a.get(self.i).map(|s| s.as_str()) != Some(")") {
                    return Err("invalid expression; you have too many '('".into());
                }
                e
            }
            "-name" | "-iname" => {
                let v = self.arg(&t)?;
                let mut p = pattern::compile_str(&v);
                p.nocase = t == "-iname";
                p.c_locale = self.c_locale;
                E::Name(p, false)
            }
            "-path" | "-ipath" | "-wholename" | "-iwholename" => {
                let v = self.arg(&t)?;
                let mut p = pattern::compile_str(&v);
                p.nocase = t.starts_with("-i");
                p.c_locale = self.c_locale;
                E::Path(p, false)
            }
            "-regextype" => {
                let v = self.arg(&t)?;
                self.regextype = match v.as_str() {
                    "emacs" | "findutils-default" => RegexType::Emacs,
                    "posix-basic" | "sed" | "ed" => RegexType::Bre,
                    "posix-extended" | "posix-egrep" | "egrep" | "posix-awk" | "gnu-awk" | "awk" => RegexType::Ere,
                    _ => return Err(format!("Unknown regular expression type {}; valid types are 'emacs', 'posix-basic', 'posix-extended'.", v)),
                };
                E::True
            }
            "-regex" | "-iregex" => {
                let v = self.arg(&t)?;
                let ere = match self.regextype {
                    RegexType::Emacs => emacs_to_ere(&v),
                    RegexType::Bre => crate::applets::grep::bre_to_ere(&v),
                    RegexType::Ere => v,
                };
                let body = crate::applets::grep::ere_to_rust(&ere);
                let flags = match (t == "-iregex", self.c_locale) {
                    (true, true) => "(?i-u)",
                    (true, false) => "(?i)",
                    (false, true) => "(?-u)",
                    (false, false) => "",
                };
                let src = format!("{}^(?:{})$", flags, body);
                E::Regex(regex::bytes::Regex::new(&src).map_err(|e| e.to_string())?)
            }
            "-type" => {
                let v = self.arg(&t)?;
                E::Type(parse_find_types(&v, "-type")?)
            }
            "-xtype" => {
                let v = self.arg(&t)?;
                E::XType(parse_find_types(&v, "-xtype")?)
            }
            "-size" => {
                let v = self.arg(&t)?;
                let (cmp, u) = parse_size_cmp(&v)?;
                E::Size(cmp, u)
            }
            "-mtime" | "-atime" | "-ctime" | "-mmin" | "-amin" | "-cmin" => {
                let v = self.arg(&t)?;
                let unit = if t.ends_with("min") { 60 } else { 86400 };
                E::Time(Cmp::parse(&v).ok_or_else(|| format!("invalid argument `{}' to `{}'", v, t))?, unit, t.chars().nth(1).unwrap())
            }
            "-newer" | "-anewer" | "-cnewer" => {
                let v = self.arg(&t)?;
                let x = match t.as_str() {
                    "-anewer" => 'a',
                    "-cnewer" => 'c',
                    _ => 'm',
                };
                let rp = crate::path::resolve(self.cwd, &v);
                let m = std::fs::metadata(&rp)
                    .map_err(|_| format!("‘{}’: No such file or directory", v))?;
                let ref_ts = meta_time_epoch(&m, 'm')
                    .ok_or_else(|| format!("cannot obtain timestamp of ‘{}’", v))?;
                E::Newer(x, ref_ts)
            }
            s if s.starts_with("-newer") && s.len() == 8 => {
                let bs = s.as_bytes();
                let x = bs[6] as char;
                let y = bs[7] as char;
                if !matches!(x, 'a' | 'm' | 'c' | 'B') || !matches!(y, 'a' | 'm' | 'c' | 'B' | 't') {
                    return Err(format!("unknown predicate `{}'", t));
                }
                let v = self.arg(&t)?;
                let ref_ts = if y == 't' {
                    crate::applets::sys_ops::parse_date_with_tz(&v, None, self.tz, false)
                        .map_err(|_| format!("I cannot figure out how to interpret `{}' as a date or time", v))?
                } else {
                    let rp = crate::path::resolve(self.cwd, &v);
                    let m = std::fs::metadata(&rp)
                        .map_err(|_| format!("‘{}’: No such file or directory", v))?;
                    meta_time_epoch(&m, y)
                        .ok_or_else(|| format!("cannot obtain timestamp of ‘{}’", v))?
                };
                E::Newer(x, ref_ts)
            }
            "-perm" => {
                let v = self.arg(&t)?;
                let (kind, fm, dm) = parse_perm_arg(&v)?;
                E::Perm(kind, fm, dm)
            }
            "-readable" => E::Readable,
            "-writable" => E::Writable,
            "-executable" => E::Executable,
            "-empty" => E::Empty,
            "-true" => E::True,
            "-false" => E::False,
            "-print" => {
                self.has_action = true;
                E::Print(false)
            }
            "-print0" => {
                self.has_action = true;
                E::Print(true)
            }
            "-printf" => {
                self.has_action = true;
                let fmt = self.arg(&t)?;
                validate_find_printf(&fmt)?;
                E::Printf(fmt)
            }
            "-delete" => {
                self.has_action = true;
                self.depth_first = true;
                E::Delete
            }
            "-prune" => E::Prune,
            "-quit" => E::Quit,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                self.has_action = true;
                let confirm = t == "-ok" || t == "-okdir";
                let in_dir = t == "-execdir" || t == "-okdir";
                let mut cmd = vec![];
                let mut plus = false;
                loop {
                    self.i += 1;
                    match self.a.get(self.i) {
                        None => return Err(format!("missing argument to `{}'", t)),
                        Some(s) if s == ";" => break,
                        Some(s) if !confirm && s == "+" && cmd.last().map(|x: &String| x == "{}").unwrap_or(false) => {
                            if cmd[..cmd.len() - 1].iter().any(|x| x.contains("{}")) {
                                return Err(format!("only one instance of {{}} is supported with {} ... +", t));
                            }
                            plus = true;
                            break;
                        }
                        Some(s) => cmd.push(s.clone()),
                    }
                }
                if cmd.is_empty() {
                    return Err(format!("missing argument to `{}'", t));
                }
                E::Exec { cmd, plus, confirm, in_dir }
            }
            "-maxdepth" | "-mindepth" => {
                let v = self.arg(&t)?;
                let n: usize = v.parse().map_err(|_| format!("Expected a positive decimal integer argument to {}, but got `{}'", t, v))?;
                if t == "-maxdepth" {
                    self.maxdepth = Some(n);
                } else {
                    self.mindepth = n;
                }
                E::True
            }
            "-depth" | "-d" => {
                self.depth_first = true;
                E::True
            }
            "-follow" => {
                self.follow = FollowMode::Always;
                E::True
            }
            "-xdev" | "-mount" => {
                self.xdev = true;
                E::True
            }
            "-noleaf" | "-nowarn" | "-warn" | "-ignore_readdir_race" => E::True,
            "-nouser" | "-nogroup" | "-ls" => {
                return Err(format!("unsupported predicate `{}'", t));
            }
            "-user" | "-group" | "-uid" | "-gid" | "-links" | "-inum" | "-fstype" | "-fprint" => {
                let _ = self.arg(&t)?;
                return Err(format!("unsupported predicate `{}'", t));
            }
            _ => return Err(format!("unknown predicate `{}'", t)),
        };
        self.i += 1;
        Ok(e)
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let io = crate::shell::Io::from_std();
    let cwd = std::env::current_dir().unwrap_or_default();
    let ctx = crate::applets::env_applet_ctx("find");
    run_inproc_with_ctx(args, &io, cwd, ctx.as_deref())
}

#[inline(never)]
pub fn run_inproc_with_ctx(args: Vec<String>, io: &crate::shell::Io, cwd: std::path::PathBuf, ctx: Option<&str>) -> i32 {
    let Some(out_fd) = io.fds[1].as_deref() else { return 1 };
    let (c_locale, tz) = match ctx {
        Some(s) => match s.split_once('\0') {
            Some((loc, tz_s)) => (loc == "C", if tz_s.is_empty() { None } else { Some(tz_s.to_string()) }),
            None => (s == "C", None),
        },
        None => (false, None),
    };
    run_common(args, out_fd, io, &cwd, c_locale, tz)
}

fn run_common<'a>(args: Vec<String>, out_fd: &'a std::fs::File, io: &'a crate::shell::Io, cwd: &Path, c_locale: bool, tz: Option<String>) -> i32 {
    let mut i = 0;
    let mut follow = FollowMode::Never;
    while i < args.len() {
        match args[i].as_str() {
            "-L" => follow = FollowMode::Always,
            "-H" => follow = FollowMode::CommandLine,
            "-P" => follow = FollowMode::Never,
            "--" => {
                i += 1;
                break;
            }
            _ => break,
        }
        i += 1;
    }
    let mut paths = vec![];
    while i < args.len() {
        let a = &args[i];
        if (a.starts_with('-') && a.len() > 1) || a == "(" || a == "!" {
            break;
        }
        paths.push(a.clone());
        i += 1;
    }
    if paths.is_empty() {
        paths.push(".".into());
    }
    let rest = &args[i..];
    let mut p = Parser { a: rest, i: 0, cwd, tz: tz.as_deref(), maxdepth: None, mindepth: 0, depth_first: false, has_action: false, follow, xdev: false, regextype: RegexType::Emacs, c_locale, depth: 0 };
    let mut expr = if rest.is_empty() {
        E::True
    } else {
        match p.comma() {
            Ok(e) => e,
            Err(m) => {
                io.errf(format_args!("find: {}\n", m));
                return 1;
            }
        }
    };
    if p.i < rest.len() {
        io.errf(format_args!("find: paths must precede expression: `{}'\n", rest[p.i]));
        return 1;
    }
    if !p.has_action {
        expr = E::And(Box::new(expr), Box::new(E::Print(false)));
    }
    let mut ctx = Ctx {
        out: std::io::BufWriter::with_capacity(64 * 1024, out_fd),
        io,
        status: 0,
        quit: false,
        plus_batches: vec![],
        now: SystemTime::now(),
        follow: p.follow,
        xdev: p.xdev,
        root_dev: None,
        ancestors: vec![],
        tz: tz.clone(),
        #[cfg(windows)]
        want_win_meta: expr_needs_meta(&expr),
    };
    let mut disp_buf = String::with_capacity(256);
    let mut nat_buf = String::with_capacity(256);
    for root in &paths {
        let root_disp = crate::path::decode_path(root);
        let native = crate::path::resolve(cwd, root).to_string_lossy().to_string();
        let root_meta = match ctx.meta(&native, 0) {
            Ok(m) => m,
            Err(_) => {
                ctx.errf(format_args!("find: ‘{}’: No such file or directory\n", root_disp));
                ctx.status = 1;
                continue;
            }
        };
        ctx.root_dev = if ctx.xdev { Some(fs_dev_of(&native, &root_meta)) } else { None };
        disp_buf.clear();
        disp_buf.push_str(&root_disp);
        nat_buf.clear();
        nat_buf.push_str(&native);
        let mut info = EntryMeta::from_meta(root_meta);
        visit(&root_disp, &mut disp_buf, &mut nat_buf, 0, &mut info, &expr, &p, &mut ctx);
        if ctx.quit {
            break;
        }
    }
    let _ = ctx.out.flush();
    let batches = std::mem::take(&mut ctx.plus_batches);
    for (cmd, files, dir_opt) in batches {
        if files.is_empty() {
            continue;
        }
        let mut argv = vec![];
        for c in &cmd {
            if c == "{}" {
                argv.extend(files.iter().cloned());
            } else {
                argv.push(c.clone());
            }
        }
        if run_cmd_in(&argv, dir_opt.as_deref()) != 0 {
            ctx.status = 1;
        }
    }
    ctx.status
}

struct ChildEnt {
    name: String,
    ft: Option<std::fs::FileType>,
    meta: Option<std::io::Result<std::fs::Metadata>>,
}

#[allow(clippy::too_many_arguments)]
fn visit(
    root: &str,
    disp_buf: &mut String,
    nat_buf: &mut String,
    depth: usize,
    info: &mut EntryMeta,
    e: &E,
    p: &Parser,
    ctx: &mut Ctx<'_>,
) {
    if ctx.quit {
        return;
    }
    // Under -L (or any followed entry below depth 0), GNU find detects symlink directory loops
    // before evaluating predicates or applying -maxdepth, emitting a diagnostic and skipping the entry.
    let mut pre_canon: Option<std::path::PathBuf> = None;
    if depth > 0 && ctx.follow_at(depth) && info.is_dir(nat_buf.as_str(), depth, ctx) {
        if let Ok(c) = std::fs::canonicalize(nat_buf.as_str()) {
            if ctx.ancestors.contains(&c) {
                ctx.errf(format_args!("find: File system loop detected; ‘{}’ is part of the same file system loop.\n", disp_buf));
                ctx.status = 1;
                return;
            }
            pre_canon = Some(c);
        }
    }
    let mut pruned = false;
    let in_range = depth >= p.mindepth;
    if !p.depth_first && in_range {
        let (_, pr) = eval(e, root, disp_buf.as_str(), nat_buf.as_str(), depth, info, ctx);
        pruned = pr;
    }
    let can_descend = !pruned && !ctx.quit && p.maxdepth.is_none_or(|m| depth < m);
    let is_dir = can_descend && info.is_dir(nat_buf.as_str(), depth, ctx);
    let cross_dev = is_dir
        && ctx.xdev
        && depth > 0
        && ctx.root_dev.as_ref().is_some_and(|rd| info.meta(nat_buf.as_str(), depth, ctx).is_ok_and(|m| fs_dev_of(nat_buf.as_str(), m) != *rd));
    if is_dir && !cross_dev {
        let canon = pre_canon.or_else(|| if ctx.follow != FollowMode::Never { std::fs::canonicalize(nat_buf.as_str()).ok() } else { None });
        let cycle = canon.as_ref().is_some_and(|c| ctx.ancestors.contains(c));
        if cycle {
            ctx.errf(format_args!("find: File system loop detected; ‘{}’ is part of the same file system loop.\n", disp_buf));
            ctx.status = 1;
        } else {
            if let Some(c) = canon.clone() {
                ctx.ancestors.push(c);
            }
            let mut children: Vec<ChildEnt> = match std::fs::read_dir(nat_buf.as_str()) {
                Ok(rd) => rd
                    .flatten()
                    .map(|x| {
                        let name = x.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
                        let ft = x.file_type().ok();
                        #[cfg(windows)]
                        let meta = if ctx.want_win_meta && ft.is_some_and(|t| !t.is_symlink()) {
                            Some(x.metadata())
                        } else {
                            None
                        };
                        #[cfg(not(windows))]
                        let meta = None;
                        ChildEnt { name, ft, meta }
                    })
                    .collect(),
                Err(err) => {
                    ctx.errf(format_args!("find: ‘{}’: {}\n", disp_buf, crate::shell::io_err_text(&err)));
                    ctx.status = 1;
                    vec![]
                }
            };
            crate::applets::sort_cold(&mut children, |a, b| a.name.cmp(&b.name));
            let dlen = disp_buf.len();
            let d_need_sep = !disp_buf.ends_with('/');
            let nlen = nat_buf.len();
            let n_need_sep = !nat_buf.ends_with('/') && !(cfg!(windows) && nat_buf.ends_with('\\'));
            for ch in children {
                if d_need_sep {
                    disp_buf.push('/');
                }
                disp_buf.push_str(&ch.name);
                if n_need_sep {
                    nat_buf.push(std::path::MAIN_SEPARATOR);
                }
                nat_buf.push_str(&ch.name);
                let mut child_info = EntryMeta { ft: ch.ft, meta: ch.meta };
                #[cfg(windows)]
                if ch.name != "." && ch.name != ".." && ch.name.ends_with([' ', '.']) && !nat_buf.starts_with(r"\\?\") {
                    let mut vbuf = crate::path::win_verbatim_if_trailing(PathBuf::from(nat_buf.as_str()))
                        .to_string_lossy()
                        .into_owned();
                    visit(root, disp_buf, &mut vbuf, depth + 1, &mut child_info, e, p, ctx);
                } else {
                    visit(root, disp_buf, nat_buf, depth + 1, &mut child_info, e, p, ctx);
                }
                #[cfg(not(windows))]
                visit(root, disp_buf, nat_buf, depth + 1, &mut child_info, e, p, ctx);
                disp_buf.truncate(dlen);
                nat_buf.truncate(nlen);
                if ctx.quit {
                    break;
                }
            }
            if canon.is_some() {
                ctx.ancestors.pop();
            }
        }
    }
    if p.depth_first && in_range && !ctx.quit {
        eval(e, root, disp_buf.as_str(), nat_buf.as_str(), depth, info, ctx);
    }
}

fn printf_basename(disp: &str) -> &str {
    // GNU find %f uses gnulib last_component: keep trailing slashes on non-root names (e.g. "tree/" -> "tree/").
    let trimmed = disp.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    match trimmed.rfind('/') {
        Some(pos) => &disp[pos + 1..],
        None => disp,
    }
}

fn basename(disp: &str) -> String {
    let t = disp.trim_end_matches('/');
    if t.is_empty() {
        return "/".into();
    }
    t.rsplit('/').next().unwrap_or(t).to_string()
}

/// Returns (result, prune)
fn eval(e: &E, root: &str, disp: &str, native: &str, depth: usize, info: &mut EntryMeta, ctx: &mut Ctx<'_>) -> (bool, bool) {
    match e {
        E::Comma(a, b) => {
            let (_, p1) = eval(a, root, disp, native, depth, info, ctx);
            if ctx.quit {
                return (false, p1);
            }
            let (r2, p2) = eval(b, root, disp, native, depth, info, ctx);
            (r2, p1 || p2)
        }
        E::And(a, b) => {
            let (r, p1) = eval(a, root, disp, native, depth, info, ctx);
            if !r || ctx.quit {
                return (false, p1);
            }
            let (r2, p2) = eval(b, root, disp, native, depth, info, ctx);
            (r2, p1 || p2)
        }
        E::Or(a, b) => {
            let (r, p1) = eval(a, root, disp, native, depth, info, ctx);
            if r || ctx.quit {
                return (true, p1);
            }
            let (r2, p2) = eval(b, root, disp, native, depth, info, ctx);
            (r2, p1 || p2)
        }
        E::Not(a) => {
            let (r, p) = eval(a, root, disp, native, depth, info, ctx);
            (!r, p)
        }
        E::True => (true, false),
        E::False => (false, false),
        E::Prune => (true, true),
        E::Quit => {
            ctx.quit = true;
            (true, false)
        }
        E::Name(p, _) => (p.matches(&basename(disp)), false),
        E::Path(p, _) => (p.matches(disp), false),
        E::Regex(r) => (r.is_match(disp.as_bytes()), false),
        E::Type(ts) => {
            let Some(ft) = info.file_type(native, depth, ctx) else {
                return (false, false);
            };
            (ts.contains(&ftype_char_ft(ft)), false)
        }
        E::XType(ts) => {
            // Opposite of -type regarding symlink dereferencing; for non-symlinks both are identical.
            // At depth 0 under -H/-L, info.ft came from dereferenced fs::metadata, so never short-circuit there.
            if depth > 0 {
                if let Some(ft) = info.ft {
                    if !ft.is_symlink() {
                        return (ts.contains(&ftype_char_ft(ft)), false);
                    }
                }
            }
            let m = if ctx.follow_at(depth) {
                std::fs::symlink_metadata(native)
            } else {
                std::fs::metadata(native).or_else(|_| std::fs::symlink_metadata(native))
            };
            let m = match m {
                Ok(m) => m,
                Err(_) => return (false, false),
            };
            (ts.contains(&ftype_char(&m)), false)
        }
        E::Size(cmp, unit) => {
            let len = info.meta(native, depth, ctx).map(|m| m.len()).unwrap_or(0);
            let v = (len + unit - 1) / unit;
            (cmp.test(v as f64), false)
        }
        E::Time(cmp, unit, kind) => {
            let m = match info.meta(native, depth, ctx) {
                Ok(m) => m,
                Err(_) => return (false, false),
            };
            let t = match kind {
                'a' => m.accessed().ok(),
                'c' => ctime_of(m),
                _ => m.modified().ok(),
            };
            let Some(t) = t else {
                return (false, false);
            };
            let age = match ctx.now.duration_since(t) {
                Ok(d) => d.as_secs_f64(),
                Err(e) => -e.duration().as_secs_f64(),
            };
            let v = if *unit == 60 {
                // -mmin/-amin/-cmin: GNU rounds positive ages up, negative (future) ages strictly < 0.
                if age < 0.0 { (age / 60.0).floor() } else { (age / 60.0).ceil() }
            } else {
                (age / 86400.0).floor()
            };
            (cmp.test(v), false)
        }
        E::Newer(kind, ref_ts) => {
            let ts = info.meta(native, depth, ctx).ok().and_then(|m| meta_time_epoch(m, *kind));
            (ts.is_some_and(|t| t > *ref_ts), false)
        }
        E::Perm(kind, fm, dm) => {
            let Ok(m) = info.meta(native, depth, ctx) else {
                return (false, false);
            };
            let target = if m.is_dir() { *dm } else { *fm };
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::MetadataExt;
                m.mode() & 0o7777
            };
            #[cfg(not(unix))]
            let mode = win_synth_mode(native, m);
            let ok = match kind {
                PermMatch::Exact => mode == target,
                PermMatch::All => (mode & target) == target,
                PermMatch::Any => target == 0 || (mode & target) != 0,
            };
            (ok, false)
        }
        E::Readable => {
            #[cfg(unix)]
            let ok = unix_access(native, libc::R_OK);
            #[cfg(not(unix))]
            let ok = win_access_check(native, depth, info, ctx, |m| {
                if m.is_dir() {
                    std::fs::read_dir(native).is_ok()
                } else {
                    std::fs::File::open(native).is_ok()
                }
            });
            (ok, false)
        }
        E::Writable => {
            #[cfg(unix)]
            let ok = unix_access(native, libc::W_OK);
            #[cfg(not(unix))]
            let ok = win_access_check(native, depth, info, ctx, |m| !m.permissions().readonly());
            (ok, false)
        }
        E::Executable => {
            #[cfg(unix)]
            let ok = unix_access(native, libc::X_OK);
            #[cfg(not(unix))]
            let ok = win_access_check(native, depth, info, ctx, |m| win_is_exec_file(native, m));
            (ok, false)
        }
        E::Empty => {
            let sym_ok = !ctx.follow_at(depth) || info.ft.is_some_and(|ft| !ft.is_symlink());
            let (is_dir, is_empty_file) = if sym_ok {
                match info.meta(native, depth, ctx) {
                    Ok(m) => (m.is_dir(), m.is_file() && m.len() == 0),
                    Err(_) => return (false, false),
                }
            } else {
                match std::fs::symlink_metadata(native) {
                    Ok(m) => (m.is_dir(), m.is_file() && m.len() == 0),
                    Err(_) => return (false, false),
                }
            };
            if is_dir {
                (std::fs::read_dir(native).map(|mut r| r.next().is_none()).unwrap_or(false), false)
            } else {
                (is_empty_file, false)
            }
        }
        E::Print(zero) => {
            let _ = ctx.out.write_all(disp.as_bytes());
            let _ = ctx.out.write_all(if *zero { b"\0" } else { b"\n" });
            (true, false)
        }
        E::Printf(fmt) => {
            let bytes = find_printf(fmt, root, disp, native, depth, info, ctx);
            let _ = ctx.out.write_all(&bytes);
            (true, false)
        }
        E::Delete => {
            let (is_real_dir, is_sym) = match info.ft {
                Some(ft) => (ft.is_dir(), ft.is_symlink()),
                None => match std::fs::symlink_metadata(native) {
                    Ok(m) => (m.file_type().is_dir(), m.file_type().is_symlink()),
                    Err(_) => (false, false),
                },
            };
            let r = if is_real_dir {
                std::fs::remove_dir(native)
            } else {
                std::fs::remove_file(native).or_else(|e| {
                    // On Windows, a directory symlink / junction is removed via remove_dir (removes the link only).
                    if cfg!(windows) && is_sym {
                        std::fs::remove_dir(native)
                    } else {
                        Err(e)
                    }
                })
            };
            if let Err(err) = r {
                if disp != "." {
                    ctx.errf(format_args!("find: cannot delete ‘{}’: {}\n", disp, crate::shell::io_err_text(&err)));
                    ctx.status = 1;
                }
                return (false, false);
            }
            (true, false)
        }
        E::Exec { cmd, plus, confirm, in_dir } => {
            if *confirm {
                if !ctx.confirm(format_args!("< {} ... {} > ? ", cmd.first().map(|s| s.as_str()).unwrap_or(""), disp)) {
                    return (false, false);
                }
            }
            if *plus {
                let (dir_opt, item) = if *in_dir {
                    let p = Path::new(native);
                    let parent = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).to_path_buf();
                    (Some(parent), format!("./{}", basename(disp)))
                } else {
                    (None, disp.to_string())
                };
                if let Some(b) = ctx.plus_batches.iter_mut().find(|(c, _, d)| c == cmd && *d == dir_opt) {
                    b.1.push(item);
                } else {
                    ctx.plus_batches.push((cmd.clone(), vec![item], dir_opt));
                }
                return (true, false);
            }
            let _ = ctx.out.flush();
            if *in_dir {
                let p = Path::new(native);
                let parent = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
                let rel = format!("./{}", basename(disp));
                let argv: Vec<String> = cmd.iter().map(|c| c.replace("{}", &rel)).collect();
                return (run_cmd_in(&argv, Some(parent)) == 0, false);
            }
            let argv: Vec<String> = cmd.iter().map(|c| c.replace("{}", disp)).collect();
            (run_cmd(&argv) == 0, false)
        }
    }
}

fn ftype_char_ft(ft: std::fs::FileType) -> char {
    if ft.is_symlink() {
        'l'
    } else if ft.is_dir() {
        'd'
    } else if ft.is_file() {
        'f'
    } else {
        'p'
    }
}

fn ftype_char(m: &std::fs::Metadata) -> char {
    ftype_char_ft(m.file_type())
}

struct FindFmtSpec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    width: Option<usize>,
    prec: Option<usize>,
    dir: char,
    sub: Option<char>,
    next_idx: usize,
}

fn parse_find_printf_spec(cs: &[char], pct_idx: usize) -> Result<FindFmtSpec, String> {
    let mut j = pct_idx + 1;
    let (mut left, mut zero, mut plus, mut space) = (false, false, false, false);
    while j < cs.len() {
        match cs[j] {
            '-' => left = true,
            '0' => zero = true,
            '+' => plus = true,
            ' ' => space = true,
            '#' => {}
            _ => break,
        }
        j += 1;
    }
    let mut width: Option<usize> = None;
    let ws = j;
    let mut wv = 0usize;
    while j < cs.len() && cs[j].is_ascii_digit() {
        wv = wv.saturating_mul(10).saturating_add((cs[j] as u8 - b'0') as usize);
        j += 1;
    }
    if j > ws {
        width = Some(wv.min(1_000_000));
    }
    let mut prec: Option<usize> = None;
    if j < cs.len() && cs[j] == '.' {
        j += 1;
        let mut pv = 0usize;
        while j < cs.len() && cs[j].is_ascii_digit() {
            pv = pv.saturating_mul(10).saturating_add((cs[j] as u8 - b'0') as usize);
            j += 1;
        }
        prec = Some(pv.min(1_000_000));
    }
    let Some(&dir) = cs.get(j) else {
        return Err("invalid -printf directive `%'".into());
    };
    j += 1;
    match dir {
        'p' | 'f' | 'P' | 'h' | 's' | 'd' | 'y' | 'l' | 'k' | 't' | '%' => Ok(FindFmtSpec {
            left,
            zero,
            plus,
            space,
            width,
            prec,
            dir,
            sub: None,
            next_idx: j,
        }),
        'T' => {
            let Some(&sub) = cs.get(j) else {
                return Err("invalid -printf directive `%T'".into());
            };
            if !matches!(
                sub,
                '@' | 'Y' | 'm' | 'd' | 'H' | 'M' | 'S' | 'F' | 'T' | 'R' | 'D' | 'c' | 'a' | 'A' | 'b' | 'B' | 'j' | 'u' | 'w' | 'y' | 'z' | 'Z'
            ) {
                return Err(format!("unsupported -printf directive `%T{}'", sub));
            }
            Ok(FindFmtSpec {
                left,
                zero,
                plus,
                space,
                width,
                prec,
                dir,
                sub: Some(sub),
                next_idx: j + 1,
            })
        }
        x => Err(format!("unsupported -printf directive `%{}'", x)),
    }
}

fn push_find_formatted(out: &mut String, raw: &str, num_kind: u8, sp: &FindFmtSpec) {
    if sp.dir == '%' {
        out.push('%');
        return;
    }
    if num_kind > 0 {
        let signed = num_kind == 2;
        let (neg, mag) = match raw.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, raw),
        };
        let sign = if neg {
            "-"
        } else if signed && sp.plus {
            "+"
        } else if signed && sp.space {
            " "
        } else {
            ""
        };
        let mut digits = mag.to_string();
        if let Some(p) = sp.prec {
            if p == 0 && digits == "0" {
                digits.clear();
            } else if digits.len() < p {
                digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
            }
        }
        let body_len = sign.len() + digits.len();
        let w = sp.width.unwrap_or(0);
        let pad = w.saturating_sub(body_len);
        if sp.left {
            out.push_str(sign);
            out.push_str(&digits);
            for _ in 0..pad { out.push(' '); }
        } else if sp.zero && sp.prec.is_none() {
            out.push_str(sign);
            for _ in 0..pad { out.push('0'); }
            out.push_str(&digits);
        } else {
            for _ in 0..pad { out.push(' '); }
            out.push_str(sign);
            out.push_str(&digits);
        }
    } else {
        let trimmed: String;
        let s: &str = match sp.prec {
            Some(p) => {
                trimmed = raw.chars().take(p).collect();
                &trimmed
            }
            None => raw,
        };
        let len = s.chars().count();
        let w = sp.width.unwrap_or(0);
        let pad = w.saturating_sub(len);
        if sp.left {
            out.push_str(s);
            for _ in 0..pad { out.push(' '); }
        } else {
            for _ in 0..pad { out.push(' '); }
            out.push_str(s);
        }
    }
}

fn validate_find_printf(fmt: &str) -> Result<(), String> {
    let cs: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '\\' && i + 1 < cs.len() {
            i += 2;
            continue;
        }
        if cs[i] == '%' && i + 1 < cs.len() {
            let sp = parse_find_printf_spec(&cs, i)?;
            i = sp.next_idx;
            continue;
        }
        i += 1;
    }
    Ok(())
}

fn find_printf(fmt: &str, root: &str, disp: &str, native: &str, depth: usize, info: &mut EntryMeta, ctx: &Ctx<'_>) -> Vec<u8> {
    let cs: Vec<char> = fmt.chars().collect();
    let mut o: Vec<u8> = Vec::with_capacity(fmt.len() + 32);
    let mut tmp = String::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '\\' && i + 1 < cs.len() {
            match cs[i + 1] {
                'a' => { o.push(0x07); i += 2; continue; }
                'b' => { o.push(0x08); i += 2; continue; }
                'c' => break,
                'f' => { o.push(0x0c); i += 2; continue; }
                'n' => { o.push(b'\n'); i += 2; continue; }
                'r' => { o.push(b'\r'); i += 2; continue; }
                't' => { o.push(b'\t'); i += 2; continue; }
                'v' => { o.push(0x0b); i += 2; continue; }
                '\\' => { o.push(b'\\'); i += 2; continue; }
                '0'..='7' => {
                    let mut v = 0u32;
                    let mut k = 0;
                    i += 1;
                    while k < 3 && i < cs.len() && cs[i].is_digit(8) {
                        v = v * 8 + cs[i].to_digit(8).unwrap();
                        i += 1;
                        k += 1;
                    }
                    o.push((v & 0xff) as u8);
                    continue;
                }
                x => {
                    o.push(b'\\');
                    let mut b = [0u8; 4];
                    o.extend_from_slice(x.encode_utf8(&mut b).as_bytes());
                    i += 2;
                    continue;
                }
            }
        }
        if c == '%' && i + 1 < cs.len() {
            if let Ok(sp) = parse_find_printf_spec(&cs, i) {
                let (val, num_kind): (String, u8) = match sp.dir {
                    'p' => (disp.to_string(), 0),
                    'f' => (printf_basename(disp).to_string(), 0),
                    'P' => (
                        disp.strip_prefix(root)
                            .map(|s| s.trim_start_matches('/'))
                            .unwrap_or(disp)
                            .to_string(),
                        0,
                    ),
                    'h' => {
                        let t = disp.trim_end_matches('/');
                        let h = match t.rfind('/') {
                            Some(0) => "/",
                            Some(p) => &t[..p],
                            None => ".",
                        };
                        (h.to_string(), 0)
                    }
                    's' => {
                        let len = info.meta(native, depth, ctx).map(|m| m.len()).unwrap_or(0);
                        (len.to_string(), 1)
                    }
                    'k' => {
                        let kb = info.meta(native, depth, ctx).map(|m| allocated_kib(native, m)).unwrap_or(0);
                        (kb.to_string(), 1)
                    }
                    'l' => {
                        let s = std::fs::read_link(native)
                            .map(|t| t.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default();
                        (s, 0)
                    }
                    'd' => (depth.to_string(), 2),
                    'y' => (info.file_type(native, depth, ctx).map(ftype_char_ft).unwrap_or('U').to_string(), 0),
                    'T' => {
                        let secs = info.meta(native, depth, ctx).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
                        let sub = sp.sub.unwrap_or('@');
                        if sub == '@' {
                            (secs.to_string(), 0)
                        } else {
                            let (off, tz_name, _) = crate::applets::sys_ops::resolve_tz_at(ctx.tz.as_deref(), false, secs);
                            (crate::applets::sys_ops::format_date(&format!("%{}", sub), secs, 0, off, &tz_name), 0)
                        }
                    }
                    't' => {
                        let secs = info.meta(native, depth, ctx).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
                        let (off, tz_name, _) = crate::applets::sys_ops::resolve_tz_at(ctx.tz.as_deref(), false, secs);
                        (crate::applets::sys_ops::format_date("%c", secs, 0, off, &tz_name), 0)
                    }
                    '%' => ("%".to_string(), 0),
                    x => (format!("%{}", x), 0),
                };
                tmp.clear();
                push_find_formatted(&mut tmp, &val, num_kind, &sp);
                o.extend_from_slice(tmp.as_bytes());
                i = sp.next_idx;
                continue;
            }
        }
        let mut b = [0u8; 4];
        o.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        i += 1;
    }
    o
}

fn try_run_cmd_inproc(argv: &[String], dir: Option<&Path>) -> Option<i32> {
    if argv.is_empty() || !crate::fast::enabled() {
        return None;
    }
    let name = argv[0].as_str();
    if name.contains('/') || (crate::path::IS_WIN && name.contains('\\')) {
        return None;
    }
    match name {
        ":" | "true" => return Some(0),
        "false" => return Some(1),
        "echo" => {
            let r = crate::builtins::echo_direct(&argv[1..], &crate::shell::Io::from_std());
            crate::shell::flush_out();
            return Some(r);
        }
        _ => {}
    }
    if std::env::var_os("FLASH_SH_NO_APPLETS").is_some()
        || !crate::applets::has(name)
        || crate::applets::path_first(name)
        || !crate::fast::is_stateless_applet(name, &argv[1..])
    {
        return None;
    }
    if crate::path::IS_WIN
        && argv[1..].iter().any(|a| matches!(a.as_str(), "/dev/zero" | "/dev/urandom" | "/dev/random"))
    {
        return None;
    }
    let cwd = dir.map(|d| d.to_path_buf()).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let tz = crate::applets::env_applet_ctx(name);
    let io = crate::shell::Io::from_std();
    let res = crate::fast::try_run_stateless(argv, &cwd, tz.as_deref(), &io);
    if res.is_some() {
        crate::shell::flush_out();
    }
    res
}

/// Run a command through a fresh flash-sh (or in-process for simple builtins/stateless applets)
/// so applets and PATH are resolved the same way.
pub fn run_cmd(argv: &[String]) -> i32 {
    run_cmd_in(argv, None)
}

fn run_cmd_in(argv: &[String], dir: Option<&Path>) -> i32 {
    if let Some(code) = try_run_cmd_inproc(argv, dir) {
        return code;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{}: {}", argv.first().map_or("xargs", String::as_str), crate::shell::io_err_text(&e));
            return 127;
        }
    };
    let mut c = crate::proc::inherited_command(exe);
    c.arg("-c").arg("\"$@\"").arg("flash-sh");
    crate::umask::apply_to_command(&mut c);
    for a in argv {
        c.arg(a);
    }
    if let Some(d) = dir {
        c.current_dir(d);
    }
    if !crate::shell::INHERITED_ENCODED.load(std::sync::atomic::Ordering::Relaxed) {
        c.env_clear();
        for (k, v) in std::env::vars_os() {
            c.env(k, crate::shell::encode_os_str(&v, false));
        }
    }
    c.env_remove("FLASH_SH_APPLET");
    c.env("FLASH_SH_ENCODED", "1");
    match crate::proc::status(&mut c) {
        Ok(s) => crate::proc::status_code(s),
        Err(e) => {
            eprintln!("{}: {}", argv.first().map_or("xargs", String::as_str), crate::shell::io_err_text(&e));
            if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
        }
    }
}
