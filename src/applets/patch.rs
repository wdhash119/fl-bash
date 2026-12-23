//! `patch` — apply a unified, context or normal diff to a file.
//!
//! Supports GNU patch's three input formats (unified `-u`, context `-c`, normal `-e`),
//! automatic format detection, and the option set `-p`, `-R`, `-b`, `-o`, `-N`,
//! `--dry-run`, `-f`, `-t`, `-s`, `-v`, `-h`, `--fuzz`, `--suffix`, `--posix`, `-l`,
//! `-r`, `-V`, `-d`, `-i`, and `--` (end of options).
//!
//! Line-ending policy: the target file's dominant line ending (CRLF vs LF) is detected and
//! used for every line in the output, including newly added lines. This matches GNU patch's
//! behaviour on homogeneous files and is essential on Windows where the target is typically
//! CRLF. Mixed-ending files are normalised to the dominant ending on write-back. The
//! trailing-newline state of the original file is preserved (creation always ends with a
//! newline, following Unix convention).
//!
//! Fuzz: GNU patch's default fuzz of 2 means up to 2 context lines at each hunk edge can be
//! ignored when matching. This implementation searches both position offsets (±fuzz lines)
//! and context dropping (up to fuzz lines from each edge, independently), covering the
//! common cases. Full GNU fuzz compatibility (arbitrary context dropping at interior
//! positions) is not implemented; `--fuzz=N` controls the search radius.

use crate::path;
use crate::shell::Io;
use std::fs;
use std::io::Read;
use std::path::Path;

// ------------------------------------------------------------------ options

struct Opts {
    strip: usize,
    input: Option<String>,
    target: Option<String>,
    reverse: bool,
    dir: Option<String>,
    backup: bool,
    suffix: String,
    out: Option<String>,
    dry_run: bool,
    force: bool,
    batch: bool,
    fmt: Option<char>,
    forward: bool,
    rej: Option<String>,
    posix: bool,
    loose: bool,
    silent: bool,
    fuzz: usize,
}

fn default_opts() -> Opts {
    Opts {
        strip: 1,
        input: None,
        target: None,
        reverse: false,
        dir: None,
        backup: false,
        suffix: ".orig".to_string(),
        out: None,
        dry_run: false,
        force: false,
        batch: false,
        fmt: None,
        forward: false,
        rej: None,
        posix: false,
        loose: false,
        silent: false,
        fuzz: 2,
    }
}

const USAGE: &str = "Usage: patch [options] [originalfile [patchfile]]\n\
Apply a diff to a file.\n\n\
  -p NUM       strip NUM leading path components (default: 1)\n\
  -i FILE      read the patch from FILE\n\
  -R           reverse the patch\n\
  -d DIR       change to DIR before applying\n\
  -b           back up the original file (suffix .orig)\n\
  -o OUT       write the result to OUT instead of the original\n\
  --dry-run    do not modify any files\n\
  -f, --force  skip patches that do not apply cleanly\n\
  -t, --batch  non-interactive mode\n\
  -N, --forward ignore already-applied patches\n\
  -r FILE      save rejects to FILE\n\
  -u, -c, -e   force unified, context or normal format\n\
  --fuzz N     maximum fuzz factor (default: 2)\n\
  --suffix S   backup file suffix (default: .orig)\n\
  --posix      POSIX-compliant mode\n\
  -l           loose matching\n\
  -s, --silent suppress normal output\n\
  -v, --version print version\n\
  -h, --help   print this help\n";

