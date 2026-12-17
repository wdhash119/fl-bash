//! Self-written `xargs` subset: -0 -d -n -L -I -r -t (commands run through flash-sh).
use std::io::Read;

fn split_default(s: &str, eof: Option<&str>) -> Result<Vec<String>, char> {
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
                            return Ok(out);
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
            return Ok(out);
        }
        out.push(cur);
    }
    Ok(out)
}

fn parse_delim_val(v: &str) -> char {
    match v {
        "\\n" => '\n',
        "\\t" => '\t',
        "\\0" => '\0',
        "\\r" => '\r',
        "\\\\" => '\\',
        _ => v.chars().next().unwrap_or('\n'),
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let mut i = 0;
    let mut delim: Option<char> = None;
    let mut maxn: Option<usize> = None;
    let mut maxl: Option<usize> = None;
    let mut maxs: Option<usize> = None;
    let mut repl: Option<String> = None;
    let mut eof_str: Option<String> = None;
    let mut arg_file: Option<String> = None;
    let mut noempty = false;
    let mut trace = false;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].clone();
        let val = |i: &mut usize, flag: &str| -> Option<String> {
            if a.len() > flag.len() && !a.starts_with("--") {
                Some(a[flag.len()..].to_string())
            } else {
                *i += 1;
                args.get(*i).cloned()
            }
        };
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
        let req_arg = |c: &str| eprintln!("xargs: option requires an argument -- '{}'", c);
        let bad_num = |c: &str, v: &str| eprintln!("xargs: invalid number '{}' for {} option", v, c);
        if a == "-0" || a == "--null" {
            delim = Some('\0');
        } else if a == "--arg-file" || a.starts_with("--arg-file=") {
            let Some(v) = long_val(&mut i, "--arg-file") else { req_arg("--arg-file"); return 1; };
            arg_file = Some(v);
        } else if a.starts_with("-a") {
            let Some(v) = val(&mut i, "-a") else { req_arg("a"); return 1; };
            arg_file = Some(v);
        } else if a == "--delimiter" || a.starts_with("--delimiter=") {
            let Some(v) = long_val(&mut i, "--delimiter") else { req_arg("--delimiter"); return 1; };
            delim = Some(parse_delim_val(&v));
        } else if a.starts_with("-d") {
            let Some(v) = val(&mut i, "-d") else { req_arg("d"); return 1; };
            delim = Some(parse_delim_val(&v));
        } else if a == "--max-args" || a.starts_with("--max-args=") {
            match long_val(&mut i, "--max-args") {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxn = Some(n),
                    _ => { bad_num("--max-args", &v); return 1; }
                },
                None => { req_arg("--max-args"); return 1; }
            }
        } else if a.starts_with("-n") {
            match val(&mut i, "-n") {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxn = Some(n),
                    _ => { bad_num("-n", &v); return 1; }
                },
                None => { req_arg("n"); return 1; }
            }
        } else if a == "--max-lines" || a.starts_with("--max-lines=") {
            if a == "--max-lines" {
                maxl = Some(1);
            } else {
                let v = a.strip_prefix("--max-lines=").unwrap_or("");
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxl = Some(n),
                    _ => { bad_num("--max-lines", v); return 1; }
                }
            }
        } else if a.starts_with("-L") {
            match val(&mut i, "-L") {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxl = Some(n),
                    _ => { bad_num("-L", &v); return 1; }
                },
                None => { req_arg("L"); return 1; }
            }
        } else if a == "--replace" {
            repl = Some("{}".into());
        } else if let Some(v) = a.strip_prefix("--replace=") {
            repl = Some(if v.is_empty() { "{}".into() } else { v.to_string() });
        } else if a.starts_with("-I") {
            match val(&mut i, "-I") {
                Some(v) => repl = Some(v),
                None => { req_arg("I"); return 1; }
            }
        } else if a == "-i" {
            repl = Some("{}".into());
        } else if a == "-r" || a == "--no-run-if-empty" {
            noempty = true;
        } else if a == "-t" || a == "--verbose" {
            trace = true;
        } else if a == "--max-chars" || a.starts_with("--max-chars=") {
            match long_val(&mut i, "--max-chars") {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxs = Some(n),
                    _ => { bad_num("--max-chars", &v); return 1; }
                },
                None => { req_arg("--max-chars"); return 1; }
            }
        } else if a.starts_with("-s") {
            match val(&mut i, "-s") {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => maxs = Some(n),
                    _ => { bad_num("-s", &v); return 1; }
                },
                None => { req_arg("s"); return 1; }
            }
        } else if a == "--max-procs" || a.starts_with("--max-procs=") {
            match long_val(&mut i, "--max-procs") {
                Some(v) => {
                    if v.parse::<usize>().is_err() { bad_num("--max-procs", &v); return 1; }
                }
                None => { req_arg("--max-procs"); return 1; }
            }
        } else if a.starts_with("-P") {
            match val(&mut i, "-P") {
                Some(v) => {
                    if v.parse::<usize>().is_err() { bad_num("-P", &v); return 1; }
                }
                None => { req_arg("P"); return 1; }
            }
        } else if a.starts_with("-E") {
            match val(&mut i, "-E") {
                Some(v) => eof_str = if v.is_empty() { None } else { Some(v) },
                None => { req_arg("E"); return 1; }
            }
        } else if let Some(v) = a.strip_prefix("--eof=") {
            eof_str = if v.is_empty() { None } else { Some(v.to_string()) };
        } else if a == "--eof" {
            eof_str = Some("_".into());
        } else if a == "--" {
            i += 1;
            break;
        } else {
            eprintln!("xargs: invalid option -- '{}'", a.trim_start_matches('-'));
            return 1;
        }
        i += 1;
    }
    let mut cmd: Vec<String> = args[i..].to_vec();
    if cmd.is_empty() {
        cmd.push("echo".into());
    }
    let raw = if let Some(ref path_s) = arg_file {
        match std::fs::read(path_s) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("xargs: {}: {}", path_s, crate::shell::io_err_text(&e));
                return 1;
            }
        }
    } else {
        let mut buf = vec![];
        let _ = std::io::stdin().read_to_end(&mut buf);
        buf
    };
    let input = String::from_utf8_lossy(&raw).into_owned();
    let mut st = 0;
    let run = |argv: Vec<String>, st: &mut i32| {
        if trace {
            eprintln!("{}", argv.join(" "));
        }
        let r = crate::applets::find::run_cmd(&argv);
        if r == 127 || r == 126 {
            *st = r;
        } else if r == 255 {
            *st = 124;
        } else if r != 0 {
            if *st == 0 {
                *st = 123;
            }
        }
    };
    let quote_err = |qc: char| {
        let kind = if qc == '\'' { "single" } else { "double" };
        eprintln!("xargs: unmatched {} quote; by default quotes are special to xargs unless you use the -0 option", kind);
        1
    };
    if let Some(r) = repl {
        for line in input.split(delim.unwrap_or('\n')) {
            let line = line.trim_end_matches('\r');
            let line = if delim.is_none() { line.trim() } else { line };
            if line.is_empty() {
                continue;
            }
            if delim.is_none() && eof_str.as_deref() == Some(line) {
                break;
            }
            let argv: Vec<String> = cmd.iter().map(|c| c.replace(&r, line)).collect();
            run(argv, &mut st);
        }
        return st;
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
                // group by lines, honoring -E
                let mut lines: Vec<&str> = Vec::new();
                for ln in input.lines() {
                    if ln.trim().is_empty() {
                        continue;
                    }
                    if eof_str.as_deref() == Some(ln.trim()) {
                        break;
                    }
                    lines.push(ln);
                }
                if lines.is_empty() && !noempty {
                    run(cmd.clone(), &mut st);
                }
                for chunk in lines.chunks(l.max(1)) {
                    let mut argv = cmd.clone();
                    for ln in chunk {
                        match split_default(ln, eof_str.as_deref()) {
                            Ok(v) => argv.extend(v),
                            Err(qc) => return quote_err(qc),
                        }
                    }
                    run(argv, &mut st);
                }
                return st;
            }
            match split_default(&input, eof_str.as_deref()) {
                Ok(v) => v,
                Err(qc) => return quote_err(qc),
            }
        }
    };
    if items.is_empty() {
        if !noempty {
            run(cmd.clone(), &mut st);
        }
        return st;
    }
    let n = maxn.unwrap_or(5000).max(1);
    // -s: GNU counts every argument (command included) plus its terminating NUL
    let base: usize = cmd.iter().map(|c| c.len() + 1).sum();
    let limit = maxs.unwrap_or(usize::MAX);
    if base >= limit {
        eprintln!("xargs: argument line too long");
        return 1;
    }
    let mut k = 0;
    while k < items.len() {
        let mut argv = cmd.clone();
        let mut size = base;
        let mut taken = 0;
        while k < items.len() && taken < n && (taken == 0 || size + items[k].len() + 1 <= limit) {
            if taken == 0 && size + items[k].len() + 1 > limit {
                eprintln!("xargs: argument line too long");
                return 1;
            }
            size += items[k].len() + 1;
            argv.push(items[k].clone());
            k += 1;
            taken += 1;
        }
        run(argv, &mut st);
    }
    st
}
