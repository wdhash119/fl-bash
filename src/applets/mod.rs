//! "Applets": common Unix commands compiled directly into flash-sh (multi-call binary).
//! Most run in-process via `crate::fast::try_run` (zero Windows process-spawn overhead);
//! commands that spawn children or are invoked externally via `FLASH_SH_APPLET=1` enter here.
pub mod awk;
pub mod bc;
pub mod codec;
pub mod deflate;
pub mod diff;
pub mod find;
pub mod fs_meta;
pub mod gz;
pub mod fs_ops;
pub mod grep;
pub mod jq;
pub mod net;
pub mod patch;
pub mod proc_info;
pub mod sed;
pub mod sysinfo;
pub mod small;
pub mod sums;
pub mod sys_ops;
pub mod text;
pub mod text_ops;
pub mod xargs;
pub mod zip_ops;

const BUILTIN_APPLETS: &str = "awk base64 basename bc cat chgrp chmod chown cmp column comm cp cut cygpath date df diff dirname dos2unix du egrep env expand expr fgrep file find fold free gawk grep gunzip gzip head hexdump hostname iconv install join jq ln ls lsof md5sum mkdir mktemp mv nc netstat nl nproc od paste patch pgrep pkill printenv ps readlink realpath rev rm rmdir sed seq sha256sum shuf sleep sort split stat strings tac tail tee timeout touch tr tree uname uniq unix2dos unzip uptime wc whoami xargs xxd yes zcat zip";

/// An applet that needs nothing but the argv, the working directory and the output handles.
pub(crate) type StatelessFn = fn(&[String], &crate::shell::Io, &std::path::Path) -> i32;

/// Applets runnable in-process from both the fast path and the multi-call entry point.
/// Everything dispatched here is stateless by construction, so `is_stateless_applet`,
/// `try_run` and the external `FLASH_SH_APPLET` entry share one list.
pub(crate) const STATELESS_APPLETS: &[(&str, StatelessFn)] = &[
    // File metadata utilities
    ("stat", fs_meta::stat),
    ("chmod", fs_meta::chmod),
    ("chown", fs_meta::chown),
    ("chgrp", fs_meta::chgrp),
    ("install", fs_meta::install),
    ("tree", fs_meta::tree),
    ("file", fs_meta::file_cmd),
    // Text inspection utilities
    ("rev", text_ops::rev),
    ("column", text_ops::column),
    ("strings", text_ops::strings),
    ("hexdump", text_ops::hexdump),
    ("xxd", text_ops::xxd),
    ("dos2unix", text_ops::dos2unix),
    ("unix2dos", text_ops::unix2dos),
    ("bc", bc::bc),
    // Machine, process and network reporting
    ("hostname", sysinfo::hostname),
    ("uptime", sysinfo::uptime),
    ("free", sysinfo::free),
    ("df", sysinfo::df),
    ("ps", proc_info::ps),
    ("pgrep", proc_info::pgrep),
    ("pkill", proc_info::pkill),
    ("lsof", proc_info::lsof),
    ("netstat", net::netstat),
    ("nc", net::nc),
    // Archives, conversions and patches
    ("patch", patch::patch),
    ("gzip", gz::gzip),
    ("gunzip", gz::gunzip),
    ("zcat", gz::zcat),
    ("zip", zip_ops::zip),
    ("unzip", zip_ops::unzip),
    ("iconv", codec::iconv),
];