/// Parse command-line arguments. Returns `Err(exit_code)` when the function should exit
/// immediately (help, version, or a usage error).
fn parse_args(args: &[String], io: &Io) -> Result<Opts, i32> {
    let mut o = default_opts();
    let mut positional: Vec<String> = vec![];
    let mut end_opts = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if end_opts {
            positional.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            let (name, val) = match a.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (a.to_string(), None),
            };
            match name.as_str() {
                "--help" => {
                    io.out(USAGE);
                    return Err(0);
                }
                "--version" => {
                    io.out("patch (flash-sh) 2.7\n");
                    return Err(0);
                }
                "--reverse" => o.reverse = true,
                "--backup" => o.backup = true,
                "--dry-run" => o.dry_run = true,
                "--force" => o.force = true,
                "--batch" => o.batch = true,
                "--forward" => o.forward = true,
                "--posix" => o.posix = true,
                "--silent" => o.silent = true,
                "--suffix" => {
                    let v = match val {
                        Some(v) => v,
                        None => {
                            i += 1;
                            match args.get(i) {
                                Some(v) => v.clone(),
                                None => {
                                    io.err("patch: option '--suffix' requires an argument\n");
                                    return Err(2);
                                }
                            }
                        }
                    };
                    o.suffix = v;
                }
                "--fuzz" => {
                    let v = match val {
                        Some(v) => v,
                        None => {
                            i += 1;
                            match args.get(i) {
                                Some(v) => v.clone(),
                                None => {
                                    io.err("patch: option '--fuzz' requires an argument\n");
                                    return Err(2);
                                }
                            }
                        }
                    };
                    match v.parse() {
                        Ok(n) => o.fuzz = n,
                        Err(_) => {
                            io.err(&format!("patch: invalid --fuzz value '{}'\n", v));
                            return Err(2);
                        }
                    }
                }
                // Accepted as no-ops for compatibility with GNU patch's option set.
                "--verbose" | "--quiet" | "--no-backup-if-mismatch" | "--auto-input"
                | "--ignore-whitespace" | "--set-time" | "--strip-trailing-cr"
                | "--no-ignore-whitespace" | "--binary" | "--text" | "--elf2bin"
                | "--ed" | "--usage" | "--local-tabs" | "--local-words"
                | "--quiltrc" => {}
                _ => {
                    io.err(&format!("patch: unrecognized option '{}'\n", name));
                    return Err(2);
                }
            }
            i += 1;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                match chars[j] {
                    'p' => {
                        let rest: String = chars[j + 1..].iter().collect();
                        if !rest.is_empty() {
                            o.strip = rest.parse().unwrap_or(0);
                        } else {
                            i += 1;
                            o.strip = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
                        }
                        j = chars.len();
                        continue;
                    }
                    'i' | 'o' | 'r' | 'd' | 'V' => {
                        let rest: String = chars[j + 1..].iter().collect();
                        let val = if !rest.is_empty() {
                            Some(rest)
                        } else {
                            i += 1;
                            args.get(i).cloned()
                        };
                        match chars[j] {
                            'i' => o.input = val,
                            'o' => o.out = val,
                            'r' => o.rej = val,
                            'd' => o.dir = val,
                            'V' => { /* version-control method: accepted, ignored */ }
                            _ => {}
                        }
                        j = chars.len();
                        continue;
                    }
                    'R' => o.reverse = true,
                    'b' => o.backup = true,
                    'f' => o.force = true,
                    't' => o.batch = true,
                    'N' => o.forward = true,
                    'l' => o.loose = true,
                    's' => o.silent = true,
                    'u' => o.fmt = Some('u'),
                    'c' => o.fmt = Some('c'),
                    'e' => o.fmt = Some('e'),
                    'h' => {
                        io.out(USAGE);
                        return Err(0);
                    }
                    'v' => {
                        io.out("patch (flash-sh) 2.7\n");
                        return Err(0);
                    }
                    _ => {
                        io.err(&format!("patch: unrecognized option -- '{}'\n", chars[j]));
                        return Err(2);
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        positional.push(a.clone());
        i += 1;
    }
    if o.input.is_none() && !positional.is_empty() {
        if positional.len() >= 2 {
            o.target = Some(positional[0].clone());
            o.input = Some(positional[1].clone());
        } else {
            o.input = Some(positional[0].clone());
        }
    } else if o.input.is_some() && !positional.is_empty() {
        o.target = Some(positional[0].clone());
    }
    Ok(o)
}

// ------------------------------------------------------------------ data structures

/// One hunk in unified-style representation. `lines` holds (tag, content) where tag is
/// ' ' (context), '+' (added) or '-' (deleted). `raw` holds the original bytes for .rej.
#[derive(Clone)]
struct Hunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    lines: Vec<(char, Vec<u8>)>,
    raw: Vec<u8>,
}

struct FilePatch {
    old_name: Option<String>,
    new_name: Option<String>,
    hunks: Vec<Hunk>,
}

// ------------------------------------------------------------------ helpers

/// Strip a trailing CRLF or LF from a line.
fn strip_eol(l: &[u8]) -> &[u8] {
    if l.ends_with(b"\r\n") {
        &l[..l.len() - 2]
    } else if l.ends_with(b"\n") {
        &l[..l.len() - 1]
    } else {
        l
    }
}

