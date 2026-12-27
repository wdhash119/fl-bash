//! A self-written `diff` (r5): normal and unified (`-u`, `-U N`) output, `-q`, `--label`,
//! `-r` for directories, `-` for stdin, "\ No newline at end of file". Line diff with
//! linear-space bidirectional Myers (1986 §4b) + exact missing-line filter. Exit status
//! like GNU diff: 0 same, 1 different, 2 trouble.
use crate::shell::Io;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn is_dev_stdin(p: &str) -> bool {
    matches!(p, "-" | "/dev/stdin" | "/dev/fd/0")
}

#[inline(never)]
fn join_slash(a: &str, b: &str) -> String {
    let t = a.trim_end_matches('/');
    let mut s = String::with_capacity(t.len() + b.len() + 1);
    s.push_str(t);
    s.push('/');
    s.push_str(b);
    s
}

#[derive(Clone, Copy)]
enum DiffStyle {
    Normal,
    Unified(usize),
    Context(usize),
    Ed,
    SideBySide,
}

struct Opts {
    style: DiffStyle,
    brief: bool,
    report_identical: bool,
    recursive: bool,
    new_file: bool,
    text: bool,
    strip_trailing_cr: bool,
    show_c_func: bool,
    show_func_re: Option<regex::bytes::Regex>,
    suppress_common: bool,
    left_column: bool,
    width: usize,
    labels: Vec<String>,
    excludes: Vec<crate::pattern::Pattern>,
    starting_file: Option<String>,
    raw_opts: Vec<String>,
    ignore_tab_expansion: bool,
    ignore_trailing_space: bool,
    ignore_ws_amount: bool,
    ignore_all_ws: bool,
    ignore_case: bool,
    ignore_blank: bool,
    ignore_re: Vec<regex::bytes::Regex>,
}

#[inline(never)]
pub fn run(args: Vec<String>, io: &Io, cwd: PathBuf) -> i32 {
    let mut o = Opts {
        style: DiffStyle::Normal,
        brief: false,
        report_identical: false,
        recursive: false,
        new_file: false,
        text: false,
        strip_trailing_cr: false,
        show_c_func: false,
        show_func_re: None,
        suppress_common: false,
        left_column: false,
        width: 130,
        labels: vec![],
        excludes: vec![],
        starting_file: None,
        raw_opts: vec![],
        ignore_tab_expansion: false,
        ignore_trailing_space: false,
        ignore_ws_amount: false,
        ignore_all_ws: false,
        ignore_case: false,
        ignore_blank: false,
        ignore_re: vec![],
    };
    let mut ignore_re_pats: Vec<String> = vec![];
    let mut show_func_pat: Option<String> = None;
    let mut max_ctx: Option<usize> = None;
    let mut set_ctx = |v: usize| -> usize {
        let m = max_ctx.map_or(v, |c| c.max(v));
        max_ctx = Some(m);
        m
    };
    let mut style_kind: Option<u8> = None; // 0=normal, 1=unified, 2=context, 3=ed, 4=side-by-side
    let mut set_style = |kind: u8| -> bool {
        if let Some(prev) = style_kind {
            if prev != kind {
                return false;
            }
        }
        style_kind = Some(kind);
        true
    };
    let mut files = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            files.extend(args[i + 1..].iter().cloned());
            break;
        }
        if let Some(l) = a.strip_prefix("--label=") {
            o.labels.push(l.to_string());
            o.raw_opts.push(a.clone());
        } else if a == "--label" || a == "-L" {
            i += 1;
            let Some(v) = args.get(i) else {
                crate::applets::err_opt_arg(io, "diff", a);
                return 2;
            };
            o.labels.push(v.clone());
            o.raw_opts.push(a.clone());
            o.raw_opts.push(v.clone());
        } else if a == "--normal" {
            if !set_style(0) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            o.style = DiffStyle::Normal;
            o.raw_opts.push(a.clone());
        } else if a == "-u" || a == "--unified" {
            if !set_style(1) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            let v = set_ctx(3);
            o.style = DiffStyle::Unified(v);
            o.raw_opts.push(a.clone());
        } else if let Some(n) = a.strip_prefix("--unified=") {
            if !set_style(1) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            match n.parse::<usize>() {
                Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Unified(v); o.raw_opts.push(a.clone()); }
                Err(_) => {
                    io.errf(format_args!("diff: invalid context length '{}'\n", n));
                    return 2;
                }
            }
        } else if a == "-U" {
            if !set_style(1) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            i += 1;
            match args.get(i).map(|s| s.as_str()) {
                Some(n) => match n.parse::<usize>() {
                    Ok(v) => {
                        let v = set_ctx(v);
                        o.style = DiffStyle::Unified(v);
                        o.raw_opts.push(a.clone());
                        o.raw_opts.push(n.to_string());
                    }
                    Err(_) => {
                        io.errf(format_args!("diff: invalid context length '{}'\n", n));
                        return 2;
                    }
                },
                None => {
                    io.err("diff: option requires an argument -- 'U'\n");
                    return 2;
                }
            }
        } else if a.starts_with("-U") && a.len() > 2 {
            if !set_style(1) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            let n = &a[2..];
            match n.parse::<usize>() {
                Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Unified(v); o.raw_opts.push(a.clone()); }
                Err(_) => {
                    io.errf(format_args!("diff: invalid context length '{}'\n", n));
                    return 2;
                }
            }
        } else if a == "-c" || a == "--context" {
            if !set_style(2) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            let v = set_ctx(3);
            o.style = DiffStyle::Context(v);
            o.raw_opts.push(a.clone());
        } else if let Some(n) = a.strip_prefix("--context=") {
            if !set_style(2) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            match n.parse::<usize>() {
                Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Context(v); o.raw_opts.push(a.clone()); }
                Err(_) => {
                    io.errf(format_args!("diff: invalid context length '{}'\n", n));
                    return 2;
                }
            }
        } else if a == "-C" {
            if !set_style(2) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            i += 1;
            match args.get(i).map(|s| s.as_str()) {
                Some(n) => match n.parse::<usize>() {
                    Ok(v) => {
                        let v = set_ctx(v);
                        o.style = DiffStyle::Context(v);
                        o.raw_opts.push(a.clone());
                        o.raw_opts.push(n.to_string());
                    }
                    Err(_) => {
                        io.errf(format_args!("diff: invalid context length '{}'\n", n));
                        return 2;
                    }
                },
                None => {
                    io.err("diff: option requires an argument -- 'C'\n");
                    return 2;
                }
            }
        } else if a.starts_with("-C") && a.len() > 2 {
            if !set_style(2) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            let n = &a[2..];
            match n.parse::<usize>() {
                Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Context(v); o.raw_opts.push(a.clone()); }
                Err(_) => {
                    io.errf(format_args!("diff: invalid context length '{}'\n", n));
                    return 2;
                }
            }
        } else if let Some(pat) = a.strip_prefix("--ignore-matching-lines=") {
            ignore_re_pats.push(pat.to_string());
            o.raw_opts.push(a.clone());
        } else if a == "-I" || a == "--ignore-matching-lines" {
            i += 1;
            let Some(v) = args.get(i) else {
                crate::applets::err_opt_arg(io, "diff", a);
                return 2;
            };
            ignore_re_pats.push(v.clone());
            o.raw_opts.push(a.clone());
            o.raw_opts.push(v.clone());
        } else if a.starts_with("-I") && a.len() > 2 {
            ignore_re_pats.push(a[2..].to_string());
            o.raw_opts.push(a.clone());
        } else if a == "-q" || a == "--brief" {
            o.brief = true;
            o.raw_opts.push(a.clone());
        } else if a == "-s" || a == "--report-identical-files" {
            o.report_identical = true;
            o.raw_opts.push(a.clone());
        } else if a == "-r" || a == "--recursive" {
            o.recursive = true;
            o.raw_opts.push(a.clone());
        } else if a == "-N" || a == "--new-file" {
            o.new_file = true;
            o.raw_opts.push(a.clone());
        } else if a == "-a" || a == "--text" {
            o.text = true;
            o.raw_opts.push(a.clone());
        } else if a == "--strip-trailing-cr" {
            o.strip_trailing_cr = true;
            o.raw_opts.push(a.clone());
        } else if a == "-b" || a == "--ignore-space-change" {
            o.ignore_ws_amount = true;
            o.raw_opts.push(a.clone());
        } else if a == "-w" || a == "--ignore-all-space" {
            o.ignore_all_ws = true;
            o.raw_opts.push(a.clone());
        } else if a == "-i" || a == "--ignore-case" {
            o.ignore_case = true;
            o.raw_opts.push(a.clone());
        } else if a == "-B" || a == "--ignore-blank-lines" {
            o.ignore_blank = true;
            o.raw_opts.push(a.clone());
        } else if a == "-E" || a == "--ignore-tab-expansion" {
            o.ignore_tab_expansion = true;
            o.raw_opts.push(a.clone());
        } else if a == "-Z" || a == "--ignore-trailing-space" {
            o.ignore_trailing_space = true;
            o.raw_opts.push(a.clone());
        } else if a == "-p" || a == "--show-c-function" {
            o.show_c_func = true;
            show_func_pat = None;
            o.raw_opts.push(a.clone());
        } else if let Some(pat) = a.strip_prefix("--show-function-line=") {
            o.show_c_func = false;
            show_func_pat = Some(pat.to_string());
            o.raw_opts.push(a.clone());
        } else if a == "-F" || a == "--show-function-line" {
            i += 1;
            let Some(v) = args.get(i) else {
                crate::applets::err_opt_arg(io, "diff", a);
                return 2;
            };
            o.show_c_func = false;
            show_func_pat = Some(v.clone());
            o.raw_opts.push(a.clone());
            o.raw_opts.push(v.clone());
        } else if a.starts_with("-F") && a.len() > 2 {
            o.show_c_func = false;
            show_func_pat = Some(a[2..].to_string());
            o.raw_opts.push(a.clone());
        } else if a == "--suppress-common-lines" {
            o.suppress_common = true;
            o.raw_opts.push(a.clone());
        } else if a == "--left-column" {
            o.left_column = true;
            o.raw_opts.push(a.clone());
        } else if a == "-e" || a == "--ed" {
            if !set_style(3) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            o.style = DiffStyle::Ed;
            o.raw_opts.push(a.clone());
        } else if a == "-y" || a == "--side-by-side" {
            if !set_style(4) {
                io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                return 2;
            }
            o.style = DiffStyle::SideBySide;
            o.raw_opts.push(a.clone());
        } else if let Some(n) = a.strip_prefix("--width=") {
            match n.parse::<usize>() {
                Ok(v) if v > 0 => { o.width = v; o.raw_opts.push(a.clone()); }
                _ => {
                    io.errf(format_args!("diff: invalid width '{}'\n", n));
                    return 2;
                }
            }
        } else if a == "-W" || a == "--width" {
            i += 1;
            match args.get(i).map(|s| s.as_str()) {
                Some(n) => match n.parse::<usize>() {
                    Ok(v) if v > 0 => {
                        o.width = v;
                        o.raw_opts.push(a.clone());
                        o.raw_opts.push(n.to_string());
                    }
                    _ => {
                        io.errf(format_args!("diff: invalid width '{}'\n", n));
                        return 2;
                    }
                },
                None => {
                    crate::applets::err_opt_arg(io, "diff", a);
                    return 2;
                }
            }
        } else if a.starts_with("-W") && a.len() > 2 {
            let n = &a[2..];
            match n.parse::<usize>() {
                Ok(v) if v > 0 => { o.width = v; o.raw_opts.push(a.clone()); }
                _ => {
                    io.errf(format_args!("diff: invalid width '{}'\n", n));
                    return 2;
                }
            }
        } else if let Some(pat) = a.strip_prefix("--exclude=") {
            o.excludes.push(crate::pattern::compile_str(pat));
            o.raw_opts.push(a.clone());
        } else if a == "-x" || a == "--exclude" {
            i += 1;
            let Some(v) = args.get(i) else {
                crate::applets::err_opt_arg(io, "diff", a);
                return 2;
            };
            o.excludes.push(crate::pattern::compile_str(v));
            o.raw_opts.push(a.clone());
            o.raw_opts.push(v.clone());
        } else if a.starts_with("-x") && a.len() > 2 {
            o.excludes.push(crate::pattern::compile_str(&a[2..]));
            o.raw_opts.push(a.clone());
        } else if let Some(sf) = a.strip_prefix("--starting-file=") {
            o.starting_file = Some(sf.to_string());
            o.raw_opts.push(a.clone());
        } else if a == "-S" || a == "--starting-file" {
            i += 1;
            let Some(v) = args.get(i) else {
                crate::applets::err_opt_arg(io, "diff", a);
                return 2;
            };
            o.starting_file = Some(v.clone());
            o.raw_opts.push(a.clone());
            o.raw_opts.push(v.clone());
        } else if a.starts_with("-S") && a.len() > 2 {
            o.starting_file = Some(a[2..].to_string());
            o.raw_opts.push(a.clone());
        } else if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            let bs = a.as_bytes();
            let mut k = 1;
            let mut pushed_raw = false;
            while k < bs.len() {
                let c = bs[k] as char;
                match c {
                    'u' => {
                        if !set_style(1) {
                            io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                            return 2;
                        }
                        let v = set_ctx(3);
                        o.style = DiffStyle::Unified(v);
                    }
                    'c' => {
                        if !set_style(2) {
                            io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                            return 2;
                        }
                        let v = set_ctx(3);
                        o.style = DiffStyle::Context(v);
                    }
                    'e' => {
                        if !set_style(3) {
                            io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                            return 2;
                        }
                        o.style = DiffStyle::Ed;
                    }
                    'y' => {
                        if !set_style(4) {
                            io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                            return 2;
                        }
                        o.style = DiffStyle::SideBySide;
                    }
                    'q' => o.brief = true,
                    's' => o.report_identical = true,
                    'r' => o.recursive = true,
                    'N' => o.new_file = true,
                    'a' => o.text = true,
                    'w' => o.ignore_all_ws = true,
                    'b' => o.ignore_ws_amount = true,
                    'i' => o.ignore_case = true,
                    'B' => o.ignore_blank = true,
                    'E' => o.ignore_tab_expansion = true,
                    'Z' => o.ignore_trailing_space = true,
                    'p' => { o.show_c_func = true; show_func_pat = None; }
                    'U' | 'C' | 'L' | 'I' | 'F' | 'W' | 'x' | 'S' => {
                        o.raw_opts.push(a.clone());
                        pushed_raw = true;
                        let val: String = if k + 1 < bs.len() {
                            a[k + 1..].to_string()
                        } else {
                            i += 1;
                            let Some(v) = args.get(i) else {
                                io.errf(format_args!("diff: option requires an argument -- '{}'\n", c));
                                return 2;
                            };
                            o.raw_opts.push(v.clone());
                            v.clone()
                        };
                        match c {
                            'U' => {
                                if !set_style(1) {
                                    io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                                    return 2;
                                }
                                match val.parse::<usize>() {
                                    Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Unified(v); }
                                    Err(_) => { io.errf(format_args!("diff: invalid context length '{}'\n", val)); return 2; }
                                }
                            }
                            'C' => {
                                if !set_style(2) {
                                    io.err("diff: conflicting output style options\ndiff: Try 'diff --help' for more information.\n");
                                    return 2;
                                }
                                match val.parse::<usize>() {
                                    Ok(v) => { let v = set_ctx(v); o.style = DiffStyle::Context(v); }
                                    Err(_) => { io.errf(format_args!("diff: invalid context length '{}'\n", val)); return 2; }
                                }
                            }
                            'W' => match val.parse::<usize>() {
                                Ok(v) if v > 0 => o.width = v,
                                _ => { io.errf(format_args!("diff: invalid width '{}'\n", val)); return 2; }
                            },
                            'L' => o.labels.push(val),
                            'I' => ignore_re_pats.push(val),
                            'F' => { o.show_c_func = false; show_func_pat = Some(val); }
                            'x' => o.excludes.push(crate::pattern::compile_str(&val)),
                            'S' => o.starting_file = Some(val),
                            _ => {}
                        }
                        break;
                    }
                    _ => {
                        crate::applets::err_unrec_opt(io, "diff", a);
                        return 2;
                    }
                }
                k += 1;
            }
            if !pushed_raw {
                o.raw_opts.push(a.clone());
            }
        } else if a.starts_with('-') && a != "-" {
            crate::applets::err_unrec_opt(io, "diff", a);
            return 2;
        } else {
            files.push(a.clone());
        }
        i += 1;
    }
    for pat in &ignore_re_pats {
        let rust_pat = crate::applets::grep::ere_to_rust(&crate::applets::grep::bre_to_ere(pat));
        match regex::bytes::RegexBuilder::new(&rust_pat).build() {
            Ok(re) => o.ignore_re.push(re),
            Err(e) => {
                io.errf(format_args!("diff: invalid regular expression '{}': {}\n", pat, e));
                return 2;
            }
        }
    }
    if let Some(ref pat) = show_func_pat {
        let rust_pat = crate::applets::grep::ere_to_rust(&crate::applets::grep::bre_to_ere(pat));
        match regex::bytes::RegexBuilder::new(&rust_pat).build() {
            Ok(re) => o.show_func_re = Some(re),
            Err(e) => {
                io.errf(format_args!("diff: invalid regular expression '{}': {}\n", pat, e));
                return 2;
            }
        }
    }
    if o.labels.len() > 2 {
        io.err("diff: too many file label options\n");
        return 2;
    }
    if files.len() != 2 {
        io.err(if files.len() < 2 { "diff: missing operand\n" } else { "diff: extra operand\n" });
        return 2;
    }
    let mut out: Vec<u8> = Vec::new();
    let st = diff_paths(&files[0], &files[1], &o, io, &cwd, &mut out, true);
    if !out.is_empty() {
        if let Some(mut f) = io.fds[1].as_deref() {
            let _ = f.write_all(&out);
            let _ = f.flush();
        }
    }
    st
}

