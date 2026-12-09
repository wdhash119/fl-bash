//! `gzip`, `gunzip`, `zcat` — built on `super::deflate`.
//!
//! Contract: GNU gzip argument handling (`-1`..`-9`, `-n`, `-c`, `-f`, `-v`, `-q`, `-t`, `-S`),
//! in-place replacement of `<name>` with `<name>.gz`, refusing to clobber an existing file
//! without `-f`, and `zcat`/`gunzip -c` writing to stdout.
use crate::applets::deflate::{crc32, deflate_with, gzip_unwrap, gzip_wrap, inflate_member};
use crate::path;
use crate::shell::Io;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------ helpers

/// Strip a known compression suffix (.gz / .z / .tgz) from a filename.
fn strip_suffix(name: &str) -> (&str, Option<&str>) {
    for suf in [".gz", ".z", ".tgz"] {
        if let Some(base) = name.strip_suffix(suf) {
            if !base.is_empty() {
                return (base, Some(suf));
            }
        }
    }
    (name, None)
}

/// Map a .gz filename to its decompressed target: .gz/.z -> base, .tgz -> .tar.
fn decompress_target(name: &str) -> PathBuf {
    if let Some(base) = name.strip_suffix(".tgz") {
        PathBuf::from(format!("{}.tar", base))
    } else if let Some(base) = name.strip_suffix(".gz") {
        PathBuf::from(base)
    } else if let Some(base) = name.strip_suffix(".z") {
        PathBuf::from(base)
    } else {
        PathBuf::from(format!("{}.out", name))
    }
}

/// GNU gzip's ratio: (1 - deflated/uncompressed) * 100, one decimal.
/// Note: GNU uses the *deflated* size (without gzip header/trailer), not the total .gz size.
fn format_ratio(deflated: usize, uncompressed: usize) -> String {
    if uncompressed == 0 {
        return "  N/A".to_string();
    }
    let ratio = (1.0 - deflated as f64 / uncompressed as f64) * 100.0;
    format!("{:.1}", ratio)
}

/// Parse one gzip member starting at `pos`. Returns (header_len, deflated_len,
/// crc32, isize, fname). `None` if the magic/CM don't match.
fn parse_member(data: &[u8], pos: usize) -> Option<(usize, usize, u32, u32, Option<String>)> {
    if pos + 18 > data.len() {
        return None;
    }
    if data[pos] != 0x1f || data[pos + 1] != 0x8b || data[pos + 2] != 8 {
        return None;
    }
    let flg = data[pos + 3];
    let mut hlen = 10usize; // fixed gzip header: magic(2)+CM(1)+FLG(1)+MTIME(4)+XFL(1)+OS(1)
    if flg & 4 != 0 {
        if pos + hlen + 2 > data.len() { return None; }
        let xlen = u16::from_le_bytes([data[pos + hlen], data[pos + hlen + 1]]) as usize;
        hlen += 2 + xlen;
    }
    let mut fname = None;
    if flg & 8 != 0 {
        let start = pos + hlen;
        let mut end = start;
        while end < data.len() && data[end] != 0 { end += 1; }
        if end >= data.len() { return None; }
        fname = Some(String::from_utf8_lossy(&data[start..end]).into_owned());
        hlen = end + 1 - pos;
    }
    if flg & 16 != 0 {
        let start = pos + hlen;
        let mut end = start;
        while end < data.len() && data[end] != 0 { end += 1; }
        if end >= data.len() { return None; }
        hlen = end + 1 - pos;
    }
    if flg & 2 != 0 { hlen += 2; }
    Some((hlen, 0, 0, 0, fname)) // deflated_len/crc/isize filled by caller after inflate
}

/// Read all of stdin into a Vec.
pub(crate) fn read_stdin(io: &Io) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(f) = &io.fds[0] {
        let mut r: &std::fs::File = f;
        let _ = r.read_to_end(&mut buf);
    }
    buf
}

/// Write bytes to stdout through Io. Returns 0 or 141 (SIGPIPE).
fn write_stdout(io: &Io, data: &[u8]) -> i32 {
    if io.write(1, data) { 0 } else { 141 }
}

