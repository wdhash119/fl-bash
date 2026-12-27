//! Self-written `xargs` subset: -0 -d -n -L -I -P -r -t (commands run through flash-sh,
//! or directly in-process for safe stateless applets).
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn split_default(s: &str, eof: Option<&str>) -> Result<(Vec<String>, bool), char> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut has = false;
    let mut q: Option<char> = None;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match q {
            Some(qc) => {
                if c == qc {
                    q = None;
                } else if c == '\n' {
                    return Err(qc);
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    q = Some(c);
                    has = true;
                }
                '\\' => {
                    if let Some(n) = it.next() {
                        cur.push(n);
                        has = true;
                    }
                }
                c if c.is_whitespace() => {
                    if has || !cur.is_empty() {
                        if !has && eof == Some(cur.as_str()) {
                            return Ok((out, true));
                        }
                        out.push(std::mem::take(&mut cur));
                        has = false;
                    }
                }
                c => cur.push(c),
            },
        }
    }
    if let Some(qc) = q {
        return Err(qc);
    }
    if has || !cur.is_empty() {
        if !has && eof == Some(cur.as_str()) {
            return Ok((out, true));
        }
        out.push(cur);
    }
    Ok((out, false))
}

fn unescape_replace_line(line: &str) -> Result<String, char> {
    let mut out = String::with_capacity(line.len());
    let mut q: Option<char> = None;
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match q {
            Some(qc) => {
                if c == qc {
                    q = None;
                } else {
                    out.push(c);
                }
            }
            None => match c {
                '\'' | '"' => q = Some(c),
                '\\' => {
                    if let Some(n) = it.next() {
                        out.push(n);
                    }
                }
                _ => out.push(c),
            },
        }
    }
    if let Some(qc) = q {
        return Err(qc);
    }
    Ok(out)
}

fn parse_delim_val(v: &str) -> Result<char, ()> {
    if v.is_empty() {
        return Err(());
    }
    if let Some(rest) = v.strip_prefix('\\') {
        let mut chars = rest.chars();
        let ch = match chars.next() {
            Some('a') => '\x07',
            Some('b') => '\x08',
            Some('f') => '\x0c',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some('v') => '\x0b',
            Some('\\') => '\\',
            Some('x') => {
                let mut val = 0u32;
                let mut n = 0;
                while n < 2 {
                    match chars.clone().next() {
                        Some(hc) if hc.is_ascii_hexdigit() => {
                            chars.next();
                            val = val * 16 + hc.to_digit(16).unwrap();
                            n += 1;
                        }
                        _ => break,
                    }
                }
                if n == 0 {
                    'x'
                } else {
                    (val & 0xff) as u8 as char
                }
            }
            Some(c @ '0'..='7') => {
                let mut val = (c as u32) - ('0' as u32);
                for _ in 0..2 {
                    match chars.clone().next() {
                        Some(oc @ '0'..='7') => {
                            chars.next();
                            val = val * 8 + ((oc as u32) - ('0' as u32));
                        }
                        _ => break,
                    }
                }
                (val & 0xff) as u8 as char
            }
            Some(other) => other,
            None => return Err(()),
        };
        Ok(ch)
    } else {
        let mut chars = v.chars();
        let ch = chars.next().ok_or(())?;
        if chars.next().is_some() {
            return Err(());
        }
        Ok(ch)
    }
}

/// Conservative UTF-16 code-unit cost of one argument as encoded by Windows `CreateProcessW`
/// (leading space separator + optional quotes + backslash/quote escapes).
fn win_arg_utf16_len(s: &str) -> usize {
    let mut n = 1usize;
    let needs_quote = s.is_empty() || s.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"'));
    if needs_quote {
        n += 2;
    }
    let mut bs = 0usize;
    for ch in s.chars() {
        n += ch.len_utf16();
        if ch == '\\' {
            bs += 1;
        } else {
            if ch == '"' {
                n += bs + 1;
            }
            bs = 0;
        }
    }
    if needs_quote {
        n += bs;
    }
    n
}

