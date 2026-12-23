//! Shell builtins (commands that run inside the shell process).
use crate::ast::Assign;
use crate::path;
use crate::shell::{Flow, Io, Shell, Value, Var, R};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const BUILTINS: &str = ": true false echo printf cd pwd export unset local declare typeset readonly set shift exit return break continue eval source . test [ read type command which hash wait trap getopts let shopt exec pushd popd dirs umask alias unalias mapfile readarray builtin kill jobs ulimit disown help times caller enable";

pub fn is_special_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "." | "break" | "continue" | "eval" | "exec" | "exit" | "export" | "readonly" | "return" | "set" | "shift" | "times" | "trap" | "unset"
    )
}

pub fn is_builtin(name: &str) -> bool {
    // asked for every simple command: a `match` (compiled to length + byte compares) instead of
    // walking the 52-entry list
    matches!(
        name,
        ":" | "true" | "false" | "echo" | "printf" | "cd" | "pwd" | "export" | "unset" | "local" | "declare" | "typeset" | "readonly"
            | "set" | "shift" | "exit" | "return" | "break" | "continue" | "eval" | "source" | "." | "test" | "[" | "read" | "type"
            | "command" | "which" | "hash" | "wait" | "trap" | "getopts" | "let" | "shopt" | "exec" | "pushd" | "popd" | "dirs"
            | "umask" | "alias" | "unalias" | "mapfile" | "readarray" | "builtin" | "kill" | "jobs" | "ulimit" | "disown" | "help"
            | "times" | "caller" | "enable"
    )
}

pub enum DeclArg<'a> {
    Word(String),
    Assign(&'a Assign),
}

#[cold]
#[inline(never)]
fn usage(sh: &Shell, io: &Io, msg: &str) -> i32 {
    sh.errmsg(io, msg);
    2
}

#[cold]
#[inline(never)]
fn usage_opt(sh: &Shell, io: &Io, cmd: &str, c: char) -> i32 {
    sh.errf(io, format_args!("{}: -{}: invalid option", cmd, c));
    2
}

pub fn run(sh: &mut Shell, argv: &[String], io: &Io) -> R<i32> {
    let name = argv[0].as_str();
    let args = &argv[1..];
    Ok(match name {
        ":" | "true" => 0,
        "false" => 1,
        "echo" => echo(sh, args, io),
        "printf" => return printf_builtin(sh, args, io),
        "cd" => cd(sh, args, io),
        "pwd" => {
            let phys = args.iter().any(|a| a == "-P");
            let p = if phys { std::fs::canonicalize(&sh.cwd).unwrap_or(sh.cwd.clone()) } else { sh.cwd.clone() };
            io.outf(format_args!("{}\n", path::to_posix(&p)));
            0
        }
        "export" | "local" | "declare" | "typeset" | "readonly" => {
            let dargs: Vec<DeclArg> = args.iter().map(|a| DeclArg::Word(a.clone())).collect();
            return declare(sh, name, dargs, io);
        }
        "unset" => return unset_builtin(sh, args, io),
        "set" => {
            let st = set_builtin(sh, args, io)?;
            // The source is already parsed. Unwind even a loop or an && list immediately.
            if sh.opts.noexec { return Err(Flow::Exit(st)); }
            st
        }
        "shift" => {
            let n: usize = match args.first() {
                None => 1,
                Some(a) => match a.parse() {
                    Ok(n) => n,
                    Err(_) => return Ok(usage(sh, io, &format!("shift: {}: numeric argument required", a))),
                },
            };
            if n > sh.pos.len() {
                1
            } else {
                sh.pos.drain(..n);
                0
            }
        }
        "exit" => {
            let code = match args.first() {
                None => sh.status,
                Some(a) => match a.parse::<i64>() {
                    Ok(n) => (n & 0xff) as i32,
                    Err(_) => {
                        sh.err_kv2(io, "exit", &(a), "numeric argument required");
                        2
                    }
                },
            };
            sh.status = code;
            let tio = crate::shell::TOP_IO.with(|t| t.borrow().clone()).unwrap_or_else(|| io.clone());
            let code = sh.run_exit_trap(&tio).unwrap_or(code);
            return Err(Flow::Exit(code));
        }
        "return" => {
            let code = match args.first() {
                None => sh.status,
                Some(a) => match a.parse::<i64>() {
                    Ok(n) => (n & 0xff) as i32,
                    Err(_) => {
                        sh.err_kv2(io, "return", &(a), "numeric argument required");
                        2
                    }
                },
            };
            if sh.func_depth == 0 && sh.source_depth == 0 {
                sh.errmsg(io, "return: can only `return' from a function or sourced script");
                return if sh.opts.posix { Err(Flow::Exit(2)) } else { Ok(2) };
            }
            return Err(Flow::Return(code));
        }
        "break" | "continue" => {
            if args.len() > 1 {
                sh.err_kv(io, name, "too many arguments");
                return Ok(1);
            }
            let n: usize = match args.first() {
                None => 1,
                Some(a) => match a.trim().parse::<i64>() {
                    Ok(k) if k >= 1 => k as usize,
                    Ok(_) => {
                        sh.err_kv2(io, name, a, "loop count out of range");
                        return Ok(1);
                    }
                    Err(_) => {
                        sh.err_kv2(io, name, a, "numeric argument required");
                        return Err(Flow::Exit(2));
                    }
                },
            };
            if sh.loop_depth == 0 {
                sh.errf(io, format_args!("{}: only meaningful in a `for', `while', or `until' loop", name));
                return Ok(0);
            }
            let n = n.min(sh.loop_depth);
            return Err(if name == "break" { Flow::Break(n) } else { Flow::Continue(n) });
        }
        "eval" => {
            let src = args.join(" ");
            if src.trim().is_empty() {
                return Ok(0);
            }
            let (parsed, warnings) = crate::parser::parse_script_collect(&src);
            for (line, msg) in warnings {
                let saved = sh.line;
                sh.line = line;
                sh.errmsg(io, &msg);
                sh.line = saved;
            }
            return match parsed {
                Ok(p) => sh.run_program_top(&p, io, false),
                Err(e) => {
                    // bash's eval diagnostics read `name: eval: line N: message`
                    let name = sh.err_script_name();
                    io.errf(format_args!("{}: eval: line {}: {}\n", name, e.line, e.msg));
                    Ok(2)
                }
            };
        }
        "source" | "." => return source(sh, args, io),
        "test" => {
            test_v_elems(sh, args, io)?;
            test_builtin(sh, args, io)
        }
        "[" => {
            if args.last().map(|s| s.as_str()) != Some("]") {
                sh.errmsg(io, "[: missing `]'");
                2
            } else {
                test_v_elems(sh, &args[..args.len() - 1], io)?;
                test_builtin(sh, &args[..args.len() - 1], io)
            }
        }
        "read" => {
            crate::shell::flush_out();
            let st = read_builtin(sh, args, io);
            if let Some(c) = sh.pending_exit.take() {
                return Err(Flow::Exit(c));
            }
            st
        }
        "jobs" => jobs_builtin(sh, args, io),
        "type" | "which" => type_builtin(sh, name, args, io),
        "command" => return command_builtin(sh, args, io),
        "builtin" => {
            if args.is_empty() {
                0
            } else if is_builtin(&args[0]) {
                return run(sh, args, io);
            } else {
                sh.err_kv2(io, "builtin", &(args[0]), "not a shell builtin");
                1
            }
        }
        "hash" => hash_builtin(sh, args, io),
        "disown" => {
            let j = &mut sh.jobs;
            let specs: Vec<&String> = args.iter().filter(|a| !a.starts_with('-') || a.starts_with("%")).collect();
            if specs.is_empty() || args.iter().any(|a| a == "-a") {
                if args.iter().any(|a| a == "-a") || j.list.len() > 0 && specs.is_empty() {
                    if specs.is_empty() && !args.iter().any(|a| a == "-a") {
                        if let Some(e) = j.list.pop() {
                            std::mem::forget(e);
                        }
                    } else {
                        j.list.drain(..).for_each(std::mem::forget);
                    }
                }
            }
            for sp in specs {
                if let Some(i) = j.find(sp) {
                    std::mem::forget(j.list.remove(i));
                }
            }
            0
        }
        "alias" | "unalias" | "enable" => 0,
        "caller" => caller_builtin(sh, args, io),
        "times" => times_builtin(io),
        "ulimit" => ulimit_builtin(sh, args, io),
        "umask" => umask_builtin(sh, args, io),
        "help" => {
            io.out(concat!("flash-sh ", env!("CARGO_PKG_VERSION"), ": builtins: "));
            io.out(BUILTINS);
            io.out("\napplets: ");
            io.out(crate::applets::names());
            io.out("\n");
            0
        }
        "wait" => return wait_builtin(sh, args, io),
        "trap" => trap(sh, args, io),
        "getopts" => getopts(sh, args, io),
        "let" => {
            let mut v = 0;
            if args.is_empty() {
                sh.errmsg(io, "let: expression expected");
                return Ok(1);
            }
            for a in args {
                let res = crate::arith::eval(a, sh);
                sh.flush_arith_warns(io);
                match res {
                    Ok(x) => v = x,
                    Err(e) => {
                        if crate::arith::is_expr_err(&e) {
                            sh.err_kv(io, "let", &(e));
                        } else {
                            sh.errmsg(io, &e);
                        }
                        if crate::arith::is_unbound(&e) {
                            return Err(crate::shell::Flow::Exit(sh.fatal_status()));
                        }
                        return Ok(1);
                    }
                }
            }
            if v == 0 {
                1
            } else {
                0
            }
        }
        "shopt" => shopt(sh, args, io),
        "pushd" => pushd_builtin(sh, args, io),
        "popd" => popd_builtin(sh, args, io),
        "dirs" => dirs_builtin(sh, args, io),
        "mapfile" | "readarray" => return mapfile(sh, args, io),
        "kill" => kill(sh, args, io),
        "exec" => return sh.exec_builtin(argv, vec![], io),
        _ => 127,
    })
}

fn fmt_dir_entry(sh: &Shell, d: &Path, long: bool) -> String {
    let s = path::to_posix(d);
    if !long {
        if let Some(h) = sh.get_str("HOME") {
            let h = h.trim_end_matches('/');
            if !h.is_empty() {
                if s == h {
                    return "~".to_string();
                }
                if let Some(rest) = s.strip_prefix(h) {
                    if rest.starts_with('/') {
                        return format!("~{}", rest);
                    }
                }
            }
        }
    }
    s
}

fn dir_stack_entries(sh: &Shell) -> Vec<PathBuf> {
    let mut v = vec![sh.cwd.clone()];
    if let Some(r) = sh.rare.as_deref() {
        for d in r.dir_stack.iter().rev() {
            v.push(d.clone());
        }
    }
    v
}

#[inline(never)]
fn print_dirs(sh: &Shell, io: &Io) {
    let v: Vec<String> = dir_stack_entries(sh).iter().map(|d| fmt_dir_entry(sh, d, false)).collect();
    io.out(&v.join(" "));
    io.out("\n");
}

fn parse_stack_offset(arg: &str) -> Option<(bool /* from_top */, usize)> {
    let (from_top, rest) = if let Some(r) = arg.strip_prefix('+') {
        (true, r)
    } else if let Some(r) = arg.strip_prefix('-') {
        (false, r)
    } else {
        return None;
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok().map(|n| (from_top, n))
}

fn resolve_stack_index(from_top: bool, n: usize, len: usize) -> Option<usize> {
    if n >= len {
        None
    } else if from_top {
        Some(n)
    } else {
        Some(len - 1 - n)
    }
}

#[inline(never)]
fn pushd_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut no_cd = false;
    let mut operands: Vec<&str> = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a == "-n" {
            no_cd = true;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 && parse_stack_offset(a).is_none() {
            sh.err_kv2(io, "pushd", &(a), "invalid option");
            return 2;
        }
        operands.push(a.as_str());
    }
    if operands.len() > 1 {
        sh.errmsg(io, "pushd: too many arguments");
        return 1;
    }
    if operands.is_empty() {
        let len = 1 + sh.rare.as_deref().map(|r| r.dir_stack.len()).unwrap_or(0);
        if len < 2 {
            sh.errmsg(io, "pushd: no other directory");
            return 1;
        }
        if no_cd {
            return 0;
        }
        let target_path = sh.rare.as_deref_mut().and_then(|r| r.dir_stack.pop()).unwrap();
        let target_str = path::to_posix(&target_path);
        let old = sh.cwd.clone();
        sh.rare.get_or_insert_with(Default::default).dir_stack.push(old);
        let st = cd_impl(sh, &target_str, false, false, "pushd", io);
        if st != 0 {
            return st;
        }
        print_dirs(sh, io);
        return 0;
    }
    let op = operands[0];
    if !done {
        if let Some((from_top, n)) = parse_stack_offset(op) {
            let mut full = dir_stack_entries(sh);
            let Some(idx) = resolve_stack_index(from_top, n, full.len()) else {
                sh.err_kv2(io, "pushd", &(op), "directory stack index out of range");
                return 1;
            };
            full.rotate_left(idx);
            if no_cd {
                // Keep cwd as slot 0; store rotated slots 1.. in dir_stack (reversed), no output (matches Bash).
                let new_stack: Vec<PathBuf> = full[1..].iter().rev().cloned().collect();
                sh.rare.get_or_insert_with(Default::default).dir_stack = new_stack;
                return 0;
            }
            let target_str = path::to_posix(&full[0]);
            let st = cd_impl(sh, &target_str, false, false, "pushd", io);
            if st != 0 {
                return st;
            }
            let new_stack: Vec<PathBuf> = full[1..].iter().rev().cloned().collect();
            sh.rare.get_or_insert_with(Default::default).dir_stack = new_stack;
            print_dirs(sh, io);
            return 0;
        }
    }
    if no_cd {
        // Bash `pushd -n dir` stores dir as-is at index 1 without changing cwd or checking existence.
        sh.rare.get_or_insert_with(Default::default).dir_stack.push(PathBuf::from(op));
        print_dirs(sh, io);
        return 0;
    }
    let old = sh.cwd.clone();
    let st = cd_impl(sh, op, false, true, "pushd", io);
    if st == 0 {
        sh.rare.get_or_insert_with(Default::default).dir_stack.push(old);
        print_dirs(sh, io);
    }
    st
}

#[inline(never)]
fn popd_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut no_cd = false;
    let mut offset: Option<(&str, bool, usize)> = None;
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a == "-n" {
            no_cd = true;
            continue;
        }
        if let Some((from_top, n)) = parse_stack_offset(a) {
            offset = Some((a.as_str(), from_top, n));
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            sh.err_kv2(io, "popd", &(a), "invalid option");
            return 2;
        }
        sh.err_kv2(io, "popd", &(a), "invalid argument");
        return 2;
    }
    let stack_len = sh.rare.as_deref().map(|r| r.dir_stack.len()).unwrap_or(0);
    if stack_len == 0 {
        sh.errmsg(io, "popd: directory stack empty");
        return 1;
    }
    let total_len = 1 + stack_len;
    let (raw, from_top, n) = offset.unwrap_or(("+0", true, 0));
    let Some(idx) = resolve_stack_index(from_top, n, total_len) else {
        sh.err_kv2(io, "popd", &(raw), "directory stack index out of range");
        return 1;
    };
    if idx == 0 {
        if no_cd {
            // `popd -n` / `popd -n +0`: drop entry 1 without changing cwd.
            sh.rare.as_deref_mut().unwrap().dir_stack.pop();
            print_dirs(sh, io);
            return 0;
        }
        let target = sh.rare.as_deref().unwrap().dir_stack.last().unwrap().clone();
        let target_str = path::to_posix(&target);
        let st = cd_impl(sh, &target_str, false, false, "popd", io);
        if st != 0 {
            return st;
        }
        sh.rare.as_deref_mut().unwrap().dir_stack.pop();
        print_dirs(sh, io);
        return 0;
    }
    // idx > 0: remove entry at index idx from stack (dir_stack is stored reversed).
    let rev_pos = stack_len - idx;
    sh.rare.as_deref_mut().unwrap().dir_stack.remove(rev_pos);
    print_dirs(sh, io);
    0
}

#[inline(never)]
fn dirs_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let (mut clear, mut long, mut per_line, mut verbose) = (false, false, false, false);
    let mut offset: Option<(&str, bool, usize)> = None;
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && (a.starts_with('+') || a.starts_with('-')) {
            if let Some((from_top, n)) = parse_stack_offset(a) {
                offset = Some((a.as_str(), from_top, n));
                continue;
            }
            if a.starts_with('-') && a.len() > 1 {
                for c in a[1..].chars() {
                    match c {
                        'c' => clear = true,
                        'l' => long = true,
                        'p' => per_line = true,
                        'v' => {
                            verbose = true;
                            per_line = true;
                        }
                        _ => {
                            sh.errf(io, format_args!("dirs: -{}: invalid option", c));
                            return 2;
                        }
                    }
                }
                continue;
            }
        }
        sh.err_kv2(io, "dirs", &(a), "invalid number");
        return 1;
    }
    if clear {
        if let Some(r) = sh.rare.as_deref_mut() {
            r.dir_stack.clear();
        }
        return 0;
    }
    let full = dir_stack_entries(sh);
    if let Some((raw, from_top, n)) = offset {
        let Some(idx) = resolve_stack_index(from_top, n, full.len()) else {
            sh.err_kv2(io, "dirs", &(raw), "directory stack index out of range");
            return 1;
        };
        let disp = fmt_dir_entry(sh, &full[idx], long);
        if verbose {
            io.outf(format_args!("{:2}  {}\n", idx, disp));
        } else {
            io.outf(format_args!("{}\n", disp));
        }
        return 0;
    }
    if per_line {
        for (i, d) in full.iter().enumerate() {
            let disp = fmt_dir_entry(sh, d, long);
            if verbose {
                io.outf(format_args!("{:2}  {}\n", i, disp));
            } else {
                io.outf(format_args!("{}\n", disp));
            }
        }
    } else {
        let v: Vec<String> = full.iter().map(|d| fmt_dir_entry(sh, d, long)).collect();
        io.out(&v.join(" "));
        io.out("\n");
    }
    0
}

// ------------------------------------------------------------------ echo

fn write_stdout(sh: &Shell, name: &str, io: &Io, out: &[u8]) -> i32 {
    if out.is_empty() || io.write(1, out) { return 0; }
    if io.fds[1].is_none() {
        sh.errf(io, format_args!("{}: write error: Bad file descriptor", name));
    }
    1
}

fn echo(sh: &Shell, args: &[String], io: &Io) -> i32 {
    echo_impl(Some(sh), args, sh.opts.xpg_echo, io)
}

pub fn echo_direct(args: &[String], io: &Io) -> i32 {
    echo_impl(None, args, false, io)
}

fn echo_impl(sh: Option<&Shell>, args: &[String], init_esc: bool, io: &Io) -> i32 {
    let mut newline = true;
    let mut esc = init_esc;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.len() >= 2 && a.starts_with('-') && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
            for c in a[1..].chars() {
                match c {
                    'n' => newline = false,
                    'e' => esc = true,
                    _ => esc = false,
                }
            }
            i += 1;
        } else {
            break;
        }
    }
    let cap: usize = args[i..].iter().map(|a| a.len() + 1).sum();
    let mut out: Vec<u8> = Vec::with_capacity(cap);
    let mut stop = false;
    for (k, a) in args[i..].iter().enumerate() {
        if k > 0 {
            out.push(b' ');
        }
        if esc {
            let (bs, st) = interpret_escapes_bytes(a, 1, true);
            out.extend_from_slice(&bs);
            if st {
                stop = true;
                break;
            }
        } else {
            out.extend_from_slice(&crate::shell::decode_raw_bytes(a));
        }
    }
    if newline && !stop {
        out.push(b'\n');
    }
    if let Some(s) = sh {
        write_stdout(s, "echo", io, &out)
    } else if out.is_empty() || io.write(1, &out) {
        0
    } else {
        1
    }
}

fn push_char_raw(out: &mut Vec<u8>, c: char) {
    let u = c as u32;
    if (0x10FF80..=0x10FFFF).contains(&u) {
        out.push((u - 0x10FF00) as u8);
    } else {
        let mut tmp = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
    }
}

/// Byte-accurate backslash escapes for `echo -e`, `printf %b`, and `${v@E}`.
/// `\xHH` and octal `\NNN` / `\0NNN` emit raw bytes; `\uXXXX` / `\UXXXXXXXX` emit UTF-8.
/// `oct_mode`: 0 = `$'...'`/`@E` (`\ddd`), 1 = `echo -e` (`\0ddd`), 2 = `printf %b` (`\0ddd` or `\ddd`).
pub fn interpret_escapes_bytes(s: &str, oct_mode: u8, allow_stop_c: bool) -> (Vec<u8>, bool) {
    let cs: Vec<char> = s.chars().collect();
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c != '\\' || i + 1 >= cs.len() {
            push_char_raw(&mut out, c);
            i += 1;
            continue;
        }
        let e = cs[i + 1];
        i += 2;
        match e {
            'n' => out.push(b'\n'),
            't' => out.push(b'\t'),
            'r' => out.push(b'\r'),
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'f' => out.push(0x0c),
            'v' => out.push(0x0b),
            'e' | 'E' => out.push(0x1b),
            '\\' => out.push(b'\\'),
            'c' if allow_stop_c => return (out, true),
            '0' if oct_mode >= 1 => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 3 && i < cs.len() && cs[i].is_digit(8) {
                    v = v * 8 + cs[i].to_digit(8).unwrap();
                    i += 1;
                    k += 1;
                }
                out.push((v & 0xff) as u8);
            }
            '0'..='7' if oct_mode != 1 => {
                let mut v = e.to_digit(8).unwrap();
                let mut k = 1;
                while k < 3 && i < cs.len() && cs[i].is_digit(8) {
                    v = v * 8 + cs[i].to_digit(8).unwrap();
                    i += 1;
                    k += 1;
                }
                out.push((v & 0xff) as u8);
            }
            'x' => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 2 && i < cs.len() && cs[i].is_ascii_hexdigit() {
                    v = v * 16 + cs[i].to_digit(16).unwrap();
                    i += 1;
                    k += 1;
                }
                if k == 0 {
                    out.extend_from_slice(b"\\x");
                } else {
                    out.push((v & 0xff) as u8);
                }
            }
            'u' | 'U' => {
                let max = if e == 'u' { 4 } else { 8 };
                let mut v = 0u32;
                let mut k = 0;
                while k < max && i < cs.len() && cs[i].is_ascii_hexdigit() {
                    v = v * 16 + cs[i].to_digit(16).unwrap();
                    i += 1;
                    k += 1;
                }
                if k == 0 {
                    out.push(b'\\');
                    push_char_raw(&mut out, e);
                } else {
                    push_char_raw(&mut out, char::from_u32(v).unwrap_or('?'));
                }
            }
            other => {
                out.push(b'\\');
                push_char_raw(&mut out, other);
            }
        }
    }
    (out, false)
}

/// Backslash escapes for `${v@E}`. Returns (encoded_text, saw \c).
pub fn interpret_escapes(s: &str, echo_style: bool) -> (String, bool) {
    let (bs, stop) = interpret_escapes_bytes(s, u8::from(echo_style), echo_style);
    (crate::shell::encode_raw_bytes(&bs), stop)
}

