//! Self-written `md5sum` / `sha256sum` (GNU output format, `-c` check mode).
//! Replaces the uutils versions, which pull in a large checksum framework (dozens of CRC
//! tables, BLAKE2/3, SHA-3, SM3) that flash-sh never uses.
use crate::shell::Io;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub enum Algo {
    Md5,
    Sha256,
}

impl Algo {
    fn name(self) -> &'static str {
        match self {
            Algo::Md5 => "md5sum",
            Algo::Sha256 => "sha256sum",
        }
    }
    fn hex_len(self) -> usize {
        match self {
            Algo::Md5 => 32,
            Algo::Sha256 => 64,
        }
    }
}

fn hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

#[inline(never)]
fn digest(algo: Algo, r: &mut dyn Read) -> std::io::Result<String> {
    use md5::Digest;
    let mut buf = vec![0u8; 256 * 1024];
    match algo {
        Algo::Md5 => {
            let mut h = md5::Md5::new();
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(hex(&h.finalize()))
        }
        Algo::Sha256 => {
            let mut h = sha2::Sha256::new();
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(hex(&h.finalize()))
        }
    }
}

fn is_dev_stdin(p: &str) -> bool {
    matches!(p, "-" | "/dev/stdin" | "/dev/fd/0")
}

struct Ctx<'a> {
    io: &'a Io,
    cwd: PathBuf,
    algo: Algo,
}

impl Ctx<'_> {
    #[inline(never)]
    fn errf(&self, args: std::fmt::Arguments<'_>) {
        self.io.errf(format_args!("{}: {}\n", self.algo.name(), args));
    }
    fn hash_operand_kind(&self, name: &str) -> Result<String, (bool, String)> {
        if is_dev_stdin(name) {
            return match self.io.fds[0].as_deref() {
                Some(f) => {
                    let mut f = f;
                    digest(self.algo, &mut f).map_err(|e| (false, crate::shell::io_err_text(&e)))
                }
                None => Err((false, "Bad file descriptor".into())),
            };
        }
        let p = crate::path::resolve(&self.cwd, name);
        if Path::new(&p).is_dir() {
            return Err((false, "Is a directory".into()));
        }
        let mut f = std::fs::File::open(&p)
            .map_err(|e| (e.kind() == std::io::ErrorKind::NotFound, crate::shell::io_err_text(&e)))?;
        digest(self.algo, &mut f).map_err(|e| (false, crate::shell::io_err_text(&e)))
    }
    fn hash_operand(&self, name: &str) -> Result<String, String> {
        self.hash_operand_kind(name).map_err(|(_, e)| e)
    }
}

fn needs_escape(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\\' | b'\n' | b'\r'))
}

