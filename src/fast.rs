//! In-process fast paths for built-in applets: avoids Windows process-spawn latency (~15-20 ms
//! per command) by executing applets directly on the current thread (pipeline stages already run
//! on dedicated threads). `sleep`, `xargs`, `find -exec`, and `env CMD` spawn child processes
//! so Job Object termination and external environment isolation work as expected.
use crate::applets::{fs_ops, small, sys_ops, text};
use crate::shell::{Io, Shell};
use std::path::Path;

pub fn enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FLASH_SH_NO_INPROC").is_none())
}

fn awk_needs_shell_env(args: &[String]) -> bool {
    args.iter().any(|a| {
        a.contains("ENVIRON")
            || a.contains("system")
            || a.contains('|')
            || a == "-f"
            || a.starts_with("-f")
            || a == "--file"
            || a.starts_with("--file=")
    })
}

fn jq_needs_shell_env(args: &[String]) -> bool {
    args.iter().any(|a| {
        a.contains("ENV") || a == "-f" || a == "--from-file" || a.starts_with("--from-file=")
    })
}

fn find_needs_subprocess(args: &[String]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir" | "-newer"))
}

fn sed_needs_shell_env(args: &[String]) -> bool {
    let mut has_explicit_script = false;
    let mut first_non_opt: Option<&str> = None;
    let mut opts_done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !opts_done && a == "--" {
            opts_done = true;
            i += 1;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            if a == "--file" || a.starts_with("--file=") {
                return true;
            }
            if a == "--expression" {
                has_explicit_script = true;
                i += 1;
                if args.get(i).is_some_and(|s| s.contains('e')) {
                    return true;
                }
                i += 1;
                continue;
            }
            if let Some(s) = a.strip_prefix("--expression=") {
                has_explicit_script = true;
                if s.contains('e') {
                    return true;
                }
                i += 1;
                continue;
            }
            if !a.starts_with("--") {
                let bytes = a.as_bytes();
                let mut k = 1;
                while k < bytes.len() {
                    match bytes[k] {
                        b'f' => return true,
                        b'e' => {
                            has_explicit_script = true;
                            if k + 1 < bytes.len() {
                                if a[k + 1..].contains('e') {
                                    return true;
                                }
                            } else {
                                i += 1;
                                if args.get(i).is_some_and(|s| s.contains('e')) {
                                    return true;
                                }
                            }
                            break;
                        }
                        b'i' => break,
                        _ => {}
                    }
                    k += 1;
                }
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }
        if first_non_opt.is_none() {
            first_non_opt = Some(a);
        }
        i += 1;
    }
    !has_explicit_script && first_non_opt.is_some_and(|s| s.contains('e'))
}

/// True if `argv[0]` with `args` can execute completely statelessly (needs only `cwd`, optional
/// `TZ`, and `&Io` — no `&Shell` clone needed for pipeline stages).
pub fn is_stateless_applet(name: &str, args: &[String]) -> bool {
    match name {
        "cat" | "head" | "tail" | "wc" | "sort" | "uniq" | "cut" | "tr" | "tee" | "tac" | "paste"
        | "comm" | "nl" | "fold" | "expand" | "join" | "split" | "shuf" | "base64" | "od" | "seq" | "expr"
        | "basename" | "dirname" | "yes" | "mkdir" | "rm" | "rmdir" | "cp" | "mv" | "touch"
        | "ls" | "ln" | "readlink" | "realpath" | "mktemp" | "du" | "date" | "uname" | "whoami"
        | "grep" | "egrep" | "fgrep" | "diff" | "cygpath" | "md5sum"
        | "sha256sum" | "nproc" | "cmp" | "stat" | "chmod" | "chown" | "chgrp"
        | "install" | "tree" | "file" | "rev" | "column" | "strings" | "hexdump" | "xxd"
        | "dos2unix" | "unix2dos" | "bc"
        | "hostname" | "uptime" | "free" | "df" | "ps" | "pgrep" | "pkill" | "lsof" | "netstat" | "nc"
        | "patch" | "gzip" | "gunzip" | "zcat" | "zip" | "unzip" | "iconv" => true,
        "sed" => !sed_needs_shell_env(args),
        "awk" | "gawk" => !awk_needs_shell_env(args),
        "jq" => !jq_needs_shell_env(args),
        "find" => !find_needs_subprocess(args),
        "xargs" => crate::applets::xargs::is_inproc_eligible(args),
        _ => false,
    }
}