/// Parse and apply a POSIX symbolic mode string (`[ugoa]*([+-=][rwxXstugo]*)+`, comma-separated).
/// `empty_who_mask`: mask applied when `who` is omitted (e.g. `sh.umask` for `chmod`/`mkdir`, `0` for `umask`).
pub fn apply_symbolic_mode(cur: u32, spec: &str, empty_who_mask: u32, is_dir: bool) -> Result<u32, String> {
    if spec.is_empty() {
        return Err(format!("invalid mode: '{}'", spec));
    }
    let mut mode = cur;
    for clause in spec.split(',') {
        if clause.is_empty() {
            return Err(format!("invalid mode: '{}'", spec));
        }
        let bytes = clause.as_bytes();
        let mut i = 0;
        let mut who: u32 = 0;
        let mut who_explicit = false;
        while i < bytes.len() {
            match bytes[i] {
                b'u' => { who |= 0o700; who_explicit = true; i += 1; }
                b'g' => { who |= 0o070; who_explicit = true; i += 1; }
                b'o' => { who |= 0o007; who_explicit = true; i += 1; }
                b'a' => { who |= 0o777; who_explicit = true; i += 1; }
                _ => break,
            }
        }
        if !who_explicit {
            who = 0o777 & !empty_who_mask;
        }
        if i >= bytes.len() || !matches!(bytes[i], b'+' | b'-' | b'=') {
            return Err(format!("invalid mode: '{}'", spec));
        }
        while i < bytes.len() {
            let op = bytes[i];
            if !matches!(op, b'+' | b'-' | b'=') {
                return Err(format!("invalid mode: '{}'", spec));
            }
            i += 1;
            let mut perm: u32 = 0;
            let mut special: u32 = 0;
            while i < bytes.len() && !matches!(bytes[i], b'+' | b'-' | b'=') {
                match bytes[i] {
                    b'r' => perm |= 0o444,
                    b'w' => perm |= 0o222,
                    b'x' => perm |= 0o111,
                    b'X' => {
                        if is_dir || (mode & 0o111) != 0 {
                            perm |= 0o111;
                        }
                    }
                    b's' => {
                        if (who & 0o700) != 0 { special |= 0o4000; }
                        if (who & 0o070) != 0 { special |= 0o2000; }
                    }
                    b't' => {
                        if !who_explicit || (who & 0o007) != 0 {
                            special |= 0o1000;
                        }
                    }
                    b'u' => {
                        let bits = (mode >> 6) & 7;
                        perm |= (bits << 6) | (bits << 3) | bits;
                    }
                    b'g' => {
                        let bits = (mode >> 3) & 7;
                        perm |= (bits << 6) | (bits << 3) | bits;
                    }
                    b'o' => {
                        let bits = mode & 7;
                        perm |= (bits << 6) | (bits << 3) | bits;
                    }
                    _ => return Err(format!("invalid mode: '{}'", spec)),
                }
                i += 1;
            }
            let masked = (perm & who) | special;
            match op {
                b'+' => mode |= masked,
                b'-' => mode &= !masked,
                b'=' => {
                    let clear_special = if !who_explicit {
                        0o7000
                    } else {
                        let mut cs = 0;
                        if (who & 0o700) != 0 { cs |= 0o4000; }
                        if (who & 0o070) != 0 { cs |= 0o2000; }
                        if (who & 0o007) != 0 { cs |= 0o1000; }
                        cs
                    };
                    mode = (mode & !(who | clear_special)) | masked;
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(mode)
}

#[inline(never)]
fn umask_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut symbolic = false;
    let mut reusable = false;
    let mut operands: Vec<&str> = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'S' => symbolic = true,
                    'p' => reusable = true,
                    _ => {
                        sh.errf(io, format_args!("umask: -{}: invalid option", c));
                        return 2;
                    }
                }
            }
        } else {
            operands.push(a.as_str());
        }
    }
    let fmt_sym = |m: u32| -> String {
        let fmt_perm = |bits: u32| -> String {
            let mut s = String::new();
            if bits & 4 != 0 { s.push('r'); }
            if bits & 2 != 0 { s.push('w'); }
            if bits & 1 != 0 { s.push('x'); }
            s
        };
        let inv = (!m) & 0o777;
        format!("u={},g={},o={}", fmt_perm((inv >> 6) & 7), fmt_perm((inv >> 3) & 7), fmt_perm(inv & 7))
    };
    if operands.is_empty() {
        let m = sh.umask & 0o777;
        if symbolic {
            let sym = fmt_sym(m);
            if reusable {
                io.outf(format_args!("umask -S {}\n", sym));
            } else {
                io.outf(format_args!("{}\n", sym));
            }
        } else if reusable {
            io.outf(format_args!("umask {:04o}\n", m));
        } else {
            io.outf(format_args!("{:04o}\n", m));
        }
        return 0;
    }
    let spec = operands[0];
    let new_mask = if !spec.is_empty() && spec.bytes().all(|b| b.is_ascii_digit()) {
        if !spec.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            sh.err_kv2(io, "umask", &(spec), "octal number out of range");
            return 1;
        }
        match u32::from_str_radix(spec, 8) {
            Ok(v) if v <= 0o7777 => v & 0o777,
            _ => {
                sh.err_kv2(io, "umask", &(spec), "octal number out of range");
                return 1;
            }
        }
    } else {
        let cur_perm = (!sh.umask) & 0o777;
        match apply_symbolic_mode(cur_perm, spec, 0, false) {
            Ok(p) => (!p) & 0o777,
            Err(_) => {
                sh.err_kv2(io, "umask", &(spec), "invalid symbolic mode or octal mask");
                return 1;
            }
        }
    };
    sh.umask = new_mask;
    // subshells are threads: theirs stays on the thread (see umask.rs)
    if !cfg!(test) && sh.subshell == 0 {
        crate::umask::set_process_umask(new_mask);
    } else {
        crate::umask::set_thread(new_mask);
    }
    if symbolic {
        io.outf(format_args!("{}\n", fmt_sym(new_mask)));
    }
    0
}

#[inline(never)]
fn ulimit_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut hard = false;
    let mut soft = false;
    let mut show_all = false;
    let mut res_flag: Option<char> = None;
    let mut val_arg: Option<&str> = None;
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'H' => hard = true,
                    'S' => soft = true,
                    'a' => show_all = true,
                    'b' | 'c' | 'd' | 'e' | 'f' | 'i' | 'k' | 'l' | 'm' | 'n' | 'p' | 'P'
                    | 'q' | 'r' | 'R' | 's' | 't' | 'T' | 'u' | 'v' | 'w' | 'x' => {
                        res_flag = Some(c);
                    }
                    _ => {
                        sh.errf(io, format_args!("ulimit: -{}: invalid option", c));
                        return 2;
                    }
                }
            }
        } else {
            done = true;
            if val_arg.is_none() {
                val_arg = Some(a.as_str());
            }
        }
    }
    let flag = res_flag.unwrap_or('f');
    if let Some(v) = val_arg {
        if !matches!(v, "unlimited" | "soft" | "hard") && (v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit())) {
            sh.err_kv2(io, "ulimit", &(v), "invalid number");
            return 1;
        }
    }
    #[cfg(unix)]
    {
        fn unix_res(flag: char) -> Option<(libc::c_int, u64)> {
            // (RLIMIT_*, block_scale)
            match flag {
                'c' => Some((libc::RLIMIT_CORE as libc::c_int, 512)),
                'd' => Some((libc::RLIMIT_DATA as libc::c_int, 1024)),
                'f' => Some((libc::RLIMIT_FSIZE as libc::c_int, 512)),
                'n' => Some((libc::RLIMIT_NOFILE as libc::c_int, 1)),
                's' => Some((libc::RLIMIT_STACK as libc::c_int, 1024)),
                't' => Some((libc::RLIMIT_CPU as libc::c_int, 1)),
                'v' => Some((libc::RLIMIT_AS as libc::c_int, 1024)),
                #[cfg(target_os = "linux")]
                'l' => Some((libc::RLIMIT_MEMLOCK as libc::c_int, 1024)),
                #[cfg(target_os = "linux")]
                'u' => Some((libc::RLIMIT_NPROC as libc::c_int, 1)),
                _ => None,
            }
        }
        fn fmt_rlim(val: libc::rlim_t, scale: u64) -> String {
            if val == libc::RLIM_INFINITY {
                "unlimited".into()
            } else {
                ((val as u64) / scale).to_string()
            }
        }
        if let Some(v) = val_arg {
            let Some((res, scale)) = unix_res(flag) else {
                sh.errf(io, format_args!("ulimit: -{}: cannot modify limit: unsupported resource", flag));
                return 1;
            };
            let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if unsafe { libc::getrlimit(res as _, &mut rl) } != 0 {
                sh.errmsg(io, "ulimit: cannot get limit");
                return 1;
            }
            let target: libc::rlim_t = match v {
                "unlimited" => libc::RLIM_INFINITY,
                "soft" => rl.rlim_cur,
                "hard" => rl.rlim_max,
                _ => match v.parse::<u64>().ok().and_then(|n| n.checked_mul(scale)) {
                    Some(n) => n as libc::rlim_t,
                    None => {
                        sh.err_kv2(io, "ulimit", &(v), "limit out of range");
                        return 1;
                    }
                },
            };
            if !hard && !soft {
                rl.rlim_cur = target;
                rl.rlim_max = target;
            } else {
                if soft { rl.rlim_cur = target; }
                if hard { rl.rlim_max = target; }
            }
            if unsafe { libc::setrlimit(res as _, &rl) } != 0 {
                sh.errf(io, format_args!("ulimit: -{}: cannot modify limit: Operation not permitted", flag));
                return 1;
            }
            return 0;
        }
        let use_hard = hard && !soft;
        if show_all {
            for (label, f) in [
                ("core file size          (blocks, -c)", 'c'),
                ("data seg size           (kbytes, -d)", 'd'),
                ("file size               (blocks, -f)", 'f'),
                ("open files                      (-n)", 'n'),
                ("stack size              (kbytes, -s)", 's'),
                ("cpu time               (seconds, -t)", 't'),
                ("virtual memory          (kbytes, -v)", 'v'),
            ] {
                if let Some((res, scale)) = unix_res(f) {
                    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                    if unsafe { libc::getrlimit(res as _, &mut rl) } == 0 {
                        let v = if use_hard { rl.rlim_max } else { rl.rlim_cur };
                        io.outf(format_args!("{} {}\n", label, fmt_rlim(v, scale)));
                    }
                }
            }
            return 0;
        }
        if let Some((res, scale)) = unix_res(flag) {
            let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if unsafe { libc::getrlimit(res as _, &mut rl) } == 0 {
                let v = if use_hard { rl.rlim_max } else { rl.rlim_cur };
                io.outf(format_args!("{}\n", fmt_rlim(v, scale)));
                return 0;
            }
        }
        io.out("unlimited\n");
        return 0;
    }
    #[cfg(not(unix))]
    {
        let _ = (hard, soft, flag);
        if val_arg.is_some() {
            sh.errmsg(io, "ulimit: modifying resource limits is not supported on this platform");
            return 1;
        }
        if show_all {
            io.out("file size               (blocks, -f) unlimited\nopen files                      (-n) unlimited\nstack size              (kbytes, -s) unlimited\n");
        } else {
            io.out("unlimited\n");
        }
        0
    }
}

// ---------------------------------------------------------------- printf

fn printf_builtin(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    let mut args = args;
    let mut var = None;
    while let Some(a) = args.first().map(|s| s.as_str()) {
        if a == "--" {
            args = &args[1..];
            break;
        }
        if !a.starts_with('-') || a.len() == 1 {
            break;
        }
        if a == "-v" {
            if args.len() < 2 {
                sh.errmsg(io, "printf: -v: option requires an argument");
                sh.errmsg(io, "printf: usage: printf [-v var] format [arguments]");
                return Ok(2);
            }
            var = Some(args[1].clone());
            args = &args[2..];
        } else if let Some(rest) = a.strip_prefix("-v") {
            var = Some(rest.to_string());
            args = &args[1..];
        } else {
            let bad = a.chars().nth(1).unwrap_or('?');
            sh.errf(io, format_args!("printf: -{}: invalid option", bad));
            sh.errmsg(io, "printf: usage: printf [-v var] format [arguments]");
            return Ok(2);
        }
    }
    if args.is_empty() {
        sh.errmsg(io, "printf: usage: printf [-v var] format [arguments]");
        return Ok(2);
    }
    let (out, st, errs) = format_printf_bytes(sh, &args[0], &args[1..]);
    for e in errs {
        sh.err_kv(io, "printf", &(e));
    }
    match var {
        Some(v) => {
            // Bash stores C strings in variables: truncate formatted output at first NUL.
            let truncated = out.split(|&b| b == 0).next().unwrap_or_default();
            let out_str = crate::shell::encode_raw_bytes(truncated);
            // `printf -v 'a[SUB]'`: SUB is evaluated like an assignment's; an error fails the
            // command instead of writing to element 0 or using the raw text as a key
            let r = match sh.elem_target(&v, io)? {
                Ok(crate::expand::ElemTarget::Var(n)) => sh.set_var(&n, out_str),
                Ok(crate::expand::ElemTarget::Elem(n, k, i)) => sh.set_elem(&n, &k, i, out_str),
                Ok(crate::expand::ElemTarget::All) => Err(format!("{}: bad array subscript", v)),
                Err(crate::expand::TargetErr::BadSub) => return Ok(1),
                Err(crate::expand::TargetErr::Invalid) => {
                    sh.errf(io, format_args!("printf: `{}': not a valid identifier", v));
                    return Ok(2);
                }
            };
            if let Err(e) = r {
                sh.errmsg(io, &e);
                if crate::arith::is_expr_err(&e) {
                    return Err(Flow::IntArith(1));
                }
                return Ok(1);
            }
        }
        None => return Ok(st | write_stdout(sh, "printf", io, &out)),
    }
    Ok(st)
}

#[cold]
#[inline(never)]
fn printf_is_c_locale(sh: &Shell) -> bool {
    for k in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Some(v) = sh.lookup(k) {
            if !v.unset {
                if let Value::Str(s) = &v.val {
                    if !s.is_empty() {
                        return crate::applets::text::is_c_locale_val(Some(s.as_str()));
                    }
                } else if let Some(s) = v.scalar() {
                    if !s.is_empty() {
                        return crate::applets::text::is_c_locale_val(Some(s.as_str()));
                    }
                }
            }
        }
    }
    false
}

fn char_const_val(a: &str, sh: &Shell, c_locale: &mut Option<bool>) -> Option<u64> {
    let rest = a.strip_prefix('\'').or_else(|| a.strip_prefix('"'))?;
    let is_c = *c_locale.get_or_insert_with(|| printf_is_c_locale(sh));
    if is_c {
        let raw = crate::shell::decode_raw_bytes(rest);
        Some(raw.first().copied().unwrap_or(0) as u64)
    } else {
        Some(rest.chars().next().map_or(0, |c| c as u32 as u64))
    }
}

/// Core integer prefix scanner matching C `strtoimax(..., 0)` / `strtoumax(..., 0)`.
/// Returns `(neg, magnitude, overflow, base, leftover, had_digits)`.
fn scan_c_int(t: &str) -> (bool, u128, bool, u32, &str, bool) {
    let (neg, body) = if let Some(b) = t.strip_prefix('-') {
        (true, b)
    } else if let Some(b) = t.strip_prefix('+') {
        (false, b)
    } else {
        (false, t)
    };
    let (base, digits_src) = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if h.as_bytes().first().is_some_and(|b| b.is_ascii_hexdigit()) {
            (16u32, h)
        } else {
            // "0x..." with non-hex after 'x': strtol parses "0" with leftover "x..."
            (10u32, body)
        }
    } else if body.starts_with('0') {
        (8u32, body)
    } else {
        (10u32, body)
    };
    let mut mag: u128 = 0;
    let mut overflow = false;
    let mut consumed = 0usize;
    for (idx, ch) in digits_src.char_indices() {
        let Some(d) = ch.to_digit(base) else { break };
        consumed = idx + ch.len_utf8();
        match mag.checked_mul(base as u128).and_then(|v| v.checked_add(d as u128)) {
            Some(v) => mag = v,
            None => {
                mag = u128::MAX;
                overflow = true;
            }
        }
    }
    let leftover = &digits_src[consumed..];
    (neg, mag, overflow, base, leftover, consumed > 0)
}

fn parse_int_arg(a: &str, sh: &Shell, c_locale: &mut Option<bool>, errs: &mut Vec<String>) -> (i64, bool) {
    if let Some(v) = char_const_val(a, sh, c_locale) {
        return (v as i64, true);
    }
    let t = a.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() {
        errs.push(format!("{}: invalid number", a));
        return (0, false);
    }
    let (neg, mag, overflow, base, leftover, had_digits) = scan_c_int(t);
    if !had_digits {
        errs.push(format!("{}: invalid number", a));
        return (0, false);
    }
    let (val, out_of_range) = if !neg {
        if overflow || mag > i64::MAX as u128 {
            (i64::MAX, true)
        } else {
            (mag as i64, false)
        }
    } else {
        let min_mag = (i64::MAX as u128) + 1;
        if overflow || mag > min_mag {
            (i64::MIN, true)
        } else if mag == min_mag {
            (i64::MIN, false)
        } else {
            (-(mag as i64), false)
        }
    };
    if !leftover.is_empty() {
        let msg = match base {
            8 => format!("{}: invalid octal number", a),
            16 => format!("{}: invalid hex number", a),
            _ => format!("{}: invalid number", a),
        };
        errs.push(msg);
        return (val, false);
    }
    if out_of_range {
        errs.push(format!("warning: {}: Numerical result out of range", a));
    }
    (val, true)
}

fn parse_uint_arg(a: &str, sh: &Shell, c_locale: &mut Option<bool>, errs: &mut Vec<String>) -> (u64, bool) {
    if let Some(v) = char_const_val(a, sh, c_locale) {
        return (v, true);
    }
    let t = a.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() {
        errs.push(format!("{}: invalid number", a));
        return (0, false);
    }
    let (neg, mag, overflow, base, leftover, had_digits) = scan_c_int(t);
    if !had_digits {
        errs.push(format!("{}: invalid number", a));
        return (0, false);
    }
    let (val, out_of_range) = if overflow || mag > u64::MAX as u128 {
        (u64::MAX, true)
    } else if neg {
        ((mag as u64).wrapping_neg(), false)
    } else {
        (mag as u64, false)
    };
    if !leftover.is_empty() {
        let msg = match base {
            8 => format!("{}: invalid octal number", a),
            16 => format!("{}: invalid hex number", a),
            _ => format!("{}: invalid number", a),
        };
        errs.push(msg);
        return (val, false);
    }
    if out_of_range {
        errs.push(format!("warning: {}: Numerical result out of range", a));
    }
    (val, true)
}

/// Parse a C hexadecimal floating-point prefix (`[+-]?0[xX]([0-9a-fA-F]+(\.[0-9a-fA-F]*)?|\.[0-9a-fA-F]+)([pP][+-]?\d+)?`).
/// Returns `(value, bytes_consumed)`.
pub fn parse_hex_float_prefix(s: &str) -> Option<(f64, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    if i + 2 > b.len() || b[i] != b'0' || !matches!(b[i + 1], b'x' | b'X') {
        return None;
    }
    i += 2;
    let mut sig: u64 = 0;
    let mut bits_used: u32 = 0;
    let mut extra_exp: i64 = 0;
    let mut any_digit = false;
    let mut sticky = false;
    let mut push_nibble = |d: u8, is_frac: bool| {
        if sig == 0 && d == 0 {
            if is_frac {
                extra_exp -= 4;
            }
            return;
        }
        if bits_used <= 56 {
            sig = (sig << 4) | (d as u64);
            bits_used += 4;
            if is_frac {
                extra_exp -= 4;
            }
        } else {
            if d != 0 {
                sticky = true;
            }
            if !is_frac {
                extra_exp += 4;
            }
        }
    };
    while i < b.len() && b[i].is_ascii_hexdigit() {
        any_digit = true;
        let d = (b[i] as char).to_digit(16).unwrap() as u8;
        push_nibble(d, false);
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_hexdigit() {
            any_digit = true;
            let d = (b[i] as char).to_digit(16).unwrap() as u8;
            push_nibble(d, true);
            i += 1;
        }
    }
    if !any_digit {
        return None;
    }
    let mut p_exp: i64 = 0;
    if i < b.len() && matches!(b[i], b'p' | b'P') {
        let save = i;
        i += 1;
        let mut eneg = false;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            eneg = b[i] == b'-';
            i += 1;
        }
        let estart = i;
        while i < b.len() && b[i].is_ascii_digit() {
            p_exp = p_exp.saturating_mul(10).saturating_add((b[i] - b'0') as i64);
            i += 1;
        }
        if i == estart {
            i = save;
            p_exp = 0;
        } else if eneg {
            p_exp = -p_exp;
        }
    }
    let mut val = if sig == 0 {
        0.0f64
    } else {
        let mut v = sig as f64;
        if sticky {
            v += 0.5;
        }
        let mut exp = p_exp.saturating_add(extra_exp);
        if exp > 2048 {
            f64::INFINITY
        } else if exp < -2048 {
            0.0
        } else {
            while exp > 1000 {
                v *= 2.0f64.powi(1000);
                exp -= 1000;
            }
            while exp < -1000 {
                v *= 2.0f64.powi(-1000);
                exp += 1000;
            }
            v * 2.0f64.powi(exp as i32)
        }
    };
    if neg {
        val = -val;
    }
    Some((val, i))
}

/// Scan longest valid C `strtod` floating-point prefix. Returns `(value, bytes_consumed)`.
fn scan_c_float_prefix(s: &str) -> Option<(f64, usize)> {
    if let Some(res) = parse_hex_float_prefix(s) {
        return Some(res);
    }
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let rem = &s[i..];
    let lower_head: String = rem.chars().take(8).map(|c| c.to_ascii_lowercase()).collect();
    if lower_head.starts_with("infinity") {
        let end = i + 8;
        return s[..end].parse::<f64>().ok().map(|v| (v, end));
    }
    if lower_head.starts_with("inf") {
        let end = i + 3;
        return s[..end].parse::<f64>().ok().map(|v| (v, end));
    }
    if lower_head.starts_with("nan") {
        let mut end = i + 3;
        if end < b.len() && b[end] == b'(' {
            let mut k = end + 1;
            while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                k += 1;
            }
            if k < b.len() && b[k] == b')' {
                end = k + 1;
            }
        }
        let v = if s.starts_with('-') { -f64::NAN } else { f64::NAN };
        return Some((v, end));
    }
    let dstart = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i > dstart;
    let mut frac_digits = false;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let fstart = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i > fstart;
    }
    if !int_digits && !frac_digits {
        return None;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        let save = i;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let estart = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == estart {
            i = save;
        }
    }
    let val = s[..i].parse::<f64>().ok()?;
    Some((val, i))
}

fn parse_float_arg(a: &str, sh: &Shell, c_locale: &mut Option<bool>, errs: &mut Vec<String>) -> (f64, bool) {
    if let Some(v) = char_const_val(a, sh, c_locale) {
        return (v as f64, true);
    }
    let t = a.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() {
        errs.push(format!("{}: invalid number", a));
        return (0.0, false);
    }
    match scan_c_float_prefix(t) {
        Some((v, n)) if n == t.len() => (v, true),
        Some((v, _)) => {
            errs.push(format!("{}: invalid number", a));
            (v, false)
        }
        None => {
            errs.push(format!("{}: invalid number", a));
            (0.0, false)
        }
    }
}

pub fn c_exp(v: f64, prec: usize, upper: bool) -> String {
    if v.is_nan() {
        return if upper { "NAN" } else { "nan" }.into();
    }
    if v.is_infinite() {
        return if upper { "INF" } else { "inf" }.into();
    }
    let prec = prec.min(1024);
    if v == 0.0 {
        let m = format!("{:.*}", prec, 0.0);
        return format!("{}{}+00", m, if upper { 'E' } else { 'e' });
    }
    let s = format!("{:.*e}", prec, v);
    let Some((m, e)) = s.split_once('e') else {
        return s;
    };
    let ev: i32 = e.parse().unwrap_or(0);
    format!("{}{}{}{:02}", m, if upper { 'E' } else { 'e' }, if ev < 0 { '-' } else { '+' }, ev.unsigned_abs())
}

pub fn c_general(v: f64, prec: usize, upper: bool, alt: bool) -> String {
    if v.is_nan() {
        return if upper { "NAN" } else { "nan" }.into();
    }
    if v.is_infinite() {
        return if upper { "INF" } else { "inf" }.into();
    }
    let p = if prec == 0 { 1 } else { prec.min(1024) };
    if v == 0.0 {
        return "0".into();
    }
    let exp = v.abs().log10().floor() as i32;
    // use exponent of rounded value
    let es = format!("{:.*e}", p - 1, v);
    let exp = es.split_once('e').map(|(_, e)| e.parse::<i32>().unwrap_or(exp)).unwrap_or(exp);
    let mut s = if exp < -4 || exp >= p as i32 {
        c_exp(v, p - 1, upper)
    } else {
        format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, v)
    };
    if !alt {
        if let Some(epos) = s.find(['e', 'E']) {
            let (m, e) = s.split_at(epos);
            let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
            s = format!("{}{}", m, e);
        } else if s.contains('.') {
            s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        }
    }
    s
}

#[cold]
#[inline(never)]
pub fn c_hex_float(v: f64, prec: Option<usize>, upper: bool, alt: bool) -> String {
    let hex_digits = if upper { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
    let px = if upper { "0X" } else { "0x" };
    let pp = if upper { 'P' } else { 'p' };
    if v == 0.0 {
        let mut s = String::from(px);
        s.push('0');
        if let Some(p) = prec {
            if p > 0 || alt {
                s.push('.');
                for _ in 0..p { s.push('0'); }
            }
        } else if alt {
            s.push('.');
        }
        s.push(pp);
        s.push_str("+0");
        return s;
    }
    let bits = v.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac_bits = bits & ((1u64 << 52) - 1);
    #[allow(unused_mut)]
    let (mut exp, mut sig) = if exp_bits == 0 {
        let mut s = frac_bits;
        let mut e = -1022i32;
        while (s & (1u64 << 52)) == 0 {
            s <<= 1;
            e -= 1;
        }
        (e, s)
    } else {
        (exp_bits - 1023, (1u64 << 52) | frac_bits)
    };
    // On Linux x86_64, bash's printf uses 80-bit long double where the leading hex digit is 8..f.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        sig <<= 3;
        exp -= 3;
    }
    // sig now has leading hex digit in bits 52..55 and 13 fractional hex nibbles in bits 0..51.
    let mut lead = ((sig >> 52) & 0xf) as u8;
    let mut frac = sig & ((1u64 << 52) - 1);
    let mut nibs = [0u8; 13];
    let mut nib_len = 13usize;
    let mut extra_zeros = 0usize;
    if let Some(p) = prec {
        if p < 13 {
            let rem_bits = (13 - p) * 4;
            let mask = (1u64 << rem_bits) - 1;
            let half = 1u64 << (rem_bits - 1);
            let rem = frac & mask;
            let kept = frac >> rem_bits;
            let round_up = rem > half || (rem == half && ((kept & 1) == 1 || (p == 0 && (lead & 1) == 1)));
            if round_up {
                let inc = kept + 1;
                if p == 0 || inc >= (1u64 << (p * 4)) {
                    lead += 1;
                    frac = 0;
                } else {
                    frac = inc << rem_bits;
                }
                if lead >= 16 {
                    lead >>= 4;
                    exp += 4;
                }
            }
            nib_len = p;
        } else {
            extra_zeros = p - 13;
        }
    }
    for (idx, slot) in nibs.iter_mut().enumerate() {
        *slot = ((frac >> ((12 - idx) * 4)) & 0xf) as u8;
    }
    if prec.is_none() {
        while nib_len > 0 && nibs[nib_len - 1] == 0 {
            nib_len -= 1;
        }
    }
    let mut s = String::with_capacity(24 + extra_zeros);
    s.push_str(px);
    s.push(hex_digits[lead as usize] as char);
    if nib_len > 0 || extra_zeros > 0 || alt {
        s.push('.');
        for &n in &nibs[..nib_len] {
            s.push(hex_digits[n as usize] as char);
        }
        for _ in 0..extra_zeros {
            s.push('0');
        }
    }
    s.push(pp);
    s.push(if exp < 0 { '-' } else { '+' });
    s.push_str(&exp.unsigned_abs().to_string());
    s
}