// ------------------------------------------------------------------ option parsing

struct Opts {
    level: u8,
    stdout: bool,
    decompress: bool,
    force: bool,
    keep: bool,
    verbose: bool,
    quiet: bool,
    no_name: bool,
    test: bool,
    list: bool,
    suffix: String,
    files: Vec<String>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            level: 6, stdout: false, decompress: false, force: false, keep: false,
            verbose: false, quiet: false, no_name: false, test: false,
            list: false, suffix: ".gz".into(), files: vec![],
        }
    }
}

/// Parse gzip/gunzip/zcat arguments. Returns None if --help/--version was handled.
fn parse_args(args: &[String], io: &Io, is_gunzip: bool) -> Result<Opts, i32> {
    let mut o = Opts::default();
    if is_gunzip {
        o.suffix = ".gz".into();
    }
    let mut i = 0;
    let mut no_more_opts = false;
    while i < args.len() {
        let a = &args[i];
        if no_more_opts {
            o.files.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--" {
            no_more_opts = true;
            i += 1;
            continue;
        }
        if a == "--help" {
            io.out("Usage: gzip [-acdfhll-nnttvq1-9S SUFFIX] [FILE ...]\n");
            return Err(0);
        }
        if a == "--version" {
            io.out("gzip (flash-sh)\n");
            return Err(0);
        }
        if a == "--fast" { o.level = 1; i += 1; continue; }
        if a == "--best" { o.level = 9; i += 1; continue; }
        if a == "--stdout" || a == "--to-stdout" { o.stdout = true; i += 1; continue; }
        if a == "--keep" { o.keep = true; i += 1; continue; }
        if a == "--force" { o.force = true; i += 1; continue; }
        if a == "--decompress" || a == "--uncompress" { o.decompress = true; i += 1; continue; }
        if a == "--verbose" { o.verbose = true; i += 1; continue; }
        if a == "--quiet" { o.quiet = true; i += 1; continue; }
        if a == "--no-name" { o.no_name = true; i += 1; continue; }
        if a == "--test" { o.test = true; i += 1; continue; }
        if a == "--list" { o.list = true; i += 1; continue; }
        if a.starts_with("--") {
            io.err(&format!("gzip: unrecognized option '{}'\n", a));
            // gzip exits 1 for a bad option, 0 only after --help/--version
            return Err(1);
        }
        if a.starts_with('-') && a.len() > 1 {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut ci = 0;
            while ci < chars.len() {
                match chars[ci] {
                    '1'..='9' => { o.level = chars[ci] as u8 - b'0'; ci += 1; }
                    'c' => { o.stdout = true; ci += 1; }
                    'd' => { o.decompress = true; ci += 1; }
                    'f' => { o.force = true; ci += 1; }
                    'k' => { o.keep = true; ci += 1; }
                    'v' => { o.verbose = true; ci += 1; }
                    'q' => { o.quiet = true; ci += 1; }
                    'n' => { o.no_name = true; ci += 1; }
                    't' => { o.test = true; ci += 1; }
                    'l' => { o.list = true; ci += 1; }
                    'S' => {
                        ci += 1;
                        if ci < chars.len() {
                            o.suffix = chars[ci..].iter().collect();
                            ci = chars.len();
                        } else if i + 1 < args.len() {
                            o.suffix = args[i + 1].clone();
                            i += 1;
                            ci = chars.len();
                        } else {
                            io.err("gzip: -S requires an argument\n");
                            return Err(1);
                        }
                    }
                    'h' | '?' => {
                        io.out("Usage: gzip [-acdfhll-nnttvq1-9S SUFFIX] [FILE ...]\n");
                        return Err(0);
                    }
                    c => {
                        io.err(&format!("gzip: unrecognized option '-{}'\n", c));
                        return Err(1);
                    }
                }
            }
            i += 1;
            continue;
        }
        o.files.push(a.clone());
        i += 1;
    }
    Ok(o)
}