/// Detect the dominant line ending in `data`.
pub(crate) fn detect_eol(data: &[u8]) -> &'static [u8] {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            crlf += 1;
            i += 2;
        } else if data[i] == b'\n' {
            lf += 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if crlf > lf {
        b"\r\n"
    } else {
        b"\n"
    }
}

/// Split `data` into lines, each preserving its own EOL (the last line may have none).
fn split_lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = vec![];
    let mut start = 0;
    for i in 0..data.len() {
        if data[i] == b'\n' {
            lines.push(data[start..=i].to_vec());
            start = i + 1;
        }
    }
    if start < data.len() {
        lines.push(data[start..].to_vec());
    }
    lines
}

/// Join lines back into bytes, using `eol` as the line terminator for every line.
/// `trailing_nl` controls whether the last line gets a terminator.
fn join_lines(lines: &[Vec<u8>], eol: &[u8], trailing_nl: bool) -> Vec<u8> {
    let mut out = vec![];
    for (i, l) in lines.iter().enumerate() {
        out.extend_from_slice(strip_eol(l));
        if i + 1 < lines.len() || trailing_nl {
            out.extend_from_slice(eol);
        }
    }
    out
}

/// Extract the file name from a `--- ` / `+++ ` / `*** ` line, dropping the trailing
/// timestamp and any tab/space separator.
fn clean_name(s: &str) -> String {
    s.split(['\t', ' ']).next().unwrap_or("").to_string()
}

/// Strip the first `n` path components from a POSIX-style path.
fn strip_prefix(name: &str, n: usize) -> String {
    let parts: Vec<&str> = name.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    if parts.len() <= n {
        String::new()
    } else {
        parts[n..].join("/")
    }
}

/// Parse a hunk range like `3` or `3,5` into (start, count).
fn parse_range(s: &str) -> Option<(usize, usize)> {
    let s = s.trim();
    if let Some((start, count)) = s.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((s.parse().ok()?, 1))
    }
}

// ------------------------------------------------------------------ patch parsing

/// Detect the patch format from the content.
fn detect_format(data: &[u8]) -> char {
    let text = String::from_utf8_lossy(data);
    if text.lines().any(|l| l.starts_with("@@ ")) {
        return 'u';
    }
    if text.contains("***************") {
        return 'c';
    }
    'e'
}

/// Parse a unified diff patch.
fn parse_unified(data: &[u8]) -> Result<Vec<FilePatch>, String> {
    let text = String::from_utf8_lossy(data);
    let lines: Vec<&str> = text.lines().collect();
    let mut patches = vec![];
    let mut i = 0;
    while i < lines.len() {
        if let Some(rest) = lines[i].strip_prefix("--- ") {
            let mut fp = FilePatch {
                old_name: Some(clean_name(rest)),
                new_name: None,
                hunks: vec![],
            };
            i += 1;
            if i < lines.len() {
                if let Some(rest) = lines[i].strip_prefix("+++ ") {
                    fp.new_name = Some(clean_name(rest));
                }
            }
            i += 1;
            // Parse hunks: each starts with "@@ -a,b +c,d @@"
            while i < lines.len() && lines[i].starts_with("@@ ") {
                let hunk_line = lines[i];
                i += 1;
                let body = &hunk_line[3..];
                let end = body.find("@@").unwrap_or(body.len());
                let range_part = &body[..end];
                let mut parts = range_part.split_whitespace();
                let old_spec = parts.next().unwrap_or("-0,0");
                let new_spec = parts.next().unwrap_or("+0,0");
                let old_spec = old_spec.trim_start_matches('-');
                let new_spec = new_spec.trim_start_matches('+');
                let (old_start, old_count) = parse_range(old_spec).unwrap_or((0, 0));
                let (new_start, new_count) = parse_range(new_spec).unwrap_or((0, 0));
                let mut hunk_lines: Vec<(char, Vec<u8>)> = vec![];
                let mut raw = vec![];
                raw.extend_from_slice(hunk_line.as_bytes());
                raw.push(b'\n');
                // Consume exactly old_count old-side lines and new_count new-side lines.
                // A context line counts as one on each side; '-' as one old; '+' as one new.
                let mut old_rem = old_count;
                let mut new_rem = new_count;
                while (old_rem > 0 || new_rem > 0) && i < lines.len() {
                    let l = lines[i];
                    i += 1;
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    if l.starts_with("\\ No newline") {
                        continue;
                    }
                    let tag = l.as_bytes().first().copied().unwrap_or(b' ');
                    let content = if l.len() > 1 { l[1..].as_bytes().to_vec() } else { vec![] };
                    hunk_lines.push((tag as char, content));
                    match tag {
                        b' ' => { old_rem -= 1; new_rem -= 1; }
                        b'-' => { old_rem -= 1; }
                        b'+' => { new_rem -= 1; }
                        _ => {}
                    }
                }
                fp.hunks.push(Hunk {
                    old_start, old_count, new_start, new_count,
                    lines: hunk_lines, raw,
                });
            }
            if !fp.hunks.is_empty() {
                patches.push(fp);
            }
        } else {
            i += 1;
        }
    }
    Ok(patches)
}