/// strftime for printf `%(fmt)T`, in UTC.
pub fn strftime_utc(fmt: &str, t: i64) -> String {
    crate::applets::sys_ops::format_date(fmt, t, 0, 0, "UTC")
}

pub fn shell_quote(s: &str) -> String {
    shell_quote_locale(s, false)
}

pub fn shell_quote_locale(s: &str, c_locale: bool) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if c_locale {
        let raw = crate::shell::decode_raw_bytes(s);
        if raw.iter().any(|&b| b < 0x20 || b >= 0x7f) {
            use std::fmt::Write as _;
            let mut o = String::from("$'");
            for &b in raw.iter() {
                match b {
                    b'\n' => o.push_str("\\n"),
                    b'\t' => o.push_str("\\t"),
                    b'\r' => o.push_str("\\r"),
                    0x1b => o.push_str("\\E"),
                    0x07 => o.push_str("\\a"),
                    0x08 => o.push_str("\\b"),
                    0x0c => o.push_str("\\f"),
                    0x0b => o.push_str("\\v"),
                    b'\\' => o.push_str("\\\\"),
                    b'\'' => o.push_str("\\'"),
                    b if b < 0x20 || b >= 0x7f => {
                        let _ = write!(o, "\\{:03o}", b);
                    }
                    b => o.push(b as char),
                }
            }
            o.push('\'');
            return o;
        }
    }
    if s.chars().any(|c| c.is_control()) {
        return crate::expand::quote_q(s);
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./=:,+@%^".contains(c) || (!c.is_ascii() && !c.is_control());
    if s.chars().all(plain) {
        return s.to_string();
    }
    let mut o = String::new();
    for c in s.chars() {
        if plain(c) {
            o.push(c);
        } else {
            o.push('\\');
            o.push(c);
        }
    }
    o
}

/// Byte-accurate printf formatter. Returns (raw output bytes, status, error messages).
fn format_printf_bytes(sh: &mut Shell, fmt: &str, args: &[String]) -> (Vec<u8>, i32, Vec<String>) {
    let f: Vec<char> = fmt.chars().collect();
    let mut c_locale: Option<bool> = None;
    let mut out: Vec<u8> = Vec::new();
    let mut ai = 0usize;
    let mut st = 0;
    let mut errs = vec![];
    loop {
        let start_ai = ai;
        let start_len = out.len();
        let mut i = 0;
        let mut used_arg = false;
        while i < f.len() {
            let c = f[i];
            if c == '\\' {
                // escapes in format string (\c is NOT a stop here, only inside %b)
                let mut j = i + 1;
                if j >= f.len() {
                    out.push(b'\\');
                    i += 1;
                    continue;
                }
                if f[j].is_digit(8) {
                    let mut v = 0u32;
                    let mut k = 0;
                    while k < 3 && j < f.len() && f[j].is_digit(8) {
                        v = v * 8 + f[j].to_digit(8).unwrap();
                        j += 1;
                        k += 1;
                    }
                    out.push((v & 0xff) as u8);
                    i = j;
                    continue;
                }
                match f[j] {
                    'x' => {
                        let mut p = j + 1;
                        let mut v = 0u32;
                        let mut k = 0;
                        while k < 2 && p < f.len() && f[p].is_ascii_hexdigit() {
                            v = v * 16 + f[p].to_digit(16).unwrap();
                            p += 1;
                            k += 1;
                        }
                        if k > 0 {
                            out.push((v & 0xff) as u8);
                            i = p;
                        } else {
                            errs.push("missing hex digit for \\x".into());
                            out.extend_from_slice(b"\\x");
                            i += 2;
                        }
                        continue;
                    }
                    'u' | 'U' => {
                        let max = if f[j] == 'u' { 4 } else { 8 };
                        let mut p = j + 1;
                        let mut v = 0u32;
                        let mut k = 0;
                        while k < max && p < f.len() && f[p].is_ascii_hexdigit() {
                            v = v * 16 + f[p].to_digit(16).unwrap();
                            p += 1;
                            k += 1;
                        }
                        if k > 0 {
                            push_char_raw(&mut out, char::from_u32(v).unwrap_or('?'));
                            i = p;
                        } else {
                            errs.push(format!("missing unicode digit for \\{}", f[j]));
                            out.push(b'\\');
                            push_char_raw(&mut out, f[j]);
                            i += 2;
                        }
                        continue;
                    }
                    _ => {
                        let seg: String = f[i..(i + 2).min(f.len())].iter().collect();
                        let (bs, _) = interpret_escapes_bytes(&seg, 0, false);
                        out.extend_from_slice(&bs);
                        i += 2;
                        continue;
                    }
                }
            }
            if c != '%' {
                push_char_raw(&mut out, c);
                i += 1;
                continue;
            }
            if f.get(i + 1) == Some(&'%') {
                out.push(b'%');
                i += 2;
                continue;
            }
            // %[flags][width][.prec]conv
            let mut j = i + 1;
            let mut flags = String::new();
            while j < f.len() && "-+ #0".contains(f[j]) {
                flags.push(f[j]);
                j += 1;
            }
            const MAX_PRINTF_PAD: usize = 1024 * 1024;
            let mut width: Option<usize> = None;
            if j < f.len() && f[j] == '*' {
                let (w, ok) = parse_int_arg(args.get(ai).map(|s| s.as_str()).unwrap_or("0"), sh, &mut c_locale, &mut errs);
                if !ok {
                    st = 1;
                }
                ai += 1;
                used_arg = true;
                if w < 0 {
                    flags.push('-');
                }
                width = Some((w.unsigned_abs() as usize).min(MAX_PRINTF_PAD));
                j += 1;
            } else {
                let ws = j;
                while j < f.len() && f[j].is_ascii_digit() {
                    j += 1;
                }
                if j > ws {
                    width = Some(
                        f[ws..j]
                            .iter()
                            .collect::<String>()
                            .parse::<usize>()
                            .unwrap_or(MAX_PRINTF_PAD)
                            .min(MAX_PRINTF_PAD),
                    );
                }
            }
            let mut prec: Option<usize> = None;
            if j < f.len() && f[j] == '.' {
                j += 1;
                if j < f.len() && f[j] == '*' {
                    let (p, ok) = parse_int_arg(args.get(ai).map(|s| s.as_str()).unwrap_or("0"), sh, &mut c_locale, &mut errs);
                    if !ok {
                        st = 1;
                    }
                    ai += 1;
                    used_arg = true;
                    prec = if p < 0 { None } else { Some((p as usize).min(MAX_PRINTF_PAD)) };
                    j += 1;
                } else {
                    let ps = j;
                    while j < f.len() && f[j].is_ascii_digit() {
                        j += 1;
                    }
                    prec = Some(if j == ps {
                        0
                    } else {
                        f[ps..j]
                            .iter()
                            .collect::<String>()
                            .parse::<usize>()
                            .unwrap_or(MAX_PRINTF_PAD)
                            .min(MAX_PRINTF_PAD)
                    });
                }
            }
            if j < f.len() && f[j] == '(' {
                if let Some(close) = f[j..].iter().position(|&c| c == ')').map(|k| j + k) {
                    if f.get(close + 1) == Some(&'T') {
                        let tf: String = f[j + 1..close].iter().collect();
                        let arg = args.get(ai).map(String::as_str);
                        ai += 1;
                        used_arg = true;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let t = match arg.map(str::trim) {
                            None | Some("") | Some("-1") | Some("-2") => now,
                            Some(a) => {
                                let (n, ok) = parse_int_arg(a, sh, &mut c_locale, &mut errs);
                                if !ok {
                                    st = 1;
                                }
                                n
                            }
                        };
                        let mut body = strftime_utc(&tf, t);
                        if let Some(p) = prec {
                            body = body.chars().take(p).collect();
                        }
                        let w = width.unwrap_or(0);
                        if body.len() < w {
                            let pad = " ".repeat(w - body.len());
                            body = if flags.contains('-') { body + &pad } else { pad + &body };
                        }
                        out.extend_from_slice(body.as_bytes());
                        i = close + 2;
                        continue;
                    }
                }
            }
            // length modifiers
            while j < f.len() && "hlLjzt".contains(f[j]) {
                j += 1;
            }
            if j >= f.len() {
                for &ch in &f[i..] {
                    push_char_raw(&mut out, ch);
                }
                break;
            }
            let conv = f[j];
            i = j + 1;
            let arg = args.get(ai).map(String::as_str);
            if !matches!(conv, '%') {
                ai += 1;
                used_arg = true;
            }
            let left = flags.contains('-');
            let zero = flags.contains('0') && !left;
            let body: Vec<u8> = match conv {
                'n' => {
                    if let Some(name) = arg.filter(|n| !n.is_empty()) {
                        if !crate::parser::is_name(name) {
                            errs.push(format!("printf: `{}': not a valid identifier", name));
                            return (out, 1, errs);
                        }
                        if let Err(e) = sh.set_var_int(name, (out.len() - start_len) as i64) {
                            errs.push(format!("printf: {}", e));
                            return (out, 1, errs);
                        }
                    }
                    continue;
                }
                's' => {
                    let a = arg.unwrap_or_default();
                    let raw = crate::shell::decode_raw_bytes(a);
                    if let Some(p) = prec {
                        raw[..raw.len().min(p)].to_vec()
                    } else {
                        raw.into_owned()
                    }
                }
                'b' => {
                    let (bs, stop) = interpret_escapes_bytes(arg.unwrap_or_default(), 2, true);
                    if stop {
                        out.extend_from_slice(&bs);
                        return (out, st, errs);
                    }
                    bs
                }
                'q' => {
                    let a = arg.unwrap_or_default();
                    let is_c = *c_locale.get_or_insert_with(|| printf_is_c_locale(sh));
                    let mut bs = shell_quote_locale(a, is_c).into_bytes();
                    if let Some(p) = prec {
                        bs.truncate(p);
                    }
                    bs
                }
                'Q' => {
                    let a = arg.unwrap_or_default();
                    let is_c = *c_locale.get_or_insert_with(|| printf_is_c_locale(sh));
                    let quoted = if let Some(p) = prec {
                        let raw = crate::shell::decode_raw_bytes(a);
                        shell_quote_locale(&crate::shell::encode_raw_bytes(&raw[..raw.len().min(p)]), is_c)
                    } else {
                        shell_quote_locale(a, is_c)
                    };
                    quoted.into_bytes()
                }
                'c' => {
                    let a = arg.unwrap_or_default();
                    let raw = crate::shell::decode_raw_bytes(a);
                    raw.first().map(|&b| vec![b]).unwrap_or_default()
                }
                'd' | 'i' => {
                    let (v, ok) = parse_int_arg(arg.unwrap_or("0"), sh, &mut c_locale, &mut errs);
                    if !ok {
                        st = 1;
                    }
                    let mut digits = if v == 0 && prec == Some(0) {
                        String::new()
                    } else {
                        v.unsigned_abs().to_string()
                    };
                    if let Some(p) = prec {
                        if digits.len() < p {
                            let mut z = "0".repeat(p - digits.len());
                            z.push_str(&digits);
                            digits = z;
                        }
                    }
                    let sign = if v < 0 {
                        "-"
                    } else if flags.contains('+') {
                        "+"
                    } else if flags.contains(' ') {
                        " "
                    } else {
                        ""
                    };
                    if zero && prec.is_none() {
                        let w = width.unwrap_or(0);
                        let cur = sign.len() + digits.len();
                        if cur < w {
                            let mut z = "0".repeat(w - cur);
                            z.push_str(&digits);
                            digits = z;
                        }
                    }
                    if sign.is_empty() {
                        digits.into_bytes()
                    } else {
                        let mut b = Vec::with_capacity(sign.len() + digits.len());
                        b.extend_from_slice(sign.as_bytes());
                        b.extend_from_slice(digits.as_bytes());
                        b
                    }
                }
                'u' | 'x' | 'X' | 'o' => {
                    let (v, ok) = parse_uint_arg(arg.unwrap_or("0"), sh, &mut c_locale, &mut errs);
                    if !ok {
                        st = 1;
                    }
                    let mut digits = if v == 0 && prec == Some(0) {
                        String::new()
                    } else {
                        match conv {
                            'x' => format!("{:x}", v),
                            'X' => format!("{:X}", v),
                            'o' => format!("{:o}", v),
                            _ => v.to_string(),
                        }
                    };
                    if let Some(p) = prec {
                        if digits.len() < p {
                            let mut z = "0".repeat(p - digits.len());
                            z.push_str(&digits);
                            digits = z;
                        }
                    }
                    if flags.contains('#') && conv == 'o' && !digits.starts_with('0') {
                        digits.insert(0, '0');
                    }
                    let alt_prefix = if flags.contains('#') && v != 0 {
                        match conv {
                            'x' => "0x",
                            'X' => "0X",
                            _ => "",
                        }
                    } else {
                        ""
                    };
                    if zero && prec.is_none() {
                        let w = width.unwrap_or(0);
                        let cur = alt_prefix.len() + digits.len();
                        if cur < w {
                            let mut z = "0".repeat(w - cur);
                            z.push_str(&digits);
                            digits = z;
                        }
                    }
                    if alt_prefix.is_empty() {
                        digits.into_bytes()
                    } else {
                        let mut b = Vec::with_capacity(alt_prefix.len() + digits.len());
                        b.extend_from_slice(alt_prefix.as_bytes());
                        b.extend_from_slice(digits.as_bytes());
                        b
                    }
                }
                'f' | 'F' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A' => {
                    let (v, ok) = parse_float_arg(arg.unwrap_or("0"), sh, &mut c_locale, &mut errs);
                    if !ok {
                        st = 1;
                    }
                    let p = prec.unwrap_or(6).min(1024);
                    let upper = matches!(conv, 'F' | 'E' | 'G' | 'A');
                    let mut s = if v.is_nan() {
                        if upper { "NAN" } else { "nan" }.into()
                    } else if v.is_infinite() {
                        if upper { "INF" } else { "inf" }.into()
                    } else {
                        match conv {
                            'f' | 'F' if p == 0 && flags.contains('#') => format!("{:.0}.", v.abs()),
                            'f' | 'F' => format!("{:.*}", p, v.abs()),
                            'e' | 'E' => c_exp(v.abs(), p, conv == 'E'),
                            'a' | 'A' => c_hex_float(v.abs(), prec.map(|x| x.min(1024)), conv == 'A', flags.contains('#')),
                            _ => c_general(v.abs(), p, conv == 'G', flags.contains('#')),
                        }
                    };
                    let sign = if v.is_sign_negative() && !v.is_nan() {
                        "-"
                    } else if flags.contains('+') {
                        "+"
                    } else if flags.contains(' ') {
                        " "
                    } else {
                        ""
                    };
                    if zero && v.is_finite() {
                        let w = width.unwrap_or(0);
                        if s.len() + sign.len() < w {
                            let pad = "0".repeat(w - s.len() - sign.len());
                            if matches!(conv, 'a' | 'A') && s.len() >= 2 {
                                s.insert_str(2, &pad);
                            } else {
                                s = pad + &s;
                            }
                        }
                    }
                    format!("{}{}", sign, s).into_bytes()
                }
                other => {
                    errs.push(format!("%{}: invalid format character", other));
                    st = 1;
                    return (out, st, errs);
                }
            };
            // bash pads to a width in bytes, not characters
            let len = body.len();
            let w = width.unwrap_or(0);
            if len < w {
                if left {
                    out.extend_from_slice(&body);
                    out.resize(out.len() + (w - len), b' ');
                } else {
                    out.resize(out.len() + (w - len), b' ');
                    out.extend_from_slice(&body);
                }
            } else {
                out.extend_from_slice(&body);
            }
        }
        if ai >= args.len() || !used_arg || ai == start_ai {
            break;
        }
    }
    (out, st, errs)
}

// -------------------------------------------------------------------- cd

fn canonicalize_clean(p: &Path) -> std::io::Result<PathBuf> {
    let c = std::fs::canonicalize(p)?;
    #[cfg(windows)]
    {
        let s = c.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                return Ok(PathBuf::from(stripped));
            }
        }
    }
    Ok(c)
}

fn cd_allows_cdpath(target: &str) -> bool {
    if target.is_empty() || target == "-" || target == "." || target == ".." {
        return false;
    }
    if target.starts_with('/') || target.starts_with("./") || target.starts_with("../") {
        return false;
    }
    if path::IS_WIN {
        let b = target.as_bytes();
        if target.starts_with('\\') || target.starts_with(".\\") || target.starts_with("..\\") {
            return false;
        }
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return false;
        }
    }
    true
}

fn cd_logical_path(cwd: &Path, target: &str) -> Result<PathBuf, &'static str> {
    let raw = path::resolve(cwd, target);
    let mut cur = PathBuf::new();
    for comp in raw.components() {
        use std::path::Component::*;
        match comp {
            Prefix(_) | RootDir => cur.push(comp.as_os_str()),
            CurDir => {}
            Normal(s) => cur.push(s),
            ParentDir => {
                match std::fs::metadata(&cur) {
                    Ok(m) if m.is_dir() => {
                        cur.pop();
                    }
                    Ok(_) => return Err("Not a directory"),
                    Err(_) => return Err("No such file or directory"),
                }
            }
        }
    }
    if cur.as_os_str().is_empty() {
        cur.push(".");
    }
    Ok(cur)
}