/// Run a stateless built-in applet without needing a `&Shell` reference.
pub fn try_run_stateless(argv: &[String], cwd: &Path, tz: Option<&str>, io: &Io) -> Option<i32> {
    let args = &argv[1..];
    // every applet listed in `applets::STATELESS_APPLETS` is stateless by construction
    if let Some(f) = crate::applets::stateless(argv[0].as_str()) {
        return Some(f(args, io, cwd));
    }
    match argv[0].as_str() {
        // Text utilities
        "cat" => Some(text::cat(args, io, cwd)),
        "head" => Some(text::head(args, io, cwd)),
        "tail" => Some(text::tail(args, io, cwd)),
        "wc" => Some(text::wc_with_ctx(args, io, cwd, tz)),
        "sort" => Some(text::sort_with_ctx(args, io, cwd, tz)),
        "uniq" => Some(text::uniq_with_ctx(args, io, cwd, tz)),
        "cut" => Some(text::cut_with_locale(args, io, cwd, tz == Some("C"))),
        "tr" => Some(text::tr(args, io)),
        "tee" => Some(text::tee(args, io, cwd)),
        "tac" => Some(text::tac(args, io, cwd)),
        "paste" => Some(text::paste(args, io, cwd)),
        "comm" => Some(text::comm_with_locale(args, io, cwd, tz)),
        "nl" => Some(text::nl_with_locale(args, io, cwd, tz == Some("C"))),
        "fold" => Some(text::fold(args, io, cwd)),
        "expand" => Some(text::expand_with_locale(args, io, cwd, tz == Some("C"))),
        "join" => Some(text::join_with_locale(args, io, cwd, tz == Some("C"))),
        "split" => Some(text::split(args, io, cwd)),
        "shuf" => Some(text::shuf(args, io, cwd)),
        "base64" => Some(text::base64(args, io, cwd)),
        "od" => Some(text::od(args, io, cwd)),
        "seq" => Some(text::seq_with_locale(args, io, tz == Some(","))),
        "expr" => Some(text::expr_with_locale(args, io, tz == Some("C"))),
        "basename" => Some(text::basename_with_posix(args, io, tz == Some("P"))),
        "dirname" => Some(text::dirname_with_posix(args, io, tz == Some("P"))),
        "yes" => Some(text::yes(args, io)),
        // Filesystem utilities
        "mkdir" => Some(fs_ops::mkdir(args, io, cwd)),
        "rm" => Some(fs_ops::rm(args, io, cwd)),
        "rmdir" => Some(fs_ops::rmdir(args, io, cwd)),
        "cp" => Some(fs_ops::cp_with_ctx(args, io, cwd, tz)),
        "mv" => Some(fs_ops::mv_with_ctx(args, io, cwd, tz)),
        "touch" => Some(fs_ops::touch_with_tz(args, io, cwd, tz)),
        "ls" => Some(fs_ops::ls_with_ctx(args, io, cwd, tz)),
        "ln" => Some(fs_ops::ln(args, io, cwd)),
        "readlink" => Some(fs_ops::readlink(args, io, cwd)),
        "realpath" => Some(fs_ops::realpath(args, io, cwd)),
        "mktemp" => Some(fs_ops::mktemp(args, io, cwd)),
        "du" => Some(fs_ops::du_with_block_env(args, io, cwd, tz)),
        // System & time utilities
        "date" => Some(sys_ops::date(args, io, cwd, tz)),
        "uname" => Some(sys_ops::uname(args, io)),
        "whoami" => Some(sys_ops::whoami(args, io)),
        // Specialized applets
        "sed" if !sed_needs_shell_env(args) => Some(crate::applets::sed::run_with_locale(args.to_vec(), io, cwd.to_path_buf(), tz == Some("C"))),
        "grep" | "egrep" | "fgrep" => {
            let mut a: Vec<String> = args.to_vec();
            match argv[0].as_str() {
                "egrep" => a.insert(0, "-E".into()),
                "fgrep" => a.insert(0, "-F".into()),
                _ => {}
            }
            Some(crate::applets::grep::run(a, io, cwd.to_path_buf()))
        }
        "awk" | "gawk" if !awk_needs_shell_env(args) => Some(crate::applets::awk::run(args.to_vec(), io, cwd.to_path_buf())),
        "diff" => Some(crate::applets::diff::run(args.to_vec(), io, cwd.to_path_buf())),
        "jq" if !jq_needs_shell_env(args) => Some(crate::applets::jq::run(args.to_vec(), io, cwd.to_path_buf())),
        "cygpath" => Some(crate::path::cygpath(args, io)),
        "md5sum" => Some(crate::applets::sums::run(crate::applets::sums::Algo::Md5, args.to_vec(), io, cwd.to_path_buf())),
        "sha256sum" => Some(crate::applets::sums::run(crate::applets::sums::Algo::Sha256, args.to_vec(), io, cwd.to_path_buf())),
        "nproc" => Some(small::nproc_with_omp(args, io, tz)),
        "cmp" => Some(small::cmp_with_locale(args, io, cwd, tz == Some("C"))),
        "find" if !find_needs_subprocess(args) => {
            Some(crate::applets::find::run_inproc_with_ctx(args.to_vec(), io, cwd.to_path_buf(), tz))
        }
        "xargs" if crate::applets::xargs::is_inproc_eligible(args) => {
            Some(crate::applets::xargs::run_inproc(args.to_vec(), io, cwd.to_path_buf()))
        }
        _ => None,
    }
}