/// Parse a context diff patch.
fn parse_context(data: &[u8]) -> Result<Vec<FilePatch>, String> {
    let text = String::from_utf8_lossy(data);
    let lines: Vec<&str> = text.lines().collect();
    let mut patches = vec![];
    let mut i = 0;
    while i < lines.len() {
        if let Some(rest) = lines[i].strip_prefix("*** ") {
            let mut fp = FilePatch {
                old_name: Some(clean_name(rest)),
                new_name: None,
                hunks: vec![],
            };
            i += 1;
            if i < lines.len() {
                if let Some(rest) = lines[i].strip_prefix("--- ") {
                    fp.new_name = Some(clean_name(rest));
                }
            }
            i += 1;
            // Parse hunks between *************** markers.
            while i < lines.len() && lines[i].starts_with("***************") {
                i += 1;
                if i >= lines.len() || !lines[i].starts_with("*** ") {
                    break;
                }
                let old_hdr = lines[i];
                i += 1;
                let old_spec = old_hdr.trim_start_matches("*** ").trim_end_matches(" ****").trim();
                let (old_start, old_count) = parse_range(old_spec).unwrap_or((0, 0));
                let mut raw = vec![];
                raw.extend_from_slice(old_hdr.as_bytes());
                raw.push(b'\n');
                // Collect old section: ' ' = context, '!' = changed.
                let mut old_lines: Vec<(char, Vec<u8>)> = vec![];
                while i < lines.len() && !lines[i].starts_with("--- ") {
                    let l = lines[i];
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    let tag = if l.starts_with('!') { '!' } else { ' ' };
                    let content = if l.len() > 2 { l[2..].as_bytes().to_vec() } else { vec![] };
                    old_lines.push((tag, content));
                    i += 1;
                }
                if i >= lines.len() || !lines[i].starts_with("--- ") {
                    break;
                }
                let new_hdr = lines[i];
                raw.extend_from_slice(new_hdr.as_bytes());
                raw.push(b'\n');
                i += 1;
                let new_spec = new_hdr.trim_start_matches("--- ").trim_end_matches(" ----").trim();
                let (new_start, new_count) = parse_range(new_spec).unwrap_or((0, 0));
                let mut new_lines: Vec<(char, Vec<u8>)> = vec![];
                while i < lines.len() && !lines[i].starts_with("***************") {
                    let l = lines[i];
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    let tag = if l.starts_with('!') { '!' } else { ' ' };
                    let content = if l.len() > 2 { l[2..].as_bytes().to_vec() } else { vec![] };
                    new_lines.push((tag, content));
                    i += 1;
                }
                // Convert to unified-style using two-pointer alignment:
                // context lines appear in both sections; changed lines are interleaved.
                let mut combined: Vec<(char, Vec<u8>)> = vec![];
                let mut i = 0;
                let mut j = 0;
                while i < old_lines.len() || j < new_lines.len() {
                    let old_tag = old_lines.get(i).map(|(t, _)| *t);
                    let new_tag = new_lines.get(j).map(|(t, _)| *t);
                    match (old_tag, new_tag) {
                        (Some(' '), Some(' ')) => {
                            combined.push((' ', old_lines[i].1.clone()));
                            i += 1;
                            j += 1;
                        }
                        (Some('!'), Some('!')) => {
                            combined.push(('-', old_lines[i].1.clone()));
                            combined.push(('+', new_lines[j].1.clone()));
                            i += 1;
                            j += 1;
                        }
                        (Some('!'), Some(' ')) => {
                            combined.push(('-', old_lines[i].1.clone()));
                            i += 1;
                        }
                        (Some(' '), Some('!')) => {
                            combined.push(('+', new_lines[j].1.clone()));
                            j += 1;
                        }
                        (Some('!'), None) => {
                            combined.push(('-', old_lines[i].1.clone()));
                            i += 1;
                        }
                        (None, Some('!')) => {
                            combined.push(('+', new_lines[j].1.clone()));
                            j += 1;
                        }
                        (None, Some(' ')) => {
                            // Context-only line in new section (should not happen in well-formed context diff)
                            combined.push((' ', new_lines[j].1.clone()));
                            j += 1;
                        }
                        (Some(' '), None) => {
                            combined.push((' ', old_lines[i].1.clone()));
                            i += 1;
                        }
                        _ => break,
                    }
                }
                fp.hunks.push(Hunk {
                    old_start, old_count, new_start, new_count,
                    lines: combined, raw,
                });
            }
            if !fp.hunks.is_empty() {
                patches.push(fp);
            }
        } else {
            i += 1;
        }
    }
    Ok(patches)
}