fn cd_impl(sh: &mut Shell, target: &str, physical: bool, use_cdpath: bool, cmd_name: &str, io: &Io) -> i32 {
    let mut print = false;
    let mut resolved: Option<PathBuf> = None;

    if use_cdpath && cd_allows_cdpath(target) {
        if let Some(cdpath) = sh.get_str("CDPATH") {
            if !cdpath.is_empty() {
                for entry in cdpath.split(':') {
                    let base = if entry.is_empty() { sh.cwd.clone() } else { path::resolve(&sh.cwd, entry) };
                    let cand = path::resolve(&base, target);
                    let check = if physical {
                        canonicalize_clean(&cand).ok()
                    } else {
                        match cd_logical_path(&base, target) {
                            Ok(norm) if norm.is_dir() => Some(norm),
                            _ => canonicalize_clean(&cand).ok().filter(|d| d.is_dir()),
                        }
                    };
                    if let Some(dir) = check {
                        if dir.is_dir() && std::fs::read_dir(&dir).is_ok() {
                            if !entry.is_empty() {
                                print = true;
                            }
                            resolved = Some(dir);
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut err_why: Option<&'static str> = None;
    let p = match resolved {
        Some(dir) => dir,
        None => {
            let cand = path::resolve(&sh.cwd, target);
            if physical {
                match canonicalize_clean(&cand) {
                    Ok(c) => c,
                    Err(_) => {
                        if let Err(w) = cd_logical_path(&sh.cwd, target) {
                            err_why = Some(w);
                        }
                        path::normalize(&cand)
                    }
                }
            } else {
                match cd_logical_path(&sh.cwd, target) {
                    Ok(norm) if norm.is_dir() => norm,
                    Ok(norm) => {
                        // Logical target did not resolve to a directory (e.g. `link/../sub`):
                        // Bash falls back to physical resolution before failing.
                        if let Ok(phys) = canonicalize_clean(&cand) {
                            if phys.is_dir() {
                                phys
                            } else {
                                norm
                            }
                        } else {
                            norm
                        }
                    }
                    Err(why) => {
                        err_why = Some(why);
                        path::normalize(&cand)
                    }
                }
            }
        }
    };
    if err_why.is_some() || !p.is_dir() {
        let why = err_why.unwrap_or_else(|| if p.exists() { "Not a directory" } else { "No such file or directory" });
        sh.errf(io, format_args!("{}: {}: {}", cmd_name, target, why));
        return 1;
    }
    if std::fs::read_dir(&p).is_err() {
        sh.err_kv2(io, cmd_name, &(target), "Permission denied");
        return 1;
    }
    let cwd_ok = sh.set_cwd(p, io);
    if print {
        io.outf(format_args!("{}\n", path::to_posix(&sh.cwd)));
    }
    if cwd_ok { 0 } else { 1 }
}

#[inline(never)]
fn cd(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut physical = false;
    let mut operands: Vec<&String> = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'L' => physical = false,
                    'P' => physical = true,
                    'e' | '@' => {}
                    _ => {
                        sh.errf(io, format_args!("cd: -{}: invalid option", c));
                        return 2;
                    }
                }
            }
            continue;
        }
        operands.push(a);
    }
    let mut print = false;
    let mut use_cdpath = true;
    let target = match operands.first() {
        None => {
            use_cdpath = false;
            match sh.get_str("HOME") {
                Some(h) => h,
                None => {
                    sh.errmsg(io, "cd: HOME not set");
                    return 1;
                }
            }
        }
        Some(a) if a.as_str() == "-" => {
            use_cdpath = false;
            match sh.get_str("OLDPWD") {
                Some(o) => {
                    print = true;
                    o
                }
                None => {
                    sh.errmsg(io, "cd: OLDPWD not set");
                    return 1;
                }
            }
        }
        Some(a) => (*a).clone(),
    };
    if operands.len() > 1 {
        sh.errmsg(io, "cd: too many arguments");
        return 1;
    }
    let st = cd_impl(sh, &target, physical, use_cdpath, "cd", io);
    if st == 0 && print {
        io.outf(format_args!("{}\n", path::to_posix(&sh.cwd)));
    }
    st
}

// ------------------------------------------------------------- declare

fn sorted_vars(sh: &Shell) -> Vec<(&String, &Var)> {
    let mut names: Vec<_> = sh.globals.iter().collect();
    for frame in &sh.locals {
        names.retain(|(n, _)| !frame.contains_key(*n));
        names.extend(frame);
    }
    crate::applets::sort_cold(&mut names, |a, b| a.0.cmp(b.0));
    names
}

pub fn declare(sh: &mut Shell, cmd: &str, args: Vec<DeclArg<'_>>, io: &Io) -> R<i32> {
    let mut flags_on = String::new();
    let mut flags_off = String::new();
    let mut items = vec![];
    let mut opts_done = false;
    for a in args {
        match a {
            DeclArg::Word(w) if !opts_done && (w.starts_with('-') || w.starts_with('+')) && w.len() > 1 => {
                if w == "--" {
                    opts_done = true;
                    continue;
                }
                if w.starts_with('-') {
                    flags_on.push_str(&w[1..]);
                } else {
                    flags_off.push_str(&w[1..]);
                }
            }
            other => {
                opts_done = true;
                items.push(other)
            }
        }
    }
    let is_local = cmd == "local" || ((cmd == "declare" || cmd == "typeset") && !flags_on.contains('g') && sh.func_depth > 0);
    if cmd == "local" && sh.func_depth == 0 {
        sh.errmsg(io, "local: can only be used in a function");
        return Ok(1);
    }
    let export = cmd == "export" || flags_on.contains('x');
    let unexport = flags_off.contains('x') || (cmd == "export" && flags_on.contains('n'));
    let readonly = cmd == "readonly" || flags_on.contains('r');
    if flags_on.contains('f') || flags_on.contains('F') {
        let mut_func_flags = (cmd == "export" || cmd == "readonly" || flags_on.contains('x') || flags_on.contains('r')
            || flags_off.contains('x') || flags_off.contains('r'))
            && !flags_on.contains('F')
            && !flags_on.contains('p');
        let func_flag_str = |e: &crate::shell::FuncEntry| -> String {
            let mut fl = String::from("-f");
            if e.readonly { fl.push('r'); }
            if e.exported { fl.push('x'); }
            fl
        };
        if mut_func_flags && !items.is_empty() {
            let mut st = 0;
            for i in &items {
                if let DeclArg::Word(w) = i {
                    if let Some(e) = sh.funcs.get_mut(w) {
                        if flags_off.contains('r') && e.readonly {
                            sh.err_kv2(io, cmd, w, "readonly function");
                            st = 1;
                            continue;
                        }
                        if readonly {
                            std::sync::Arc::make_mut(e).readonly = true;
                        }
                        if export || unexport {
                            std::sync::Arc::make_mut(e).exported = !unexport;
                        }
                    } else {
                        if cmd == "readonly" || cmd == "export" {
                            sh.err_kv2(io, cmd, w, "not a function");
                        }
                        st = 1;
                    }
                }
            }
            return Ok(st);
        }
        // list functions
        let mut names: Vec<String> = sh.funcs.keys().cloned().collect();
        crate::applets::sort_strs(&mut names);
        let mut st = 0;
        if items.is_empty() {
            for n in names {
                if let Some(e) = sh.funcs.get(&n) {
                    if export && !e.exported { continue; }
                    if readonly && !e.readonly { continue; }
                    if flags_on.contains('F') {
                        io.outf(format_args!("declare {} {}\n", func_flag_str(e), n));
                    } else {
                        io.out(&format_func_entry(&n, e));
                        if e.exported || e.readonly || cmd == "export" || cmd == "readonly" {
                            io.outf(format_args!("declare {} {}\n", func_flag_str(e), n));
                        }
                    }
                }
            }
        } else {
            for i in &items {
                if let DeclArg::Word(w) = i {
                    if let Some(e) = sh.funcs.get(w) {
                        if flags_on.contains('F') {
                            io.outf(format_args!("{}\n", w));
                        } else {
                            io.out(&format_func_entry(w, e));
                            if flags_on.contains('p') && (e.exported || e.readonly) {
                                io.outf(format_args!("declare {} {}\n", func_flag_str(e), w));
                            }
                        }
                    } else {
                        st = 1;
                    }
                }
            }
        }
        return Ok(st);
    }
    if items.is_empty() {
        // bash: attribute flags filter the listing (declare -u / -l / -c / -i / -a / -A / -n)
        let attr_match = |v: &Var| -> bool {
            if flags_on.contains('a') && !matches!(v.val, Value::Arr(_)) { return false; }
            if flags_on.contains('A') && !matches!(v.val, Value::Assoc(_)) { return false; }
            if flags_on.contains('i') && !v.integer { return false; }
            if flags_on.contains('n') && !v.nref { return false; }
            !['u', 'l', 'c'].iter().any(|&c| flags_on.contains(c) && v.case != c as u8)
        };
        if cmd == "local" {
            // Print ONLY variables in the current function's local frame (never globals/env).
            if let Some(frame) = sh.locals.last() {
                let mut vars: Vec<(&String, &Var)> = frame.iter().collect();
                crate::applets::sort_cold(&mut vars, |a, b| a.0.cmp(b.0));
                for (k, v) in vars {
                    if export && !v.exported { continue; }
                    if readonly && !v.readonly { continue; }
                    if !attr_match(v) { continue; }
                    io.outf(format_args!("{}\n", describe_var(k, v)));
                }
            }
            return Ok(0);
        }
        // print variables
        for (k, v) in sorted_vars(sh) {
            if (export || cmd == "export") && !v.exported {
                continue;
            }
            if readonly && !v.readonly {
                continue;
            }
            if !attr_match(v) { continue; }
            io.outf(format_args!("{}\n", describe_var(k, v)));
        }
        return Ok(0);
    }
    enum AssignRef<'a> { Borrow(&'a Assign), Owned(Assign) }
    impl<'a> AssignRef<'a> {
        fn get(&self) -> &Assign { match self { Self::Borrow(a) => a, Self::Owned(a) => a } }
    }
    let temp_env = if sh.temp_frame { sh.locals.pop() } else { None };
    let res: R<i32> = (|| {
    let mut st = 0;
    for it in items {
        let (name, assign): (String, Option<AssignRef<'_>>) = match it {
            DeclArg::Word(w) if cmd == "local" && w == "-" => {
                sh.local_opts.get_or_insert(sh.opts.set);
                continue;
            }
            DeclArg::Assign(a) => (a.name.clone(), Some(AssignRef::Borrow(a))),
            DeclArg::Word(w) => {
                if let Some(eq) = w.find('=') {
                    let (n, v) = w.split_at(eq);
                    let (n, append) = match n.strip_suffix('+') {
                        Some(x) => (x.to_string(), true),
                        None => (n.to_string(), false),
                    };
                    let (n, index) = match n.find('[') {
                        Some(o) => (n[..o].to_string(), Some(crate::ast::Word { parts: vec![crate::ast::WordPart::SQ(n[o + 1..].trim_end_matches(']').to_string())] })),
                        None => (n, None),
                    };
                    let a = Assign {
                        name: n.clone(),
                        index,
                        append,
                        value: crate::ast::AssignValue::Scalar(crate::ast::Word { parts: vec![crate::ast::WordPart::SQ(v[1..].to_string())] }),
                    };
                    (n, Some(AssignRef::Owned(a)))
                } else {
                    (w, None)
                }
            }
        };
        if !crate::parser::is_name(&name) {
            sh.errf(io, format_args!("{}: `{}': not a valid identifier", cmd, name));
            st = 1;
            continue;
        }
        if flags_on.contains('p') {
            match temp_env.as_ref().and_then(|m| m.get(&name)).or_else(|| sh.lookup_raw(&name)) {
                Some(v) => {
                    if v.unset {
                        // dynamic specials (RANDOM / SRANDOM / BASHPID / HISTCMD) keep an unset
                        // placeholder carrying the integer attribute; show the computed value
                        if let Some(val) = sh.get_str(&name) {
                            let filled = Var { val: Value::Str(val), unset: false, ..v.clone() };
                            io.outf(format_args!("{}\n", describe_var(&name, &filled)));
                            continue;
                        }
                    }
                    io.outf(format_args!("{}\n", describe_var(&name, v)));
                }
                None => {
                    sh.err_kv2(io, "declare", &(name), "not found");
                    st = 1;
                }
            }
            continue;
        }
        // Bash 5.3 still resolves a subscripted assignment through the visible
        // array. Whole-array and scalar declarations with -g target globals.
        let global = flags_on.contains('g') && matches!(cmd, "declare" | "typeset")
            && !assign.as_ref().is_some_and(|a| a.get().index.is_some());
        if is_local && sh.globals.get(&name).is_some_and(|v| v.readonly) {
            sh.err_kv2(io, cmd, &(name), "readonly variable");
            st = 1;
            continue;
        }
        if is_local {
            let exists_here = sh.locals.last().map_or(false, |f| f.contains_key(&name));
            if !exists_here {
                let inherit = flags_on.contains('I') || sh.opts.misc_shopt.iter().any(|x| x == "localvar_inherit");
                sh.declare_local_inherit(&name, inherit);
            }
        }
        if flags_on.contains('n') && cmd != "export" {
            // nameref: store the target name itself, never resolved through
            let target = match &assign {
                Some(a) => match &a.get().value {
                    crate::ast::AssignValue::Scalar(w) => sh.expand_nosplit(w, io)?,
                    _ => String::new(),
                },
                None => String::new(),
            };
            let v = Var { nref: true, unset: assign.is_none(), ..Var::new(target) };
            if let Some(binding) = if global { sh.globals.get_mut(&name) } else { sh.lookup_mut_raw(&name) } {
                *binding = v;
            } else {
                sh.globals.insert(name.clone(), v);
            }
            sh.has_nref = true;
            continue;
        }
        if assign.is_some() && sh.binding(&name, global).is_some_and(|v| v.readonly) {
            sh.errf(io, format_args!("{}: readonly variable", name));
            st = 1;
            continue;
        }
        if flags_on.contains(['a', 'A', 'i', 'l', 'u', 'c']) || flags_off.contains(['i', 'l', 'u', 'c']) {
            if sh.binding(&name, global).is_none() {
                sh.globals.insert(name.clone(), Var { unset: true, ..Var::new(String::new()) });
            }
            if let Some(v) = sh.binding_mut(&name, global) {
                if flags_on.contains('A') && !matches!(v.val, Value::Assoc(_)) {
                    v.val = Value::Assoc(crate::shell::AMap::default());
                } else if flags_on.contains('a') {
                    if let Value::Str(s) = &mut v.val {
                        let mut m = BTreeMap::new();
                        if !v.unset { m.insert(0, std::mem::take(s)); }
                        v.val = Value::Arr(m);
                    } else if let Value::Int(n) = v.val {
                        let mut m = BTreeMap::new();
                        if !v.unset { m.insert(0, n.to_string()); }
                        v.val = Value::Arr(m);
                    }
                }
                if flags_on.contains('i') { v.integer = true; }
                if flags_off.contains('i') { v.integer = false; }
                // bash: exactly one case flag sets the attribute; two or more
                // cancel out entirely; +flag clears a matching attribute. Changing
                // the attribute never re-converts the already stored value.
                let case_flags = flags_on.contains('u') as u8 + flags_on.contains('l') as u8 + flags_on.contains('c') as u8;
                if case_flags == 1 {
                    v.case = if flags_on.contains('u') { b'u' } else if flags_on.contains('l') { b'l' } else { b'c' };
                } else if case_flags > 1 {
                    v.case = 0;
                } else if v.case != 0 && flags_off.contains(v.case as char) {
                    v.case = 0;
                }
            }
        }
        if let Some(a) = assign {
            match sh.do_assign(a.get(), io, global)? {
                Ok(()) => {}
                Err(e) => {
                    // an integer variable's arithmetic failing ends the script like bash
                    // (`declare: 5/0: division by 0 ...`, status 1)
                    if crate::arith::is_expr_err(&e) {
                        sh.errf(io, format_args!("{}: {}", cmd, e));
                        return Err(crate::shell::Flow::IntArith(1));
                    }
                    sh.errmsg(io, &e);
                    if crate::arith::is_unbound(&e) {
                        return Err(crate::shell::Flow::Exit(sh.fatal_status()));
                    }
                    st = 1;
                    continue;
                }
            }
        } else if let Some(tv) = temp_env.as_ref().and_then(|m| m.get(&name)) {
            // Prefix assignment (`K=inner export K` / `readonly K` / `declare -x K` / `local K`):
            // promote the temporary binding into the target scope (exported for non-local).
            if sh.binding(&name, global).is_some_and(|v| v.readonly) {
                sh.errf(io, format_args!("{}: readonly variable", name));
                st = 1;
                continue;
            }
            let promote_export = !is_local;
            if let Some(v) = sh.binding_mut(&name, global) {
                v.val = tv.val.clone();
                v.unset = false;
                if promote_export { v.exported = true; }
            } else {
                let mut nv = tv.clone();
                nv.exported = promote_export;
                sh.globals.insert(name.clone(), nv);
            }
        } else if (export || readonly) && sh.binding(&name, global).is_none() {
            sh.globals.insert(name.clone(), Var { unset: true, ..Var::new(String::new()) });
        }
        if export || unexport || readonly {
            if let Some(v) = if global { sh.globals.get_mut(&name) } else { sh.lookup_mut_raw(&name) } {
                if export || unexport { v.exported = !unexport; }
                v.readonly |= readonly;
            }
        }
    }
    Ok(st)
    })();
    if let Some(te) = temp_env {
        sh.locals.push(te);
    }
    res
}

#[inline(never)]
fn describe_var(name: &str, v: &Var) -> String {
    use std::fmt::Write as _;
    let fl = v.flags();
    let mut out = String::with_capacity(name.len() + 24);
    out.push_str("declare ");
    if fl.is_empty() {
        out.push_str("--");
    } else {
        out.push('-');
        out.push_str(&fl);
    }
    out.push(' ');
    out.push_str(name);
    if v.unset {
        return out;
    }
    out.push('=');
    match &v.val {
        Value::Str(s) => {
            out.push('"');
            for c in s.chars() {
                if matches!(c, '\\' | '"' | '$' | '`') {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
        }
        Value::Int(n) => {
            let _ = write!(out, "\"{}\"", n);
        }
        Value::Arr(m) => {
            out.push('(');
            for (idx, (k, v)) in m.iter().enumerate() {
                if idx > 0 { out.push(' '); }
                let _ = write!(out, "[{}]=\"", k);
                for c in v.chars() {
                    if c == '"' { out.push('\\'); }
                    out.push(c);
                }
                out.push('"');
            }
            out.push(')');
        }
        Value::Assoc(m) => {
            out.push('(');
            for (idx, (k, v)) in m.iter().enumerate() {
                if idx > 0 { out.push(' '); }
                out.push('[');
                out.push_str(&crate::expand::quote_key(k));
                out.push_str("]=\"");
                for c in v.chars() {
                    if c == '"' { out.push('\\'); }
                    out.push(c);
                }
                out.push('"');
            }
            out.push_str(" )");
        }
    }
    out
}

// ------------------------------------------------------------------ set

// Prefix '+' = default on, '-' = default off (packed into one &str to avoid static pointer/reloc tables).
const SHOPT_MISC: &str = "-extglob -expand_aliases +checkwinsize -histappend +extquote +progcomp +promptvars +sourcepath +globasciiranges +cmdhist +complete_fullquote +force_fignore +hostcomplete +interactive_comments +patsub_replacement -shift_verbose -assoc_expand_once -localvar_inherit -extdebug -gnu_errfmt -dirspell -cdspell -autocd -cdable_vars -checkhash -checkjobs -direxpand -execfail +globskipdots -huponexit -lithist -login_shell -mailwarn -no_empty_cmd_completion -noexpand_translation +progcomp_alias -restricted_shell";

pub fn shopt_is_enabled(opts: &crate::shell::Opts, name: &str) -> bool {
    match name {
        "nullglob" => opts.nullglob,
        "dotglob" => opts.dotglob,
        "globstar" => opts.globstar,
        "nocasematch" => opts.nocasematch,
        "failglob" => opts.failglob,
        "nocaseglob" => opts.nocaseglob,
        "inherit_errexit" => opts.inherit_errexit,
        "lastpipe" => opts.lastpipe,
        "localvar_unset" => opts.localvar_unset,
        "varredir_close" => opts.varredir_close,
        "xpg_echo" => opts.xpg_echo,
        _ => match SHOPT_MISC.split(' ').find(|e| &e[1..] == name) {
            Some(entry) => (entry.as_bytes()[0] == b'+') ^ opts.misc_shopt.iter().any(|x| x == name),
            None => false,
        },
    }
}

fn set_opt_entries(sh: &Shell) -> [(&'static str, bool); 26] {
    [
        ("allexport", sh.opts.allexport),
        ("braceexpand", !sh.opts.nobraceexpand),
        ("emacs", false),
        ("errexit", sh.opts.errexit),
        ("errtrace", sh.opts.errtrace),
        ("functrace", sh.opts.functrace),
        ("hashall", true),
        ("histexpand", false),
        ("history", false),
        ("ignoreeof", false),
        ("interactive-comments", true),
        ("keyword", false),
        ("monitor", sh.opts.monitor),
        ("noclobber", sh.opts.noclobber),
        ("noexec", sh.opts.noexec),
        ("noglob", sh.opts.noglob),
        ("nolog", false),
        ("notify", false),
        ("nounset", sh.opts.nounset),
        ("onecmd", false),
        ("physical", false),
        ("pipefail", sh.opts.pipefail),
        ("posix", sh.opts.posix),
        ("privileged", false),
        ("verbose", false),
        ("xtrace", sh.opts.xtrace),
    ]
}

pub fn shellopts_string(sh: &Shell) -> String {
    let mut out = String::new();
    for (n, v) in set_opt_entries(sh) {
        if v {
            if !out.is_empty() { out.push(':'); }
            out.push_str(n);
        }
    }
    out
}

pub fn bashopts_string(sh: &Shell) -> String {
    let mut names: Vec<&str> = Vec::new();
    for (n, v) in [
        ("dotglob", sh.opts.dotglob),
        ("failglob", sh.opts.failglob),
        ("globstar", sh.opts.globstar),
        ("inherit_errexit", sh.opts.inherit_errexit),
        ("lastpipe", sh.opts.lastpipe),
        ("localvar_unset", sh.opts.localvar_unset),
        ("nocaseglob", sh.opts.nocaseglob),
        ("nocasematch", sh.opts.nocasematch),
        ("nullglob", sh.opts.nullglob),
        ("varredir_close", sh.opts.varredir_close),
        ("xpg_echo", sh.opts.xpg_echo),
    ] {
        if v { names.push(n); }
    }
    for e in SHOPT_MISC.split(' ') {
        let name = &e[1..];
        let default_on = e.as_bytes()[0] == b'+';
        if default_on ^ sh.opts.misc_shopt.iter().any(|x| x == name) {
            names.push(name);
        }
    }
    crate::applets::sort_cold(&mut names, |a, b| a.cmp(b));
    names.join(":")
}

pub fn set_opt(sh: &mut Shell, name: &str, on: bool) -> bool {
    const IGNORED: &str = "verbose v hashall h notify b vi emacs interactive-comments histexpand H history ignoreeof nolog physical P keyword k onecmd t privileged p";
    match name {
        "errexit" | "e" => sh.opts.errexit = on,
        "errtrace" | "E" => sh.opts.errtrace = on,
        "functrace" | "T" => sh.opts.functrace = on,
        "nounset" | "u" => sh.opts.nounset = on,
        "monitor" | "m" => sh.opts.monitor = on,
        "pipefail" => sh.opts.pipefail = on,
        "xtrace" | "x" => sh.opts.xtrace = on,
        "noglob" | "f" => sh.opts.noglob = on,
        "noclobber" | "C" => sh.opts.noclobber = on,
        "allexport" | "a" => sh.opts.allexport = on,
        "noexec" | "n" => sh.opts.noexec = on,
        "braceexpand" | "B" => sh.opts.nobraceexpand = !on,
        "posix" => {
            sh.opts.posix = on;
            if on { sh.opts.inherit_errexit = true; }
        }
        _ if IGNORED.split(' ').any(|x| x == name) => {}
        _ => return false,
    }
    true
}

#[inline(never)]
fn set_builtin(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    if args.is_empty() {
        for (k, v) in sorted_vars(sh) {
            if let Some(s) = v.scalar() {
                io.outf(format_args!("{}={}\n", k, shell_quote(&s)));
            }
        }
        return Ok(0);
    }
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            sh.pos = args[i + 1..].to_vec();
            sh.pos_replaced = true;
            return Ok(0);
        }
        if a == "-" {
            sh.opts.xtrace = false;
            sh.pos = args[i + 1..].to_vec();
            sh.pos_replaced = true;
            return Ok(0);
        }
        if (a.starts_with('-') || a.starts_with('+')) && a.len() > 1 {
            let on = a.starts_with('-');
            for c in a[1..].chars() {
                if c == 'o' {
                    i += 1;
                    match args.get(i) {
                        Some(name) => {
                            if !set_opt(sh, name, on) {
                                sh.err_kv2(io, "set", &(name), "invalid option name");
                                return Ok(2);
                            }
                        }
                        None => {
                            for (n, v) in set_opt_entries(sh) {
                                if on {
                                    io.outf(format_args!("{:<15}\t{}\n", n, if v { "on" } else { "off" }));
                                } else {
                                    io.outf(format_args!("set {}o {}\n", if v { "-" } else { "+" }, n));
                                }
                            }
                        }
                    }
                } else if !set_opt(sh, c.encode_utf8(&mut [0; 4]), on) {
                    sh.errf(io, format_args!("set: -{}: invalid option", c));
                    return Ok(2);
                }
            }
            i += 1;
            continue;
        }
        sh.pos = args[i..].to_vec();
        sh.pos_replaced = true;
        return Ok(0);
    }
    Ok(0)
}

#[inline(never)]
pub fn shopt(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut on = None;
    let mut quiet = false;
    let mut print_reusable = false;
    let mut use_set_o = false;
    let mut names: Vec<&str> = vec![];
    let mut opts_done = false;
    for a in args {
        if !opts_done && a == "--" {
            opts_done = true;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    's' => on = Some(true),
                    'u' => on = Some(false),
                    'q' => quiet = true,
                    'p' => print_reusable = true,
                    'o' => use_set_o = true,
                    _ => return usage_opt(sh, io, "shopt", c),
                }
            }
        } else {
            opts_done = true;
            names.push(a.as_str());
        }
    }
    let print_opt = |n: &str, v: bool, reusable: bool, is_set_o: bool| {
        if reusable {
            if is_set_o {
                io.outf(format_args!("set {}o {}\n", if v { "-" } else { "+" }, n));
            } else {
                io.outf(format_args!("shopt {} {}\n", if v { "-s" } else { "-u" }, n));
            }
        } else {
            io.outf(format_args!("{:<15}\t{}\n", n, if v { "on" } else { "off" }));
        }
    };
    if use_set_o {
        if names.is_empty() {
            if !quiet {
                for (n, v) in set_opt_entries(sh) {
                    if on.is_none_or(|want| want == v) {
                        print_opt(n, v, print_reusable, true);
                    }
                }
            }
            return 0;
        }
        let mut st = 0;
        for n in names {
            if let Some(v) = on {
                if !set_opt(sh, n, v) {
                    sh.err_kv2(io, "shopt", &(n), "invalid option name");
                    st = 1;
                }
                continue;
            }
            let found = set_opt_entries(sh).into_iter().find(|(k, _)| *k == n);
            match found {
                Some((_, v)) => {
                    if !quiet {
                        print_opt(n, v, print_reusable, true);
                    }
                    if !v { st = 1; }
                }
                None => {
                    sh.err_kv2(io, "shopt", &(n), "invalid option name");
                    st = 1;
                }
            }
        }
        return st;
    }
    if names.is_empty() {
        let mut list: Vec<(&str, bool)> = vec![
            ("dotglob", sh.opts.dotglob),
            ("failglob", sh.opts.failglob),
            ("globstar", sh.opts.globstar),
            ("inherit_errexit", sh.opts.inherit_errexit),
            ("lastpipe", sh.opts.lastpipe),
            ("localvar_unset", sh.opts.localvar_unset),
            ("nocaseglob", sh.opts.nocaseglob),
            ("nocasematch", sh.opts.nocasematch),
            ("nullglob", sh.opts.nullglob),
            ("varredir_close", sh.opts.varredir_close),
            ("xpg_echo", sh.opts.xpg_echo),
        ];
        for e in SHOPT_MISC.split(' ') {
            let n = &e[1..];
            let v = (e.as_bytes()[0] == b'+') ^ sh.opts.misc_shopt.iter().any(|x| x == n);
            list.push((n, v));
        }
        crate::applets::sort_cold(&mut list, |a, b| a.0.cmp(b.0));
        if !quiet {
            for (n, v) in list {
                if on.is_none_or(|want| want == v) {
                    print_opt(n, v, print_reusable, false);
                }
            }
        }
        return 0;
    }
    let mut st = 0;
    for n in names {
        let slot: Option<&mut bool> = match n {
            "nullglob" => Some(&mut sh.opts.nullglob),
            "dotglob" => Some(&mut sh.opts.dotglob),
            "globstar" => Some(&mut sh.opts.globstar),
            "nocasematch" => Some(&mut sh.opts.nocasematch),
            "failglob" => Some(&mut sh.opts.failglob),
            "nocaseglob" => Some(&mut sh.opts.nocaseglob),
            "inherit_errexit" => Some(&mut sh.opts.inherit_errexit),
            "lastpipe" => Some(&mut sh.opts.lastpipe),
            "localvar_unset" => Some(&mut sh.opts.localvar_unset),
            "varredir_close" => Some(&mut sh.opts.varredir_close),
            "xpg_echo" => Some(&mut sh.opts.xpg_echo),
            _ => None,
        };
        let v = if let Some(s) = slot {
            if let Some(v) = on {
                *s = v;
                continue;
            }
            *s
        } else if let Some(entry) = SHOPT_MISC.split(' ').find(|e| &e[1..] == n) {
            let default_on = entry.as_bytes()[0] == b'+';
            if let Some(v) = on {
                if n == "extglob" {
                    crate::parser::EXTGLOB.store(v, std::sync::atomic::Ordering::Relaxed);
                }
                sh.opts.misc_shopt.retain(|x| x != n);
                if v != default_on { sh.opts.misc_shopt.push(n.into()); }
                continue;
            }
            default_on ^ sh.opts.misc_shopt.iter().any(|x| x == n)
        } else {
            sh.err_kv2(io, "shopt", &(n), "invalid shell option name");
            st = 1;
            continue;
        };
        if !quiet {
            print_opt(n, v, print_reusable, false);
        }
        if !v {
            st = 1;
        }
    }
    st
}

// --------------------------------------------------------------- source