fn diff_paths(a: &str, b: &str, o: &Opts, io: &Io, cwd: &Path, out: &mut Vec<u8>, top: bool) -> i32 {
    let pa = crate::path::resolve(cwd, a);
    let pb = crate::path::resolve(cwd, b);
    let (da, db) = (!is_dev_stdin(a) && pa.is_dir(), !is_dev_stdin(b) && pb.is_dir());
    if da && db {
        return diff_dirs(a, b, &pa, &pb, o, io, cwd, out);
    }
    // `diff file dir` compares with dir/file
    let (a, b) = if da && !db {
        let base = pb
            .file_name()
            .map(|s| crate::shell::encode_raw_bytes(s.to_string_lossy().as_bytes()))
            .unwrap_or_default();
        (join_slash(a, &base), b.to_string())
    } else if db && !da {
        let base = pa
            .file_name()
            .map(|s| crate::shell::encode_raw_bytes(s.to_string_lossy().as_bytes()))
            .unwrap_or_default();
        (a.to_string(), join_slash(b, &base))
    } else {
        (a.to_string(), b.to_string())
    };
    if is_dev_stdin(&a) && is_dev_stdin(&b) {
        if o.report_identical {
            let _ = writeln!(out, "Files {} and {} are identical", a, b);
        }
        return 0;
    }
    // Streaming constant-memory fastpath for `diff -q` (files or one stdin `-`, with or without normalization).
    let has_norm = o.strip_trailing_cr
        || o.ignore_tab_expansion
        || o.ignore_trailing_space
        || o.ignore_ws_amount
        || o.ignore_all_ws
        || o.ignore_case
        || o.ignore_blank
        || !o.ignore_re.is_empty();
    if o.brief && o.ignore_re.is_empty() {
        if !has_norm {
            if let Some(rc) = brief_files_fast(&a, &b, o, io, cwd, out) {
                if rc == 0 && o.report_identical {
                    let _ = writeln!(out, "Files {} and {} are identical", a, b);
                }
                return rc;
            }
        } else if let Some(rc) = brief_norm_stream(&a, &b, o, io, cwd, out) {
            if rc == 0 && o.report_identical {
                let _ = writeln!(out, "Files {} and {} are identical", a, b);
            }
            return rc;
        }
    }
    let (ta, a_missing) = match read_input(&a, io, cwd) {
        Ok(t) => (t, false),
        Err((true, _)) if o.new_file => (Vec::new(), true),
        Err((_, e)) => {
            io.errf(format_args!("diff: {}: {}\n", a, e));
            return 2;
        }
    };
    let (tb, b_missing) = match read_input(&b, io, cwd) {
        Ok(t) => (t, false),
        Err((true, _)) if o.new_file && !a_missing => (Vec::new(), true),
        Err((_, e)) => {
            if a_missing {
                io.errf(format_args!("diff: {}: No such file or directory\n", a));
            }
            io.errf(format_args!("diff: {}: {}\n", b, e));
            return 2;
        }
    };
    if ta == tb && !matches!(o.style, DiffStyle::SideBySide) {
        if o.report_identical {
            let _ = writeln!(out, "Files {} and {} are identical", a, b);
        }
        return 0;
    }
    let is_bin = !o.text && (ta[..ta.len().min(8192)].contains(&0) || tb[..tb.len().min(8192)].contains(&0));
    if is_bin {
        if o.brief {
            let _ = writeln!(out, "Files {} and {} differ", a, b);
        } else {
            let _ = writeln!(out, "Binary files {} and {} differ", a, b);
        }
        return 1;
    }
    if o.brief && !has_norm {
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    let la = split_lines(&ta, o.strip_trailing_cr);
    let lb = split_lines(&tb, o.strip_trailing_cr);
    let (ids_a, ids_b, unique_cnt) = intern_lines(&la, &lb, o);
    if o.brief && o.ignore_re.is_empty() {
        let same = if !o.ignore_blank {
            ids_a == ids_b
        } else {
            let ws_blank = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space;
            let mut ia = la.iter().enumerate().filter(|(_, l)| !is_blank_line(l.text, ws_blank)).map(|(i, _)| ids_a[i]);
            let mut ib = lb.iter().enumerate().filter(|(_, l)| !is_blank_line(l.text, ws_blank)).map(|(i, _)| ids_b[i]);
            ia.by_ref().eq(ib.by_ref())
        };
        if same {
            if o.report_identical {
                let _ = writeln!(out, "Files {} and {} are identical", a, b);
            }
            return 0;
        }
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    let script = myers_linear(&ids_a, &ids_b, unique_cnt);
    let ignored = compute_ignored_hunks(&script, &la, &lb, o);
    let has_diff = script.iter().enumerate().any(|(idx, e)| !matches!(e, Edit::Eq(..)) && !ignored[idx]);
    if !has_diff {
        if matches!(o.style, DiffStyle::SideBySide) && !o.brief && !o.suppress_common {
            side_by_side(&script, &ignored, &la, &lb, o.width, false, o.left_column, out);
        }
        if o.report_identical {
            let _ = writeln!(out, "Files {} and {} are identical", a, b);
        }
        return 0;
    }
    if o.brief {
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    if !top {
        out.extend_from_slice(b"diff");
        for opt in &o.raw_opts {
            out.push(b' ');
            out.extend_from_slice(opt.as_bytes());
        }
        let _ = writeln!(out, " {} {}", a, b);
    }
    match o.style {
        DiffStyle::Unified(ctx) => {
            write_u_header(out, b"--- ", o.labels.first().map(|s| s.as_str()), &a, a_missing, cwd);
            write_u_header(out, b"+++ ", o.labels.get(1).map(|s| s.as_str()), &b, b_missing, cwd);
            unified(&script, &ignored, &la, &lb, ctx, o.show_c_func, o.show_func_re.as_ref(), out);
        }
        DiffStyle::Context(ctx) => {
            write_u_header(out, b"*** ", o.labels.first().map(|s| s.as_str()), &a, a_missing, cwd);
            write_u_header(out, b"--- ", o.labels.get(1).map(|s| s.as_str()), &b, b_missing, cwd);
            context_diff(&script, &ignored, &la, &lb, ctx, o.show_c_func, o.show_func_re.as_ref(), out);
        }
        DiffStyle::Ed => {
            if ed_diff(&script, &ignored, &la, &lb, out) {
                io.errf(format_args!("diff: {}: No newline at end of file\n", b));
                return 2;
            }
        }
        DiffStyle::SideBySide => {
            side_by_side(&script, &ignored, &la, &lb, o.width, o.suppress_common, o.left_column, out);
        }
        DiffStyle::Normal => {
            normal(&script, &ignored, &la, &lb, out);
        }
    }
    1
}

enum DirTask {
    Emit(i32, String),
    CompareFiles {
        sa: String,
        sb: String,
        pa: PathBuf,
        pb: PathBuf,
        size_a: Option<u64>,
        size_b: Option<u64>,
    },
}

fn read_dir_typed(p: &Path) -> Vec<(String, bool, Option<u64>)> {
    let mut v: Vec<(String, bool, Option<u64>)> = std::fs::read_dir(p)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let (is_dir, len) = match e.file_type() {
                        Ok(ft) if ft.is_dir() => (true, None),
                        Ok(ft) if ft.is_file() => (false, e.metadata().ok().map(|m| m.len())),
                        _ => {
                            let md = crate::path::win_verbatim_if_trailing(e.path()).metadata().ok();
                            let d = md.as_ref().is_some_and(|m| m.is_dir());
                            let l = md.filter(|m| m.is_file()).map(|m| m.len());
                            (d, l)
                        }
                    };
                    (name, is_dir, len)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|x, y| x.0.cmp(&y.0));
    v
}

#[inline(never)]
fn collect_dir_one_side(a: &str, b: &str, dir_path: &Path, a_exists: bool, o: &Opts, tasks: &mut Vec<DirTask>) {
    let entries = read_dir_typed(dir_path);
    for (n, is_dir, len) in entries {
        if o.excludes.iter().any(|p| p.matches(&n)) {
            continue;
        }
        let sa = join_slash(a, &n);
        let sb = join_slash(b, &n);
        let sub = crate::path::win_verbatim_if_trailing(dir_path.join(&n));
        if is_dir {
            if o.recursive {
                collect_dir_one_side(&sa, &sb, &sub, a_exists, o, tasks);
            }
        } else {
            let (pa, pb, size_a, size_b) = if a_exists {
                (sub, PathBuf::new(), len, Some(0))
            } else {
                (PathBuf::new(), sub, Some(0), len)
            };
            tasks.push(DirTask::CompareFiles { sa, sb, pa, pb, size_a, size_b });
        }
    }
}

#[inline(never)]
fn collect_dir_tasks(a: &str, b: &str, pa: &Path, pb: &Path, o: &Opts, top_level: bool, tasks: &mut Vec<DirTask>) {
    let ea = read_dir_typed(pa);
    let eb = read_dir_typed(pb);
    let (mut ia, mut ib) = (0usize, 0usize);
    let skip_start = |n: &str| -> bool {
        top_level && o.starting_file.as_deref().is_some_and(|sf| n < sf)
    };
    while ia < ea.len() || ib < eb.len() {
        let ord = match (ea.get(ia), eb.get(ib)) {
            (Some(xa), Some(xb)) => xa.0.cmp(&xb.0),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => break,
        };
        match ord {
            std::cmp::Ordering::Less => {
                let (ref n, is_dir, len) = ea[ia];
                ia += 1;
                if skip_start(n) || o.excludes.iter().any(|p| p.matches(n)) {
                    continue;
                }
                if o.new_file {
                    let sa = join_slash(a, n);
                    let sb = join_slash(b, n);
                    let sub = crate::path::win_verbatim_if_trailing(pa.join(n));
                    if is_dir {
                        if o.recursive {
                            collect_dir_one_side(&sa, &sb, &sub, true, o, tasks);
                        } else {
                            tasks.push(DirTask::Emit(1, format!("Only in {}: {}", a.trim_end_matches('/'), n)));
                        }
                    } else {
                        tasks.push(DirTask::CompareFiles { sa, sb, pa: sub, pb: crate::path::win_verbatim_if_trailing(pb.join(n)), size_a: len, size_b: Some(0) });
                    }
                } else {
                    tasks.push(DirTask::Emit(1, format!("Only in {}: {}", a.trim_end_matches('/'), n)));
                }
            }
            std::cmp::Ordering::Greater => {
                let (ref n, is_dir, len) = eb[ib];
                ib += 1;
                if skip_start(n) || o.excludes.iter().any(|p| p.matches(n)) {
                    continue;
                }
                if o.new_file {
                    let sa = join_slash(a, n);
                    let sb = join_slash(b, n);
                    let sub = crate::path::win_verbatim_if_trailing(pb.join(n));
                    if is_dir {
                        if o.recursive {
                            collect_dir_one_side(&sa, &sb, &sub, false, o, tasks);
                        } else {
                            tasks.push(DirTask::Emit(1, format!("Only in {}: {}", b.trim_end_matches('/'), n)));
                        }
                    } else {
                        tasks.push(DirTask::CompareFiles { sa, sb, pa: crate::path::win_verbatim_if_trailing(pa.join(n)), pb: sub, size_a: Some(0), size_b: len });
                    }
                } else {
                    tasks.push(DirTask::Emit(1, format!("Only in {}: {}", b.trim_end_matches('/'), n)));
                }
            }
            std::cmp::Ordering::Equal => {
                let (ref n, xa, la) = ea[ia];
                let (_, xb, lb) = (&eb[ib].0, eb[ib].1, eb[ib].2);
                ia += 1;
                ib += 1;
                if skip_start(n) || o.excludes.iter().any(|p| p.matches(n)) {
                    continue;
                }
                let sa = join_slash(a, n);
                let sb = join_slash(b, n);
                let sub_a = crate::path::win_verbatim_if_trailing(pa.join(n));
                let sub_b = crate::path::win_verbatim_if_trailing(pb.join(n));
                if xa && xb {
                    if o.recursive {
                        collect_dir_tasks(&sa, &sb, &sub_a, &sub_b, o, false, tasks);
                    } else {
                        tasks.push(DirTask::Emit(0, format!("Common subdirectories: {} and {}", sa, sb)));
                    }
                } else if xa != xb {
                    tasks.push(DirTask::Emit(
                        1,
                        format!(
                            "File {} is a {} while file {} is a {}",
                            sa,
                            if xa { "directory" } else { "regular file" },
                            sb,
                            if xb { "directory" } else { "regular file" }
                        ),
                    ));
                } else {
                    tasks.push(DirTask::CompareFiles { sa, sb, pa: sub_a, pb: sub_b, size_a: la, size_b: lb });
                }
            }
        }
    }
}

fn open_disk_brief(p: &Path, new_file: bool) -> Result<Option<std::fs::File>, (bool, String)> {
    if p.as_os_str().is_empty() {
        return if new_file {
            Ok(None)
        } else {
            Err((true, "No such file or directory".to_string()))
        };
    }
    match std::fs::File::open(p) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && new_file => Ok(None),
        Err(e) => Err((e.kind() == std::io::ErrorKind::NotFound, crate::shell::io_err_text(&e))),
    }
}

#[inline(never)]
fn diff_file_pair_disk(
    a: &str,
    b: &str,
    pa: &Path,
    pb: &Path,
    size_a: Option<u64>,
    size_b: Option<u64>,
    o: &Opts,
    cwd: &Path,
    out: &mut Vec<u8>,
    err: &mut Vec<u8>,
    ba: &mut Vec<u8>,
    bb: &mut Vec<u8>,
) -> i32 {
    let has_norm = o.strip_trailing_cr
        || o.ignore_tab_expansion
        || o.ignore_trailing_space
        || o.ignore_ws_amount
        || o.ignore_all_ws
        || o.ignore_case
        || o.ignore_blank
        || !o.ignore_re.is_empty();
    if o.brief && !has_norm {
        if let (Some(la), Some(lb)) = (size_a, size_b) {
            if la != lb {
                let _ = writeln!(out, "Files {} and {} differ", a, b);
                return 1;
            }
            if la == 0 {
                if o.report_identical {
                    let _ = writeln!(out, "Files {} and {} are identical", a, b);
                }
                return 0;
            }
        }
        let (mut fa, a_miss) = match open_disk_brief(pa, o.new_file) {
            Ok(f) => (f, false),
            Err((_, e)) => {
                let _ = writeln!(err, "diff: {}: {}", a, e);
                return 2;
            }
        };
        let a_miss = fa.is_none() || a_miss;
        let mut fb = match open_disk_brief(pb, o.new_file && !a_miss) {
            Ok(f) => f,
            Err((_, e)) => {
                if a_miss {
                    let _ = writeln!(err, "diff: {}: No such file or directory", a);
                }
                let _ = writeln!(err, "diff: {}: {}", b, e);
                return 2;
            }
        };
        if size_a.is_none() || size_b.is_none() {
            if let (Some(ref f1), Some(ref f2)) = (&fa, &fb) {
                if let (Ok(m1), Ok(m2)) = (f1.metadata(), f2.metadata()) {
                    if m1.is_file() && m2.is_file() {
                        if m1.len() != m2.len() {
                            let _ = writeln!(out, "Files {} and {} differ", a, b);
                            return 1;
                        }
                        if m1.len() == 0 {
                            if o.report_identical {
                                let _ = writeln!(out, "Files {} and {} are identical", a, b);
                            }
                            return 0;
                        }
                    }
                }
            }
        }
        let read_chunk = |opt: &mut Option<std::fs::File>, buf: &mut [u8]| -> Result<usize, std::io::Error> {
            let Some(f) = opt.as_mut() else { return Ok(0); };
            let mut got = 0;
            while got < buf.len() {
                match f.read(&mut buf[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(got)
        };
        loop {
            let na = match read_chunk(&mut fa, ba) {
                Ok(n) => n,
                Err(e) => {
                    let _ = writeln!(err, "diff: {}: {}", a, crate::shell::io_err_text(&e));
                    return 2;
                }
            };
            let nb = match read_chunk(&mut fb, bb) {
                Ok(n) => n,
                Err(e) => {
                    let _ = writeln!(err, "diff: {}: {}", b, crate::shell::io_err_text(&e));
                    return 2;
                }
            };
            if na != nb || ba[..na] != bb[..nb] {
                let _ = writeln!(out, "Files {} and {} differ", a, b);
                return 1;
            }
            if na == 0 {
                if o.report_identical {
                    let _ = writeln!(out, "Files {} and {} are identical", a, b);
                }
                return 0;
            }
        }
    }
    let read_disk = |p: &Path| -> Result<Vec<u8>, (bool, String)> {
        if p.as_os_str().is_empty() {
            return Err((true, "No such file or directory".to_string()));
        }
        std::fs::read(p).map_err(|e| (e.kind() == std::io::ErrorKind::NotFound, crate::shell::io_err_text(&e)))
    };
    let (ta, a_missing) = match read_disk(pa) {
        Ok(t) => (t, false),
        Err((true, _)) if o.new_file => (Vec::new(), true),
        Err((_, e)) => {
            let _ = writeln!(err, "diff: {}: {}", a, e);
            return 2;
        }
    };
    let (tb, b_missing) = match read_disk(pb) {
        Ok(t) => (t, false),
        Err((true, _)) if o.new_file && !a_missing => (Vec::new(), true),
        Err((_, e)) => {
            if a_missing {
                let _ = writeln!(err, "diff: {}: No such file or directory", a);
            }
            let _ = writeln!(err, "diff: {}: {}", b, e);
            return 2;
        }
    };
    if ta == tb && !matches!(o.style, DiffStyle::SideBySide) {
        if o.report_identical {
            let _ = writeln!(out, "Files {} and {} are identical", a, b);
        }
        return 0;
    }
    let is_bin = !o.text && (ta[..ta.len().min(8192)].contains(&0) || tb[..tb.len().min(8192)].contains(&0));
    if is_bin {
        if o.brief {
            let _ = writeln!(out, "Files {} and {} differ", a, b);
        } else {
            let _ = writeln!(out, "Binary files {} and {} differ", a, b);
        }
        return 1;
    }
    if o.brief && !has_norm {
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    let la = split_lines(&ta, o.strip_trailing_cr);
    let lb = split_lines(&tb, o.strip_trailing_cr);
    let (ids_a, ids_b, unique_cnt) = intern_lines(&la, &lb, o);
    if o.brief && o.ignore_re.is_empty() {
        let same = if !o.ignore_blank {
            ids_a == ids_b
        } else {
            let ws_blank = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space;
            let mut ia = la.iter().enumerate().filter(|(_, l)| !is_blank_line(l.text, ws_blank)).map(|(i, _)| ids_a[i]);
            let mut ib = lb.iter().enumerate().filter(|(_, l)| !is_blank_line(l.text, ws_blank)).map(|(i, _)| ids_b[i]);
            ia.by_ref().eq(ib.by_ref())
        };
        if same {
            if o.report_identical {
                let _ = writeln!(out, "Files {} and {} are identical", a, b);
            }
            return 0;
        }
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    let script = myers_linear(&ids_a, &ids_b, unique_cnt);
    let ignored = compute_ignored_hunks(&script, &la, &lb, o);
    let has_diff = script.iter().enumerate().any(|(idx, e)| !matches!(e, Edit::Eq(..)) && !ignored[idx]);
    if !has_diff {
        if matches!(o.style, DiffStyle::SideBySide) && !o.brief && !o.suppress_common {
            side_by_side(&script, &ignored, &la, &lb, o.width, false, o.left_column, out);
        }
        if o.report_identical {
            let _ = writeln!(out, "Files {} and {} are identical", a, b);
        }
        return 0;
    }
    if o.brief {
        let _ = writeln!(out, "Files {} and {} differ", a, b);
        return 1;
    }
    out.extend_from_slice(b"diff");
    for opt in &o.raw_opts {
        out.push(b' ');
        out.extend_from_slice(opt.as_bytes());
    }
    let _ = writeln!(out, " {} {}", a, b);
    match o.style {
        DiffStyle::Unified(ctx) => {
            write_u_header(out, b"--- ", o.labels.first().map(|s| s.as_str()), a, a_missing, cwd);
            write_u_header(out, b"+++ ", o.labels.get(1).map(|s| s.as_str()), b, b_missing, cwd);
            unified(&script, &ignored, &la, &lb, ctx, o.show_c_func, o.show_func_re.as_ref(), out);
        }
        DiffStyle::Context(ctx) => {
            write_u_header(out, b"*** ", o.labels.first().map(|s| s.as_str()), a, a_missing, cwd);
            write_u_header(out, b"--- ", o.labels.get(1).map(|s| s.as_str()), b, b_missing, cwd);
            context_diff(&script, &ignored, &la, &lb, ctx, o.show_c_func, o.show_func_re.as_ref(), out);
        }
        DiffStyle::Ed => {
            if ed_diff(&script, &ignored, &la, &lb, out) {
                let _ = writeln!(err, "diff: {}: No newline at end of file", b);
                return 2;
            }
        }
        DiffStyle::SideBySide => {
            side_by_side(&script, &ignored, &la, &lb, o.width, o.suppress_common, o.left_column, out);
        }
        DiffStyle::Normal => {
            normal(&script, &ignored, &la, &lb, out);
        }
    }
    1
}

#[inline(never)]
fn diff_dirs(a: &str, b: &str, pa: &Path, pb: &Path, o: &Opts, io: &Io, cwd: &Path, out: &mut Vec<u8>) -> i32 {
    let mut tasks = Vec::new();
    collect_dir_tasks(a, b, pa, pb, o, true, &mut tasks);
    let cmp_indices: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter_map(|(idx, t)| matches!(t, DirTask::CompareFiles { .. }).then_some(idx))
        .collect();
    let mut st = 0;
    if cmp_indices.len() < 16 {
        let mut ba = vec![0u8; 64 * 1024];
        let mut bb = vec![0u8; 64 * 1024];
        let mut err = Vec::new();
        for task in tasks {
            match task {
                DirTask::Emit(rc, line) => {
                    st = st.max(rc);
                    out.extend_from_slice(line.as_bytes());
                    out.push(b'\n');
                }
                DirTask::CompareFiles { sa, sb, pa, pb, size_a, size_b } => {
                    err.clear();
                    let rc = diff_file_pair_disk(&sa, &sb, &pa, &pb, size_a, size_b, o, cwd, out, &mut err, &mut ba, &mut bb);
                    st = st.max(rc);
                    if !err.is_empty() {
                        io.err(&String::from_utf8_lossy(&err));
                    }
                }
            }
        }
        return st;
    }
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
        .min((cmp_indices.len() / 8).max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let tasks_ref = &tasks;
    let cmp_ref = &cmp_indices;
    let mut slots: Vec<Option<(i32, Vec<u8>, Vec<u8>)>> = vec![None; tasks.len()];
    let batches: Vec<Vec<(usize, i32, Vec<u8>, Vec<u8>)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            handles.push(scope.spawn(|| {
                let mut ba = vec![0u8; 64 * 1024];
                let mut bb = vec![0u8; 64 * 1024];
                let mut local = Vec::new();
                loop {
                    let wi = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if wi >= cmp_ref.len() {
                        break;
                    }
                    let tidx = cmp_ref[wi];
                    if let DirTask::CompareFiles { ref sa, ref sb, ref pa, ref pb, size_a, size_b } = tasks_ref[tidx] {
                        let mut lo = Vec::new();
                        let mut le = Vec::new();
                        let rc = diff_file_pair_disk(sa, sb, pa, pb, size_a, size_b, o, cwd, &mut lo, &mut le, &mut ba, &mut bb);
                        local.push((tidx, rc, lo, le));
                    }
                }
                local
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    for batch in batches {
        for (tidx, rc, lo, le) in batch {
            slots[tidx] = Some((rc, lo, le));
        }
    }
    for (idx, task) in tasks.into_iter().enumerate() {
        match task {
            DirTask::Emit(rc, line) => {
                st = st.max(rc);
                out.extend_from_slice(line.as_bytes());
                out.push(b'\n');
            }
            DirTask::CompareFiles { .. } => {
                if let Some((rc, lo, le)) = slots[idx].take() {
                    st = st.max(rc);
                    if !lo.is_empty() {
                        out.extend_from_slice(&lo);
                    }
                    if !le.is_empty() {
                        io.err(&String::from_utf8_lossy(&le));
                    }
                }
            }
        }
    }
    st
}

#[inline(never)]
fn write_u_header(out: &mut Vec<u8>, pfx: &[u8], label: Option<&str>, p: &str, missing: bool, cwd: &Path) {
    out.extend_from_slice(pfx);
    if let Some(lbl) = label {
        out.extend_from_slice(lbl.as_bytes());
        out.push(b'\n');
        return;
    }
    if missing {
        let _ = writeln!(out, "{}\t1970-01-01 00:00:00.000000000 +0000", p);
        return;
    }
    let t = if is_dev_stdin(p) {
        std::time::SystemTime::now()
    } else {
        std::fs::metadata(crate::path::resolve(cwd, p)).and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now())
    };
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (y, mo, da) = crate::applets::sys_ops::civil_from_days(secs.div_euclid(86400));
    let r = secs.rem_euclid(86400);
    let _ = writeln!(out, "{}\t{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:09} +0000", p, y, mo, da, r / 3600, r % 3600 / 60, r % 60, d.subsec_nanos());
}

#[inline(never)]
fn open_brief_side(p: &str, new_file: bool, io: &Io, cwd: &Path) -> Result<Option<std::fs::File>, (bool, String)> {
    if is_dev_stdin(p) {
        return match io.fds[0].as_deref() {
            Some(f) => f.try_clone().map(Some).map_err(|e| (false, crate::shell::io_err_text(&e))),
            None => Ok(None),
        };
    }
    match std::fs::File::open(crate::path::resolve(cwd, p)) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && new_file => Ok(None),
        Err(e) => Err((e.kind() == std::io::ErrorKind::NotFound, crate::shell::io_err_text(&e))),
    }
}

#[inline(never)]
fn brief_files_fast(a: &str, b: &str, o: &Opts, io: &Io, cwd: &Path, out: &mut Vec<u8>) -> Option<i32> {
    let (mut fa, a_miss) = match open_brief_side(a, o.new_file, io, cwd) {
        Ok(f) => { let miss = f.is_none() && !is_dev_stdin(a); (f, miss) }
        Err((_, e)) => {
            io.errf(format_args!("diff: {}: {}\n", a, e));
            return Some(2);
        }
    };
    let (mut fb, _b_miss) = match open_brief_side(b, o.new_file && !a_miss, io, cwd) {
        Ok(f) => { let miss = f.is_none() && !is_dev_stdin(b); (f, miss) }
        Err((_, e)) => {
            if a_miss {
                io.errf(format_args!("diff: {}: No such file or directory\n", a));
            }
            io.errf(format_args!("diff: {}: {}\n", b, e));
            return Some(2);
        }
    };
    let read_chunk = |opt: &mut Option<std::fs::File>, buf: &mut [u8]| -> Result<usize, std::io::Error> {
        let Some(f) = opt.as_mut() else { return Ok(0); };
        let mut got = 0;
        while got < buf.len() {
            match f.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(got)
    };
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let na = match read_chunk(&mut fa, &mut ba) {
            Ok(n) => n,
            Err(e) => {
                io.errf(format_args!("diff: {}: {}\n", a, crate::shell::io_err_text(&e)));
                return Some(2);
            }
        };
        let nb = match read_chunk(&mut fb, &mut bb) {
            Ok(n) => n,
            Err(e) => {
                io.errf(format_args!("diff: {}: {}\n", b, crate::shell::io_err_text(&e)));
                return Some(2);
            }
        };
        if na != nb || ba[..na] != bb[..nb] {
            let _ = writeln!(out, "Files {} and {} differ", a, b);
            return Some(1);
        }
        if na == 0 {
            return Some(0);
        }
    }
}

/// Streaming constant-memory `diff -q` when line-normalization flags (`-i`/`-b`/`-w`/`-B`/`--strip-trailing-cr`) are active.
#[inline(never)]
fn brief_norm_stream(a: &str, b: &str, o: &Opts, io: &Io, cwd: &Path, out: &mut Vec<u8>) -> Option<i32> {
    use std::io::BufRead;
    let (fa, a_miss) = match open_brief_side(a, o.new_file, io, cwd) {
        Ok(f) => { let miss = f.is_none() && !is_dev_stdin(a); (f, miss) }
        Err((_, e)) => {
            io.errf(format_args!("diff: {}: {}\n", a, e));
            return Some(2);
        }
    };
    let (fb, _b_miss) = match open_brief_side(b, o.new_file && !a_miss, io, cwd) {
        Ok(f) => { let miss = f.is_none() && !is_dev_stdin(b); (f, miss) }
        Err((_, e)) => {
            if a_miss {
                io.errf(format_args!("diff: {}: No such file or directory\n", a));
            }
            io.errf(format_args!("diff: {}: {}\n", b, e));
            return Some(2);
        }
    };
    let mut ra = fa.map(|f| std::io::BufReader::with_capacity(64 * 1024, f));
    let mut rb = fb.map(|f| std::io::BufReader::with_capacity(64 * 1024, f));
    if !o.text {
        let bin_a = ra.as_mut().and_then(|r| r.fill_buf().ok()).is_some_and(|s| memchr::memchr(0, &s[..s.len().min(8192)]).is_some());
        let bin_b = rb.as_mut().and_then(|r| r.fill_buf().ok()).is_some_and(|s| memchr::memchr(0, &s[..s.len().min(8192)]).is_some());
        if bin_a || bin_b {
            // Binary inputs ignore text normalization flags and compare raw bytes.
            let mut ba = vec![0u8; 64 * 1024];
            let mut bb = vec![0u8; 64 * 1024];
            let read_r = |opt: &mut Option<std::io::BufReader<std::fs::File>>, buf: &mut [u8]| -> Result<usize, std::io::Error> {
                let Some(r) = opt.as_mut() else { return Ok(0); };
                let mut got = 0;
                while got < buf.len() {
                    match r.read(&mut buf[got..]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(got)
            };
            loop {
                let na = match read_r(&mut ra, &mut ba) { Ok(n) => n, Err(e) => { io.errf(format_args!("diff: {}: {}\n", a, crate::shell::io_err_text(&e))); return Some(2); } };
                let nb = match read_r(&mut rb, &mut bb) { Ok(n) => n, Err(e) => { io.errf(format_args!("diff: {}: {}\n", b, crate::shell::io_err_text(&e))); return Some(2); } };
                if na != nb || ba[..na] != bb[..nb] {
                    let _ = writeln!(out, "Files {} and {} differ", a, b);
                    return Some(1);
                }
                if na == 0 { return Some(0); }
            }
        }
    }
    let ws_blank = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space;
    let transform = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space || o.ignore_tab_expansion || o.ignore_case;
    let next_line = |opt: &mut Option<std::io::BufReader<std::fs::File>>, raw: &mut Vec<u8>, norm: &mut Vec<u8>| -> Result<Option<bool>, std::io::Error> {
        let Some(r) = opt.as_mut() else { return Ok(None); };
        loop {
            raw.clear();
            let n = r.read_until(b'\n', raw)?;
            if n == 0 {
                return Ok(None);
            }
            let no_nl = if raw.last() == Some(&b'\n') {
                raw.pop();
                false
            } else {
                true
            };
            if o.strip_trailing_cr && raw.last() == Some(&b'\r') {
                raw.pop();
            }
            if o.ignore_blank && is_blank_line(raw, ws_blank) {
                continue;
            }
            if transform {
                normalize_into(raw, o, norm);
            }
            return Ok(Some(no_nl));
        }
    };
    let (mut raw_a, mut raw_b) = (Vec::with_capacity(256), Vec::with_capacity(256));
    let (mut norm_a, mut norm_b) = (Vec::with_capacity(256), Vec::with_capacity(256));
    loop {
        let la = match next_line(&mut ra, &mut raw_a, &mut norm_a) {
            Ok(v) => v,
            Err(e) => { io.errf(format_args!("diff: {}: {}\n", a, crate::shell::io_err_text(&e))); return Some(2); }
        };
        let lb = match next_line(&mut rb, &mut raw_b, &mut norm_b) {
            Ok(v) => v,
            Err(e) => { io.errf(format_args!("diff: {}: {}\n", b, crate::shell::io_err_text(&e))); return Some(2); }
        };
        match (la, lb) {
            (None, None) => return Some(0),
            (Some(na_nl), Some(nb_nl)) => {
                let sa = if transform { norm_a.as_slice() } else { raw_a.as_slice() };
                let sb = if transform { norm_b.as_slice() } else { raw_b.as_slice() };
                if na_nl != nb_nl || sa != sb {
                    let _ = writeln!(out, "Files {} and {} differ", a, b);
                    return Some(1);
                }
            }
            _ => {
                let _ = writeln!(out, "Files {} and {} differ", a, b);
                return Some(1);
            }
        }
    }
}

fn read_input(p: &str, io: &Io, cwd: &Path) -> Result<Vec<u8>, (bool, String)> {
    if is_dev_stdin(p) {
        let mut v = vec![];
        if let Some(f) = io.fds[0].as_deref() {
            let mut f = f;
            let _ = f.read_to_end(&mut v);
        }
        return Ok(v);
    }
    std::fs::read(crate::path::resolve(cwd, p))
        .map_err(|e| (e.kind() == std::io::ErrorKind::NotFound, crate::shell::io_err_text(&e)))
}

/// Raw byte lines without their "\n"; the last element records whether the file ended without newline.
struct Line<'a> {
    text: &'a [u8],
    no_nl: bool,
}

fn split_lines<'a>(b: &'a [u8], strip_cr: bool) -> Vec<Line<'a>> {
    let mut v: Vec<Line<'a>> = vec![];
    if b.is_empty() {
        return v;
    }
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', b) {
        let mut s = &b[start..nl];
        if strip_cr {
            s = s.strip_suffix(b"\r").unwrap_or(s);
        }
        v.push(Line { text: s, no_nl: false });
        start = nl + 1;
    }
    if start < b.len() {
        let mut s = &b[start..];
        if strip_cr {
            s = s.strip_suffix(b"\r").unwrap_or(s);
        }
        v.push(Line { text: s, no_nl: true });
    }
    v
}

#[inline]
fn is_blank_line(s: &[u8], ws_blank: bool) -> bool {
    s.is_empty() || (ws_blank && s.iter().all(|c| matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)))
}

#[inline(never)]
fn compute_ignored_hunks(script: &[Edit], a: &[Line<'_>], b: &[Line<'_>], o: &Opts) -> Vec<bool> {
    let mut ign = vec![false; script.len()];
    if !o.ignore_blank && o.ignore_re.is_empty() {
        return ign;
    }
    let ws_blank = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space;
    let line_ignorable = |text: &[u8]| -> bool {
        (o.ignore_blank && is_blank_line(text, ws_blank))
            || o.ignore_re.iter().any(|re| re.is_match(text))
    };
    let mut i = 0;
    while i < script.len() {
        if matches!(script[i], Edit::Eq(..)) {
            i += 1;
            continue;
        }
        let start = i;
        let mut all_ign = true;
        while i < script.len() && !matches!(script[i], Edit::Eq(..)) {
            match script[i] {
                Edit::Del(x) => {
                    if !line_ignorable(a[x].text) {
                        all_ign = false;
                    }
                }
                Edit::Ins(y) => {
                    if !line_ignorable(b[y].text) {
                        all_ign = false;
                    }
                }
                Edit::Eq(..) => {}
            }
            i += 1;
        }
        if all_ign {
            for slot in &mut ign[start..i] {
                *slot = true;
            }
        }
    }
    ign
}

#[inline]
fn hash_key(bytes: &[u8], no_nl: bool) -> u64 {
    let mut h: u64 = if no_nl { 0x9e3779b97f4a7c15 } else { 0xcbf29ce484222325 };
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^ (h >> 33)
}

#[inline]
fn is_diff_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

#[inline]
fn eq_ignore_all_ws(a: &[u8], b: &[u8]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    loop {
        while i < a.len() && is_diff_ws(a[i]) { i += 1; }
        while j < b.len() && is_diff_ws(b[j]) { j += 1; }
        if i == a.len() || j == b.len() {
            return i == a.len() && j == b.len();
        }
        if a[i] != b[j] {
            return false;
        }
        i += 1;
        j += 1;
    }
}

#[inline]
fn eq_ignore_ws_amount(a: &[u8], b: &[u8]) -> bool {
    let (mut aend, mut bend) = (a.len(), b.len());
    while aend > 0 && is_diff_ws(a[aend - 1]) { aend -= 1; }
    while bend > 0 && is_diff_ws(b[bend - 1]) { bend -= 1; }
    let (mut i, mut j) = (0usize, 0usize);
    while i < aend && j < bend {
        let aw = is_diff_ws(a[i]);
        let bw = is_diff_ws(b[j]);
        if aw != bw {
            return false;
        }
        if aw {
            while i < aend && is_diff_ws(a[i]) { i += 1; }
            while j < bend && is_diff_ws(b[j]) { j += 1; }
        } else {
            if a[i] != b[j] {
                return false;
            }
            i += 1;
            j += 1;
        }
    }
    i == aend && j == bend
}

fn normalize_into(text: &[u8], o: &Opts, dst: &mut Vec<u8>) {
    dst.clear();
    if o.ignore_all_ws {
        dst.reserve(text.len());
        let mut i = 0usize;
        while i < text.len() {
            while i < text.len() && is_diff_ws(text[i]) { i += 1; }
            let start = i;
            while i < text.len() && !is_diff_ws(text[i]) { i += 1; }
            if i > start {
                dst.extend_from_slice(&text[start..i]);
            }
        }
    } else if o.ignore_ws_amount {
        let mut end = text.len();
        while end > 0 && is_diff_ws(text[end - 1]) {
            end -= 1;
        }
        dst.reserve(end);
        let mut i = 0usize;
        while i < end {
            if is_diff_ws(text[i]) {
                dst.push(b' ');
                while i < end && is_diff_ws(text[i]) { i += 1; }
            } else {
                let start = i;
                while i < end && !is_diff_ws(text[i]) { i += 1; }
                dst.extend_from_slice(&text[start..i]);
            }
        }
    } else if o.ignore_tab_expansion || o.ignore_trailing_space {
        let mut end = text.len();
        if o.ignore_trailing_space {
            while end > 0 && is_diff_ws(text[end - 1]) {
                end -= 1;
            }
        }
        if o.ignore_tab_expansion {
            let mut col = 0usize;
            for &b in &text[..end] {
                if b == b'\t' {
                    let sp = 8 - (col % 8);
                    for _ in 0..sp {
                        dst.push(b' ');
                    }
                    col += sp;
                } else {
                    dst.push(b);
                    col += 1;
                }
            }
        } else {
            dst.extend_from_slice(&text[..end]);
        }
    } else {
        dst.extend_from_slice(text);
    }
    if o.ignore_case {
        if dst.is_ascii() {
            dst.make_ascii_lowercase();
        } else if let Ok(utf8) = std::str::from_utf8(dst) {
            let low = utf8.to_lowercase();
            dst.clear();
            dst.extend_from_slice(low.as_bytes());
        } else {
            dst.make_ascii_lowercase();
        }
    }
}

/// Intern normalized line keys from both files into dense `u32` IDs without per-line heap allocs.
#[inline(never)]
fn intern_lines(la: &[Line<'_>], lb: &[Line<'_>], o: &Opts) -> (Vec<u32>, Vec<u32>, usize) {
    let transform = o.ignore_all_ws || o.ignore_ws_amount || o.ignore_trailing_space || o.ignore_tab_expansion || o.ignore_case;
    let pure_icase = o.ignore_case && !o.ignore_all_ws && !o.ignore_ws_amount && !o.ignore_trailing_space && !o.ignore_tab_expansion;
    let pure_all_ws = o.ignore_all_ws && !o.ignore_case;
    let pure_ws_amt = o.ignore_ws_amount && !o.ignore_all_ws && !o.ignore_case;
    let cap = (la.len().max(lb.len()).saturating_mul(2)).max(16).next_power_of_two();
    let mut mask = cap - 1;
    let mut buckets = vec![u32::MAX; cap];
    // (hash, start, len, no_nl, side) -- when !transform, side=0 => la[start], side=1 => lb[start];
    // when transform, bytes live in `pool[start..start+len]` (side=2 => first seen in A, side=3 => only in B).
    let mut entries: Vec<(u64, usize, usize, bool, u8)> = Vec::with_capacity(la.len().min(1 << 20));
    let mut entry_first_a: Vec<u32> = if transform { Vec::with_capacity(la.len().min(1 << 20)) } else { Vec::new() };
    let pool_est = if transform && !la.is_empty() {
        let sample: usize = la.iter().take(64).map(|l| l.text.len()).sum();
        let avg = (sample / la.len().min(64)).max(8);
        la.len().saturating_mul(avg).min(32 << 20)
    } else {
        0
    };
    let mut pool: Vec<u8> = Vec::with_capacity(pool_est);
    let mut scratch: Vec<u8> = Vec::new();
    let mut ids_a = Vec::with_capacity(la.len());
    let mut ids_b = Vec::with_capacity(lb.len());
    let rehash = |buckets: &mut Vec<u32>, mask: &mut usize, entries: &[(u64, usize, usize, bool, u8)]| {
        let new_cap = buckets.len() * 2;
        *mask = new_cap - 1;
        *buckets = vec![u32::MAX; new_cap];
        for (id, &(eh, _, _, _, _)) in entries.iter().enumerate() {
            let mut s = (eh as usize) & *mask;
            while buckets[s] != u32::MAX {
                s = (s + 1) & *mask;
            }
            buckets[s] = id as u32;
        }
    };

    // Intern side A first; when interning side B, check the aligned line in A (tracking any
    // insertion/deletion offset) to skip hashing and L3 hash probes on identical lines (returns
    // the exact same interned ID).
    for (idx, l) in la.iter().enumerate() {
        let bytes: &[u8] = if transform {
            normalize_into(l.text, o, &mut scratch);
            &scratch
        } else {
            l.text
        };
        let h = hash_key(bytes, l.no_nl);
        let mut slot = (h as usize) & mask;
        loop {
            let cur = buckets[slot];
            if cur == u32::MAX {
                let id = entries.len() as u32;
                if transform {
                    let start = pool.len();
                    pool.extend_from_slice(bytes);
                    entries.push((h, start, bytes.len(), l.no_nl, 2));
                    entry_first_a.push(idx as u32);
                } else {
                    entries.push((h, idx, 0, l.no_nl, 0));
                }
                buckets[slot] = id;
                ids_a.push(id);
                if entries.len() * 3 >= buckets.len() * 2 {
                    rehash(&mut buckets, &mut mask, &entries);
                }
                break;
            }
            let (eh, es, el, eno, eside) = entries[cur as usize];
            if eh == h && eno == l.no_nl {
                let existing: &[u8] = if eside == 0 { la[es].text } else { &pool[es..es + el] };
                if existing == bytes {
                    ids_a.push(cur);
                    break;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
    let mut shift: isize = 0;
    for (idx, l) in lb.iter().enumerate() {
        let ai = idx as isize + shift;
        let aligned_a = if ai >= 0 && (ai as usize) < la.len() { Some(ai as usize) } else { None };
        if let Some(aidx) = aligned_a {
            let al = &la[aidx];
            if al.no_nl == l.no_nl {
                if al.text == l.text {
                    ids_b.push(ids_a[aidx]);
                    continue;
                }
                if pure_icase && al.text.len() == l.text.len() && al.text.is_ascii() && l.text.is_ascii() && al.text.eq_ignore_ascii_case(l.text) {
                    ids_b.push(ids_a[aidx]);
                    continue;
                }
                if pure_all_ws && eq_ignore_all_ws(al.text, l.text) {
                    ids_b.push(ids_a[aidx]);
                    continue;
                }
                if pure_ws_amt && eq_ignore_ws_amount(al.text, l.text) {
                    ids_b.push(ids_a[aidx]);
                    continue;
                }
            }
        }
        let bytes: &[u8] = if transform {
            normalize_into(l.text, o, &mut scratch);
            if let Some(aidx) = aligned_a {
                let aid = ids_a[aidx];
                let (_, es, el, eno, _) = entries[aid as usize];
                if eno == l.no_nl && &pool[es..es + el] == scratch.as_slice() {
                    ids_b.push(aid);
                    continue;
                }
            }
            &scratch
        } else {
            l.text
        };
        let h = hash_key(bytes, l.no_nl);
        let mut slot = (h as usize) & mask;
        loop {
            let cur = buckets[slot];
            if cur == u32::MAX {
                let id = entries.len() as u32;
                if transform {
                    let start = pool.len();
                    pool.extend_from_slice(bytes);
                    entries.push((h, start, bytes.len(), l.no_nl, 3));
                    entry_first_a.push(u32::MAX);
                } else {
                    entries.push((h, idx, 0, l.no_nl, 1));
                }
                buckets[slot] = id;
                ids_b.push(id);
                if entries.len() * 3 >= buckets.len() * 2 {
                    rehash(&mut buckets, &mut mask, &entries);
                }
                break;
            }
            let (eh, es, el, eno, eside) = entries[cur as usize];
            if eh == h && eno == l.no_nl {
                let existing: &[u8] = match eside {
                    0 => la[es].text,
                    1 => lb[es].text,
                    _ => &pool[es..es + el],
                };
                if existing == bytes {
                    ids_b.push(cur);
                    if !transform && eside == 0 {
                        shift = es as isize - idx as isize;
                    } else if transform && eside == 2 {
                        let fa = entry_first_a[cur as usize];
                        if fa != u32::MAX {
                            shift = fa as isize - idx as isize;
                        }
                    }
                    break;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
    (ids_a, ids_b, entries.len())
}

#[derive(Clone, Copy, Debug)]
enum Edit {
    Eq(usize, usize),
    Del(usize),
    Ins(usize),
}

/// Eugene Myers (1986 §4b) linear-space bidirectional divide-and-conquer middle-snake search.
/// Requires `a.len() > 0 && b.len() > 0 && a[0] != b[0] && a[n-1] != b[m-1]`.
/// Returns `(left_a, left_b, snake_a0, snake_b0, snake_len, right_a, right_b)`.
#[inline(never)]
fn find_middle_snake(
    a: &[u32],
    b: &[u32],
    vf: &mut [isize],
    vb: &mut [isize],
) -> (usize, usize, usize, usize, usize, usize, usize) {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let delta = n - m;
    let odd = (delta & 1) != 0;
    let max_d = (n + m + 1) / 2;
    // GNU diffutils too_expensive heuristic: stays exact optimal Myers for all edits with
    // d < max(256, sqrt(n+m)), and bounds worst-case pathological inputs (reversals/repeats)
    // to O((N+M) * sqrt(N+M)) instead of quadratic O((N+M)^2).
    let too_expensive = (((n + m) as f64).sqrt() as isize).max(256);
    let off = max_d + 1;
    vf[off as usize] = 0;
    vb[off as usize] = 0;

    for d in 1..=max_d {
        // Forward step d (scan k descending to match GNU diff preference: deletions before insertions)
        let mut k = d;
        while k >= -d {
            let can_down = k < d && vf[(off + k + 1) as usize] >= 0 && (vf[(off + k + 1) as usize] - k) <= m;
            let can_right = k > -d && vf[(off + k - 1) as usize] >= 0 && vf[(off + k - 1) as usize] < n;
            if !can_down && !can_right {
                vf[(off + k) as usize] = -1;
                k -= 2;
                continue;
            }
            let (prev_x, mut x) = if !can_right || (can_down && vf[(off + k - 1) as usize] < vf[(off + k + 1) as usize]) {
                let px = vf[(off + k + 1) as usize];
                (px, px)
            } else {
                let px = vf[(off + k - 1) as usize];
                (px, px + 1)
            };
            let prev_y = if x == prev_x { prev_x - (k + 1) } else { prev_x - (k - 1) };
            let start_x = x;
            let start_y = x - k;
            let mut y = start_y;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            vf[(off + k) as usize] = x;
            if odd {
                let kb = delta - k;
                if kb >= -(d - 1) && kb <= (d - 1) {
                    let bx = vb[(off + kb) as usize];
                    if bx >= 0 && x + bx >= n {
                        return (
                            prev_x as usize,
                            prev_y as usize,
                            start_x as usize,
                            start_y as usize,
                            (x - start_x) as usize,
                            x as usize,
                            y as usize,
                        );
                    }
                }
            }
            k -= 2;
        }

        // Backward step d
        let mut kb = -d;
        while kb <= d {
            let can_up = kb < d && vb[(off + kb + 1) as usize] >= 0 && (vb[(off + kb + 1) as usize] - kb) <= m;
            let can_left = kb > -d && vb[(off + kb - 1) as usize] >= 0 && vb[(off + kb - 1) as usize] < n;
            if !can_up && !can_left {
                vb[(off + kb) as usize] = -1;
                kb += 2;
                continue;
            }
            let (prev_bx, mut bx) = if !can_left || (can_up && vb[(off + kb - 1) as usize] < vb[(off + kb + 1) as usize]) {
                let px = vb[(off + kb + 1) as usize];
                (px, px)
            } else {
                let px = vb[(off + kb - 1) as usize];
                (px, px + 1)
            };
            let prev_by = if bx == prev_bx { prev_bx - (kb + 1) } else { prev_bx - (kb - 1) };
            let start_bx = bx;
            let start_by = bx - kb;
            let mut by = start_by;
            while bx < n && by < m && a[(n - 1 - bx) as usize] == b[(m - 1 - by) as usize] {
                bx += 1;
                by += 1;
            }
            vb[(off + kb) as usize] = bx;
            if !odd {
                let kf = delta - kb;
                if kf >= -d && kf <= d {
                    let fx = vf[(off + kf) as usize];
                    if fx >= 0 && fx + bx >= n {
                        let sx = (n - bx) as usize;
                        let sy = (m - by) as usize;
                        let slen = (bx - start_bx) as usize;
                        let after_x = (n - prev_bx) as usize;
                        let after_y = (m - prev_by) as usize;
                        return (sx, sy, sx, sy, slen, after_x, after_y);
                    }
                }
            }
            kb += 2;
        }

        if d >= too_expensive && d < max_d {
            // Heuristic cutoff: split at the furthest-progress frontier point (maximizing x + y).
            let mut best_f_sum = -1isize;
            let mut best_fx = 0isize;
            let mut best_fy = 0isize;
            let mut k = d;
            while k >= -d {
                let x = vf[(off + k) as usize];
                if x >= 0 && x <= n {
                    let y = x - k;
                    if y >= 0 && y <= m && x + y > 0 && x + y < n + m && x + y > best_f_sum {
                        best_f_sum = x + y;
                        best_fx = x;
                        best_fy = y;
                    }
                }
                k -= 2;
            }
            let mut best_b_sum = -1isize;
            let mut best_bx = 0isize;
            let mut best_by = 0isize;
            let mut kb2 = d;
            while kb2 >= -d {
                let bx = vb[(off + kb2) as usize];
                if bx >= 0 && bx <= n {
                    let by = bx - kb2;
                    if by >= 0 && by <= m && bx + by > 0 && bx + by < n + m && bx + by > best_b_sum {
                        best_b_sum = bx + by;
                        best_bx = bx;
                        best_by = by;
                    }
                }
                kb2 -= 2;
            }
            if best_f_sum >= best_b_sum && best_f_sum > 0 {
                let (sx, sy) = (best_fx as usize, best_fy as usize);
                return (sx, sy, sx, sy, 0, sx, sy);
            }
            if best_b_sum > 0 {
                let (sx, sy) = ((n - best_bx) as usize, (m - best_by) as usize);
                return (sx, sy, sx, sy, 0, sx, sy);
            }
        }
    }
    (0, 0, 0, 0, 0, a.len(), b.len())
}

#[inline(never)]
fn lcs_rec(
    mut a: &[u32],
    mut b: &[u32],
    mut a_off: usize,
    mut b_off: usize,
    vf: &mut [isize],
    vb: &mut [isize],
    matches: &mut Vec<(usize, usize)>,
) {
    // Iterative tail loop on the right subproblem keeps recursion depth bounded even on huge cuts.
    let mut deferred_sufs: Vec<(usize, usize, usize)> = Vec::new();
    loop {
        let mut pre = 0usize;
        let lim = a.len().min(b.len());
        while pre < lim && a[pre] == b[pre] {
            matches.push((a_off + pre, b_off + pre));
            pre += 1;
        }
        a = &a[pre..];
        b = &b[pre..];
        a_off += pre;
        b_off += pre;
        if a.is_empty() || b.is_empty() {
            break;
        }
        let mut suf = 0usize;
        let lim2 = a.len().min(b.len());
        while suf < lim2 && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
            suf += 1;
        }
        let an = a.len() - suf;
        let bn = b.len() - suf;
        if suf > 0 {
            deferred_sufs.push((a_off + an, b_off + bn, suf));
        }
        if an == 0 || bn == 0 {
            break;
        }
        let a_mid = &a[..an];
        let b_mid = &b[..bn];
        let (la, lb, sx, sy, slen, ra, rb) = find_middle_snake(a_mid, b_mid, vf, vb);
        if la > 0 && lb > 0 {
            lcs_rec(&a_mid[..la], &b_mid[..lb], a_off, b_off, vf, vb, matches);
        }
        for t in 0..slen {
            matches.push((a_off + sx + t, b_off + sy + t));
        }
        if ra < an && rb < bn {
            a = &a_mid[ra..];
            b = &b_mid[rb..];
            a_off += ra;
            b_off += rb;
            continue;
        }
        break;
    }
    for (sa, sb, suf) in deferred_sufs.into_iter().rev() {
        for t in 0..suf {
            matches.push((sa + t, sb + t));
        }
    }
}

/// Exact linear-space diff using prefix/suffix trim, missing-line elimination, and Myers §4b.
#[inline(never)]
fn myers_linear(a: &[u32], b: &[u32], unique_cnt: usize) -> Vec<Edit> {
    let mut pre = 0usize;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let a2 = &a[pre..a.len() - suf];
    let b2 = &b[pre..b.len() - suf];

    // Exact missing-line filter: lines whose ID never occurs on the opposite side cannot match.
    let mut flags = vec![0u8; unique_cnt];
    for &id in a2 {
        flags[id as usize] |= 1;
    }
    for &id in b2 {
        flags[id as usize] |= 2;
    }
    let mut fa_ids: Vec<u32> = Vec::new();
    let mut fa_pos: Vec<usize> = Vec::new();
    for (i, &id) in a2.iter().enumerate() {
        if flags[id as usize] == 3 {
            fa_ids.push(id);
            fa_pos.push(pre + i);
        }
    }
    let mut fb_ids: Vec<u32> = Vec::new();
    let mut fb_pos: Vec<usize> = Vec::new();
    for (j, &id) in b2.iter().enumerate() {
        if flags[id as usize] == 3 {
            fb_ids.push(id);
            fb_pos.push(pre + j);
        }
    }
    drop(flags);

    let mut matches: Vec<(usize, usize)> = Vec::new();
    if !fa_ids.is_empty() && !fb_ids.is_empty() {
        // Trim common prefix/suffix of filtered sequences before sizing vf/vb so
        // mostly-in-place edits skip allocating megabytes of frontier buffers.
        let mut fpre = 0usize;
        let flim = fa_ids.len().min(fb_ids.len());
        while fpre < flim && fa_ids[fpre] == fb_ids[fpre] {
            matches.push((fpre, fpre));
            fpre += 1;
        }
        let mut fsuf = 0usize;
        let flim2 = (fa_ids.len() - fpre).min(fb_ids.len() - fpre);
        while fsuf < flim2 && fa_ids[fa_ids.len() - 1 - fsuf] == fb_ids[fb_ids.len() - 1 - fsuf] {
            fsuf += 1;
        }
        let fa_mid = &fa_ids[fpre..fa_ids.len() - fsuf];
        let fb_mid = &fb_ids[fpre..fb_ids.len() - fsuf];
        if !fa_mid.is_empty() && !fb_mid.is_empty() {
            let max_d = (fa_mid.len() + fb_mid.len() + 1) / 2;
            let vlen = 2 * max_d + 3;
            let mut vf = vec![0isize; vlen];
            let mut vb = vec![0isize; vlen];
            lcs_rec(fa_mid, fb_mid, fpre, fpre, &mut vf, &mut vb, &mut matches);
        }
        let a_s0 = fa_ids.len() - fsuf;
        let b_s0 = fb_ids.len() - fsuf;
        for t in 0..fsuf {
            matches.push((a_s0 + t, b_s0 + t));
        }
    }

    // GNU diffutils shift_boundaries post-pass: coalesce adjacent runs and align boundaries cleanly.
    let mut changed_a = vec![true; a.len()];
    let mut changed_b = vec![true; b.len()];
    for i in 0..pre {
        changed_a[i] = false;
        changed_b[i] = false;
    }
    for &(fi, fj) in &matches {
        changed_a[fa_pos[fi]] = false;
        changed_b[fb_pos[fj]] = false;
    }
    let a_end = a.len() - suf;
    let b_end = b.len() - suf;
    for i in 0..suf {
        changed_a[a_end + i] = false;
        changed_b[b_end + i] = false;
    }
    shift_boundaries(&mut changed_a, a, &changed_b);
    shift_boundaries(&mut changed_b, b, &changed_a);

    // Reconstruct canonical edit script (within each hunk, all Dels precede all Inss).
    let mut all = Vec::with_capacity(a.len() + b.len() - matches.len() - pre - suf);
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.len() || ib < b.len() {
        while ia < a.len() && changed_a[ia] {
            all.push(Edit::Del(ia));
            ia += 1;
        }
        while ib < b.len() && changed_b[ib] {
            all.push(Edit::Ins(ib));
            ib += 1;
        }
        if ia < a.len() && ib < b.len() {
            all.push(Edit::Eq(ia, ib));
            ia += 1;
            ib += 1;
        }
    }
    all
}

/// GNU diffutils `shift_boundaries`: shift changed runs across identical boundary lines to
/// merge adjacent hunks and prefer alignments paired with opposite-side changes (or furthest down).
fn shift_boundaries(changed: &mut [bool], seq: &[u32], other: &[bool]) {
    let n = changed.len();
    let m = other.len();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n {
        while i < n && !changed[i] {
            while j < m && other[j] {
                j += 1;
            }
            i += 1;
            j += 1;
        }
        if i == n {
            break;
        }
        let mut start = i;
        while j < m && other[j] {
            j += 1;
        }
        loop {
            while i < n && changed[i] {
                i += 1;
            }
            let run_len = i - start;
            // Shift run upward as far as possible to catch merges with preceding runs.
            while start > 0 && seq[start - 1] == seq[i - 1] {
                start -= 1;
                i -= 1;
                changed[start] = true;
                changed[i] = false;
                while start > 0 && changed[start - 1] {
                    start -= 1;
                }
                while j > 0 && other[j - 1] {
                    j -= 1;
                }
                j -= 1;
            }
            let mut best_i = i;
            let mut best_j = j;
            let mut best_paired = j > 0 && other[j - 1];
            // Shift run downward as far as possible, recording the last position paired with `other`.
            while i < n && seq[start] == seq[i] {
                changed[start] = false;
                changed[i] = true;
                start += 1;
                i += 1;
                while i < n && changed[i] {
                    i += 1;
                }
                j += 1;
                while j < m && other[j] {
                    j += 1;
                }
                if j > 0 && other[j - 1] {
                    best_i = i;
                    best_j = j;
                    best_paired = true;
                }
            }
            if i - start > run_len {
                // Coalesced with a following run; repeat from the enlarged run.
                continue;
            }
            // If not at EOF and not paired with an opposite-side change, rewind to last paired spot.
            if i < n && !(j > 0 && other[j - 1]) && best_paired {
                while i > best_i {
                    start -= 1;
                    i -= 1;
                    changed[start] = true;
                    changed[i] = false;
                }
                j = best_j;
            }
            break;
        }
    }
}

fn push_line(out: &mut Vec<u8>, prefix: &[u8], l: &Line<'_>) {
    out.extend_from_slice(prefix);
    out.extend_from_slice(l.text);
    out.push(b'\n');
    if l.no_nl {
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

fn find_c_func<'a>(a: &'a [Line<'a>], before: usize) -> Option<&'a [u8]> {
    let mut k = before;
    while k > 0 {
        k -= 1;
        let t = a[k].text;
        if let Some(&b0) = t.first() {
            if b0.is_ascii_alphabetic() || b0 == b'_' || b0 == b'$' {
                let n = t.len().min(40);
                return Some(&t[..n]);
            }
        }
    }
    None
}

fn find_func_line<'a>(a: &'a [Line<'a>], before: usize, show_c_func: bool, re: Option<&regex::bytes::Regex>) -> Option<&'a [u8]> {
    if let Some(rx) = re {
        let mut k = before;
        while k > 0 {
            k -= 1;
            let t = a[k].text;
            if rx.is_match(t) {
                let n = t.len().min(40);
                return Some(&t[..n]);
            }
        }
        return None;
    }
    if show_c_func {
        return find_c_func(a, before);
    }
    None
}

#[inline(never)]
fn unified(script: &[Edit], ignored: &[bool], a: &[Line<'_>], b: &[Line<'_>], ctx: usize, show_c_func: bool, func_re: Option<&regex::bytes::Regex>, out: &mut Vec<u8>) {
    // indices of non-ignored changed edits
    let changes: Vec<usize> = script
        .iter()
        .enumerate()
        .filter(|(idx, e)| !matches!(e, Edit::Eq(..)) && !ignored[*idx])
        .map(|(i, _)| i)
        .collect();
    let mut i = 0;
    let (mut scan_idx, mut scan_a, mut scan_b) = (0usize, 0usize, 0usize);
    while i < changes.len() {
        let start = changes[i].saturating_sub(ctx);
        while scan_idx < start {
            match script[scan_idx] {
                Edit::Eq(..) => { scan_a += 1; scan_b += 1; }
                Edit::Del(_) => scan_a += 1,
                Edit::Ins(_) => scan_b += 1,
            }
            scan_idx += 1;
        }
        let mut end = changes[i];
        let mut j = i;
        while j + 1 < changes.len() && changes[j + 1] <= end + 2 * ctx + 1 {
            j += 1;
            end = changes[j];
        }
        let end = (end + ctx + 1).min(script.len());
        let hunk = &script[start..end];
        // line numbers
        let (mut a0, mut b0) = (None, None);
        let (mut ac, mut bc) = (0, 0);
        for e in hunk {
            match *e {
                Edit::Eq(x, y) => {
                    a0.get_or_insert(x);
                    b0.get_or_insert(y);
                    ac += 1;
                    bc += 1;
                }
                Edit::Del(x) => {
                    a0.get_or_insert(x);
                    ac += 1;
                }
                Edit::Ins(y) => {
                    b0.get_or_insert(y);
                    bc += 1;
                }
            }
        }
        // a hunk with no lines from one side starts *after* the preceding line
        let a_start = match a0 {
            Some(x) => x + 1,
            None => scan_a,
        };
        let b_start = match b0 {
            Some(y) => y + 1,
            None => scan_b,
        };
        out.extend_from_slice(b"@@ -");
        if ac == 1 { let _ = write!(out, "{}", a_start); } else { let _ = write!(out, "{},{}", a_start, ac); }
        out.extend_from_slice(b" +");
        if bc == 1 { let _ = write!(out, "{}", b_start); } else { let _ = write!(out, "{},{}", b_start, bc); }
        out.extend_from_slice(b" @@");
        if show_c_func || func_re.is_some() {
            let before_idx = a0.unwrap_or(scan_a);
            if let Some(hdr) = find_func_line(a, before_idx, show_c_func, func_re) {
                out.push(b' ');
                out.extend_from_slice(hdr);
            }
        }
        out.push(b'\n');
        for e in hunk {
            match *e {
                Edit::Eq(x, _) => push_line(out, b" ", &a[x]),
                Edit::Del(x) => push_line(out, b"-", &a[x]),
                Edit::Ins(y) => push_line(out, b"+", &b[y]),
            }
        }
        i = j + 1;
    }
}

#[inline(never)]
fn context_diff(script: &[Edit], ignored: &[bool], a: &[Line<'_>], b: &[Line<'_>], ctx: usize, show_c_func: bool, func_re: Option<&regex::bytes::Regex>, out: &mut Vec<u8>) {
    let changes: Vec<usize> = script
        .iter()
        .enumerate()
        .filter(|(idx, e)| !matches!(e, Edit::Eq(..)) && !ignored[*idx])
        .map(|(i, _)| i)
        .collect();
    let mut i = 0;
    let (mut scan_idx, mut scan_a, mut scan_b) = (0usize, 0usize, 0usize);
    while i < changes.len() {
        let start = changes[i].saturating_sub(ctx);
        while scan_idx < start {
            match script[scan_idx] {
                Edit::Eq(..) => { scan_a += 1; scan_b += 1; }
                Edit::Del(_) => scan_a += 1,
                Edit::Ins(_) => scan_b += 1,
            }
            scan_idx += 1;
        }
        let mut end = changes[i];
        let mut j = i;
        while j + 1 < changes.len() && changes[j + 1] <= end + 2 * ctx + 1 {
            j += 1;
            end = changes[j];
        }
        let end = (end + ctx + 1).min(script.len());
        let hunk = &script[start..end];
        let mut a_lines: Vec<(&[u8], usize)> = Vec::new();
        let mut b_lines: Vec<(&[u8], usize)> = Vec::new();
        let (mut has_del, mut has_ins) = (false, false);
        let (mut a0, mut b0) = (None, None);
        let (mut ac, mut bc) = (0usize, 0usize);
        let mut k = 0usize;
        while k < hunk.len() {
            match hunk[k] {
                Edit::Eq(x, y) => {
                    a0.get_or_insert(x);
                    b0.get_or_insert(y);
                    ac += 1;
                    bc += 1;
                    a_lines.push((b"  ", x));
                    b_lines.push((b"  ", y));
                    k += 1;
                }
                _ => {
                    let run_start = k;
                    let (mut r_del, mut r_ins) = (false, false);
                    while k < hunk.len() && !matches!(hunk[k], Edit::Eq(..)) {
                        match hunk[k] {
                            Edit::Del(_) => r_del = true,
                            Edit::Ins(_) => r_ins = true,
                            Edit::Eq(..) => {}
                        }
                        k += 1;
                    }
                    if r_del { has_del = true; }
                    if r_ins { has_ins = true; }
                    let del_pfx: &[u8] = if r_ins { b"! " } else { b"- " };
                    let ins_pfx: &[u8] = if r_del { b"! " } else { b"+ " };
                    for e in &hunk[run_start..k] {
                        match *e {
                            Edit::Del(x) => {
                                a0.get_or_insert(x);
                                ac += 1;
                                a_lines.push((del_pfx, x));
                            }
                            Edit::Ins(y) => {
                                b0.get_or_insert(y);
                                bc += 1;
                                b_lines.push((ins_pfx, y));
                            }
                            Edit::Eq(..) => {}
                        }
                    }
                }
            }
        }
        let a_start = match a0 { Some(x) => x + 1, None => scan_a };
        let b_start = match b0 { Some(y) => y + 1, None => scan_b };
        out.extend_from_slice(b"***************");
        if show_c_func || func_re.is_some() {
            let before_idx = a0.unwrap_or(scan_a);
            if let Some(hdr) = find_func_line(a, before_idx, show_c_func, func_re) {
                out.push(b' ');
                out.extend_from_slice(hdr);
            }
        }
        out.extend_from_slice(b"\n*** ");
        if ac <= 1 {
            let _ = write!(out, "{}", a_start);
        } else {
            let _ = write!(out, "{},{}", a_start, a_start + ac - 1);
        }
        out.extend_from_slice(b" ****\n");
        if has_del {
            for (pfx, x) in &a_lines {
                push_line(out, pfx, &a[*x]);
            }
        }
        out.extend_from_slice(b"--- ");
        if bc <= 1 {
            let _ = write!(out, "{}", b_start);
        } else {
            let _ = write!(out, "{},{}", b_start, b_start + bc - 1);
        }
        out.extend_from_slice(b" ----\n");
        if has_ins {
            for (pfx, y) in &b_lines {
                push_line(out, pfx, &b[*y]);
            }
        }
        i = j + 1;
    }
}

#[inline(never)]
fn normal(script: &[Edit], ignored: &[bool], a: &[Line<'_>], b: &[Line<'_>], out: &mut Vec<u8>) {
    let mut i = 0;
    let (mut na, mut nb) = (0usize, 0usize); // lines consumed so far
    while i < script.len() {
        match script[i] {
            Edit::Eq(..) => {
                na += 1;
                nb += 1;
                i += 1;
            }
            _ => {
                let mut dels = vec![];
                let mut ins = vec![];
                let mut all_ignored = true;
                while i < script.len() && !matches!(script[i], Edit::Eq(..)) {
                    if !ignored[i] {
                        all_ignored = false;
                    }
                    match script[i] {
                        Edit::Del(x) => dels.push(x),
                        Edit::Ins(y) => ins.push(y),
                        _ => {}
                    }
                    i += 1;
                }
                if all_ignored {
                    na += dels.len();
                    nb += ins.len();
                    continue;
                }
                let wr = |out: &mut Vec<u8>, s: usize, c: usize| {
                    if c <= 1 { let _ = write!(out, "{}", s); } else { let _ = write!(out, "{},{}", s, s + c - 1); }
                };
                if !dels.is_empty() && !ins.is_empty() {
                    wr(out, na + 1, dels.len());
                    out.push(b'c');
                    wr(out, nb + 1, ins.len());
                } else if !dels.is_empty() {
                    wr(out, na + 1, dels.len());
                    let _ = write!(out, "d{}", nb);
                } else {
                    let _ = write!(out, "{}a", na);
                    wr(out, nb + 1, ins.len());
                }
                out.push(b'\n');
                for &x in &dels {
                    push_line(out, b"< ", &a[x]);
                }
                if !dels.is_empty() && !ins.is_empty() {
                    out.extend_from_slice(b"---\n");
                }
                for &y in &ins {
                    push_line(out, b"> ", &b[y]);
                }
                na += dels.len();
                nb += ins.len();
            }
        }
    }
}

#[inline(never)]
fn ed_diff(script: &[Edit], ignored: &[bool], a: &[Line<'_>], b: &[Line<'_>], out: &mut Vec<u8>) -> bool {
    // Collect non-ignored hunks with 1-based a-side positions, then emit in reverse order.
    let mut hunks: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    let mut incomplete = false;
    let mut i = 0;
    let mut na = 0usize;
    while i < script.len() {
        match script[i] {
            Edit::Eq(..) => {
                na += 1;
                i += 1;
            }
            _ => {
                let mut del_cnt = 0usize;
                let mut ins = Vec::new();
                let mut all_ignored = true;
                let mut hunk_no_nl = false;
                while i < script.len() && !matches!(script[i], Edit::Eq(..)) {
                    if !ignored[i] {
                        all_ignored = false;
                    }
                    match script[i] {
                        Edit::Del(x) => {
                            if a[x].no_nl { hunk_no_nl = true; }
                            del_cnt += 1;
                        }
                        Edit::Ins(y) => {
                            if b[y].no_nl { hunk_no_nl = true; }
                            ins.push(y);
                        }
                        Edit::Eq(..) => {}
                    }
                    i += 1;
                }
                if !all_ignored {
                    if hunk_no_nl {
                        incomplete = true;
                    }
                    hunks.push((na, del_cnt, ins));
                }
                na += del_cnt;
            }
        }
    }
    let wr_range = |out: &mut Vec<u8>, start: usize, cnt: usize| {
        if cnt <= 1 {
            let _ = write!(out, "{}", start);
        } else {
            let _ = write!(out, "{},{}", start, start + cnt - 1);
        }
    };
    for (na_before, del_cnt, ins) in hunks.into_iter().rev() {
        if ins.is_empty() {
            wr_range(out, na_before + 1, del_cnt);
            out.extend_from_slice(b"d\n");
            continue;
        }
        if del_cnt > 0 {
            wr_range(out, na_before + 1, del_cnt);
            out.extend_from_slice(b"c\n");
        } else {
            let _ = write!(out, "{}a\n", na_before);
        }
        let mut idx = 0usize;
        while idx < ins.len() {
            let line = b[ins[idx]].text;
            if line == b"." {
                out.extend_from_slice(b"..\n.\ns/.//\n");
                if idx + 1 < ins.len() {
                    out.extend_from_slice(b"a\n");
                }
            } else {
                out.extend_from_slice(line);
                out.push(b'\n');
                if idx + 1 == ins.len() {
                    out.extend_from_slice(b".\n");
                }
            }
            idx += 1;
        }
    }
    incomplete
}

#[inline(never)]
fn side_by_side(script: &[Edit], ignored: &[bool], a: &[Line<'_>], b: &[Line<'_>], width: usize, suppress_common: bool, left_column: bool, out: &mut Vec<u8>) {
    // Exact GNU diffutils column layout (tabsize = 8, expand_tabs = false).
    const T: usize = 8;
    const TABS32: [u8; 32] = [b'\t'; 32];
    const SPACES8: [u8; 8] = [b' '; 8];
    let col2 = ((width + T + 3) / 2) / T * T;
    let half = (width.saturating_sub(3) / 2).min(col2.saturating_sub(3));
    let gutter = half + 1;
    if !suppress_common {
        out.reserve(script.len().saturating_mul((width + 2).min(160)).min(16 << 20));
    }
    let tab_from_to = |out: &mut Vec<u8>, from: usize, to: usize| {
        if from >= to {
            return;
        }
        let target_tab = to / T;
        let cur_tab = from / T;
        if target_tab > cur_tab {
            let mut ntabs = target_tab - cur_tab;
            while ntabs > 0 {
                let k = ntabs.min(TABS32.len());
                out.extend_from_slice(&TABS32[..k]);
                ntabs -= k;
            }
            let rem = to & (T - 1);
            if rem > 0 {
                out.extend_from_slice(&SPACES8[..rem]);
            }
        } else {
            out.extend_from_slice(&SPACES8[..to - from]);
        }
    };
    let write_col = |out: &mut Vec<u8>, text: &[u8], limit: usize| -> usize {
        if memchr::memchr(b'\t', text).is_none() {
            let take = text.len().min(limit);
            out.extend_from_slice(&text[..take]);
            return take;
        }
        let mut col = 0usize;
        let mut pos = 0usize;
        while pos < text.len() && col < limit {
            match memchr::memchr(b'\t', &text[pos..]) {
                Some(rel) => {
                    let take = rel.min(limit - col);
                    if take > 0 {
                        out.extend_from_slice(&text[pos..pos + take]);
                        col += take;
                    }
                    if take < rel {
                        break;
                    }
                    pos += rel;
                    let next_col = (col / T + 1) * T;
                    if next_col > limit {
                        break;
                    }
                    out.push(b'\t');
                    col = next_col;
                    pos += 1;
                }
                None => {
                    let take = (text.len() - pos).min(limit - col);
                    out.extend_from_slice(&text[pos..pos + take]);
                    col += take;
                    break;
                }
            }
        }
        col
    };
    let mut i = 0usize;
    while i < script.len() {
        match script[i] {
            Edit::Eq(x, y) => {
                if !suppress_common {
                    let col = write_col(out, a[x].text, half);
                    if left_column {
                        tab_from_to(out, col, gutter);
                        out.push(b'(');
                    } else {
                        tab_from_to(out, col, col2);
                        let _ = write_col(out, b[y].text, half);
                    }
                    out.push(b'\n');
                }
                i += 1;
            }
            _ => {
                let mut dels = Vec::new();
                let mut ins = Vec::new();
                let mut all_ignored = true;
                while i < script.len() && !matches!(script[i], Edit::Eq(..)) {
                    if !ignored[i] {
                        all_ignored = false;
                    }
                    match script[i] {
                        Edit::Del(x) => dels.push(x),
                        Edit::Ins(y) => ins.push(y),
                        Edit::Eq(..) => {}
                    }
                    i += 1;
                }
                let paired = dels.len().min(ins.len());
                for k in 0..paired {
                    let col = write_col(out, a[dels[k]].text, half);
                    if all_ignored {
                        tab_from_to(out, col, col2);
                    } else {
                        tab_from_to(out, col, gutter);
                        out.push(b'|');
                        tab_from_to(out, gutter + 1, col2);
                    }
                    let _ = write_col(out, b[ins[k]].text, half);
                    out.push(b'\n');
                }
                for &x in &dels[paired..] {
                    let col = write_col(out, a[x].text, half);
                    if !all_ignored {
                        tab_from_to(out, col, gutter);
                        out.push(b'<');
                    }
                    out.push(b'\n');
                }
                for &y in &ins[paired..] {
                    if all_ignored {
                        tab_from_to(out, 0, col2);
                    } else {
                        tab_from_to(out, 0, gutter);
                        out.push(b'>');
                        tab_from_to(out, gutter + 1, col2);
                    }
                    let _ = write_col(out, b[y].text, half);
                    out.push(b'\n');
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dp_lcs_len(a: &[u32], b: &[u32]) -> usize {
        let m = b.len();
        let mut prev = vec![0usize; m + 1];
        let mut cur = vec![0usize; m + 1];
        for &x in a {
            for (j, &y) in b.iter().enumerate() {
                cur[j + 1] = if x == y { prev[j] + 1 } else { prev[j + 1].max(cur[j]) };
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        prev[m]
    }

    #[test]
    fn linear_myers_matches_dp_oracle() {
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let fixed: &[(&[u32], &[u32])] = &[
            (&[], &[]),
            (&[1], &[]),
            (&[], &[1]),
            (&[1], &[1]),
            (&[1], &[2]),
            (&[1, 2], &[2, 1]),
            (&[1, 2, 3], &[4, 5]),
            (&[0, 1, 0, 1, 0], &[1, 0, 1, 0, 1, 0, 1]),
            (&[0], &[1, 2, 0, 3, 4, 5, 6, 7]),
            (&[1, 2, 0, 3, 4, 5, 6, 7], &[0]),
        ];
        for &(a, b) in fixed {
            let max_id = a.iter().chain(b.iter()).copied().max().map_or(0, |v| v as usize + 1);
            let script = myers_linear(a, b, max_id);
            let eqs = script.iter().filter(|e| matches!(e, Edit::Eq(..))).count();
            assert_eq!(eqs, dp_lcs_len(a, b), "fixed mismatch a={a:?} b={b:?}");
            let (mut ia, mut ib) = (0, 0);
            for e in script {
                match e {
                    Edit::Eq(x, y) => { assert_eq!((x, y), (ia, ib)); assert_eq!(a[x], b[y]); ia += 1; ib += 1; }
                    Edit::Del(x) => { assert_eq!(x, ia); ia += 1; }
                    Edit::Ins(y) => { assert_eq!(y, ib); ib += 1; }
                }
            }
            assert_eq!((ia, ib), (a.len(), b.len()));
        }
        for case in 0..500 {
            let alpha = match case % 5 { 0 => 2u32, 1 => 3, 2 => 5, 3 => 12, _ => 30 };
            let n = (next() % 45) as usize;
            let m = (next() % 45) as usize;
            let a: Vec<u32> = (0..n).map(|_| (next() as u32) % alpha).collect();
            let b: Vec<u32> = (0..m).map(|_| (next() as u32) % alpha).collect();
            let script = myers_linear(&a, &b, alpha as usize);
            let eqs = script.iter().filter(|e| matches!(e, Edit::Eq(..))).count();
            assert_eq!(eqs, dp_lcs_len(&a, &b), "case={case} a={a:?} b={b:?}");
            let (mut ia, mut ib) = (0, 0);
            for e in script {
                match e {
                    Edit::Eq(x, y) => { assert_eq!((x, y), (ia, ib)); assert_eq!(a[x], b[y]); ia += 1; ib += 1; }
                    Edit::Del(x) => { assert_eq!(x, ia); ia += 1; }
                    Edit::Ins(y) => { assert_eq!(y, ib); ib += 1; }
                }
            }
            assert_eq!((ia, ib), (a.len(), b.len()));
        }
    }
}