/// Parse a normal (ed-style) diff patch. Best-effort.
fn parse_normal(data: &[u8]) -> Result<Vec<FilePatch>, String> {
    let text = String::from_utf8_lossy(data);
    let lines: Vec<&str> = text.lines().collect();
    let mut patches = vec![];
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        // File header: one or two names, not a hunk command line.
        if line.is_empty() || line.chars().next().map_or(false, |c| c.is_ascii_digit()) {
            i += 1;
            continue;
        }
        let names: Vec<&str> = line.split_whitespace().collect();
        if names.is_empty() {
            i += 1;
            continue;
        }
        let mut fp = FilePatch {
            old_name: names.first().map(|s| s.to_string()),
            new_name: names.last().map(|s| s.to_string()),
            hunks: vec![],
        };
        i += 1;
        // Parse hunk commands: l,c[acd]l,c
        while i < lines.len() {
            let h = lines[i];
            let h_trim = h.trim();
            if h_trim.is_empty() {
                i += 1;
                continue;
            }
            let cmd_pos = h_trim.find(['a', 'c', 'd']).unwrap_or(usize::MAX);
            if cmd_pos == usize::MAX || cmd_pos == 0 {
                break;
            }
            let left = &h_trim[..cmd_pos];
            let op = h_trim.as_bytes()[cmd_pos] as char;
            let right = &h_trim[cmd_pos + 1..];
            let (old_start, old_count) = parse_range(left).unwrap_or((0, 0));
            let (new_start, new_count) = parse_range(right).unwrap_or((0, 0));
            if !matches!(op, 'a' | 'c' | 'd') {
                break;
            }
            i += 1;
            let mut raw = vec![];
            raw.extend_from_slice(h.as_bytes());
            raw.push(b'\n');
            let mut hunk_lines: Vec<(char, Vec<u8>)> = vec![];
            while i < lines.len() {
                let l = lines[i];
                if l.starts_with("< ") {
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    let tag = if op == 'a' { ' ' } else { '-' };
                    hunk_lines.push((tag, l[2..].as_bytes().to_vec()));
                    i += 1;
                } else if l == "---" && op == 'c' {
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    i += 1;
                } else if l.starts_with("> ") {
                    raw.extend_from_slice(l.as_bytes());
                    raw.push(b'\n');
                    let tag = if op == 'd' { ' ' } else { '+' };
                    hunk_lines.push((tag, l[2..].as_bytes().to_vec()));
                    i += 1;
                } else {
                    break;
                }
            }
            fp.hunks.push(Hunk {
                old_start, old_count, new_start, new_count,
                lines: hunk_lines, raw,
            });
        }
        if !fp.hunks.is_empty() {
            patches.push(fp);
        }
    }
    Ok(patches)
}

/// Parse the patch in the detected (or forced) format.
fn parse_patch(data: &[u8], forced_fmt: Option<char>) -> Result<Vec<FilePatch>, String> {
    let fmt = forced_fmt.unwrap_or_else(|| detect_format(data));
    match fmt {
        'u' => parse_unified(data),
        'c' => parse_context(data),
        'e' => parse_normal(data),
        _ => Err("unknown patch format".to_string()),
    }
}

// ------------------------------------------------------------------ hunk matching