/// `gzip -l` / `gunzip -l`: list member info for each file (or stdin).
fn list_gzip_files(files: &[String], io: &Io, cwd: &Path, verbose: bool) -> i32 {
    // GNU's two table shapes; the data rows are formatted to land in these columns
    let header = |io: &Io, verbose: bool| {
        if verbose {
            io.out("method  crc     date  time           compressed        uncompressed  ratio uncompressed_name\n");
        } else {
            io.out("         compressed        uncompressed  ratio uncompressed_name\n");
        }
    };
    let mut printed_header = false;
    let mut status = 0;
    let mut listed: Vec<Vec<u8>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    // a member with MTIME == 0 is listed with the file's own modification time
    let mut fmtime: Vec<i64> = Vec::new();
    if files.is_empty() {
        listed.push(read_stdin(io));
        names.push("(stdin)".into());
        fmtime.push(0);
    } else {
        for f in files {
            let src = path::resolve(cwd, f);
            match fs::read(&src) {
                Ok(d) => {
                    let mt = fs::metadata(&src)
                        .and_then(|m| m.modified())
                        .map(|t| {
                            t.duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0)
                        })
                        .unwrap_or(0);
                    listed.push(d);
                    names.push(strip_gz_suffix(f));
                    fmtime.push(mt);
                }
                Err(e) => {
                    io.err(&format!("gzip: {}: {}\n", f, crate::shell::io_err_text(&e)));
                    status = 1;
                }
            }
        }
    }
    let mut tcomp = 0usize;
    let mut tuncomp = 0usize;
    let mut tpayload = 0usize;
    let mut members = 0usize;
    for ((data, name), file_mt) in listed.iter().zip(names.iter()).zip(fmtime.iter()) {
        if data.is_empty() {
            io.err(&format!("gzip: {name}: unexpected end of file\n"));
            continue;
        }
        if !data.starts_with(&[0x1f, 0x8b]) {
            io.err(&format!("gzip: {name}: not in gzip format\n"));
            status = 1;
            continue;
        }
        if !printed_header {
            header(io, verbose);
            printed_header = true;
        }
        let mut pos = 0usize;
        while pos + 18 <= data.len()
            && data[pos] == 0x1f
            && data[pos + 1] == 0x8b
            && data[pos + 2] == 8
        {
            let (hlen, _, _, _, fname) = match parse_member(data, pos) {
                Some(v) => v,
                None => break,
            };
            // MTIME drives the -lv date column; 0 means "use the file's own time"
            let mtime = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
            let deflate_start = pos + hlen;
            let (_, consumed) = match inflate_member(&data[deflate_start..], None) {
                Some(v) => v,
                None => {
                    status = 1;
                    break;
                }
            };
            let trailer = deflate_start + consumed;
            if trailer + 8 > data.len() {
                status = 1;
                break;
            }
            let crc = u32::from_le_bytes(data[trailer..trailer + 4].try_into().unwrap());
            let isize_ =
                u32::from_le_bytes(data[trailer + 4..trailer + 8].try_into().unwrap()) as usize;
            let member_end = trailer + 8;
            let comp_len = member_end - pos;
            tcomp += comp_len;
            tuncomp += isize_;
            tpayload += consumed;
            members += 1;
            // the ratio is "percent saved" over the deflate payload alone, which is
            // why small files show a negative ratio here too
            let ratio = if isize_ == 0 {
                0.0f64
            } else {
                100.0 * (isize_ as f64 - consumed as f64) / isize_ as f64
            };
            // -l names the member after the operand, not after the stored FNAME,
            // which only matters when choosing an output name while decompressing
            let shown = name.clone();
            let _ = fname;
            if verbose {
                let when = format_list_time(mtime as i64, *file_mt);
                io.out(&format!(
                    "defla {crc:08x} {when}{:>20}{:>20} {:>5.1}% {}\n",
                    comp_len, isize_, ratio, shown
                ));
            } else {
                io.out(&format!(
                    "{:>19}{:>20} {:>5.1}% {}\n",
                    comp_len, isize_, ratio, shown
                ));
            }
            pos = member_end;
        }
    }
    if members > 1 {
        // the totals row assumes gzip's own fixed 24-byte overhead instead of the
        // sum of the real headers, which is what gzip -l prints
        let _ = tpayload;
        let ratio = if tuncomp == 0 {
            0.0f64
        } else {
            100.0 * (tuncomp as f64 - (tcomp as f64 - 24.0)) / tuncomp as f64
        };
        if verbose {
            io.out(&format!(
                "{:>27}{:>20}{:>20} {:>5.1}% (totals)\n",
                "", tcomp, tuncomp, ratio
            ));
        } else {
            io.out(&format!(
                "{:>19}{:>20} {:>5.1}% (totals)\n",
                tcomp, tuncomp, ratio
            ));
        }
    }
    status
}