#[inline(never)]
fn source(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    let file = match args.first() {
        Some(f) => f,
        None => {
            sh.errmsg(io, "source: filename argument required");
            return if sh.opts.posix { Err(Flow::Exit(2)) } else { Ok(2) };
        }
    };
    let mut p = path::resolve(&sh.cwd, file);
    if !p.is_file() && !file.contains('/') && sh.opts.shopt_enabled("sourcepath") {
        let pathv = sh.get_str("PATH").unwrap_or_default();
        for d in crate::shell::split_path_list(&pathv) {
            let c = path::resolve(&sh.cwd, &d).join(file);
            if c.is_file() {
                p = c;
                break;
            }
        }
    }
    let src = match std::fs::read(&p) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            sh.errf(io, format_args!("{}: {}", file, crate::shell::io_err_text(&e)));
            return if sh.opts.posix { Err(Flow::Exit(1)) } else { Ok(1) };
        }
    };
    if sh.source_depth >= 128 {
        sh.errf(io, format_args!("{}: maximum source nesting level exceeded", file));
        return Ok(1);
    }
    let saved = if args.len() > 1 { Some(std::mem::replace(&mut sh.pos, args[1..].to_vec())) } else { None };
    let prev_replaced = std::mem::replace(&mut sh.pos_replaced, false);
    sh.source_depth += 1;
    sh.call_frames.push(crate::shell::CallFrame::Script {
        func: "source",
        source: std::sync::Arc::from(file.as_str()),
        call_line: sh.line,
    });
    let (parsed, warnings) = crate::parser::parse_script_collect(&src);
    for (line, msg) in warnings {
        let saved = sh.line;
        sh.line = line;
        sh.errmsg(io, &msg);
        sh.line = saved;
    }
    let mut r = match parsed {
        Ok(prog) => sh.run_program_top(&prog, io, true),
        Err(e) => {
            // bash reports a sourced file's parse error as `file: line N: message`
            io.errf(format_args!("{}: line {}: {}\n", file, e.line, e.msg));
            Ok(2)
        }
    };
    if sh.traps.contains_key("RETURN") && !sh.in_trap && !matches!(r, Err(Flow::Exit(_) | Flow::CmdAbort(_) | Flow::IntArith(_))) {
        if let Ok(s) = &r {
            sh.status = *s;
        }
        if let Err(e) = sh.run_trap("RETURN", io) {
            r = Err(e);
        }
    }
    sh.call_frames.pop();
    sh.source_depth -= 1;
    let replaced = std::mem::replace(&mut sh.pos_replaced, prev_replaced);
    if let Some(s) = saved {
        if !replaced || sh.func_depth > 0 {
            sh.pos = s;
        }
    }
    match r {
        Err(Flow::Return(n)) => Ok(n),
        other => other,
    }
}

// ----------------------------------------------------------------- test

pub fn test_unary(sh: &Shell, op: &str, a: &str) -> bool {
    match op {
        "-n" => return !a.is_empty(),
        "-z" => return a.is_empty(),
        "-t" | "-o" | "-v" | "-R" => {}
        _ if a.is_empty() => return false,
        _ => {}
    }
    let p = || path::resolve(&sh.cwd, a);
    match op {
        "-e" | "-a" => p().exists(),
        "-f" => p().is_file(),
        "-d" => p().is_dir(),
        "-s" => p().metadata().map(|m| m.len() > 0).unwrap_or(false),
        "-L" | "-h" => p().symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false),
        "-r" => {
            let pp = p();
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                std::ffi::CString::new(pp.as_os_str().as_bytes())
                    .map_or(false, |cs| unsafe { libc::access(cs.as_ptr(), libc::R_OK) == 0 })
            }
            #[cfg(not(unix))]
            {
                pp.exists() && (std::fs::File::open(&pp).is_ok() || pp.is_dir())
            }
        }
        "-w" => {
            let pp = p();
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                std::ffi::CString::new(pp.as_os_str().as_bytes())
                    .map_or(false, |cs| unsafe { libc::access(cs.as_ptr(), libc::W_OK) == 0 })
            }
            #[cfg(not(unix))]
            {
                pp.metadata().map(|m| !m.permissions().readonly()).unwrap_or(false)
            }
        }
        "-x" => {
            let pp = p();
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                std::ffi::CString::new(pp.as_os_str().as_bytes())
                    .map_or(false, |cs| unsafe { libc::access(cs.as_ptr(), libc::X_OK) == 0 })
            }
            #[cfg(not(unix))]
            {
                if pp.is_dir() {
                    return true;
                }
                let ext = pp.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                pp.is_file() && (matches!(ext.as_str(), "exe" | "bat" | "cmd" | "com" | "ps1" | "sh") || {
                    let mut b = [0u8; 2];
                    std::fs::File::open(&pp).and_then(|mut f| f.read_exact(&mut b)).is_ok() && &b == b"#!"
                })
            }
        }
        "-p" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                p().metadata().map(|m| m.file_type().is_fifo()).unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        "-S" | "-b" | "-c" | "-u" | "-g" | "-k" | "-G" | "-N" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let m = match p().metadata() {
                    Ok(m) => m,
                    Err(_) => return false,
                };
                match op {
                    "-S" => m.file_type().is_socket(),
                    "-b" => m.file_type().is_block_device(),
                    "-c" => m.file_type().is_char_device(),
                    "-u" => m.mode() & 0o4000 != 0,
                    "-g" => m.mode() & 0o2000 != 0,
                    "-k" => m.mode() & 0o1000 != 0,
                    "-G" => m.gid() == unsafe { libc::getegid() },
                    _ => m.mtime() > m.atime(),
                }
            }
            #[cfg(not(unix))]
            {
                op == "-c" && a == "/dev/null"
            }
        }
        "-O" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                p().metadata().map(|m| m.uid() == unsafe { libc::geteuid() }).unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                p().exists()
            }
        }
        "-t" => {
            use std::io::IsTerminal;
            match a.parse::<i32>() {
                Ok(0) => std::io::stdin().is_terminal(),
                Ok(1) => std::io::stdout().is_terminal(),
                Ok(2) => std::io::stderr().is_terminal(),
                _ => false,
            }
        }
        "-o" => match a {
            "allexport" => sh.opts.allexport,
            "braceexpand" => !sh.opts.nobraceexpand,
            "errexit" => sh.opts.errexit,
            "errtrace" => sh.opts.errtrace,
            "posix" => sh.opts.posix,
            "functrace" => sh.opts.functrace,
            "hashall" | "interactive-comments" => true,
            "noclobber" => sh.opts.noclobber,
            "noexec" => sh.opts.noexec,
            "noglob" => sh.opts.noglob,
            "nounset" => sh.opts.nounset,
            "pipefail" => sh.opts.pipefail,
            "xtrace" => sh.opts.xtrace,
            _ => false,
        },
        // `-v 'a[SUB]'` was evaluated before the test ran (test_v_elems)
        "-v" if a.contains('[') => sh.rare.as_deref().and_then(|r| r.test_v.iter().find(|(n, _)| n == a)).is_some_and(|(_, b)| *b),
        "-v" => sh.is_set(a),
        "-R" => sh.is_nameref(a),
        _ => false,
    }
}

/// `test -v 'a[SUB]'`: evaluate each array-element operand up front with the shell writable
/// (arithmetic errors end the script like bash's), so the read-only test can look it up.
fn test_v_elems(sh: &mut Shell, args: &[String], io: &Io) -> R<()> {
    if let Some(r) = sh.rare.as_deref_mut() {
        r.test_v.clear();
    }
    for w in args.windows(2) {
        if w[0] == "-v" && w[1].contains('[') && !sh.rare.as_deref().is_some_and(|r| r.test_v.iter().any(|(n, _)| n == &w[1])) {
            let b = sh.var_test_set(&w[1], io)?;
            sh.rare.get_or_insert_with(Default::default).test_v.push((w[1].clone(), b));
        }
    }
    Ok(())
}

pub fn test_binary(sh: &Shell, op: &str, l: &str, r: &str) -> Option<bool> {
    let int = |s: &str| -> Option<i64> { s.trim().parse::<i64>().ok() };
    Some(match op {
        "=" | "==" => l == r,
        "!=" => l != r,
        "<" => l < r,
        ">" => l > r,
        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
            let (a, b) = (int(l)?, int(r)?);
            match op {
                "-eq" => a == b,
                "-ne" => a != b,
                "-lt" => a < b,
                "-le" => a <= b,
                "-gt" => a > b,
                _ => a >= b,
            }
        }
        "-nt" | "-ot" => {
            let m = |s: &str| {
                if s.is_empty() { return None; }
                path::resolve(&sh.cwd, s).metadata().and_then(|m| m.modified()).ok()
            };
            match (m(l), m(r)) {
                (Some(a), Some(b)) => {
                    if op == "-nt" {
                        a > b
                    } else {
                        a < b
                    }
                }
                (Some(_), None) => op == "-nt",
                (None, Some(_)) => op == "-ot",
                _ => false,
            }
        }
        "-ef" => {
            if l.is_empty() || r.is_empty() {
                false
            } else {
                let pl = path::resolve(&sh.cwd, l);
                let pr = path::resolve(&sh.cwd, r);
                crate::applets::fs_ops::same_file_id(&pl, &pr, true, true)
            }
        }
        _ => return None,
    })
}

const UNARY: &[&str] = &[
    "-n", "-z", "-e", "-a", "-f", "-d", "-s", "-L", "-h", "-r", "-w", "-x", "-p", "-S", "-b", "-c", "-u", "-g", "-k", "-G",
    "-N", "-O", "-t", "-o", "-v", "-R",
];
const BINARY: &[&str] = &["=", "==", "!=", "<", ">", "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef"];

struct TestP<'a> {
    a: &'a [String],
    i: usize,
    err: Option<String>,
}

fn test_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let r = test_eval(sh, args);
    match r {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            sh.err_kv(io, "test", &(e));
            2
        }
    }
}

fn test_eval(sh: &Shell, a: &[String]) -> Result<bool, String> {
    let s = |i: usize| a[i].as_str();
    match a.len() {
        0 => return Ok(false),
        1 => return Ok(!a[0].is_empty()),
        2 => {
            if s(0) == "!" {
                return Ok(a[1].is_empty());
            }
            if UNARY.contains(&s(0)) {
                return Ok(test_unary(sh, s(0), s(1)));
            }
            return Err(format!("{}: unary operator expected", s(0)));
        }
        3 => {
            if BINARY.contains(&s(1)) {
                return test_binary(sh, s(1), s(0), s(2)).ok_or_else(|| format!("{}: integer expression expected", if s(0).trim().parse::<i64>().is_err() { s(0) } else { s(2) }));
            }
            if s(1) == "-a" || s(1) == "-o" {
                let (l, r) = (!a[0].is_empty(), !a[2].is_empty());
                return Ok(if s(1) == "-a" { l && r } else { l || r });
            }
            if s(0) == "!" {
                return test_eval(sh, &a[1..]).map(|b| !b);
            }
            if s(0) == "(" && s(2) == ")" {
                return Ok(!a[1].is_empty());
            }
            return Err(format!("{}: binary operator expected", s(1)));
        }
        4 if s(0) == "!" => return test_eval(sh, &a[1..]).map(|b| !b),
        _ => {}
    }
    let mut p = TestP { a, i: 0, err: None };
    let v = test_or(sh, &mut p);
    if let Some(e) = p.err {
        return Err(e);
    }
    if p.i < a.len() {
        return Err("too many arguments".into());
    }
    Ok(v)
}

fn test_or(sh: &Shell, p: &mut TestP) -> bool {
    let mut v = test_and(sh, p);
    while p.i < p.a.len() && p.a[p.i] == "-o" {
        p.i += 1;
        let r = test_and(sh, p);
        v = v || r;
    }
    v
}
fn test_and(sh: &Shell, p: &mut TestP) -> bool {
    let mut v = test_not(sh, p);
    while p.i < p.a.len() && p.a[p.i] == "-a" {
        p.i += 1;
        let r = test_not(sh, p);
        v = v && r;
    }
    v
}
fn test_not(sh: &Shell, p: &mut TestP) -> bool {
    if p.i < p.a.len() && p.a[p.i] == "!" {
        p.i += 1;
        return !test_not(sh, p);
    }
    test_prim(sh, p)
}
fn test_prim(sh: &Shell, p: &mut TestP) -> bool {
    let a = p.a;
    if p.i >= a.len() {
        p.err = Some("argument expected".into());
        return false;
    }
    if a[p.i] == "(" {
        p.i += 1;
        let v = test_or(sh, p);
        if p.i < a.len() && a[p.i] == ")" {
            p.i += 1;
        } else {
            p.err = Some("`)' expected".into());
        }
        return v;
    }
    if p.i + 2 < a.len() + 0 && p.i + 2 <= a.len() - 1 && BINARY.contains(&a[p.i + 1].as_str()) {
        let r = test_binary(sh, &a[p.i + 1], &a[p.i], &a[p.i + 2]);
        p.i += 3;
        return match r {
            Some(b) => b,
            None => {
                p.err = Some("integer expression expected".into());
                false
            }
        };
    }
    if UNARY.contains(&a[p.i].as_str()) && p.i + 1 < a.len() {
        let v = test_unary(sh, &a[p.i], &a[p.i + 1]);
        p.i += 2;
        return v;
    }
    let v = !a[p.i].is_empty();
    p.i += 1;
    v
}

// ----------------------------------------------------------------- read

/// Where `read` gets its bytes.
///
/// * Regular files (confirmed seekable: `S_ISREG` on Unix, `GetFileType == FILE_TYPE_DISK` on
///   Windows - std's `metadata().is_file()` is also true for anonymous pipes on Windows): a block
///   at a time, and before `read` returns the shared file offset is moved to just after the bytes
///   used - exactly what bash does. The unused rest of the block is kept as a *window* for the next
///   `read` on the same open file, so a `while read` loop costs one seek per line instead of a read
///   plus a seek. The window is only used while nothing else can have touched the file: same
///   thread, and no command other than a handful of builtins that never read or write files has
///   run since (`READ_GEN`), and no file was opened for writing (`WRITE_GEN`).
/// * Pipes and FIFOs: `read` must never take more than the line - the rest belongs to whoever
///   reads next (`read; cat`, a child process, another pipeline stage). Bash reads one byte per
///   system call for that. We *peek* instead (`PeekNamedPipe` on Windows, `tee(2)` into a private
///   pipe on Linux): that copies what is waiting without taking it, we look for the delimiter in
///   the copy, and then read exactly up to it. Whatever was peeked but not used is still in the
///   pipe, so there is nothing to hand back to anybody. The copy is kept as a prediction for the
///   next `read` (same rules as the file window). It is never trusted: every byte is taken with a
///   real read and compared with the prediction; if they differ (someone else read the pipe in
///   between) the line is parsed again from the bytes really taken.
/// * Everything else (console, devices, sockets, `FLASH_SH_READ_BYTES=1`): one byte per call.
///
/// Deferred hand-back (pipes and files this shell created itself and never gave to anything that
/// runs alongside it - see `OWNED`): `read` does not take each line from the OS at all. A pipe's
/// lines stay in the pipe and are taken in one go when the peeked copy is used up; a file's offset
/// stays at the end of the block. The difference (`Window::os_at` vs `Window::start`) is settled -
/// the pipe bytes really taken, the file offset moved back - before anything else can read the
/// file: another command or applet, a child process, a thread, another fd's `read`, or the window
/// being dropped. A file shared with anything that may run at the same time (an inherited fd, one
/// handed to a child process, a background job, or to two pipeline stages) never defers.
///
/// If a file seek ever fails, the unused bytes are parked in a per-file pushback buffer (consumed
/// by the next `read` on the same open file) and the file drops to byte-at-a-time reads.
#[derive(Clone, Copy, PartialEq, Debug)]
enum SrcKind {
    File,
    Pipe,
    Byte,
}

/// Bumped whenever something other than `read` may read (or move the offset of) any open file:
/// a child process, an in-process applet, a builtin outside a short list. A window from before
/// the bump is not used.
static READ_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Bumped when a file is opened for writing (a file window could go stale).
static WRITE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Monotonic guard: stays false until `store_window` installs a `READ_WIN` on any thread,
/// letting `settle_read_window` and `before_fd_write` skip TLS/RefCell when `read` is unused.
static READ_WIN_EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn note_other_reader() {
    settle_read_window();
    READ_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Settle and drop this thread's `read` window (pay a deferred hand-back; see `Window`).
#[inline]
pub fn settle_read_window() {
    if READ_WIN_EVER.load(std::sync::atomic::Ordering::Relaxed) {
        settle_read_window_slow();
    }
}

#[cold]
#[inline(never)]
fn settle_read_window_slow() {
    let w = READ_WIN.try_with(|w| w.borrow_mut().take()).ok().flatten();
    drop(w);
}

/// Pipes and files this shell created (pipeline pipes, here-documents, `< file`), with a flag set
/// once one may be read by something running at the same time as its owner. Only unshared ones
/// defer the hand-back.
static OWNED: std::sync::Mutex<Vec<(std::sync::Weak<std::fs::File>, bool)>> = std::sync::Mutex::new(Vec::new());

pub fn register_owned(f: &crate::shell::Fd) {
    if let Ok(mut o) = OWNED.lock() {
        o.retain(|(w, _)| w.strong_count() > 0);
        o.push((std::sync::Arc::downgrade(f), false));
    }
}

pub fn mark_shared(f: &crate::shell::Fd) {
    if let Ok(mut o) = OWNED.lock() {
        for e in o.iter_mut() {
            if same(&e.0, f) {
                e.1 = true;
            }
        }
    }
    READ_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Everything in `io` is handed to something that may run alongside this shell (a child
/// process, a background job): settle this thread's window first, then never defer on them.
pub fn hand_off(io: &Io) {
    settle_read_window();
    for f in io.fds.iter().flatten() {
        mark_shared(f);
    }
}

/// A pipeline is starting: its stages run at the same time, so a file two of them can reach is
/// shared. Stage 0 gets the parent's fd 0 and every stage gets the parent's fds 1-9.
pub fn hand_off_pipeline(io: &Io) {
    settle_read_window();
    READ_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    for (i, f) in io.fds.iter().enumerate() {
        let Some(f) = f else { continue };
        if i > 0 || io.fds[1..].iter().flatten().any(|g| std::sync::Arc::ptr_eq(f, g)) {
            mark_shared(f);
        }
    }
}

fn exclusive(f: &crate::shell::Fd) -> bool {
    OWNED.lock().map(|o| o.iter().any(|(w, sh)| !*sh && same(w, f))).unwrap_or(false)
}

pub fn note_write_open() {
    WRITE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Settle and discard any cached `read` window for `f` before writing directly to `f`
/// (e.g. `printf Z >&3` on a `3<>data` descriptor or its dup).
#[inline]
pub fn before_fd_write(f: &crate::shell::Fd) {
    if READ_WIN_EVER.load(std::sync::atomic::Ordering::Relaxed) {
        before_fd_write_slow(f);
    }
}

#[cold]
#[inline(never)]
fn before_fd_write_slow(f: &crate::shell::Fd) {
    READ_WIN.with(|w| {
        let hit = w.borrow().as_ref().is_some_and(|win| same(&win.key, f));
        if hit {
            drop(w.borrow_mut().take());
        }
    });
}

/// Builtins that never read input and never start anything that could: they leave `read`'s
/// window alone (everything else invalidates it, see `note_other_reader`).
pub fn keeps_read_window(name: &str) -> bool {
    matches!(
        name,
        "read" | ":" | "true" | "false" | "echo" | "printf" | "test" | "[" | "let" | "local" | "declare" | "typeset"
            | "export" | "readonly" | "unset" | "shift" | "set" | "return" | "break" | "continue" | "cd" | "pwd"
            | "getopts" | "shopt"
    )
}

fn gens() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (READ_GEN.load(Relaxed), WRITE_GEN.load(Relaxed))
}

const WIN_MIN: usize = 512;
const WIN_MAX: usize = 64 * 1024;

/// Bytes after the last line, kept for the next `read` on the same open file (see above).
struct Window {
    key: std::sync::Weak<std::fs::File>,
    gens: (u64, u64),
    kind: SrcKind,
    /// file: the OS offset is at bytes[start]; pipe: bytes[start..] are still in the pipe, in
    /// this order. bytes[..start] is spent: the block is handed on whole instead of copying the
    /// rest into a new buffer after every line (that copy was O(block) per `read`)
    bytes: Vec<u8>,
    start: usize,
    /// file: the OS offset is at bytes[os_at]; pipe: bytes[os_at..] are still in the pipe.
    /// Equal to `start` unless the hand-back is deferred (`excl`); see `settle`
    os_at: usize,
    excl: bool,
    has_nul: bool,
    next_w: usize,
}

impl Window {
    /// Make the OS agree with what `read` used: take the used pipe bytes, move the file offset
    /// back. Never blocks: only bytes seen waiting in the pipe are taken.
    fn settle(&mut self) {
        if self.os_at == self.start {
            return;
        }
        let (os_at, start) = (self.os_at, self.start.min(self.bytes.len()));
        self.os_at = self.start;
        let Some(f) = self.key.upgrade() else { return };
        match self.kind {
            SrcKind::File => {
                let back = os_at as i64 - start as i64;
                let mut fr: &std::fs::File = &f;
                if std::io::Seek::seek(&mut fr, std::io::SeekFrom::Current(-back)).is_err() {
                    if back > 0 {
                        put_pushback(&f, self.bytes[start..os_at].to_vec());
                    }
                    set_kind(&f, SrcKind::Byte);
                }
            }
            SrcKind::Pipe if start > os_at => {
                let want = start - os_at;
                let n = pipe_avail(&f).map_or(want, |a| a.min(want));
                let mut got = vec![];
                read_full(&f, &mut got, n);
                if got.len() < want || got[..] != self.bytes[os_at..os_at + got.len()] {
                    // cannot happen while the file is exclusive; stop deferring on it
                    mark_shared(&f);
                }
            }
            _ => {}
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.settle();
    }
}

/// How many bytes are waiting in pipe `f` (None: unknown).
fn pipe_avail(f: &std::fs::File) -> Option<usize> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let h = f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        let mut avail: u32 = 0;
        let ok = unsafe { PeekNamedPipe(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) };
        if ok == 0 {
            return Some(0);
        }
        Some(avail as usize)
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut n: libc::c_int = 0;
        if unsafe { libc::ioctl(f.as_raw_fd(), libc::FIONREAD, &mut n) } != 0 {
            return None;
        }
        Some(n.max(0) as usize)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = f;
        None
    }
}

thread_local! {
    /// last "what kind of fd is this?" answer for `read`, keyed like the output buffer
    static READ_KIND: std::cell::RefCell<Option<(std::sync::Weak<std::fs::File>, SrcKind)>> = const { std::cell::RefCell::new(None) };
    /// bytes taken from the OS but not used (a failed seek-back, or a pipe re-parse after
    /// another reader got in between); handed to the next `read` on that file
    static READ_PUSHBACK: std::cell::RefCell<Vec<(std::sync::Weak<std::fs::File>, Vec<u8>)>> = const { std::cell::RefCell::new(Vec::new()) };
    static READ_WIN: std::cell::RefCell<Option<Window>> = const { std::cell::RefCell::new(None) };
}

/// True only for an on-disk regular file we can seek in.
pub(crate) fn is_seekable_file(f: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0 {
            return false;
        }
        st.st_mode & libc::S_IFMT == libc::S_IFREG
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK};
        let h = f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        if unsafe { GetFileType(h) } != FILE_TYPE_DISK {
            return false;
        }
        // a directory handle is also FILE_TYPE_DISK; and make sure the handle really seeks
        f.metadata().map(|m| !m.is_dir()).unwrap_or(false) && std::io::Seek::stream_position(&mut &*f).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        false
    }
}

fn is_pipe(f: &std::fs::File) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0 {
            return false;
        }
        st.st_mode & libc::S_IFMT == libc::S_IFIFO
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
        unsafe { GetFileType(f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE) == FILE_TYPE_PIPE }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = f;
        false
    }
}

fn classify(f: &std::fs::File) -> SrcKind {
    if std::env::var_os("FLASH_SH_READ_BYTES").is_some() {
        SrcKind::Byte
    } else if is_seekable_file(f) {
        SrcKind::File
    } else if is_pipe(f) {
        SrcKind::Pipe
    } else {
        SrcKind::Byte
    }
}

fn same(w: &std::sync::Weak<std::fs::File>, f: &crate::shell::Fd) -> bool {
    // pointer compare only (no weak-count traffic): the Weak keeps the allocation, so the address
    // cannot have been reused by another file
    std::ptr::eq(w.as_ptr(), std::sync::Arc::as_ptr(f))
}

fn set_kind(f: &crate::shell::Fd, v: SrcKind) {
    READ_KIND.with(|k| *k.borrow_mut() = Some((std::sync::Arc::downgrade(f), v)));
}

fn kind_cached(f: &crate::shell::Fd) -> SrcKind {
    let hit = READ_KIND.with(|k| match k.borrow().as_ref() {
        Some((w, v)) if same(w, f) => Some(*v),
        _ => None,
    });
    if let Some(v) = hit {
        return v;
    }
    let v = classify(f);
    set_kind(f, v);
    v
}

fn take_pushback(f: &crate::shell::Fd) -> Vec<u8> {
    READ_PUSHBACK.with(|p| {
        let mut p = p.borrow_mut();
        if p.is_empty() {
            return vec![]; // the normal case: nothing parked
        }
        p.retain(|(w, _)| w.strong_count() > 0);
        match p.iter().position(|(w, _)| same(w, f)) {
            Some(i) => p.swap_remove(i).1,
            None => vec![],
        }
    })
}