fn merged_env(sh: &Shell, temps: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = sh.export_env();
    for (k, v) in temps {
        if let Some(e) = env.iter_mut().find(|(ek, _)| {
            if crate::path::IS_WIN { ek.eq_ignore_ascii_case(k) } else { ek == k }
        }) {
            e.1 = v.clone();
        } else {
            env.push((k.clone(), v.clone()));
        }
    }
    env
}

fn shell_locale_cat(sh: &Shell, cat: &str, temps: &[(String, String)]) -> Option<String> {
    for k in ["LC_ALL", cat, "LANG"] {
        if let Some((_, v)) = temps.iter().rev().find(|(tk, _)| tk == k) {
            if !v.is_empty() {
                return Some(v.clone());
            }
        } else if let Some(v) = sh.get_str(k) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

pub fn applet_ctx(sh: &Shell, name: &str, temps: &[(String, String)]) -> Option<String> {
    match name {
        "date" | "touch" => sh.get_exported("TZ", temps).or_else(|| sh.get_str("TZ")),
        "du" => ["DU_BLOCK_SIZE", "BLOCK_SIZE", "BLOCKSIZE"].iter().find_map(|k| {
            temps.iter().rev().find(|(tk, _)| tk == k).map(|(_, v)| v.clone()).or_else(|| sh.get_str(k))
        }),
        "wc" => {
            let c = sh.is_c_locale(temps);
            let p = temps.iter().any(|(k, _)| k == "POSIXLY_CORRECT") || sh.get_str("POSIXLY_CORRECT").is_some();
            match (c, p) {
                (true, true) => Some("CP".to_string()),
                (true, false) => Some("C".to_string()),
                (false, true) => Some("P".to_string()),
                (false, false) => None,
            }
        }
        "uniq" => {
            let loc = shell_locale_cat(sh, "LC_CTYPE", temps);
            text::uniq_locale_ctx(loc.as_deref())
        }
        "seq" => {
            let loc = shell_locale_cat(sh, "LC_NUMERIC", temps);
            if text::is_comma_decimal_locale(loc.as_deref()) { Some(",".to_string()) } else { None }
        }
        "sort" => {
            let loc = shell_locale_cat(sh, "LC_NUMERIC", temps);
            text::sort_numeric_ctx(loc.as_deref())
        }
        "comm" => {
            let loc = shell_locale_cat(sh, "LC_COLLATE", temps);
            match loc.as_deref() {
                None | Some("C") | Some("POSIX") | Some("C.UTF-8") | Some("C.utf8") => None,
                Some(s) => Some(s.to_string()),
            }
        }
        "find" => {
            let c = sh.is_c_locale(temps);
            let tz = sh.get_exported("TZ", temps).or_else(|| sh.get_str("TZ"));
            match (c, tz) {
                (false, None) => None,
                (c, tz) => Some(format!("{}\0{}", if c { "C" } else { "" }, tz.unwrap_or_default())),
            }
        }
        "sed" | "expr" | "cut" | "nl" | "expand" | "join" | "cmp" => {
            if sh.is_c_locale(temps) { Some("C".to_string()) } else { None }
        }
        "ls" => {
            let posix = temps.iter().any(|(k, _)| k == "POSIXLY_CORRECT") || sh.get_str("POSIXLY_CORRECT").is_some();
            let tz = sh.get_exported("TZ", temps).or_else(|| sh.get_str("TZ"));
            match (posix, tz) {
                (false, None) => None,
                (p, t) => Some(format!("{}\0{}", if p { "P" } else { "" }, t.unwrap_or_default())),
            }
        }
        "basename" | "dirname" => {
            let posix = temps.iter().any(|(k, _)| k == "POSIXLY_CORRECT") || sh.get_str("POSIXLY_CORRECT").is_some();
            if posix { Some("P".to_string()) } else { None }
        }
        "cp" | "mv" => {
            let vc = sh.get_exported("VERSION_CONTROL", temps).unwrap_or_default();
            let suf = sh.get_exported("SIMPLE_BACKUP_SUFFIX", temps).unwrap_or_default();
            Some(format!("{}\0{}", vc, suf))
        }
        "nproc" => {
            let num = sh.get_exported("OMP_NUM_THREADS", temps).unwrap_or_default();
            let lim = sh.get_exported("OMP_THREAD_LIMIT", temps).unwrap_or_default();
            Some(format!("{}\0{}", num, lim))
        }
        _ => None,
    }
}

/// Try to run `argv` in-process. `None` = fall back to spawning the applet process.
pub fn try_run(sh: &Shell, argv: &[String], temps: &[(String, String)], io: &Io) -> Option<i32> {
    let args = &argv[1..];
    match argv[0].as_str() {
        "printenv" => {
            let ev = if temps.is_empty() { sh.export_env() } else { merged_env(sh, temps) };
            Some(sys_ops::printenv_inproc(args, io, ev))
        }
        "env" => {
            let ev = if temps.is_empty() { sh.export_env() } else { merged_env(sh, temps) };
            sys_ops::env_inproc(args, io, ev)
        }
        "sed" => {
            let ctx = applet_ctx(sh, "sed", temps);
            let ev = if sed_needs_shell_env(args) || !temps.is_empty() {
                Some(merged_env(sh, temps))
            } else {
                None
            };
            Some(crate::applets::sed::run_with_env(args.to_vec(), io, sh.cwd.clone(), ctx.as_deref() == Some("C"), ev))
        }
        "awk" | "gawk" => {
            let ev = if awk_needs_shell_env(args) || !temps.is_empty() {
                Some(merged_env(sh, temps))
            } else {
                None
            };
            Some(crate::applets::awk::run_with_env(args.to_vec(), io, sh.cwd.clone(), ev))
        }
        "jq" => {
            let ev = if jq_needs_shell_env(args) || !temps.is_empty() {
                Some(merged_env(sh, temps))
            } else {
                None
            };
            Some(crate::applets::jq::run_with_env(args.to_vec(), io, sh.cwd.clone(), ev))
        }
        "xargs" => {
            if !temps.is_empty() || !crate::applets::xargs::is_inproc_eligible(args) {
                None
            } else {
                Some(crate::applets::xargs::run_inproc(args.to_vec(), io, sh.cwd.clone()))
            }
        }
        name => {
            let ctx = applet_ctx(sh, name, temps);
            try_run_stateless(argv, &sh.cwd, ctx.as_deref(), io)
        }
    }
}

pub fn dirname_of(s: &str) -> String {
    if s.is_empty() {
        return ".".into();
    }
    let t = s.trim_end_matches('/');
    if t.is_empty() {
        return "/".into();
    }
    match t.rfind('/') {
        None => ".".into(),
        Some(i) => {
            let d = t[..i].trim_end_matches('/');
            if d.is_empty() {
                "/".into()
            } else {
                d.to_string()
            }
        }
    }
}

#[cfg(test)]
mod t {
    #[test]
    fn dirname() {
        for (a, b) in [("a/b", "a"), ("/a", "/"), ("a", "."), ("/", "/"), ("a/b/", "a"), ("//a//b//", "//a"), ("", ".")] {
            assert_eq!(super::dirname_of(a), b, "{}", a);
        }
    }
}