/// Drop a gzip suffix the way gzip's own output-name logic does.
fn strip_gz_suffix(name: &str) -> String {
    // gzip keeps the operand's directory part and only drops the suffix
    let base = name;
    for suf in [".tar.gz", ".tgz", ".gz", ".z", ".Z"] {
        if base.len() > suf.len() && base.ends_with(suf) {
            return if suf == ".tar.gz" || suf == ".tgz" {
                format!("{}.tar", &base[..base.len() - suf.len()])
            } else {
                base[..base.len() - suf.len()].to_string()
            };
        }
    }
    base.to_string()
}

/// Format a member's MTIME as gzip -lv's "Mon DD HH:MM", in local time.
fn format_list_time(mtime: i64, file_mtime: i64) -> String {
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = if mtime != 0 { mtime } else { file_mtime };
    let (east, _) = crate::applets::sys_ops::local_tz_offset();
    let t = secs + east;
    let days = t.div_euclid(86400);
    let (y, m, d) = crate::applets::sys_ops::civil_from_days(days);
    let rem = t.rem_euclid(86400);
    let _ = y;
    format!("{:>3} {:>2} {:02}:{:02}", MON[(m as usize - 1) % 12], d, rem / 3600, (rem % 3600) / 60)
}

// ------------------------------------------------------------------ gzip

pub fn gzip(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let o = match parse_args(args, io, false) {
        Ok(o) => o,
        Err(rc) => return rc,
    };
    // gzip -d == gunzip
    if o.decompress {
        return gunzip(args, io, cwd);
    }
    if o.list {
        return list_gzip_files(&o.files, io, cwd, o.verbose);
    }
    // max_chain: level 1 searches fewer candidates (faster), 2..9 full budget.
    let max_chain: usize = if o.level <= 1 { 32 } else { 128 };

    if o.files.is_empty() {
        // stdin -> stdout
        let data = read_stdin(io);
        let gz = gzip_wrap(&data, 0, None);
        return write_stdout(io, &gz);
    }

    let mut status = 0;
    for f in &o.files {
        let src = path::resolve(cwd, f);
        let dst = if o.stdout || o.test {
            None
        } else {
            let lossy = src.to_string_lossy();
            let (base, existing_suf) = strip_suffix(&lossy);
            if let Some(suf) = existing_suf {
                if !o.force {
                    // Input already has a compression suffix: unchanged.
                    if !o.quiet {
                        io.err(&format!("gzip: {} already has {} suffix -- unchanged\n", f, suf));
                    }
                    continue;
                }
            }
            let target = PathBuf::from(format!("{}.{}", base, o.suffix.trim_start_matches('.')));
            if target.exists() && !o.force {
                io.err(&format!("gzip: {} already exists; {} not replaced\n", target.display(), f));
                status = 1;
                continue;
            }
            Some(target)
        };
        let data = match fs::read(&src) {
            Ok(d) => d,
            Err(e) => {
                io.err(&format!("gzip: {}: {}\n", f, crate::shell::io_err_text(&e)));
                status = 1;
                continue;
            }
        };
        let name: Option<Vec<u8>> = if o.no_name { None } else { src.file_name().map(|s| s.to_string_lossy().into_owned().into_bytes()) };
        let mtime = if o.no_name { 0 } else { file_mtime(&src) };
        let raw = deflate_with(&data, max_chain);
        let gz = gzip_wrap_raw(&data, &raw, mtime, name.as_deref());
        if o.stdout {
            if write_stdout(io, &gz) != 0 {
                return 141;
            }
            continue;
        }
        if o.test {
            continue;
        }
        let dst = dst.unwrap();
        if let Err(e) = fs::write(&dst, &gz) {
            io.err(&format!("gzip: {}: {}\n", dst.display(), crate::shell::io_err_text(&e)));
            status = 1;
            continue;
        }
        if !o.quiet {
            if o.verbose {
                let ratio = format_ratio(raw.len(), data.len());
                io.out(&format!("{}:\t{}% -- replaced with {}\n", f, ratio, dst.display()));
            }
        }
        if !o.keep {
            let _ = fs::remove_file(&src);
        }
    }
    status
}

