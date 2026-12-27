//! POSIX-style paths (`/c/Users/x`, `~`, `/tmp`, `/dev/null`) <-> native Windows paths (`C:\Users\x`).
//! On Linux everything is the identity. The `*_w` variants take an explicit `win` flag so the
//! Windows rules can be unit-tested on any OS.
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub const IS_WIN: bool = cfg!(windows);

#[cfg(windows)]
use windows_sys::Win32::Globalization::{
    GetACP, GetOEMCP, MultiByteToWideChar, CP_UTF8, MB_ERR_INVALID_CHARS,
};
#[cfg(windows)]
use windows_sys::Win32::System::Console::GetConsoleOutputCP;

/// Filter and deduplicate candidate Windows codepages, skipping 0 (invalid/no console) and 65001 (UTF-8).
#[cfg(windows)]
fn collect_codepages(raw: [u32; 3]) -> ([u32; 3], usize) {
    let mut out = [0u32; 3];
    let mut len = 0usize;
    for cp in raw {
        if cp != 0 && cp != CP_UTF8 && !out[..len].contains(&cp) {
            out[len] = cp;
            len += 1;
        }
    }
    (out, len)
}

/// Active non-UTF-8 Windows system codepages in priority order:
/// active console output codepage (e.g. `chcp` / `cmd.exe`), OEM codepage, then ANSI codepage.
#[cfg(windows)]
fn system_codepages() -> ([u32; 3], usize) {
    // SAFETY: parameterless kernel32 getters with no preconditions.
    let (con, oem, acp) = unsafe { (GetConsoleOutputCP(), GetOEMCP(), GetACP()) };
    collect_codepages([con, oem, acp])
}

/// Strictly decode `bytes` under Windows codepage `cp` using `MB_ERR_INVALID_CHARS`.
/// Rejects codepage 0, UTF-8 (65001), embedded NUL bytes, and any invalid byte sequence
/// without substituting U+FFFD.
#[cfg(windows)]
fn decode_bytes_with_codepage(cp: u32, bytes: &[u8]) -> Option<String> {
    if cp == 0 || cp == CP_UTF8 || bytes.contains(&0) {
        return None;
    }
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; null output with 0 length queries size.
    let needed = unsafe {
        MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `bytes` and `wide` have exact valid lengths `len` and `needed`.
    let written = unsafe {
        MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
    };
    if written <= 0 || written > needed {
        return None;
    }
    wide.truncate(written as usize);
    if wide.contains(&0) {
        return None;
    }
    String::from_utf16(&wide).ok()
}

/// Decode a tunneled path string under Windows codepage `cp`.
/// Splits only on `/` (`0x2F`, which is never a lead or trail byte in any Windows DBCS codepage)
/// so UTF-8 directory prefixes like `/tmp/测试/<cp936-file>` stay intact while preserving `\`
/// (`0x5C`, which can be a DBCS trail byte such as GBK `0x81 0x5C`).
/// Fails atomically (`None`) if any raw-byte segment is invalid under `cp` or contains NUL.
#[cfg(windows)]
fn decode_segments_with_codepage(cp: u32, s: &str) -> Option<String> {
    if s.as_bytes().contains(&0) {
        return None;
    }
    if !s.contains('/') {
        let raw = crate::shell::decode_raw_bytes(s);
        return decode_bytes_with_codepage(cp, &raw);
    }
    let mut out = String::with_capacity(s.len());
    for (i, seg) in s.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        if !crate::shell::has_raw_tunnel(seg) {
            out.push_str(seg);
        } else if !crate::shell::has_raw_bytes(seg) {
            let raw = crate::shell::decode_raw_bytes(seg);
            out.push_str(std::str::from_utf8(&raw).ok()?);
        } else {
            let raw = crate::shell::decode_raw_bytes(seg);
            out.push_str(&decode_bytes_with_codepage(cp, &raw)?);
        }
    }
    Some(out)
}