fn put_pushback(f: &crate::shell::Fd, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    READ_PUSHBACK.with(|p| {
        let mut p = p.borrow_mut();
        // keep the order: older parked bytes first
        if let Some(e) = p.iter_mut().find(|(w, _)| same(w, f)) {
            let mut b = bytes;
            b.splice(0..0, std::mem::take(&mut e.1));
            e.1 = b;
        } else {
            p.push((std::sync::Arc::downgrade(f), bytes));
        }
    });
}

fn has_pushback(f: &crate::shell::Fd) -> bool {
    READ_PUSHBACK.with(|p| p.borrow().iter().any(|(w, b)| same(w, f) && !b.is_empty()))
}

/// The window for `f`, if it is still valid (see `Window`): (bytes, start, os_at, next_w, excl, has_nul).
/// Any other window is settled and dropped.
fn take_window(f: &crate::shell::Fd, kind: SrcKind) -> Option<(Vec<u8>, usize, usize, usize, bool, bool)> {
    let old = READ_WIN.with(|w| w.borrow_mut().take())?;
    let mut win = old;
    if same(&win.key, f) && win.kind == kind {
        let g = gens();
        let ok = if kind == SrcKind::File { win.gens == g } else { win.gens.0 == g.0 };
        if ok {
            let s = win.start.min(win.bytes.len());
            let os = if kind == SrcKind::File { win.os_at } else { win.os_at.min(s) };
            // handed on whole: nothing left for Drop to settle
            win.os_at = win.start;
            return Some((std::mem::take(&mut win.bytes), s, os, win.next_w, win.excl, win.has_nul));
        }
    }
    drop(win); // settles a deferred hand-back
    None
}

#[allow(clippy::too_many_arguments)]
fn store_window(f: &crate::shell::Fd, kind: SrcKind, bytes: Vec<u8>, start: usize, os_at: usize, excl: bool, has_nul: bool, next_w: usize, gens_at_start: (u64, u64)) {
    let win = Window { key: std::sync::Arc::downgrade(f), gens: gens_at_start, kind, bytes, start, os_at, excl, has_nul, next_w };
    // something else ran while we were reading (another thread): do not keep a prediction
    // (dropping it settles a deferred hand-back)
    if gens() != gens_at_start {
        drop(win);
        return;
    }
    if !READ_WIN_EVER.load(std::sync::atomic::Ordering::Relaxed) {
        READ_WIN_EVER.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let old = READ_WIN.with(|w| w.borrow_mut().replace(win));
    drop(old);
}

enum Peek {
    Data,
    Empty,
    Eof,
    Unsupported,
}

#[cfg(target_os = "linux")]
struct PrivPipe(libc::c_int, libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for PrivPipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
            libc::close(self.1);
        }
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static PRIV_PIPE: std::cell::RefCell<Option<PrivPipe>> = const { std::cell::RefCell::new(None) };
}

/// Copy up to `w` waiting bytes of pipe `f` into `out` without taking them out of the pipe.
fn peek_pipe(f: &std::fs::File, out: &mut Vec<u8>, w: usize) -> Peek {
    out.clear();
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_BROKEN_PIPE};
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let h = f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        out.resize(w, 0);
        let mut got: u32 = 0;
        let ok = unsafe { PeekNamedPipe(h, out.as_mut_ptr() as *mut core::ffi::c_void, w as u32, &mut got, std::ptr::null_mut(), std::ptr::null_mut()) };
        if ok == 0 {
            out.clear();
            return if unsafe { GetLastError() } == ERROR_BROKEN_PIPE { Peek::Eof } else { Peek::Unsupported };
        }
        out.truncate(got as usize);
        if got == 0 {
            Peek::Empty
        } else {
            Peek::Data
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        PRIV_PIPE.with(|pp| {
            let mut pp = pp.borrow_mut();
            if pp.is_none() {
                let mut fds = [0 as libc::c_int; 2];
                if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                    return Peek::Unsupported;
                }
                *pp = Some(PrivPipe(fds[0], fds[1]));
            }
            let p = pp.as_ref().unwrap();
            let n = loop {
                let n = unsafe { libc::tee(f.as_raw_fd(), p.1, w, libc::SPLICE_F_NONBLOCK) };
                if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break n;
            };
            if n < 0 {
                return match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN) => Peek::Empty,
                    _ => Peek::Unsupported,
                };
            }
            if n == 0 {
                return Peek::Eof;
            }
            // drain the private pipe completely (it must be empty for the next tee)
            let n = n as usize;
            out.resize(n, 0);
            let mut have = 0;
            while have < n {
                let r = unsafe { libc::read(p.0, out[have..].as_mut_ptr() as *mut libc::c_void, n - have) };
                if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if r <= 0 {
                    break;
                }
                have += r as usize;
            }
            if have < n {
                // cannot happen; start over cleanly with a new private pipe and read byte-wise
                *pp = None;
                out.clear();
                return Peek::Unsupported;
            }
            Peek::Data
        })
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (f, w);
        Peek::Unsupported
    }
}

/// Read until `out` has `n` bytes or EOF / error.
fn read_full(mut f: &std::fs::File, out: &mut Vec<u8>, n: usize) {
    out.clear();
    out.resize(n, 0);
    let mut have = 0;
    while have < n {
        match f.read(&mut out[have..]) {
            Ok(0) => break,
            Ok(k) => have += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out.truncate(have);
}

struct ByteSrc<'a> {
    fd: Option<&'a crate::shell::Fd>,
    kind: SrcKind,
    buf: Vec<u8>,
    pos: usize,
    /// pipe: `buf[..base]` has been taken from the OS (pushback, a blocking 1-byte read, or
    /// checked); `buf[base..]` is a peeked copy that is still in the pipe.
    /// file: the OS offset corresponds to `buf[base]` (it can be `buf.len()` after a read).
    base: usize,
    /// pipe: every byte taken from the OS by this `read` (to parse again after a mismatch)
    taken: Vec<u8>,
    /// pipe: a prediction did not match what was really read; see `read_builtin`
    desync: bool,
    next_w: usize,
    gens: (u64, u64),
    scratch: Vec<u8>,
    /// the file is exclusive to this shell: defer the hand-back (see `Window`)
    excl: bool,
    /// true if `buf` may contain a NUL byte (checked once per refill, not per line)
    has_nul: bool,
    /// pipe: where this read's bytes start in `buf` (before it: used by earlier reads whose
    /// bytes are taken from the pipe now - deferred hand-back)
    rstart: usize,
}

impl<'a> ByteSrc<'a> {
    fn new(io: &'a Io, fd: usize) -> ByteSrc<'a> {
        let a = io.get_fd(fd);
        let kind = a.map_or(SrcKind::Byte, kind_cached);
        let gens = gens();
        // leftovers from an earlier read come first; they are already taken from the OS
        let mut buf = a.map(take_pushback).unwrap_or_default();
        let parked = buf.len();
        let mut next_w = WIN_MIN;
        let mut base = parked;
        // where this read starts in `buf`: a window is handed on whole, its spent head skipped
        let mut start = 0;
        let mut excl = false;
        let mut has_nul = parked > 0 && buf.contains(&0);
        if let Some(f) = a {
            if kind != SrcKind::Byte {
                if parked > 0 {
                    // parked bytes come first; any window is settled and dropped (file: a
                    // window cannot coexist with parked bytes - a failed seek turns the file
                    // into Byte; pipe: the prediction is simply peeked again)
                    settle_read_window();
                } else if let Some((w, ws, os, nw, ex, hn)) = take_window(f, kind) {
                    next_w = nw;
                    buf = w;
                    start = ws;
                    excl = ex;
                    has_nul = hn;
                    // pipe: buf[..os] is taken from the pipe (os < start: the hand-back of
                    // earlier reads is still owed); file: the OS offset is at buf[os]
                    base = os;
                } else {
                    excl = exclusive(f);
                }
            }
        }
        let taken = if kind == SrcKind::Pipe && base > start { buf[start..base].to_vec() } else { vec![] };
        ByteSrc { fd: a, kind, buf, pos: start, base, taken, desync: false, next_w, gens, scratch: vec![], excl, has_nul, rstart: start }
    }

    fn force_bytes(&mut self) {
        if self.kind == SrcKind::Pipe {
            // keep only what is really taken (parked bytes); the peeked copy is dropped
            self.buf.truncate(self.base);
            self.kind = SrcKind::Byte;
        }
    }

    /// Bytes already in hand (so a `-t` wait must not block). A peeked pipe byte counts: it
    /// is in the pipe, so reading it will not block either.
    fn buffered(&self) -> bool {
        self.pos < self.buf.len()
    }

    /// Before waiting for input (`read -t`): with everything in hand used up, take the used pipe
    /// bytes now, so that "is there input?" sees only bytes nobody has used (a deferred hand-back
    /// leaves them in the pipe, and poll / PeekNamedPipe would count them).
    fn settle_before_wait(&mut self) {
        if self.kind == SrcKind::Pipe && !self.desync && self.pos >= self.buf.len() {
            self.take_pipe(self.buf.len());
        }
    }

    /// Pipe: take `buf[base..upto]` from the OS for real and check it against the copy.
    fn take_pipe(&mut self, upto: usize) -> bool {
        let Some(f) = self.fd else { return true };
        if upto <= self.base {
            return true;
        }
        let want = upto - self.base;
        let mut got = std::mem::take(&mut self.scratch);
        read_full(f, &mut got, want);
        let ok = got[..] == self.buf[self.base..upto];
        // bytes before `rstart` belong to earlier reads (deferred hand-back), not to this one
        let skip = self.rstart.saturating_sub(self.base).min(got.len());
        self.taken.extend_from_slice(&got[skip..]);
        if !ok && skip > 0 {
            // an earlier read's bytes did not match: something read this pipe after all
            mark_shared(f);
        }
        self.scratch = got;
        if ok {
            self.base = upto;
        } else {
            self.desync = true;
        }
        ok
    }

    fn next(&mut self) -> Option<u8> {
        if self.pos < self.buf.len() {
            self.pos += 1;
            return Some(self.buf[self.pos - 1]);
        }
        if self.desync {
            return None;
        }
        let f: &std::fs::File = self.fd?;
        match self.kind {
            SrcKind::Byte => {
                self.buf.clear();
                self.pos = 0;
                self.base = 0;
                let mut b = [0u8; 1];
                let mut f = f;
                loop {
                    match f.read(&mut b) {
                        Ok(0) => return None,
                        Ok(_) => return Some(b[0]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return None,
                    }
                }
            }
            SrcKind::Pipe => {
                // everything peeked so far is part of this read: take it, then look again
                if !self.take_pipe(self.buf.len()) {
                    return None;
                }
                let w = self.next_w;
                let mut buf = std::mem::take(&mut self.buf);
                let r = peek_pipe(f, &mut buf, w);
                self.buf = buf;
                self.pos = 0;
                self.base = 0;
                self.rstart = 0;
                match r {
                    Peek::Data => {
                        self.has_nul = self.buf.contains(&0);
                        self.next_w = (w * 4).min(WIN_MAX);
                        self.pos = 1;
                        Some(self.buf[0])
                    }
                    Peek::Eof => None,
                    Peek::Empty | Peek::Unsupported => {
                        if matches!(r, Peek::Unsupported) {
                            if let Some(fd) = self.fd {
                                set_kind(fd, SrcKind::Byte);
                            }
                            self.kind = SrcKind::Byte;
                        }
                        // nothing waiting: block for one byte like bash, then peek again
                        let mut b = [0u8; 1];
                        let mut f = f;
                        loop {
                            match f.read(&mut b) {
                                Ok(0) => return None,
                                Ok(_) => break,
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => return None,
                            }
                        }
                        if self.kind == SrcKind::Pipe {
                            self.taken.push(b[0]);
                            self.buf.push(b[0]);
                            self.has_nul = b[0] == 0;
                            self.base = 1;
                            self.pos = 1;
                        }
                        Some(b[0])
                    }
                }
            }
            SrcKind::File => {
                let mut f = f;
                // the OS offset must be at the end of what we have before reading on
                let ahead = self.buf.len() as i64 - self.base as i64;
                if ahead != 0 && std::io::Seek::seek(&mut f, std::io::SeekFrom::Current(ahead)).is_err() {
                    return None;
                }
                let w = self.next_w;
                self.next_w = (w * 4).min(WIN_MAX);
                self.buf.clear();
                self.buf.resize(w, 0);
                self.pos = 0;
                self.base = 0;
                self.rstart = 0;
                loop {
                    match f.read(&mut self.buf) {
                        Ok(0) => {
                            self.buf.clear();
                            return None;
                        }
                        Ok(n) => {
                            self.buf.truncate(n);
                            self.has_nul = self.buf.contains(&0);
                            self.base = n;
                            self.pos = 1;
                            return Some(self.buf[0]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            self.buf.clear();
                            return None;
                        }
                    }
                }
            }
        }
    }

    /// Bulk slice scan for `read -r` without `-n`/`-N`/`-t`: copies whole slices up to `delim`
    /// while preserving all `ByteSrc` window/pipe invariants identically to byte-by-byte `next()`.
    fn read_raw_until(&mut self, delim: u8, out: &mut Vec<u8>, skip_nul: bool) -> (bool, bool) {
        #[cold]
        #[inline(never)]
        fn push_no_nul(out: &mut Vec<u8>, s: &[u8]) {
            for &b in s {
                if b != 0 {
                    out.push(b);
                }
            }
        }
        loop {
            if self.pos < self.buf.len() {
                let avail = &self.buf[self.pos..];
                if let Some(rel) = memchr::memchr(delim, avail) {
                    if skip_nul && self.has_nul {
                        push_no_nul(out, &avail[..rel]);
                    } else {
                        out.extend_from_slice(&avail[..rel]);
                    }
                    self.pos += rel + 1;
                    return (true, false);
                }
                if skip_nul && self.has_nul {
                    push_no_nul(out, avail);
                } else {
                    out.extend_from_slice(avail);
                }
                self.pos = self.buf.len();
            }
            match self.next() {
                Some(b) if b == delim => return (true, false),
                Some(0) if skip_nul => continue,
                Some(b) => out.push(b),
                None => return (false, true),
            }
        }
    }

    /// Bulk slice scan for non-raw `read` without `-n`/`-N`/`-t`: copies slices until `delim` or `\\`.
    fn read_escaped_until(&mut self, delim: u8, out: &mut Vec<u8>, escaped: &mut Vec<usize>) -> (bool, bool) {
        let skip_nul = delim != 0;
        loop {
            if self.pos < self.buf.len() {
                let avail = &self.buf[self.pos..];
                if let Some(rel) = avail.iter().position(|&b| b == delim || b == b'\\' || (skip_nul && b == 0)) {
                    let hit = avail[rel];
                    out.extend_from_slice(&avail[..rel]);
                    self.pos += rel + 1;
                    if hit == delim {
                        return (true, false);
                    }
                    if skip_nul && hit == 0 {
                        continue;
                    }
                    // hit == b'\\'
                    match self.next() {
                        Some(b'\n') => continue,
                        Some(0) if skip_nul => continue,
                        Some(n) => {
                            escaped.push(out.len());
                            out.push(n);
                            continue;
                        }
                        None => return (false, true),
                    }
                }
                out.extend_from_slice(avail);
                self.pos = self.buf.len();
            }
            match self.next() {
                Some(b) if b == b'\\' => match self.next() {
                    Some(b'\n') => continue,
                    Some(0) if skip_nul => continue,
                    Some(n) => {
                        escaped.push(out.len());
                        out.push(n);
                    }
                    None => return (false, true),
                },
                Some(b) if b == delim => return (true, false),
                Some(0) if skip_nul => continue,
                Some(b) => out.push(b),
                None => return (false, true),
            }
        }
    }

    /// Done with this `read`: leave the OS exactly after the last byte used and keep the rest
    /// as a window (or park it). Returns false when a pipe prediction turned out wrong; the
    /// bytes really taken are then parked and the caller parses them again.
    fn finish(&mut self) -> bool {
        let Some(fd) = self.fd else { return true };
        let pos = self.pos.min(self.buf.len());
        match self.kind {
            SrcKind::Byte => {
                // parked bytes not used (only possible with pushback) go back
                if pos < self.buf.len() {
                    put_pushback(fd, self.buf.split_off(pos));
                }
            }
            SrcKind::Pipe => {
                if !self.desync && self.excl && pos >= self.base {
                    // exclusive: the used bytes stay in the pipe until the window is settled
                    let os = self.base;
                    store_window(fd, SrcKind::Pipe, std::mem::take(&mut self.buf), pos, os, true, self.has_nul, self.next_w, self.gens);
                    self.pos = 0;
                    return true;
                }
                if !self.desync {
                    self.take_pipe(pos);
                }
                if self.desync {
                    put_pushback(fd, std::mem::take(&mut self.taken));
                    READ_WIN.with(|w| *w.borrow_mut() = None);
                    return false;
                }
                // taken but unused (parked bytes / the blocking byte) go back first; the peeked
                // rest is still in the pipe and becomes the next prediction
                if pos < self.base {
                    put_pushback(fd, self.buf[pos..self.base].to_vec());
                }
                let at = self.base.max(pos);
                store_window(fd, SrcKind::Pipe, std::mem::take(&mut self.buf), at, at, self.excl, self.has_nul, self.next_w, self.gens);
            }
            SrcKind::File => {
                let mut f: &std::fs::File = fd;
                let back = self.base as i64 - pos as i64; // OS offset is this far past the last used byte
                if self.excl && back >= 0 {
                    // exclusive: the offset stays at the end of the block until the window is settled
                    let os = self.base;
                    store_window(fd, SrcKind::File, std::mem::take(&mut self.buf), pos, os, true, self.has_nul, self.next_w, self.gens);
                    self.pos = 0;
                    return true;
                }
                if back != 0 && std::io::Seek::seek(&mut f, std::io::SeekFrom::Current(-back)).is_err() {
                    if back > 0 {
                        put_pushback(fd, self.buf[pos..self.base].to_vec());
                    }
                    set_kind(fd, SrcKind::Byte);
                    READ_WIN.with(|w| *w.borrow_mut() = None);
                } else {
                    store_window(fd, SrcKind::File, std::mem::take(&mut self.buf), pos, pos, false, self.has_nul, self.next_w, self.gens);
                }
            }
        }
        self.buf.clear();
        self.pos = 0;
        true
    }
}

/// Wait until `fd` has input (or EOF). `None` waits forever; returns false on timeout.
fn wait_readable(io: &Io, fd: usize, timeout: Option<std::time::Duration>) -> bool {
    let Some(f) = io.get_fd(fd) else { return true };
    let Some(t) = timeout else { return true };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut p = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let deadline = std::time::Instant::now() + t;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let r = unsafe { libc::poll(&mut p, 1, left.as_millis().min(i32::MAX as u128) as i32) };
            if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return r != 0;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::GetFileType;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let h = f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        if unsafe { GetFileType(h) } != 3 {
            return true; // files and NUL are always readable
        }
        let deadline = std::time::Instant::now() + t;
        loop {
            let mut avail: u32 = 0;
            let ok = unsafe { PeekNamedPipe(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) };
            if ok == 0 || avail > 0 {
                return true; // data, or the writer is gone (EOF)
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

thread_local! {
    /// Reusable line buffer for `read_builtin` (eliminates per-line Vec/String allocations in `while read` loops).
    static READ_LINE_BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::with_capacity(256));
}

fn read_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut timeout: Option<std::time::Duration> = None;
    let mut raw = false;
    let mut prompt: Option<&str> = None;
    let mut arr: Option<&str> = None;
    let mut delim: Option<u8> = Some(b'\n');
    let mut nchars: Option<usize> = None;
    let mut exact = false;
    let mut fd = 0usize;
    let mut has_u = false;
    let mut first_name: Option<&str> = None;
    let mut extra_names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') && a.len() > 1 && first_name.is_none() {
            if a == "-r" {
                raw = true;
                i += 1;
                continue;
            }
            let bytes = a.as_bytes();
            let mut k = 1usize;
            while k < bytes.len() {
                let b = bytes[k];
                let take = |i: &mut usize, k: usize| -> Option<&str> {
                    if k + 1 < bytes.len() {
                        Some(&a[k + 1..])
                    } else {
                        *i += 1;
                        args.get(*i).map(|s| s.as_str())
                    }
                };
                match b {
                    b'r' => raw = true,
                    b's' | b'e' => {}
                    b'i' => {
                        let _ = take(&mut i, k);
                        break;
                    }
                    b'p' => {
                        prompt = take(&mut i, k);
                        break;
                    }
                    b'a' => {
                        arr = take(&mut i, k);
                        break;
                    }
                    b'd' => {
                        let d = take(&mut i, k).unwrap_or_default();
                        delim = if d.is_empty() { Some(0) } else { Some(d.as_bytes()[0]) };
                        break;
                    }
                    b'n' | b'N' => {
                        exact = b == b'N';
                        let v = take(&mut i, k).unwrap_or_default();
                        match v.parse::<usize>() {
                            Ok(n) => nchars = Some(n),
                            Err(_) => {
                                sh.err_kv2(io, "read", &(v), "invalid number");
                                return 1;
                            }
                        }
                        break;
                    }
                    b't' => {
                        let v = take(&mut i, k).unwrap_or_default();
                        match v.parse::<f64>().ok().and_then(crate::proc::safe_duration) {
                            Some(d) => timeout = Some(d),
                            None => {
                                sh.err_kv2(io, "read", &(v), "invalid timeout specification");
                                return 1;
                            }
                        }
                        break;
                    }
                    b'u' => {
                        has_u = true;
                        let raw_fd = take(&mut i, k).unwrap_or_default();
                        match raw_fd.parse::<usize>() {
                            Ok(n) => fd = n,
                            Err(_) => {
                                sh.err_kv2(io, "read", &(raw_fd), "invalid file descriptor specification");
                                return 1;
                            }
                        }
                        break;
                    }
                    _ => {
                        let ch = a[k..].chars().next().unwrap_or('?');
                        sh.errf(io, format_args!("read: -{}: invalid option", ch));
                        return 2;
                    }
                }
                k += 1;
            }
        } else if first_name.is_none() {
            first_name = Some(a);
        } else {
            extra_names.push(a);
        }
        i += 1;
    }
    // bash checks the names before reading: `-a` takes a plain name, the others may also be
    // `name[SUB]` (SUB is evaluated when the value is assigned)
    if let Some(a) = arr {
        if !crate::parser::is_name(a) {
            sh.errf(io, format_args!("read: `{}': not a valid identifier", a));
            return 1;
        }
    }
    for n in first_name.iter().chain(extra_names.iter()) {
        let ok = crate::parser::is_name(n) || crate::expand::split_subscripted(n).is_some_and(|(_, sub)| !sub.is_empty());
        if !ok {
            sh.errf(io, format_args!("read: `{}': not a valid identifier", n));
            return 1;
        }
    }
    if io.get_fd(fd).is_none() {
        sh.errf(
            io,
            format_args!(
                "read: {}: {}: Bad file descriptor",
                fd,
                if has_u { "invalid file descriptor" } else { "read error" }
            ),
        );
        return 1;
    }
    if let Some(p) = prompt {
        // bash shows the prompt (on stderr) only when the input is a terminal
        use std::io::IsTerminal;
        if io.get_fd(fd).is_some_and(|f| f.is_terminal()) {
            io.err(p);
        }
    }
    if timeout == Some(std::time::Duration::ZERO) {
        // -t 0: only report whether input is waiting; nothing is read. A deferred hand-back is
        // settled first: bytes already used would otherwise count as waiting
        settle_read_window();
        if io.get_fd(fd).is_some_and(has_pushback) {
            return 0;
        }
        return if wait_readable(io, fd, timeout) { 0 } else { 1 };
    }
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    let mut timed_out;
    let mut buf = READ_LINE_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));
    let mut got_delim;
    let mut eof;
    let mut escaped_positions: Vec<usize> = Vec::new();
    let mut attempt = 0;
    'parse: loop {
    timed_out = false;
    buf.clear();
    got_delim = false;
    eof = false;
    escaped_positions.clear();
    let mut src = ByteSrc::new(io, fd);
    if attempt >= 2 {
        // another reader keeps taking bytes from this pipe under us: plain byte reads
        src.force_bytes();
    }
    if !exact && nchars.is_none() && deadline.is_none() {
        if let Some(d) = delim {
            let (gd, ef) = if raw {
                src.read_raw_until(d, &mut buf, d != 0)
            } else {
                src.read_escaped_until(d, &mut buf, &mut escaped_positions)
            };
            got_delim = gd;
            eof = ef;
        }
    } else {
        // Only inspect the current UTF-8 sequence. A partial sequence is not a
        // character yet; retrying a speculative pipe read resets both counters.
        let mut chars = 0;
        let mut start = 0;
        let skip_nul = delim != Some(0);
        while nchars != Some(chars) {
            if let Some(d) = deadline.filter(|_| !src.buffered()) {
                src.settle_before_wait();
                if !wait_readable(io, fd, Some(d.saturating_duration_since(std::time::Instant::now()))) {
                    timed_out = true;
                    break;
                }
            }
            let b = match src.next() {
                Some(b) => b,
                None => {
                    eof = true;
                    break;
                }
            };
            if skip_nul && b == 0 {
                continue;
            }
            let b = if !raw && b == b'\\' {
                match src.next() {
                    Some(b'\n') => continue,
                    Some(0) if skip_nul => continue,
                    Some(n) => {
                        escaped_positions.push(buf.len());
                        n
                    }
                    None => {
                        eof = true;
                        break;
                    }
                }
            } else if !exact && Some(b) == delim {
                got_delim = true;
                break;
            } else {
                b
            };
            buf.push(b);
            if nchars.is_some() {
                if !b.is_ascii() && std::str::from_utf8(&buf[start..]).is_err_and(|e| e.error_len().is_none()) {
                    continue;
                }
                chars += 1;
                start = buf.len();
            }
        }
    }
    if src.finish() {
        break 'parse;
    }
    // a pipe prediction was wrong: the bytes really taken are parked, parse them again
    attempt += 1;
    }

    let status = if timed_out {
        142
    } else if eof && !got_delim {
        1
    } else {
        0
    };

    // Zero-allocation fast path for the 99% case: single target variable (or REPLY), no -a, no escapes,
    // and IFS contains only whitespace (non-whitespace IFS needs single-trailing-delim stripping).
    let fast_ifs_ok = first_name.is_none()
        || exact
        || sh.ifs_str().chars().all(|c| matches!(c, ' ' | '\t' | '\n'));
    if arr.is_none() && extra_names.is_empty() && escaped_positions.is_empty() && fast_ifs_ok {
        let mut slice_end = buf.len();
        if got_delim && delim == Some(b'\n') && path::IS_WIN && slice_end > 0 && buf[slice_end - 1] == b'\r' {
            slice_end -= 1;
        }
        let lossy_owned;
        let line_s: &str = match std::str::from_utf8(&buf[..slice_end]) {
            Ok(s) => s,
            Err(_) => {
                lossy_owned = String::from_utf8_lossy(&buf[..slice_end]).into_owned();
                lossy_owned.as_str()
            }
        };
        let target = first_name.unwrap_or("REPLY");
        let val_s = if first_name.is_none() || exact {
            line_s
        } else {
            let ifs = sh.ifs_str();
            if ifs.is_empty() {
                line_s
            } else {
                let sp = ifs.contains(' ');
                let tb = ifs.contains('\t');
                let nl = ifs.contains('\n');
                if sp || tb || nl {
                    line_s.trim_matches(|c: char| (c == ' ' && sp) || (c == '\t' && tb) || (c == '\n' && nl))
                } else {
                    line_s
                }
            }
        };
        let r = if target.contains('[') {
            read_assign_elem(sh, target, val_s.to_string(), io)
        } else {
            sh.set_var_str(target, val_s)
        };
        if buf.capacity() <= 64 * 1024 {
            READ_LINE_BUF.with(|b| *b.borrow_mut() = buf);
        }
        if let Err(e) = r {
            if !e.is_empty() {
                sh.err_kv(io, "read", &(e));
            }
            return 1;
        }
        return status;
    }

    // General path: multiple variables, -a array, or backslash-escaped positions.
    let mut line = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    if got_delim && delim == Some(b'\n') && line.ends_with('\r') && path::IS_WIN {
        line.pop();
    }
    let ifs = sh.ifs();
    if exact && arr.is_none() && first_name.is_some() {
        let first = first_name.unwrap();
        if let Err(e) = read_assign(sh, first, line, io) {
            if !e.is_empty() {
                sh.err_kv(io, "read", &(e));
            }
            return 1;
        }
        for n in extra_names {
            if let Err(e) = read_assign(sh, n, String::new(), io) {
                if !e.is_empty() {
                sh.err_kv(io, "read", &(e));
            }
                return 1;
            }
        }
        return status;
    }
    let esc: Vec<bool> = line.char_indices().map(|(b, _)| escaped_positions.binary_search(&b).is_ok()).collect();
    if let Some(a) = arr {
        if !crate::parser::is_name(a) {
            sh.errf(io, format_args!("read: `{}': not a valid identifier", a));
            return 1;
        }
        if let Some(v) = sh.lookup(a) {
            if v.readonly {
                sh.errf(io, format_args!("read: {}: readonly variable", a));
                return 1;
            }
            if matches!(v.val, Value::Assoc(_)) {
                sh.errf(io, format_args!("read: {}: cannot convert associative to indexed array", a));
                return 1;
            }
        }
        let is_int = sh.lookup(a).is_some_and(|v| v.integer);
        let mut fields: Vec<String> = split_ifs_esc(&line, &esc, &ifs, usize::MAX);
        if is_int {
            for f in &mut fields {
                match crate::arith::eval(f, sh) {
                    Ok(n) => *f = n.to_string(),
                    Err(e) => {
                        sh.errmsg(io, &e);
                        *f = "0".into();
                    }
                }
            }
        }
        if let Err(e) = sh.set_array(a, fields) {
            sh.err_kv(io, "read", &e);
            return 1;
        }
        return status;
    }
    if first_name.is_none() {
        let _ = sh.set_var("REPLY", line);
        return status;
    }
    let mut names = Vec::with_capacity(1 + extra_names.len());
    names.push(first_name.unwrap());
    names.extend(extra_names);
    let fields = split_ifs_esc(&line, &esc, &ifs, names.len());
    for (k, n) in names.iter().enumerate() {
        let v = fields.get(k).cloned().unwrap_or_default();
        if let Err(e) = read_assign(sh, n, v, io) {
            if !e.is_empty() {
                sh.err_kv(io, "read", &(e));
            }
            return 1;
        }
    }
    status
}