/// Like gzip_wrap but takes pre-computed deflated bytes (avoids recompressing for -v ratio).
fn gzip_wrap_raw(data: &[u8], raw: &[u8], mtime: u64, name: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 32);
    out.extend_from_slice(&[0x1f, 0x8b, 8]);
    let mut flg = 0u8;
    if name.is_some() { flg |= 8; }
    out.push(flg);
    out.extend_from_slice(&(mtime as u32).to_le_bytes());
    out.push(2);
    out.push(3);
    if let Some(n) = name {
        out.extend_from_slice(n);
        out.push(0);
    }
    out.extend_from_slice(raw);
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&((data.len() as u64) as u32).to_le_bytes());
    out
}

fn file_mtime(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .map(|t| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

// ------------------------------------------------------------------ gunzip

pub fn gunzip(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut o = match parse_args(args, io, true) {
        Ok(o) => o,
        Err(rc) => return rc,
    };
    o.decompress = true;
    if o.list {
        return list_gzip_files(&o.files, io, cwd, o.verbose);
    }

    if o.files.is_empty() {
        let data = read_stdin(io);
        if data.is_empty() {
            // an empty input is reported but is not an error for gzip
            io.err("gzip: stdin: unexpected end of file\n");
            return 0;
        }
        match gzip_unwrap(&data) {
            Some((out, _)) => write_stdout(io, &out),
            None => {
                io.err("gzip: stdin: not in gzip format\n");
                1
            }
        }
    } else {
        let mut status = 0;
        for f in &o.files {
            let src = path::resolve(cwd, f);
            let dst = decompress_target(&src.to_string_lossy());
            let data = match fs::read(&src) {
                Ok(d) => d,
                Err(e) => {
                    io.err(&format!("gzip: {}: {}\n", f, crate::shell::io_err_text(&e)));
                    status = 1;
                    continue;
                }
            };
            if data.is_empty() {
                io.err(&format!("gzip: {}: unexpected end of file\n", f));
                continue;
            }
            match gzip_unwrap(&data) {
                None => {
                    // Distinguish "not gzip" from "CRC error" by checking the magic.
                    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
                        io.err(&format!("gzip: {}: invalid compressed data--crc error\n", f));
                    } else {
                        io.err(&format!("gzip: {}: not in gzip format\n", f));
                    }
                    status = 1;
                    continue;
                }
                Some((out, _)) => {
                    if o.stdout || o.test {
                        if !o.test {
                            let _ = write_stdout(io, &out);
                        }
                    } else {
                        if dst.exists() && !o.force {
                            io.err(&format!("gzip: {} already exists; {} not replaced\n", dst.display(), f));
                            status = 1;
                            continue;
                        }
                        if let Err(e) = fs::write(&dst, &out) {
                            io.err(&format!("gzip: {}: {}\n", dst.display(), crate::shell::io_err_text(&e)));
                            status = 1;
                            continue;
                        }
                        if !o.quiet && o.verbose {
                            // Ratio for decompression: GNU reports (1 - gz/original)*100.
                            let ratio = format_ratio(data.len(), out.len());
                            io.out(&format!("{}:\t{}% -- replaced with {}\n", f, ratio, dst.display()));
                        }
                        if !o.keep {
                            let _ = fs::remove_file(&src);
                        }
                    }
                }
            }
        }
        status
    }
}

// ------------------------------------------------------------------ zcat

pub fn zcat(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut full = vec!["-c".to_string()];
    full.extend_from_slice(args);
    gunzip(&full, io, cwd)
}