/// Decode raw-byte tunnel sentinels at the filesystem boundary:
/// - Fast path: strings without any tunnel sentinel are returned untouched (valid UTF-8 is never reinterpreted).
/// - Escaped literal PUA-B (`!has_raw_bytes`): unescaped back to exact UTF-8.
/// - Unescaped raw bytes (`has_raw_bytes`) on Windows: strictly decoded using active system codepages;
///   if all codepages reject the bytes, returns `s` unchanged so lookups fail cleanly without U+FFFD.
fn decode_native_path(s: &str) -> Cow<'_, str> {
    if !crate::shell::has_raw_tunnel(s) {
        return Cow::Borrowed(s);
    }
    if !crate::shell::has_raw_bytes(s) {
        let raw = crate::shell::decode_raw_bytes(s);
        return match std::str::from_utf8(&raw) {
            Ok(u) => Cow::Owned(u.to_owned()),
            Err(_) => Cow::Borrowed(s),
        };
    }
    #[cfg(windows)]
    {
        let (cps, n_cps) = system_codepages();
        for &cp in &cps[..n_cps] {
            if let Some(dec) = decode_segments_with_codepage(cp, s) {
                return Cow::Owned(dec);
            }
        }
    }
    Cow::Borrowed(s)
}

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
    let decoded = decode_native_path(s);
    posix_to_native_w(&decoded, IS_WIN, None)
}

/// Decode shell raw-byte tunnel sentinels (Windows CP936/system codepage & escaped PUA-B)
/// once without rewriting POSIX drive prefixes (`/c/...`, `/tmp/...`).
/// Strings returned by `decode_path` must NOT be passed back to `path::resolve` (which would
/// interpret literal PUA-B as raw bytes); use `resolve_decoded` or `Path::join` instead.
pub fn decode_path(s: &str) -> Cow<'_, str> {
    decode_native_path(s)
}

/// Resolve an already-decoded (non-tunneled) path string against `cwd`.
pub fn resolve_decoded(cwd: &Path, decoded: &str) -> PathBuf {
    let n = posix_to_native_w(decoded, IS_WIN, None);
    resolve_native(cwd, &n)
}