/// Assign one `read` variable: a name, or `name[SUB]` through `read_assign_elem`.
fn read_assign(sh: &mut Shell, n: &str, v: String, io: &Io) -> Result<(), String> {
    if n.contains('[') {
        read_assign_elem(sh, n, v, io)
    } else {
        sh.set_var(n, v)
    }
}

/// `read 'a[SUB]'`: SUB is evaluated like an assignment's. A fatal arithmetic error is left in
/// `pending_exit` for the dispatcher (bash ends the script); no default index is used.
fn read_assign_elem(sh: &mut Shell, n: &str, v: String, io: &Io) -> Result<(), String> {
    match sh.elem_target(n, io) {
        Ok(Ok(crate::expand::ElemTarget::Var(name))) => sh.set_var(&name, v),
        Ok(Ok(crate::expand::ElemTarget::Elem(name, k, i))) => sh.set_elem(&name, &k, i, v).map_err(|e| {
            // shown without the "read: " prefix, like bash
            sh.errmsg(io, &e);
            String::new()
        }),
        Ok(Ok(crate::expand::ElemTarget::All)) => {
            sh.errf(io, format_args!("{}: bad array subscript", n));
            Err(String::new())
        }
        Ok(Err(crate::expand::TargetErr::Invalid)) => Err(format!("`{}': not a valid identifier", n)),
        Ok(Err(crate::expand::TargetErr::BadSub)) => Err(String::new()),
        Err(f) => {
            sh.pending_exit = Some(match f {
                Flow::Exit(c) => c,
                _ => 1,
            });
            Err(String::new())
        }
    }
}

/// Like split_ifs; `esc[i]` marks characters that were backslash-escaped (never separators).
fn split_ifs_esc(line: &str, esc: &[bool], ifs: &str, max: usize) -> Vec<String> {
    let cs: Vec<char> = line.chars().collect();
    let e = |i: usize| esc.get(i).copied().unwrap_or(false);
    let is_ws_at = |i: usize| !e(i) && (cs[i] == ' ' || cs[i] == '\t' || cs[i] == '\n') && ifs.contains(cs[i]);
    let is_sep_at = |i: usize| !e(i) && ifs.contains(cs[i]);
    let mut i = 0;
    while i < cs.len() && is_ws_at(i) {
        i += 1;
    }
    let mut out = vec![];
    while i < cs.len() {
        if out.len() + 1 == max {
            // If only a single field followed by optional IFS whitespace + at most one
            // non-whitespace IFS delimiter + optional IFS whitespace remains, strip that
            // trailing delimiter (POSIX/bash); otherwise keep the rest of the line with
            // trailing unescaped IFS whitespace trimmed.
            let st = i;
            let mut j = i;
            while j < cs.len() && !is_sep_at(j) {
                j += 1;
            }
            let mut k = j;
            while k < cs.len() && is_ws_at(k) {
                k += 1;
            }
            if k < cs.len() && is_sep_at(k) && !is_ws_at(k) {
                k += 1;
                while k < cs.len() && is_ws_at(k) {
                    k += 1;
                }
            }
            if k == cs.len() {
                out.push(cs[st..j].iter().collect());
            } else {
                let mut end = cs.len();
                while end > i && is_ws_at(end - 1) {
                    end -= 1;
                }
                out.push(cs[i..end].iter().collect());
            }
            return out;
        }
        let st = i;
        while i < cs.len() && !is_sep_at(i) {
            i += 1;
        }
        out.push(cs[st..i].iter().collect());
        // consume separator: ws* [nonws] ws*
        while i < cs.len() && is_ws_at(i) {
            i += 1;
        }
        if i < cs.len() && is_sep_at(i) && !is_ws_at(i) {
            i += 1;
            while i < cs.len() && is_ws_at(i) {
                i += 1;
            }
        }
    }
    out
}

#[inline(never)]
fn unset_builtin(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    let (mut seen_f, mut seen_v, mut seen_n) = (false, false, false);
    let mut ai = 0;
    while ai < args.len() {
        let a = args[ai].as_str();
        if a == "--" {
            ai += 1;
            break;
        }
        if !a.starts_with('-') || a.len() == 1 {
            break;
        }
        for c in a[1..].chars() {
            match c {
                'f' => seen_f = true,
                'v' => seen_v = true,
                'n' => seen_n = true,
                _ => return Ok(usage_opt(sh, io, "unset", c)),
            }
        }
        ai += 1;
    }
    if seen_f && seen_v {
        sh.errmsg(io, "unset: cannot simultaneously unset a function and a variable");
        return Ok(1);
    }
    let (funcs, vars_only, nrefs) = (seen_f, seen_v, seen_n);
    let mut st = 0;
    for a in &args[ai..] {
        if funcs {
            if sh.funcs.get(a).is_some_and(|e| e.readonly) {
                sh.err_kv2(io, "unset", &(a), "cannot unset: readonly function");
                st = 1;
            } else {
                sh.funcs.remove(a);
            }
            continue;
        } else if nrefs {
            if let Some(v) = sh.lookup_raw(a) {
                if v.readonly {
                    sh.err_kv2(io, "unset", &(a), "cannot unset: readonly variable");
                    st = 1;
                } else if v.nref {
                    if let Err(e) = sh.unset_raw(a) {
                        sh.err_kv(io, "unset", &(e));
                        st = 1;
                    }
                }
            }
            continue;
        }
        if !vars_only && sh.funcs.contains_key(a) && sh.lookup_raw(a).is_none() {
            if sh.funcs.get(a).is_some_and(|e| e.readonly) {
                sh.err_kv2(io, "unset", &(a), "cannot unset: readonly function");
                st = 1;
            } else {
                sh.funcs.remove(a);
            }
            continue;
        }
        let target = sh.resolve_ref(a);
        let a = target.as_ref();
        if let Some((n, sub)) = crate::expand::split_subscripted(a) {
            if sh.lookup(n).is_none() {
                continue;
            }
            let t = match sh.elem_target(a, io)? {
                Ok(t) => t,
                Err(crate::expand::TargetErr::BadSub) => { st = 1; continue; }
                Err(crate::expand::TargetErr::Invalid) => continue,
            };
            let v = match sh.binding_mut(n, false) {
                Some(v) => v,
                None => continue,
            };
            if v.readonly {
                sh.err_kv2(io, "unset", &(n), "cannot unset: readonly variable");
                st = 1;
                continue;
            }
            match (t, &mut v.val) {
                (crate::expand::ElemTarget::All, Value::Arr(m)) => m.clear(),
                (crate::expand::ElemTarget::All, Value::Str(_) | Value::Int(_)) => {
                    sh.err_kv2(io, "unset", &(n), "not an array variable");
                    st = 1;
                }
                (crate::expand::ElemTarget::All, Value::Assoc(m)) => { m.remove(sub); }
                (crate::expand::ElemTarget::Elem(_, key, _), Value::Assoc(m)) => { m.remove(&key); }
                (crate::expand::ElemTarget::Elem(_, _, idx), Value::Arr(m)) => {
                    let i = if idx < 0 { m.keys().last().map_or(0, |k| *k as i64 + 1) + idx } else { idx };
                    if i < 0 {
                        sh.errf(io, format_args!("unset: [{}]: bad array subscript", idx));
                        st = 1;
                        continue;
                    }
                    m.remove(&(i as usize));
                }
                (crate::expand::ElemTarget::Elem(_, _, idx), Value::Str(_) | Value::Int(_)) => {
                    if idx == 0 {
                        if let Err(e) = sh.unset_var(n) {
                            sh.err_kv(io, "unset", &(e));
                            st = 1;
                        }
                    } else {
                        sh.err_kv2(io, "unset", &(n), "not an array variable");
                        st = 1;
                    }
                }
                (crate::expand::ElemTarget::Var(_), _) => {}
            }
        } else if let Err(e) = sh.unset_raw(a) {
            sh.err_kv(io, "unset", &(e));
            st = 1;
        }
    }
    Ok(st)
}

#[inline(never)]
fn mapfile(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    let (mut trim, mut delim) = (false, b'\n');
    let (mut count, mut skip, mut origin, mut fd) = (0, 0, None, 0);
    let (mut callback, mut quantum) = (None, 5000);
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(&arg) = args.peek() {
        if !arg.starts_with('-') || arg == "-" { break; }
        args.next();
        if arg == "--" { break; }
        let mut opts = arg[1..].chars();
        while let Some(c) = opts.next() {
            if c == 't' { trim = true; continue; }
            if !"dnsuOCc".contains(c) {
                return Ok(usage_opt(sh, io, "mapfile", c));
            }
            let v = if !opts.as_str().is_empty() { opts.as_str() }
                else if let Some(v) = args.next() { v }
                else { return Ok(usage(sh, io, &format!("mapfile: -{}: option requires an argument", c))); };
            match c {
                'd' => delim = v.bytes().next().unwrap_or(0),
                'C' => callback = Some(v),
                _ => match v.trim_matches(|ch: char| ch.is_ascii_whitespace()).parse::<u32>().ok().map(|n| n as usize) {
                    Some(n) if c == 'n' => count = n,
                    Some(n) if c == 's' => skip = n,
                    Some(n) if c == 'O' => origin = Some(n),
                    Some(n) if c == 'c' && n != 0 => quantum = n,
                    Some(n) if c == 'u' && io.get_fd(n).is_some() => fd = n,
                    _ => {
                        sh.errf(io, format_args!("mapfile: {}: invalid argument for -{}", v, c));
                        return Ok(1);
                    }
                },
            }
            break;
        }
    }
    let name = args.next().unwrap_or("MAPFILE");
    if !crate::parser::is_name(name) {
        sh.errf(io, format_args!("mapfile: '{}': not a valid identifier", name));
        return Ok(1);
    }
    if let Some(v) = sh.lookup(name) {
        if v.readonly || matches!(v.val, Value::Assoc(_)) {
            let why = if v.readonly { "readonly variable" } else { "not an indexed array" };
            sh.errf(io, format_args!("mapfile: {}: {}", name, why));
            return Ok(1);
        }
    }
    let value = |rec: &[u8]| {
        let rec = if trim {
            match rec.strip_suffix(&[delim]) {
                Some(r) if path::IS_WIN && delim == b'\n' => r.strip_suffix(b"\r").unwrap_or(r),
                Some(r) => r,
                None => rec,
            }
        } else {
            rec
        };
        // Bash stores C strings: a NUL truncates the value, not the input record.
        crate::shell::encode_raw_bytes(rec.split(|&b| b == 0).next().unwrap_or_default())
    };
    let mut items = Vec::new();
    if count == 0 && callback.is_none() {
        // No other consumer can run before EOF. Split borrowed slices rather
        // than growing a temporary byte vector for every record.
        if let Some(f) = io.get_fd(fd) {
            let mut data = take_pushback(f);
            let _ = (&**f).read_to_end(&mut data);
            for rec in data.split_inclusive(|&b| b == delim).skip(skip) {
                items.push(value(rec));
            }
        }
    } else if callback.is_none() && io.get_fd(fd).is_some_and(|f| kind_cached(f) == SrcKind::File) {
        let mut src = ByteSrc::new(io, fd);
        let mut n = 0;
        let mut buf = Vec::new();
        while n < count {
            buf.clear();
            let (ended, _) = src.read_raw_until(delim, &mut buf, false);
            if ended { buf.push(delim); }
            if buf.is_empty() { break; }
            if skip > 0 { skip -= 1; continue; }
            items.push(value(&buf));
            n += 1;
        }
        src.finish();
    } else {
        // A callback may read from this very descriptor. Commit one record
        // before evaluating it, and publish previous elements immediately.
        if callback.is_some() && origin.is_none() { sh.set_array(name, vec![]).ok(); }
        let mut n = 0;
        let mut buf = Vec::new();
        while count == 0 || n < count {
            if !read_record(io, fd, delim, &mut buf) { break; }
            if skip > 0 { skip -= 1; continue; }
            let line = value(&buf);
            let i = (origin.unwrap_or(0) as u32).wrapping_add(n as u32) as usize;
            n += 1;
            if let Some(cb) = callback {
                if n % quantum == 0 {
                    let cmd = format!("{} {} {}", cb, i, crate::shell::quote_for_trace(&line));
                    let saved = (sh.line, sh.status);
                    let result = sh.run_source(&cmd, io);
                    (sh.line, sh.status) = saved;
                    result?;
                }
                if let Err(e) = sh.set_elem(name, "", i as i64, line) {
                    sh.errmsg(io, &e);
                    return Ok(1);
                }
            } else {
                items.push(line);
            }
        }
        if callback.is_some() { return Ok(0); }
    }
    if let Some(start) = origin {
        for (k, v) in items.into_iter().enumerate() {
            let idx = (start as u32).wrapping_add(k as u32) as i64;
            sh.set_elem(name, "", idx, v).ok();
        }
    } else {
        sh.set_array(name, items).ok();
    }
    Ok(0)
}

/// Read exactly one record (including its delimiter) without stealing the
/// next command's bytes. Reuse the raw read scanner and the caller's buffer.
fn read_record(io: &Io, fd: usize, delim: u8, buf: &mut Vec<u8>) -> bool {
    let mut attempt = 0;
    loop {
        buf.clear();
        let mut src = ByteSrc::new(io, fd);
        if attempt >= 2 { src.force_bytes(); }
        let (ended, _) = src.read_raw_until(delim, buf, false);
        if src.finish() {
            if ended { buf.push(delim); }
            return !buf.is_empty();
        }
        attempt += 1;
    }
}

// ------------------------------------------------------------ type etc.

fn format_func_entry(name: &str, entry: &crate::shell::FuncEntry) -> String {
    let raw = entry.src.trim();
    if let Some(inner) = raw.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut s = format!("{} () \n{{ \n", name);
        if !inner.contains('\n') {
            let line = inner.trim().trim_end_matches(';').trim_end();
            if !line.is_empty() {
                s.push_str("    ");
                s.push_str(line);
                s.push('\n');
            }
        } else {
            for line in inner.lines() {
                let t = line.trim();
                if !t.is_empty() {
                    s.push_str("    ");
                    s.push_str(t);
                    s.push('\n');
                }
            }
        }
        s.push_str("}\n");
        return s;
    }
    if !raw.is_empty() {
        return format!("{} () \n{}\n", name, raw);
    }
    format!("{} () \n{{ \n    {}\n}}\n", name, crate::jobs::command_src(&entry.body))
}

fn caller_builtin(sh: &Shell, args: &[String], io: &Io) -> i32 {
    if sh.func_depth == 0 && sh.source_depth == 0 {
        return 1;
    }
    let frames = &sh.call_frames;
    if frames.is_empty() {
        return 1;
    }
    let n = frames.len();
    if args.is_empty() {
        let top = &frames[n - 1];
        let src = if n >= 2 { frames[n - 2].def_source() } else { "NULL" };
        io.outf(format_args!("{} {}\n", top.call_line(), src));
        return 0;
    }
    let k: usize = match args[0].trim().parse() {
        Ok(k) => k,
        Err(_) => {
            sh.err_kv2(io, "caller", &args[0], "invalid number");
            return 2;
        }
    };
    if k + 2 > n {
        return 1;
    }
    let top = &frames[n - 1 - k];
    let caller_fr = &frames[n - 2 - k];
    io.outf(format_args!("{} {} {}\n", top.call_line(), caller_fr.func_name(), caller_fr.def_source()));
    0
}

fn times_builtin(io: &Io) -> i32 {
    let ((su, ss), (cu, cs)) = crate::shell::cpu_times_pair();
    let fmt = |v: f64| {
        let m = (v / 60.0).floor() as u64;
        let sec = v - (m as f64) * 60.0;
        format!("{}m{:.3}s", m, sec)
    };
    io.outf(format_args!("{} {}\n{} {}\n", fmt(su), fmt(ss), fmt(cu), fmt(cs)));
    0
}

fn describe_cmd_ex(sh: &Shell, n: &str, skip_funcs: bool) -> Option<(String, String)> {
    // (kind, path-ish)
    const KW: &[&str] = &["if", "then", "else", "elif", "fi", "case", "esac", "for", "while", "until", "do", "done", "function", "[[", "]]", "{", "}", "!", "in", "time"];
    if KW.contains(&n) {
        return Some(("keyword".into(), n.into()));
    }
    if !skip_funcs && sh.funcs.contains_key(n) {
        return Some(("function".into(), n.into()));
    }
    if is_builtin(n) {
        return Some(("builtin".into(), n.into()));
    }
    match sh.resolve_command(n) {
        crate::shell::Resolved::Applet => Some(("applet".into(), n.into())),
        crate::shell::Resolved::Path(p) => Some(("file".into(), path::to_posix(&p))),
        crate::shell::Resolved::SelfShell => std::env::current_exe().ok().map(|p| ("file".to_string(), path::to_posix(&p))),
        crate::shell::Resolved::NotFound => None,
    }
}

#[inline(never)]
fn hash_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let (mut clear, mut delete, mut list, mut print_t) = (false, false, false, false);
    let mut set_path: Option<String> = None;
    let mut names: Vec<&str> = Vec::new();
    let mut i = 0;
    let mut done = false;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            let mut cs = a[1..].chars();
            while let Some(c) = cs.next() {
                match c {
                    'r' => clear = true,
                    'd' => delete = true,
                    'l' => list = true,
                    't' => print_t = true,
                    'p' => {
                        let v = if !cs.as_str().is_empty() {
                            cs.as_str().to_string()
                        } else {
                            i += 1;
                            match args.get(i) {
                                Some(s) => s.clone(),
                                None => return usage(sh, io, "hash: -p: option requires an argument"),
                            }
                        };
                        set_path = Some(v);
                        break;
                    }
                    _ => return usage_opt(sh, io, "hash", c),
                }
            }
        } else {
            names.push(a);
        }
        i += 1;
    }
    if clear {
        crate::shell::cmd_cache_clear();
        if let Some(r) = sh.rare.as_deref_mut() {
            r.hash_tbl.clear();
        }
    }
    let mut st = 0;
    if let Some(p) = set_path {
        let tbl = &mut sh.rare.get_or_insert_with(Default::default).hash_tbl;
        for n in names {
            tbl.insert(n.to_string(), p.to_string());
        }
        return 0;
    }
    if delete {
        for n in names {
            let removed = sh.rare.as_deref_mut().and_then(|r| r.hash_tbl.remove(n)).is_some();
            if !removed {
                sh.err_kv2(io, "hash", &(n), "not found");
                st = 1;
            }
        }
        return st;
    }
    if print_t {
        if names.is_empty() {
            return usage(sh, io, "hash: -t: option requires an argument");
        }
        let multi = names.len() > 1;
        for n in names {
            match sh.rare.as_deref().and_then(|r| r.hash_tbl.get(n)) {
                Some(p) => {
                    let ps = path::to_posix(Path::new(p));
                    if multi {
                        io.outf(format_args!("{}\t{}\n", n, ps));
                    } else {
                        io.outf(format_args!("{}\n", ps));
                    }
                }
                None => {
                    sh.err_kv2(io, "hash", &(n), "not found");
                    st = 1;
                }
            }
        }
        return st;
    }
    if names.is_empty() {
        if !clear {
            let mut entries: Vec<(String, String)> = sh
                .rare
                .as_deref()
                .map(|r| r.hash_tbl.iter().map(|(k, v)| (k.clone(), path::to_posix(Path::new(v)))).collect())
                .unwrap_or_default();
            if entries.is_empty() {
                if !list {
                    io.out("hash: hash table empty\n");
                }
            } else {
                crate::applets::sort_cold(&mut entries, |a, b| a.0.cmp(&b.0));
                for (k, v) in entries {
                    if list {
                        io.outf(format_args!("builtin hash -p {} {}\n", v, k));
                    } else {
                        io.outf(format_args!("{}\t{}\n", k, v));
                    }
                }
            }
        }
        return 0;
    }
    for n in names {
        if is_builtin(n) || sh.funcs.contains_key(n) {
            continue;
        }
        if let Some(p) = sh.all_path_hits(n).into_iter().next() {
            sh.rare.get_or_insert_with(Default::default).hash_tbl.insert(n.to_string(), p.to_string_lossy().into_owned());
        } else if crate::applets::has(n) {
            // Built-in applet with no PATH executable (e.g. Windows without coreutils on PATH)
        } else {
            sh.err_kv2(io, "hash", &(n), "not found");
            st = 1;
        }
    }
    st
}