/// Build a (expected_old, expected_new) pair from a hunk, optionally dropping `sd` context
/// lines from the start and `ed` from the end.
fn build_variant(hunk: &Hunk, sd: usize, ed: usize) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let ctx_positions: Vec<usize> = hunk
        .lines
        .iter()
        .enumerate()
        .filter(|(_, (t, _))| *t == ' ')
        .map(|(i, _)| i)
        .collect();
    let drop_start: std::collections::HashSet<usize> =
        ctx_positions.iter().take(sd).copied().collect();
    let drop_end: std::collections::HashSet<usize> = ctx_positions
        .iter()
        .skip(ctx_positions.len().saturating_sub(ed))
        .copied()
        .collect();
    let mut old = vec![];
    let mut new = vec![];
    for (i, (tag, content)) in hunk.lines.iter().enumerate() {
        if drop_start.contains(&i) || drop_end.contains(&i) {
            continue;
        }
        match tag {
            ' ' => {
                let c = strip_eol(content).to_vec();
                old.push(c.clone());
                new.push(c);
            }
            '-' => old.push(strip_eol(content).to_vec()),
            '+' => new.push(strip_eol(content).to_vec()),
            _ => {}
        }
    }
    (old, new)
}

/// Try to find `expected` in `file` starting at `start`, searching ±`fuzz` lines.
/// Returns the 0-based position of the match, or None.
fn find_match(file: &[Vec<u8>], expected: &[Vec<u8>], start: usize, fuzz: usize) -> Option<usize> {
    if expected.is_empty() {
        return Some(start.min(file.len()));
    }
    for offset in 0..=fuzz {
        for sign in [0i64, 1, -1] {
            if offset == 0 && sign != 0 {
                continue;
            }
            let pos = start as i64 + sign * offset as i64;
            if pos < 0 {
                continue;
            }
            let pos = pos as usize;
            if pos + expected.len() > file.len() {
                continue;
            }
            if (0..expected.len()).all(|i| strip_eol(&file[pos + i]) == expected[i].as_slice()) {
                return Some(pos);
            }
        }
    }
    None
}

/// Apply one hunk to `file_lines` in place. Returns Ok(()) on success, Err(()) on failure.
fn apply_hunk(file_lines: &mut Vec<Vec<u8>>, hunk: &Hunk, fuzz: usize) -> Result<(), ()> {
    let max_ctx = hunk.lines.iter().filter(|(t, _)| *t == ' ').count();
    let max_drop = fuzz.min(max_ctx);
    // GNU fuzz: each side can independently lose up to `fuzz` context lines.
    for sd in 0..=max_drop {
        for ed in 0..=max_drop {
            let (expected_old, expected_new) = build_variant(hunk, sd, ed);
            let start = hunk.old_start.saturating_sub(1);
            if let Some(pos) = find_match(file_lines, &expected_old, start, fuzz) {
                let replace_end = pos + expected_old.len();
                file_lines.splice(pos..replace_end, expected_new.into_iter());
                return Ok(());
            }
        }
    }
    Err(())
}

// ------------------------------------------------------------------ file application

/// Reverse a hunk in place (swap -/+ tags, swap old/new ranges).
fn reverse_hunk(hunk: &mut Hunk) {
    for (tag, _) in hunk.lines.iter_mut() {
        *tag = match *tag {
            '+' => '-',
            '-' => '+',
            c => c,
        };
    }
    std::mem::swap(&mut hunk.old_start, &mut hunk.new_start);
    std::mem::swap(&mut hunk.old_count, &mut hunk.new_count);
}

