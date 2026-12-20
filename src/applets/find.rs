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

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum E {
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
    Newer(SystemTime),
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
    plus_batches: Vec<(Vec<String>, Vec<String>, bool /* in_dir */)>,
    now: SystemTime,
    follow: FollowMode,
    xdev: bool,
    root_dev: Option<FsDev>,
    ancestors: Vec<PathBuf>,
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
        E::And(a, b) | E::Or(a, b) => expr_needs_meta(a) || expr_needs_meta(b),
        E::Not(a) => expr_needs_meta(a),
        E::Size(..) | E::Time(..) | E::Newer(_) | E::Empty => true,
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
            if !matches!(nx, b'|' | b'(' | b')' | b'{' | b'}') {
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

struct Parser<'a> {
    a: &'a [String],
    i: usize,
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
            if self.i >= self.a.len() || self.a[self.i] == "-o" || self.a[self.i] == "-or" || self.a[self.i] == ")" {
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
                let e = self.or();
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
            "-newer" => {
                let v = self.arg(&t)?;
                let m = std::fs::metadata(crate::path::to_native(&v)).and_then(|m| m.modified()).map_err(|_| format!("‘{}’: No such file or directory", v))?;
                E::Newer(m)
            }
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
            "-readable" | "-writable" | "-executable" | "-nouser" | "-nogroup" | "-ls" => {
                return Err(format!("unsupported predicate `{}'", t));
            }
            "-perm" | "-user" | "-group" | "-uid" | "-gid" | "-links" | "-inum" | "-fstype" | "-fprint" => {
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
    run_inproc_with_locale(args, &io, cwd, crate::applets::text::is_c_locale_env())
}

#[inline(never)]
pub fn run_inproc_with_locale(args: Vec<String>, io: &crate::shell::Io, cwd: std::path::PathBuf, c_locale: bool) -> i32 {
    let Some(out_fd) = io.fds[1].as_deref() else { return 1 };
    run_common(args, out_fd, io, &cwd, c_locale)
}

fn run_common<'a>(args: Vec<String>, out_fd: &'a std::fs::File, io: &'a crate::shell::Io, cwd: &Path, c_locale: bool) -> i32 {
    let mut i = 0;
    let mut follow = FollowMode::Never;
    while i < args.len() {
        match args[i].as_str() {
            "-L" => follow = FollowMode::Always,
            "-H" => follow = FollowMode::CommandLine,
            "-P" => follow = FollowMode::Never,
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
    let mut p = Parser { a: rest, i: 0, maxdepth: None, mindepth: 0, depth_first: false, has_action: false, follow, xdev: false, regextype: RegexType::Emacs, c_locale, depth: 0 };
    let mut expr = if rest.is_empty() {
        E::True
    } else {
        match p.or() {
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
        #[cfg(windows)]
        want_win_meta: expr_needs_meta(&expr),
    };
    let mut disp_buf = String::with_capacity(256);
    let mut nat_buf = String::with_capacity(256);
    for root in &paths {
        let native = crate::path::resolve(cwd, root).to_string_lossy().to_string();
        let root_meta = match ctx.meta(&native, 0) {
            Ok(m) => m,
            Err(_) => {
                ctx.errf(format_args!("find: ‘{}’: No such file or directory\n", root));
                ctx.status = 1;
                continue;
            }
        };
        ctx.root_dev = if ctx.xdev { Some(fs_dev_of(&native, &root_meta)) } else { None };
        disp_buf.clear();
        disp_buf.push_str(root);
        nat_buf.clear();
        nat_buf.push_str(&native);
        let mut info = EntryMeta::from_meta(root_meta);
        visit(root, &mut disp_buf, &mut nat_buf, 0, &mut info, &expr, &p, &mut ctx);
        if ctx.quit {
            break;
        }
    }
    let _ = ctx.out.flush();
    let batches = std::mem::take(&mut ctx.plus_batches);
    for (cmd, files, _in_dir) in batches {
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
        if run_cmd(&argv) != 0 {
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
        let canon = if ctx.follow != FollowMode::Never { std::fs::canonicalize(nat_buf.as_str()).ok() } else { None };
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
            if let Some(ft) = info.ft {
                if !ft.is_symlink() {
                    return (ts.contains(&ftype_char_ft(ft)), false);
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
        E::Newer(t) => {
            let mod_t = if !ctx.follow_at(depth) || info.ft.is_some_and(|ft| !ft.is_symlink()) {
                info.meta(native, depth, ctx).ok().and_then(|m| m.modified().ok())
            } else {
                std::fs::symlink_metadata(native).ok().and_then(|m| m.modified().ok())
            };
            (mod_t.is_some_and(|m| m > *t), false)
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
            let s = find_printf(fmt, root, disp, native, depth, info, ctx);
            let _ = ctx.out.write_all(s.as_bytes());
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
            if *plus && !*in_dir {
                if let Some(b) = ctx.plus_batches.iter_mut().find(|(c, _, d)| c == cmd && !*d) {
                    b.1.push(disp.to_string());
                } else {
                    ctx.plus_batches.push((cmd.clone(), vec![disp.to_string()], false));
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

fn validate_find_printf(fmt: &str) -> Result<(), String> {
    let cs: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '\\' && i + 1 < cs.len() {
            i += 2;
            continue;
        }
        if cs[i] == '%' && i + 1 < cs.len() {
            match cs[i + 1] {
                'p' | 'f' | 'P' | 'h' | 's' | 'd' | 'y' | 'l' | 'k' | 't' | '%' => {
                    i += 2;
                }
                'T' => {
                    if i + 2 >= cs.len() {
                        return Err("invalid -printf directive `%T'".into());
                    }
                    let sub = cs[i + 2];
                    if !matches!(sub, '@' | 'Y' | 'm' | 'd' | 'H' | 'M' | 'S' | 'F' | 'T' | 'R' | 'D' | 'c' | 'a' | 'A' | 'b' | 'B' | 'j' | 'u' | 'w' | 'y' | 'z' | 'Z') {
                        return Err(format!("unsupported -printf directive `%T{}'", sub));
                    }
                    i += 3;
                }
                x => return Err(format!("unsupported -printf directive `%{}'", x)),
            }
            continue;
        }
        i += 1;
    }
    Ok(())
}

fn find_printf(fmt: &str, root: &str, disp: &str, native: &str, depth: usize, info: &mut EntryMeta, ctx: &Ctx<'_>) -> String {
    let cs: Vec<char> = fmt.chars().collect();
    let mut o = String::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '\\' && i + 1 < cs.len() {
            match cs[i + 1] {
                'n' => o.push('\n'),
                't' => o.push('\t'),
                '0' => o.push('\0'),
                '\\' => o.push('\\'),
                x => {
                    o.push('\\');
                    o.push(x)
                }
            }
            i += 2;
            continue;
        }
        if c == '%' && i + 1 < cs.len() {
            match cs[i + 1] {
                'p' => o.push_str(disp),
                'f' => o.push_str(printf_basename(disp)),
                'P' => o.push_str(disp.strip_prefix(root).map(|s| s.trim_start_matches('/')).unwrap_or(disp)),
                'h' => {
                    let t = disp.trim_end_matches('/');
                    o.push_str(match t.rfind('/') {
                        Some(0) => "/",
                        Some(p) => &t[..p],
                        None => ".",
                    })
                }
                's' => {
                    let len = info.meta(native, depth, ctx).map(|m| m.len()).unwrap_or(0);
                    o.push_str(&len.to_string());
                }
                'k' => {
                    let kb = info.meta(native, depth, ctx).map(|m| allocated_kib(native, m)).unwrap_or(0);
                    o.push_str(&kb.to_string());
                }
                'l' => {
                    if let Ok(t) = std::fs::read_link(native) {
                        o.push_str(&t.to_string_lossy().replace('\\', "/"));
                    }
                }
                'd' => o.push_str(&depth.to_string()),
                'y' => o.push(info.file_type(native, depth, ctx).map(ftype_char_ft).unwrap_or('U')),
                'T' => {
                    let secs = info.meta(native, depth, ctx).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
                    if i + 2 < cs.len() {
                        let sub = cs[i + 2];
                        if sub == '@' {
                            o.push_str(&secs.to_string());
                        } else {
                            let (off, tz_name, _) = crate::applets::sys_ops::resolve_tz_at(None, false, secs);
                            o.push_str(&crate::applets::sys_ops::format_date(&format!("%{}", sub), secs, 0, off, &tz_name));
                        }
                        i += 1;
                    }
                }
                't' => {
                    let secs = info.meta(native, depth, ctx).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
                    let (off, tz_name, _) = crate::applets::sys_ops::resolve_tz_at(None, false, secs);
                    o.push_str(&crate::applets::sys_ops::format_date("%c", secs, 0, off, &tz_name));
                }
                '%' => o.push('%'),
                x => {
                    o.push('%');
                    o.push(x)
                }
            }
            i += 2;
            continue;
        }
        o.push(c);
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
        "echo" => return Some(crate::builtins::echo_direct(&argv[1..], &crate::shell::Io::from_std())),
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
    crate::fast::try_run_stateless(argv, &cwd, tz.as_deref(), &io)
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
    let mut c = std::process::Command::new(exe);
    c.arg("-c").arg("\"$@\"").arg("flash-sh");
    crate::umask::apply_to_command(&mut c);
    for a in argv {
        c.arg(a);
    }
    if let Some(d) = dir {
        c.current_dir(d);
    }
    match c.status() {
        Ok(s) => crate::proc::status_code(s),
        Err(e) => {
            eprintln!("{}: {}", argv.first().map_or("xargs", String::as_str), crate::shell::io_err_text(&e));
            if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
        }
    }
}