#[inline(never)]
fn type_builtin(sh: &mut Shell, name: &str, args: &[String], io: &Io) -> i32 {
    let mut st = 0;
    let (mut tflag, mut pflag, mut pforce, mut aflag, mut fflag) = (false, false, false, false, false);
    let mut ai = 0;
    while ai < args.len() {
        let a = args[ai].as_str();
        if a == "--" {
            ai += 1;
            break;
        }
        if !a.starts_with('-') || a.len() == 1 {
            break;
        }
        for c in a[1..].chars() {
            match c {
                't' => tflag = true,
                'p' => { pflag = true; pforce = false; }
                'P' => { pflag = true; pforce = true; }
                'a' => aflag = true,
                'f' => fflag = true,
                _ => {
                    if name == "type" {
                        return usage_opt(sh, io, "type", c);
                    }
                }
            }
        }
        ai += 1;
    }
    let quiet_missing = name != "type" || tflag || pflag;
    let emit = |a: &str, kind: &str, p: &str, tflag: bool, pflag: bool, allow_which_fallback: bool| {
        if name == "which" || pflag {
            if kind == "file" || kind == "applet" {
                io.out(p);
                io.out("\n");
            } else if allow_which_fallback && name == "which" {
                io.out(a);
                io.out("\n");
            }
        } else if tflag {
            io.out(if kind == "applet" { "file" } else { kind });
            io.out("\n");
        } else {
            io.out(a);
            io.out(match kind {
                "keyword" => " is a shell keyword\n",
                "function" => " is a function\n",
                "builtin" => " is a shell builtin\n",
                "applet" => " is a flash-sh applet (built-in coreutils)\n",
                _ => " is ",
            });
            if kind == "function" {
                if let Some(entry) = sh.funcs.get(a) {
                    io.out(&format_func_entry(a, entry));
                }
            } else if !matches!(kind, "keyword" | "builtin" | "applet") {
                io.out(p);
                io.out("\n");
            }
        }
    };
    for a in &args[ai..] {
        if pforce {
            let mut hits: Vec<String> = if a.contains('/') || (path::IS_WIN && a.contains('\\')) {
                match sh.resolve_command(a) {
                    crate::shell::Resolved::Path(p) => vec![path::to_posix(&p)],
                    _ => vec![],
                }
            } else {
                sh.all_path_hits(a).into_iter().map(|p| path::to_posix(&p)).collect()
            };
            if hits.is_empty() {
                st = 1;
            } else {
                if !aflag {
                    hits.truncate(1);
                }
                for p in hits {
                    if tflag {
                        io.out("file\n");
                    } else {
                        io.out(&p);
                        io.out("\n");
                    }
                }
            }
            continue;
        }
        if aflag {
            let mut all: Vec<(String, String)> = vec![];
            const KW: &str = "if then else elif fi case esac for while until do done function [[ ]] { } ! in time";
            if KW.split(' ').any(|x| x == a.as_str()) {
                all.push(("keyword".into(), a.clone()));
            }
            if !fflag && sh.funcs.contains_key(a.as_str()) {
                all.push(("function".into(), a.clone()));
            }
            if is_builtin(a) {
                all.push(("builtin".into(), a.clone()));
            }
            if !a.contains('/') {
                let path_hits = sh.all_path_hits(a);
                if path_hits.is_empty() {
                    match sh.resolve_command(a) {
                        crate::shell::Resolved::Applet => all.push(("applet".into(), a.clone())),
                        crate::shell::Resolved::SelfShell => {
                            if let Ok(p) = std::env::current_exe() {
                                all.push(("file".into(), path::to_posix(&p)));
                            }
                        }
                        _ => {}
                    }
                } else {
                    for p in path_hits {
                        let p = path::to_posix(&p);
                        if !all.iter().any(|(_, q)| *q == p) {
                            all.push(("file".into(), p));
                        }
                    }
                }
            } else if let Some(d) = describe_cmd_ex(sh, a, fflag) {
                all.push(d);
            }
            if all.is_empty() {
                if !quiet_missing {
                    sh.err_kv2(io, "type", &(a), "not found");
                }
                st = 1;
            }
            for (kind, p) in all {
                emit(a, &kind, &p, tflag, pflag, false);
            }
            continue;
        }
        match describe_cmd_ex(sh, a, fflag) {
            None => {
                if !quiet_missing {
                    sh.err_kv2(io, "type", &(a), "not found");
                }
                st = 1;
            }
            Some((kind, p)) => emit(a, &kind, &p, tflag, pflag, true),
        }
    }
    st
}

#[inline(never)]
fn command_builtin(sh: &mut Shell, args: &[String], io: &Io) -> R<i32> {
    let mut i = 0;
    let mut v = false;
    let mut vv = false;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].as_str();
        if a == "--" {
            i += 1;
            break;
        }
        for c in a[1..].chars() {
            match c {
                'v' => { v = true; vv = false; }
                'V' => { vv = true; v = false; }
                'p' => {}
                _ => {
                    sh.errf(io, format_args!("command: -{}: invalid option", c));
                    return Ok(2);
                }
            }
        }
        i += 1;
    }
    let rest = &args[i..];
    if rest.is_empty() {
        return Ok(0);
    }
    if v || vv {
        let mut any_found = false;
        for a in rest {
            match describe_cmd_ex(sh, a, false) {
                Some((kind, p)) => {
                    any_found = true;
                    if vv {
                        if kind == "function" {
                            io.outf(format_args!("{} is a function\n", a));
                            if let Some(entry) = sh.funcs.get(a) {
                                io.out(&format_func_entry(a, entry));
                            }
                        } else {
                            io.outf(format_args!("{} is {}\n", a, if kind == "file" { p } else { format!("a shell {}", kind) }));
                        }
                    } else {
                        io.outf(format_args!("{}\n", if kind == "file" { p } else { a.clone() }));
                    }
                }
                None => {
                    if vv {
                        sh.err_kv2(io, "command", &(a), "not found");
                    }
                }
            }
        }
        return Ok(if any_found { 0 } else { 1 });
    }
    // run skipping functions
    if is_builtin(&rest[0]) {
        return run(sh, rest, io);
    }
    sh.run_external(rest, &[], io)
}

// ----------------------------------------------------------------- trap

fn trap_name(s: &str) -> Option<String> {
    let u = s.to_ascii_uppercase();
    let u = u.strip_prefix("SIG").unwrap_or(&u).to_string();
    match u.as_str() {
        "0" | "EXIT" => return Some("EXIT".into()),
        "ERR" | "DEBUG" | "RETURN" => return Some(u),
        _ => {}
    }
    crate::jobs::sig_num(&u).filter(|&n| n > 0).and_then(crate::jobs::sig_name).map(|n| n.to_string())
}

fn trap_sort_key(n: &str) -> (i32, &str) {
    match n {
        "EXIT" => (0, ""),
        "DEBUG" => (100, ""),
        "ERR" => (101, ""),
        "RETURN" => (102, ""),
        _ => (crate::jobs::sig_num(n).unwrap_or(99), n),
    }
}

fn trap_display(n: &str) -> String {
    if matches!(n, "EXIT" | "DEBUG" | "ERR" | "RETURN") {
        n.to_string()
    } else {
        format!("SIG{}", n)
    }
}

#[inline(never)]
fn trap(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut args: Vec<String> = args.to_vec();
    if args.first().map(|a| a == "--").unwrap_or(false) {
        args.remove(0);
    }
    if args.is_empty() || args[0] == "-p" || args[0] == "-P" {
        let want: Vec<String> = args.iter().skip(1).filter_map(|a| trap_name(a)).collect();
        let src_map = if sh.subshell > 0 {
            sh.rare.as_deref().filter(|r| !r.subshell_traps.is_empty()).map(|r| &r.subshell_traps).unwrap_or(&sh.traps)
        } else {
            &sh.traps
        };
        let mut v: Vec<(&String, &String)> = src_map.iter().filter(|(k, _)| want.is_empty() || want.contains(k)).collect();
        crate::applets::sort_cold(&mut v, |a, b| trap_sort_key(a.0).cmp(&trap_sort_key(b.0)));
        let mut out = String::new();
        for (sig, cmd) in v {
            use std::fmt::Write as _;
            let _ = writeln!(out, "trap -- '{}' {}", cmd.replace('\'', "'\\''"), trap_display(sig));
        }
        io.out(&out);
        return 0;
    }
    if args[0] == "-l" {
        list_signals(io);
        return 0;
    }
    if let Some(r) = sh.rare.as_deref_mut() {
        r.subshell_traps.clear();
    }
    // `trap N...` with a number first means "reset these"
    let reset_form = args.len() == 1 || args[0].parse::<i32>().is_ok() && trap_name(&args[0]).is_some();
    let (action, sigs): (Option<String>, &[String]) = if reset_form {
        (None, &args[..])
    } else if args[0] == "-" {
        (None, &args[1..])
    } else {
        (Some(args[0].clone()), &args[1..])
    };
    let mut st = 0;
    for s in sigs {
        match trap_name(s) {
            Some(name) => {
                if name == "DEBUG" {
                    sh.trap_debug_gen = sh.trap_debug_gen.wrapping_add(1);
                }
                match &action {
                    None => {
                        sh.traps.remove(&name);
                    }
                    Some(a) => {
                        sh.traps.insert(name, a.clone());
                    }
                }
            }
            None => {
                sh.err_kv2(io, "trap", &(s), "invalid signal specification");
                st = 1;
            }
        }
    }
    st
}

// -------------------------------------------------------------- getopts

#[inline(never)]
fn getopts(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    if args.len() < 2 {
        sh.errmsg(io, "getopts: usage: getopts optstring name [arg ...]");
        return 2;
    }
    let optstring = &args[0];
    let var = &args[1];
    let params = if args.len() > 2 { &args[2..] } else { &sh.pos };
    let silent = optstring.starts_with(':');
    let spec = if silent { &optstring[1..] } else { optstring.as_str() };
    let double_colon = spec.starts_with(':');
    let opterr = sh.get_str("OPTERR").map_or(true, |s| s != "0");
    let mut optind: usize = sh.get_str("OPTIND").and_then(|s| s.parse().ok()).unwrap_or(1).max(1);
    let max_optind = params.len() + 1;
    let assign_var = |sh: &mut Shell, val: String, ok_rc: i32| -> i32 {
        if !crate::parser::is_name(var) {
            sh.errf(io, format_args!("getopts: `{}': not a valid identifier", var));
            return 1;
        }
        if let Err(e) = sh.set_var(var, val) {
            sh.errmsg(io, &e);
            return 2;
        }
        ok_rc
    };
    let set_optarg = |sh: &mut Shell, val: Option<String>| {
        let r = match val {
            Some(v) => sh.set_var("OPTARG", v),
            None => sh.unset_var("OPTARG"),
        };
        if let Err(e) = r {
            sh.errmsg(io, &e);
        }
    };
    let finish = |sh: &mut Shell, optind: usize| -> i32 {
        let clamped = optind.min(max_optind);
        let _ = sh.set_var("OPTIND", clamped.to_string());
        sh.getopts_sub = 1;
        set_optarg(sh, None);
        assign_var(sh, "?".into(), 1)
    };
    let arg = match params.get(optind - 1) {
        Some(a) => a,
        None => return finish(sh, optind),
    };
    if sh.getopts_sub == 1 {
        if arg == "--" {
            return finish(sh, optind + 1);
        }
        if !arg.starts_with('-') || arg == "-" {
            return finish(sh, optind);
        }
    }
    // Bash scans getopts option characters byte-by-byte even in UTF-8 locales.
    let arg_bytes = crate::shell::decode_raw_bytes(arg);
    let spec_bytes = crate::shell::decode_raw_bytes(spec);
    let Some(&cb) = arg_bytes.get(sh.getopts_sub) else {
        return finish(sh, optind);
    };
    let c_str = crate::shell::encode_raw_bytes(&[cb]);
    let arg_len = arg_bytes.len();
    let mut next_sub = sh.getopts_sub + 1;
    let pos = spec_bytes.iter().position(|&b| b == cb);
    let takes = pos.map(|p| spec_bytes.get(p + 1) == Some(&b':')).unwrap_or(false);
    let (var_val, optarg_val) = if pos.is_none() || cb == b':' {
        if silent {
            ("?".to_string(), Some(c_str))
        } else {
            if opterr {
                sh.errf(io, format_args!("illegal option -- {}", c_str));
            }
            ("?".to_string(), None)
        }
    } else if takes {
        if next_sub < arg_len {
            let v = crate::shell::encode_raw_bytes(&arg_bytes[next_sub..]);
            next_sub = arg_len;
            (c_str, Some(v))
        } else if let Some(nx) = params.get(optind) {
            let v = nx.clone();
            optind += 1;
            next_sub = arg_len;
            (c_str, Some(v))
        } else {
            optind += 1;
            next_sub = 1;
            let _ = sh.set_var("OPTIND", optind.to_string());
            sh.getopts_sub = next_sub;
            if silent {
                set_optarg(sh, Some(if double_colon { String::new() } else { c_str }));
                return assign_var(sh, ":".into(), 0);
            } else {
                if opterr {
                    sh.errf(io, format_args!("option requires an argument -- {}", c_str));
                }
                set_optarg(sh, None);
                return assign_var(sh, "?".into(), 0);
            }
        }
    } else {
        (c_str, None)
    };
    if next_sub >= arg_len {
        optind += 1;
        next_sub = 1;
    }
    let _ = sh.set_var("OPTIND", optind.to_string());
    sh.getopts_sub = next_sub;
    set_optarg(sh, optarg_val);
    assign_var(sh, var_val, 0)
}

#[inline(never)]
fn wait_builtin(sh: &mut Shell, mut args: &[String], io: &Io) -> R<i32> {
    let (mut any, mut dest) = (false, None);
    while let Some((arg, rest)) = args.split_first() {
        if !arg.starts_with('-') || arg == "-" { break; }
        args = rest;
        if arg == "--" { break; }
        let mut opts = arg[1..].chars();
        while let Some(c) = opts.next() {
            match c {
                'n' => any = true,
                'f' => {}
                'p' => {
                    dest = Some(if !opts.as_str().is_empty() { opts.as_str() }
                        else if let Some((v, rest)) = args.split_first() { args = rest; v.as_str() }
                        else { return Ok(usage(sh, io, "wait: -p: option requires an argument")); });
                    break;
                }
                _ => return Ok(usage_opt(sh, io, "wait", c)),
            }
        }
    }
    let dest_target = if let Some(name) = dest {
        let t = match sh.elem_target(name, io)? {
            Ok(t @ (crate::expand::ElemTarget::Var(_) | crate::expand::ElemTarget::Elem(..))) => t,
            Ok(crate::expand::ElemTarget::All) | Err(crate::expand::TargetErr::Invalid) => {
                sh.errf(io, format_args!("wait: '{}': not a valid identifier", name));
                return Ok(1);
            }
            Err(crate::expand::TargetErr::BadSub) => return Ok(1),
        };
        match &t {
            crate::expand::ElemTarget::Var(n) => {
                if let Err(e) = sh.unset_var(n) {
                    sh.err_kv(io, "wait", &(e));
                    return Ok(1);
                }
            }
            crate::expand::ElemTarget::Elem(n, _, _) => {
                if sh.binding(n, false).is_some_and(|v| v.readonly) {
                    sh.err_kv2(io, "wait", &(n), "readonly variable");
                    return Ok(1);
                }
            }
            crate::expand::ElemTarget::All => {}
        }
        Some(t)
    } else {
        None
    };
    crate::shell::flush_out();
    sh.jobs.own_jobs();
    let mut result = None;
    if any {
        // The job table belongs to this shell. Indices stay valid until we
        // remove the winning job, so resolve filters once, not once per poll.
        let mut indices = Vec::new();
        for id in args {
            if let Some(i) = sh.jobs.find(id) {
                indices.push(i);
            } else if sh.jobs.completed(id).is_none() {
                sh.errf(io, format_args!("wait: '{}': not a pid or valid job spec", id));
            }
        }
        if sh.jobs.list.is_empty() || (!args.is_empty() && indices.is_empty()) { return Ok(127); }
        loop {
            let ready = if args.is_empty() {
                sh.jobs.list.iter_mut().position(crate::jobs::Entry::poll)
            } else {
                indices.iter().copied().find(|&i| sh.jobs.list[i].poll())
            };
            if let Some(i) = ready {
                let res = sh.jobs.reap(i);
                if sh.opts.posix { sh.jobs.forget(res.0); }
                result = Some(res);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    } else if args.is_empty() {
        sh.jobs.wait_all();
        return Ok(0);
    } else {
        for id in args {
            result = match sh.jobs.find(id) {
                Some(i) => Some(sh.jobs.reap(i)),
                None => sh.jobs.completed(id),
            };
            if let Some((pid, _)) = result {
                if sh.opts.posix { sh.jobs.forget(pid); }
            } else if id.starts_with('%') {
                sh.err_kv2(io, "wait", &(id), "no such job");
            } else if id.parse::<u32>().is_ok() {
                sh.errf(io, format_args!("wait: pid {} is not a child of this shell", id));
            } else {
                sh.errf(io, format_args!("wait: '{}': not a pid or valid job spec", id));
            }
        }
    }
    let Some((pid, status)) = result else { return Ok(127) };
    if let Some(t) = dest_target {
        let r = match t {
            crate::expand::ElemTarget::Var(n) => sh.set_var_int(&n, pid as i64),
            crate::expand::ElemTarget::Elem(n, k, idx) => sh.set_elem(&n, &k, idx, pid.to_string()),
            crate::expand::ElemTarget::All => Ok(()),
        };
        if let Err(e) = r {
            sh.errmsg(io, &e);
            return Ok(1);
        }
    }
    Ok(status)
}

fn jobs_builtin(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    let mut only_pid = false;
    let mut long = false;
    let mut running_only = false;
    let mut specs = vec![];
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'p' => only_pid = true,
                    'l' => long = true,
                    'r' => running_only = true,
                    's' | 'n' => {}
                    _ => {
                        sh.errf(io, format_args!("jobs: -{}: invalid option", c));
                        return 2;
                    }
                }
            }
        } else {
            specs.push(a.clone());
        }
    }
    let j = &mut sh.jobs;
    let n = j.list.len();
    let mut out = String::new();
    let mut done = vec![];
    for i in 0..n {
        if !specs.is_empty() && !specs.iter().any(|s| j.find(s) == Some(i)) {
            continue;
        }
        let finished = j.list[i].poll();
        let e = &j.list[i];
        if running_only && finished {
            continue;
        }
        if only_pid {
            use std::fmt::Write as _;
            let _ = writeln!(out, "{}", e.pid);
            continue;
        }
        let mark = if i + 1 == n { '+' } else if i + 2 == n { '-' } else { ' ' };
        let state = match e.status {
            None => "Running".to_string(),
            Some(0) => "Done".to_string(),
            Some(s) if s > 128 => crate::jobs::sig_name(s - 128).map_or(format!("Exit {}", s), |n| match n {
                "TERM" => "Terminated".into(),
                "KILL" => "Killed".into(),
                "INT" => "Interrupt".into(),
                "HUP" => "Hangup".into(),
                other => other.to_string(),
            }),
            Some(s) => format!("Exit {}", s),
        };
        let cmd = if finished { e.cmd.trim_end_matches(" &").to_string() } else { e.cmd.clone() };
        use std::fmt::Write as _;
        if long {
            let _ = writeln!(out, "[{}]{} {:>5} {:<24}{}", e.num, mark, e.pid, state, cmd);
        } else {
            let _ = writeln!(out, "[{}]{}  {:<24}{}", e.num, mark, state, cmd);
        }
        if finished {
            done.push(i);
        }
    }
    // Hide reported jobs, but keep their status for an explicit wait PID.
    for i in done.into_iter().rev() {
        j.reap(i);
    }
    io.out(&out);
    0
}

#[inline(never)]
fn list_signals(io: &Io) {
    use std::fmt::Write as _;
    let mut s = String::new();
    for (k, (n, name)) in crate::jobs::SIGNALS.iter().enumerate() {
        let _ = write!(s, "{:>2}) SIG{}", n, name);
        s.push(if k % 5 == 4 { '\n' } else { '\t' });
    }
    if !s.ends_with('\n') {
        s.push('\n');
    }
    io.out(&s);
}

fn kill(sh: &mut Shell, args: &[String], io: &Io) -> i32 {
    use crate::jobs;
    let mut st = 0;
    let mut sig = 15;
    let mut i = 0;
    let mut list = false;
    let mut targets = vec![];
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            targets.extend(args[i + 1..].iter().cloned());
            break;
        }
        if a == "-l" || a == "-L" {
            list = true;
        } else if a == "-s" || a == "-n" {
            i += 1;
            let v = args.get(i).cloned().unwrap_or_default();
            match jobs::sig_num(&v) {
                Some(n) => sig = n,
                None => {
                    sh.err_kv2(io, "kill", &(v), "invalid signal specification");
                    return 1;
                }
            }
        } else if a.starts_with('-') && a.len() > 1 && !list {
            match jobs::sig_num(&a[1..]) {
                Some(n) => sig = n,
                None => {
                    sh.err_kv2(io, "kill", &(&a[1..]), "invalid signal specification");
                    return 1;
                }
            }
        } else {
            targets.push(a.clone());
        }
        i += 1;
    }
    if list {
        if targets.is_empty() {
            list_signals(io);
            return 0;
        }
        for t in &targets {
            if let Ok(n) = t.parse::<i32>() {
                let n = if n > 128 { n - 128 } else { n };
                match jobs::sig_name(n) {
                    Some(name) => {
                        io.outf(format_args!("{}\n", name));
                    }
                    None => {
                        sh.err_kv2(io, "kill", &(t), "invalid signal specification");
                        st = 1;
                    }
                }
            } else {
                match jobs::sig_num(t) {
                    Some(n) => {
                        io.outf(format_args!("{}\n", n));
                    }
                    None => {
                        sh.err_kv2(io, "kill", &(t), "invalid signal specification");
                        st = 1;
                    }
                }
            }
        }
        return st;
    }
    if targets.is_empty() {
        sh.errmsg(io, "kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]");
        return 2;
    }
    for t in &targets {
        // our own jobs first (pid or %spec)
        {
            let j = &sh.jobs;
            if let Some(k) = j.find(t) {
                if !jobs::signal_entry(&j.list[k], sig) {
                    if sig != 0 {
                        sh.errf(io, format_args!("kill: ({}) - No such process", t));
                    }
                    st = 1;
                }
                continue;
            }
        }
        if t.starts_with('%') {
            sh.err_kv2(io, "kill", &(t), "no such job");
            st = 1;
            continue;
        }
        let pid: u32 = match t.parse() {
            Ok(p) => p,
            Err(_) => {
                sh.err_kv2(io, "kill", &(t), "arguments must be process or job IDs");
                st = 1;
                continue;
            }
        };
        // the shell itself or the current subshell: behave like a delivered signal
        if pid == sh.bashpid || pid == sh.shell_pid && sh.subshell == 0 {
            if sig == 0 {
                continue;
            }
            let name = jobs::sig_name(sig).unwrap_or("");
            match sh.traps.get(name).cloned() {
                Some(cmd) if cmd.is_empty() => continue, // ignored
                Some(cmd) => {
                    crate::shell::SIG_TRAP_PENDING.with(|p| p.borrow_mut().push(cmd));
                    continue;
                }
                None => {
                    if matches!(sig, 17 | 18 | 23 | 28) {
                        continue; // CHLD CONT URG WINCH: ignored by default
                    }
                    crate::shell::SELF_SIGNAL.with(|s| s.set(sig));
                    continue;
                }
            }
        }
        if pid == sh.shell_pid {
            // `kill $$` from a subshell thread: signal the whole shell process
            crate::shell::flush_out();
            #[cfg(unix)]
            {
                if pid > 0 && pid <= i32::MAX as u32 {
                    unsafe {
                        libc::kill(pid as i32, sig);
                    }
                }
                continue;
            }
            #[cfg(windows)]
            crate::proc::kill_all_and_exit(128 + sig, None);
        }
        if !jobs::signal_pid(pid, sig) {
            if sig != 0 {
                sh.errf(io, format_args!("kill: ({}) - No such process", pid));
            }
            st = 1;
        }
    }
    st
}

#[cfg(test)]
mod builtin_table_tests {
    #[test]
    fn is_builtin_matches_list() {
        let mut count = 0;
        for b in super::BUILTINS.split(' ') {
            assert!(super::is_builtin(b), "{}", b);
            count += 1;
        }
        assert_eq!(count, 52);
        assert!(!super::is_builtin("ls") && !super::is_builtin("") && !super::is_builtin("[["));
    }
}