fn escape_name(s: &str, lead_slash: bool) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    if lead_slash {
        out.push('\\');
    }
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_name(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

#[inline(never)]
pub fn run(algo: Algo, args: Vec<String>, io: &Io, cwd: PathBuf) -> i32 {
    let ctx = Ctx { io, cwd, algo };
    let (mut check, mut quiet, mut status, mut binary, mut binary_set, mut tag, mut zero) =
        (false, false, false, false, false, false, false);
    let (mut warn, mut strict, mut ignore_missing) = (false, false, false);
    let mut files = vec![];
    let mut opts_done = false;
    for a in &args {
        if opts_done || !a.starts_with('-') || a == "-" {
            files.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => opts_done = true,
            "-c" | "--check" => check = true,
            "--quiet" => quiet = true,
            "--status" => status = true,
            "-b" | "--binary" => { binary = true; binary_set = true; }
            "-t" | "--text" => { binary = false; binary_set = true; }
            "--tag" => tag = true,
            "-z" | "--zero" => zero = true,
            "-w" | "--warn" => warn = true,
            "--strict" => strict = true,
            "--ignore-missing" => ignore_missing = true,
            s if !s.starts_with("--") => {
                for c in s[1..].chars() {
                    match c {
                        'c' => check = true,
                        'b' => { binary = true; binary_set = true; }
                        't' => { binary = false; binary_set = true; }
                        'w' => warn = true,
                        'z' => zero = true,
                        _ => {
                            crate::applets::err_invalid_opt(io, algo.name(), c);
                            return 1;
                        }
                    }
                }
            }
            _ => {
                crate::applets::err_unrec_opt(io, algo.name(), a);
                return 1;
            }
        }
    }
    if check {
        let bad_msg = if binary_set {
            Some("the --binary and --text options are meaningless when verifying checksums")
        } else if zero {
            Some("the --zero option is not supported when verifying checksums")
        } else if tag {
            Some("the --tag option is meaningless when verifying checksums")
        } else {
            None
        };
        if let Some(m) = bad_msg {
            ctx.errf(format_args!("{}", m));
            return 1;
        }
    } else {
        for (flag, opt) in [
            (quiet, "--quiet"),
            (status, "--status"),
            (strict, "--strict"),
            (ignore_missing, "--ignore-missing"),
            (warn, "--warn"),
        ] {
            if flag {
                ctx.errf(format_args!("the {} option is meaningful only when verifying checksums", opt));
                return 1;
            }
        }
        if tag && binary_set && !binary {
            ctx.errf(format_args!("--tag does not support --text mode"));
            return 1;
        }
    }
    if files.is_empty() {
        files.push("-".into());
    }
    let out_fd = match io.fds[1].clone() {
        Some(f) => f,
        None => return 1,
    };
    let mut out = std::io::BufWriter::new(&*out_fd);
    let mut st = 0;
    let algo_upper = match algo {
        Algo::Md5 => "MD5",
        Algo::Sha256 => "SHA256",
    };
    if !check {
        let eol: &[u8] = if zero { b"\0" } else { b"\n" };
        for f in &files {
            match ctx.hash_operand(f) {
                Ok(h) => {
                    let esc = !zero && needs_escape(f);
                    let esc_s;
                    let (lead, disp) = if esc {
                        esc_s = escape_name(f, false);
                        ("\\", esc_s.as_str())
                    } else {
                        ("", f.as_str())
                    };
                    if tag {
                        let _ = write!(out, "{}{} ({}) = {}", lead, algo_upper, disp, h);
                    } else {
                        let _ = write!(out, "{}{} {}{}", lead, h, if binary { '*' } else { ' ' }, disp);
                    }
                    let _ = out.write_all(eol);
                }
                Err(e) => {
                    let _ = out.flush();
                    ctx.errf(format_args!("{}: {}", f, e));
                    st = 1;
                }
            }
        }
        return match out.flush() {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 141,
            _ => st,
        };
    }
    // --check
    let n = algo.hex_len();
    let tag_prefix = format!("{} (", algo_upper);
    let mut overall_fail = false;
    for list in &files {
        let mut text = String::new();
        let r = if is_dev_stdin(list) {
            match io.fds[0].as_deref() {
                Some(f) => {
                    let mut f = f;
                    f.read_to_string(&mut text).map(|_| ())
                }
                None => Ok(()),
            }
        } else {
            std::fs::read_to_string(crate::path::resolve(&ctx.cwd, list)).map(|t| text = t)
        };
        if let Err(e) = r {
            ctx.errf(format_args!("{}: {}", list, crate::shell::io_err_text(&e)));
            overall_fail = true;
            continue;
        }
        let disp_list = if list == "-" { "standard input" } else { list.as_str() };
        let (mut bad, mut unreadable, mut improper, mut verified, mut valid_lines) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        for (idx, line) in text.lines().enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (escaped, rest) = match trimmed.strip_prefix('\\') {
                Some(r) => (true, r),
                None => (false, trimmed),
            };
            let parsed: Option<(String, &str)> = if let Some(after) = rest.strip_prefix(&tag_prefix) {
                after.rsplit_once(") = ").and_then(|(raw_name, hex_part)| {
                    if hex_part.len() == n && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        Some((hex_part.to_ascii_lowercase(), raw_name))
                    } else {
                        None
                    }
                })
            } else if rest.len() > n + 2
                && rest.as_bytes()[..n].iter().all(|b| b.is_ascii_hexdigit())
                && rest.as_bytes()[n] == b' '
                && matches!(rest.as_bytes()[n + 1], b' ' | b'*')
            {
                Some((rest[..n].to_ascii_lowercase(), &rest[n + 2..]))
            } else {
                None
            };
            let Some((want, real_name)) = parsed.and_then(|(want, raw_name)| {
                let real = if escaped { unescape_name(raw_name)? } else { raw_name.to_string() };
                Some((want, real))
            }) else {
                improper += 1;
                if warn && !status {
                    ctx.errf(format_args!("{}: {}: improperly formatted {} checksum line", disp_list, idx + 1, algo_upper));
                }
                continue;
            };
            valid_lines += 1;
            let esc_disp;
            let disp_name = if needs_escape(&real_name) {
                esc_disp = escape_name(&real_name, true);
                esc_disp.as_str()
            } else {
                real_name.as_str()
            };
            match ctx.hash_operand_kind(&real_name) {
                Ok(h) if h == want => {
                    verified += 1;
                    if !quiet && !status {
                        let _ = writeln!(out, "{}: OK", disp_name);
                    }
                }
                Ok(_) => {
                    verified += 1;
                    bad += 1;
                    if !status {
                        let _ = writeln!(out, "{}: FAILED", disp_name);
                    }
                }
                Err((not_found, e)) => {
                    if ignore_missing && not_found {
                        continue;
                    }
                    unreadable += 1;
                    let _ = out.flush();
                    ctx.errf(format_args!("{}: {}", disp_name, e));
                    if !status {
                        let _ = writeln!(out, "{}: FAILED open or read", disp_name);
                    }
                }
            }
        }
        let _ = out.flush();
        if valid_lines == 0 {
            ctx.errf(format_args!("{}: no properly formatted checksum lines found", disp_list));
            overall_fail = true;
            continue;
        }
        if !status {
            if improper > 0 && !warn {
                ctx.errf(format_args!("WARNING: {} line{} improperly formatted", improper, if improper == 1 { " is" } else { "s are" }));
            }
            if unreadable > 0 {
                ctx.errf(format_args!("WARNING: {} listed file{} could not be read", unreadable, if unreadable == 1 { "" } else { "s" }));
            }
            if bad > 0 {
                ctx.errf(format_args!("WARNING: {} computed checksum{} did NOT match", bad, if bad == 1 { "" } else { "s" }));
            }
        }
        if ignore_missing && verified == 0 && unreadable == 0 {
            if !status {
                ctx.errf(format_args!("{}: no file was verified", disp_list));
            }
            overall_fail = true;
        }
        if bad > 0 || unreadable > 0 || (strict && improper > 0) {
            overall_fail = true;
        }
    }
    if overall_fail { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_unescape_filenames() {
        assert!(!needs_escape("plain/file.txt"));
        assert!(needs_escape("a\\b"));
        assert!(needs_escape("a\nb"));
        assert!(needs_escape("a\rb"));
        assert_eq!(escape_name("a\\b\nc\rd", false), "a\\\\b\\nc\\rd");
        assert_eq!(escape_name("a\\b\nc\rd", true), "\\a\\\\b\\nc\\rd");
        assert_eq!(unescape_name("a\\\\b\\nc\\rd").as_deref(), Some("a\\b\nc\rd"));
        assert_eq!(unescape_name("bad\\x"), None);
        assert_eq!(unescape_name("trail\\"), None);
    }
}
