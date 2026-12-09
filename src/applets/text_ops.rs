//! Text inspection and line-ending utilities: `rev`, `column`, `strings`, `hexdump`, `xxd`,
//! `dos2unix`, `unix2dos`. All of them read the operand list (or standard input for `-`) and
//! work on bytes; only `rev` and `column` are character aware.
use crate::shell::Io;
use std::fs::{self};
use std::io::Read;
use std::path::Path;

use crate::path;

/// Read one operand fully; `-` is the process' standard input held by `Io`.
fn read_operand(io: &Io, cwd: &Path, name: &str, buf: &mut Vec<u8>) -> Result<(), std::io::Error> {
    if name == "-" {
        if let Some(f) = &io.fds[0] {
            let mut r: &std::fs::File = f;
            r.read_to_end(buf)?;
        }
        return Ok(());
    }
    let p = path::resolve(cwd, name);
    let mut f = fs::File::open(&p)?;
    f.read_to_end(buf)?;
    Ok(())
}

/// Write raw bytes to standard input/output through `Io` so pipelines and redirections work.
fn write_out(io: &Io, data: &[u8]) -> i32 {
    if io.write(1, data) {
        0
    } else {
        141
    }
}

// ------------------------------------------------------------------ rev

/// `rev`: reverse the characters of every line (what GNU `rev` does in a UTF-8 locale).
pub fn rev(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut files: Vec<String> = vec![];
    let mut done = false;
    for a in args {
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: rev [FILE ...]\nReverse each line of FILE (standard input by default).\n");
                return 0;
            } else if a == "--version" {
                io.out("rev (flash-sh)\n");
                return 0;
            } else {
                io.err(&format!("rev: unrecognized option '{}'\n", a));
                return 1;
            }
        } else {
            files.push(a.clone());
        }
    }
    if files.is_empty() {
        files.push("-".into());
    }
    let mut st = 0;
    let mut buf = Vec::new();
    for f in &files {
        buf.clear();
        if let Err(e) = read_operand(io, cwd, f, &mut buf) {
            io.err(&format!("rev: cannot open {}: {}\n", f, crate::shell::io_err_text(&e)));
            st = 1;
            continue;
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(nl) = rest.find('\n') {
            let line = &rest[..nl];
            out.extend(line.chars().rev());
            out.push('\n');
            rest = &rest[nl + 1..];
        }
        if !rest.is_empty() {
            out.extend(rest.chars().rev());
        }
        if !io.out(&out) {
            return 141;
        }
    }
    st
}

// ------------------------------------------------------------------ column