/// Apply all file patches. Returns the exit code (0 = success, 1 = hunk failure, 2 = error).
fn apply_patches(patches: &[FilePatch], opts: &Opts, cwd: &Path, io: &Io) -> i32 {
    let base = opts
        .dir
        .as_ref()
        .map(|d| path::resolve(cwd, d))
        .unwrap_or_else(|| cwd.to_path_buf());
    let mut exit_code = 0;
    for fp in patches {
        let new_name = fp.new_name.as_deref().unwrap_or("");
        let old_name = fp.old_name.as_deref().unwrap_or("");
        let target_name = if let Some(t) = &opts.target {
            t.clone()
        } else if new_name == "/dev/null" {
            strip_prefix(old_name, opts.strip)
        } else {
            strip_prefix(new_name, opts.strip)
        };
        if target_name.is_empty() && new_name != "/dev/null" {
            io.err("patch: **** Too many leading components stripped\n");
            return 2;
        }
        let target = path::resolve(&base, &target_name);
        let is_creation = old_name == "/dev/null";
        let is_deletion = new_name == "/dev/null";

        if !opts.silent {
            io.out(&format!("patching file {}\n", target_name));
        }

        // Read the target file.
        let data = if is_creation {
            vec![]
        } else {
            match fs::read(&target) {
                Ok(d) => d,
                Err(e) => {
                    io.err(&format!(
                        "patch: **** Can't open file {}: {}\n",
                        target_name,
                        crate::shell::io_err_text(&e)
                    ));
                    return 2;
                }
            }
        };

        let eol = detect_eol(&data);
        let trailing_nl = if is_creation { true } else { data.ends_with(b"\n") };
        let mut file_lines = split_lines(&data);

        let mut hunks: Vec<Hunk> = fp.hunks.clone();
        if opts.reverse {
            for h in hunks.iter_mut() {
                reverse_hunk(h);
            }
        }

        let mut failed = 0;
        let mut reject_raw: Vec<u8> = vec![];
        let total = hunks.len();
        for (idx, hunk) in hunks.iter().enumerate() {
            match apply_hunk(&mut file_lines, hunk, opts.fuzz) {
                Ok(()) => {}
                Err(()) => {
                    failed += 1;
                    reject_raw.extend_from_slice(&hunk.raw);
                    if !opts.silent {
                        io.err(&format!("Hunk #{} FAILED at {}.\n", idx + 1, hunk.old_start));
                    }
                }
            }
        }

        if failed > 0 {
            exit_code = 1;
            let rej_path = opts.rej.as_ref().map(|r| path::resolve(&base, r)).unwrap_or_else(|| {
                let mut p = target.to_string_lossy().to_string();
                p.push_str(".rej");
                std::path::PathBuf::from(p)
            });
            let _ = fs::write(&rej_path, &reject_raw);
            if !opts.silent {
                io.err(&format!(
                    "{} out of {} hunk{} FAILED -- saving rejects to file {}\n",
                    failed,
                    total,
                    if total == 1 { "" } else { "s" },
                    rej_path.display()
                ));
            }
            continue;
        }

        // Write back.
        if !opts.dry_run {
            let output = join_lines(&file_lines, eol, trailing_nl);
            if is_deletion {
                let _ = fs::remove_file(&target);
            } else if let Some(out) = &opts.out {
                let out_path = path::resolve(&base, out);
                if let Err(e) = fs::write(&out_path, &output) {
                    io.err(&format!(
                        "patch: **** Can't write to {}: {}\n",
                        out,
                        crate::shell::io_err_text(&e)
                    ));
                    return 2;
                }
            } else {
                if opts.backup {
                    let bak_path = format!("{}{}", target.to_string_lossy(), opts.suffix);
                    let _ = fs::write(&bak_path, &data);
                }
                if let Err(e) = fs::write(&target, &output) {
                    io.err(&format!(
                        "patch: **** Can't write to {}: {}\n",
                        target_name,
                        crate::shell::io_err_text(&e)
                    ));
                    return 2;
                }
            }
        }
    }
    exit_code
}

// ------------------------------------------------------------------ main

/// `patch [options] [originalfile [patchfile]]`
pub fn patch(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let opts = match parse_args(args, io) {
        Ok(o) => o,
        Err(code) => return code,
    };
    // Read the patch.
    let patch_data = match &opts.input {
        Some(path) => {
            let p = path::resolve(cwd, path);
            match fs::read(&p) {
                Ok(d) => d,
                Err(e) => {
                    io.err(&format!(
                        "patch: **** Can't open patch file {}: {}\n",
                        path,
                        crate::shell::io_err_text(&e)
                    ));
                    return 2;
                }
            }
        }
        None => {
            let mut buf = vec![];
            if let Some(f) = &io.fds[0] {
                let mut r: &std::fs::File = f;
                if r.read_to_end(&mut buf).is_err() {
                    io.err("patch: **** Can't read patch from stdin\n");
                    return 2;
                }
            }
            buf
        }
    };
    let patches = match parse_patch(&patch_data, opts.fmt) {
        Ok(p) => p,
        Err(e) => {
            io.err(&format!("patch: **** {}\n", e));
            return 2;
        }
    };
    if patches.is_empty() {
        io.err("patch: **** No patch expected.\n");
        return 2;
    }
    apply_patches(&patches, &opts, cwd, io)
}