pub(crate) fn stateless(name: &str) -> Option<StatelessFn> {
    STATELESS_APPLETS.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

/// Applets that only stand in when the real program is not on PATH (a minimal jq must never
/// shadow a real one). `FLASH_SH_JQ=builtin` forces flash-sh's own.
pub fn path_first(name: &str) -> bool {
    name == "jq" && std::env::var_os("FLASH_SH_JQ").map_or(true, |v| v != "builtin")
}

pub fn has(name: &str) -> bool {
    stateless(name).is_some() || matches!(
        name,
        "awk" | "base64" | "basename" | "cat" | "cmp" | "comm" | "cp" | "cut" | "cygpath" | "date"
            | "diff" | "dirname" | "du" | "egrep" | "env" | "expand" | "expr" | "fgrep" | "find" | "fold"
            | "gawk" | "grep" | "head" | "join" | "jq" | "ln" | "ls" | "md5sum" | "mkdir"
            | "mktemp" | "mv" | "nl" | "nproc" | "od" | "paste" | "printenv" | "readlink" | "realpath" | "rm"
            | "rmdir" | "sed" | "seq" | "sha256sum" | "shuf" | "sleep" | "sort" | "split" | "tac"
            | "tail" | "tee" | "timeout" | "touch" | "tr" | "uname" | "uniq" | "wc" | "whoami"
            | "xargs" | "yes"
    )
}

/// Non-generic in-place O(n log n) heapsort: `op(i, j, false)` returns `a[i] < a[j]`,
/// and `op(i, j, true)` swaps `i` and `j`. Lets cold metadata sorts share one ~250 B body
/// instead of ~3 KB of monomorphized `slice::sort_unstable` per element type.
pub fn compact_sort(n: usize, op: &mut dyn FnMut(usize, usize, bool) -> bool) {
    if n < 2 { return; }
    fn sift(mut i: usize, end: usize, op: &mut dyn FnMut(usize, usize, bool) -> bool) {
        loop {
            let mut c = (i << 1) + 1;
            if c >= end { break; }
            if c + 1 < end && op(c, c + 1, false) { c += 1; }
            if op(i, c, false) { op(i, c, true); i = c; } else { break; }
        }
    }
    for start in (0..n / 2).rev() { sift(start, n, op); }
    for end in (1..n).rev() { op(0, end, true); sift(0, end, op); }
}

#[inline]
pub fn sort_cold<T>(s: &mut [T], mut cmp: impl FnMut(&T, &T) -> std::cmp::Ordering) {
    compact_sort(s.len(), &mut |i, j, sw| {
        if sw { s.swap(i, j); false } else { cmp(&s[i], &s[j]) == std::cmp::Ordering::Less }
    });
}

pub fn sort_strs(s: &mut [String]) {
    sort_cold(s, String::cmp);
}

pub fn sort_dir_entries(s: &mut [std::fs::DirEntry]) {
    sort_cold(s, cmp_dir_entry);
}

pub fn names() -> &'static str {
    BUILTIN_APPLETS
}

pub fn cmp_dir_entry(a: &std::fs::DirEntry, b: &std::fs::DirEntry) -> std::cmp::Ordering {
    a.file_name().cmp(&b.file_name())
}

#[cold]
#[inline(never)]
pub fn err_invalid_opt(io: &crate::shell::Io, cmd: &str, c: char) {
    io.errf(format_args!("{}: invalid option -- '{}'\n", cmd, c));
}

#[cold]
#[inline(never)]
pub fn err_invalid_opt_str(io: &crate::shell::Io, cmd: &str, opt: &str) {
    io.errf(format_args!("{}: invalid option '{}'\n", cmd, opt));
}

#[cold]
#[inline(never)]
pub fn err_unrec_opt(io: &crate::shell::Io, cmd: &str, opt: &str) {
    io.errf(format_args!("{}: unrecognized option '{}'\n", cmd, opt));
}

#[cold]
#[inline(never)]
pub fn err_opt_arg(io: &crate::shell::Io, cmd: &str, opt: &str) {
    io.errf(format_args!("{}: option '{}' requires an argument\n", cmd, opt));
}

#[cold]
#[inline(never)]
pub fn err_io(io: &crate::shell::Io, cmd: &str, path: &str, e: &std::io::Error) {
    io.errf(format_args!("{}: {}: {}\n", cmd, path, crate::shell::io_err_text(e)));
}

#[cold]
#[inline(never)]
pub fn err_msg(io: &crate::shell::Io, cmd: &str, msg: &str) {
    io.errf(format_args!("{}: {}\n", cmd, msg));
}

#[cold]
#[inline(never)]
pub fn err_extra(io: &crate::shell::Io, cmd: &str, arg: &str) {
    io.errf(format_args!("{}: extra operand '{}'\n", cmd, arg));
}

#[cold]
#[inline(never)]
pub fn err_path_msg(io: &crate::shell::Io, cmd: &str, path: &str, msg: &str) {
    io.errf(format_args!("{}: {}: {}\n", cmd, path, msg));
}

#[cold]
#[inline(never)]
pub fn err_val(io: &crate::shell::Io, cmd: &str, what: &str, val: &str) {
    io.errf(format_args!("{}: {} '{}'\n", cmd, what, val));
}

