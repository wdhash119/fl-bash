//! POSIX-style paths (`/c/Users/x`, `~`, `/tmp`, `/dev/null`) <-> native Windows paths (`C:\Users\x`).
//! On Linux everything is the identity. The `*_w` variants take an explicit `win` flag so the
//! Windows rules can be unit-tested on any OS.
use std::path::{Path, PathBuf};

pub const IS_WIN: bool = cfg!(windows);

/// `/c/foo/bar` -> `C:\foo\bar`; `/tmp/x` -> `%TEMP%\x`; `/dev/null` -> `NUL`. Other strings unchanged.
/// Tests can supply a fixed temp root. Only /tmp needs a system query, and a
/// standby request can replace the environment before its first conversion.
fn posix_to_native_w(s: &str, win: bool, tmp: Option<&str>) -> String {
    if !win {
        return s.to_string();
    }
    if s == "/dev/null" {
        return "NUL".into();
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        let drive = (b[1] as char).to_ascii_uppercase();
        let rest = if b.len() > 2 { &s[3..] } else { "" };
        return format!("{}:\\{}", drive, rest.replace('/', "\\"));
    }
    if s == "/tmp" || s.starts_with("/tmp/") {
        let (temp, dir);
        let tmp = match tmp {
            Some(t) => t,
            None => {
                temp = std::env::temp_dir();
                dir = temp.to_string_lossy();
                dir.trim_end_matches(['\\', '/'])
            }
        };
        return format!("{}{}", tmp, s[4..].replace('/', "\\"));
    }
    s.to_string()
}

/// `C:\Users\x` -> `/c/Users/x` (Windows); identity elsewhere.
pub fn native_to_posix_w(s: &str, win: bool) -> String {
    if !win {
        return s.to_string();
    }
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let drive = (b[0] as char).to_ascii_lowercase();
        let rest = s[2..].replace('\\', "/");
        let rest = rest.trim_end_matches('/');
        return if rest.is_empty() { format!("/{}", drive) } else { format!("/{}{}", drive, if rest.starts_with('/') { rest.to_string() } else { format!("/{}", rest) }) };
    }
    s.replace('\\', "/")
}

pub fn to_native(s: &str) -> String {
    posix_to_native_w(s, IS_WIN, None)
}

pub fn to_posix(p: &Path) -> String {
    native_to_posix_w(&p.to_string_lossy(), IS_WIN)
}

/// Resolve a user-supplied path against the shell's current directory.
pub fn resolve(cwd: &Path, s: &str) -> PathBuf {
    let n = to_native(s);
    let p = Path::new(&n);
    if p.is_absolute() || n == "NUL" {
        p.to_path_buf()
    } else if IS_WIN && (n.starts_with('/') || n.starts_with('\\')) {
        // rooted but no drive: use the cwd's drive prefix if present
        let prefix = match cwd.components().next() {
            Some(std::path::Component::Prefix(p)) => p.as_os_str().to_string_lossy().to_string(),
            _ => String::new(),
        };
        PathBuf::from(format!("{}{}", prefix, n))
    } else {
        cwd.join(p)
    }
}