/// Platform safe upper bound on command-line length.
/// - Windows: `CreateProcessW` hard limit is 32,767 UTF-16 code units; reserve wrapper + safety margin.
/// - Unix: GNU xargs default cap of 128 KiB minus current environment bytes and headroom.
fn os_arg_limits() -> (usize, usize) {
    if crate::path::IS_WIN {
        let exe_u16 = std::env::current_exe()
            .ok()
            .map(|p| win_arg_utf16_len(&p.to_string_lossy()))
            .unwrap_or(260);
        // Reserve exe + `-c "$@" flash-sh` + generous headroom for potential shebang interpreter expansion
        let overhead = exe_u16 + 64 + 1024;
        let win_max = 32_700usize.saturating_sub(overhead).max(4096);
        (win_max, win_max)
    } else {
        let env_bytes: usize = std::env::vars_os()
            .map(|(k, v)| k.len() + v.len() + 2)
            .sum();
        let unix_max = (128 * 1024usize).saturating_sub(env_bytes.min(96 * 1024) + 2048).max(4096);
        (unix_max, usize::MAX)
    }
}

fn cmd_utf16_len(argv: &[String]) -> usize {
    if crate::path::IS_WIN {
        argv.iter().map(|a| win_arg_utf16_len(a)).sum()
    } else {
        0
    }
}

fn arg_utf16_cost(s: &str) -> usize {
    if crate::path::IS_WIN { win_arg_utf16_len(s) } else { 0 }
}

/// True when `xargs` can safely run in-process on a shell/pipeline thread (target command is
/// a pure stateless built-in/applet with no path separator and not templated by `-I`).
pub fn is_inproc_eligible(args: &[String]) -> bool {
    if std::env::var_os("FLASH_SH_NO_APPLETS").is_some() {
        return false;
    }
    let mut i = 0;
    let mut repl: Option<&str> = None;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].as_str();
        let long_takes_next = |a: &str, name: &str| a == name;
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with("--") {
            if a == "--null" || a == "--no-run-if-empty" || a == "--verbose" || a == "--eof" {
                // no argument
            } else if a == "--max-lines" || a.starts_with("--max-lines=") {
                repl = None;
            } else if a == "--replace" {
                repl = Some("{}");
            } else if let Some(v) = a.strip_prefix("--replace=") {
                repl = Some(if v.is_empty() { "{}" } else { v });
            } else if a == "--arg-file" || a.starts_with("--arg-file=") {
                if long_takes_next(a, "--arg-file") { i += 1; }
            } else if a == "--delimiter" || a.starts_with("--delimiter=") {
                if long_takes_next(a, "--delimiter") { i += 1; }
            } else if a == "--max-args" || a.starts_with("--max-args=") {
                let val_s = if let Some(v) = a.strip_prefix("--max-args=") {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                };
                if val_s != Some("1") {
                    repl = None;
                }
            } else if a.starts_with("--eof=") {
                // inline arg
            } else if a == "--max-chars" || a.starts_with("--max-chars=") {
                if long_takes_next(a, "--max-chars") { i += 1; }
            } else if a == "--max-procs" || a.starts_with("--max-procs=") {
                if long_takes_next(a, "--max-procs") { i += 1; }
            } else {
                return false;
            }
            i += 1;
            continue;
        }
        // Clustered short options: e.g. `-0rn1`, `-0r`, `-tr`, `-I{}`
        let mut rest = &a[1..];
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            match c {
                '0' | 'r' | 't' => {}
                'i' => {
                    repl = Some(if rest.is_empty() { "{}" } else { rest });
                    break;
                }
                'I' => {
                    if !rest.is_empty() {
                        repl = Some(rest);
                    } else {
                        i += 1;
                        let Some(v) = args.get(i) else { return false };
                        repl = Some(v.as_str());
                    }
                    break;
                }
                'n' => {
                    let val_s = if !rest.is_empty() {
                        Some(rest)
                    } else {
                        i += 1;
                        args.get(i).map(String::as_str)
                    };
                    if val_s != Some("1") {
                        repl = None;
                    }
                    break;
                }
                'L' => {
                    repl = None;
                    if rest.is_empty() {
                        i += 1;
                    }
                    break;
                }
                'a' | 'd' | 's' | 'P' | 'E' => {
                    if rest.is_empty() {
                        i += 1;
                    }
                    break;
                }
                _ => return false,
            }
        }
        i += 1;
    }
    let cmd0 = args.get(i).map_or("echo", String::as_str);
    if cmd0.contains('/') || (crate::path::IS_WIN && cmd0.contains('\\')) {
        return false;
    }
    if repl.is_some_and(|r| !r.is_empty() && cmd0.contains(r)) {
        return false;
    }
    match cmd0 {
        ":" | "true" | "false" | "echo" => true,
        "grep" | "egrep" | "fgrep" | "wc" | "sed" | "cat" | "head" | "tail" | "cut" | "tr"
        | "sort" | "uniq" | "tee" | "tac" | "paste" | "comm" | "nl" | "fold" | "join" | "split"
        | "shuf" | "base64" | "od" | "seq" | "expr" | "basename" | "dirname" | "mkdir" | "rm"
        | "rmdir" | "cp" | "mv" | "touch" | "ls" | "ln" | "readlink" | "realpath" | "mktemp" | "du" | "diff"
        | "cygpath" | "md5sum" | "sha256sum" | "cmp" | "expand" => {
            crate::applets::has(cmd0) && !crate::applets::path_first(cmd0)
        }
        _ => false,
    }
}