/// `column [-t] [-s SEP] [-c WIDTH] [-R N] [-x]`: align rows into columns.
pub fn column(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut table = false;
    let mut sep: Option<char> = None;
    let mut width = 0usize;
    let mut right: Vec<usize> = vec![];
    let mut fill_rows = false;
    let mut noheading = false;
    let mut delim: Option<String> = None;
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "-t" {
                table = true;
            } else if a == "-x" {
                fill_rows = true;
            } else if a == "-h" || a == "--table-hidden" || a == "-H" {
                noheading = true;
            } else if a == "-o" || a == "--output-delimiter" {
                i += 1;
                delim = args.get(i).cloned();
            } else if let Some(v) = a.strip_prefix("--output-delimiter=") {
                delim = Some(v.to_string());
            } else if a == "-s" {
                i += 1;
                sep = args.get(i).and_then(|v| v.chars().next());
            } else if let Some(v) = a.strip_prefix("-s") {
                sep = v.chars().next();
            } else if a == "-c" || a == "-w" || a == "--output-width" || a == "--columns" {
                i += 1;
                width = args.get(i).and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0).max(0) as usize;
            } else if a == "-R" {
                i += 1;
                for part in args.get(i).map(|v| v.split(',')).unwrap_or_else(|| "".split(',')) {
                    if let Ok(n) = part.trim().parse::<usize>() {
                        if n > 0 {
                            right.push(n - 1);
                        }
                    }
                }
            } else if a == "--help" {
                io.out("Usage: column [options] [file ...]\nFormat input into multiple columns (lines by default).\n\n  -t, --table               pad fields into columns of equal width\n  -s SEP, --output-separator SEP  split input on SEP instead of on whitespace\n  -c N, --output-width N   format output to a width of N columns (default: COLUMNS, 80)\n  -R N                      right-justify column N (1-based, comma separated)\n  -x                        fill columns instead of rows\n");
                return 0;
            } else if a == "--version" {
                io.out("column (flash-sh)\n");
                return 0;
            } else if a.starts_with("--") {
                io.err(&format!("column: unrecognized option '{}'\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        't' => table = true,
                        'x' => fill_rows = true,
                        'h' | 'H' => noheading = true,
                        'c' | 'w' => {
                            i += 1;
                            width = args.get(i).and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0).max(0) as usize;
                            break;
                        }
                        's' => {
                            i += 1;
                            sep = args.get(i).and_then(|v| v.chars().next());
                            break;
                        }
                        'R' => {
                            i += 1;
                            if let Some(v) = args.get(i) {
                                for part in v.split(',') {
                                    if let Ok(n) = part.trim().parse::<usize>() {
                                        if n > 0 {
                                            right.push(n - 1);
                                        }
                                    }
                                }
                            }
                            break;
                        }
                        'o' => {
                            i += 1;
                            delim = args.get(i).cloned();
                            break;
                        }
                        'l' | 'd' | 'J' | 'T' | 'g' | 'M' | 'r' => {}
                        _ => {
                            io.err(&format!("column: unrecognized option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let _ = noheading;
    if table && fill_rows {
        io.err("column: mutually exclusive arguments: --table --fillrows\n");
        return 1;
    }
    let width_opt = width;
    let mut buf = Vec::new();
    let src = if files.is_empty() { "-".to_string() } else { files[0].clone() };
    if let Err(e) = read_operand(io, cwd, &src, &mut buf) {
        io.err(&format!("column: {}: {}\n", src, crate::shell::io_err_text(&e)));
        return 1;
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    if !table {
        // Plain mode: the lines become items laid out across the width and separated by tabs.
        // Only `-c N` narrows that width; there is no terminal width to fall back on here.
        let width = if width_opt > 0 { width_opt } else { 80 };
        let items: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if items.is_empty() {
            return 0;
        }
        let maxw = items.iter().map(|i| i.chars().count()).max().unwrap_or(0);
        let cols = (width / (maxw + 2)).max(1);
        let mut out = String::new();
        for chunk in items.chunks(cols) {
            out.push_str(&chunk.join("\t"));
            out.push('\n');
        }
        return if io.out(&out) { 0 } else { 141 };
    }
    // Table mode: split every line into fields and pad every column but the last one.
    let mut rows: Vec<(String, Vec<String>)> = vec![];
    for line in text.lines() {
        let lead = line[..line.len() - line.trim_start().len()].to_string();
        let fields: Vec<String> = match sep {
            Some(sp) => line.split(sp).map(|x| x.to_string()).collect(),
            None => line.split_whitespace().map(|x| x.to_string()).collect(),
        };
        rows.push((lead, fields));
    }
    let cols = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    if cols == 0 {
        return 0;
    }
    let mut w = vec![0usize; cols];
    for (_, f) in &rows {
        for (i, v) in f.iter().enumerate() {
            w[i] = w[i].max(v.chars().count());
        }
    }
    let joiner = delim.clone().unwrap_or_else(|| "  ".to_string());
    let mut out = String::new();
    for (lead, f) in &rows {
        if f.is_empty() {
            out.push('\n');
            continue;
        }
        out.push_str(lead);
        for i in 0..cols {
            let v = f.get(i).map(|x| x.as_str()).unwrap_or("");
            if i + 1 == cols {
                out.push_str(v);
                break;
            }
            let n = v.chars().count();
            if right.contains(&i) {
                for _ in n..w[i] {
                    out.push(' ');
                }
                out.push_str(v);
            } else {
                out.push_str(v);
                for _ in n..w[i] {
                    out.push(' ');
                }
            }
            out.push_str(&joiner);
        }
        out.push('\n');
    }
    if io.out(&out) {
        0
    } else {
        141
    }
}

// ------------------------------------------------------------------ strings

/// `strings [-] [-n LEN] [-a] [-o] [-t d|o|x] [-e s|l|b] FILE...`
pub fn strings(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut min: usize = 4;
    let mut offset_fmt: Option<char> = None;
    let mut encodings = vec!['s'];
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: strings [OPTION]... FILE...\nPrint the printable sequences in each FILE.\n\n  -a, --all                 scan the whole file (the default here)\n  -n LEN, --length=LEN      minimum sequence length (default 4)\n  -o                        like -t o - print the offset before each string\n  -t d|o|x                  print the offset in decimal, octal or hex\n  -e s|l|b                  also scan single-byte, little- or big-endian 16-bit data\n");
                return 0;
            } else if a == "--version" {
                io.out("strings (flash-sh)\n");
                return 0;
            } else if a == "-n" || a == "--length" {
                i += 1;
                min = args.get(i).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4).max(1);
            } else if let Some(v) = a.strip_prefix("-n") {
                min = v.trim().parse().unwrap_or(4).max(1);
            } else if let Some(v) = a.strip_prefix("--length=") {
                min = v.trim().parse().unwrap_or(4).max(1);
            } else if a == "-o" {
                offset_fmt = Some('o');
            } else if a == "-t" {
                i += 1;
                offset_fmt = args.get(i).and_then(|v| v.chars().next());
            } else if let Some(v) = a.strip_prefix("-t") {
                offset_fmt = v.chars().next();
            } else if a == "-e" {
                i += 1;
                encodings = args.get(i).map(|v| v.chars().collect()).unwrap_or_else(|| vec!['s']);
            } else if a.starts_with("--") {
                io.err(&format!("strings: unrecognized option '{}'\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'a' | 'x' | 'f' | 'h' | 'v' | 'S' | 'T' => {}
                        'o' => offset_fmt = Some('o'),
                        'n' => {
                            i += 1;
                            min = args.get(i).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4).max(1);
                            break;
                        }
                        't' => {
                            i += 1;
                            offset_fmt = args.get(i).and_then(|v| v.chars().next());
                            break;
                        }
                        'e' => {
                            i += 1;
                            encodings = args.get(i).map(|v| v.chars().collect()).unwrap_or_else(|| vec!['s']);
                            break;
                        }
                        _ => {
                            io.err(&format!("strings: unrecognized option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() {
        files.push("-".into());
    }
    let mut st = 0;
    for (fi, f) in files.iter().enumerate() {
        let mut buf = Vec::new();
        if let Err(e) = read_operand(io, cwd, f, &mut buf) {
            // binutils strings has its own wording, without the "or directory" tail
            let reason = if e.kind() == std::io::ErrorKind::NotFound {
                "No such file".to_string()
            } else {
                crate::shell::io_err_text(&e)
            };
            io.err(&format!("strings: '{}': {}\n", f, reason));
            st = 1;
            continue;
        }
        let mut out = String::new();
        for (off, s) in scan_strings(&buf, min, &encodings) {
            match offset_fmt {
                Some('d') => out.push_str(&format!("{:>7} {}\n", off, s)),
                Some('o') => out.push_str(&format!("{:>7o} {}\n", off, s)),
                Some('x') => out.push_str(&format!("{:>7x} {}\n", off, s)),
                _ => out.push_str(&format!("{}\n", s)),
            }
        }
        if !io.out(&out) {
            return 141;
        }
        let _ = fi;
    }
    st
}

/// Printable runs of at least `min` characters; `-e l`/`-e b` also scan 16-bit data.
fn scan_strings(b: &[u8], min: usize, encodings: &[char]) -> Vec<(usize, String)> {
    let mut res: Vec<(usize, String)> = vec![];
    if encodings.contains(&'s') {
        let mut cur: Vec<u8> = vec![];
        let mut start = 0usize;
        for (i, c) in b.iter().enumerate() {
            if c.is_ascii_graphic() || *c == b' ' {
                if cur.is_empty() {
                    start = i;
                }
                cur.push(*c);
            } else {
                if cur.len() >= min {
                    res.push((start, String::from_utf8_lossy(&cur).into_owned()));
                }
                cur.clear();
            }
        }
        if cur.len() >= min {
            res.push((start, String::from_utf8_lossy(&cur).into_owned()));
        }
    }
    for (e, le) in [('l', true), ('b', false)] {
        if !encodings.contains(&e) {
            continue;
        }
        let mut cur: Vec<u8> = vec![];
        let mut start = 0usize;
        let mut i = 0;
        while i + 1 < b.len() {
            let u = if le {
                u16::from_le_bytes([b[i], b[i + 1]])
            } else {
                u16::from_be_bytes([b[i], b[i + 1]])
            };
            if (0x20..=0x7e).contains(&u) {
                if cur.is_empty() {
                    start = i;
                }
                cur.push(u as u8);
                i += 2;
            } else {
                if cur.len() >= min {
                    res.push((start, String::from_utf8_lossy(&cur).into_owned()));
                }
                cur.clear();
                i += 1;
            }
        }
        if cur.len() >= min {
            res.push((start, String::from_utf8_lossy(&cur).into_owned()));
        }
    }
    if encodings.len() > 1 {
        res.sort_by_key(|(o, _)| *o);
    }
    res
}
// ------------------------------------------------------------------ hexdump / xxd

/// Which byte layout `hexdump` should print.
#[derive(Clone, Copy, PartialEq)]
enum HexFmt {
    /// GNU's default: eight 4-digit little-endian words, five columns per word.
    Default,
    /// `-x`: the same words, eight columns per word.
    Words,
    /// `-d`: little-endian words in decimal, eight columns.
    Decimal,
    /// `-b`: one octal byte per four-column cell.
    Octal,
    /// `-c`: one character per four-column cell.
    Chars,
    /// `-C`: canonical hex + ASCII.
    Canonical,
}

/// `hexdump [-bcdCx] [-s OFFSET] [-n LENGTH] [-v] [file ...]`
pub fn hexdump(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut fmt = HexFmt::Default;
    let mut skip: i64 = -1;
    let mut length: i64 = -1;
    let mut verbose = false;
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: hexdump [option]... [file]...\nDisplay the input bytes in a human readable form.\n\n  -b   octal bytes            -c   characters           -C   canonical hex+ASCII\n  -d   decimal words          -x   hexadecimal words (the default is similar)\n  -s OFFSET   skip OFFSET bytes into the input\n  -n LENGTH   examine only LENGTH bytes\n  -v          show every line (repeated lines are otherwise collapsed to `*')\n");
                return 0;
            } else if a == "--version" {
                io.out("hexdump (flash-sh)\n");
                return 0;
            } else if a == "-s" {
                i += 1;
                skip = args.get(i).and_then(|v| parse_num(v)).unwrap_or(0);
            } else if a == "-n" {
                i += 1;
                length = args.get(i).and_then(|v| parse_num(v)).unwrap_or(-1);
            } else if let Some(v) = a.strip_prefix("-s") {
                skip = parse_num(v).unwrap_or(0);
            } else if let Some(v) = a.strip_prefix("-n") {
                length = parse_num(v).unwrap_or(-1);
            } else if a.starts_with("--") {
                io.err(&format!("hexdump: unrecognized option '{}'\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'b' => fmt = HexFmt::Octal,
                        'c' => fmt = HexFmt::Chars,
                        'C' => fmt = HexFmt::Canonical,
                        'd' => fmt = HexFmt::Decimal,
                        'x' => fmt = HexFmt::Words,
                        'v' => verbose = true,
                        'e' | 'f' => {
                            io.err("hexdump: format strings (-e/-f) are not supported\n");
                            return 1;
                        }
                        'o' | 'p' | 'u' => {}
                        _ => {
                            io.err(&format!("hexdump: unrecognized option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() {
        files.push("-".into());
    }
    let mut out = String::new();
    let mut any = false;
    let mut failed = false;
    for f in &files {
        let mut buf = Vec::new();
        if let Err(e) = read_operand(io, cwd, f, &mut buf) {
            io.err(&format!("hexdump: {}: {}\n", f, crate::shell::io_err_text(&e)));
            failed = true;
            continue;
        }
        any = true;
        let start = if skip < 0 { 0usize } else { skip as usize }.min(buf.len());
        let end = if length < 0 {
            buf.len()
        } else {
            (start + length as usize).min(buf.len())
        };
        dump_hex(&mut out, &buf[start..end], start, fmt, verbose);
    }
    if !io.out(&out) {
        return 141;
    }
    if !any && failed {
        io.err("hexdump: all input file arguments failed\n");
        return 1;
    }
    0
}

fn parse_num(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()
    } else if s.len() > 1 && s.starts_with('0') && s[1..].bytes().all(|b| b.is_ascii_digit()) {
        i64::from_str_radix(&s[1..], 8).ok()
    } else {
        s.parse().ok()
    }
}

/// Render one cell of a fixed-width table; `None` leaves the cell blank.
fn cell(text: Option<String>, width: usize) -> String {
    match text {
        Some(t) => format!("{:>width$}", t, width = width),
        None => " ".repeat(width),
    }
}

/// Print rows of `row_bytes` bytes, each row holding `cells` fields `cell_w` columns wide.
/// `cell_fn` gets the current row's bytes and the field index within the row.
fn hex_rows<F>(out: &mut String, data: &[u8], base: usize, row_bytes: usize, cells: usize, cell_w: usize, offset_w: usize, verbose: bool, cell_fn: F)
where
    F: Fn(&[u8], usize) -> Option<String>,
{
    let mut prev = String::new();
    let mut collapsed = false;
    for n in 0..data.len().div_ceil(row_bytes) {
        let row = &data[n * row_bytes..(n * row_bytes + row_bytes).min(data.len())];
        let mut body = String::new();
        for k in 0..cells {
            body.push_str(&cell(cell_fn(row, k), cell_w));
        }
        let line = format!("{:0width$x}{}\n", n * row_bytes + base, body, width = offset_w);
        if !verbose && line == prev {
            if !collapsed {
                out.push_str("*\n");
                collapsed = true;
            }
            continue;
        }
        collapsed = false;
        out.push_str(&line);
        prev = line;
    }
    out.push_str(&format!("{:0width$x}\n", base + data.len(), width = offset_w));
}

fn dump_hex(out: &mut String, data: &[u8], base: usize, fmt: HexFmt, verbose: bool) {
    if fmt == HexFmt::Canonical {
        for n in 0..data.len().div_ceil(16) {
            let chunk = &data[n * 16..(n * 16 + 16).min(data.len())];
            let off = base + n * 16;
            out.push_str(&format!("{:08x}  ", off));
            let mut asc = String::new();
            for k in 0..16 {
                match chunk.get(k) {
                    Some(b) => {
                        out.push_str(&format!("{:02x} ", b));
                        asc.push(if (0x20..0x7f).contains(b) { *b as char } else { '.' });
                    }
                    None => out.push_str("   "),
                }
                if k == 7 {
                    out.push(' ');
                }
            }
            out.push_str(&format!(" |{}|\n", asc));
        }
        out.push_str(&format!("{:08x}\n", base + data.len()));
        return;
    }
    // a little-endian 16-bit word inside the current row; a trailing odd byte is zero padded,
    // exactly as GNU does
    let word = |d: &[u8], k: usize| -> Option<u16> {
        let lo = *d.get(k * 2)?;
        Some(lo as u16 | (d.get(k * 2 + 1).copied().unwrap_or(0) as u16) << 8)
    };
    match fmt {
        HexFmt::Default => hex_rows(out, data, base, 16, 8, 5, 7, verbose, |d: &[u8], k: usize| {
            word(d, k).map(|v| format!("{:04x}", v))
        }),
        HexFmt::Words => hex_rows(out, data, base, 16, 8, 8, 7, verbose, |d: &[u8], k: usize| {
            word(d, k).map(|v| format!("{:04x}", v))
        }),
        HexFmt::Decimal => hex_rows(out, data, base, 16, 8, 8, 7, verbose, |d: &[u8], k: usize| {
            word(d, k).map(|v| format!("{:05}", v))
        }),
        HexFmt::Octal => hex_rows(out, data, base, 16, 16, 4, 7, verbose, |d: &[u8], k: usize| {
            d.get(k).map(|b| format!("{:03o}", b))
        }),
        HexFmt::Chars => hex_rows(out, data, base, 16, 16, 4, 7, verbose, |d: &[u8], k: usize| {
            d.get(k).copied().map(char_cell)
        }),
        HexFmt::Canonical => unreachable!(),
    }
}

/// `hexdump -c`: a four-column character cell using the C escapes GNU prints.
fn char_cell(b: u8) -> String {
    match b {
        0x00 => "  \\0".into(),
        0x07 => "  \\a".into(),
        0x08 => "  \\b".into(),
        0x09 => "  \\t".into(),
        0x0a => "  \\n".into(),
        0x0b => "  \\v".into(),
        0x0c => "  \\f".into(),
        0x0d => "  \\r".into(),
        0x20..=0x7e => format!("   {}", b as char),
        0x7f => "  \\177".into(),
        _ => format!("  \\{:03o}", b),
    }
}

/// `xxd [-c N] [-g N] [-l LEN] [-s SKIP] [-i] [-p] [-b] [-u] [-r] [file]`
pub fn xxd(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut cols: usize = 0;
    let mut group: usize = 2;
    let mut length: i64 = -1;
    let mut skip: i64 = 0;
    let mut mode = 0; // 0 rows, 1 postscript, 2 C array, 3 binary
    let mut upper = false;
    let mut reverse = false;
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: xxd [option]... [file]\nMake a hex dump of FILE, or reverse one with -r.\n\n  -c N, -columns N   N bytes per line (default 16, 6 with -b)\n  -g N, -grep N      group N bytes together (default 2, 0 = no grouping)\n  -l N, -len N       dump only N bytes        -s OFF   skip OFF bytes\n  -p, -ps            postscript style: hex only, 30 bytes per line\n  -i, -include       C include file style\n  -b, -bits          binary digit display\n  -u                 upper case hex digits\n  -r, -reverse       reverse an ASCII hex dump back to binary\n");
                return 0;
            } else if a == "-v" || a == "--version" {
                io.out("xxd (flash-sh)\n");
                return 0;
            } else if a == "-c" || a == "-g" || a == "-l" || a == "-s" {
                let kind = a[1..].to_string();
                i += 1;
                let v = args.get(i).and_then(|v| parse_num(v)).unwrap_or(0);
                match kind.as_str() {
                    "c" => cols = v.max(1) as usize,
                    "g" => group = v.max(0) as usize,
                    "l" => length = v,
                    _ => skip = v,
                }
            } else if a == "-r" || a == "-reverse" {
                reverse = true;
            } else if a == "-p" || a == "-ps" || a == "-postscript" || a == "-hexlen" {
                mode = 1;
            } else if a == "-i" || a == "-include" {
                mode = 2;
            } else if a == "-b" || a == "-bits" {
                mode = 3;
            } else if a == "-u" {
                upper = true;
            } else if a == "-n" || a == "-nospace" || a == "-C" || a == "-E" || a == "-e" || a == "-a" {
                // `-a` seeks to the next address, `-e`/`-E` swap word endianness, `-n` keeps the
                // output unterminated: accepted, with the dump layouts above covering the rest
            } else if a.starts_with('-') && a[1..].chars().all(|c| "abCceEnprsupx".contains(c)) {
                for c in a[1..].chars() {
                    match c {
                        'p' => mode = 1,
                        'i' => mode = 2,
                        'b' => mode = 3,
                        'u' => upper = true,
                        'r' => reverse = true,
                        _ => {}
                    }
                }
            } else {
                io.err(&format!("xxd: unknown option {}\nTry 'xxd -h' for help.\n", a));
                // GNU xxd reports the problem and still exits 0
                return 0;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let src = files.first().cloned().unwrap_or_else(|| "-".into());
    let mut buf = Vec::new();
    if let Err(e) = read_operand(io, cwd, &src, &mut buf) {
        io.err(&format!("xxd: {}: {}\n", src, crate::shell::io_err_text(&e)));
        return 2;
    }
    if reverse {
        let out = unhex_dump(&String::from_utf8_lossy(&buf).into_owned());
        return write_out(io, &out);
    }
    let start = (skip.max(0) as usize).min(buf.len());
    let end = if length < 0 {
        buf.len()
    } else {
        (start + length as usize).min(buf.len())
    };
    let data = &buf[start..end];
    let mut out = String::new();
    match mode {
        1 => {
            for chunk in data.chunks(30) {
                for b in chunk {
                    out.push_str(&format!("{:02x}", b));
                }
                out.push('\n');
            }
        }
        2 => {
            let name = if src == "-" {
                "stdin".to_string()
            } else {
                src.chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                    .collect()
            };
            out.push_str(&format!("unsigned char {}[] = {{\n", name));
            for (n, chunk) in data.chunks(12).enumerate() {
                out.push_str("  ");
                let cells: Vec<String> = chunk.iter().map(|b| format!("0x{:02x}", b)).collect();
                let more = (n + 1) * 12 < data.len();
                out.push_str(&cells.join(", "));
                if more {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("};\n");
            out.push_str(&format!("unsigned int {}_len = {};\n", name, data.len()));
        }
        _ => {
            if cols == 0 {
                cols = if mode == 3 { 6 } else { 16 };
            }
            // bit mode always groups by one byte; hex mode honours -g (0 means one byte)
            let g = if mode == 3 || group == 0 { 1 } else { group };
            let cell_w = if mode == 3 { 8 } else { g * 2 };
            let groups = cols.div_ceil(g);
            let area = groups * (cell_w + 1) - 1;
            for n in 0..data.len().div_ceil(cols) {
                let chunk = &data[n * cols..(n * cols + cols).min(data.len())];
                out.push_str(&format!("{:08x}: ", start + n * cols));
                let mut hex = String::new();
                let mut asc = String::new();
                for gi in 0..groups {
                    if gi * g >= chunk.len() {
                        break;
                    }
                    let part = &chunk[gi * g..(gi * g + g).min(chunk.len())];
                    if mode == 3 {
                        for b in part {
                            hex.push_str(&format!("{:08b}", b));
                        }
                    } else {
                        for b in part {
                            if upper {
                                hex.push_str(&format!("{:02X}", b));
                            } else {
                                hex.push_str(&format!("{:02x}", b));
                            }
                        }
                    }
                    hex.push(' ');
                    for b in part {
                        asc.push(if (0x20..0x7f).contains(b) { *b as char } else { '.' });
                    }
                }
                let hex = hex.trim_end().to_string();
                out.push_str(&hex);
                if hex.len() < area {
                    out.push_str(&" ".repeat(area - hex.len()));
                }
                out.push_str(&format!("  {}\n", asc));
            }
        }
    }
    if io.out(&out) {
        0
    } else {
        141
    }
}

/// Recover the bytes of a hex dump: the `00000000: xx xx  ascii` form and the bare
/// postscript form are both understood.
fn unhex_dump(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let hex_part = match line.find(':') {
            Some(p) if p <= 9 && line[..p].chars().all(|c| c.is_ascii_hexdigit()) => {
                let rest = &line[p + 1..];
                match rest.find("  ") {
                    Some(g) => &rest[..g],
                    None => rest,
                }
            }
            _ => line,
        };
        let digits: String = hex_part.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        let mut it = digits.chars();
        while let (Some(a), Some(b)) = (it.next(), it.next()) {
            if let Ok(v) = u8::from_str_radix(&format!("{}{}", a, b), 16) {
                out.push(v);
            }
        }
    }
    out
}

// ------------------------------------------------------------------ dos2unix / unix2dos

/// `dos2unix [-(o|n|i) ...] [-b] [-k] [-q] file...`: strip carriage returns.
pub fn dos2unix(args: &[String], io: &Io, cwd: &Path) -> i32 {
    line_endings(args, io, cwd, true)
}

/// `unix2dos [...]`: make every line end with CR LF.
pub fn unix2dos(args: &[String], io: &Io, cwd: &Path) -> i32 {
    line_endings(args, io, cwd, false)
}

fn line_endings(args: &[String], io: &Io, cwd: &Path, to_unix: bool) -> i32 {
    let tool = if to_unix { "dos2unix" } else { "unix2dos" };
    let mut files: Vec<String> = vec![];
    let mut quiet = false;
    let mut backup = false;
    let mut keep_time = false;
    let mut conv_in: Option<(String, String)> = None;
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "-h" || a == "--help" {
                io.out(&format!("Usage: {0} [options] [file ...] [-n infile outfile ...]\nConvert text files to {0} line endings.\n\n  -n IN OUT   convert IN to OUT, leaving IN alone\n  -i IN OUT   the same as -n, for unix2dos compatibility\n  -b          keep a backup of every converted file (name.bak)\n  -k          keep the modification time of the converted file\n  -q          quiet\n  -o          convert in place (the default)\n  -f          force conversion even for binary files\n  -F, -N      follow, or do not follow, symbolic links\n", tool));
                return 0;
            } else if a == "-V" || a == "--version" {
                io.out(&format!("{} (flash-sh)\n", tool));
                return 0;
            } else if a == "-n" || a == "-i" {
                let src = args.get(i + 1).cloned().unwrap_or_default();
                let dst = args.get(i + 2).cloned().unwrap_or_default();
                i += 2;
                if dst == "-" || src == "-" {
                    // dos2unix only accepts real file names in new-file mode: it shows the
                    // usage text on standard output and still exits 0
                    io.out(&format!("Usage: {0} [options] [file ...] [-n infile outfile ...]\nConvert text files to {0} line endings.\n\n  -n IN OUT   convert IN to OUT, leaving IN alone\n  -i IN OUT   the same as -n, for unix2dos compatibility\n  -b          keep a backup of every converted file (name.bak)\n  -k          keep the modification time of the converted file\n  -q          quiet\n  -o          convert in place (the default)\n  -f          force conversion even for binary files\n  -F, -N      follow, or do not follow, symbolic links\n", tool));
                    return 0;
                }
                conv_in = Some((src, dst));
            } else if a == "-q" || a == "--quiet" || a == "-s" || a == "--silent" {
                quiet = true;
            } else if a == "-b" {
                backup = true;
            } else if a == "-k" {
                keep_time = true;
            } else if a == "-o" || a == "-f" || a == "-F" || a == "-N" || a == "-t" || a == "-c" || a == "-C" || a == "-e" || a == "-m" || a == "-a" || a == "-7" || a == "-8" || a == "-ul" || a == "-mac" || a == "-ibm" || a == "-1" || a == "-2" || a == "-3" || a == "-iso" || a == "-apple" || a == "-atari" || a == "-gr" || a == "-rus" || a == "-koi8-r" {
                if a == "-c" || a == "-C" {
                    i += 1;
                }
            } else {
                io.err(&format!("{0}: unknown option '{1}'\nTry '{0} -h' for help.\n", tool, a));
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let convert = |data: &Vec<u8>| -> Vec<u8> {
        if to_unix {
            let mut out = Vec::with_capacity(data.len());
            let mut k = 0;
            while k < data.len() {
                if data[k] == b'\r' {
                    if data.get(k + 1) == Some(&b'\n') {
                        k += 1;
                    }
                    continue;
                }
                out.push(data[k]);
                k += 1;
            }
            out
        } else {
            let mut out = Vec::with_capacity(data.len() + 16);
            let mut k = 0;
            while k < data.len() {
                if data[k] == b'\r' {
                    if data.get(k + 1) == Some(&b'\n') {
                        k += 1;
                    }
                    out.push(b'\r');
                    out.push(b'\n');
                    k += 1;
                    continue;
                }
                if data[k] == b'\n' {
                    out.push(b'\r');
                }
                out.push(data[k]);
                k += 1;
            }
            out
        }
    };
    if let Some((src, dst)) = conv_in {
        let mut buf = Vec::new();
        if let Err(e) = read_operand(io, cwd, &src, &mut buf) {
            io.err(&format!("{}: {}: {}\n", tool, src, crate::shell::io_err_text(&e)));
            return 2;
        }
        let out = convert(&buf);
        if dst == "-" {
            let st = write_out(io, &out);
            return if st == 0 { 0 } else { 2 };
        }
        return match fs::write(path::resolve(cwd, &dst), &out) {
            Ok(_) => 0,
            Err(e) => {
                io.err(&format!("{}: {}: {}\n", tool, dst, crate::shell::io_err_text(&e)));
                2
            }
        };
    }
    if files.is_empty() {
        let mut buf = Vec::new();
        let _ = read_operand(io, cwd, "-", &mut buf);
        let out = convert(&buf);
        let st = write_out(io, &out);
        return if st == 0 { 0 } else { 2 };
    }
    let mut st = 0;
    for f in &files {
        let p = path::resolve(cwd, f);
        let mut buf = match fs::read(&p) {
            Ok(b) => b,
            Err(e) => {
                io.err(&format!("{}: {}: {}\n", tool, f, crate::shell::io_err_text(&e)));
                io.err(&format!("{}: Skipping {}, not a regular file.\n", tool, f));
                st = 2;
                continue;
            }
        };
        let out = convert(&buf);
        if backup {
            let mut bak = p.as_os_str().to_os_string();
            bak.push(".bak");
            let _ = fs::write(Path::new(&bak), &buf);
        }
        match fs::write(&p, &out) {
            Ok(_) => {
                let _ = keep_time;
                if !quiet {
                    io.out(&format!(
                        "{}: converting file {} to {} format...\n",
                        tool,
                        f,
                        if to_unix { "Unix" } else { "DOS" }
                    ));
                }
            }
            Err(e) => {
                io.err(&format!("{}: {}: {}\n", tool, f, crate::shell::io_err_text(&e)));
                st = 2;
            }
        }
        let _ = &mut buf;
    }
    st
}