#[cold]
#[inline(never)]
pub fn err_arg_for(io: &crate::shell::Io, cmd: &str, val: &str, opt: &str) {
    io.errf(format_args!("{}: invalid argument '{}' for '{}'\n", cmd, val, opt));
}

fn env_locale_cat(cat: &str) -> Option<String> {
    for k in ["LC_ALL", cat, "LANG"] {
        if let Ok(v) = std::env::var(k) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

pub fn env_applet_ctx(name: &str) -> Option<String> {
    if matches!(name, "date" | "touch") {
        std::env::var("TZ").ok()
    } else if name == "du" {
        ["DU_BLOCK_SIZE", "BLOCK_SIZE", "BLOCKSIZE"].iter().find_map(|k| std::env::var(k).ok())
    } else if name == "wc" {
        let c = text::is_c_locale_env();
        let p = std::env::var_os("POSIXLY_CORRECT").is_some();
        match (c, p) {
            (true, true) => Some("CP".to_string()),
            (true, false) => Some("C".to_string()),
            (false, true) => Some("P".to_string()),
            (false, false) => None,
        }
    } else if name == "uniq" {
        text::uniq_locale_ctx(env_locale_cat("LC_CTYPE").as_deref())
    } else if name == "seq" {
        if text::is_comma_decimal_locale(env_locale_cat("LC_NUMERIC").as_deref()) { Some(",".to_string()) } else { None }
    } else if name == "sort" {
        text::sort_numeric_ctx(env_locale_cat("LC_NUMERIC").as_deref())
    } else if name == "comm" {
        match env_locale_cat("LC_COLLATE").as_deref() {
            None | Some("C") | Some("POSIX") | Some("C.UTF-8") | Some("C.utf8") => None,
            Some(s) => Some(s.to_string()),
        }
    } else if name == "find" {
        let c = text::is_c_locale_env();
        let tz = std::env::var("TZ").ok();
        match (c, tz) {
            (false, None) => None,
            (c, tz) => Some(format!("{}\0{}", if c { "C" } else { "" }, tz.unwrap_or_default())),
        }
    } else if matches!(name, "sed" | "expr" | "cut" | "nl" | "expand" | "join" | "cmp") && text::is_c_locale_env() {
        Some("C".to_string())
    } else if name == "ls" {
        let p = std::env::var_os("POSIXLY_CORRECT").is_some();
        let tz = std::env::var("TZ").ok();
        match (p, tz) {
            (false, None) => None,
            (p, tz) => Some(format!("{}\0{}", if p { "P" } else { "" }, tz.unwrap_or_default())),
        }
    } else if matches!(name, "basename" | "dirname") && std::env::var_os("POSIXLY_CORRECT").is_some() {
        Some("P".to_string())
    } else if name == "nproc" {
        let num = std::env::var("OMP_NUM_THREADS").unwrap_or_default();
        let lim = std::env::var("OMP_THREAD_LIMIT").unwrap_or_default();
        Some(format!("{}\0{}", num, lim))
    } else {
        None
    }
}

/// Entry point in the applet process. `args[0]` is the applet name.
pub fn run(args: Vec<String>) -> i32 {
    let name = args[0].as_str();
    let io = crate::shell::Io::from_std();
    let cwd = std::env::current_dir().unwrap_or_default();
    let tz = env_applet_ctx(name);
    if let Some(code) = crate::fast::try_run_stateless(&args, &cwd, tz.as_deref(), &io) {
        return code;
    }
    let rest = &args[1..];
    match name {
        "sed" => sed::run_with_locale(rest.to_vec(), &io, cwd, tz.as_deref() == Some("C")),
        "awk" | "gawk" => awk::main(rest.to_vec()),
        "find" => find::main(rest.to_vec()),
        "xargs" => xargs::main(rest.to_vec()),
        "jq" => jq::main(rest.to_vec()),
        "timeout" => {
            crate::proc::init_applet_tree();
            let mut sh = crate::shell::Shell::new("timeout", vec![]);
            crate::timeout::run(&mut sh, &args, &[], &io)
        }
        "sleep" => sys_ops::sleep_cmd(rest, &io),
        "env" => sys_ops::env_main(rest, &io),
        "printenv" => sys_ops::printenv_main(rest, &io),
        _ => {
            eprintln!("flash-sh: {}: no such applet", name);
            127
        }
    }
}