/// Convert command arguments for a native Windows program: only args that clearly
/// are POSIX drive paths (or `--opt=/c/...`) are converted, everything else is passed as is.
fn convert_arg_w(a: &str, win: bool, tmp: Option<&str>) -> String {
    if !win {
        return a.to_string();
    }
    let looks = |s: &str| {
        let b = s.as_bytes();
        (b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/')
            || s == "/dev/null"
            || s == "/tmp"
            || s.starts_with("/tmp/")
    };
    if looks(a) {
        return posix_to_native_w(a, win, tmp);
    }
    // MSYS convention: `cmd //c dir` -> `/c`; a leading double slash escapes the conversion
    if a.len() > 2 && a.starts_with("//") && !a[2..].contains('/') {
        return a[1..].to_string();
    }
    if a.starts_with('-') {
        if let Some(eq) = a.find('=') {
            let (k, v) = a.split_at(eq + 1);
            if looks(v) {
                return format!("{}{}", k, posix_to_native_w(v, win, tmp));
            }
        }
    }
    a.to_string()
}

pub fn convert_arg(a: &str) -> String {
    if !IS_WIN {
        return a.to_string();
    }
    convert_arg_w(a, true, None)
}

/// Per-command argument-conversion policy for native Windows programs.
///
/// Honours the MSYS/Git Bash opt-outs so tools that take remote POSIX paths (/tmp/...,
/// /c/... as literals) are not silently rewritten:
/// - `MSYS_NO_PATHCONV` (set to a non-empty value other than `0`) disables all conversion.
/// - `MSYS2_ARG_CONV_EXCL` is a `;`-separated list of argument prefixes to leave untouched;
///   `*` disables conversion for every argument, and a trailing `*` is accepted as a glob
///   (e.g. `--remote=*`). Matching is done on the whole original argument before conversion.
#[derive(Clone, Debug, Default)]
pub struct ArgConv {
    disabled: bool,
    excl_all: bool,
    excl_prefixes: Vec<String>,
}

impl ArgConv {
    pub fn from_env_pairs<'a, I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut disabled = false;
        let mut excl_raw: Option<String> = None;
        for (k, v) in pairs {
            if k.eq_ignore_ascii_case("MSYS_NO_PATHCONV") {
                if !v.is_empty() && v != "0" {
                    disabled = true;
                }
            } else if k.eq_ignore_ascii_case("MSYS2_ARG_CONV_EXCL") {
                excl_raw = Some(v.to_string());
            }
        }
        let mut excl_all = false;
        let mut excl_prefixes = Vec::new();
        if let Some(list) = excl_raw {
            for tok in list.split(';') {
                let tok = tok.trim();
                if tok.is_empty() {
                    continue;
                }
                if tok == "*" {
                    excl_all = true;
                } else if let Some(prefix) = tok.strip_suffix('*') {
                    excl_prefixes.push(prefix.to_string());
                } else {
                    excl_prefixes.push(tok.to_string());
                }
            }
        }
        ArgConv { disabled, excl_all, excl_prefixes }
    }

    pub fn is_excluded(&self, arg: &str) -> bool {
        if self.disabled || self.excl_all {
            return true;
        }
        self.excl_prefixes.iter().any(|p| arg.starts_with(p.as_str()))
    }

    pub fn convert(&self, arg: &str) -> String {
        if self.is_excluded(arg) {
            arg.to_string()
        } else {
            convert_arg(arg)
        }
    }
}