fn try_run_cmd_inproc(argv: &[String]) -> Option<i32> {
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
    let cwd = std::env::current_dir().unwrap_or_default();
    let tz = crate::applets::env_applet_ctx(name);
    let io = crate::shell::Io::from_std();
    let res = crate::fast::try_run_stateless(argv, &cwd, tz.as_deref(), &io);
    if res.is_some() {
        crate::shell::flush_out();
    }
    res
}

/// Run a batch command through in-process fastpath or a child `flash-sh` with `FLASH_SH_ENCODED=1`
/// so non-UTF-8 raw bytes round-trip losslessly into builtins, applets, and external programs.
fn run_cmd_xargs(argv: &[String]) -> i32 {
    if let Some(code) = try_run_cmd_inproc(argv) {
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
    if !crate::shell::INHERITED_ENCODED.load(Ordering::Relaxed) {
        for (k, v) in std::env::vars_os() {
            c.env(k, crate::shell::encode_os_str(&v, false));
        }
    }
    c.env_remove("FLASH_SH_APPLET");
    c.env("FLASH_SH_ENCODED", "1");
    for a in argv {
        c.arg(a);
    }
    match crate::proc::status(&mut c) {
        Ok(s) => crate::proc::status_code(s),
        Err(e) => {
            eprintln!("{}: {}", argv.first().map_or("xargs", String::as_str), crate::shell::io_err_text(&e));
            if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
        }
    }
}

fn run_batch_inproc(argv: &[String], cwd: &Path, child_io: &crate::shell::Io) -> i32 {
    let Some(name) = argv.first().map(String::as_str) else {
        return 0;
    };
    match name {
        ":" | "true" => return 0,
        "false" => return 1,
        "echo" => {
            let r = crate::builtins::echo_direct(&argv[1..], child_io);
            crate::shell::flush_out();
            return r;
        }
        _ => {}
    }
    let tz = crate::applets::env_applet_ctx(name);
    let r = crate::fast::try_run_stateless(argv, cwd, tz.as_deref(), child_io)
        .unwrap_or_else(|| run_cmd_xargs(argv));
    crate::shell::flush_out();
    r
}

pub fn run_inproc(args: Vec<String>, io: &crate::shell::Io, cwd: PathBuf) -> i32 {
    run_impl(args, Some((io, &cwd)))
}

pub fn main(args: Vec<String>) -> i32 {
    run_impl(args, None)
}

fn run_impl(args: Vec<String>, inproc: Option<(&crate::shell::Io, &Path)>) -> i32 {
    let write_err = |msg: &str| {
        if let Some((io, _)) = inproc {
            io.err(msg);
            io.err("\n");
        } else {
            use std::io::Write;
            let mut se = std::io::stderr();
            let _ = se.write_all(&crate::shell::decode_raw_bytes(msg));
            let _ = se.write_all(b"\n");
        }
    };
    let mut i = 0;
    let mut delim: Option<char> = None;
    let mut maxn: Option<usize> = None;
    let mut maxl: Option<usize> = None;
    let mut maxs: Option<usize> = None;
    let mut maxp: usize = 1;
    let mut repl: Option<String> = None;
    let mut eof_str: Option<String> = None;
    let mut arg_file: Option<String> = None;
    let mut noempty = false;
    let mut trace = false;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].clone();
        let long_val = |i: &mut usize, name: &str| -> Option<String> {
            if let Some(rest) = a.strip_prefix(name) {
                if let Some(v) = rest.strip_prefix('=') {
                    return Some(v.to_string());
                }
                if rest.is_empty() {
                    *i += 1;
                    return args.get(*i).cloned();
                }
            }
            None
        };
        let req_arg = |c: &str| write_err(&format!("xargs: option requires an argument -- '{}'", c));
        let bad_num = |c: &str, v: &str| write_err(&format!("xargs: invalid number '{}' for {} option", v, c));
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with("--") {
            if a == "--null" {
                delim = Some('\0');
            } else if a == "--arg-file" || a.starts_with("--arg-file=") {
                let Some(v) = long_val(&mut i, "--arg-file") else { req_arg("--arg-file"); return 1; };
                arg_file = Some(v);
            } else if a == "--delimiter" || a.starts_with("--delimiter=") {
                let Some(v) = long_val(&mut i, "--delimiter") else { req_arg("--delimiter"); return 1; };
                match parse_delim_val(&v) {
                    Ok(c) => delim = Some(c),
                    Err(()) => { write_err(&format!("xargs: invalid argument '{}' to '--delimiter'", v)); return 1; }
                }
            } else if a == "--max-args" || a.starts_with("--max-args=") {
                match long_val(&mut i, "--max-args") {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) if n > 0 => { maxn = Some(n); maxl = None; if n != 1 { repl = None; } }
                        _ => { bad_num("--max-args", &v); return 1; }
                    },
                    None => { req_arg("--max-args"); return 1; }
                }
            } else if a == "--max-lines" || a.starts_with("--max-lines=") {
                if a == "--max-lines" {
                    maxl = Some(1);
                    maxn = None;
                    repl = None;
                } else {
                    let v = a.strip_prefix("--max-lines=").unwrap_or("");
                    match v.parse::<usize>() {
                        Ok(n) if n > 0 => { maxl = Some(n); maxn = None; repl = None; }
                        _ => { bad_num("--max-lines", v); return 1; }
                    }
                }
            } else if a == "--replace" {
                repl = Some("{}".into());
                maxn = None;
                maxl = None;
            } else if let Some(v) = a.strip_prefix("--replace=") {
                repl = Some(if v.is_empty() { "{}".into() } else { v.to_string() });
                maxn = None;
                maxl = None;
            } else if a == "--no-run-if-empty" {
                noempty = true;
            } else if a == "--verbose" {
                trace = true;
            } else if a == "--max-chars" || a.starts_with("--max-chars=") {
                match long_val(&mut i, "--max-chars") {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) if n > 0 => maxs = Some(n),
                        _ => { bad_num("--max-chars", &v); return 1; }
                    },
                    None => { req_arg("--max-chars"); return 1; }
                }
            } else if a == "--max-procs" || a.starts_with("--max-procs=") {
                match long_val(&mut i, "--max-procs") {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) => maxp = n,
                        Err(_) => { bad_num("--max-procs", &v); return 1; }
                    },
                    None => { req_arg("--max-procs"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--eof=") {
                eof_str = if v.is_empty() { None } else { Some(v.to_string()) };
            } else if a == "--eof" {
                eof_str = Some("_".into());
            } else {
                write_err(&format!("xargs: invalid option -- '{}'", a.trim_start_matches('-')));
                return 1;
            }
            i += 1;
            continue;
        }
        // Clustered short options: e.g. `-0rn1`, `-0r`, `-tr`, `-d\072`
        let mut rest = &a[1..];
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            let take_val = |rest: &str, idx: &mut usize| -> Option<String> {
                if !rest.is_empty() {
                    Some(rest.to_string())
                } else {
                    *idx += 1;
                    args.get(*idx).cloned()
                }
            };
            match c {
                '0' => delim = Some('\0'),
                'r' => noempty = true,
                't' => trace = true,
                'i' => {
                    repl = Some(if rest.is_empty() { "{}".into() } else { rest.to_string() });
                    maxn = None;
                    maxl = None;
                    break;
                }
                'I' => {
                    match take_val(rest, &mut i) {
                        Some(v) => { repl = Some(v); maxn = None; maxl = None; }
                        None => { req_arg("I"); return 1; }
                    }
                    break;
                }
                'a' => {
                    let Some(v) = take_val(rest, &mut i) else { req_arg("a"); return 1; };
                    arg_file = Some(v);
                    break;
                }
                'd' => {
                    let Some(v) = take_val(rest, &mut i) else { req_arg("d"); return 1; };
                    match parse_delim_val(&v) {
                        Ok(c) => delim = Some(c),
                        Err(()) => { write_err(&format!("xargs: invalid argument '{}' to '-d'", v)); return 1; }
                    }
                    break;
                }
                'n' => {
                    match take_val(rest, &mut i) {
                        Some(v) => match v.parse::<usize>() {
                            Ok(n) if n > 0 => { maxn = Some(n); maxl = None; if n != 1 { repl = None; } }
                            _ => { bad_num("-n", &v); return 1; }
                        },
                        None => { req_arg("n"); return 1; }
                    }
                    break;
                }
                'L' => {
                    match take_val(rest, &mut i) {
                        Some(v) => match v.parse::<usize>() {
                            Ok(n) if n > 0 => { maxl = Some(n); maxn = None; repl = None; }
                            _ => { bad_num("-L", &v); return 1; }
                        },
                        None => { req_arg("L"); return 1; }
                    }
                    break;
                }
                's' => {
                    match take_val(rest, &mut i) {
                        Some(v) => match v.parse::<usize>() {
                            Ok(n) if n > 0 => maxs = Some(n),
                            _ => { bad_num("-s", &v); return 1; }
                        },
                        None => { req_arg("s"); return 1; }
                    }
                    break;
                }
                'P' => {
                    match take_val(rest, &mut i) {
                        Some(v) => match v.parse::<usize>() {
                            Ok(n) => maxp = n,
                            Err(_) => { bad_num("-P", &v); return 1; }
                        },
                        None => { req_arg("P"); return 1; }
                    }
                    break;
                }
                'E' => {
                    match take_val(rest, &mut i) {
                        Some(v) => eof_str = if v.is_empty() { None } else { Some(v) },
                        None => { req_arg("E"); return 1; }
                    }
                    break;
                }
                _ => {
                    write_err(&format!("xargs: invalid option -- '{}'", c));
                    return 1;
                }
            }
        }
        i += 1;
    }
    let mut cmd: Vec<String> = args[i..].to_vec();
    if cmd.is_empty() {
        cmd.push("echo".into());
    }
    let is_arg_stdin = matches!(arg_file.as_deref(), Some("/dev/stdin" | "/dev/fd/0"));
    let raw = if let Some(path_s) = arg_file.as_deref().filter(|_| !is_arg_stdin) {
        let p = match inproc {
            Some((_, cwd)) => crate::path::resolve(cwd, path_s),
            None => crate::path::to_native(path_s).into(),
        };
        match std::fs::read(p) {
            Ok(b) => b,
            Err(e) => {
                write_err(&format!("xargs: {}: {}", path_s, crate::shell::io_err_text(&e)));
                return 1;
            }
        }
    } else if let Some((io, _)) = inproc {
        let mut buf = vec![];
        if let Some(ref f) = io.fds[0] {
            let _ = (&**f).read_to_end(&mut buf);
        }
        buf
    } else {
        let mut buf = vec![];
        let _ = std::io::stdin().read_to_end(&mut buf);
        buf
    };
    let child_io: Option<(crate::shell::Io, &Path)> = inproc.map(|(io, cwd)| {
        let mut cio = io.clone();
        if arg_file.is_none() || is_arg_stdin {
            let null_path = if cfg!(windows) { "NUL" } else { "/dev/null" };
            cio.fds[0] = std::fs::File::open(null_path).ok().map(Arc::new);
        }
        (cio, cwd)
    });
    let input = crate::shell::encode_raw_vec(raw);
    let (os_byte_max, os_win_max) = os_arg_limits();
    let limit = maxs.map_or(os_byte_max, |m| m.min(os_byte_max));
    let mut st = 0;
    let mut queued: Vec<Vec<String>> = Vec::new();
    let parallel = maxp != 1;
    let exec_argv = |argv: &[String]| -> i32 {
        match &child_io {
            Some((cio, cwd)) => run_batch_inproc(argv, cwd, cio),
            None => run_cmd_xargs(argv),
        }
    };
    let run_one = |argv: &[String], st: &mut i32| -> bool {
        if trace {
            write_err(&argv.join(" "));
        }
        let r = exec_argv(argv);
        if r == 127 || r == 126 {
            *st = r;
            return true;
        } else if r == 255 {
            write_err(&format!(
                "xargs: {}: exited with status 255; aborting",
                argv.first().map_or("", String::as_str)
            ));
            *st = 124;
            return true;
        } else if r != 0 {
            if *st == 0 {
                *st = 123;
            }
        }
        false
    };
    let finish = |batches: Vec<Vec<String>>, st: &mut i32| -> i32 {
        if batches.is_empty() {
            return *st;
        }
        if batches.len() == 1 {
            run_one(&batches[0], st);
            return *st;
        }
        const MAX_WORKERS: usize = 256;
        let workers = (if maxp == 0 { MAX_WORKERS } else { maxp })
            .min(batches.len())
            .min(MAX_WORKERS)
            .max(1);
        let next = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let status = Mutex::new(*st);
        let trace_lock = Mutex::new(());
        let child_io_ref = &child_io;
        let write_err_ref = &write_err;
        std::thread::scope(|s| {
            for _ in 0..workers {
                let batches = &batches;
                let next = &next;
                let abort = &abort;
                let status = &status;
                let trace_lock = &trace_lock;
                s.spawn(move || loop {
                    if abort.load(Ordering::Acquire) {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= batches.len() {
                        break;
                    }
                    let argv = &batches[idx];
                    if trace {
                        let _g = trace_lock.lock().unwrap();
                        write_err_ref(&argv.join(" "));
                    }
                    let r = match child_io_ref {
                        Some((cio, cwd)) => run_batch_inproc(argv, cwd, cio),
                        None => run_cmd_xargs(argv),
                    };
                    if r == 127 || r == 126 {
                        let mut g = status.lock().unwrap();
                        if !abort.swap(true, Ordering::AcqRel) {
                            *g = r;
                        }
                        break;
                    } else if r == 255 {
                        {
                            let _g = trace_lock.lock().unwrap();
                            write_err_ref(&format!(
                                "xargs: {}: exited with status 255; aborting",
                                argv.first().map_or("", String::as_str)
                            ));
                        }
                        let mut g = status.lock().unwrap();
                        if !abort.swap(true, Ordering::AcqRel) {
                            *g = 124;
                        }
                        break;
                    } else if r != 0 {
                        let mut g = status.lock().unwrap();
                        if *g == 0 {
                            *g = 123;
                        }
                    }
                });
            }
        });
        *st = *status.lock().unwrap();
        *st
    };
    let dispatch = |queued: &mut Vec<Vec<String>>, argv: Vec<String>, st: &mut i32| -> bool {
        if parallel {
            queued.push(argv);
            false
        } else {
            run_one(&argv, st)
        }
    };
    let quote_err = |qc: char| {
        let kind = if qc == '\'' { "single" } else { "double" };
        write_err(&format!("xargs: unmatched {} quote; by default quotes are special to xargs unless you use the -0 option", kind));
        1
    };
    if let Some(r) = repl {
        if let Some(d) = delim {
            let mut parts: Vec<&str> = input.split(d).collect();
            if parts.last().is_some_and(|s| s.is_empty()) {
                parts.pop();
            }
            for line in parts {
                let argv: Vec<String> = cmd.iter().map(|c| c.replace(&r, line)).collect();
                let byte_len: usize = argv.iter().map(|c| c.len() + 1).sum();
                if byte_len > limit || cmd_utf16_len(&argv) > os_win_max {
                    finish(std::mem::take(&mut queued), &mut st);
                    write_err("xargs: argument line too long");
                    return 1;
                }
                if dispatch(&mut queued, argv, &mut st) {
                    break;
                }
            }
            return finish(queued, &mut st);
        }
        for raw_line in input.split('\n') {
            let raw_line = raw_line.trim_end_matches('\r');
            let trimmed = raw_line.trim_start_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() {
                continue;
            }
            if eof_str.as_deref() == Some(trimmed) {
                break;
            }
            let unescaped = match unescape_replace_line(trimmed) {
                Ok(v) => v,
                Err(qc) => {
                    finish(std::mem::take(&mut queued), &mut st);
                    return quote_err(qc);
                }
            };
            let argv: Vec<String> = cmd.iter().map(|c| c.replace(&r, &unescaped)).collect();
            let byte_len: usize = argv.iter().map(|c| c.len() + 1).sum();
            if byte_len > limit || cmd_utf16_len(&argv) > os_win_max {
                finish(std::mem::take(&mut queued), &mut st);
                write_err("xargs: argument line too long");
                return 1;
            }
            if dispatch(&mut queued, argv, &mut st) {
                break;
            }
        }
        return finish(queued, &mut st);
    }
    let base: usize = cmd.iter().map(|c| c.len() + 1).sum();
    let base_u16: usize = cmd_utf16_len(&cmd);
    if base >= limit || base_u16 > os_win_max {
        write_err("xargs: argument line too long");
        return 1;
    }
    let items: Vec<String> = match delim {
        Some(d) => {
            let mut v: Vec<String> = input.split(d).map(|s| s.to_string()).collect();
            if v.last().map_or(false, |s| s.is_empty()) {
                v.pop();
            }
            v
        }
        None => {
            if let Some(l) = maxl {
                // Group by logical lines: a physical line ending with a blank (' ' or '\t')
                // logically continues onto the next physical line per POSIX/GNU xargs -L.
                let mut lines: Vec<String> = Vec::new();
                let mut cur_ln = String::new();
                let mut continuing = false;
                for raw_ln in input.lines() {
                    let ln = raw_ln.trim_end_matches('\r');
                    if continuing {
                        cur_ln.push(' ');
                        cur_ln.push_str(ln);
                    } else {
                        cur_ln.clear();
                        cur_ln.push_str(ln);
                    }
                    if ln.ends_with(' ') || ln.ends_with('\t') {
                        continuing = true;
                        continue;
                    }
                    continuing = false;
                    if !cur_ln.trim().is_empty() {
                        lines.push(std::mem::take(&mut cur_ln));
                    }
                }
                if continuing && !cur_ln.trim().is_empty() {
                    lines.push(cur_ln);
                }
                if lines.is_empty() {
                    if !noempty {
                        dispatch(&mut queued, cmd.clone(), &mut st);
                    }
                    return finish(queued, &mut st);
                }
                let l = l.max(1);
                let mut li = 0;
                let mut eof_hit = false;
                while li < lines.len() && !eof_hit {
                    let mut argv = cmd.clone();
                    let mut size = base;
                    let mut u16_size = base_u16;
                    let mut line_cnt = 0;
                    while li < lines.len() && line_cnt < l {
                        let (parsed, hit_eof) = match split_default(&lines[li], eof_str.as_deref()) {
                            Ok(v) => v,
                            Err(qc) => {
                                if line_cnt > 0 {
                                    dispatch(&mut queued, argv, &mut st);
                                }
                                finish(std::mem::take(&mut queued), &mut st);
                                return quote_err(qc);
                            }
                        };
                        if hit_eof {
                            eof_hit = true;
                            if parsed.is_empty() {
                                break;
                            }
                        }
                        let add_b: usize = parsed.iter().map(|s| s.len() + 1).sum();
                        let add_u: usize = parsed.iter().map(|s| arg_utf16_cost(s)).sum();
                        if line_cnt > 0 && (size + add_b > limit || u16_size + add_u > os_win_max) {
                            break;
                        }
                        if line_cnt == 0 && (size + add_b > limit || u16_size + add_u > os_win_max) {
                            // Single line exceeds budget: split item-by-item if possible
                            let mut pk = 0;
                            while pk < parsed.len() {
                                let mut sub_argv = cmd.clone();
                                let mut sub_b = base;
                                let mut sub_u = base_u16;
                                let mut sub_n = 0;
                                while pk < parsed.len() {
                                    let ib = parsed[pk].len() + 1;
                                    let iu = arg_utf16_cost(&parsed[pk]);
                                    if sub_b + ib > limit || sub_u + iu > os_win_max {
                                        if sub_n == 0 {
                                            finish(std::mem::take(&mut queued), &mut st);
                                            write_err("xargs: argument line too long");
                                            return 1;
                                        }
                                        break;
                                    }
                                    sub_b += ib;
                                    sub_u += iu;
                                    sub_argv.push(parsed[pk].clone());
                                    pk += 1;
                                    sub_n += 1;
                                }
                                if dispatch(&mut queued, sub_argv, &mut st) {
                                    return finish(queued, &mut st);
                                }
                            }
                            li += 1;
                            line_cnt = 0;
                            break;
                        }
                        size += add_b;
                        u16_size += add_u;
                        argv.extend(parsed);
                        li += 1;
                        line_cnt += 1;
                        if eof_hit {
                            break;
                        }
                    }
                    if line_cnt > 0 && dispatch(&mut queued, argv, &mut st) {
                        return finish(queued, &mut st);
                    }
                }
                return finish(queued, &mut st);
            }
            match split_default(&input, eof_str.as_deref()) {
                Ok((v, _)) => v,
                Err(qc) => return quote_err(qc),
            }
        }
    };
    if items.is_empty() {
        if !noempty {
            dispatch(&mut queued, cmd.clone(), &mut st);
        }
        return finish(queued, &mut st);
    }
    let n = maxn.unwrap_or(usize::MAX).max(1);
    // -s: GNU counts every argument (command included) plus its terminating NUL;
    // on Windows also enforce CreateProcessW's 32,767 UTF-16 code-unit limit.
    let mut k = 0;
    while k < items.len() {
        let mut argv = cmd.clone();
        let mut size = base;
        let mut u16_size = base_u16;
        let mut taken = 0;
        while k < items.len() && taken < n {
            let ib = items[k].len() + 1;
            let iu = arg_utf16_cost(&items[k]);
            if size + ib > limit || u16_size + iu > os_win_max {
                if taken == 0 {
                    finish(std::mem::take(&mut queued), &mut st);
                    write_err("xargs: argument line too long");
                    return 1;
                }
                break;
            }
            size += ib;
            u16_size += iu;
            argv.push(items[k].clone());
            k += 1;
            taken += 1;
        }
        if dispatch(&mut queued, argv, &mut st) {
            break;
        }
    }
    finish(queued, &mut st)
}