/// Decode a shell-tunneled path string to raw bytes and normalize Windows `\` path separators
/// to `/` without splitting Windows DBCS trail byte `0x5C` (such as GBK `0x81 0x5C` = `乗`).
pub fn raw_path_with_slashes(s: &str) -> Vec<u8> {
    let raw = crate::shell::decode_raw_bytes(s);
    if !IS_WIN {
        return raw.into_owned();
    }
    if !crate::shell::has_raw_bytes(s) {
        let mut v = raw.into_owned();
        for b in &mut v {
            if *b == b'\\' {
                *b = b'/';
            }
        }
        return v;
    }
    #[cfg(windows)]
    {
        let (cps, n_cps) = system_codepages();
        let cps = &cps[..n_cps];
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] >= 0x80
                && i + 1 < raw.len()
                && cps.iter().any(|&cp| {
                    decode_bytes_with_codepage(cp, &raw[i..i + 2])
                        .is_some_and(|u| u.chars().count() == 1)
                })
            {
                out.push(raw[i]);
                out.push(raw[i + 1]);
                i += 2;
            } else if raw[i] == b'\\' {
                out.push(b'/');
                i += 1;
            } else {
                out.push(raw[i]);
                i += 1;
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

/// Join a shell-tunneled relative filename/subpath onto an already-resolved directory `dir`,
/// decoding CP936 bytes (with multi-codepage existence probing on Windows) and unescaping PUA-B.
pub fn join_raw(dir: &Path, rel: &str) -> PathBuf {
    if !crate::shell::has_raw_tunnel(rel) {
        return dir.join(rel);
    }
    if !crate::shell::has_raw_bytes(rel) {
        let raw = crate::shell::decode_raw_bytes(rel);
        return match std::str::from_utf8(&raw) {
            Ok(u) => dir.join(u),
            Err(_) => dir.join(rel),
        };
    }
    #[cfg(windows)]
    {
        let (cps, n_cps) = system_codepages();
        let cps = &cps[..n_cps];
        let mut first_valid: Option<PathBuf> = None;
        for &cp in cps {
            if let Some(dec) = decode_segments_with_codepage(cp, rel) {
                let cand = dir.join(&dec);
                if cps.len() <= 1 || std::fs::symlink_metadata(&cand).is_ok() {
                    return cand;
                }
                if first_valid.is_none() {
                    first_valid = Some(cand);
                }
            }
        }
        if let Some(p) = first_valid {
            return p;
        }
    }
    dir.join(rel)
}

pub fn to_posix(p: &Path) -> String {
    native_to_posix_w(&p.to_string_lossy(), IS_WIN)
}

#[cfg(windows)]
fn has_win_trailing_space_or_dot(p: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    p.components().any(|c| match c {
        std::path::Component::Normal(s) => s
            .encode_wide()
            .last()
            .is_some_and(|u| u == b' ' as u16 || u == b'.' as u16),
        _ => false,
    })
}

/// On Windows, normal Win32 APIs silently strip trailing spaces and dots from path components
/// (so `rm 'a '` or `rm a.` would delete `a`, and `rm -rf d.` would delete `d`).
/// When any normal component ends with `' '` or `'.'` (excluding `.` and `..`), switch to an
/// exact `\\?\` verbatim path after lexically normalizing `.` / `..` so NTFS addresses the exact name.
#[cfg(windows)]
pub fn win_verbatim_if_trailing(p: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};
    if !has_win_trailing_space_or_dot(&p) {
        return p;
    }
    let norm = normalize(&p);
    let mut comps = norm.components();
    let Some(Component::Prefix(pr)) = comps.next() else {
        return p;
    };
    let mut out = OsString::new();
    match pr.kind() {
        Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) | Prefix::DeviceNS(_) => {
            return norm;
        }
        Prefix::Disk(d) => {
            if !matches!(comps.next(), Some(Component::RootDir)) {
                return p;
            }
            out.push(r"\\?\");
            out.push(format!("{}:\\", d as char));
        }
        Prefix::UNC(server, share) => {
            let _ = matches!(comps.next(), Some(Component::RootDir));
            out.push(r"\\?\UNC\");
            out.push(server);
            out.push(r"\");
            out.push(share);
        }
    }
    let mut first = true;
    for c in comps {
        if let Component::Normal(seg) = c {
            if !first || !out.to_string_lossy().ends_with('\\') {
                out.push(r"\");
            }
            out.push(seg);
            first = false;
        }
    }
    PathBuf::from(out)
}

#[cfg(not(windows))]
#[inline]
pub fn win_verbatim_if_trailing(p: PathBuf) -> PathBuf {
    p
}

fn resolve_native(cwd: &Path, n: &str) -> PathBuf {
    // POSIX 4.13: an empty pathname shall never resolve to `cwd`; return an empty PathBuf
    // so filesystem syscalls consistently fail with ENOENT (`No such file or directory`).
    if n.is_empty() {
        return PathBuf::new();
    }
    let p = Path::new(n);
    let out = if p.is_absolute() || n == "NUL" {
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
    };
    win_verbatim_if_trailing(out)
}

#[cfg(windows)]
fn resolve_win_raw(cwd: &Path, s: &str) -> PathBuf {
    let (cps, n_cps) = system_codepages();
    let cps = &cps[..n_cps];
    let has_mixed_non_ascii_seg = s.contains('/')
        && s.split('/').any(|seg| !seg.is_ascii() && !crate::shell::has_raw_bytes(seg));
    let need_probe = cps.len() > 1 || has_mixed_non_ascii_seg;
    let mut first_valid: Option<PathBuf> = None;
    for &cp in cps {
        if let Some(dec) = decode_segments_with_codepage(cp, s) {
            let nat = posix_to_native_w(&dec, true, None);
            let cand = resolve_native(cwd, &nat);
            if !need_probe {
                return cand;
            }
            if std::fs::symlink_metadata(&cand).is_ok() {
                return cand;
            }
            if first_valid.is_none() {
                first_valid = Some(cand);
            }
        }
        if has_mixed_non_ascii_seg {
            let raw = crate::shell::decode_raw_bytes(s);
            if let Some(dec) = decode_bytes_with_codepage(cp, &raw) {
                let nat = posix_to_native_w(&dec, true, None);
                let cand = resolve_native(cwd, &nat);
                if std::fs::symlink_metadata(&cand).is_ok() {
                    return cand;
                }
                if first_valid.is_none() {
                    first_valid = Some(cand);
                }
            }
        }
    }
    first_valid.unwrap_or_else(|| {
        let n = posix_to_native_w(s, true, None);
        resolve_native(cwd, &n)
    })
}

/// Resolve a user-supplied path against the shell's current directory.
pub fn resolve(cwd: &Path, s: &str) -> PathBuf {
    if !crate::shell::has_raw_tunnel(s) {
        let n = posix_to_native_w(s, IS_WIN, None);
        return resolve_native(cwd, &n);
    }
    #[cfg(windows)]
    if crate::shell::has_raw_bytes(s) {
        return resolve_win_raw(cwd, s);
    }
    let n = to_native(s);
    resolve_native(cwd, &n)
}

fn looks_posix_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/')
        || s == "/dev/null"
        || s == "/tmp"
        || s.starts_with("/tmp/")
}

fn convert_path_list_w(s: &str, win: bool, tmp: Option<&str>) -> Option<String> {
    if !win || !s.contains(':') {
        return None;
    }
    let mut out = String::new();
    let mut count = 0usize;
    for seg in s.split(':') {
        if seg.is_empty() || !looks_posix_path(seg) {
            return None;
        }
        if count > 0 {
            out.push(';');
        }
        out.push_str(&posix_to_native_w(seg, win, tmp));
        count += 1;
    }
    (count >= 2).then_some(out)
}

/// True when MSYS-style path conversion is disabled by `MSYS_NO_PATHCONV` or `MSYS2_ARG_CONV_EXCL`.
pub fn arg_conv_excluded(arg: &str, no_pathconv: bool, excl: Option<&str>) -> bool {
    if no_pathconv {
        return true;
    }
    if let Some(ex) = excl {
        for tok in ex.split(';') {
            let pat = tok.trim();
            if pat.is_empty() {
                continue;
            }
            // `*` disables conversion for every argument; a trailing `*` is accepted
            // as a prefix glob (e.g. `--remote=*`), matching Git Bash's MSYS2_ARG_CONV_EXCL.
            if pat == "*" {
                return true;
            }
            let prefix = pat.strip_suffix('*').unwrap_or(pat);
            if arg.starts_with(prefix) {
                return true;
            }
        }
    }
    false
}

/// True when an env value for `MSYS_NO_PATHCONV` disables POSIX-to-Windows conversion.
pub fn is_no_pathconv(val: Option<&str>) -> bool {
    matches!(val, Some(v) if !v.is_empty() && v != "0")
}

/// Convert command arguments for a native Windows program: only args that clearly
/// are POSIX drive paths, colon-separated POSIX drive path lists (`/c/a:/d/b`), or
/// `--opt=/c/...` are converted; everything else is passed as is.
fn convert_arg_w(a: &str, win: bool, tmp: Option<&str>) -> String {
    if !win {
        return a.to_string();
    }
    if let Some(list) = convert_path_list_w(a, win, tmp) {
        return list;
    }
    if !a.contains(':') && looks_posix_path(a) {
        return posix_to_native_w(a, win, tmp);
    }
    // MSYS convention: `cmd //c dir` -> `/c`; a leading double slash escapes the conversion
    if a.len() > 2 && a.starts_with("//") && !a[2..].contains('/') {
        return a[1..].to_string();
    }
    if a.starts_with('-') {
        if let Some(eq) = a.find('=') {
            let (k, v) = a.split_at(eq + 1);
            if let Some(list) = convert_path_list_w(v, win, tmp) {
                return format!("{}{}", k, list);
            }
            if !v.contains(':') && looks_posix_path(v) {
                return format!("{}{}", k, posix_to_native_w(v, win, tmp));
            }
        }
    }
    a.to_string()
}

pub fn convert_arg_with_env(a: &str, no_pathconv: bool, excl: Option<&str>) -> String {
    if !IS_WIN || arg_conv_excluded(a, no_pathconv, excl) {
        return a.to_string();
    }
    convert_arg_w(a, true, None)
}

/// Strictly convert POSIX drive/tmp paths (and colon-separated lists of them) inside an
/// environment variable value passed to an external native Windows program.
pub fn convert_env_val_with_env(k: &str, v: &str, no_pathconv: bool, excl: Option<&str>) -> String {
    if !IS_WIN || no_pathconv || v.is_empty() || arg_conv_excluded(v, false, excl) {
        return v.to_string();
    }
    if k.eq_ignore_ascii_case("PATH")
        || k.eq_ignore_ascii_case("PWD")
        || k.eq_ignore_ascii_case("OLDPWD")
        || k.eq_ignore_ascii_case("HOME")
        || k.eq_ignore_ascii_case("SHLVL")
        || k.eq_ignore_ascii_case("TERM")
        || k.eq_ignore_ascii_case("TZ")
        || k.eq_ignore_ascii_case("LANG")
        || k.to_ascii_uppercase().starts_with("LC_")
        || k.to_ascii_uppercase().starts_with("MSYS")
        || k.to_ascii_uppercase().starts_with("FLASH_SH_")
    {
        return v.to_string();
    }
    if let Some(list) = convert_path_list_w(v, true, None) {
        return list;
    }
    if !v.contains(':') && looks_posix_path(v) {
        return posix_to_native_w(v, true, None);
    }
    v.to_string()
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
        assert_eq!(convert_arg_w("/c/a:/d/b", true, t), r"C:\a;D:\b");
        assert_eq!(convert_arg_w("--path=/c/a:/d/b", true, t), r"--path=C:\a;D:\b");
        assert_eq!(convert_arg_w("/c/src:/app", true, t), "/c/src:/app");
        assert!(arg_conv_excluded("/c/a", true, None));
        assert!(arg_conv_excluded("/c/a", false, Some("*")));
        assert!(arg_conv_excluded("/c/a", false, Some("/d;/c")));
        assert!(!arg_conv_excluded("/c/a", false, Some("/d")));
    }

    #[test]
    fn arg_conv_opt_out() {
        assert!(!arg_conv_excluded("/tmp/a", false, None));
        // 默认行为保持不变：Windows 下转换 /tmp 到系统临时目录。
        if IS_WIN {
            let got = convert_arg_with_env("/tmp/a", false, None);
            assert!(got.ends_with("\\a") && !got.starts_with('/'), "default converts /tmp: {}", got);
        }
        // MSYS_NO_PATHCONV=1 关闭全部转换；=0 或空值不关闭。
        assert!(is_no_pathconv(Some("1")));
        assert!(!is_no_pathconv(Some("0")));
        assert!(!is_no_pathconv(Some("")));
        assert!(!is_no_pathconv(None));
        assert!(arg_conv_excluded("/tmp/a", true, None));
        assert_eq!(convert_arg_with_env("/tmp/a", true, None), "/tmp/a");
        assert_eq!(convert_arg_with_env("--out=/tmp/a", true, None), "--out=/tmp/a");
        // MSYS2_ARG_CONV_EXCL：* 关闭全部；前缀（含尾随 * 通配）只豁免命中的参数。
        assert!(arg_conv_excluded("/c/x", false, Some("*")));
        let ex = Some("--remote=;/root");
        assert!(arg_conv_excluded("--remote=/tmp/x", false, ex));
        assert!(arg_conv_excluded("/root/x", false, ex));
        assert!(!arg_conv_excluded("/tmp/x", false, ex));
        assert!(!arg_conv_excluded("--local=/tmp/x", false, ex));
        let glob = Some("--remote=*; /root ;");
        assert!(arg_conv_excluded("--remote=/tmp/x", false, glob));
        assert!(arg_conv_excluded("/root/x", false, glob));
        assert!(!arg_conv_excluded("--remotex=/tmp/x", false, Some("--remote=*")));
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
    #[test]
    fn literal_pua_and_utf8_paths() {
        assert_eq!(decode_native_path("合并.txt").as_ref(), "合并.txt");
        let lit_pua = crate::shell::encode_raw_bytes("\u{10FF80}.txt".as_bytes());
        assert!(!crate::shell::has_raw_bytes(&lit_pua));
        assert_eq!(decode_native_path(&lit_pua).as_ref(), "\u{10FF80}.txt");
        let lit_esc = crate::shell::encode_raw_bytes("\u{10FF7F}.txt".as_bytes());
        assert!(!crate::shell::has_raw_bytes(&lit_esc));
        assert_eq!(decode_native_path(&lit_esc).as_ref(), "\u{10FF7F}.txt");
        // convert_arg must leave raw-byte arguments intact (no codepage rewriting).
        let raw_cp936 = crate::shell::encode_raw_bytes(b"\xba\xcf\xb2\xa2.txt");
        assert_eq!(convert_arg_w(&raw_cp936, true, Some("T")), raw_cp936);
    }
    #[cfg(windows)]
    #[test]
    fn win_cp936_decode_strict() {
        assert_eq!(decode_bytes_with_codepage(936, b"\xba\xcf\xb2\xa2.txt").as_deref(), Some("合并.txt"));
        assert_eq!(decode_bytes_with_codepage(936, b"\xba\xcf \xb2\xa2.txt").as_deref(), Some("合 并.txt"));
        assert_eq!(decode_bytes_with_codepage(936, b"/c/dir/\xba\xcf\xb2\xa2.txt").as_deref(), Some("/c/dir/合并.txt"));
        // DBCS character whose trail byte is 0x5C ('\'): GBK 0x81 0x5C = U+4E57 ('乘').
        assert_eq!(decode_bytes_with_codepage(936, b"\x81\\a.txt").as_deref(), Some("\u{4E57}a.txt"));
        assert_eq!(decode_bytes_with_codepage(936, b"").as_deref(), Some(""));
        // Invalid / truncated / embedded NUL / disallowed codepages must fail strictly.
        assert_eq!(decode_bytes_with_codepage(936, b"\xba"), None);
        assert_eq!(decode_bytes_with_codepage(936, b"\xff\xfe"), None);
        assert_eq!(decode_bytes_with_codepage(936, b"\xba\xcf\x00.txt"), None);
        assert_eq!(decode_bytes_with_codepage(936, b"a\x00b"), None);
        assert_eq!(decode_bytes_with_codepage(0, b"abc"), None);
        assert_eq!(decode_bytes_with_codepage(65001, b"abc"), None);
    }
    #[cfg(windows)]
    #[test]
    fn win_cp936_segments_and_posix() {
        let enc = crate::shell::encode_raw_bytes(b"\xba\xcf\xb2\xa2.txt");
        assert!(crate::shell::has_raw_tunnel(&enc));
        assert!(crate::shell::has_raw_bytes(&enc));
        assert_eq!(decode_segments_with_codepage(936, &enc).as_deref(), Some("合并.txt"));

        let posix_drive = crate::shell::encode_raw_bytes(b"/c/dir/\xba\xcf\xb2\xa2.txt");
        let dec = decode_segments_with_codepage(936, &posix_drive).unwrap();
        assert_eq!(posix_to_native_w(&dec, true, None), r"C:\dir\合并.txt");

        let posix_tmp = crate::shell::encode_raw_bytes(b"/tmp/\xba\xcf\xb2\xa2.txt");
        let dec_tmp = decode_segments_with_codepage(936, &posix_tmp).unwrap();
        assert_eq!(posix_to_native_w(&dec_tmp, true, Some(r"C:\Temp")), r"C:\Temp\合并.txt");

        // Mixed UTF-8 directory prefix + CP936 leaf stays lossless on both sides.
        let mixed = format!("/tmp/测试/{}", enc);
        assert_eq!(decode_segments_with_codepage(936, &mixed).as_deref(), Some("/tmp/测试/合并.txt"));

        // DBCS 0x5C trail byte after POSIX slash survives intact.
        let slash_trail = crate::shell::encode_raw_bytes(b"/c/dir/\x81\\a.txt");
        let dec_trail = decode_segments_with_codepage(936, &slash_trail).unwrap();
        assert_eq!(posix_to_native_w(&dec_trail, true, None), "C:\\dir\\\u{4E57}a.txt");

        // Invalid raw segment or embedded NUL fails atomically.
        let bad_seg = format!("/tmp/测试/{}", crate::shell::encode_raw_bytes(b"\xff\xfe"));
        assert_eq!(decode_segments_with_codepage(936, &bad_seg), None);
        assert_eq!(decode_segments_with_codepage(936, &format!("a\0/{}", enc)), None);
    }
    #[cfg(windows)]
    #[test]
    fn win_codepage_collection() {
        assert_eq!(collect_codepages([936, 936, 936]), ([936, 0, 0], 1));
        assert_eq!(collect_codepages([65001, 936, 936]), ([936, 0, 0], 1));
        assert_eq!(collect_codepages([0, 437, 1252]), ([437, 1252, 0], 2));
        assert_eq!(collect_codepages([936, 437, 1252]), ([936, 437, 1252], 3));
        assert_eq!(collect_codepages([0, 65001, 65001]), ([0, 0, 0], 0));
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
        } else if IS_WIN && crate::shell::has_raw_tunnel(&p) {
            p = decode_native_path(&p).into_owned();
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