/// Logical path normalisation: removes `.` and resolves `..` textually (like `cd` without -P).
pub fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut parts: Vec<Component> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir) => {}
                Some(Component::Prefix(_)) | Some(Component::ParentDir) | None => {
                    parts.push(Component::ParentDir);
                }
                Some(Component::CurDir) => unreachable!(),
            },
            other => parts.push(other),
        }
    }
    let mut out = PathBuf::new();
    for c in parts {
        out.push(c.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn win_conv() {
        assert_eq!(convert_arg_w("//c", true, Some("T")), "/c");
        assert_eq!(convert_arg_w("//server/share", true, Some("T")), "//server/share");
        let tmp = r"C:\Users\me\AppData\Local\Temp";
        let t = Some(tmp);
        assert_eq!(posix_to_native_w("/c/Users/x", true, t), r"C:\Users\x");
        assert_eq!(posix_to_native_w("/d", true, t), r"D:\");
        assert_eq!(posix_to_native_w("/tmp/a/b", true, t), format!(r"{}\a\b", tmp));
        assert_eq!(posix_to_native_w("/dev/null", true, t), "NUL");
        assert_eq!(posix_to_native_w("src/main.rs", true, t), "src/main.rs");
        assert_eq!(native_to_posix_w(r"C:\Users\x", true), "/c/Users/x");
        assert_eq!(native_to_posix_w(r"C:\", true), "/c");
        assert_eq!(native_to_posix_w(r"\\?\D:\proj\a", true), "/d/proj/a");
        assert_eq!(convert_arg_w("/c/x/y", true, t), r"C:\x\y");
        assert_eq!(convert_arg_w("--out=/c/x", true, t), r"--out=C:\x");
        assert_eq!(convert_arg_w("--out=/tmp/a", true, t), format!(r"--out={}\a", tmp));
        assert_eq!(convert_arg_w("/tmp-other", true, t), "/tmp-other");
        assert_eq!(convert_arg_w("/?", true, t), "/?");
        assert_eq!(convert_arg_w("s/a/b/", true, t), "s/a/b/");
        assert_eq!(convert_arg_w("/c/x", false, t), "/c/x");
    }

    #[test]
    fn arg_conv_opt_out() {
        let conv = ArgConv::from_env_pairs([("PATH", "x")]);
        assert!(!conv.is_excluded("/tmp/a"));
        // 默认行为保持不变：Windows 下转换 /tmp 到系统临时目录。
        if IS_WIN {
            let got = conv.convert("/tmp/a");
            assert!(got.ends_with("\\a") && !got.starts_with('/'), "default converts /tmp: {}", got);
        }
        // MSYS_NO_PATHCONV=1 关闭全部转换（大小写不敏感的 Windows 环境变量名）。
        let off = ArgConv::from_env_pairs([("msys_no_pathconv", "1")]);
        assert!(off.is_excluded("/tmp/a"));
        assert_eq!(off.convert("/tmp/a"), "/tmp/a");
        assert_eq!(off.convert("--out=/tmp/a"), "--out=/tmp/a");
        // MSYS_NO_PATHCONV=0 不关闭。
        let zero = ArgConv::from_env_pairs([("MSYS_NO_PATHCONV", "0")]);
        assert!(!zero.is_excluded("/tmp/a"));
        // MSYS2_ARG_CONV_EXCL：* 关闭全部；前缀匹配只豁免命中的参数。
        let all = ArgConv::from_env_pairs([("MSYS2_ARG_CONV_EXCL", "*")]);
        assert!(all.is_excluded("/c/x"));
        let some = ArgConv::from_env_pairs([("MSYS2_ARG_CONV_EXCL", "--remote=;/root")]);
        assert!(some.is_excluded("--remote=/tmp/x"));
        assert!(some.is_excluded("/root/x"));
        assert!(!some.is_excluded("/tmp/x"));
        assert!(!some.is_excluded("--local=/tmp/x"));
    }
    #[test]
    fn norm() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
        assert_eq!(normalize(Path::new("../../a")), PathBuf::from("../../a"));
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/a"));
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("/")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new(".")), PathBuf::from("."));
    }
}

// ------------------------------------------------------------------ cygpath (r4)

/// `cygpath [-u|-w|-m|-a] PATH...` like Git for Windows: -u -> /c/x, -w -> C:\x, -m -> C:/x.
#[inline(never)]
pub fn cygpath(args: &[String], io: &crate::shell::Io) -> i32 {
    let mut mode = 'u';
    let mut abs = false;
    let mut paths = vec![];
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if done {
            paths.push(a.clone());
            continue;
        }
        match a.as_str() {
            "-u" | "--unix" => mode = 'u',
            "-w" | "--windows" => mode = 'w',
            "-m" | "--mixed" => mode = 'm',
            "-a" | "--absolute" => abs = true,
            "-p" | "--path" | "-l" | "--long-name" => {}
            s if s.starts_with("--") => {
                io.err(&format!("cygpath: unrecognized option '{}'\n", s));
                return 1;
            }
            s if s.starts_with('-') && s.len() > 1 => {
                for c in s[1..].chars() {
                    match c {
                        'u' | 'w' | 'm' => mode = c,
                        'a' => abs = true,
                        'p' | 'l' => {}
                        _ => {
                            io.err(&format!("cygpath: invalid option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
            _ => paths.push(a.clone()),
        }
    }
    if paths.is_empty() {
        io.err("cygpath: no path given\n");
        return 1;
    }
    let mut out = String::new();
    for p in paths {
        let mut p = p;
        if abs {
            let cwd = std::env::current_dir().unwrap_or_default();
            p = resolve(&cwd, &p).to_string_lossy().to_string();
        }
        let native = posix_to_native_w(&p, true, None);
        let r = match mode {
            'w' => native.replace('/', "\\"),
            'm' => native.replace('\\', "/"),
            _ => {
                if native.as_bytes().get(1) == Some(&b':') {
                    native_to_posix_w(&native, true)
                } else {
                    p.replace('\\', "/")
                }
            }
        };
        out.push_str(&r);
        out.push('\n');
    }
    io.out(&out);
    0
}
