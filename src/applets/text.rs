//! Lean, zero-extra-dep, in-process text & utility applets:
//! `cat`, `head`, `tail`, `wc`, `sort`, `uniq`, `cut`, `tr`, `tee`, `tac`, `paste`, `comm`,
//! `nl`, `fold`, `join`, `split`, `shuf`, `base64`, `od`, `seq`, `expr`, `basename`, `dirname`, `yes`, `expand`.
use crate::applets::grep::{bre_to_ere, ere_to_rust};
use crate::path;
use crate::shell::Io;
use std::cmp::Ordering;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SIGPIPE: i32 = 141;

fn is_dev_stdin(p: &str) -> bool {
    matches!(p, "-" | "/dev/stdin" | "/dev/fd/0")
}

fn dev_out_fd(p: &str) -> Option<usize> {
    match p {
        "/dev/stdout" | "/dev/fd/1" => Some(1),
        "/dev/stderr" | "/dev/fd/2" => Some(2),
        _ => None,
    }
}

fn io_err(e: &std::io::Error) -> String {
    crate::shell::io_err_text(e)
}

fn is_broken(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232)
}

fn finish_w(r: std::io::Result<()>, ok: i32) -> i32 {
    match r {
        Ok(()) => ok,
        Err(e) if is_broken(&e) || e.kind() == std::io::ErrorKind::WriteZero => SIGPIPE,
        Err(_) => 1,
    }
}

// On Windows an ordinary File::open cannot return a directory handle. Only
// inspect the path on access denied; Unix can open directories successfully.
fn input_file(name: &str, io: &Io, cwd: &Path) -> std::io::Result<File> {
    if is_dev_stdin(name) {
        return io.fds[0].as_deref().ok_or(ErrorKind::NotConnected)?.try_clone();
    }
    let p = path::resolve(cwd, name);
    match File::open(&p) {
        #[cfg(windows)]
        Err(e) if e.kind() == ErrorKind::PermissionDenied && p.is_dir() => Err(ErrorKind::IsADirectory.into()),
        #[cfg(not(windows))]
        Ok(f) if f.metadata().is_ok_and(|m| m.is_dir()) => Err(ErrorKind::IsADirectory.into()),
        result => result,
    }
}

fn open_reader(name: &str, io: &Io, cwd: &Path, cmd: &str) -> Result<File, ErrorKind> {
    input_file(name, io, cwd).map_err(|e| {
        let why = if is_dev_stdin(name) { "Bad file descriptor".into() } else { io_err(&e) };
        crate::applets::err_path_msg(io, cmd, &(name), &(why));
        e.kind()
    })
}

fn read_contents(mut f: &File, name: &str, io: &Io, cmd: &str) -> Result<Vec<u8>, ()> {
    let cap = f.metadata().ok().filter(|m| m.is_file())
        .map_or(0, |m| (m.len() as usize).min(256 * 1024 * 1024));
    let mut buf = Vec::with_capacity(cap.saturating_add(1));
    f.read_to_end(&mut buf).map_err(|e| crate::applets::err_io(io, cmd, &(name), &e))?;
    Ok(buf)
}

fn read_all_input(name: &str, io: &Io, cwd: &Path, cmd: &str) -> Result<Vec<u8>, ()> {
    if is_dev_stdin(name) {
        let f = io.fds[0].as_deref().ok_or_else(|| io.errf(format_args!("{}: {}: Bad file descriptor\n", cmd, name)))?;
        return read_contents(f, name, io, cmd);
    }
    read_contents(&open_reader(name, io, cwd, cmd).map_err(|_| ())?, name, io, cmd)
}

enum InFile<'a> {
    Borrow(&'a File),
    Owned(File),
}

impl<'a> InFile<'a> {
    fn as_file(&self) -> &File {
        match self {
            InFile::Borrow(f) => f,
            InFile::Owned(f) => f,
        }
    }
}

fn open_in_file<'a>(name: &str, io: &'a Io, cwd: &Path, cmd: &str) -> Result<InFile<'a>, ()> {
    if is_dev_stdin(name) {
        let f = io.fds[0].as_deref().ok_or_else(|| io.errf(format_args!("{}: {}: Bad file descriptor\n", cmd, name)))?;
        return Ok(InFile::Borrow(f));
    }
    open_reader(name, io, cwd, cmd).map(InFile::Owned).map_err(|_| ())
}

fn is_regular_disk_file(f: &File) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if unsafe { windows_sys::Win32::Storage::FileSystem::GetFileType(f.as_raw_handle() as _) } != 1 {
            return false;
        }
    }
    f.metadata().is_ok_and(|m| m.is_file())
}

fn file_id_of_file(f: &File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata().ok()?;
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return None;
        }
        let idx = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Some((info.dwVolumeSerialNumber as u64, idx))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        None
    }
}

fn is_seekable_file(f: &File) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if unsafe { windows_sys::Win32::Storage::FileSystem::GetFileType(f.as_raw_handle() as _) } != 1 {
            return None;
        }
    }
    let m = f.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    let len = m.len();
    if len == 0 {
        return None;
    }
    let mut fr = f;
    let cur = fr.stream_position().ok()?;
    if cur >= len {
        return None;
    }
    #[cfg(unix)]
    {
        let mut b = [0u8; 1];
        if fr.seek(SeekFrom::Start(len - 1)).is_err() || fr.read(&mut b).ok() != Some(1) {
            let _ = fr.seek(SeekFrom::Start(cur));
            return None;
        }
        if fr.seek(SeekFrom::Start(cur)).is_err() {
            return None;
        }
    }
    Some((cur, len))
}

#[inline(never)]
fn read_record_ex(rd: &mut BufReader<&File>, sep: u8, buf: &mut Vec<u8>, strip_sep: bool) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut got = false;
    loop {
        let avail = match rd.fill_buf() {
            Ok(b) if b.is_empty() => return Ok(got.then_some(false)),
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        got = true;
        if let Some(pos) = memchr::memchr(sep, avail) {
            let take = if strip_sep { pos } else { pos + 1 };
            buf.extend_from_slice(&avail[..take]);
            rd.consume(pos + 1);
            return Ok(Some(true));
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        rd.consume(n);
    }
}

fn read_record(rd: &mut BufReader<&File>, sep: u8, buf: &mut Vec<u8>) -> std::io::Result<Option<bool>> {
    read_record_ex(rd, sep, buf, true)
}

#[inline(never)]
fn read_rec_err(
    rd: &mut BufReader<&File>, sep: u8, buf: &mut Vec<u8>,
    io: &Io, cmd: &str, name: &str, out: &mut BufWriter<&File>,
) -> Result<bool, ()> {
    match read_record_ex(rd, sep, buf, true) {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(e) => {
            let _ = out.flush();
            crate::applets::err_io(io, cmd, name, &e);
            Err(())
        }
    }
}

#[inline(never)]
fn stream_copy_n(mut f: &File, out: &mut BufWriter<&File>, mut limit: Option<u64>) -> Result<std::io::Result<()>, std::io::Error> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let want = match limit {
            Some(0) => return Ok(Ok(())),
            Some(rem) => (buf.len() as u64).min(rem) as usize,
            None => buf.len(),
        };
        match f.read(&mut buf[..want]) {
            Ok(0) => return Ok(Ok(())),
            Ok(n) => {
                if let Err(e) = out.write_all(&buf[..n]) {
                    return Ok(Err(e));
                }
                if let Some(rem) = limit.as_mut() {
                    *rem -= n as u64;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Find start offset of the last `n` `sep`-delimited lines in seekable file `[base..len)`.
#[inline(never)]
fn rfind_nth_line_start(mut f: &File, base: u64, len: u64, sep: u8, n: u64) -> std::io::Result<u64> {
    if n == 0 || len <= base {
        return Ok(len);
    }
    let mut pos = len;
    let mut last = [0u8; 1];
    f.seek(SeekFrom::Start(len - 1))?;
    f.read_exact(&mut last)?;
    if last[0] == sep {
        pos -= 1;
    }
    let mut rem = n;
    let mut buf = vec![0u8; 64 * 1024];
    while pos > base {
        let start = pos.saturating_sub(buf.len() as u64).max(base);
        let chunk_len = (pos - start) as usize;
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf[..chunk_len])?;
        for hit in memchr::memrchr_iter(sep, &buf[..chunk_len]) {
            rem -= 1;
            if rem == 0 {
                return Ok(start + hit as u64 + 1);
            }
        }
        pos = start;
    }
    Ok(base)
}

#[inline(never)]
fn out_writer(io: &Io) -> Option<BufWriter<&File>> {
    io.fds[1].as_deref().map(|f| BufWriter::with_capacity(64 * 1024, f))
}

#[inline(never)]
fn parse_size_u64_ex(s: &str, clamp: bool) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() { return None; }
    let (num, mult) = if let Some(r) = s.strip_suffix("KB") { (r, 1000u64) }
        else if let Some(r) = s.strip_suffix("MB") { (r, 1_000_000) }
        else if let Some(r) = s.strip_suffix("GB") { (r, 1_000_000_000) }
        else if let Some(r) = s.strip_suffix("KiB").or_else(|| s.strip_suffix('K')).or_else(|| s.strip_suffix('k')) { (r, 1024) }
        else if let Some(r) = s.strip_suffix("MiB").or_else(|| s.strip_suffix('M')).or_else(|| s.strip_suffix('m')) { (r, 1024 * 1024) }
        else if let Some(r) = s.strip_suffix("GiB").or_else(|| s.strip_suffix('G')).or_else(|| s.strip_suffix('g')) { (r, 1024 * 1024 * 1024) }
        else if let Some(r) = s.strip_suffix('b') { (r, 512) }
        else { (s, 1) };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match num.parse::<u64>() {
        Ok(n) => if clamp { Some(n.saturating_mul(mult)) } else { n.checked_mul(mult) },
        Err(_) if clamp => Some(u64::MAX),
        Err(_) => None,
    }
}

fn parse_size_u64(s: &str) -> Option<u64> {
    parse_size_u64_ex(s, false)
}

fn parse_obsolete_count(s: &str, is_tail: bool) -> Option<(u64, bool, Option<bool>, bool)> {
    let split = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if split == 0 { return None; }
    let mut n = s[..split].parse::<u64>().unwrap_or(u64::MAX);
    let mut by_bytes = false;
    let mut qv: Option<bool> = None; // Some(true)=quiet, Some(false)=verbose
    let mut follow = false;
    for b in s[split..].bytes() {
        match b {
            b'b' => n = n.saturating_mul(512),
            b'k' => n = n.saturating_mul(1024),
            b'm' => n = n.saturating_mul(1024 * 1024),
            b'c' => by_bytes = true,
            b'l' => by_bytes = false,
            b'f' if is_tail => follow = true,
            b'q' if !is_tail => qv = Some(true),
            b'v' if !is_tail => qv = Some(false),
            _ => return None,
        }
    }
    Some((n, by_bytes, qv, follow))
}

#[inline(never)]
fn split_records<'a>(data: &'a [u8], sep: u8) -> Vec<&'a [u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((data.len() / 32).clamp(16, 1 << 20));
    let mut start = 0;
    for i in memchr::memchr_iter(sep, data) {
        out.push(&data[start..i]);
        start = i + 1;
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

// ========================================================================= cat

fn cat_is_self_output(rd: &File, out_isreg: bool, out_id: Option<(u64, u64)>) -> bool {
    if !out_isreg {
        return false;
    }
    let Some(oid) = out_id else {
        return false;
    };
    if file_id_of_file(rd) != Some(oid) {
        return false;
    }
    // Match GNU cat: only reject when the input file has unread bytes that would be
    // re-read endlessly as stdout grows (e.g. `cat log >> log`, `cat a b > b`).
    let pos = (&*rd).stream_position().unwrap_or(0);
    let len = rd.metadata().map_or(0, |m| m.len());
    pos < len
}

#[inline(never)]
fn cat_plain(files: &[&str], io: &Io, cwd: &Path, mut out_fd: &File) -> i32 {
    let mut st = 0;
    let out_isreg = is_regular_disk_file(out_fd);
    let out_id = if out_isreg { file_id_of_file(out_fd) } else { None };
    let mut stack_buf = [0u8; 4096];
    let mut heap_buf: Vec<u8> = Vec::new();
    for &f in files {
        let mut rd = match open_reader(f, io, cwd, "cat") { Ok(r) => r, Err(_) => { st = 1; continue; } };
        if cat_is_self_output(&rd, out_isreg, out_id) {
            io.errf(format_args!("cat: {}: input file is output file\n", f));
            st = 1;
            continue;
        }
        loop {
            let slice: &mut [u8] = if heap_buf.is_empty() { &mut stack_buf } else { &mut heap_buf };
            let n = match rd.read(slice) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => { crate::applets::err_io(io, "cat", f, &e); st = 1; break; }
            };
            if let Err(e) = out_fd.write_all(&slice[..n]) {
                return finish_w(Err(e), st);
            }
            if heap_buf.is_empty() && n == stack_buf.len() {
                heap_buf.resize(256 * 1024, 0);
            }
        }
    }
    st
}

#[inline(never)]
pub fn cat(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut number, mut nonblank, mut squeeze, mut show_ends, mut show_tabs, mut show_nonprint) = (false, false, false, false, false, false);
    let mut files = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            match a.as_str() {
                "--number" => number = true,
                "--number-nonblank" => nonblank = true,
                "--squeeze-blank" => squeeze = true,
                "--show-ends" => show_ends = true,
                "--show-tabs" => show_tabs = true,
                "--show-nonprinting" => show_nonprint = true,
                "--show-all" => { show_ends = true; show_tabs = true; show_nonprint = true; }
                s if !s.starts_with("--") => {
                    for c in s[1..].chars() {
                        match c {
                            'n' => number = true,
                            'b' => nonblank = true,
                            's' => squeeze = true,
                            'E' => show_ends = true,
                            'T' => show_tabs = true,
                            'v' => show_nonprint = true,
                            'A' => { show_ends = true; show_tabs = true; show_nonprint = true; }
                            'e' => { show_ends = true; show_nonprint = true; }
                            't' => { show_tabs = true; show_nonprint = true; }
                            'u' => {}
                            _ => { crate::applets::err_invalid_opt(io, "cat", c); return 1; }
                        }
                    }
                }
                _ => { crate::applets::err_unrec_opt(io, "cat", a); return 1; }
            }
        } else {
            files.push(a.as_str());
        }
    }
    if files.is_empty() { files.push("-"); }
    let out_fd = match io.fds[1].as_deref() { Some(f) => f, None => return 1 };
    let plain = !(number || nonblank || squeeze || show_ends || show_tabs || show_nonprint);
    if plain {
        return cat_plain(&files, io, cwd, out_fd);
    }
    let mut st = 0;
    let mut out_w = out_fd;
    let mut out_buf: Vec<u8> = Vec::with_capacity(64 * 1024 + 4096);
    let mut line_no = 1u64;
    let mut at_bol = true;
    let mut prev_blank = false;
    let mut pending_cr = false;
    let cr_to_caret = show_ends && !show_nonprint;
    let line_fast = !show_nonprint && !show_tabs;
    let mut buf = vec![0u8; 64 * 1024];

    #[inline]
    fn push_cat_lineno(dst: &mut Vec<u8>, mut n: u64) {
        let mut tmp = [b' '; 20];
        let mut pos = 20usize;
        if n == 0 {
            pos -= 1;
            tmp[pos] = b'0';
        } else {
            while n > 0 {
                pos -= 1;
                tmp[pos] = b'0' + (n % 10) as u8;
                n /= 10;
            }
        }
        let start = pos.min(14);
        dst.extend_from_slice(&tmp[start..20]);
        dst.push(b'\t');
    }

    let out_isreg = is_regular_disk_file(out_fd);
    let out_id = if out_isreg { file_id_of_file(out_fd) } else { None };
    for f in files {
        if !out_buf.is_empty() {
            if let Err(we) = out_w.write_all(&out_buf) {
                return finish_w(Err(we), st);
            }
            out_buf.clear();
        }
        let mut rd = match open_reader(f, io, cwd, "cat") { Ok(r) => r, Err(_) => { st = 1; continue; } };
        if cat_is_self_output(&rd, out_isreg, out_id) {
            io.errf(format_args!("cat: {}: input file is output file\n", f));
            st = 1;
            continue;
        }
        loop {
            let n = match rd.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    if !out_buf.is_empty() {
                        if let Err(we) = out_w.write_all(&out_buf) {
                            return finish_w(Err(we), st);
                        }
                        out_buf.clear();
                    }
                    crate::applets::err_io(io, "cat", f, &e);
                    st = 1;
                    break;
                }
            };
            let chunk = &buf[..n];
            let mut p = 0usize;
            if line_fast {
                // SIMD `memchr(b'\n')` fast path for `-n`/`-b`/`-s`/`-E` (zero per-byte loop, zero core::fmt).
                while p < chunk.len() {
                    if let Some(rel) = memchr::memchr(b'\n', &chunk[p..]) {
                        if rel == 0 {
                            if at_bol {
                                if squeeze && prev_blank {
                                    p += 1;
                                    continue;
                                }
                                prev_blank = true;
                                if number && !nonblank {
                                    push_cat_lineno(&mut out_buf, line_no);
                                    line_no += 1;
                                }
                            } else {
                                prev_blank = false;
                            }
                            if pending_cr {
                                out_buf.extend_from_slice(b"^M");
                                pending_cr = false;
                            }
                            if show_ends {
                                out_buf.push(b'$');
                            }
                            out_buf.push(b'\n');
                            at_bol = true;
                            p += 1;
                        } else {
                            if pending_cr {
                                out_buf.push(b'\r');
                                pending_cr = false;
                            }
                            if at_bol {
                                prev_blank = false;
                                if number || nonblank {
                                    push_cat_lineno(&mut out_buf, line_no);
                                    line_no += 1;
                                }
                            }
                            let seg = &chunk[p..p + rel];
                            if cr_to_caret && seg[seg.len() - 1] == b'\r' {
                                out_buf.extend_from_slice(&seg[..seg.len() - 1]);
                                out_buf.extend_from_slice(b"^M$\n");
                            } else {
                                out_buf.extend_from_slice(seg);
                                if show_ends {
                                    out_buf.push(b'$');
                                }
                                out_buf.push(b'\n');
                            }
                            at_bol = true;
                            p += rel + 1;
                        }
                    } else {
                        if pending_cr {
                            out_buf.push(b'\r');
                            pending_cr = false;
                        }
                        if at_bol {
                            prev_blank = false;
                            if number || nonblank {
                                push_cat_lineno(&mut out_buf, line_no);
                                line_no += 1;
                            }
                            at_bol = false;
                        }
                        let seg = &chunk[p..];
                        if cr_to_caret && seg[seg.len() - 1] == b'\r' {
                            out_buf.extend_from_slice(&seg[..seg.len() - 1]);
                            pending_cr = true;
                        } else {
                            out_buf.extend_from_slice(seg);
                        }
                        p = chunk.len();
                    }
                    if out_buf.len() >= 64 * 1024 {
                        if let Err(e) = out_w.write_all(&out_buf) {
                            return finish_w(Err(e), st);
                        }
                        out_buf.clear();
                    }
                }
            } else {
                // 8-byte SWAR printable-ASCII fast path for `-A`/`-v`/`-e`/`-t`/`-T`.
                while p < chunk.len() {
                    let b = chunk[p];
                    if b == b'\n' {
                        if at_bol {
                            if squeeze && prev_blank {
                                p += 1;
                                continue;
                            }
                            prev_blank = true;
                            if number && !nonblank {
                                push_cat_lineno(&mut out_buf, line_no);
                                line_no += 1;
                            }
                        } else {
                            prev_blank = false;
                        }
                        if pending_cr {
                            out_buf.extend_from_slice(b"^M");
                            pending_cr = false;
                        }
                        if show_ends {
                            out_buf.push(b'$');
                        }
                        out_buf.push(b'\n');
                        at_bol = true;
                        p += 1;
                    } else {
                        if pending_cr {
                            out_buf.push(b'\r');
                            pending_cr = false;
                        }
                        if at_bol {
                            prev_blank = false;
                            if number || nonblank {
                                push_cat_lineno(&mut out_buf, line_no);
                                line_no += 1;
                            }
                            at_bol = false;
                        }
                        let start = p;
                        while p + 8 <= chunk.len() {
                            let w = u64::from_ne_bytes([
                                chunk[p], chunk[p + 1], chunk[p + 2], chunk[p + 3],
                                chunk[p + 4], chunk[p + 5], chunk[p + 6], chunk[p + 7],
                            ]);
                            if (w & 0x8080_8080_8080_8080) == 0
                                && (w.wrapping_sub(0x2020_2020_2020_2020) & 0x8080_8080_8080_8080) == 0
                                && (w.wrapping_add(0x0101_0101_0101_0101) & 0x8080_8080_8080_8080) == 0
                            {
                                p += 8;
                            } else {
                                break;
                            }
                        }
                        while p < chunk.len() {
                            let c = chunk[p];
                            if c == b'\n'
                                || (cr_to_caret && c == b'\r')
                                || (show_tabs && c == b'\t')
                                || (show_nonprint && c != b'\t' && !(0x20..=0x7e).contains(&c))
                            {
                                break;
                            }
                            p += 1;
                        }
                        if p > start {
                            out_buf.extend_from_slice(&chunk[start..p]);
                        } else {
                            if b == b'\r' && cr_to_caret {
                                pending_cr = true;
                            } else if b == b'\t' && show_tabs {
                                out_buf.extend_from_slice(b"^I");
                            } else if show_nonprint && b != b'\t' {
                                let lo = if b >= 128 {
                                    out_buf.extend_from_slice(b"M-");
                                    b - 128
                                } else {
                                    b
                                };
                                if lo < 32 {
                                    out_buf.push(b'^');
                                    out_buf.push(lo + 64);
                                } else if lo == 127 {
                                    out_buf.extend_from_slice(b"^?");
                                } else {
                                    out_buf.push(lo);
                                }
                            } else {
                                out_buf.push(b);
                            }
                            p += 1;
                        }
                    }
                    if out_buf.len() >= 64 * 1024 {
                        if let Err(e) = out_w.write_all(&out_buf) {
                            return finish_w(Err(e), st);
                        }
                        out_buf.clear();
                    }
                }
            }
        }
    }
    if pending_cr {
        out_buf.push(b'\r');
    }
    if !out_buf.is_empty() {
        if let Err(e) = out_w.write_all(&out_buf) {
            return finish_w(Err(e), st);
        }
    }
    finish_w(out_w.flush(), st)
}

// ========================================================================= head / tail

// A directory counts as an opened operand: it gets a header and fails on
// read, unlike a missing file. A zero-length head opens but never reads it.
fn range_input(name: &str, io: &Io, cwd: &Path, cmd: &str, out: &mut dyn Write,
               header: &mut Option<bool>, empty: bool) -> Result<Option<File>, i32> {
    let file = match input_file(name, io, cwd) {
        Ok(f) => Some(f),
        Err(e) if e.kind() == ErrorKind::IsADirectory => None,
        Err(e) => {
            if is_dev_stdin(name) { io.errf(format_args!("{}: {}: Bad file descriptor\n", cmd, name)); }
            else { io.errf(format_args!("{}: cannot open '{}' for reading: {}\n", cmd, name, io_err(&e))); }
            return Err(1);
        }
    };
    if let Some(first) = header {
        let label = if name == "-" { "standard input" } else { name };
        if let Err(e) = writeln!(out, "{}==> {} <==", if *first { "" } else { "\n" }, label) {
            return Err(finish_w(Err(e), 1));
        }
        *first = false;
    }
    if empty { return Ok(None); }
    if file.is_none() {
        io.errf(format_args!("{}: error reading '{}': Is a directory\n", cmd, name));
        return Err(1);
    }
    Ok(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowMode {
    None,
    Descriptor,
    Name,
}

fn parse_sleep_secs(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let (num, mul) = match s.as_bytes().last().copied()? {
        b's' => (&s[..s.len() - 1], 1.0),
        b'm' => (&s[..s.len() - 1], 60.0),
        b'h' => (&s[..s.len() - 1], 3600.0),
        b'd' => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    if num.is_empty() || num.starts_with('-') || (num.starts_with('+') && num.len() == 1) {
        return None;
    }
    let v: f64 = num.parse().ok()?;
    let total = v * mul;
    if v < 0.0 || !v.is_finite() || !total.is_finite() {
        return None;
    }
    Some(total)
}

struct RangeOpts<'a> {
    by_bytes: bool,
    count: u64,
    special_sign: bool, // neg for head ('-'), plus for tail ('+')
    quiet: bool,
    verbose: bool,
    zero: bool,
    follow: FollowMode,
    retry: bool,
    sleep_interval: f64,
    files: Vec<&'a str>,
}

fn parse_range_opts<'a>(args: &'a [String], io: &Io, is_tail: bool) -> Option<RangeOpts<'a>> {
    let cmd = if is_tail { "tail" } else { "head" };
    let sign_ch = if is_tail { '+' } else { '-' };
    let other_ch = if is_tail { '-' } else { '+' };
    let mut o = RangeOpts {
        by_bytes: false,
        count: 10,
        special_sign: false,
        quiet: false,
        verbose: false,
        zero: false,
        follow: FollowMode::None,
        retry: false,
        sleep_interval: 0.1,
        files: Vec::new(),
    };
    let mut done = false;
    let mut i = 0;
    let parse_cnt = |s: &str| -> Option<(u64, bool)> {
        if let Some(r) = s.strip_prefix(sign_ch) {
            parse_size_u64_ex(r, true).map(|v| (v, true))
        } else {
            parse_size_u64_ex(s.strip_prefix(other_ch).unwrap_or(s), true).map(|v| (v, false))
        }
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "-q" || a == "--quiet" || a == "--silent" { o.quiet = true; o.verbose = false; }
            else if a == "-v" || a == "--verbose" { o.verbose = true; o.quiet = false; }
            else if a == "-z" || a == "--zero-terminated" { o.zero = true; }
            else if is_tail && (a == "-f" || a == "--follow" || a == "--follow=descriptor") {
                o.follow = FollowMode::Descriptor;
            } else if is_tail && a == "--follow=name" {
                o.follow = FollowMode::Name;
            } else if is_tail && a.starts_with("--follow=") {
                crate::applets::err_arg_for(io, cmd, &a["--follow=".len()..], "--follow");
                return None;
            } else if is_tail && a == "-F" {
                o.follow = FollowMode::Name;
                o.retry = true;
            } else if is_tail && a == "--retry" {
                o.retry = true;
            } else if is_tail && (a == "--sleep-interval" || a.starts_with("--sleep-interval=")) {
                let v = if let Some(v) = a.strip_prefix("--sleep-interval=") {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(|s| s.as_str())
                };
                match v {
                    None => {
                        crate::applets::err_opt_arg(io, cmd, "--sleep-interval");
                        return None;
                    }
                    Some(vs) => match parse_sleep_secs(vs) {
                        Some(secs) => o.sleep_interval = secs,
                        None => {
                            io.errf(format_args!("tail: invalid number of seconds: '{}'\n", vs));
                            return None;
                        }
                    },
                }
            } else if let Some((bb, v)) = if a == "-n" || a == "--lines" {
                i += 1; Some((false, args.get(i).map(|s| s.as_str())))
            } else if let Some(v) = a.strip_prefix("--lines=") {
                Some((false, Some(v)))
            } else if a == "-c" || a == "--bytes" {
                i += 1; Some((true, args.get(i).map(|s| s.as_str())))
            } else if let Some(v) = a.strip_prefix("--bytes=") {
                Some((true, Some(v)))
            } else { None } {
                match v.and_then(parse_cnt) {
                    Some((c, sp)) => { o.by_bytes = bb; o.count = c; o.special_sign = sp; }
                    None => {
                        let what = if bb { "bytes" } else { "lines" };
                        io.errf(format_args!("{}: invalid number of {}: '{}'\n", cmd, what, v.unwrap_or("")));
                        return None;
                    }
                }
            } else if let Some((c, bb, qv, fl)) = parse_obsolete_count(&a[1..], is_tail) {
                o.by_bytes = bb; o.count = c; o.special_sign = false;
                if let Some(q) = qv { o.quiet = q; o.verbose = !q; }
                if fl { o.follow = FollowMode::Descriptor; }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1usize;
                while k < bs.len() {
                    match bs[k] {
                        b'q' => { o.quiet = true; o.verbose = false; }
                        b'v' => { o.verbose = true; o.quiet = false; }
                        b'z' => o.zero = true,
                        b'f' if is_tail => o.follow = FollowMode::Descriptor,
                        b'F' if is_tail => { o.follow = FollowMode::Name; o.retry = true; }
                        b'n' | b'c' => {
                            let bb = bs[k] == b'c';
                            let v = if k + 1 < bs.len() {
                                Some(&a[k + 1..])
                            } else {
                                i += 1;
                                args.get(i).map(|s| s.as_str())
                            };
                            match v.and_then(parse_cnt) {
                                Some((c, sp)) => { o.by_bytes = bb; o.count = c; o.special_sign = sp; }
                                None => {
                                    let what = if bb { "bytes" } else { "lines" };
                                    io.errf(format_args!("{}: invalid number of {}: '{}'\n", cmd, what, v.unwrap_or("")));
                                    return None;
                                }
                            }
                            break;
                        }
                        b's' if is_tail => {
                            let v = if k + 1 < bs.len() {
                                Some(&a[k + 1..])
                            } else {
                                i += 1;
                                args.get(i).map(|s| s.as_str())
                            };
                            match v {
                                None => {
                                    io.err("tail: option requires an argument -- 's'\n");
                                    return None;
                                }
                                Some(vs) => match parse_sleep_secs(vs) {
                                    Some(secs) => o.sleep_interval = secs,
                                    None => {
                                        io.errf(format_args!("tail: invalid number of seconds: '{}'\n", vs));
                                        return None;
                                    }
                                },
                            }
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt_str(io, cmd, a);
                            return None;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_invalid_opt_str(io, cmd, a);
                return None;
            }
        } else if is_tail && !done && a.starts_with('+') && a.len() > 1 {
            if let Some((c, bb, qv, fl)) = parse_obsolete_count(&a[1..], true) {
                o.by_bytes = bb; o.count = c; o.special_sign = true;
                if let Some(q) = qv { o.quiet = q; o.verbose = !q; }
                if fl { o.follow = FollowMode::Descriptor; }
            } else {
                o.files.push(a);
            }
        } else {
            o.files.push(a);
        }
        i += 1;
    }
    if o.files.is_empty() { o.files.push("-"); }
    Some(o)
}

/// Zero-pipe / zero-thread in-memory `head` for stdin-only pipelines (`head`, `head -n N`, `head -N`, `head -c N`).
/// Returns `None` on file operands, negative counts (`-n -K`), `-z`, or invalid options (caller falls back).
pub fn head_in_mem(args: &[String], input: &[u8]) -> Option<(Vec<u8>, i32)> {
    let mut count: usize = 10;
    let mut by_bytes = false;
    let mut done = false;
    let mut i = 0usize;
    let mut seen_stdin = false;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "-q" || a == "--quiet" || a == "--silent" {
                // no-op for single stdin
            } else if a == "-n" || a == "--lines" {
                i += 1;
                let v = args.get(i)?.as_str();
                if v.starts_with('-') { return None; }
                let v = v.strip_prefix('+').unwrap_or(v);
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return None; }
                count = v.parse::<usize>().ok()?;
                by_bytes = false;
            } else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-n")) {
                if v.starts_with('-') { return None; }
                let v = v.strip_prefix('+').unwrap_or(v);
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return None; }
                count = v.parse::<usize>().ok()?;
                by_bytes = false;
            } else if a == "-c" || a == "--bytes" {
                i += 1;
                let v = args.get(i)?.as_str();
                if v.starts_with('-') { return None; }
                let v = v.strip_prefix('+').unwrap_or(v);
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return None; }
                count = v.parse::<usize>().ok()?;
                by_bytes = true;
            } else if let Some(v) = a.strip_prefix("--bytes=").or_else(|| a.strip_prefix("-c")) {
                if v.starts_with('-') { return None; }
                let v = v.strip_prefix('+').unwrap_or(v);
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return None; }
                count = v.parse::<usize>().ok()?;
                by_bytes = true;
            } else if !a.starts_with("--") && a[1..].bytes().all(|b| b.is_ascii_digit()) {
                count = a[1..].parse::<usize>().ok()?;
                by_bytes = false;
            } else {
                return None;
            }
        } else if !done && a.starts_with('+') && a.len() > 1 {
            return None;
        } else if is_dev_stdin(a) && !seen_stdin {
            seen_stdin = true;
        } else {
            return None;
        }
        i += 1;
    }
    if count == 0 || input.is_empty() {
        return Some((Vec::new(), 0));
    }
    if by_bytes {
        let end = count.min(input.len());
        return Some((input[..end].to_vec(), 0));
    }
    let mut lines = 0usize;
    let mut end = input.len();
    for pos in memchr::memchr_iter(b'\n', input) {
        lines += 1;
        if lines == count {
            end = pos + 1;
            break;
        }
    }
    Some((input[..end].to_vec(), 0))
}

#[inline(never)]
pub fn head(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let Some(RangeOpts { by_bytes, count, special_sign: neg, quiet, verbose, zero, files, .. }) = parse_range_opts(args, io, false) else { return 1 };
    let show_hdr = verbose || (!quiet && files.len() > 1);
    let sep = if zero { 0u8 } else { b'\n' };
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut st = 0;
    let mut header = show_hdr.then_some(true);
    let mut hbuf: Vec<u8> = Vec::new();
    let multi_files = files.len() > 1;
    for f in files {
        let file = match range_input(f, io, cwd, "head", &mut out, &mut header, !neg && count == 0) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(SIGPIPE) => return SIGPIPE,
            Err(_) => { st = 1; continue; }
        };
        let r_res = (|| -> Result<std::io::Result<()>, ()> {
            if neg {
                if let Some((base, len)) = is_seekable_file(&file) {
                    let keep = if by_bytes {
                        (len - base).saturating_sub(count)
                    } else {
                        let end_off = rfind_nth_line_start(&file, base, len, sep, count)
                            .map_err(|e| crate::applets::err_io(io, "head", &(f), &e))?;
                        end_off - base
                    };
                    let mut fr = &file;
                    fr.seek(SeekFrom::Start(base))
                        .map_err(|e| crate::applets::err_io(io, "head", &(f), &e))?;
                    return stream_copy_n(&file, &mut out, Some(keep))
                        .map_err(|e| crate::applets::err_io(io, "head", &(f), &e));
                }
                if count == 0 {
                    return stream_copy_n(&file, &mut out, None)
                        .map_err(|e| crate::applets::err_io(io, "head", &(f), &e));
                }
                if by_bytes {
                    let cap = count as usize;
                    if cap <= 8 * 1024 * 1024 {
                        let mut ring = vec![0u8; cap];
                        let mut filled = 0usize;
                        let mut pos = 0usize;
                        let mut tmp = [0u8; 64 * 1024];
                        let mut fr = &file;
                        loop {
                            let n = match fr.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => n,
                                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                Err(e) => { crate::applets::err_io(io, "head", &(f), &e); return Err(()); }
                            };
                            let mut src = &tmp[..n];
                            if filled < cap {
                                let take = (cap - filled).min(src.len());
                                ring[filled..filled + take].copy_from_slice(&src[..take]);
                                filled += take;
                                src = &src[take..];
                            }
                            if !src.is_empty() {
                                if src.len() >= cap {
                                    if let Err(e) = out.write_all(&ring[pos..]).and_then(|_| out.write_all(&ring[..pos])) {
                                        return Ok(Err(e));
                                    }
                                    let flush_n = src.len() - cap;
                                    if let Err(e) = out.write_all(&src[..flush_n]) {
                                        return Ok(Err(e));
                                    }
                                    ring.copy_from_slice(&src[flush_n..]);
                                    pos = 0;
                                } else {
                                    let first = (cap - pos).min(src.len());
                                    if let Err(e) = out.write_all(&ring[pos..pos + first]) { return Ok(Err(e)); }
                                    ring[pos..pos + first].copy_from_slice(&src[..first]);
                                    pos = (pos + first) % cap;
                                    let rest = &src[first..];
                                    if !rest.is_empty() {
                                        if let Err(e) = out.write_all(&ring[..rest.len()]) { return Ok(Err(e)); }
                                        ring[..rest.len()].copy_from_slice(rest);
                                        pos = rest.len();
                                    }
                                }
                            }
                        }
                        return Ok(Ok(()));
                    }
                    let data = read_contents(&file, f, io, "head")?;
                    let keep = data.len().saturating_sub(cap);
                    return Ok(out.write_all(&data[..keep]));
                } else {
                    let cap = count as usize;
                    if cap <= 256 * 1024 {
                        let mut rd = BufReader::with_capacity(64 * 1024, &file);
                        let mut ring: Vec<Vec<u8>> = Vec::new();
                        let mut head_i = 0usize;
                        let mut cur = Vec::new();
                        loop {
                            match read_record_ex(&mut rd, sep, &mut cur, false) {
                                Ok(None) => break,
                                Ok(Some(_)) => {}
                                Err(e) => { crate::applets::err_io(io, "head", &(f), &e); return Err(()); }
                            }
                            if ring.len() < cap {
                                ring.push(std::mem::take(&mut cur));
                            } else {
                                if let Err(e) = out.write_all(&ring[head_i]) { return Ok(Err(e)); }
                                std::mem::swap(&mut ring[head_i], &mut cur);
                                head_i = (head_i + 1) % cap;
                            }
                        }
                        return Ok(Ok(()));
                    }
                    let data = read_contents(&file, f, io, "head")?;
                    let mut end = data.len();
                    let mut drop_n = count;
                    if drop_n > 0 && end > 0 && data[end - 1] != sep {
                        end = data[..end].iter().rposition(|&b| b == sep).map_or(0, |p| p + 1);
                        drop_n -= 1;
                    }
                    while drop_n > 0 && end > 0 {
                        let prev = &data[..end - 1];
                        end = prev.iter().rposition(|&b| b == sep).map_or(0, |p| p + 1);
                        drop_n -= 1;
                    }
                    return Ok(out.write_all(&data[..end]));
                }
            }
            // Positive count: for -c read exact byte count without over-reading pipes;
            // for -n stream with BufReader and seek back if stdin is seekable.
            let fref = &file;
            let mut left = count;
            if by_bytes {
                let mut fr = fref;
                let mut buf = [0u8; 8192];
                let wr = (|| -> std::io::Result<()> {
                    while left > 0 {
                        let want = (buf.len() as u64).min(left) as usize;
                        match fr.read(&mut buf[..want]) {
                            Ok(0) => break,
                            Ok(n) => {
                                out.write_all(&buf[..n])?;
                                left -= n as u64;
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                })();
                return Ok(wr);
            }
            if hbuf.is_empty() {
                hbuf.resize(if multi_files { 8 * 1024 } else { 64 * 1024 }, 0);
            }
            let mut fr = fref;
            let mut seek_back: i64 = 0;
            let wr = (|| -> std::io::Result<()> {
                while left > 0 {
                    let n = match fr.read(&mut hbuf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    };
                    let chunk = &hbuf[..n];
                    let mut take = n;
                    for pos in memchr::memchr_iter(sep, chunk) {
                        left -= 1;
                        if left == 0 {
                            take = pos + 1;
                            break;
                        }
                    }
                    out.write_all(&chunk[..take])?;
                    if left == 0 && take < n {
                        seek_back = (n - take) as i64;
                        break;
                    }
                }
                Ok(())
            })();
            if is_dev_stdin(f) && seek_back > 0 {
                let _ = fr.seek(SeekFrom::Current(-seek_back));
            }
            Ok(wr)
        })();
        match r_res {
            Err(()) => st = 1,
            Ok(Err(e)) => return finish_w(Err(e), st),
            Ok(Ok(())) => {}
        }
    }
    finish_w(out.flush(), st)
}

/// Zero-pipe / zero-thread in-memory `tail` for stdin-only pipelines (`tail`, `tail -n N`, `tail -n +N`, `tail -N`, `tail -c N`).
/// Returns `None` on file operands, `-z`, or invalid options (caller falls back to `tail`).
pub fn tail_in_mem(args: &[String], input: &[u8]) -> Option<(Vec<u8>, i32)> {
    let mut count: usize = 10;
    let mut from_start = false;
    let mut by_bytes = false;
    let mut done = false;
    let mut i = 0usize;
    let mut seen_stdin = false;
    let parse_spec = |v: &str| -> Option<(usize, bool)> {
        let (fs, digits) = if let Some(r) = v.strip_prefix('+') {
            (true, r)
        } else if let Some(r) = v.strip_prefix('-') {
            (false, r)
        } else {
            (false, v)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((digits.parse::<usize>().ok()?, fs))
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "-q" || a == "--quiet" || a == "--silent" {
                // no-op
            } else if a == "-n" || a == "--lines" {
                i += 1;
                let (c, fs) = parse_spec(args.get(i)?.as_str())?;
                count = c; from_start = fs; by_bytes = false;
            } else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-n")) {
                let (c, fs) = parse_spec(v)?;
                count = c; from_start = fs; by_bytes = false;
            } else if a == "-c" || a == "--bytes" {
                i += 1;
                let (c, fs) = parse_spec(args.get(i)?.as_str())?;
                count = c; from_start = fs; by_bytes = true;
            } else if let Some(v) = a.strip_prefix("--bytes=").or_else(|| a.strip_prefix("-c")) {
                let (c, fs) = parse_spec(v)?;
                count = c; from_start = fs; by_bytes = true;
            } else if !a.starts_with("--") && a[1..].bytes().all(|b| b.is_ascii_digit()) {
                count = a[1..].parse::<usize>().ok()?;
                from_start = false; by_bytes = false;
            } else {
                return None;
            }
        } else if !done && a.starts_with('+') && a.len() > 1 {
            return None;
        } else if is_dev_stdin(a) && !seen_stdin {
            seen_stdin = true;
        } else {
            return None;
        }
        i += 1;
    }
    if input.is_empty() {
        return Some((Vec::new(), 0));
    }
    if by_bytes {
        let start = if from_start {
            count.saturating_sub(1).min(input.len())
        } else {
            input.len().saturating_sub(count)
        };
        return Some((input[start..].to_vec(), 0));
    }
    if from_start {
        if count <= 1 {
            return Some((input.to_vec(), 0));
        }
        let skip = count - 1;
        let mut seen = 0usize;
        for pos in memchr::memchr_iter(b'\n', input) {
            seen += 1;
            if seen == skip {
                return Some((input[pos + 1..].to_vec(), 0));
            }
        }
        return Some((Vec::new(), 0));
    }
    if count == 0 {
        return Some((Vec::new(), 0));
    }
    let scan_end = if input.last() == Some(&b'\n') { input.len() - 1 } else { input.len() };
    let mut lines = 0usize;
    let mut start = 0usize;
    for pos in memchr::memrchr_iter(b'\n', &input[..scan_end]) {
        lines += 1;
        if lines == count {
            start = pos + 1;
            break;
        }
    }
    Some((input[start..].to_vec(), 0))
}

struct FollowEntry<'a> {
    name: &'a str,
    is_stdin: bool,
    is_regular: bool,
    file: Option<File>,
    offset: u64,
    file_id: Option<(u64, u64)>,
}

fn tail_follow_drain(
    entry: &mut FollowEntry<'_>,
    idx: usize,
    show_hdr: bool,
    header_first: &mut bool,
    last_printed: &mut Option<usize>,
    out: &mut BufWriter<&File>,
    fbuf: &mut [u8],
    any_new: &mut bool,
) -> Result<(), std::io::Error> {
    let Some(ref mut fh) = entry.file else {
        return Ok(());
    };
    if entry.is_regular {
        let cur_len = match fh.metadata() {
            Ok(m) => m.len(),
            Err(_) => return Ok(()),
        };
        if cur_len < entry.offset {
            if fh.seek(SeekFrom::Start(0)).is_err() {
                return Ok(());
            }
            entry.offset = 0;
        } else if cur_len == entry.offset {
            return Ok(());
        } else if fh.seek(SeekFrom::Start(entry.offset)).is_err() {
            return Ok(());
        }
        loop {
            let n = match fh.read(fbuf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            *any_new = true;
            if show_hdr && *last_printed != Some(idx) {
                let label = if entry.name == "-" { "standard input" } else { entry.name };
                writeln!(out, "{}==> {} <==", if *header_first { "" } else { "\n" }, label)?;
                *header_first = false;
                *last_printed = Some(idx);
            }
            out.write_all(&fbuf[..n])?;
            out.flush()?;
            entry.offset += n as u64;
        }
    } else {
        loop {
            let n = match fh.read(fbuf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            *any_new = true;
            if show_hdr && *last_printed != Some(idx) {
                let label = if entry.name == "-" { "standard input" } else { entry.name };
                writeln!(out, "{}==> {} <==", if *header_first { "" } else { "\n" }, label)?;
                *header_first = false;
                *last_printed = Some(idx);
            }
            out.write_all(&fbuf[..n])?;
            out.flush()?;
        }
    }
    Ok(())
}

#[inline(never)]
pub fn tail(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let Some(RangeOpts { by_bytes, count, special_sign: plus, quiet, verbose, zero, follow, retry, sleep_interval, files }) = parse_range_opts(args, io, true) else { return 1 };
    // GNU tail: `-F` / `--follow=name` cannot follow stdin ('-') even alongside other files.
    if follow == FollowMode::Name && files.iter().any(|&f| is_dev_stdin(f)) {
        io.err("tail: cannot follow '-' by name\n");
        return 1;
    }
    // Do not consume shared stdin or even open named operands for tail -0 (unless following).
    if count == 0 && !plus && follow == FollowMode::None { return 0; }
    let show_hdr = verbose || (!quiet && files.len() > 1);
    let sep = if zero { 0u8 } else { b'\n' };
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut st = 0;
    let mut header = show_hdr.then_some(true);
    let mut last_printed: Option<usize> = None;
    let mut entries: Vec<FollowEntry<'_>> = Vec::new();
    for &f in &files {
        let is_stdin = is_dev_stdin(f);
        // GNU tail: `-F` / `--follow=name` on stdin fails immediately before reading or printing.
        if follow == FollowMode::Name && is_stdin {
            io.err("tail: cannot follow '-' by name\n");
            st = 1;
            continue;
        }
        let file = match range_input(f, io, cwd, "tail", &mut out, &mut header, false) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(SIGPIPE) => return SIGPIPE,
            Err(_) => {
                if follow != FollowMode::None && retry && !is_stdin {
                    entries.push(FollowEntry {
                        name: f,
                        is_stdin: false,
                        is_regular: false,
                        file: None,
                        offset: 0,
                        file_id: None,
                    });
                } else {
                    st = 1;
                }
                continue;
            }
        };
        let is_regular = is_regular_disk_file(&file);
        if count == 0 && !plus {
            // Follow mode with -n 0 / -c 0: position at current end without emitting existing bytes.
            if is_stdin && !is_regular {
                // Drain non-regular stdin pipe to EOF, then ignore `-f` (a closed pipe gets no more data).
                let mut fr = &file;
                let mut tmp = [0u8; 64 * 1024];
                loop {
                    match fr.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                continue;
            }
            let offset = if is_regular {
                let mut fr = &file;
                fr.seek(SeekFrom::End(0)).unwrap_or_else(|_| file.metadata().map_or(0, |m| m.len()))
            } else {
                0
            };
            let file_id = if is_regular { file_id_of_file(&file) } else { None };
            if show_hdr { last_printed = Some(entries.len()); }
            entries.push(FollowEntry { name: f, is_stdin, is_regular, file: Some(file), offset, file_id });
            continue;
        }
        let r_res = (|| -> Result<std::io::Result<()>, ()> {
            if plus {
                let mut skip = count.saturating_sub(1);
                if by_bytes {
                    if let Some((base, len)) = is_seekable_file(&file) {
                        let target = base.saturating_add(skip).min(len);
                        let mut fr = &file;
                        fr.seek(SeekFrom::Start(target))
                            .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e))?;
                        return stream_copy_n(&file, &mut out, None)
                            .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e));
                    }
                    let mut fr = &file;
                    let mut buf = [0u8; 64 * 1024];
                    while skip > 0 {
                        let want = (buf.len() as u64).min(skip) as usize;
                        match fr.read(&mut buf[..want]) {
                            Ok(0) => return Ok(Ok(())),
                            Ok(n) => skip -= n as u64,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => { crate::applets::err_io(io, "tail", &(f), &e); return Err(()); }
                        }
                    }
                    return stream_copy_n(&file, &mut out, None)
                        .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e));
                }
                let mut rd = BufReader::with_capacity(64 * 1024, &file);
                while skip > 0 {
                    let buf = match rd.fill_buf() {
                        Ok(b) if b.is_empty() => return Ok(Ok(())),
                        Ok(b) => b,
                        Err(e) => { crate::applets::err_io(io, "tail", &(f), &e); return Err(()); }
                    };
                    let mut consumed = buf.len();
                    for hit in memchr::memchr_iter(sep, buf) {
                        skip -= 1;
                        if skip == 0 {
                            consumed = hit + 1;
                            break;
                        }
                    }
                    rd.consume(consumed);
                }
                loop {
                    let buf = match rd.fill_buf() {
                        Ok(b) if b.is_empty() => return Ok(Ok(())),
                        Ok(b) => b,
                        Err(e) => { crate::applets::err_io(io, "tail", &(f), &e); return Err(()); }
                    };
                    let n = buf.len();
                    if let Err(e) = out.write_all(buf) {
                        return Ok(Err(e));
                    }
                    rd.consume(n);
                }
            }
            // Last `count` bytes or lines
            if let Some((base, len)) = is_seekable_file(&file) {
                let start = if by_bytes {
                    base + (len - base).saturating_sub(count)
                } else {
                    rfind_nth_line_start(&file, base, len, sep, count)
                        .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e))?
                };
                let mut fr = &file;
                fr.seek(SeekFrom::Start(start))
                    .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e))?;
                return stream_copy_n(&file, &mut out, None)
                    .map_err(|e| crate::applets::err_io(io, "tail", &(f), &e));
            }
            // Non-seekable stream (pipe)
            if by_bytes {
                let cap = count.min(usize::MAX as u64) as usize;
                if cap <= 8 * 1024 * 1024 {
                    let mut ring = Vec::new();
                    let mut pos = 0usize;
                    let mut wrapped = false;
                    let mut tmp = [0u8; 64 * 1024];
                    let mut fr = &file;
                    loop {
                        let n = match fr.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => { crate::applets::err_io(io, "tail", &(f), &e); return Err(()); }
                        };
                        let mut src = &tmp[..n];
                        if !wrapped && ring.len() < cap {
                            let take = (cap - ring.len()).min(src.len());
                            ring.extend_from_slice(&src[..take]);
                            src = &src[take..];
                            if ring.len() == cap {
                                wrapped = true;
                                pos = 0;
                            }
                        }
                        if !src.is_empty() {
                            if src.len() >= cap {
                                ring.copy_from_slice(&src[src.len() - cap..]);
                                pos = 0;
                            } else {
                                let first = (cap - pos).min(src.len());
                                ring[pos..pos + first].copy_from_slice(&src[..first]);
                                pos = (pos + first) % cap;
                                let rest = &src[first..];
                                if !rest.is_empty() {
                                    ring[..rest.len()].copy_from_slice(rest);
                                    pos = rest.len();
                                }
                            }
                        }
                    }
                    let wr = if wrapped {
                        out.write_all(&ring[pos..]).and_then(|_| out.write_all(&ring[..pos]))
                    } else {
                        out.write_all(&ring)
                    };
                    return Ok(wr);
                }
                let data = read_contents(&file, f, io, "tail")?;
                let start = data.len().saturating_sub(cap);
                return Ok(out.write_all(&data[start..]));
            }
            let cap = count.min(usize::MAX as u64) as usize;
            if cap <= 256 * 1024 {
                let mut rd = BufReader::with_capacity(64 * 1024, &file);
                let mut ring: Vec<Vec<u8>> = Vec::new();
                let mut head_i = 0usize;
                let mut cur = Vec::new();
                loop {
                    match read_record_ex(&mut rd, sep, &mut cur, false) {
                        Ok(None) => break,
                        Ok(Some(_)) => {}
                        Err(e) => { crate::applets::err_io(io, "tail", &(f), &e); return Err(()); }
                    }
                    if ring.len() < cap {
                        ring.push(std::mem::take(&mut cur));
                    } else {
                        std::mem::swap(&mut ring[head_i], &mut cur);
                        head_i = (head_i + 1) % cap;
                    }
                }
                for slot in ring[head_i..].iter().chain(ring[..head_i].iter()) {
                    if let Err(e) = out.write_all(slot) {
                        return Ok(Err(e));
                    }
                }
                return Ok(Ok(()));
            }
            let data = read_contents(&file, f, io, "tail")?;
            let mut end = data.len();
            if end > 0 && data[end - 1] == sep { end -= 1; }
            let mut k = 0u64;
            let mut pos = 0usize;
            let mut cur = end;
            loop {
                match data[..cur].iter().rposition(|&b| b == sep) {
                    Some(j) => {
                        k += 1;
                        if k == count { pos = j + 1; break; }
                        cur = j;
                    }
                    None => break,
                }
            }
            Ok(out.write_all(&data[pos..]))
        })();
        match r_res {
            Err(()) => {
                st = 1;
                last_printed = None;
            }
            Ok(Err(e)) => return finish_w(Err(e), st),
            Ok(Ok(())) => {
                if follow != FollowMode::None {
                    // GNU tail: `-f` on a pipe/FIFO stdin is ignored once initial input hits EOF
                    // (a closed pipe can never receive further data); `-F` on stdin is an error.
                    if is_stdin && !is_regular {
                        if follow == FollowMode::Name {
                            io.err("tail: cannot follow '-' by name\n");
                            st = 1;
                        }
                    } else {
                        let offset = if is_regular {
                            let mut fr = &file;
                            fr.stream_position().unwrap_or_else(|_| file.metadata().map_or(0, |m| m.len()))
                        } else {
                            0
                        };
                        let file_id = if is_regular { file_id_of_file(&file) } else { None };
                        if show_hdr { last_printed = Some(entries.len()); }
                        entries.push(FollowEntry { name: f, is_stdin, is_regular, file: Some(file), offset, file_id });
                    }
                }
            }
        }
    }
    if follow == FollowMode::None || entries.is_empty() {
        return finish_w(out.flush(), st);
    }
    if let Err(e) = out.flush() {
        return finish_w(Err(e), st);
    }
    let mut header_first = header.unwrap_or(true);
    let mut fbuf = vec![0u8; 64 * 1024];
    let poll_dur = Duration::from_secs_f64(sleep_interval.clamp(0.005, 86400.0));
    let slice_dur = Duration::from_millis(50);
    loop {
        if let Some(sig) = crate::jobs::cancelled().or_else(crate::proc::peek_unignored_signal) {
            return 128 + sig;
        }
        let mut any_new = false;
        for (idx, entry) in entries.iter_mut().enumerate() {
            if let Some(sig) = crate::jobs::cancelled().or_else(crate::proc::peek_unignored_signal) {
                return 128 + sig;
            }
            if follow == FollowMode::Name && !entry.is_stdin {
                let p = path::resolve(cwd, entry.name);
                let opened = match File::open(&p) {
                    #[cfg(windows)]
                    Err(e) if e.kind() == ErrorKind::PermissionDenied && p.is_dir() => Err(ErrorKind::IsADirectory),
                    #[cfg(not(windows))]
                    Ok(f) if f.metadata().is_ok_and(|m| m.is_dir()) => Err(ErrorKind::IsADirectory),
                    Ok(f) => Ok(f),
                    Err(e) => Err(e.kind()),
                };
                match opened {
                    Ok(new_f) => {
                        let new_id = file_id_of_file(&new_f);
                        let replaced = match (&entry.file, entry.file_id, new_id) {
                            (None, _, _) => true,
                            (Some(_), Some(old_id), Some(nid)) => old_id != nid,
                            _ => false,
                        };
                        if replaced {
                            if entry.file.is_some() {
                                if let Err(e) = tail_follow_drain(
                                    entry, idx, show_hdr, &mut header_first, &mut last_printed, &mut out, &mut fbuf, &mut any_new,
                                ) {
                                    return finish_w(Err(e), st);
                                }
                            }
                            entry.is_regular = is_regular_disk_file(&new_f);
                            entry.file = Some(new_f);
                            entry.file_id = new_id;
                            entry.offset = 0;
                        }
                    }
                    Err(_) => {
                        if entry.file.is_some() {
                            if let Err(e) = tail_follow_drain(
                                entry, idx, show_hdr, &mut header_first, &mut last_printed, &mut out, &mut fbuf, &mut any_new,
                            ) {
                                return finish_w(Err(e), st);
                            }
                            if retry {
                                entry.file = None;
                                entry.file_id = None;
                                entry.offset = 0;
                            }
                        }
                    }
                }
            }
            if let Err(e) = tail_follow_drain(
                entry, idx, show_hdr, &mut header_first, &mut last_printed, &mut out, &mut fbuf, &mut any_new,
            ) {
                return finish_w(Err(e), st);
            }
        }
        if !any_new {
            let mut rem = poll_dur;
            while !rem.is_zero() {
                if let Some(sig) = crate::jobs::cancelled().or_else(crate::proc::peek_unignored_signal) {
                    return 128 + sig;
                }
                let step = rem.min(slice_dur);
                std::thread::sleep(step);
                rem = rem.saturating_sub(step);
            }
        }
    }
}

// ========================================================================= wc

pub fn is_c_locale_val(v: Option<&str>) -> bool {
    matches!(v, Some("C" | "POSIX"))
}

pub fn is_c_locale_env() -> bool {
    for k in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(k) {
            if !v.is_empty() {
                return is_c_locale_val(Some(v.as_str()));
            }
        }
    }
    false
}

pub fn uniq_locale_ctx(loc: Option<&str>) -> Option<String> {
    let s = loc?;
    if matches!(s, "C" | "POSIX") {
        return Some("C".to_string());
    }
    let low = s.to_ascii_lowercase();
    if low.starts_with("tr_") || low.starts_with("az_") {
        if low.contains("utf") {
            return Some("TR_UTF8".to_string());
        }
        return Some("TR_SB".to_string());
    }
    None
}

pub fn is_comma_decimal_locale(loc: Option<&str>) -> bool {
    let Some(s) = loc else { return false };
    let low = s.to_ascii_lowercase();
    let lang = low.split(['_', '.', '@']).next().unwrap_or("");
    matches!(
        lang,
        "de" | "fr" | "es" | "it" | "pt" | "nl" | "pl" | "ru" | "sv" | "da" | "fi" | "nb"
            | "nn" | "no" | "cs" | "sk" | "hu" | "ro" | "bg" | "uk" | "tr" | "el" | "vi"
            | "id" | "hr" | "sr" | "sl" | "et" | "lv" | "lt" | "ca" | "eu" | "gl" | "is"
    )
}

pub fn sort_numeric_ctx(loc: Option<&str>) -> Option<String> {
    let s = loc?;
    if matches!(s, "" | "C" | "POSIX" | "C.UTF-8" | "C.utf8") {
        return None;
    }
    let low = s.to_ascii_lowercase();
    let lang = low.split(['_', '.', '@']).next().unwrap_or("");
    if is_comma_decimal_locale(Some(s)) {
        if matches!(lang, "de" | "nl" | "es" | "it" | "pt" | "da" | "el" | "tr" | "id" | "vi" | "ro" | "hr" | "sl" | "sr" | "ca" | "is") {
            Some(",.".to_string())
        } else {
            Some(",".to_string())
        }
    } else {
        Some(".,".to_string())
    }
}

fn parse_sort_num_loc(ctx: Option<&str>) -> (u8, u8) {
    match ctx.map(str::as_bytes) {
        Some([d, t]) => (*d, *t),
        Some([d]) => (*d, 0),
        _ => (b'.', 0),
    }
}

/// Match exact GNU long option `--foo` or unambiguous prefix (returning canonical name & optional `=val`).
fn match_long_opt<'a>(arg: &'a str, opts: &[&'static str]) -> Option<(&'static str, Option<&'a str>)> {
    let (name, inline) = match arg.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (arg, None),
    };
    if name.len() <= 2 || !name.starts_with("--") {
        return None;
    }
    if let Some(&exact) = opts.iter().find(|&&o| o == name) {
        return Some((exact, inline));
    }
    let mut hit: Option<&'static str> = None;
    for &o in opts {
        if o.starts_with(name) {
            if hit.is_some() {
                return None;
            }
            hit = Some(o);
        }
    }
    hit.map(|h| (h, inline))
}

/// Display column width for `wc -L` (0 for control/combining, 2 for East Asian Wide/Fullwidth/Emoji, 1 otherwise).
fn char_display_width(ch: char) -> u64 {
    let u = ch as u32;
    if u < 0x20 || (0x7f..=0x9f).contains(&u) {
        return 0;
    }
    if matches!(u,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200B..=0x200F
        | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    if matches!(u,
        0x1100..=0x115F | 0x2329..=0x232A | 0x2E80..=0x303E | 0x3040..=0xA4CF
        | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1FAFF | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn is_wc_utf8_ws(c: char, posix: bool) -> bool {
    if !posix && matches!(c, '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{2060}') {
        return true;
    }
    matches!(
        c,
        ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'
            | '\u{1680}'
            | '\u{2000}'..='\u{2006}'
            | '\u{2008}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

/// Fast SWAR UTF-8 codepoint counter for already-validated UTF-8 slices:
/// counts bytes that are NOT UTF-8 continuation bytes (`(b & 0xC0) != 0x80`).
#[inline]
fn count_utf8_chars_swar(bytes: &[u8]) -> u64 {
    let mut cont = 0u64;
    let mut i = 0usize;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
        let m = (w & ((!w) << 1)) & 0x8080_8080_8080_8080;
        cont += m.count_ones() as u64;
        i += 8;
    }
    while i < len {
        cont += ((bytes[i] & 0xC0) == 0x80) as u64;
        i += 1;
    }
    len as u64 - cont
}

/// Single-pass, zero-allocation RFC 3629 UTF-8 codepoint counter for `wc -m` (when `-w` and `-L`
/// are not active). Matches `std::str::from_utf8` validity and error-recovery semantics identically
/// (invalid sequences are skipped without incrementing `m`, incomplete trailing sequences up to
/// 3 bytes are carried across chunk boundaries).
#[inline(never)]
fn wc_utf8_chars_only(
    chunk: &[u8],
    carry: &mut [u8; 4],
    carry_len: &mut usize,
    m: &mut u64,
    eof: bool,
) {
    #[inline(always)]
    fn scan_utf8_chars(bytes: &[u8], eof: bool) -> (u64, usize) {
        let mut cnt = 0u64;
        let mut i = 0usize;
        let len = bytes.len();
        while i < len {
            while i + 8 <= len {
                let w = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
                if (w & 0x8080_8080_8080_8080) != 0 {
                    break;
                }
                cnt += 8;
                i += 8;
            }
            if i >= len {
                break;
            }
            let b0 = bytes[i];
            if b0 < 0x80 {
                cnt += 1;
                i += 1;
            } else if b0 < 0xC2 {
                // Continuation byte or overlong 2-byte lead: invalid 1-byte sequence.
                i += 1;
            } else if b0 < 0xE0 {
                // 2-byte sequence: C2..DF 80..BF
                if i + 2 > len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                if (bytes[i + 1] & 0xC0) == 0x80 {
                    cnt += 1;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if b0 < 0xF0 {
                // 3-byte sequence: E0 A0..BF 80..BF | E1..EC/EE..EF 80..BF 80..BF | ED 80..9F 80..BF
                if i + 1 >= len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                let b1 = bytes[i + 1];
                let b1_ok = match b0 {
                    0xE0 => (0xA0..=0xBF).contains(&b1),
                    0xED => (0x80..=0x9F).contains(&b1),
                    _ => (b1 & 0xC0) == 0x80,
                };
                if !b1_ok {
                    i += 1;
                    continue;
                }
                if i + 2 >= len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                if (bytes[i + 2] & 0xC0) == 0x80 {
                    cnt += 1;
                    i += 3;
                } else {
                    i += 2;
                }
            } else if b0 <= 0xF4 {
                // 4-byte sequence: F0 90..BF | F1..F3 80..BF | F4 80..8F
                if i + 1 >= len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                let b1 = bytes[i + 1];
                let b1_ok = match b0 {
                    0xF0 => (0x90..=0xBF).contains(&b1),
                    0xF4 => (0x80..=0x8F).contains(&b1),
                    _ => (b1 & 0xC0) == 0x80,
                };
                if !b1_ok {
                    i += 1;
                    continue;
                }
                if i + 2 >= len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                if (bytes[i + 2] & 0xC0) != 0x80 {
                    i += 2;
                    continue;
                }
                if i + 3 >= len {
                    if eof {
                        i = len;
                    }
                    break;
                }
                if (bytes[i + 3] & 0xC0) == 0x80 {
                    cnt += 1;
                    i += 4;
                } else {
                    i += 3;
                }
            } else {
                // F5..FF: always invalid.
                i += 1;
            }
        }
        (cnt, i)
    }

    let mut off = 0usize;
    if *carry_len > 0 {
        let mut mini = [0u8; 8];
        let cl = *carry_len;
        mini[..cl].copy_from_slice(&carry[..cl]);
        let take = (4 - cl).min(chunk.len());
        mini[cl..cl + take].copy_from_slice(&chunk[..take]);
        let mlen = cl + take;
        let (cnt, consumed) = scan_utf8_chars(&mini[..mlen], eof && take == chunk.len());
        *m += cnt;
        if consumed < cl {
            // Still incomplete inside carry+mini (e.g. tiny chunk < 3 bytes).
            let rem = mlen - consumed;
            carry[..rem].copy_from_slice(&mini[consumed..mlen]);
            *carry_len = rem;
            return;
        }
        *carry_len = 0;
        off = consumed - cl;
    }
    let rem = &chunk[off..];
    let (cnt, consumed) = scan_utf8_chars(rem, eof);
    *m += cnt;
    if consumed < rem.len() {
        let tail = rem.len() - consumed;
        carry[..tail].copy_from_slice(&rem[consumed..]);
        *carry_len = tail;
    }
}

/// Process a byte slice for `wc -m` (valid UTF-8 chars), `wc -L` (display width), and/or UTF-8 `wc -w`.
/// Maintains up to 3 trailing incomplete UTF-8 bytes in `carry` across chunks.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn wc_utf8_chunk(
    chunk: &[u8],
    carry: &mut [u8; 4],
    carry_len: &mut usize,
    c_locale: bool,
    posix: bool,
    fw: bool,
    fm: bool,
    f_l: bool,
    w: &mut u64,
    in_word: &mut bool,
    m: &mut u64,
    cur_l: &mut u64,
    max_l: &mut u64,
    eof: bool,
) {
    let step_ascii = |b: u8, cur_l: &mut u64, max_l: &mut u64| {
        if matches!(b, b'\n' | b'\r' | 0x0c) {
            if *cur_l > *max_l { *max_l = *cur_l; }
            *cur_l = 0;
        } else if b == b'\t' {
            *cur_l = (*cur_l / 8 + 1) * 8;
        } else if (0x20..0x7f).contains(&b) {
            *cur_l += 1;
        }
    };
    if c_locale {
        if fm { *m += chunk.len() as u64; }
        if f_l {
            for &b in chunk {
                step_ascii(b, cur_l, max_l);
            }
        }
        return;
    }
    let feed_valid = |valid: &str, w: &mut u64, in_word: &mut bool, m: &mut u64, cur_l: &mut u64, max_l: &mut u64| {
        if fm {
            *m += count_utf8_chars_swar(valid.as_bytes());
        }
        if fw || f_l {
            for ch in valid.chars() {
                if fw {
                    if is_wc_utf8_ws(ch, posix) {
                        *in_word = false;
                    } else if !*in_word {
                        *in_word = true;
                        *w += 1;
                    }
                }
                if f_l {
                    if ch.is_ascii() {
                        step_ascii(ch as u8, cur_l, max_l);
                    } else {
                        *cur_l += char_display_width(ch);
                    }
                }
            }
        }
    };
    let mut combined: Vec<u8> = Vec::new();
    let data: &[u8] = if *carry_len > 0 {
        combined.reserve(*carry_len + chunk.len());
        combined.extend_from_slice(&carry[..*carry_len]);
        combined.extend_from_slice(chunk);
        *carry_len = 0;
        &combined
    } else {
        chunk
    };
    let mut pos = 0;
    while pos < data.len() {
        match std::str::from_utf8(&data[pos..]) {
            Ok(valid) => {
                feed_valid(valid, w, in_word, m, cur_l, max_l);
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                if good > 0 {
                    let valid = unsafe { std::str::from_utf8_unchecked(&data[pos..pos + good]) };
                    feed_valid(valid, w, in_word, m, cur_l, max_l);
                    pos += good;
                }
                match e.error_len() {
                    Some(bad_len) => {
                        // Invalid UTF-8 sequence: ignored by GNU `wc -m` and `wc -L`,
                        // treated as non-whitespace word bytes by `wc -w`.
                        if fw && !*in_word {
                            *in_word = true;
                            *w += 1;
                        }
                        pos += bad_len;
                    }
                    None => {
                        if eof {
                            if fw && pos < data.len() && !*in_word {
                                *in_word = true;
                                *w += 1;
                            }
                            break;
                        }
                        let rem = data.len() - pos;
                        carry[..rem].copy_from_slice(&data[pos..]);
                        *carry_len = rem;
                        break;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WcTotal {
    Auto,
    Always,
    Only,
    Never,
}

const WC_WS_ASCII: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b' ' as usize] = 1;
    t[b'\t' as usize] = 1;
    t[b'\n' as usize] = 1;
    t[b'\r' as usize] = 1;
    t[0x0b] = 1;
    t[0x0c] = 1;
    t
};

const WC_WS_C_NONPOSIX: [u8; 256] = {
    let mut t = WC_WS_ASCII;
    t[0xa0] = 1;
    t
};

#[inline]
fn wc_count_words_lut(chunk: &[u8], lut: &[u8; 256], in_word: &mut bool) -> u64 {
    let mut prev_ws = (!*in_word) as u8;
    let mut w_add = 0usize;
    for &b in chunk {
        let cur_ws = lut[b as usize];
        w_add += (prev_ws & (cur_ws ^ 1)) as usize;
        prev_ws = cur_ws;
    }
    *in_word = prev_ws == 0;
    w_add as u64
}

/// SWAR check: returns `true` iff every byte in `s` is printable ASCII (`0x20..=0x7E`).
#[inline]
fn is_printable_ascii_swar(s: &[u8]) -> bool {
    let mut i = 0usize;
    let len = s.len();
    while i + 8 <= len {
        let w = u64::from_ne_bytes(s[i..i + 8].try_into().unwrap());
        // Catch any byte >= 0x7F: either high bit set in w or in w + 0x0101...
        if ((w.wrapping_add(0x0101_0101_0101_0101) | w) & 0x8080_8080_8080_8080) != 0 {
            return false;
        }
        // Given all bytes <= 0x7E, catch any byte < 0x20: subtraction borrows into high bit.
        if (w.wrapping_sub(0x2020_2020_2020_2020) & 0x8080_8080_8080_8080) != 0 {
            return false;
        }
        i += 8;
    }
    while i < len {
        let b = s[i];
        if b < 0x20 || b >= 0x7F {
            return false;
        }
        i += 1;
    }
    true
}

/// Fast `wc -L` scanner for chunks of printable ASCII lines delimited by `\n`.
/// Advances `cur_l` and `max_l` across every leading printable-ASCII line in `chunk`
/// and returns the byte offset where a non-printable or non-ASCII byte was first encountered
/// (or `chunk.len()` if the whole chunk was handled).
#[inline]
fn wc_max_line_ascii_prefix(chunk: &[u8], cur_l: &mut u64, max_l: &mut u64) -> usize {
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', chunk) {
        let line = &chunk[start..nl];
        if !is_printable_ascii_swar(line) {
            return start;
        }
        let w = *cur_l + line.len() as u64;
        if w > *max_l {
            *max_l = w;
        }
        *cur_l = 0;
        start = nl + 1;
    }
    let tail = &chunk[start..];
    if is_printable_ascii_swar(tail) {
        *cur_l += tail.len() as u64;
        chunk.len()
    } else {
        start
    }
}

fn wc_count_reader<R: std::io::Read>(
    mut rd: R,
    fl: bool,
    fw: bool,
    fm: bool,
    f_l: bool,
    c_locale: bool,
    posix: bool,
    stack_buf: &mut [u8; 4096],
    heap_buf: &mut Vec<u8>,
) -> Result<(u64, u64, u64, u64, u64), std::io::Error> {
    let (mut l, mut w, mut c, mut m, mut max_l, mut cur_l) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut in_word = false;
    let mut utf8_carry = [0u8; 4];
    let mut utf8_carry_len = 0usize;
    let c_lut = if posix { &WC_WS_ASCII } else { &WC_WS_C_NONPOSIX };
    loop {
        let slice: &mut [u8] = if heap_buf.is_empty() { stack_buf.as_mut_slice() } else { heap_buf.as_mut_slice() };
        let n = match rd.read(slice) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let chunk = &slice[..n];
        c += n as u64;
        if fl {
            l += memchr::memchr_iter(b'\n', chunk).count() as u64;
        }
        if c_locale {
            if fm {
                m += n as u64;
            }
            if f_l {
                let done = if utf8_carry_len == 0 {
                    wc_max_line_ascii_prefix(chunk, &mut cur_l, &mut max_l)
                } else {
                    0
                };
                if done < chunk.len() {
                    wc_utf8_chunk(
                        &chunk[done..],
                        &mut utf8_carry,
                        &mut utf8_carry_len,
                        true,
                        posix,
                        false,
                        false,
                        true,
                        &mut w,
                        &mut in_word,
                        &mut m,
                        &mut cur_l,
                        &mut max_l,
                        false,
                    );
                }
            }
            if fw {
                w += wc_count_words_lut(chunk, c_lut, &mut in_word);
            }
        } else {
            let done_l = if f_l && utf8_carry_len == 0 {
                wc_max_line_ascii_prefix(chunk, &mut cur_l, &mut max_l)
            } else {
                0
            };
            if f_l && done_l == chunk.len() {
                // Entire chunk was printable ASCII + `\n`: 1 byte = 1 char and pure ASCII words.
                if fm {
                    m += n as u64;
                }
                if fw {
                    w += wc_count_words_lut(chunk, &WC_WS_ASCII, &mut in_word);
                }
            } else if f_l {
                if done_l > 0 {
                    if fm {
                        m += done_l as u64;
                    }
                    if fw {
                        w += wc_count_words_lut(&chunk[..done_l], &WC_WS_ASCII, &mut in_word);
                    }
                }
                wc_utf8_chunk(
                    &chunk[done_l..],
                    &mut utf8_carry,
                    &mut utf8_carry_len,
                    false,
                    posix,
                    fw,
                    fm,
                    true,
                    &mut w,
                    &mut in_word,
                    &mut m,
                    &mut cur_l,
                    &mut max_l,
                    false,
                );
            } else {
                let use_utf8 = (fm || fw) && (utf8_carry_len > 0 || !chunk.is_ascii());
                if use_utf8 {
                    if fm && !fw {
                        wc_utf8_chars_only(chunk, &mut utf8_carry, &mut utf8_carry_len, &mut m, false);
                    } else {
                        wc_utf8_chunk(
                            chunk,
                            &mut utf8_carry,
                            &mut utf8_carry_len,
                            false,
                            posix,
                            fw,
                            fm,
                            false,
                            &mut w,
                            &mut in_word,
                            &mut m,
                            &mut cur_l,
                            &mut max_l,
                            false,
                        );
                    }
                } else {
                    if fm {
                        m += n as u64;
                    }
                    if fw {
                        w += wc_count_words_lut(chunk, &WC_WS_ASCII, &mut in_word);
                    }
                }
            }
        }
        if heap_buf.is_empty() && n == stack_buf.len() {
            heap_buf.resize(256 * 1024, 0);
        }
    }
    if utf8_carry_len > 0 {
        wc_utf8_chunk(
            &[],
            &mut utf8_carry,
            &mut utf8_carry_len,
            c_locale,
            posix,
            fw && !c_locale,
            fm,
            f_l,
            &mut w,
            &mut in_word,
            &mut m,
            &mut cur_l,
            &mut max_l,
            true,
        );
    }
    if cur_l > max_l {
        max_l = cur_l;
    }
    Ok((l, w, c, m, max_l))
}

#[inline(never)]
pub fn wc_with_ctx(args: &[String], io: &Io, cwd: &Path, ctx: Option<&str>) -> i32 {
    let c_locale = ctx.is_some_and(|s| s.contains('C'));
    let posix = ctx.is_some_and(|s| s.contains('P'));
    let (mut fl, mut fw, mut fc, mut fm, mut f_l) = (false, false, false, false, false);
    let mut total_mode = WcTotal::Auto;
    let mut files0_from: Option<String> = None;
    let mut pos_files: Vec<String> = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--lines" { fl = true; }
            else if a == "--words" { fw = true; }
            else if a == "--bytes" { fc = true; }
            else if a == "--chars" { fm = true; }
            else if a == "--max-line-length" { f_l = true; }
            else if a == "--total" || a.starts_with("--total=") {
                let v = if let Some(v) = a.strip_prefix("--total=") {
                    v
                } else {
                    i += 1;
                    match args.get(i) {
                        Some(v) => v.as_str(),
                        None => { io.err("wc: option '--total' requires an argument\n"); return 1; }
                    }
                };
                total_mode = match v {
                    "auto" => WcTotal::Auto,
                    "always" => WcTotal::Always,
                    "only" => WcTotal::Only,
                    "never" => WcTotal::Never,
                    _ => { crate::applets::err_arg_for(io, "wc", &(v), "--total"); return 1; }
                };
            } else if a == "--files0-from" || a.starts_with("--files0-from=") {
                let v = if let Some(v) = a.strip_prefix("--files0-from=") {
                    v.to_string()
                } else {
                    i += 1;
                    match args.get(i) {
                        Some(v) => v.clone(),
                        None => { io.err("wc: option '--files0-from' requires an argument\n"); return 1; }
                    }
                };
                files0_from = Some(v);
            } else if !a.starts_with("--") {
                for c in a[1..].chars() {
                    match c {
                        'l' => fl = true,
                        'w' => fw = true,
                        'c' => fc = true,
                        'm' => fm = true,
                        'L' => f_l = true,
                        _ => { crate::applets::err_invalid_opt(io, "wc", c); return 1; }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "wc", a);
                return 1;
            }
        } else {
            pos_files.push(a.to_string());
        }
        i += 1;
    }
    if !(fl || fw || fc || fm || f_l) {
        fl = true; fw = true; fc = true;
    }

    let mut st = 0;
    let mut from_files0 = false;
    let mut files0_entries = 0usize;
    let files: Vec<String> = if let Some(ref src) = files0_from {
        if !pos_files.is_empty() {
            io.errf(format_args!(
                "wc: extra operand '{}'\nfile operands cannot be combined with --files0-from\n",
                pos_files[0]
            ));
            return 1;
        }
        from_files0 = true;
        let mut rd = match open_reader(src, io, cwd, "wc") {
            Ok(r) => r,
            Err(_) => return 1,
        };
        let mut raw = Vec::new();
        if let Err(e) = rd.read_to_end(&mut raw) {
            crate::applets::err_io(io, "wc", src, &e);
            return 1;
        }
        let mut list = Vec::new();
        let trimmed = raw.strip_suffix(&[0]).unwrap_or(&raw);
        if !raw.is_empty() {
            for (idx, part) in trimmed.split(|&b| b == 0).enumerate() {
                files0_entries += 1;
                if part.is_empty() {
                    io.errf(format_args!("wc: {}:{}: invalid zero-length file name\n", src, idx + 1));
                    st = 1;
                } else if is_dev_stdin(src) && part == b"-" {
                    io.err("wc: when reading file names from stdin, no file name of '-' allowed\n");
                    st = 1;
                } else {
                    list.push(crate::shell::encode_raw_bytes(part));
                }
            }
        }
        list
    } else {
        pos_files
    };

    let no_args = !from_files0 && files.is_empty();
    let files_to_read: Vec<&str> = if no_args {
        vec!["-"]
    } else {
        files.iter().map(|s| s.as_str()).collect()
    };
    let total_input_count = if from_files0 { files0_entries } else { files_to_read.len() };
    let num_cols = fl as usize + fw as usize + fc as usize + fm as usize + f_l as usize;

    #[derive(Default)]
    struct Counts<'a> { l: u64, w: u64, c: u64, m: u64, max_l: u64, name: Option<&'a str> }
    let mut rows: Vec<Counts> = Vec::new();
    let mut tot = Counts { name: Some("total"), ..Counts::default() };
    let single = num_cols == 1 && total_input_count == 1 && total_mode == WcTotal::Auto;
    let mut nonregular = false;

    let bytes_only = fc && !(fl || fw || fm || f_l);
    let can_parallel = files_to_read.len() >= 32 && !files_to_read.iter().any(|f| is_dev_stdin(f));
    let par_threads = if can_parallel {
        std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(8)
            .min(files_to_read.len() / 8)
    } else {
        1
    };
    if par_threads >= 2 {
        enum ParWc {
            Ok { l: u64, w: u64, c: u64, m: u64, max_l: u64, seekable: bool },
            OpenErr { kind: ErrorKind, why: String },
            ReadErr { why: String, seekable: bool },
        }
        let n_files = files_to_read.len();
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<ParWc>>> = (0..n_files).map(|_| std::sync::Mutex::new(None)).collect();
        std::thread::scope(|sc| {
            for _ in 0..par_threads {
                sc.spawn(|| {
                    let mut sbuf = [0u8; 4096];
                    let mut hbuf: Vec<u8> = Vec::new();
                    loop {
                        let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= n_files {
                            break;
                        }
                        let f = files_to_read[idx];
                        let item = match input_file(f, io, cwd) {
                            Err(e) => ParWc::OpenErr {
                                kind: e.kind(),
                                why: io_err(&e),
                            },
                            Ok(file) => {
                                let seekable = crate::builtins::is_seekable_file(&file);
                                if bytes_only && seekable {
                                    if let Ok(meta) = file.metadata() {
                                        if meta.is_file() {
                                            *results[idx].lock().unwrap() = Some(ParWc::Ok {
                                                l: 0, w: 0, c: meta.len(), m: 0, max_l: 0, seekable,
                                            });
                                            continue;
                                        }
                                    }
                                }
                                match wc_count_reader(&file, fl, fw, fm, f_l, c_locale, posix, &mut sbuf, &mut hbuf) {
                                    Ok((l, w, c, m, max_l)) => ParWc::Ok { l, w, c, m, max_l, seekable },
                                    Err(e) => ParWc::ReadErr {
                                        why: io_err(&e),
                                        seekable,
                                    },
                                }
                            }
                        };
                        *results[idx].lock().unwrap() = Some(item);
                    }
                });
            }
        });
        for (idx, cell) in results.into_iter().enumerate() {
            let f = files_to_read[idx];
            match cell.into_inner().unwrap().unwrap() {
                ParWc::OpenErr { kind, why } => {
                    crate::applets::err_path_msg(io, "wc", f, &why);
                    st = 1;
                    if kind == ErrorKind::IsADirectory {
                        nonregular = true;
                        rows.push(Counts { name: Some(f), ..Counts::default() });
                    }
                }
                ParWc::ReadErr { why, seekable } => {
                    crate::applets::err_path_msg(io, "wc", f, &why);
                    st = 1;
                    if !single && !nonregular { nonregular = !seekable; }
                    rows.push(Counts { name: (!no_args).then_some(f), ..Counts::default() });
                }
                ParWc::Ok { l, w, c, m, max_l, seekable } => {
                    if !single && !nonregular { nonregular = !seekable; }
                    tot.l += l; tot.w += w; tot.c += c; tot.m += m; tot.max_l = tot.max_l.max(max_l);
                    rows.push(Counts { l, w, c, m, max_l, name: (!no_args).then_some(f) });
                }
            }
        }
    } else {
        let mut stack_buf = [0u8; 4096];
        let mut heap_buf: Vec<u8> = Vec::new();
        for &f in &files_to_read {
            let rd = match open_reader(f, io, cwd, "wc") {
                Ok(r) => r,
                Err(e) => {
                    st = 1;
                    // GNU wc prints zero counts for a read error, not for an open failure.
                    if e == ErrorKind::IsADirectory {
                        nonregular = true;
                        rows.push(Counts { name: Some(f), ..Counts::default() });
                    }
                    continue;
                }
            };
            let seekable = crate::builtins::is_seekable_file(&rd);
            if !single && !nonregular { nonregular = !seekable; }
            if bytes_only && !is_dev_stdin(f) && seekable {
                if let Ok(meta) = rd.metadata() {
                    if meta.is_file() {
                        let c = meta.len();
                        tot.c += c;
                        rows.push(Counts { c, name: (!no_args).then_some(f), ..Counts::default() });
                        continue;
                    }
                }
            }
            let (l, w, c, m, max_l) = match wc_count_reader(
                &rd, fl, fw, fm, f_l, c_locale, posix, &mut stack_buf, &mut heap_buf,
            ) {
                Ok(t) => t,
                Err(e) => {
                    crate::applets::err_io(io, "wc", f, &e);
                    st = 1;
                    (0, 0, 0, 0, 0)
                }
            };
            tot.l += l; tot.w += w; tot.c += c; tot.m += m; tot.max_l = tot.max_l.max(max_l);
            rows.push(Counts { l, w, c, m, max_l, name: (!no_args).then_some(f) });
        }
    }
    let tot_c = tot.c;
    match total_mode {
        WcTotal::Auto => {
            if total_input_count > 1 {
                rows.push(tot);
            }
        }
        WcTotal::Always => {
            rows.push(tot);
        }
        WcTotal::Only => {
            tot.name = None;
            rows.clear();
            rows.push(tot);
        }
        WcTotal::Never => {}
    }
    // A stream or directory sets a minimum width of seven, except for a
    // single count on one input, --total=only, or --files0-from with only regular files.
    let width = if single || total_mode == WcTotal::Only {
        1usize
    } else if from_files0 && !nonregular {
        1usize
    } else {
        let mut max_v = tot_c;
        for r in &rows {
            if fl { max_v = max_v.max(r.l); }
            if fw { max_v = max_v.max(r.w); }
            if fc { max_v = max_v.max(r.c); }
            if fm { max_v = max_v.max(r.m); }
            if f_l { max_v = max_v.max(r.max_l); }
        }
        let mut w = 1usize;
        let mut x = max_v;
        while x >= 10 { x /= 10; w += 1; }
        w.max(if nonregular { 7 } else { 1 })
    };
    let mut out = String::new();
    for r in &rows {
        use std::fmt::Write as _;
        let mut sep = "";
        for (en, val) in [(fl, r.l), (fw, r.w), (fm, r.m), (fc, r.c), (f_l, r.max_l)] {
            if en {
                let _ = write!(out, "{}{:>w$}", sep, val, w = width);
                sep = " ";
            }
        }
        if let Some(ref n) = r.name {
            out.push(' ');
            out.push_str(n);
        }
        out.push('\n');
    }
    if !io.out(&out) { return SIGPIPE; }
    st
}

/// Zero-pipe / zero-thread in-memory `wc` for stdin-only `$(echo/printf ... | wc ...)`.
/// Returns `None` if files, `--files0-from`, non-auto `--total`, or invalid options appear (caller falls back).
pub fn wc_in_mem(args: &[String], input: &[u8], ctx: Option<&str>) -> Option<(Vec<u8>, i32)> {
    let c_locale = ctx.is_some_and(|s| s.contains('C'));
    let posix = ctx.is_some_and(|s| s.contains('P'));
    let (mut fl, mut fw, mut fc, mut fm, mut f_l) = (false, false, false, false, false);
    let mut done = false;
    for a in args {
        let a = a.as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "--lines" { fl = true; }
            else if a == "--words" { fw = true; }
            else if a == "--bytes" { fc = true; }
            else if a == "--chars" { fm = true; }
            else if a == "--max-line-length" { f_l = true; }
            else if !a.starts_with("--") {
                for c in a[1..].chars() {
                    match c {
                        'l' => fl = true,
                        'w' => fw = true,
                        'c' => fc = true,
                        'm' => fm = true,
                        'L' => f_l = true,
                        _ => return None,
                    }
                }
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    if !(fl || fw || fc || fm || f_l) {
        fl = true; fw = true; fc = true;
    }
    let num_cols = fl as usize + fw as usize + fc as usize + fm as usize + f_l as usize;
    let mut stack_buf = [0u8; 4096];
    let mut heap_buf = Vec::new();
    let (l, w, c, m, max_l) = wc_count_reader(
        input, fl, fw, fm, f_l, c_locale, posix, &mut stack_buf, &mut heap_buf,
    ).ok()?;
    let width = if num_cols == 1 {
        1usize
    } else {
        let mut max_v = c;
        if fl { max_v = max_v.max(l); }
        if fw { max_v = max_v.max(w); }
        if fm { max_v = max_v.max(m); }
        if f_l { max_v = max_v.max(max_l); }
        let mut wd = 1usize;
        let mut x = max_v;
        while x >= 10 { x /= 10; wd += 1; }
        wd.max(7)
    };
    let mut out = String::with_capacity(32);
    use std::fmt::Write as _;
    let mut sep = "";
    for (en, val) in [(fl, l), (fw, w), (fm, m), (fc, c), (f_l, max_l)] {
        if en {
            let _ = write!(out, "{}{:>w$}", sep, val, w = width);
            sep = " ";
        }
    }
    out.push('\n');
    Some((out.into_bytes(), 0))
}

// ========================================================================= sort

#[derive(Clone, Default)]
struct SortFlags {
    reverse: bool,
    numeric: bool,
    general_num: bool,
    human_num: bool,
    month: bool,
    random: bool,
    version: bool,
    ignore_case: bool,
    ignore_blanks: bool,
    dict_order: bool,
    ignore_nonprinting: bool,
}

#[derive(Clone)]
struct KeySpec {
    start_field: usize, // 1-based
    start_char: usize,  // 1-based (0 = unset)
    end_field: Option<usize>,
    end_char: usize,
    start_b: bool,
    end_b: bool,
    flags: SortFlags,
    has_own_flags: bool,
}

fn parse_key_part(s: &str, is_start: bool) -> Option<(usize, usize, SortFlags, bool)> {
    let mut fl = SortFlags::default();
    let mut has_f = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut f = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        f = f * 10 + (bytes[i] - b'0') as usize;
        i += 1;
    }
    if f == 0 { return None; }
    let mut c = 0usize;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let d0 = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            c = c * 10 + (bytes[i] - b'0') as usize;
            i += 1;
        }
        if i == d0 || (is_start && c == 0) {
            return None;
        }
    }
    while i < bytes.len() {
        has_f = true;
        match bytes[i] {
            b'r' => fl.reverse = true,
            b'n' => fl.numeric = true,
            b'g' => fl.general_num = true,
            b'h' => fl.human_num = true,
            b'M' => fl.month = true,
            b'R' => fl.random = true,
            b'V' => fl.version = true,
            b'f' => fl.ignore_case = true,
            b'b' => fl.ignore_blanks = true,
            b'd' => fl.dict_order = true,
            b'i' => fl.ignore_nonprinting = true,
            _ => return None,
        }
        i += 1;
    }
    Some((f, c, fl, has_f))
}

fn parse_key(s: &str) -> Option<KeySpec> {
    let (a, b) = match s.split_once(',') {
        Some((x, y)) => (x, Some(y)),
        None => (s, None),
    };
    let (sf, sc, mut fl, mut has_f) = parse_key_part(a, true)?;
    let start_b = fl.ignore_blanks;
    let mut end_b = false;
    let (ef, ec) = if let Some(bp) = b {
        let (ef, ec, fl2, hf2) = parse_key_part(bp, false)?;
        end_b = fl2.ignore_blanks;
        if hf2 {
            has_f = true;
            fl.reverse |= fl2.reverse;
            fl.numeric |= fl2.numeric;
            fl.general_num |= fl2.general_num;
            fl.human_num |= fl2.human_num;
            fl.month |= fl2.month;
            fl.random |= fl2.random;
            fl.version |= fl2.version;
            fl.ignore_case |= fl2.ignore_case;
            fl.dict_order |= fl2.dict_order;
            fl.ignore_nonprinting |= fl2.ignore_nonprinting;
        }
        (Some(ef), ec)
    } else {
        (None, 0)
    };
    Some(KeySpec {
        start_field: sf,
        start_char: sc,
        end_field: ef,
        end_char: ec,
        start_b,
        end_b,
        flags: fl,
        has_own_flags: has_f,
    })
}

#[inline]
fn extract_one_delim_field(line: &[u8], delim: u8, fidx: usize) -> &[u8] {
    if fidx == 0 {
        return match memchr::memchr(delim, line) {
            Some(pos) => &line[..pos],
            None => line,
        };
    }
    let mut start = 0usize;
    let mut cur = 0usize;
    for pos in memchr::memchr_iter(delim, line) {
        if cur == fidx {
            return &line[start..pos];
        }
        cur += 1;
        start = pos + 1;
    }
    if cur == fidx { &line[start..] } else { b"" }
}

/// Zero-allocation field-range extractor for `sort -k`.
#[inline]
fn extract_key<'a>(line: &'a [u8], ks: &KeySpec, delim: Option<u8>, ignore_blanks: bool) -> &'a [u8] {
    let sidx = ks.start_field.saturating_sub(1);
    let eidx = ks.end_field.map(|ef| ef.saturating_sub(1));
    let mut start_span: Option<(usize, usize)> = None;
    let mut end_span: Option<(usize, usize)> = None;
    let stop_at = eidx.map_or(sidx, |e| e.max(sidx));

    if let Some(d) = delim {
        let mut field_no = 0usize;
        let mut st = 0usize;
        for i in memchr::memchr_iter(d, line) {
            if field_no == sidx { start_span = Some((st, i)); }
            if eidx == Some(field_no) { end_span = Some((st, i)); }
            if field_no >= stop_at {
                field_no += 1;
                break;
            }
            field_no += 1;
            st = i + 1;
        }
        if start_span.is_none() && field_no == sidx {
            start_span = Some((st, line.len()));
        }
        if eidx == Some(field_no) && end_span.is_none() {
            end_span = Some((st, line.len()));
        }
    } else {
        let mut field_no = 0usize;
        let mut i = 0usize;
        while i < line.len() {
            let st = i;
            while i < line.len() && (line[i] == b' ' || line[i] == b'\t') { i += 1; }
            if i == line.len() { break; }
            while i < line.len() && line[i] != b' ' && line[i] != b'\t' { i += 1; }
            if field_no == sidx { start_span = Some((st, i)); }
            if eidx == Some(field_no) { end_span = Some((st, i)); }
            if field_no >= stop_at { break; }
            field_no += 1;
        }
    }

    let Some((mut start, _)) = start_span else {
        return b"";
    };
    let eff_start_b = if ks.has_own_flags { ks.start_b } else { ignore_blanks };
    let eff_end_b = if ks.has_own_flags { ks.end_b } else { ignore_blanks };
    if eff_start_b {
        while start < line.len() && (line[start] == b' ' || line[start] == b'\t') {
            start += 1;
        }
    }
    if ks.start_char > 1 {
        start = (start + ks.start_char - 1).min(line.len());
    }
    let end = match eidx {
        None => line.len(),
        Some(_) => match end_span {
            None => line.len(),
            Some((mut e0, e1)) => {
                if ks.end_char > 0 {
                    if eff_end_b {
                        while e0 < line.len() && (line[e0] == b' ' || line[e0] == b'\t') { e0 += 1; }
                    }
                    (e0 + ks.end_char).min(line.len())
                } else {
                    e1
                }
            }
        },
    };
    if start >= end { b"" } else { &line[start..end] }
}

#[inline]
fn leading_num_exact(b: &[u8], num_loc: (u8, u8)) -> (f64, bool) {
    let (v, ex, _) = leading_num_exact_end(b, num_loc);
    (v, ex)
}

#[inline]
fn leading_num_exact_end(b: &[u8], num_loc: (u8, u8)) -> (f64, bool, usize) {
    const POW10_F64: [f64; 15] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7,
        1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14,
    ];
    let (dec, thou) = num_loc;
    let mut i = 0;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') { i += 1; }
    let start = i;
    let neg = i < b.len() && b[i] == b'-';
    if neg { i += 1; }
    let mut mant: u64 = 0;
    let mut ndig: usize = 0;
    let mut fdig: usize = 0;
    let mut dot = false;
    let mut saw_thou = false;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_digit() {
            if ndig < 15 {
                mant = mant * 10 + (c - b'0') as u64;
            }
            ndig += 1;
            fdig += dot as usize;
            i += 1;
        } else if c == dec && !dot {
            dot = true;
            i += 1;
        } else if thou != 0 && !dot && ndig > 0 && c == thou {
            saw_thou = true;
            i += 1;
        } else {
            break;
        }
    }
    if ndig == 0 {
        return (0.0, true, i);
    }
    if !dot {
        if ndig <= 15 {
            let v = mant as f64;
            return (if neg { -v } else { v }, true, i);
        }
    } else if !saw_thou && ndig <= 14 {
        let v = (mant as f64) / POW10_F64[fdig];
        return (if neg { -v } else { v }, true, i);
    }
    if dec == b'.' && !saw_thou {
        let n = std::str::from_utf8(&b[start..i]).ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        return (n, false, i);
    }
    let mut norm = Vec::with_capacity(i - start);
    let mut past_dec = false;
    for &c in &b[start..i] {
        if thou != 0 && !past_dec && c == thou {
            continue;
        }
        if !past_dec && c == dec {
            past_dec = true;
            norm.push(b'.');
        } else {
            norm.push(c);
        }
    }
    let n = std::str::from_utf8(&norm).ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    (n, false, i)
}

#[inline(always)]
fn f64_sort_key(v: f64, rev: bool) -> u64 {
    let v = if v == 0.0 { 0.0 } else { v };
    let b = v.to_bits();
    let k = if (b >> 63) != 0 { !b } else { b ^ (1u64 << 63) };
    if rev { !k } else { k }
}

/// Exact arbitrary-precision numeric string comparator (GNU `strnumcmp` semantics).
/// Used as tie-breaker whenever `f64` sort keys compare equal (>53-bit ints, tiny decimals, ±inf).
#[inline(never)]
fn cmp_num_str(a: &[u8], b: &[u8], num_loc: (u8, u8)) -> Ordering {
    let (dec, thou) = num_loc;
    if thou == 0 {
        #[inline]
        fn parse_parts(s: &[u8], dec: u8) -> (i8, &[u8], &[u8]) {
            let mut i = 0;
            while i < s.len() && (s[i] == b' ' || s[i] == b'\t') { i += 1; }
            let neg = i < s.len() && s[i] == b'-';
            if neg { i += 1; }
            while i < s.len() && s[i] == b'0' { i += 1; }
            let int_start = i;
            while i < s.len() && s[i].is_ascii_digit() { i += 1; }
            let int_part = &s[int_start..i];
            let mut frac_part: &[u8] = b"";
            if i < s.len() && s[i] == dec {
                i += 1;
                let fstart = i;
                while i < s.len() && s[i].is_ascii_digit() { i += 1; }
                let mut fend = i;
                while fend > fstart && s[fend - 1] == b'0' { fend -= 1; }
                frac_part = &s[fstart..fend];
            }
            if int_part.is_empty() && frac_part.is_empty() {
                (0, b"", b"")
            } else if neg {
                (-1, int_part, frac_part)
            } else {
                (1, int_part, frac_part)
            }
        }
        let (sa, ia, fa) = parse_parts(a, dec);
        let (sb, ib, fb) = parse_parts(b, dec);
        if sa != sb {
            return sa.cmp(&sb);
        }
        if sa == 0 {
            return Ordering::Equal;
        }
        let mag = ia.len().cmp(&ib.len()).then_with(|| ia.cmp(&ib)).then_with(|| fa.cmp(fb));
        return if sa < 0 { mag.reverse() } else { mag };
    }
    fn parse_parts_thou(s: &[u8], dec: u8, thou: u8) -> (i8, Vec<u8>, &[u8]) {
        let mut i = 0;
        while i < s.len() && (s[i] == b' ' || s[i] == b'\t') { i += 1; }
        let neg = i < s.len() && s[i] == b'-';
        if neg { i += 1; }
        let mut int_part = Vec::new();
        let mut saw_dig = false;
        while i < s.len() {
            let c = s[i];
            if c.is_ascii_digit() {
                saw_dig = true;
                if c != b'0' || !int_part.is_empty() {
                    int_part.push(c);
                }
                i += 1;
            } else if saw_dig && c == thou {
                i += 1;
            } else {
                break;
            }
        }
        let mut frac_part: &[u8] = b"";
        if i < s.len() && s[i] == dec {
            i += 1;
            let fstart = i;
            while i < s.len() && s[i].is_ascii_digit() { i += 1; }
            let mut fend = i;
            while fend > fstart && s[fend - 1] == b'0' { fend -= 1; }
            frac_part = &s[fstart..fend];
        }
        if int_part.is_empty() && frac_part.is_empty() {
            (0, int_part, b"")
        } else if neg {
            (-1, int_part, frac_part)
        } else {
            (1, int_part, frac_part)
        }
    }
    let (sa, ia, fa) = parse_parts_thou(a, dec, thou);
    let (sb, ib, fb) = parse_parts_thou(b, dec, thou);
    if sa != sb {
        return sa.cmp(&sb);
    }
    if sa == 0 {
        return Ordering::Equal;
    }
    let mag = ia.len().cmp(&ib.len()).then_with(|| ia.cmp(&ib)).then_with(|| fa.cmp(fb));
    if sa < 0 { mag.reverse() } else { mag }
}

#[inline]
fn cmp_num_key(lines: &[&[u8]], ia: u32, ib: u32, key: Option<&KeySpec>, delim: Option<u8>, ignore_blanks: bool, num_loc: (u8, u8)) -> Ordering {
    let (ka, kb) = if let Some(ks) = key {
        (extract_key(lines[ia as usize], ks, delim, ignore_blanks),
         extract_key(lines[ib as usize], ks, delim, ignore_blanks))
    } else {
        (lines[ia as usize], lines[ib as usize])
    };
    cmp_num_str(ka, kb, num_loc)
}

#[inline(always)]
fn cmp_num_rec(
    lines: &[&[u8]], a: (u64, u32), b: (u64, u32),
    key: Option<&KeySpec>, delim: Option<u8>, ignore_blanks: bool,
    key_rev: bool, stable: bool, line_rev: bool, all_exact: bool, num_loc: (u8, u8),
) -> Ordering {
    a.0.cmp(&b.0).then_with(|| {
        let ord = if all_exact {
            Ordering::Equal
        } else {
            let o = cmp_num_key(lines, a.1, b.1, key, delim, ignore_blanks, num_loc);
            if key_rev { o.reverse() } else { o }
        };
        if ord != Ordering::Equal {
            ord
        } else if stable {
            a.1.cmp(&b.1)
        } else if line_rev {
            lines[b.1 as usize].cmp(lines[a.1 as usize])
        } else {
            lines[a.1 as usize].cmp(lines[b.1 as usize])
        }
    })
}

fn par_sort_num(
    lines: &[&[u8]], src: &mut [(u64, u32)], tmp: &mut [(u64, u32)], depth: u8,
    key: Option<&KeySpec>, delim: Option<u8>, ignore_blanks: bool,
    key_rev: bool, stable: bool, line_rev: bool, all_exact: bool, num_loc: (u8, u8),
) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_num_rec(lines, a, b, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_num(lines, sb, tb, depth - 1, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc));
        par_sort_num(lines, sa, ta, depth - 1, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc);
        let _ = h.join();
    });
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        if cmp_num_rec(lines, sa[i], sb[j], key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc) != Ordering::Greater {
            tmp[k] = sa[i];
            i += 1;
        } else {
            tmp[k] = sb[j];
            j += 1;
        }
        k += 1;
    }
    let ra = sa.len() - i;
    if ra > 0 { tmp[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
    let rb = sb.len() - j;
    if rb > 0 { tmp[k..k + rb].copy_from_slice(&sb[j..]); }
    src.copy_from_slice(tmp);
}

/// GNU `sort -g` general numeric key: returns `(class, value)` where
/// `0` = non-numeric (sorts before NaN), `1` = NaN (sorts before -inf), `2` = finite/±inf.
#[inline]
fn parse_general_num(b: &[u8]) -> (u8, f64) {
    let s = std::str::from_utf8(b).unwrap_or("").trim_start();
    let tok = s.split_whitespace().next().unwrap_or("");
    if tok.is_empty() {
        return (0, 0.0);
    }
    let (neg, rest) = if let Some(r) = tok.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = tok.strip_prefix('+') {
        (false, r)
    } else {
        (false, tok)
    };
    if rest.starts_with("0x") || rest.starts_with("0X") {
        if let Some((v, _)) = crate::builtins::parse_hex_float_prefix(tok) {
            return if v.is_nan() { (1, 0.0) } else { (2, v) };
        }
    }
    if rest.len() >= 3 {
        let lo3 = [rest.as_bytes()[0].to_ascii_lowercase(), rest.as_bytes()[1].to_ascii_lowercase(), rest.as_bytes()[2].to_ascii_lowercase()];
        if &lo3 == b"nan" {
            return (1, 0.0);
        }
        if &lo3 == b"inf" {
            return (2, if neg { f64::NEG_INFINITY } else { f64::INFINITY });
        }
    }
    if let Ok(v) = tok.parse::<f64>() {
        return if v.is_nan() { (1, 0.0) } else { (2, v) };
    }
    let bytes = tok.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut has_dig = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_dig = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_dig = true;
            i += 1;
        }
    }
    if has_dig && i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let save = i;
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            i = save;
        }
    }
    if has_dig {
        match tok[..i].parse::<f64>() {
            Ok(v) if v.is_nan() => (1, 0.0),
            Ok(v) => (2, v),
            Err(_) => (0, 0.0),
        }
    } else {
        (0, 0.0)
    }
}

/// GNU `sort -h` (`human_numcompare`): compares `(sign_rank, signed_unit_rank, magnitude)`.
/// All zeroes compare equal regardless of suffix (`0K == 0`); nonzero values order by SI unit
/// rank (`none < K/k < M < G < T < P < E < Z < Y < R < Q`, inverted for negatives) before value.
#[inline]
fn parse_human_key<'a>(b: &'a [u8], num_loc: (u8, u8)) -> (i8, i8, f64, &'a [u8], bool) {
    let (v, exact, end_i) = leading_num_exact_end(b, num_loc);
    if v == 0.0 {
        return (0, 0, 0.0, b, true);
    }
    let unit: i8 = match b.get(end_i).copied() {
        Some(b'K' | b'k') => 1,
        Some(b'M') => 2,
        Some(b'G') => 3,
        Some(b'T') => 4,
        Some(b'P') => 5,
        Some(b'E') => 6,
        Some(b'Z') => 7,
        Some(b'Y') => 8,
        Some(b'R') => 9,
        Some(b'Q') => 10,
        _ => 0,
    };
    if v < 0.0 {
        (-1, -unit, v, b, exact)
    } else {
        (1, unit, v, b, exact)
    }
}

#[derive(Clone, Copy)]
struct HumRec {
    val_bits: u64,
    idx: u32,
    tag: u8,
}

#[inline]
fn make_hum_rec(kslice: &[u8], idx: u32, rev: bool, num_loc: (u8, u8)) -> (HumRec, bool) {
    let (sr, su, val, _, ex) = parse_human_key(kslice, num_loc);
    let mut tag = ((sr + 1) as u8) * 32 + ((su + 15) as u8);
    if rev {
        tag = 255 - tag;
    }
    let val_bits = f64_sort_key(val, rev);
    (HumRec { val_bits, idx, tag }, ex)
}

#[inline(always)]
fn cmp_hum_rec(
    lines: &[&[u8]], a: HumRec, b: HumRec,
    key: Option<&KeySpec>, delim: Option<u8>, ignore_blanks: bool,
    key_rev: bool, stable: bool, line_rev: bool, all_exact: bool, num_loc: (u8, u8),
) -> Ordering {
    a.tag.cmp(&b.tag).then_with(|| a.val_bits.cmp(&b.val_bits)).then_with(|| {
        let ord = if all_exact {
            Ordering::Equal
        } else {
            let o = cmp_num_key(lines, a.idx, b.idx, key, delim, ignore_blanks, num_loc);
            if key_rev { o.reverse() } else { o }
        };
        if ord != Ordering::Equal {
            ord
        } else if stable {
            a.idx.cmp(&b.idx)
        } else if line_rev {
            lines[b.idx as usize].cmp(lines[a.idx as usize])
        } else {
            lines[a.idx as usize].cmp(lines[b.idx as usize])
        }
    })
}

fn par_sort_hum(
    lines: &[&[u8]], src: &mut [HumRec], tmp: &mut [HumRec], depth: u8,
    key: Option<&KeySpec>, delim: Option<u8>, ignore_blanks: bool,
    key_rev: bool, stable: bool, line_rev: bool, all_exact: bool, num_loc: (u8, u8),
) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_hum_rec(lines, a, b, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_hum(lines, sb, tb, depth - 1, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc));
        par_sort_hum(lines, sa, ta, depth - 1, key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc);
        let _ = h.join();
    });
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        if cmp_hum_rec(lines, sa[i], sb[j], key, delim, ignore_blanks, key_rev, stable, line_rev, all_exact, num_loc) != Ordering::Greater {
            tmp[k] = sa[i];
            i += 1;
        } else {
            tmp[k] = sb[j];
            j += 1;
        }
        k += 1;
    }
    let ra = sa.len() - i;
    if ra > 0 { tmp[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
    let rb = sb.len() - j;
    if rb > 0 { tmp[k..k + rb].copy_from_slice(&sb[j..]); }
    src.copy_from_slice(tmp);
}

/// GNU `sort -M`: unknown = 0 (before JAN), JAN..DEC = 1..12 (case-insensitive, leading blanks ignored).
#[inline]
fn parse_month(mut b: &[u8]) -> u8 {
    while b.first().is_some_and(|c| *c == b' ' || *c == b'\t') { b = &b[1..]; }
    if b.len() < 3 { return 0; }
    let tri = [b[0].to_ascii_uppercase(), b[1].to_ascii_uppercase(), b[2].to_ascii_uppercase()];
    match &tri {
        b"JAN" => 1, b"FEB" => 2, b"MAR" => 3, b"APR" => 4,
        b"MAY" => 5, b"JUN" => 6, b"JUL" => 7, b"AUG" => 8,
        b"SEP" => 9, b"OCT" => 10, b"NOV" => 11, b"DEC" => 12,
        _ => 0,
    }
}

/// Deterministic-per-invocation hash for GNU `sort -R` (identical keys group together).
#[inline]
fn hash_random_key(b: &[u8], seed: u64) -> u64 {
    let mut h = seed ^ 0xcbf29ce484222325u64;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58476d1ce4e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d049bb133111eb);
    h ^ (h >> 31)
}

// File-version order: compare the stem before archive suffixes (.tar.gz),
// then the whole key. Compute the suffix boundary once, not on each comparison.
fn version_stem(s: &[u8]) -> usize {
    // A leading dot belongs to the name. A later dot tentatively starts
    // a suffix: a digit or a second dot immediately after it cancels it.
    let mut end = s.len();
    let mut after_dot = false;
    for (i, &c) in s.iter().enumerate().skip(1) {
        if c == b'.' && !after_dot {
            end = end.min(i);
            after_dot = true;
        } else {
            if !(c.is_ascii_alphabetic() || c == b'~' || (!after_dot && c.is_ascii_digit())) {
                end = s.len();
            }
            after_dot = false;
        }
    }
    end
}

// Cache the first digit run in the stem. Only use unequal values after an
// exact prefix match; saturation and unusually long prefixes fall back to
// the lossless comparator. Keep the offset small so PreKey stays compact.
fn version_number(s: &[u8]) -> (u16, u32) {
    let Some(i) = s.iter().position(u8::is_ascii_digit) else { return (0, 0) };
    let Ok(offset) = u16::try_from(i) else { return (0, 0) };
    let mut n = 0u32;
    for &b in &s[i..] {
        if !b.is_ascii_digit() { break; }
        n = n.saturating_mul(10).saturating_add(u32::from(b - b'0'));
    }
    (offset, n)
}

fn cmp_version(mut a: &[u8], mut b: &[u8]) -> Ordering {
    fn rank(c: Option<&u8>) -> i16 {
        match c.copied() {
            Some(b'~') => -1,
            None | Some(b'0'..=b'9') => 0,
            Some(c) if c.is_ascii_alphabetic() => c as i16,
            Some(c) => 256 + c as i16,
        }
    }
    while !a.is_empty() || !b.is_empty() {
        while a.first().is_some_and(|c| !c.is_ascii_digit()) || b.first().is_some_and(|c| !c.is_ascii_digit()) {
            let ord = rank(a.first()).cmp(&rank(b.first()));
            if ord != Ordering::Equal { return ord; }
            a = &a[1..];
            b = &b[1..];
        }
        // Compare arbitrarily long digit runs without parsing or allocating.
        while a.first() == Some(&b'0') { a = &a[1..]; }
        while b.first() == Some(&b'0') { b = &b[1..]; }
        let mut diff = Ordering::Equal;
        while a.first().is_some_and(u8::is_ascii_digit) && b.first().is_some_and(u8::is_ascii_digit) {
            if diff == Ordering::Equal { diff = a[0].cmp(&b[0]); }
            a = &a[1..];
            b = &b[1..];
        }
        if a.first().is_some_and(u8::is_ascii_digit) { return Ordering::Greater; }
        if b.first().is_some_and(u8::is_ascii_digit) { return Ordering::Less; }
        if diff != Ordering::Equal { return diff; }
    }
    Ordering::Equal
}

fn version_order(a: &[u8], ai: usize, b: &[u8], bi: usize) -> Ordering {
    fn group(s: &[u8]) -> u8 {
        match s { b"" => 0, b"." => 1, b".." => 2, [b'.', ..] => 3, _ => 4 }
    }
    let ord = group(a).cmp(&group(b));
    if ord != Ordering::Equal { return ord; }
    let (x, y) = (&a[..ai], &b[..bi]);
    let ord = if (ai != a.len() || bi != b.len()) && x == y { cmp_version(a, b) } else { cmp_version(x, y) };
    // Git for Windows coreutils 8.32 retains different zero spellings even with -u.
    ord.then_with(|| a.cmp(b))
}

pub fn cmp_file_version(a: &[u8], b: &[u8]) -> Ordering {
    version_order(a, version_stem(a), b, version_stem(b))
}

/// Pre-computed Schwartzian sort key (computed once per line instead of O(N log N) times).
enum PreKey<'a> {
    Raw(&'a [u8]),
    Num(f64, &'a [u8], bool),
    GenNum(u8, f64),
    Human(i8, i8, f64, &'a [u8], bool),
    Month(u8),
    Rand(u64, &'a [u8]),
    Version(&'a [u8], usize, u16, u32),
    Folded(Vec<u8>),
}

impl<'a> PreKey<'a> {
    #[inline]
    fn build(mut slice: &'a [u8], fl: &SortFlags, rand_seed: u64, num_loc: (u8, u8)) -> Self {
        if fl.ignore_blanks {
            while slice.first().is_some_and(|c| *c == b' ' || *c == b'\t') { slice = &slice[1..]; }
        }
        if fl.numeric {
            let (v, exact) = leading_num_exact(slice, num_loc);
            PreKey::Num(v, slice, exact)
        } else if fl.general_num {
            let (cls, v) = parse_general_num(slice);
            PreKey::GenNum(cls, v)
        } else if fl.human_num {
            let (sr, ur, v, sb, ex) = parse_human_key(slice, num_loc);
            PreKey::Human(sr, ur, v, sb, ex)
        } else if fl.month {
            PreKey::Month(parse_month(slice))
        } else if fl.random {
            PreKey::Rand(hash_random_key(slice, rand_seed), slice)
        } else if fl.version {
            let end = version_stem(slice);
            let (prefix, number) = version_number(&slice[..end]);
            PreKey::Version(slice, end, prefix, number)
        } else if fl.ignore_case || fl.dict_order || fl.ignore_nonprinting {
            let v: Vec<u8> = slice.iter().copied()
                .filter(|c| (!fl.dict_order || c.is_ascii_alphanumeric() || *c == b' ' || *c == b'\t')
                    && (!fl.ignore_nonprinting || (*c >= 0x20 && *c <= 0x7e)))
                .map(|c| if fl.ignore_case { c.to_ascii_uppercase() } else { c })
                .collect();
            PreKey::Folded(v)
        } else {
            PreKey::Raw(slice)
        }
    }

    #[inline]
    fn cmp_with(&self, other: &Self, reverse: bool, num_loc: (u8, u8)) -> Ordering {
        let ord = match (self, other) {
            (PreKey::Raw(a), PreKey::Raw(b)) => a.cmp(b),
            (PreKey::Num(a, sa, ea), PreKey::Num(b, sb, eb)) => {
                a.partial_cmp(b).unwrap_or(Ordering::Equal).then_with(|| {
                    if *ea && *eb { Ordering::Equal } else { cmp_num_str(sa, sb, num_loc) }
                })
            }
            (PreKey::GenNum(ca, a), PreKey::GenNum(cb, b)) => {
                ca.cmp(cb).then_with(|| if *ca == 2 { a.partial_cmp(b).unwrap_or(Ordering::Equal) } else { Ordering::Equal })
            }
            (PreKey::Human(sra, ura, a, sa, ea), PreKey::Human(srb, urb, b, sb, eb)) => {
                sra.cmp(srb).then_with(|| ura.cmp(urb)).then_with(|| {
                    a.partial_cmp(b).unwrap_or(Ordering::Equal).then_with(|| {
                        if *ea && *eb { Ordering::Equal } else { cmp_num_str(sa, sb, num_loc) }
                    })
                })
            }
            (PreKey::Month(a), PreKey::Month(b)) => a.cmp(b),
            (PreKey::Rand(ha, a), PreKey::Rand(hb, b)) => ha.cmp(hb).then_with(|| a.cmp(b)),
            (PreKey::Version(a, ai, ap, an), PreKey::Version(b, bi, bp, bn)) => {
                if an != bn && *an != 0 && *bn != 0 && ap == bp
                    && (*ap == 0 || a[..*ap as usize] == b[..*bp as usize]) {
                    an.cmp(bn)
                } else { version_order(a, *ai, b, *bi) }
            }
            (PreKey::Folded(a), PreKey::Folded(b)) => a.cmp(b),
            _ => Ordering::Equal,
        };
        if reverse { ord.reverse() } else { ord }
    }
}

#[derive(Clone, Copy)]
struct PlainRec {
    prefix: u64,
    off: u32,
    len: u32,
}

#[inline]
fn make_plain_rec(data: &[u8], off: usize, len: usize) -> PlainRec {
    let s = &data[off..off + len];
    let prefix = if len >= 8 {
        u64::from_be_bytes(s[..8].try_into().unwrap())
    } else {
        let mut b = [0u8; 8];
        b[..len].copy_from_slice(s);
        u64::from_be_bytes(b)
    };
    PlainRec { prefix, off: off as u32, len: len as u32 }
}

#[inline(always)]
fn cmp_plain(data: &[u8], a: PlainRec, b: PlainRec, rev: bool) -> Ordering {
    let ord = a.prefix.cmp(&b.prefix).then_with(|| {
        if a.len <= 8 || b.len <= 8 {
            a.len.cmp(&b.len)
        } else {
            let sa = &data[a.off as usize + 8..a.off as usize + a.len as usize];
            let sb = &data[b.off as usize + 8..b.off as usize + b.len as usize];
            sa.cmp(sb)
        }
    });
    if rev { ord.reverse() } else { ord }
}

fn merge_plain_into(data: &[u8], a: &[PlainRec], b: &[PlainRec], dst: &mut [PlainRec], rev: bool) {
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        if cmp_plain(data, a[i], b[j], rev) != Ordering::Greater {
            dst[k] = a[i];
            i += 1;
        } else {
            dst[k] = b[j];
            j += 1;
        }
        k += 1;
    }
    let ra = a.len() - i;
    if ra > 0 { dst[k..k + ra].copy_from_slice(&a[i..]); k += ra; }
    let rb = b.len() - j;
    if rb > 0 { dst[k..k + rb].copy_from_slice(&b[j..]); }
}

fn par_merge_plain(data: &[u8], sa: &[PlainRec], sb: &[PlainRec], dst: &mut [PlainRec], depth: u8, rev: bool) {
    if sa.is_empty() {
        dst.copy_from_slice(sb);
        return;
    }
    if sb.is_empty() {
        dst.copy_from_slice(sa);
        return;
    }
    if depth == 0 || sa.len() + sb.len() < 32_768 {
        merge_plain_into(data, sa, sb, dst, rev);
        return;
    }
    if sa.len() >= sb.len() {
        let mid_a = sa.len() / 2;
        let pivot = sa[mid_a];
        let mid_b = sb.partition_point(|&x| cmp_plain(data, x, pivot, rev) == Ordering::Less);
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_plain(data, &sa[mid_a + 1..], &sb[mid_b..], dr, depth - 1, rev));
            par_merge_plain(data, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, rev);
            let _ = h.join();
        });
    } else {
        let mid_b = sb.len() / 2;
        let pivot = sb[mid_b];
        let mid_a = sa.partition_point(|&x| cmp_plain(data, x, pivot, rev) != Ordering::Greater);
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_plain(data, &sa[mid_a..], &sb[mid_b + 1..], dr, depth - 1, rev));
            par_merge_plain(data, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, rev);
            let _ = h.join();
        });
    }
}

fn par_sort_plain(data: &[u8], src: &mut [PlainRec], tmp: &mut [PlainRec], depth: u8, rev: bool) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_plain(data, a, b, rev));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_plain(data, sb, tb, depth - 1, rev));
        par_sort_plain(data, sa, ta, depth - 1, rev);
        let _ = h.join();
    });
    par_merge_plain(data, sa, sb, tmp, depth, rev);
    src.copy_from_slice(tmp);
}

fn topk_push(data: &[u8], heap: &mut Vec<PlainRec>, k: usize, rec: PlainRec, rev: bool) {
    if heap.len() < k {
        let mut i = heap.len();
        heap.push(rec);
        while i > 0 {
            let p = (i - 1) >> 1;
            if cmp_plain(data, heap[i], heap[p], rev) == Ordering::Greater {
                heap.swap(i, p);
                i = p;
            } else {
                break;
            }
        }
        return;
    }
    if (!rev && rec.prefix > heap[0].prefix) || (rev && rec.prefix < heap[0].prefix) {
        return;
    }
    if cmp_plain(data, rec, heap[0], rev) != Ordering::Less {
        return;
    }
    heap[0] = rec;
    let mut i = 0usize;
    loop {
        let l = (i << 1) + 1;
        if l >= k { break; }
        let r = l + 1;
        let big = if r < k && cmp_plain(data, heap[r], heap[l], rev) == Ordering::Greater { r } else { l };
        if cmp_plain(data, heap[big], heap[i], rev) == Ordering::Greater {
            heap.swap(i, big);
            i = big;
        } else {
            break;
        }
    }
}

fn sort_plain_records(data: &[u8], recs: &mut Vec<PlainRec>, rev: bool, limit: Option<usize>, unique: bool) {
    let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
    let depth = if recs.len() >= 262_144 && avail >= 8 {
        3
    } else if recs.len() >= 65_536 && avail >= 4 {
        2
    } else if recs.len() >= 32_768 && avail >= 2 {
        1
    } else {
        0
    };
    if depth == 0 {
        par_sort_plain(data, recs, &mut [], 0, rev);
    } else {
        let mut tmp = vec![PlainRec { prefix: 0, off: 0, len: 0 }; recs.len()];
        par_sort_plain(data, recs, &mut tmp, depth, rev);
    }
    if unique {
        recs.dedup_by(|a, b| cmp_plain(data, *a, *b, rev) == Ordering::Equal);
    }
    if let Some(k) = limit {
        recs.truncate(k);
    }
}

#[derive(Clone, Copy)]
struct KeyRec {
    prefix: u64,
    idx: u32,
    k_off: u16,
    k_len: u16,
}

/// Branchless SWAR ASCII-uppercase fold for 8 bytes packed in native endian `u64`.
/// Exact for all 256 byte values (`'a'..='z'` -> `'A'..='Z'`, every other byte including >=0x80 untouched).
#[inline(always)]
fn fold8_ascii_upper(w: u64) -> u64 {
    let high = w & 0x8080_8080_8080_8080;
    let low7 = w & 0x7f7f_7f7f_7f7f_7f7f;
    let mask = ((low7 + 0x1f1f_1f1f_1f1f_1f1f) & !(low7 + 0x0505_0505_0505_0505) & !high)
        & 0x8080_8080_8080_8080;
    w ^ (mask >> 2)
}

/// 24-byte compact record for whole-line `sort -f` (16-byte SWAR-folded prefix + direct buffer offset).
#[derive(Clone, Copy)]
struct FoldRec {
    p0: u64,
    p1: u64,
    off: u32,
    len: u32,
}

#[inline]
fn make_fold_rec(data: &[u8], off: usize, len: usize) -> FoldRec {
    let s = &data[off..off + len];
    let (p0, p1) = if len >= 16 {
        let w0 = fold8_ascii_upper(u64::from_ne_bytes(s[0..8].try_into().unwrap()));
        let w1 = fold8_ascii_upper(u64::from_ne_bytes(s[8..16].try_into().unwrap()));
        (u64::from_be_bytes(w0.to_ne_bytes()), u64::from_be_bytes(w1.to_ne_bytes()))
    } else if len >= 8 {
        let w0 = fold8_ascii_upper(u64::from_ne_bytes(s[0..8].try_into().unwrap()));
        let mut b1 = [0u8; 8];
        for i in 8..len {
            b1[i - 8] = s[i].to_ascii_uppercase();
        }
        (u64::from_be_bytes(w0.to_ne_bytes()), u64::from_be_bytes(b1))
    } else {
        let mut b0 = [0u8; 8];
        for i in 0..len {
            b0[i] = s[i].to_ascii_uppercase();
        }
        (u64::from_be_bytes(b0), 0u64)
    };
    FoldRec { p0, p1, off: off as u32, len: len as u32 }
}

#[inline(always)]
fn cmp_fold_only(data: &[u8], a: FoldRec, b: FoldRec) -> Ordering {
    a.p0.cmp(&b.p0).then_with(|| a.p1.cmp(&b.p1)).then_with(|| {
        if a.len <= 16 || b.len <= 16 {
            a.len.cmp(&b.len)
        } else {
            let sa = &data[a.off as usize + 16..a.off as usize + a.len as usize];
            let sb = &data[b.off as usize + 16..b.off as usize + b.len as usize];
            cmp_fold_bytes(sa, sb)
        }
    })
}

#[inline(always)]
fn cmp_fold_rec(data: &[u8], a: FoldRec, b: FoldRec, rev: bool, stable: bool) -> Ordering {
    let mut ord = cmp_fold_only(data, a, b);
    if rev {
        ord = ord.reverse();
    }
    if ord != Ordering::Equal {
        return ord;
    }
    if stable {
        a.off.cmp(&b.off)
    } else {
        let sa = &data[a.off as usize..a.off as usize + a.len as usize];
        let sb = &data[b.off as usize..b.off as usize + b.len as usize];
        if rev { sb.cmp(sa) } else { sa.cmp(sb) }
    }
}

fn par_merge_fold(data: &[u8], sa: &[FoldRec], sb: &[FoldRec], dst: &mut [FoldRec], depth: u8, rev: bool, stable: bool) {
    if sa.is_empty() {
        dst.copy_from_slice(sb);
        return;
    }
    if sb.is_empty() {
        dst.copy_from_slice(sa);
        return;
    }
    if depth == 0 || sa.len() + sb.len() < 32_768 {
        let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
        while i < sa.len() && j < sb.len() {
            if cmp_fold_rec(data, sa[i], sb[j], rev, stable) != Ordering::Greater {
                dst[k] = sa[i];
                i += 1;
            } else {
                dst[k] = sb[j];
                j += 1;
            }
            k += 1;
        }
        let ra = sa.len() - i;
        if ra > 0 { dst[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
        let rb = sb.len() - j;
        if rb > 0 { dst[k..k + rb].copy_from_slice(&sb[j..]); }
        return;
    }
    if sa.len() >= sb.len() {
        let mid_a = sa.len() / 2;
        let pivot = sa[mid_a];
        let mid_b = sb.partition_point(|&x| cmp_fold_rec(data, x, pivot, rev, stable) == Ordering::Less);
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_fold(data, &sa[mid_a + 1..], &sb[mid_b..], dr, depth - 1, rev, stable));
            par_merge_fold(data, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, rev, stable);
            let _ = h.join();
        });
    } else {
        let mid_b = sb.len() / 2;
        let pivot = sb[mid_b];
        let mid_a = sa.partition_point(|&x| cmp_fold_rec(data, x, pivot, rev, stable) != Ordering::Greater);
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_fold(data, &sa[mid_a..], &sb[mid_b + 1..], dr, depth - 1, rev, stable));
            par_merge_fold(data, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, rev, stable);
            let _ = h.join();
        });
    }
}

fn par_sort_fold(data: &[u8], src: &mut [FoldRec], tmp: &mut [FoldRec], depth: u8, rev: bool, stable: bool) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_fold_rec(data, a, b, rev, stable));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_fold(data, sb, tb, depth - 1, rev, stable));
        par_sort_fold(data, sa, ta, depth - 1, rev, stable);
        let _ = h.join();
    });
    par_merge_fold(data, sa, sb, tmp, depth, rev, stable);
    src.copy_from_slice(tmp);
}

#[inline]
fn eq_fold_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let n = a.len();
    let mut i = 0usize;
    while i + 8 <= n {
        let wa = u64::from_ne_bytes(a[i..i + 8].try_into().unwrap());
        let wb = u64::from_ne_bytes(b[i..i + 8].try_into().unwrap());
        if wa != wb && fold8_ascii_upper(wa) != fold8_ascii_upper(wb) {
            return false;
        }
        i += 8;
    }
    while i < n {
        if a[i].to_ascii_uppercase() != b[i].to_ascii_uppercase() {
            return false;
        }
        i += 1;
    }
    true
}

#[inline]
fn make_key_rec(line: &[u8], key: &[u8], idx: u32, fold: bool) -> KeyRec {
    let off = (key.as_ptr() as usize).wrapping_sub(line.as_ptr() as usize);
    let len = key.len();
    let (k_off, k_len) = if off < u16::MAX as usize && len < u16::MAX as usize && off + len <= line.len() {
        (off as u16, len as u16)
    } else {
        (u16::MAX, u16::MAX)
    };
    let prefix = if len >= 8 {
        let w = u64::from_ne_bytes(key[..8].try_into().unwrap());
        let fw = if fold { fold8_ascii_upper(w) } else { w };
        u64::from_be_bytes(fw.to_ne_bytes())
    } else {
        let mut b = [0u8; 8];
        if fold {
            for i in 0..len {
                b[i] = key[i].to_ascii_uppercase();
            }
        } else {
            b[..len].copy_from_slice(key);
        }
        u64::from_be_bytes(b)
    };
    KeyRec { prefix, idx, k_off, k_len }
}

#[inline]
fn cmp_fold_bytes(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let wa = u64::from_ne_bytes(a[i..i + 8].try_into().unwrap());
        let wb = u64::from_ne_bytes(b[i..i + 8].try_into().unwrap());
        if wa != wb {
            let fa = fold8_ascii_upper(wa);
            let fb = fold8_ascii_upper(wb);
            if fa != fb {
                return u64::from_be_bytes(fa.to_ne_bytes()).cmp(&u64::from_be_bytes(fb.to_ne_bytes()));
            }
        }
        i += 8;
    }
    while i < n {
        let ca = a[i].to_ascii_uppercase();
        let cb = b[i].to_ascii_uppercase();
        if ca != cb {
            return ca.cmp(&cb);
        }
        i += 1;
    }
    a.len().cmp(&b.len())
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn cmp_key_only(
    lines: &[&[u8]],
    a: KeyRec,
    b: KeyRec,
    key: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    fold: bool,
) -> Ordering {
    let mut ord = a.prefix.cmp(&b.prefix);
    if ord != Ordering::Equal {
        return ord;
    }
    if a.k_len != u16::MAX && b.k_len != u16::MAX {
        if a.k_len <= 8 || b.k_len <= 8 {
            return a.k_len.cmp(&b.k_len);
        }
        let la = lines[a.idx as usize];
        let lb = lines[b.idx as usize];
        let sa = &la[a.k_off as usize + 8..a.k_off as usize + a.k_len as usize];
        let sb = &lb[b.k_off as usize + 8..b.k_off as usize + b.k_len as usize];
        ord = if fold { cmp_fold_bytes(sa, sb) } else { sa.cmp(sb) };
    } else {
        let mut ka = match key {
            Some(ks) => extract_key(lines[a.idx as usize], ks, delim, ignore_blanks),
            None => lines[a.idx as usize],
        };
        let mut kb = match key {
            Some(ks) => extract_key(lines[b.idx as usize], ks, delim, ignore_blanks),
            None => lines[b.idx as usize],
        };
        if key.is_none() && ignore_blanks {
            while ka.first().is_some_and(|c| *c == b' ' || *c == b'\t') { ka = &ka[1..]; }
            while kb.first().is_some_and(|c| *c == b' ' || *c == b'\t') { kb = &kb[1..]; }
        }
        ord = if fold { cmp_fold_bytes(ka, kb) } else { ka.cmp(kb) };
    }
    ord
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn cmp_key_rec(
    lines: &[&[u8]],
    a: KeyRec,
    b: KeyRec,
    key: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    fold: bool,
    key_rev: bool,
    stable: bool,
    line_rev: bool,
) -> Ordering {
    let mut ord = cmp_key_only(lines, a, b, key, delim, ignore_blanks, fold);
    if key_rev { ord = ord.reverse(); }
    if ord != Ordering::Equal {
        return ord;
    }
    if stable {
        a.idx.cmp(&b.idx)
    } else if line_rev {
        lines[b.idx as usize].cmp(lines[a.idx as usize])
    } else {
        lines[a.idx as usize].cmp(lines[b.idx as usize])
    }
}

#[allow(clippy::too_many_arguments)]
fn par_merge_key(
    lines: &[&[u8]],
    sa: &[KeyRec],
    sb: &[KeyRec],
    dst: &mut [KeyRec],
    depth: u8,
    key: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    fold: bool,
    key_rev: bool,
    stable: bool,
    line_rev: bool,
) {
    if sa.is_empty() {
        dst.copy_from_slice(sb);
        return;
    }
    if sb.is_empty() {
        dst.copy_from_slice(sa);
        return;
    }
    if depth == 0 || sa.len() + sb.len() < 32_768 {
        let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
        while i < sa.len() && j < sb.len() {
            if cmp_key_rec(lines, sa[i], sb[j], key, delim, ignore_blanks, fold, key_rev, stable, line_rev) != Ordering::Greater {
                dst[k] = sa[i];
                i += 1;
            } else {
                dst[k] = sb[j];
                j += 1;
            }
            k += 1;
        }
        let ra = sa.len() - i;
        if ra > 0 { dst[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
        let rb = sb.len() - j;
        if rb > 0 { dst[k..k + rb].copy_from_slice(&sb[j..]); }
        return;
    }
    if sa.len() >= sb.len() {
        let mid_a = sa.len() / 2;
        let pivot = sa[mid_a];
        let mid_b = sb.partition_point(|&x| {
            cmp_key_rec(lines, x, pivot, key, delim, ignore_blanks, fold, key_rev, stable, line_rev) == Ordering::Less
        });
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_key(lines, &sa[mid_a + 1..], &sb[mid_b..], dr, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev));
            par_merge_key(lines, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev);
            let _ = h.join();
        });
    } else {
        let mid_b = sb.len() / 2;
        let pivot = sb[mid_b];
        let mid_a = sa.partition_point(|&x| {
            cmp_key_rec(lines, x, pivot, key, delim, ignore_blanks, fold, key_rev, stable, line_rev) != Ordering::Greater
        });
        let (dl, dr_all) = dst.split_at_mut(mid_a + mid_b);
        dr_all[0] = pivot;
        let dr = &mut dr_all[1..];
        std::thread::scope(|s| {
            let h = s.spawn(|| par_merge_key(lines, &sa[mid_a..], &sb[mid_b + 1..], dr, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev));
            par_merge_key(lines, &sa[..mid_a], &sb[..mid_b], dl, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev);
            let _ = h.join();
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn par_sort_key(
    lines: &[&[u8]],
    src: &mut [KeyRec],
    tmp: &mut [KeyRec],
    depth: u8,
    key: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    fold: bool,
    key_rev: bool,
    stable: bool,
    line_rev: bool,
) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_key_rec(lines, a, b, key, delim, ignore_blanks, fold, key_rev, stable, line_rev));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_key(lines, sb, tb, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev));
        par_sort_key(lines, sa, ta, depth - 1, key, delim, ignore_blanks, fold, key_rev, stable, line_rev);
        let _ = h.join();
    });
    par_merge_key(lines, sa, sb, tmp, depth, key, delim, ignore_blanks, fold, key_rev, stable, line_rev);
    src.copy_from_slice(tmp);
}

#[derive(Clone, Copy)]
struct Key2Rec {
    k1: u64,
    k2: u64,
    idx: u32,
    off1: u16,
    len1: u16,
    off2: u16,
    len2: u16,
}

#[derive(Clone, Copy)]
struct Key2Cfg<'a> {
    ks1: &'a KeySpec,
    ks2: &'a KeySpec,
    delim: Option<u8>,
    num1: bool,
    num2: bool,
    fold1: bool,
    fold2: bool,
    blanks1: bool,
    blanks2: bool,
    rev1: bool,
    rev2: bool,
    exact1: bool,
    exact2: bool,
    stable: bool,
    line_rev: bool,
    num_loc: (u8, u8),
}

#[inline]
fn pack_text_key(line: &[u8], key: &[u8], fold: bool) -> (u64, u16, u16) {
    let len = key.len();
    let (k_off, k_len) = if len == 0 {
        (0u16, 0u16)
    } else {
        let off = (key.as_ptr() as usize).wrapping_sub(line.as_ptr() as usize);
        if off < u16::MAX as usize && len < u16::MAX as usize && off + len <= line.len() {
            (off as u16, len as u16)
        } else {
            (u16::MAX, u16::MAX)
        }
    };
    let mut b = [0u8; 8];
    let n = len.min(8);
    if fold {
        for i in 0..n {
            b[i] = key[i].to_ascii_uppercase();
        }
    } else {
        b[..n].copy_from_slice(&key[..n]);
    }
    (u64::from_be_bytes(b), k_off, k_len)
}

#[inline]
fn extract_two_delim_fields<'a>(line: &'a [u8], d: u8, f1: usize, f2: usize) -> (&'a [u8], &'a [u8]) {
    let stop = f1.max(f2);
    let mut s1: &'a [u8] = b"";
    let mut s2: &'a [u8] = b"";
    let mut found1 = false;
    let mut found2 = false;
    let mut field_no = 0usize;
    let mut st = 0usize;
    for pos in memchr::memchr_iter(d, line) {
        if field_no == f1 {
            s1 = &line[st..pos];
            found1 = true;
        }
        if field_no == f2 {
            s2 = &line[st..pos];
            found2 = true;
        }
        if field_no >= stop {
            return (s1, s2);
        }
        field_no += 1;
        st = pos + 1;
    }
    if !found1 && field_no == f1 {
        s1 = &line[st..];
    }
    if !found2 && field_no == f2 {
        s2 = &line[st..];
    }
    (s1, s2)
}

#[inline(always)]
fn cmp_key2_slot(
    lines: &[&[u8]],
    ia: u32,
    ib: u32,
    ka: u64,
    kb: u64,
    off_a: u16,
    len_a: u16,
    off_b: u16,
    len_b: u16,
    ks: &KeySpec,
    delim: Option<u8>,
    is_num: bool,
    fold: bool,
    blanks: bool,
    rev: bool,
    all_exact: bool,
    num_loc: (u8, u8),
) -> Ordering {
    if is_num {
        let ord = ka.cmp(&kb);
        if ord != Ordering::Equal || all_exact {
            return ord;
        }
        let c = cmp_num_key(lines, ia, ib, Some(ks), delim, blanks, num_loc);
        return if rev { c.reverse() } else { c };
    }
    let mut ord = ka.cmp(&kb);
    if ord == Ordering::Equal {
        if len_a != u16::MAX && len_b != u16::MAX {
            if len_a <= 8 || len_b <= 8 {
                ord = len_a.cmp(&len_b);
            } else {
                let la = lines[ia as usize];
                let lb = lines[ib as usize];
                let sa = &la[off_a as usize + 8..off_a as usize + len_a as usize];
                let sb = &lb[off_b as usize + 8..off_b as usize + len_b as usize];
                ord = if fold { cmp_fold_bytes(sa, sb) } else { sa.cmp(sb) };
            }
        } else {
            let mut sa = extract_key(lines[ia as usize], ks, delim, blanks);
            let mut sb = extract_key(lines[ib as usize], ks, delim, blanks);
            if blanks {
                while sa.first().is_some_and(|c| *c == b' ' || *c == b'\t') { sa = &sa[1..]; }
                while sb.first().is_some_and(|c| *c == b' ' || *c == b'\t') { sb = &sb[1..]; }
            }
            ord = if fold { cmp_fold_bytes(sa, sb) } else { sa.cmp(sb) };
        }
    }
    if rev { ord.reverse() } else { ord }
}

#[inline(always)]
fn cmp_key2_only(lines: &[&[u8]], a: Key2Rec, b: Key2Rec, cfg: &Key2Cfg<'_>) -> Ordering {
    let o1 = cmp_key2_slot(
        lines, a.idx, b.idx, a.k1, b.k1, a.off1, a.len1, b.off1, b.len1,
        cfg.ks1, cfg.delim, cfg.num1, cfg.fold1, cfg.blanks1, cfg.rev1, cfg.exact1, cfg.num_loc,
    );
    if o1 != Ordering::Equal {
        return o1;
    }
    cmp_key2_slot(
        lines, a.idx, b.idx, a.k2, b.k2, a.off2, a.len2, b.off2, b.len2,
        cfg.ks2, cfg.delim, cfg.num2, cfg.fold2, cfg.blanks2, cfg.rev2, cfg.exact2, cfg.num_loc,
    )
}

#[inline(always)]
fn cmp_key2_rec(lines: &[&[u8]], a: Key2Rec, b: Key2Rec, cfg: &Key2Cfg<'_>) -> Ordering {
    let ord = cmp_key2_only(lines, a, b, cfg);
    if ord != Ordering::Equal {
        return ord;
    }
    if cfg.stable {
        a.idx.cmp(&b.idx)
    } else if cfg.line_rev {
        lines[b.idx as usize].cmp(lines[a.idx as usize])
    } else {
        lines[a.idx as usize].cmp(lines[b.idx as usize])
    }
}

fn par_sort_key2(lines: &[&[u8]], src: &mut [Key2Rec], tmp: &mut [Key2Rec], depth: u8, cfg: &Key2Cfg<'_>) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_key2_rec(lines, a, b, cfg));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_key2(lines, sb, tb, depth - 1, cfg));
        par_sort_key2(lines, sa, ta, depth - 1, cfg);
        let _ = h.join();
    });
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        if cmp_key2_rec(lines, sa[i], sb[j], cfg) != Ordering::Greater {
            tmp[k] = sa[i];
            i += 1;
        } else {
            tmp[k] = sb[j];
            j += 1;
        }
        k += 1;
    }
    let ra = sa.len() - i;
    if ra > 0 { tmp[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
    let rb = sb.len() - j;
    if rb > 0 { tmp[k..k + rb].copy_from_slice(&sb[j..]); }
    src.copy_from_slice(tmp);
}

/// Compact 16-byte `Copy` record for `sort -V`:
/// - `prefix`: up to 4 bytes of non-digit prefix (big-endian, 0-padded) when `p_len <= 4`
/// - `nums_meta`: `[n1: u16 << 48 | n2: u16 << 32 | n3: u16 << 16 | stem_end_9b << 7 | p_len_3b << 4 | flags_4b]`
///   so comparing `(n1, n2, n3)` for matching prefixes resolves in 16-byte L1 cache lines with zero
///   pointer chases into `lines[]`.
#[derive(Clone, Copy)]
struct VerRec {
    nums_meta: u64,
    prefix: u32,
    idx: u32,
}

#[inline]
fn make_ver_rec(slice: &[u8], idx: u32) -> VerRec {
    let end = version_stem(slice);
    let stem9: u64 = if end < 511 { end as u64 } else { 511 };
    if slice.is_empty() || slice[0] == b'.' {
        return VerRec { nums_meta: stem9 << 7, prefix: 0, idx };
    }
    let stem = &slice[..end];
    let mut i = 0usize;
    while i < stem.len() && !stem[i].is_ascii_digit() {
        i += 1;
    }
    if i > 4 {
        return VerRec { nums_meta: stem9 << 7, prefix: 0, idx };
    }
    let p_len = i as u64;
    let mut pb = [0u8; 4];
    pb[..i].copy_from_slice(&stem[..i]);
    let prefix = u32::from_be_bytes(pb);
    let parse_u16 = |s: &[u8], pos: &mut usize| -> Option<u64> {
        let mut p = *pos;
        if p >= s.len() || !s[p].is_ascii_digit() {
            return None;
        }
        let mut n = 0u64;
        while p < s.len() && s[p].is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((s[p] - b'0') as u64);
            p += 1;
        }
        *pos = p;
        if n < u16::MAX as u64 { Some(n) } else { None }
    };
    let mut flags = 1u64;
    let (mut n1, mut n2, mut n3) = (0u64, 0u64, 0u64);
    if let Some(v1) = parse_u16(stem, &mut i) {
        n1 = v1;
        flags |= 2;
        if i + 1 < stem.len() && stem[i] == b'.' && stem[i + 1].is_ascii_digit() {
            i += 1;
            if let Some(v2) = parse_u16(stem, &mut i) {
                n2 = v2;
                flags |= 4;
                if i + 1 < stem.len() && stem[i] == b'.' && stem[i + 1].is_ascii_digit() {
                    i += 1;
                    if let Some(v3) = parse_u16(stem, &mut i) {
                        n3 = v3;
                        flags |= 8;
                    }
                }
            }
        }
    }
    let nums_meta = (n1 << 48) | (n2 << 32) | (n3 << 16) | (stem9 << 7) | (p_len << 4) | flags;
    VerRec { nums_meta, prefix, idx }
}

#[inline(always)]
fn cmp_ver_only(
    lines: &[&[u8]],
    a: VerRec,
    b: VerRec,
    ks: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    rev: bool,
) -> Ordering {
    let both = (a.nums_meta & b.nums_meta) & 15;
    // Register-only fast path: zero memory indirection into `lines[]` when <=4B prefix matches.
    if (both & 3) == 3 && a.prefix == b.prefix && ((a.nums_meta ^ b.nums_meta) & (7 << 4)) == 0 {
        let shift = if (both & 8) != 0 {
            16
        } else if (both & 4) != 0 {
            32
        } else {
            48
        };
        let ka = a.nums_meta >> shift;
        let kb = b.nums_meta >> shift;
        if ka != kb {
            let o = ka.cmp(&kb);
            return if rev { o.reverse() } else { o };
        }
    }
    let mut sa = match ks {
        Some(k) => extract_key(lines[a.idx as usize], k, delim, ignore_blanks),
        None => lines[a.idx as usize],
    };
    let mut sb = match ks {
        Some(k) => extract_key(lines[b.idx as usize], k, delim, ignore_blanks),
        None => lines[b.idx as usize],
    };
    if ignore_blanks {
        while sa.first().is_some_and(|c| *c == b' ' || *c == b'\t') { sa = &sa[1..]; }
        while sb.first().is_some_and(|c| *c == b' ' || *c == b'\t') { sb = &sb[1..]; }
    }
    let as9 = ((a.nums_meta >> 7) & 511) as usize;
    let bs9 = ((b.nums_meta >> 7) & 511) as usize;
    let ai = if as9 < 511 { as9 } else { version_stem(sa) };
    let bi = if bs9 < 511 { bs9 } else { version_stem(sb) };
    let ord = version_order(sa, ai, sb, bi);
    if rev { ord.reverse() } else { ord }
}

#[inline(always)]
fn cmp_ver_rec(
    lines: &[&[u8]],
    a: VerRec,
    b: VerRec,
    ks: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    rev: bool,
    stable: bool,
    line_rev: bool,
) -> Ordering {
    let ord = cmp_ver_only(lines, a, b, ks, delim, ignore_blanks, rev);
    if ord != Ordering::Equal {
        return ord;
    }
    if stable {
        a.idx.cmp(&b.idx)
    } else if line_rev {
        lines[b.idx as usize].cmp(lines[a.idx as usize])
    } else {
        lines[a.idx as usize].cmp(lines[b.idx as usize])
    }
}

#[allow(clippy::too_many_arguments)]
fn par_sort_ver(
    lines: &[&[u8]],
    src: &mut [VerRec],
    tmp: &mut [VerRec],
    depth: u8,
    ks: Option<&KeySpec>,
    delim: Option<u8>,
    ignore_blanks: bool,
    rev: bool,
    stable: bool,
    line_rev: bool,
) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_unstable_by(|&a, &b| cmp_ver_rec(lines, a, b, ks, delim, ignore_blanks, rev, stable, line_rev));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_ver(lines, sb, tb, depth - 1, ks, delim, ignore_blanks, rev, stable, line_rev));
        par_sort_ver(lines, sa, ta, depth - 1, ks, delim, ignore_blanks, rev, stable, line_rev);
        let _ = h.join();
    });
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        if cmp_ver_rec(lines, sa[i], sb[j], ks, delim, ignore_blanks, rev, stable, line_rev) != Ordering::Greater {
            tmp[k] = sa[i];
            i += 1;
        } else {
            tmp[k] = sb[j];
            j += 1;
        }
        k += 1;
    }
    let ra = sa.len() - i;
    if ra > 0 { tmp[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
    let rb = sb.len() - j;
    if rb > 0 { tmp[k..k + rb].copy_from_slice(&sb[j..]); }
    src.copy_from_slice(tmp);
}

fn par_sort_idx(src: &mut [usize], tmp: &mut [usize], depth: u8, cmp: &(dyn Fn(usize, usize) -> Ordering + Sync)) {
    if depth == 0 || src.len() < 32_768 {
        src.sort_by(|&a, &b| cmp(a, b));
        return;
    }
    let mid = src.len() / 2;
    let (sa, sb) = src.split_at_mut(mid);
    let (ta, tb) = tmp.split_at_mut(mid);
    std::thread::scope(|s| {
        let h = s.spawn(|| par_sort_idx(sb, tb, depth - 1, cmp));
        par_sort_idx(sa, ta, depth - 1, cmp);
        let _ = h.join();
    });
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        if cmp(sa[i], sb[j]) != Ordering::Greater {
            tmp[k] = sa[i];
            i += 1;
        } else {
            tmp[k] = sb[j];
            j += 1;
        }
        k += 1;
    }
    let ra = sa.len() - i;
    if ra > 0 { tmp[k..k + ra].copy_from_slice(&sa[i..]); k += ra; }
    let rb = sb.len() - j;
    if rb > 0 { tmp[k..k + rb].copy_from_slice(&sb[j..]); }
    src.copy_from_slice(tmp);
}

fn write_sort_out(out_file: Option<String>, io: &Io, cwd: &Path, f: &mut dyn FnMut(&mut dyn Write) -> std::io::Result<()>) -> i32 {
    if let Some(of) = out_file {
        if let Some(fd) = dev_out_fd(&of) {
            let out_fd = match io.fds[fd].as_deref() { Some(fh) => fh, None => return 1 };
            let mut bw = BufWriter::with_capacity(256 * 1024, out_fd);
            return finish_w(f(&mut bw), 0);
        }
        let p = path::resolve(cwd, &of);
        match crate::umask::open_create(&p, OpenOptions::new().write(true).create(true).truncate(true)) {
            Ok(fh) => {
                let mut bw = BufWriter::with_capacity(256 * 1024, &fh);
                if let Err(e) = f(&mut bw) {
                    crate::applets::err_io(io, "sort", &of, &e);
                    return 2;
                }
                0
            }
            Err(e) => {
                io.errf(format_args!("sort: open failed: {}: {}\n", of, io_err(&e)));
                2
            }
        }
    } else {
        let out_fd = match io.fds[1].as_deref() { Some(fh) => fh, None => return 1 };
        let mut bw = BufWriter::with_capacity(256 * 1024, out_fd);
        finish_w(f(&mut bw), 0)
    }
}

#[inline(never)]
pub fn sort_with_ctx(args: &[String], io: &Io, cwd: &Path, ctx: Option<&str>) -> i32 {
    sort_limit_with_ctx(args, None, io, cwd, ctx)
}

pub fn sort_limit_with_ctx(args: &[String], limit: Option<usize>, io: &Io, cwd: &Path, ctx: Option<&str>) -> i32 {
    let num_loc = parse_sort_num_loc(ctx);
    let mut gflags = SortFlags::default();
    let mut keys: Vec<KeySpec> = Vec::new();
    let mut delim: Option<u8> = None;
    let mut unique = false;
    let mut stable = false;
    let mut check = false;
    let mut check_quiet = false;
    let mut merge = false;
    let mut zero = false;
    let mut out_file: Option<String> = None;
    let mut files0_from: Option<String> = None;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--reverse" { gflags.reverse = true; }
            else if a == "--numeric-sort" { gflags.numeric = true; }
            else if a == "--general-numeric-sort" { gflags.general_num = true; }
            else if a == "--human-numeric-sort" { gflags.human_num = true; }
            else if a == "--month-sort" { gflags.month = true; }
            else if a == "--random-sort" { gflags.random = true; }
            else if a == "--version-sort" { gflags.version = true; }
            else if a == "--ignore-case" { gflags.ignore_case = true; }
            else if a == "--ignore-leading-blanks" { gflags.ignore_blanks = true; }
            else if a == "--dictionary-order" { gflags.dict_order = true; }
            else if a == "--ignore-nonprinting" { gflags.ignore_nonprinting = true; }
            else if a == "--unique" { unique = true; }
            else if a == "--stable" { stable = true; }
            else if a == "--check" || a == "--check=diagnose-first" { check = true; }
            else if a == "--check=quiet" || a == "--check=silent" { check = true; check_quiet = true; }
            else if let Some(v) = a.strip_prefix("--check=") {
                crate::applets::err_arg_for(io, "sort", &(v), "--check");
                return 2;
            }
            else if a == "--zero-terminated" { zero = true; }
            else if a == "--merge" { merge = true; }
            else if a == "--files0-from" {
                i += 1;
                match args.get(i) {
                    Some(v) => files0_from = Some(v.clone()),
                    None => { io.err("sort: option '--files0-from' requires an argument\n"); return 2; }
                }
            }
            else if let Some(v) = a.strip_prefix("--files0-from=") { files0_from = Some(v.to_string()); }
            else if a == "--output" {
                i += 1;
                match args.get(i) {
                    Some(v) => out_file = Some(v.clone()),
                    None => { io.err("sort: option '--output' requires an argument\n"); return 2; }
                }
            }
            else if let Some(v) = a.strip_prefix("--output=") { out_file = Some(v.to_string()); }
            else if a == "--key" {
                i += 1;
                if let Some(k) = args.get(i).and_then(|v| parse_key(v)) { keys.push(k); }
                else { io.err("sort: invalid key\n"); return 2; }
            } else if let Some(v) = a.strip_prefix("--key=") {
                if let Some(k) = parse_key(v) { keys.push(k); }
                else { crate::applets::err_val(io, "sort", "invalid key", &(v)); return 2; }
            } else if a == "--field-separator" {
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("sort: option '--field-separator' requires an argument\n"); return 2; };
                if v == "\\0" { delim = Some(0); }
                else if v.len() == 1 { delim = Some(v.as_bytes()[0]); }
                else if v.is_empty() { io.err("sort: empty tab\n"); return 2; }
                else { io.errf(format_args!("sort: multi-character tab '{}'\n", v)); return 2; }
            } else if let Some(v) = a.strip_prefix("--field-separator=") {
                if v == "\\0" { delim = Some(0); }
                else if v.len() == 1 { delim = Some(v.as_bytes()[0]); }
                else if v.is_empty() { io.err("sort: empty tab\n"); return 2; }
                else { io.errf(format_args!("sort: multi-character tab '{}'\n", v)); return 2; }
            } else if a.starts_with("--buffer-size") || a.starts_with("--parallel") || a.starts_with("--temporary-directory") {
                if !a.contains('=') { i += 1; }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'r' => gflags.reverse = true,
                        b'n' => gflags.numeric = true,
                        b'g' => gflags.general_num = true,
                        b'h' => gflags.human_num = true,
                        b'M' => gflags.month = true,
                        b'R' => gflags.random = true,
                        b'V' => gflags.version = true,
                        b'f' => gflags.ignore_case = true,
                        b'b' => gflags.ignore_blanks = true,
                        b'd' => gflags.dict_order = true,
                        b'u' => unique = true,
                        b's' => stable = true,
                        b'c' => check = true,
                        b'C' => { check = true; check_quiet = true; }
                        b'z' => zero = true,
                        b'm' => merge = true,
                        b'i' => gflags.ignore_nonprinting = true,
                        b'k' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            match parse_key(v) {
                                Some(ks) => keys.push(ks),
                                None => { crate::applets::err_val(io, "sort", "invalid key", &(v)); return 2; }
                            }
                            break;
                        }
                        b't' => {
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("sort: option requires an argument -- 't'\n"); return 2; };
                            if v == "\\0" { delim = Some(0); }
                            else if v.len() == 1 { delim = Some(v.as_bytes()[0]); }
                            else if v.is_empty() { io.err("sort: empty tab\n"); return 2; }
                            else { io.errf(format_args!("sort: multi-character tab '{}'\n", v)); return 2; }
                            break;
                        }
                        b'o' => {
                            let v = if k + 1 < bs.len() {
                                Some(a[k + 1..].to_string())
                            } else {
                                i += 1;
                                args.get(i).cloned()
                            };
                            match v {
                                Some(v) => out_file = Some(v),
                                None => { io.err("sort: option requires an argument -- 'o'\n"); return 2; }
                            }
                            break;
                        }
                        b'S' | b'T' => {
                            if k + 1 == bs.len() { i += 1; }
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "sort", c as char); return 2; }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "sort", a);
                return 2;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if let Some(ref f0) = files0_from {
        if !files.is_empty() {
            io.errf(format_args!("sort: extra operand '{}'\nfile operands cannot be combined with --files0-from\n", files[0]));
            return 2;
        }
        let raw = match read_all_input(f0, io, cwd, "sort") {
            Ok(b) => b,
            Err(()) => return 2,
        };
        let slice = raw.strip_suffix(b"\0").unwrap_or(&raw);
        if !slice.is_empty() {
            for (idx, part) in slice.split(|&b| b == 0).enumerate() {
                if part.is_empty() {
                    io.errf(format_args!("sort: {}:{}: invalid zero-length file name\n", f0, idx + 1));
                    return 2;
                }
                files.push(String::from_utf8_lossy(part).into_owned());
            }
        }
    }
    if check && files.len() > 1 {
        io.errf(format_args!("sort: extra operand '{}' not allowed with -c\n", files[1]));
        return 2;
    }
    if files.is_empty() && files0_from.is_none() { files.push("-".into()); }
    let sep = if zero { 0u8 } else { b'\n' };

    let mut bufs: Vec<Vec<u8>> = Vec::with_capacity(files.len());
    for f in &files {
        match read_all_input(f, io, cwd, "sort") {
            Ok(b) => bufs.push(b),
            Err(()) => return 2,
        }
    }
    let plain_bytes = keys.is_empty()
        && !gflags.numeric && !gflags.general_num && !gflags.human_num
        && !gflags.month && !gflags.random && !gflags.version
        && !gflags.ignore_case && !gflags.dict_order && !gflags.ignore_blanks
        && !gflags.ignore_nonprinting;
    let plain_fold = keys.is_empty()
        && gflags.ignore_case
        && !gflags.numeric && !gflags.general_num && !gflags.human_num
        && !gflags.month && !gflags.random && !gflags.version
        && !gflags.dict_order && !gflags.ignore_blanks && !gflags.ignore_nonprinting;
    let eff_limit = if out_file.is_some() || check || zero { None } else { limit };

    // Whole-line `sort -f` fast path: 24-byte FoldRec with 16-byte inline SWAR prefix and
    // direct buffer offsets (skips allocating `lines: Vec<&[u8]>` and double-copy batching).
    if plain_fold && !merge && !check {
        let total: usize = bufs.iter().map(|b| b.len() + 1).sum();
        if total <= u32::MAX as usize {
            if bufs.len() > 1 {
                let mut combined = Vec::with_capacity(total);
                for b in &bufs {
                    if !b.is_empty() {
                        combined.extend_from_slice(b);
                        if b.last() != Some(&sep) {
                            combined.push(sep);
                        }
                    }
                }
                bufs.clear();
                bufs.push(combined);
            }
            let data = &bufs[0];
            let fold_stable = stable | unique;
            let mut recs = if data.is_empty() {
                Vec::new()
            } else {
                let cap = (data.len() / 32).clamp(16, 1 << 20);
                let mut v = Vec::with_capacity(cap);
                let mut start = 0usize;
                for pos in memchr::memchr_iter(sep, data) {
                    v.push(make_fold_rec(data, start, pos - start));
                    start = pos + 1;
                }
                if start < data.len() {
                    v.push(make_fold_rec(data, start, data.len() - start));
                }
                let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
                let depth = if v.len() >= 262_144 && avail >= 8 { 3 }
                    else if v.len() >= 65_536 && avail >= 4 { 2 }
                    else if v.len() >= 32_768 && avail >= 2 { 1 }
                    else { 0 };
                if depth == 0 {
                    par_sort_fold(data, &mut v, &mut [], 0, gflags.reverse, fold_stable);
                } else {
                    let mut tmp = vec![FoldRec { p0: 0, p1: 0, off: 0, len: 0 }; v.len()];
                    par_sort_fold(data, &mut v, &mut tmp, depth, gflags.reverse, fold_stable);
                }
                if unique {
                    v.dedup_by(|a, b| cmp_fold_only(data, *a, *b) == Ordering::Equal);
                }
                if let Some(k) = eff_limit {
                    v.truncate(k);
                }
                v
            };
            let _ = &mut recs;
            return write_sort_out(out_file, io, cwd, &mut |w| {
                for r in &recs {
                    let off = r.off as usize;
                    let end = off + r.len as usize;
                    if end < data.len() && data[end] == sep {
                        w.write_all(&data[off..=end])?;
                    } else {
                        w.write_all(&data[off..end])?;
                        w.write_all(&[sep])?;
                    }
                }
                w.flush()
            });
        }
    }

    // Plain-bytes fast path: pack 8-byte prefix + (off, len) into 16 bytes directly from
    // memchr, with streaming top-K heap (for `sort | head`) and parallel sort/merge.
    if plain_bytes && !merge && !check {
        let total: usize = bufs.iter().map(|b| b.len() + 1).sum();
        if total <= u32::MAX as usize {
            if bufs.len() > 1 {
                let mut combined = Vec::with_capacity(total);
                for b in &bufs {
                    if !b.is_empty() {
                        combined.extend_from_slice(b);
                        if b.last() != Some(&sep) {
                            combined.push(sep);
                        }
                    }
                }
                bufs.clear();
                bufs.push(combined);
            }
            let data = &bufs[0];
            let top_k = eff_limit.filter(|&k| !unique && k <= 128);
            let recs = if data.is_empty() || top_k == Some(0) {
                Vec::new()
            } else {
                let cap = top_k.unwrap_or_else(|| (data.len() / 32).clamp(16, 1 << 20));
                let mut v = Vec::with_capacity(cap);
                let mut start = 0usize;
                for pos in memchr::memchr_iter(sep, data) {
                    let r = make_plain_rec(data, start, pos - start);
                    if let Some(k) = top_k { topk_push(data, &mut v, k, r, gflags.reverse); } else { v.push(r); }
                    start = pos + 1;
                }
                if start < data.len() {
                    let r = make_plain_rec(data, start, data.len() - start);
                    if let Some(k) = top_k { topk_push(data, &mut v, k, r, gflags.reverse); } else { v.push(r); }
                }
                if top_k.is_some() {
                    par_sort_plain(data, &mut v, &mut [], 0, gflags.reverse);
                } else {
                    sort_plain_records(data, &mut v, gflags.reverse, eff_limit, unique);
                }
                v
            };
            return write_sort_out(out_file, io, cwd, &mut |w| {
                for r in &recs {
                    let off = r.off as usize;
                    let end = off + r.len as usize;
                    if end < data.len() && data[end] == sep {
                        w.write_all(&data[off..=end])?;
                    } else {
                        w.write_all(&data[off..end])?;
                        w.write_all(&[sep])?;
                    }
                }
                w.flush()
            });
        }
    }

    // Merge builds its own runs. Avoid splitting every file twice.
    let mut lines = Vec::new();
    if !merge || check {
        for b in &bufs {
            if lines.is_empty() { lines = split_records(b, sep); }
            else { lines.extend(split_records(b, sep)); }
        }
    }
    stable |= unique;

    let rand_seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
        ^ ((std::process::id() as u64) << 32)
        ^ (&lines as *const Vec<&[u8]> as u64);

    let last_rev = gflags.reverse;
    let cmp_keys = |a: &[u8], b: &[u8]| -> Ordering {
        if keys.is_empty() {
            PreKey::build(a, &gflags, rand_seed, num_loc).cmp_with(&PreKey::build(b, &gflags, rand_seed, num_loc), gflags.reverse, num_loc)
        } else {
            for ks in &keys {
                let fl = if ks.has_own_flags { &ks.flags } else { &gflags };
                let ka = extract_key(a, ks, delim, fl.ignore_blanks);
                let kb = extract_key(b, ks, delim, fl.ignore_blanks);
                let ord = PreKey::build(ka, fl, rand_seed, num_loc).cmp_with(&PreKey::build(kb, fl, rand_seed, num_loc), fl.reverse, num_loc);
                if ord != Ordering::Equal { return ord; }
            }
            Ordering::Equal
        }
    };
    let cmp_full = |a: &[u8], b: &[u8]| -> Ordering {
        let ord = cmp_keys(a, b);
        if ord != Ordering::Equal || stable {
            ord
        } else {
            let lr = a.cmp(b);
            if last_rev { lr.reverse() } else { lr }
        }
    };
    // Check mode (-c / -C) uses the same tie-break as sorting and merging.
    if check {
        if plain_bytes {
            let rev = gflags.reverse;
            for idx in 1..lines.len() {
                let ord = if rev { lines[idx].cmp(lines[idx - 1]) } else { lines[idx - 1].cmp(lines[idx]) };
                let bad = if unique { ord != Ordering::Less } else { ord == Ordering::Greater };
                if bad {
                    if !check_quiet {
                        io.errf(format_args!("sort: disorder at line {}\n", idx + 1));
                    }
                    return 1;
                }
            }
            return 0;
        }
        for idx in 1..lines.len() {
            let ord = cmp_full(lines[idx - 1], lines[idx]);
            let bad = if unique { ord != Ordering::Less } else { ord == Ordering::Greater };
            if bad {
                if !check_quiet {
                    io.errf(format_args!("sort: disorder at line {}\n", idx + 1));
                }
                return 1;
            }
        }
        return 0;
    }

    if merge {
        // GNU sort -m: O(N log k) binary min-heap k-way merge streaming directly to output.
        let runs: Vec<Vec<&[u8]>> = bufs.iter().map(|b| split_records(b, sep)).collect();
        if plain_bytes {
            let rev = gflags.reverse;
            if runs.len() == 2 {
                let ra = &runs[0];
                let rb = &runs[1];
                return write_sort_out(out_file, io, cwd, &mut |w| {
                    let mut batch = Vec::with_capacity(64 * 1024 + 256);
                    let mut emitted = 0usize;
                    let mut prev: Option<&[u8]> = None;
                    let (mut ia, mut ib) = (0usize, 0usize);
                    while ia < ra.len() || ib < rb.len() {
                        if eff_limit.is_some_and(|k| emitted >= k) { break; }
                        let line = if ia < ra.len() && ib < rb.len() {
                            let ord = if rev { rb[ib].cmp(ra[ia]) } else { ra[ia].cmp(rb[ib]) };
                            if ord != Ordering::Greater {
                                let l = ra[ia]; ia += 1; l
                            } else {
                                let l = rb[ib]; ib += 1; l
                            }
                        } else if ia < ra.len() {
                            let l = ra[ia]; ia += 1; l
                        } else {
                            let l = rb[ib]; ib += 1; l
                        };
                        if unique && prev.is_some_and(|p| p == line) {
                            continue;
                        }
                        prev = Some(line);
                        batch.extend_from_slice(line);
                        batch.push(sep);
                        emitted += 1;
                        if batch.len() >= 64 * 1024 {
                            w.write_all(&batch)?;
                            batch.clear();
                        }
                    }
                    if !batch.is_empty() { w.write_all(&batch)?; }
                    w.flush()
                });
            }
            let mut pos = vec![0usize; runs.len()];
            let mut heap: Vec<usize> = (0..runs.len()).filter(|&r| !runs[r].is_empty()).collect();
            let heap_lt = |a: usize, b: usize, pos: &[usize]| -> bool {
                let ord = if rev {
                    runs[b][pos[b]].cmp(runs[a][pos[a]])
                } else {
                    runs[a][pos[a]].cmp(runs[b][pos[b]])
                };
                match ord {
                    Ordering::Less => true,
                    Ordering::Equal => a < b,
                    Ordering::Greater => false,
                }
            };
            let sift_down = |heap: &mut [usize], mut i: usize, pos: &[usize]| {
                let n = heap.len();
                loop {
                    let l = (i << 1) + 1;
                    if l >= n { break; }
                    let r = l + 1;
                    let sm = if r < n && heap_lt(heap[r], heap[l], pos) { r } else { l };
                    if heap_lt(heap[sm], heap[i], pos) {
                        heap.swap(i, sm);
                        i = sm;
                    } else {
                        break;
                    }
                }
            };
            for i in (0..heap.len() / 2).rev() {
                sift_down(&mut heap, i, &pos);
            }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                let mut emitted = 0usize;
                let mut prev: Option<&[u8]> = None;
                while !heap.is_empty() {
                    if eff_limit.is_some_and(|k| emitted >= k) { break; }
                    let r = heap[0];
                    let line = runs[r][pos[r]];
                    pos[r] += 1;
                    if pos[r] < runs[r].len() {
                        sift_down(&mut heap, 0, &pos);
                    } else {
                        let last = heap.pop().unwrap();
                        if !heap.is_empty() {
                            heap[0] = last;
                            sift_down(&mut heap, 0, &pos);
                        }
                    }
                    if unique && prev.is_some_and(|p| p == line) {
                        continue;
                    }
                    prev = Some(line);
                    batch.extend_from_slice(line);
                    batch.push(sep);
                    emitted += 1;
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        }
        let mut pos = vec![0usize; runs.len()];
        let mut heap: Vec<usize> = (0..runs.len()).filter(|&r| !runs[r].is_empty()).collect();
        let heap_lt = |a: usize, b: usize, pos: &[usize]| -> bool {
            match cmp_full(runs[a][pos[a]], runs[b][pos[b]]) {
                Ordering::Less => true,
                Ordering::Equal => a < b,
                Ordering::Greater => false,
            }
        };
        let sift_down = |heap: &mut [usize], mut i: usize, pos: &[usize]| {
            let n = heap.len();
            loop {
                let l = (i << 1) + 1;
                if l >= n { break; }
                let r = l + 1;
                let sm = if r < n && heap_lt(heap[r], heap[l], pos) { r } else { l };
                if heap_lt(heap[sm], heap[i], pos) {
                    heap.swap(i, sm);
                    i = sm;
                } else {
                    break;
                }
            }
        };
        for i in (0..heap.len() / 2).rev() {
            sift_down(&mut heap, i, &pos);
        }
        return write_sort_out(out_file, io, cwd, &mut |w| {
            let mut batch = Vec::with_capacity(64 * 1024 + 256);
            let mut emitted = 0usize;
            let mut prev: Option<&[u8]> = None;
            while !heap.is_empty() {
                if eff_limit.is_some_and(|k| emitted >= k) { break; }
                let r = heap[0];
                let line = runs[r][pos[r]];
                pos[r] += 1;
                if pos[r] < runs[r].len() {
                    sift_down(&mut heap, 0, &pos);
                } else {
                    let last = heap.pop().unwrap();
                    if !heap.is_empty() {
                        heap[0] = last;
                        sift_down(&mut heap, 0, &pos);
                    }
                }
                if unique {
                    if let Some(p) = prev {
                        if cmp_keys(p, line) == Ordering::Equal {
                            continue;
                        }
                    }
                }
                prev = Some(line);
                batch.extend_from_slice(line);
                batch.push(sep);
                emitted += 1;
                if batch.len() >= 64 * 1024 {
                    w.write_all(&batch)?;
                    batch.clear();
                }
            }
            if !batch.is_empty() { w.write_all(&batch)?; }
            w.flush()
        });
    } else {
        let width = keys.len().max(1);
        let single = keys.first().filter(|k| k.has_own_flags).map_or(&gflags, |k| &k.flags);
        let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
        let par_depth = |n: usize| -> u8 {
            if n >= 262_144 && avail >= 8 { 3 }
            else if n >= 65_536 && avail >= 4 { 2 }
            else if n >= 32_768 && avail >= 2 { 1 }
            else { 0 }
        };
        if width == 1 && single.numeric && lines.len() <= u32::MAX as usize {
            let depth = par_depth(lines.len());
            let ks_ref = keys.first();
            let simple_delim_f: Option<(u8, usize)> = ks_ref.and_then(|k| {
                delim.filter(|_| {
                    k.start_char <= 1 && k.end_char == 0 && k.end_field == Some(k.start_field)
                }).map(|d| (d, k.start_field.saturating_sub(1)))
            });
            let mut all_exact = true;
            let mut recs: Vec<(u64, u32)> = if depth > 0 && lines.len() >= 65_536 {
                let mut v = vec![(0u64, 0u32); lines.len()];
                let nt = (1usize << depth).min(avail);
                let chunk = lines.len().div_ceil(nt);
                let exact_flag = std::sync::atomic::AtomicBool::new(true);
                let ignore_blanks = single.ignore_blanks;
                let rev = single.reverse;
                std::thread::scope(|s| {
                    for (ci, rec_chunk) in v.chunks_mut(chunk).enumerate() {
                        let base = ci * chunk;
                        let line_chunk = &lines[base..base + rec_chunk.len()];
                        let exact_ref = &exact_flag;
                        s.spawn(move || {
                            let mut local_exact = true;
                            if let Some((d, fidx)) = simple_delim_f {
                                for (j, &line) in line_chunk.iter().enumerate() {
                                    let (val, ex) = leading_num_exact(extract_one_delim_field(line, d, fidx), num_loc);
                                    local_exact &= ex;
                                    rec_chunk[j] = (f64_sort_key(val, rev), (base + j) as u32);
                                }
                            } else if let Some(k) = ks_ref {
                                for (j, &line) in line_chunk.iter().enumerate() {
                                    let (val, ex) = leading_num_exact(extract_key(line, k, delim, ignore_blanks), num_loc);
                                    local_exact &= ex;
                                    rec_chunk[j] = (f64_sort_key(val, rev), (base + j) as u32);
                                }
                            } else {
                                for (j, &line) in line_chunk.iter().enumerate() {
                                    let (val, ex) = leading_num_exact(line, num_loc);
                                    local_exact &= ex;
                                    rec_chunk[j] = (f64_sort_key(val, rev), (base + j) as u32);
                                }
                            }
                            if !local_exact {
                                exact_ref.store(false, std::sync::atomic::Ordering::Relaxed);
                            }
                        });
                    }
                });
                all_exact = exact_flag.load(std::sync::atomic::Ordering::Relaxed);
                v
            } else {
                let mut v = Vec::with_capacity(lines.len());
                if let Some((d, fidx)) = simple_delim_f {
                    for (idx, &line) in lines.iter().enumerate() {
                        let (val, ex) = leading_num_exact(extract_one_delim_field(line, d, fidx), num_loc);
                        all_exact &= ex;
                        v.push((f64_sort_key(val, single.reverse), idx as u32));
                    }
                } else if let Some(k) = ks_ref {
                    for (idx, &line) in lines.iter().enumerate() {
                        let (val, ex) = leading_num_exact(extract_key(line, k, delim, single.ignore_blanks), num_loc);
                        all_exact &= ex;
                        v.push((f64_sort_key(val, single.reverse), idx as u32));
                    }
                } else {
                    for (idx, &line) in lines.iter().enumerate() {
                        let (val, ex) = leading_num_exact(line, num_loc);
                        all_exact &= ex;
                        v.push((f64_sort_key(val, single.reverse), idx as u32));
                    }
                }
                v
            };
            if depth == 0 {
                par_sort_num(&lines, &mut recs, &mut [], 0, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse, all_exact, num_loc);
            } else {
                let mut tmp = vec![(0u64, 0u32); recs.len()];
                par_sort_num(&lines, &mut recs, &mut tmp, depth, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse, all_exact, num_loc);
            }
            if unique {
                if all_exact {
                    recs.dedup_by(|a, b| a.0 == b.0);
                } else {
                    recs.dedup_by(|a, b| a.0 == b.0 && cmp_num_key(&lines, a.1, b.1, ks_ref, delim, single.ignore_blanks, num_loc) == Ordering::Equal);
                }
            }
            if let Some(k) = eff_limit { recs.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for &(_, idx) in &recs {
                    batch.extend_from_slice(lines[idx as usize]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        } else if width == 1
            && !single.numeric
            && !single.general_num
            && !single.human_num
            && !single.month
            && !single.random
            && !single.version
            && !single.dict_order
            && !single.ignore_nonprinting
            && lines.len() <= u32::MAX as usize
        {
            // Zero-alloc compact 16-byte KeyRec parallel sort for `-f`, `-b`, and single `-k` byte/folded keys.
            let fold = single.ignore_case;
            let ks_ref = keys.first();
            let simple_delim_f: Option<(u8, usize)> = ks_ref.and_then(|k| {
                delim.filter(|_| {
                    k.start_char <= 1 && k.end_char == 0 && k.end_field == Some(k.start_field)
                }).map(|d| (d, k.start_field.saturating_sub(1)))
            });
            let depth = par_depth(lines.len());
            let mut recs: Vec<KeyRec> = if depth > 0 && lines.len() >= 65_536 {
                let mut v = vec![KeyRec { prefix: 0, idx: 0, k_off: 0, k_len: 0 }; lines.len()];
                let nt = (1usize << depth).min(avail);
                let chunk = lines.len().div_ceil(nt);
                let ignore_blanks = single.ignore_blanks;
                std::thread::scope(|s| {
                    for (ci, rec_chunk) in v.chunks_mut(chunk).enumerate() {
                        let base = ci * chunk;
                        let line_chunk = &lines[base..base + rec_chunk.len()];
                        s.spawn(move || {
                            for (j, &line) in line_chunk.iter().enumerate() {
                                let kslice = if let Some((d, fidx)) = simple_delim_f {
                                    let mut fs = extract_one_delim_field(line, d, fidx);
                                    if ignore_blanks {
                                        while fs.first().is_some_and(|c| *c == b' ' || *c == b'\t') { fs = &fs[1..]; }
                                    }
                                    fs
                                } else if let Some(k) = ks_ref {
                                    extract_key(line, k, delim, ignore_blanks)
                                } else {
                                    let mut ls = line;
                                    if ignore_blanks {
                                        while ls.first().is_some_and(|c| *c == b' ' || *c == b'\t') { ls = &ls[1..]; }
                                    }
                                    ls
                                };
                                rec_chunk[j] = make_key_rec(line, kslice, (base + j) as u32, fold);
                            }
                        });
                    }
                });
                v
            } else {
                let mut v = Vec::with_capacity(lines.len());
                for (idx, &line) in lines.iter().enumerate() {
                    let kslice = if let Some((d, fidx)) = simple_delim_f {
                        let mut fs = extract_one_delim_field(line, d, fidx);
                        if single.ignore_blanks {
                            while fs.first().is_some_and(|c| *c == b' ' || *c == b'\t') { fs = &fs[1..]; }
                        }
                        fs
                    } else if let Some(k) = ks_ref {
                        extract_key(line, k, delim, single.ignore_blanks)
                    } else {
                        let mut ls = line;
                        if single.ignore_blanks {
                            while ls.first().is_some_and(|c| *c == b' ' || *c == b'\t') { ls = &ls[1..]; }
                        }
                        ls
                    };
                    v.push(make_key_rec(line, kslice, idx as u32, fold));
                }
                v
            };
            if depth == 0 {
                par_sort_key(&lines, &mut recs, &mut [], 0, ks_ref, delim, single.ignore_blanks, fold, single.reverse, stable, gflags.reverse);
            } else {
                let mut tmp = vec![KeyRec { prefix: 0, idx: 0, k_off: 0, k_len: 0 }; recs.len()];
                par_sort_key(&lines, &mut recs, &mut tmp, depth, ks_ref, delim, single.ignore_blanks, fold, single.reverse, stable, gflags.reverse);
            }
            if unique {
                recs.dedup_by(|a, b| cmp_key_only(&lines, *a, *b, ks_ref, delim, single.ignore_blanks, fold) == Ordering::Equal);
            }
            if let Some(k) = eff_limit { recs.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for r in &recs {
                    batch.extend_from_slice(lines[r.idx as usize]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        } else if width == 1 && single.version && lines.len() <= u32::MAX as usize {
            // Compact 16-byte VerRec parallel sort for `-V` (caches <=4B prefix + 3 packed u16 version ints).
            let ks_ref = keys.first();
            let depth = par_depth(lines.len());
            let mut recs: Vec<VerRec> = if depth > 0 && lines.len() >= 131_072 {
                let mut v = vec![VerRec { nums_meta: 0, prefix: 0, idx: 0 }; lines.len()];
                let nt = (1usize << depth).min(avail);
                let chunk = lines.len().div_ceil(nt);
                std::thread::scope(|s| {
                    for (ci, rec_chunk) in v.chunks_mut(chunk).enumerate() {
                        let base = ci * chunk;
                        let line_chunk = &lines[base..base + rec_chunk.len()];
                        let ignore_blanks = single.ignore_blanks;
                        s.spawn(move || {
                            for (j, &line) in line_chunk.iter().enumerate() {
                                let mut kslice = match ks_ref {
                                    Some(k) => extract_key(line, k, delim, ignore_blanks),
                                    None => line,
                                };
                                if ignore_blanks {
                                    while kslice.first().is_some_and(|c| *c == b' ' || *c == b'\t') { kslice = &kslice[1..]; }
                                }
                                rec_chunk[j] = make_ver_rec(kslice, (base + j) as u32);
                            }
                        });
                    }
                });
                v
            } else {
                let mut v = Vec::with_capacity(lines.len());
                for (idx, &line) in lines.iter().enumerate() {
                    let mut kslice = match ks_ref {
                        Some(k) => extract_key(line, k, delim, single.ignore_blanks),
                        None => line,
                    };
                    if single.ignore_blanks {
                        while kslice.first().is_some_and(|c| *c == b' ' || *c == b'\t') { kslice = &kslice[1..]; }
                    }
                    v.push(make_ver_rec(kslice, idx as u32));
                }
                v
            };
            if depth == 0 {
                par_sort_ver(&lines, &mut recs, &mut [], 0, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse);
            } else {
                let mut tmp = vec![VerRec { nums_meta: 0, prefix: 0, idx: 0 }; recs.len()];
                par_sort_ver(&lines, &mut recs, &mut tmp, depth, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse);
            }
            if unique {
                recs.dedup_by(|a, b| cmp_ver_only(&lines, *a, *b, ks_ref, delim, single.ignore_blanks, single.reverse) == Ordering::Equal);
            }
            if let Some(k) = eff_limit { recs.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for r in &recs {
                    batch.extend_from_slice(lines[r.idx as usize]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        } else if width == 1 && single.human_num && lines.len() <= u32::MAX as usize {
            // Compact 16-byte HumRec parallel sort for `-h` (single-pass extraction + zero-gather output).
            let ks_ref = keys.first();
            let simple_delim_f: Option<(u8, usize)> = ks_ref.and_then(|k| {
                delim.filter(|_| {
                    k.start_char <= 1 && k.end_char == 0 && k.end_field == Some(k.start_field)
                }).map(|d| (d, k.start_field.saturating_sub(1)))
            });
            let depth = par_depth(lines.len());
            let mut all_exact = true;
            let mut recs: Vec<HumRec> = if depth > 0 && lines.len() >= 262_144 {
                let mut v = vec![HumRec { val_bits: 0, idx: 0, tag: 0 }; lines.len()];
                let nt = (1usize << depth).min(avail);
                let chunk = lines.len().div_ceil(nt);
                let exact_flag = std::sync::atomic::AtomicBool::new(true);
                let rev = single.reverse;
                let ignore_blanks = single.ignore_blanks;
                std::thread::scope(|s| {
                    for (ci, rec_chunk) in v.chunks_mut(chunk).enumerate() {
                        let base = ci * chunk;
                        let line_chunk = &lines[base..base + rec_chunk.len()];
                        let exact_ref = &exact_flag;
                        s.spawn(move || {
                            let mut local_exact = true;
                            for (j, &line) in line_chunk.iter().enumerate() {
                                let kslice = if let Some((d, fidx)) = simple_delim_f {
                                    extract_one_delim_field(line, d, fidx)
                                } else if let Some(k) = ks_ref {
                                    extract_key(line, k, delim, ignore_blanks)
                                } else {
                                    line
                                };
                                let (rec, ex) = make_hum_rec(kslice, (base + j) as u32, rev, num_loc);
                                local_exact &= ex;
                                rec_chunk[j] = rec;
                            }
                            if !local_exact {
                                exact_ref.store(false, std::sync::atomic::Ordering::Relaxed);
                            }
                        });
                    }
                });
                all_exact = exact_flag.load(std::sync::atomic::Ordering::Relaxed);
                v
            } else {
                let mut v = Vec::with_capacity(lines.len());
                for (idx, &line) in lines.iter().enumerate() {
                    let kslice = if let Some((d, fidx)) = simple_delim_f {
                        extract_one_delim_field(line, d, fidx)
                    } else if let Some(k) = ks_ref {
                        extract_key(line, k, delim, single.ignore_blanks)
                    } else {
                        line
                    };
                    let (rec, ex) = make_hum_rec(kslice, idx as u32, single.reverse, num_loc);
                    all_exact &= ex;
                    v.push(rec);
                }
                v
            };
            if depth == 0 {
                par_sort_hum(&lines, &mut recs, &mut [], 0, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse, all_exact, num_loc);
            } else {
                let mut tmp = vec![HumRec { val_bits: 0, idx: 0, tag: 0 }; recs.len()];
                par_sort_hum(&lines, &mut recs, &mut tmp, depth, ks_ref, delim, single.ignore_blanks, single.reverse, stable, gflags.reverse, all_exact, num_loc);
            }
            if unique {
                if all_exact {
                    recs.dedup_by(|a, b| a.tag == b.tag && a.val_bits == b.val_bits);
                } else {
                    recs.dedup_by(|a, b| {
                        a.tag == b.tag
                            && a.val_bits == b.val_bits
                            && cmp_num_key(&lines, a.idx, b.idx, ks_ref, delim, single.ignore_blanks, num_loc) == Ordering::Equal
                    });
                }
            }
            if let Some(k) = eff_limit { recs.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for r in &recs {
                    batch.extend_from_slice(lines[r.idx as usize]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        } else if keys.len() == 2 && lines.len() <= u32::MAX as usize && {
            let fl1 = if keys[0].has_own_flags { &keys[0].flags } else { &gflags };
            let fl2 = if keys[1].has_own_flags { &keys[1].flags } else { &gflags };
            let ok = |fl: &SortFlags| {
                !fl.general_num && !fl.human_num && !fl.month && !fl.random
                    && !fl.version && !fl.dict_order && !fl.ignore_nonprinting
            };
            ok(fl1) && ok(fl2)
        } {
            // Compact 32-byte inline 2-key parallel sort (eliminates 40B PreKey table & dyn Fn).
            let ks1 = &keys[0];
            let ks2 = &keys[1];
            let fl1 = if ks1.has_own_flags { &ks1.flags } else { &gflags };
            let fl2 = if ks2.has_own_flags { &ks2.flags } else { &gflags };
            let simple_delim_pair = delim.filter(|_| {
                ks1.start_char == 0 && ks1.end_char == 0 && ks1.end_field == Some(ks1.start_field)
                    && ks2.start_char == 0 && ks2.end_char == 0 && ks2.end_field == Some(ks2.start_field)
            });
            let f1 = ks1.start_field.saturating_sub(1);
            let f2 = ks2.start_field.saturating_sub(1);
            let mut recs = vec![Key2Rec { k1: 0, k2: 0, idx: 0, off1: 0, len1: 0, off2: 0, len2: 0 }; lines.len()];
            let depth = par_depth(recs.len());
            let build_key2_item = |line: &[u8], idx: u32, e1: &mut bool, e2: &mut bool| -> Key2Rec {
                let (mut s1, mut s2) = if let Some(d) = simple_delim_pair {
                    extract_two_delim_fields(line, d, f1, f2)
                } else {
                    (
                        extract_key(line, ks1, delim, fl1.ignore_blanks),
                        extract_key(line, ks2, delim, fl2.ignore_blanks),
                    )
                };
                if fl1.ignore_blanks {
                    while s1.first().is_some_and(|c| *c == b' ' || *c == b'\t') { s1 = &s1[1..]; }
                }
                if fl2.ignore_blanks {
                    while s2.first().is_some_and(|c| *c == b' ' || *c == b'\t') { s2 = &s2[1..]; }
                }
                let (k1, off1, len1) = if fl1.numeric {
                    let (v, ex) = leading_num_exact(s1, num_loc);
                    *e1 &= ex;
                    (f64_sort_key(v, fl1.reverse), 0, 0)
                } else {
                    pack_text_key(line, s1, fl1.ignore_case)
                };
                let (k2, off2, len2) = if fl2.numeric {
                    let (v, ex) = leading_num_exact(s2, num_loc);
                    *e2 &= ex;
                    (f64_sort_key(v, fl2.reverse), 0, 0)
                } else {
                    pack_text_key(line, s2, fl2.ignore_case)
                };
                Key2Rec { k1, k2, idx, off1, len1, off2, len2 }
            };
            let (mut exact1, mut exact2) = (true, true);
            if depth > 0 && lines.len() >= 65_536 {
                let nt = (1usize << depth).min(avail);
                let chunk = lines.len().div_ceil(nt);
                let flags: Vec<(bool, bool)> = std::thread::scope(|s| {
                    let mut hs = Vec::with_capacity(nt);
                    for (ci, rec_chunk) in recs.chunks_mut(chunk).enumerate() {
                        let base = ci * chunk;
                        let line_chunk = &lines[base..base + rec_chunk.len()];
                        hs.push(s.spawn(move || {
                            let (mut e1, mut e2) = (true, true);
                            for (j, &line) in line_chunk.iter().enumerate() {
                                rec_chunk[j] = build_key2_item(line, (base + j) as u32, &mut e1, &mut e2);
                            }
                            (e1, e2)
                        }));
                    }
                    hs.into_iter().map(|h| h.join().unwrap_or((false, false))).collect()
                });
                for (e1, e2) in flags {
                    exact1 &= e1;
                    exact2 &= e2;
                }
            } else {
                for (idx, &line) in lines.iter().enumerate() {
                    recs[idx] = build_key2_item(line, idx as u32, &mut exact1, &mut exact2);
                }
            }
            let cfg = Key2Cfg {
                ks1,
                ks2,
                delim,
                num1: fl1.numeric,
                num2: fl2.numeric,
                fold1: fl1.ignore_case,
                fold2: fl2.ignore_case,
                blanks1: fl1.ignore_blanks,
                blanks2: fl2.ignore_blanks,
                rev1: fl1.reverse,
                rev2: fl2.reverse,
                exact1,
                exact2,
                stable,
                line_rev: gflags.reverse,
                num_loc,
            };
            if depth == 0 {
                par_sort_key2(&lines, &mut recs, &mut [], 0, &cfg);
            } else {
                let mut tmp = vec![Key2Rec { k1: 0, k2: 0, idx: 0, off1: 0, len1: 0, off2: 0, len2: 0 }; recs.len()];
                par_sort_key2(&lines, &mut recs, &mut tmp, depth, &cfg);
            }
            if unique {
                recs.dedup_by(|a, b| cmp_key2_only(&lines, *a, *b, &cfg) == Ordering::Equal);
            }
            if let Some(k) = eff_limit { recs.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for r in &recs {
                    batch.extend_from_slice(lines[r.idx as usize]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        } else {
            let mut table = Vec::with_capacity(lines.len() * width);
            for &line in &lines {
                if keys.is_empty() {
                    table.push(PreKey::build(line, &gflags, rand_seed, num_loc));
                } else {
                    for k in &keys {
                        let fl = if k.has_own_flags { &k.flags } else { &gflags };
                        table.push(PreKey::build(extract_key(line, k, delim, fl.ignore_blanks), fl, rand_seed, num_loc));
                    }
                }
            }
            let compare = |i: usize, j: usize| {
                if width == 1 { return table[i].cmp_with(&table[j], single.reverse, num_loc); }
                for (k, spec) in keys.iter().enumerate() {
                    let reverse = if spec.has_own_flags { spec.flags.reverse } else { gflags.reverse };
                    let ord = table[i * width + k].cmp_with(&table[j * width + k], reverse, num_loc);
                    if ord != Ordering::Equal { return ord; }
                }
                Ordering::Equal
            };
            let cmp_all = |i: usize, j: usize| {
                let ord = compare(i, j);
                if ord != Ordering::Equal || stable { ord }
                else if gflags.reverse { lines[j].cmp(lines[i]) }
                else { lines[i].cmp(lines[j]) }
            };
            let mut order: Vec<_> = (0..lines.len()).collect();
            let depth = par_depth(order.len());
            if depth == 0 {
                order.sort_by(|&i, &j| cmp_all(i, j));
            } else {
                let mut tmp = vec![0usize; order.len()];
                par_sort_idx(&mut order, &mut tmp, depth, &cmp_all);
            }
            if unique { order.dedup_by(|a, b| compare(*a, *b) == Ordering::Equal); }
            if let Some(k) = eff_limit { order.truncate(k); }
            return write_sort_out(out_file, io, cwd, &mut |w| {
                let mut batch = Vec::with_capacity(64 * 1024 + 256);
                for &idx in &order {
                    batch.extend_from_slice(lines[idx]);
                    batch.push(sep);
                    if batch.len() >= 64 * 1024 {
                        w.write_all(&batch)?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() { w.write_all(&batch)?; }
                w.flush()
            });
        }
    }
}

// ========================================================================= uniq

#[inline(never)]
fn utf8_char_offset(s: &[u8], mut n: usize) -> usize {
    let mut i = 0;
    while i < s.len() && n > 0 {
        let len = match std::str::from_utf8(&s[i..(i + 4).min(s.len())]) {
            Ok(v) => v.chars().next().map_or(1, char::len_utf8),
            Err(e) if e.valid_up_to() > 0 => {
                std::str::from_utf8(&s[i..i + e.valid_up_to()]).unwrap().chars().next().map_or(1, char::len_utf8)
            }
            Err(_) => 1,
        };
        i += len;
        n -= 1;
    }
    i
}

#[inline(never)]
fn parse_usize_opt(v: Option<&str>, cmd: &str, opt: &str, io: &Io) -> Option<usize> {
    let Some(s) = v else {
        crate::applets::err_opt_arg(io, cmd, opt);
        return None;
    };
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.starts_with('+') {
        io.errf(format_args!("{}: invalid number '{}' for '{}'\n", cmd, s, opt));
        return None;
    }
    match t.parse::<usize>() {
        Ok(n) => Some(n),
        Err(_) => {
            io.errf(format_args!("{}: invalid number '{}' for '{}'\n", cmd, s, opt));
            None
        }
    }
}

#[inline]
fn uniq_eq_icase(a: &[u8], b: &[u8], tr_mode: u8) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if tr_mode == 0 {
        return a.eq_ignore_ascii_case(b);
    }
    // GNU uniq -i compares byte-wise via locale `toupper`:
    // - tr_TR.utf8 (tr_mode == 1): ASCII 'i' has no single-byte uppercase so 'i' != 'I'.
    // - tr_TR ISO-8859-9 (tr_mode == 2): 'i' <-> 0xDD (İ), 'I' <-> 0xFD (ı), Latin-5 0xE0..0xFE <-> 0xC0..0xDE.
    let fold = |x: u8| -> u8 {
        if tr_mode == 1 {
            if x == b'i' { b'i' } else { x.to_ascii_uppercase() }
        } else {
            match x {
                b'i' => 0xdd,
                0xfd => b'I',
                b'a'..=b'z' => x - 32,
                0xe0..=0xf6 | 0xf8..=0xfc | 0xfe => x - 32,
                _ => x,
            }
        }
    };
    a.iter().zip(b.iter()).all(|(&x, &y)| fold(x) == fold(y))
}

#[inline(never)]
pub fn uniq_with_ctx(args: &[String], io: &Io, cwd: &Path, ctx: Option<&str>) -> i32 {
    let c_locale = matches!(ctx, Some("C" | "TR_SB"));
    let tr_mode: u8 = match ctx {
        Some("TR_UTF8") => 1,
        Some("TR_SB") => 2,
        _ => 0,
    };
    let (mut count, mut icase, mut zero) = (false, false, false);
    // GNU uniq 3-boolean model: output_unique, output_first_repeated, output_later_repeated
    let (mut out_unique, mut out_first_rep, mut out_later_rep) = (true, true, false);
    let mut delimit_groups: u8 = 0; // 0=none, 1=prepend, 2=separate
    let mut grouping: u8 = 0;       // 0=off, 1=separate, 2=prepend, 3=append, 4=both
    let mut used_filter_opt = false;
    let (mut skip_fields, mut skip_chars, mut check_chars) = (0usize, 0usize, None::<usize>);
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    const UNIQ_LONG: &[&str] = &[
        "--count", "--repeated", "--all-repeated", "--group", "--unique",
        "--ignore-case", "--zero-terminated", "--skip-fields", "--skip-chars", "--check-chars",
    ];
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a.starts_with("--") {
                match match_long_opt(a, UNIQ_LONG) {
                    Some(("--count", None)) => { count = true; used_filter_opt = true; }
                    Some(("--repeated", None)) => { out_unique = false; used_filter_opt = true; }
                    Some(("--all-repeated", inline)) => {
                        delimit_groups = match inline {
                            None | Some("none") => 0,
                            Some("prepend") => 1,
                            Some("separate") => 2,
                            Some(v) => { crate::applets::err_arg_for(io, "uniq", &(v), "--all-repeated"); return 1; }
                        };
                        out_unique = false; out_later_rep = true; used_filter_opt = true;
                    }
                    Some(("--group", inline)) => {
                        grouping = match inline {
                            None | Some("separate") => 1,
                            Some("prepend") => 2,
                            Some("append") => 3,
                            Some("both") => 4,
                            Some(v) => { crate::applets::err_arg_for(io, "uniq", &(v), "--group"); return 1; }
                        };
                    }
                    Some(("--unique", None)) => { out_first_rep = false; used_filter_opt = true; }
                    Some(("--ignore-case", None)) => icase = true,
                    Some(("--zero-terminated", None)) => zero = true,
                    Some((opt @ ("--skip-fields" | "--skip-chars" | "--check-chars"), inline)) => {
                        let v = inline.or_else(|| { i += 1; args.get(i).map(|s| s.as_str()) });
                        let Some(n) = parse_usize_opt(v, "uniq", opt, io) else { return 1; };
                        match opt {
                            "--skip-fields" => skip_fields = n,
                            "--skip-chars" => skip_chars = n,
                            _ => check_chars = Some(n),
                        }
                    }
                    _ => { crate::applets::err_unrec_opt(io, "uniq", a); return 1; }
                }
            } else if a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) {
                skip_fields = a[1..].parse::<usize>().unwrap_or(usize::MAX);
            } else {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'c' => { count = true; used_filter_opt = true; }
                        b'd' => { out_unique = false; used_filter_opt = true; }
                        b'D' => { out_unique = false; out_later_rep = true; delimit_groups = 0; used_filter_opt = true; }
                        b'u' => { out_first_rep = false; used_filter_opt = true; }
                        b'i' => icase = true,
                        b'z' => zero = true,
                        b'f' | b's' | b'w' => {
                            let ch = bs[k];
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(n) = parse_usize_opt(v, "uniq", &a[k..k + 1], io) else { return 1; };
                            match ch { b'f' => skip_fields = n, b's' => skip_chars = n, _ => check_chars = Some(n) }
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "uniq", c as char); return 1; }
                    }
                    k += 1;
                }
            }
        } else if !done && a.starts_with('+') && a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) {
            skip_chars = a[1..].parse::<usize>().unwrap_or(usize::MAX);
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.len() > 2 {
        crate::applets::err_extra(io, "uniq", &(files[2]));
        return 1;
    }
    if grouping != 0 && used_filter_opt {
        io.err("uniq: --group is mutually exclusive with -c/-d/-D/-u\n");
        return 1;
    }
    if count && out_later_rep {
        io.err("uniq: printing all duplicated lines and repeat counts is meaningless\n");
        return 1;
    }
    let inp = files.first().map(|s| s.as_str()).unwrap_or("-");
    let out_dev_fd = files.get(1).and_then(|s| dev_out_fd(s.as_str()));
    let same_in_out = match files.get(1).map(|s| s.as_str()) {
        Some(of) if of != "-" && out_dev_fd.is_none() && !is_dev_stdin(inp) => {
            crate::applets::fs_ops::same_file_id(&path::resolve(cwd, inp), &path::resolve(cwd, of), true, true)
        }
        _ => false,
    };
    let mem_in: Option<(Vec<u8>, usize)> = if same_in_out {
        match read_all_input(inp, io, cwd, "uniq") { Ok(b) => Some((b, 0)), Err(()) => return 1 }
    } else {
        None
    };
    let in_file = if mem_in.is_none() {
        match open_in_file(inp, io, cwd, "uniq") { Ok(f) => Some(f), Err(()) => return 1 }
    } else {
        None
    };
    let out_owned: Option<File> = match files.get(1).map(|s| s.as_str()) {
        Some(of) if of != "-" && out_dev_fd.is_none() => {
            let p = path::resolve(cwd, of);
            match File::create(&p) {
                Ok(f) => Some(f),
                Err(e) => { crate::applets::err_io(io, "uniq", of, &e); return 1; }
            }
        }
        _ => None,
    };
    let out_ref: &File = match out_owned.as_ref() {
        Some(f) => f,
        None => match io.fds[out_dev_fd.unwrap_or(1)].as_deref() { Some(f) => f, None => return 1 },
    };
    let sep = if zero { 0u8 } else { b'\n' };

    // Fast path for standard `uniq` / `uniq -c` / `uniq -i` / `uniq -ic` / `uniq -d` / `uniq -u`:
    // direct 256 KiB raw reads, SWAR 8-byte case-folding compare, stack `{:7} ` integer formatting,
    // and direct 64 KiB output buffer writes (no BufWriter/fmt::Write overhead).
    if skip_fields == 0
        && skip_chars == 0
        && check_chars.is_none()
        && grouping == 0
        && delimit_groups == 0
        && tr_mode == 0
        && !out_later_rep
    {
        #[inline(always)]
        fn push_uniq_entry(obuf: &mut Vec<u8>, count: bool, cnt: u64, line: &[u8], sep: u8) {
            if count {
                let mut d = [b' '; 24];
                let mut v = cnt;
                let mut p = 24usize;
                loop {
                    p -= 1;
                    d[p] = b'0' + (v % 10) as u8;
                    v /= 10;
                    if v == 0 { break; }
                }
                let start = p.min(17); // 24 - 7 = 17 => minimum width 7 right-aligned
                obuf.extend_from_slice(&d[start..24]);
                obuf.push(b' ');
            }
            obuf.extend_from_slice(line);
            obuf.push(sep);
        }
        let mut out_f = out_ref;
        let mut obuf: Vec<u8> = Vec::with_capacity(96 * 1024);
        let mut prev: Vec<u8> = Vec::new();
        let mut has_prev = false;
        let mut run_cnt: u64 = 0;
        let mut wr: std::io::Result<()> = Ok(());
        let mut feed_fast = |line: &[u8]| -> std::io::Result<()> {
            if !has_prev {
                prev.extend_from_slice(line);
                has_prev = true;
                run_cnt = 1;
                return Ok(());
            }
            let same = if icase { eq_fold_bytes(&prev, line) } else { prev.as_slice() == line };
            if same {
                run_cnt += 1;
            } else {
                if (run_cnt == 1 && out_unique) || (run_cnt > 1 && out_first_rep) {
                    push_uniq_entry(&mut obuf, count, run_cnt, &prev, sep);
                    if obuf.len() >= 64 * 1024 {
                        out_f.write_all(&obuf)?;
                        obuf.clear();
                    }
                }
                prev.clear();
                prev.extend_from_slice(line);
                run_cnt = 1;
            }
            Ok(())
        };
        if let Some((buf, _)) = mem_in.as_ref() {
            let mut pos = 0usize;
            for end in memchr::memchr_iter(sep, buf) {
                wr = feed_fast(&buf[pos..end]);
                if wr.is_err() { break; }
                pos = end + 1;
            }
            if wr.is_ok() && pos < buf.len() {
                wr = feed_fast(&buf[pos..]);
            }
        } else {
            let mut fr = in_file.as_ref().unwrap().as_file();
            let mut rbuf = vec![0u8; 256 * 1024];
            let mut valid = 0usize;
            let mut eof = false;
            while (!eof || valid > 0) && wr.is_ok() {
                while !eof && valid < rbuf.len() {
                    match fr.read(&mut rbuf[valid..]) {
                        Ok(0) => eof = true,
                        Ok(n) => valid += n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => {
                            drop(feed_fast);
                            if !obuf.is_empty() { let _ = out_f.write_all(&obuf); }
                            crate::applets::err_io(io, "uniq", inp, &e);
                            return 1;
                        }
                    }
                }
                if valid == 0 { break; }
                if let Some(last_sep) = memchr::memrchr(sep, &rbuf[..valid]) {
                    let complete = &rbuf[..=last_sep];
                    let mut start = 0usize;
                    for end in memchr::memchr_iter(sep, complete) {
                        wr = feed_fast(&complete[start..end]);
                        if wr.is_err() { break; }
                        start = end + 1;
                    }
                    let rem = valid - (last_sep + 1);
                    if rem > 0 { rbuf.copy_within(last_sep + 1..valid, 0); }
                    valid = rem;
                } else if eof {
                    wr = feed_fast(&rbuf[..valid]);
                    valid = 0;
                } else {
                    rbuf.resize(rbuf.len() * 2, 0);
                }
            }
        }
        drop(feed_fast);
        if wr.is_ok() && has_prev && ((run_cnt == 1 && out_unique) || (run_cnt > 1 && out_first_rep)) {
            push_uniq_entry(&mut obuf, count, run_cnt, &prev, sep);
        }
        if wr.is_ok() && !obuf.is_empty() {
            wr = out_f.write_all(&obuf);
        }
        return finish_w(wr, 0);
    }

    let mut out = BufWriter::with_capacity(64 * 1024, out_ref);
    let mut rd = in_file.as_ref().map(|f| BufReader::with_capacity(256 * 1024, f.as_file()));
    let sep_b = [sep];

    let mut prev = Vec::new();
    let mut prev_kr: (usize, usize) = (0, 0);
    let mut cur = Vec::new();
    let mut has_prev = false;
    let mut run_cnt: u64 = 0;
    let mut first_group = true;
    let mut emitted_prev = false;

    #[inline]
    fn uniq_key_range(l: &[u8], skip_fields: usize, skip_chars: usize, check_chars: Option<usize>, c_locale: bool) -> (usize, usize) {
        let mut p = 0;
        for _ in 0..skip_fields {
            while p < l.len() && matches!(l[p], b' ' | b'\t' | b'\n') { p += 1; }
            while p < l.len() && !matches!(l[p], b' ' | b'\t' | b'\n') { p += 1; }
        }
        let s = &l[p.min(l.len())..];
        let skip_b = if skip_chars == 0 {
            0
        } else if c_locale || s.get(..skip_chars).map_or_else(|| s.is_ascii(), |pref| pref.is_ascii()) {
            skip_chars.min(s.len())
        } else {
            utf8_char_offset(s, skip_chars)
        };
        let ks = p.min(l.len()) + skip_b;
        let rem = &l[ks..];
        let len_b = match check_chars {
            Some(w) if c_locale || rem.get(..w).map_or_else(|| rem.is_ascii(), |pref| pref.is_ascii()) => w.min(rem.len()),
            Some(w) => utf8_char_offset(rem, w),
            None => rem.len(),
        };
        (ks, ks + len_b)
    }

    let write_counted = |out: &mut BufWriter<&File>, cnt: u64, line: &[u8]| -> std::io::Result<()> {
        if count {
            write!(out, "{:7} ", cnt)?;
        }
        out.write_all(line)?;
        out.write_all(&sep_b)
    };

    let mut wr: std::io::Result<()> = Ok(());
    let mut feed_line = |line: &[u8]| -> std::io::Result<()> {
        if !has_prev {
            prev.clear();
            prev.extend_from_slice(line);
            prev_kr = uniq_key_range(&prev, skip_fields, skip_chars, check_chars, c_locale);
            has_prev = true;
            run_cnt = 1;
            emitted_prev = false;
            if grouping != 0 {
                if grouping == 2 || grouping == 4 {
                    out.write_all(&sep_b)?;
                }
                first_group = false;
                out.write_all(&prev)?;
                out.write_all(&sep_b)?;
                emitted_prev = true;
            }
            return Ok(());
        }
        let k1 = &prev[prev_kr.0..prev_kr.1];
        let kr2 = uniq_key_range(line, skip_fields, skip_chars, check_chars, c_locale);
        let k2 = &line[kr2.0..kr2.1];
        let same = if icase { uniq_eq_icase(k1, k2, tr_mode) } else { k1 == k2 };
        if same {
            run_cnt += 1;
            if grouping != 0 {
                out.write_all(line)?;
                out.write_all(&sep_b)?;
            } else if out_later_rep {
                if !emitted_prev {
                    if delimit_groups != 0 {
                        if delimit_groups == 1 || !first_group {
                            out.write_all(&sep_b)?;
                        }
                        first_group = false;
                    }
                    if out_first_rep {
                        out.write_all(&prev)?;
                        out.write_all(&sep_b)?;
                    }
                    emitted_prev = true;
                }
                out.write_all(line)?;
                out.write_all(&sep_b)?;
            }
        } else {
            if grouping == 0 {
                if run_cnt == 1 {
                    if out_unique {
                        write_counted(&mut out, 1, &prev)?;
                    }
                } else if !out_later_rep && out_first_rep {
                    if delimit_groups != 0 {
                        if delimit_groups == 1 || !first_group {
                            out.write_all(&sep_b)?;
                        }
                        first_group = false;
                    }
                    write_counted(&mut out, run_cnt, &prev)?;
                }
            }
            prev.clear();
            prev.extend_from_slice(line);
            prev_kr = kr2;
            run_cnt = 1;
            emitted_prev = false;
            if grouping != 0 {
                if grouping == 2 || grouping == 4 || ((grouping == 1 || grouping == 3) && !first_group) {
                    out.write_all(&sep_b)?;
                }
                first_group = false;
                out.write_all(&prev)?;
                out.write_all(&sep_b)?;
                emitted_prev = true;
            }
        }
        Ok(())
    };

    if let Some((buf, _)) = mem_in.as_ref() {
        let mut pos = 0usize;
        while pos < buf.len() {
            let line = if let Some(rel) = memchr::memchr(sep, &buf[pos..]) {
                let s = &buf[pos..pos + rel];
                pos += rel + 1;
                s
            } else {
                let s = &buf[pos..];
                pos = buf.len();
                s
            };
            wr = feed_line(line);
            if wr.is_err() {
                break;
            }
        }
    } else {
        let r = rd.as_mut().unwrap();
        loop {
            let mut consumed = 0usize;
            let mut hit_eof = false;
            let mut use_fallback = false;
            match r.fill_buf() {
                Ok([]) => {
                    hit_eof = true;
                }
                Ok(avail) => {
                    if let Some(last_sep) = memchr::memrchr(sep, avail) {
                        let complete = &avail[..=last_sep];
                        let mut start = 0usize;
                        for end in memchr::memchr_iter(sep, complete) {
                            wr = feed_line(&complete[start..end]);
                            if wr.is_err() {
                                break;
                            }
                            start = end + 1;
                        }
                        consumed = last_sep + 1;
                    } else {
                        use_fallback = true;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    drop(feed_line);
                    crate::applets::err_io(io, "uniq", inp, &e);
                    let _ = out.flush();
                    return 1;
                }
            }
            if consumed > 0 {
                r.consume(consumed);
            }
            if hit_eof || wr.is_err() {
                break;
            }
            if use_fallback {
                match read_record(r, sep, &mut cur) {
                    Ok(None) => break,
                    Ok(Some(_)) => {
                        wr = feed_line(&cur);
                        if wr.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        drop(feed_line);
                        crate::applets::err_io(io, "uniq", inp, &e);
                        let _ = out.flush();
                        return 1;
                    }
                }
            }
        }
    }
    drop(feed_line);
    if wr.is_ok() && has_prev {
        if grouping != 0 {
            if grouping == 3 || grouping == 4 {
                wr = out.write_all(&sep_b);
            }
        } else if run_cnt == 1 {
            if out_unique {
                wr = write_counted(&mut out, 1, &prev);
            }
        } else if !out_later_rep && out_first_rep {
            if delimit_groups != 0 && (delimit_groups == 1 || !first_group) {
                wr = out.write_all(&sep_b);
            }
            if wr.is_ok() {
                wr = write_counted(&mut out, run_cnt, &prev);
            }
        }
    }
    finish_w(wr.and_then(|_| out.flush()), 0)
}

// ========================================================================= cut

fn parse_cut_num(s: &str) -> Result<usize, ()> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let n = s.parse::<usize>().map_err(|_| ())?;
    if n == 0 || n == usize::MAX {
        return Err(());
    }
    Ok(n)
}

fn parse_ranges(spec: &str) -> Result<Vec<(usize, Option<usize>)>, String> {
    if spec.is_empty() {
        return Err(spec.to_string());
    }
    let mut out = Vec::new();
    for part in spec.split(|c| c == ',' || c == ' ' || c == '\t') {
        if part.is_empty() {
            return Err(spec.to_string());
        }
        if let Some((a, b)) = part.split_once('-') {
            if a.is_empty() && b.is_empty() {
                return Err(part.to_string());
            }
            let lo = if a.is_empty() { 1 } else { parse_cut_num(a).map_err(|_| part.to_string())? };
            let hi = if b.is_empty() { None } else { Some(parse_cut_num(b).map_err(|_| part.to_string())?) };
            if hi.is_some_and(|h| h < lo) {
                return Err(part.to_string());
            }
            out.push((lo, hi));
        } else {
            let n = parse_cut_num(part).map_err(|_| part.to_string())?;
            out.push((n, Some(n)));
        }
    }
    if out.is_empty() { return Err(spec.to_string()); }
    Ok(out)
}

fn normalize_ranges(mut ranges: Vec<(usize, Option<usize>)>, complement: bool) -> Vec<(usize, Option<usize>)> {
    crate::applets::sort_cold(&mut ranges, |&(a0, a1), &(b0, b1)| {
        (a0, a1.unwrap_or(usize::MAX)).cmp(&(b0, b1.unwrap_or(usize::MAX)))
    });
    let mut merged: Vec<(usize, Option<usize>)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if let Some(last) = merged.last_mut() {
            let overlap = match last.1 {
                None => true,
                Some(prev_hi) => if complement { lo <= prev_hi.saturating_add(1) } else { lo <= prev_hi },
            };
            if overlap {
                last.1 = match (last.1, hi) {
                    (None, _) | (_, None) => None,
                    (Some(a), Some(b)) => Some(a.max(b)),
                };
                continue;
            }
        }
        merged.push((lo, hi));
    }
    if !complement {
        return merged;
    }
    let mut comp = Vec::new();
    let mut cur = 1usize;
    for (lo, hi) in merged {
        if cur < lo {
            comp.push((cur, Some(lo - 1)));
        }
        match hi {
            Some(h) => cur = h.saturating_add(1),
            None => return comp,
        }
    }
    comp.push((cur, None));
    comp
}

fn in_ranges(idx1: usize, ranges: &[(usize, Option<usize>)]) -> bool {
    ranges.iter().any(|&(lo, hi)| idx1 >= lo && hi.map_or(true, |h| idx1 <= h))
}

#[inline]
fn push_byte_ranges_vec(line: &[u8], ranges: &[(usize, Option<usize>)], odel: &[u8], dst: &mut Vec<u8>) {
    let len = line.len();
    let mut first = true;
    for &(lo, hi_opt) in ranges {
        if lo > len {
            break;
        }
        let s = lo - 1;
        let e = hi_opt.map_or(len, |h| h.min(len));
        if s >= e {
            continue;
        }
        if !first && !odel.is_empty() {
            dst.extend_from_slice(odel);
        }
        dst.extend_from_slice(&line[s..e]);
        first = false;
    }
}

/// Span-based UTF-8 character range cutter: counts UTF-8 lead bytes `(b & 0xC0) != 0x80` directly,
/// stops as soon as the final range ends, and copies each contiguous selected span in one slice.
#[inline]
fn push_utf8_char_ranges_vec(line: &[u8], ranges: &[(usize, Option<usize>)], odel: &[u8], dst: &mut Vec<u8>) {
    if ranges.is_empty() || line.is_empty() {
        return;
    }
    let mut first = true;
    let mut ri = 0usize;
    let mut in_span = false;
    let mut span_start = 0usize;
    let mut char_pos = 0usize;
    for (idx, &b) in line.iter().enumerate() {
        if (b & 0xC0) == 0x80 {
            continue;
        }
        char_pos += 1;
        if in_span {
            if ranges[ri].1.is_some_and(|h| char_pos > h) {
                if !first && !odel.is_empty() {
                    dst.extend_from_slice(odel);
                }
                dst.extend_from_slice(&line[span_start..idx]);
                first = false;
                in_span = false;
                ri += 1;
                if ri >= ranges.len() {
                    return;
                }
            } else {
                continue;
            }
        }
        while ri < ranges.len() && ranges[ri].1.is_some_and(|h| char_pos > h) {
            ri += 1;
        }
        if ri >= ranges.len() {
            return;
        }
        if char_pos >= ranges[ri].0 {
            span_start = idx;
            in_span = true;
        }
    }
    if in_span {
        if !first && !odel.is_empty() {
            dst.extend_from_slice(odel);
        }
        dst.extend_from_slice(&line[span_start..]);
    }
}

#[inline]
fn push_field_ranges_vec(
    line: &[u8],
    delim: u8,
    ranges: &[(usize, Option<usize>)],
    max_field: Option<usize>,
    odel: &[u8],
    only_delim: bool,
    zero: bool,
    had_sep: bool,
    sep: u8,
    dst: &mut Vec<u8>,
) {
    let Some(first_d) = memchr::memchr(delim, line) else {
        if !only_delim {
            dst.extend_from_slice(line);
            dst.push(sep);
        }
        return;
    };
    let mut first = true;
    let mut wrote_any = false;
    let mut fidx = 1usize;
    let mut st = 0usize;
    let mut pos = first_d;
    loop {
        if in_ranges(fidx, ranges) {
            if !first {
                dst.extend_from_slice(odel);
                wrote_any = true;
            }
            if pos > st {
                dst.extend_from_slice(&line[st..pos]);
                wrote_any = true;
            }
            first = false;
        }
        if max_field.is_some_and(|mf| fidx >= mf) {
            break;
        }
        st = pos + 1;
        fidx += 1;
        match memchr::memchr(delim, &line[st..]) {
            Some(rel) => pos = st + rel,
            None => {
                if in_ranges(fidx, ranges) {
                    if !first {
                        dst.extend_from_slice(odel);
                        wrote_any = true;
                    }
                    if line.len() > st {
                        dst.extend_from_slice(&line[st..]);
                        wrote_any = true;
                    }
                }
                break;
            }
        }
    }
    if zero && !had_sep && !only_delim && !wrote_any && line.last() == Some(&delim) {
        return;
    }
    dst.push(sep);
}

#[inline(always)]
fn push_field_mask64_single_odel(
    line: &[u8],
    delim: u8,
    mask: u64,
    mf: usize,
    od: u8,
    only_delim: bool,
    zero: bool,
    had_sep: bool,
    sep: u8,
    dst: &mut Vec<u8>,
) {
    let mut it = memchr::memchr_iter(delim, line);
    let Some(first_d) = it.next() else {
        if !only_delim {
            dst.extend_from_slice(line);
            dst.push(sep);
        }
        return;
    };
    let mut first = true;
    let mut wrote_any = false;
    let mut fidx = 1usize;
    let mut st = 0usize;
    let mut pos = first_d;
    loop {
        if (mask & (1u64 << (fidx - 1))) != 0 {
            if !first {
                dst.push(od);
                wrote_any = true;
            }
            if pos > st {
                dst.extend_from_slice(&line[st..pos]);
                wrote_any = true;
            }
            first = false;
        }
        if fidx >= mf {
            break;
        }
        st = pos + 1;
        fidx += 1;
        match it.next() {
            Some(next_p) => pos = next_p,
            None => {
                if (mask & (1u64 << (fidx - 1))) != 0 {
                    if !first {
                        dst.push(od);
                        wrote_any = true;
                    }
                    if line.len() > st {
                        dst.extend_from_slice(&line[st..]);
                        wrote_any = true;
                    }
                }
                break;
            }
        }
    }
    if zero && !had_sep && !only_delim && !wrote_any && line.last() == Some(&delim) {
        return;
    }
    dst.push(sep);
}

#[inline(always)]
fn push_field_single_fast(
    line: &[u8],
    delim: u8,
    target: usize,
    only_delim: bool,
    zero: bool,
    had_sep: bool,
    sep: u8,
    dst: &mut Vec<u8>,
) {
    let mut it = memchr::memchr_iter(delim, line);
    let Some(first_d) = it.next() else {
        if !only_delim {
            dst.extend_from_slice(line);
            dst.push(sep);
        }
        return;
    };
    if target == 1 {
        if first_d > 0 {
            dst.extend_from_slice(&line[..first_d]);
        } else if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
            return;
        }
        dst.push(sep);
        return;
    }
    let mut prev_d = first_d;
    let mut fidx = 2usize;
    while fidx < target {
        let Some(p) = it.next() else {
            if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
                return;
            }
            dst.push(sep);
            return;
        };
        prev_d = p;
        fidx += 1;
    }
    let st = prev_d + 1;
    let en = it.next().unwrap_or(line.len());
    if en > st {
        dst.extend_from_slice(&line[st..en]);
    } else if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
        return;
    }
    dst.push(sep);
}

#[inline(always)]
fn push_field_from_fast(
    line: &[u8],
    delim: u8,
    start_field: usize,
    only_delim: bool,
    zero: bool,
    had_sep: bool,
    sep: u8,
    dst: &mut Vec<u8>,
) {
    let mut it = memchr::memchr_iter(delim, line);
    let Some(first_d) = it.next() else {
        if !only_delim {
            dst.extend_from_slice(line);
            dst.push(sep);
        }
        return;
    };
    let mut d = first_d;
    for _ in 2..start_field {
        let Some(p) = it.next() else {
            if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
                return;
            }
            dst.push(sep);
            return;
        };
        d = p;
    }
    let st = d + 1;
    if st < line.len() {
        dst.extend_from_slice(&line[st..]);
    } else if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
        return;
    }
    dst.push(sep);
}

#[inline(always)]
fn push_field_drop_mid_fast(
    line: &[u8],
    delim: u8,
    keep_left_end: usize,
    resume_field: usize,
    only_delim: bool,
    zero: bool,
    had_sep: bool,
    sep: u8,
    dst: &mut Vec<u8>,
) {
    let mut it = memchr::memchr_iter(delim, line);
    let Some(first_d) = it.next() else {
        if !only_delim {
            dst.extend_from_slice(line);
            dst.push(sep);
        }
        return;
    };
    let mut da = first_d;
    for _ in 1..keep_left_end {
        let Some(p) = it.next() else {
            // Line has <= keep_left_end fields: keep entire line.
            dst.extend_from_slice(line);
            dst.push(sep);
            return;
        };
        da = p;
    }
    let skip_delims = (resume_field - 1) - keep_left_end;
    let mut db = None;
    for _ in 0..skip_delims {
        match it.next() {
            Some(p) => db = Some(p),
            None => {
                db = None;
                break;
            }
        }
    }
    if let Some(db_pos) = db {
        if da > 0 {
            dst.extend_from_slice(&line[..da]);
        }
        dst.extend_from_slice(&line[db_pos..]);
        dst.push(sep);
    } else {
        if da > 0 {
            dst.extend_from_slice(&line[..da]);
        } else if zero && !had_sep && !only_delim && line.last() == Some(&delim) {
            return;
        }
        dst.push(sep);
    }
}

fn cut_chunk_into(
    chunk: &[u8],
    mode: char,
    delim: u8,
    ranges: &[(usize, Option<usize>)],
    max_field: Option<usize>,
    odel: &[u8],
    only_delim: bool,
    zero: bool,
    sep: u8,
    c_locale: bool,
    scratch: &mut Vec<u8>,
) {
    scratch.reserve(chunk.len());
    match mode {
        'b' => {
            let mut start = 0usize;
            for nl in memchr::memchr_iter(sep, chunk) {
                push_byte_ranges_vec(&chunk[start..nl], ranges, odel, scratch);
                scratch.push(sep);
                start = nl + 1;
            }
            if start < chunk.len() {
                push_byte_ranges_vec(&chunk[start..], ranges, odel, scratch);
                scratch.push(sep);
            }
        }
        'c' => {
            let chunk_ascii = !c_locale && chunk.is_ascii();
            let chunk_utf8 = !c_locale && !chunk_ascii && std::str::from_utf8(chunk).is_ok();
            let mut start = 0usize;
            for nl in memchr::memchr_iter(sep, chunk) {
                let line = &chunk[start..nl];
                if c_locale || chunk_ascii || line.is_ascii() {
                    push_byte_ranges_vec(line, ranges, odel, scratch);
                } else if chunk_utf8 || std::str::from_utf8(line).is_ok() {
                    push_utf8_char_ranges_vec(line, ranges, odel, scratch);
                } else {
                    push_byte_ranges_vec(line, ranges, odel, scratch);
                }
                scratch.push(sep);
                start = nl + 1;
            }
            if start < chunk.len() {
                let line = &chunk[start..];
                if c_locale || chunk_ascii || line.is_ascii() {
                    push_byte_ranges_vec(line, ranges, odel, scratch);
                } else if chunk_utf8 || std::str::from_utf8(line).is_ok() {
                    push_utf8_char_ranges_vec(line, ranges, odel, scratch);
                } else {
                    push_byte_ranges_vec(line, ranges, odel, scratch);
                }
                scratch.push(sep);
            }
        }
        _ => {
            let mask64 = max_field.filter(|&mf| mf > 0 && mf <= 64).map(|mf| {
                let mut m = 0u64;
                for f in 1..=mf {
                    if in_ranges(f, ranges) {
                        m |= 1u64 << (f - 1);
                    }
                }
                (m, mf)
            });
            let mut start = 0usize;
            if let Some((m, mf)) = mask64 {
                if m.count_ones() == 1 {
                    for nl in memchr::memchr_iter(sep, chunk) {
                        push_field_single_fast(&chunk[start..nl], delim, mf, only_delim, zero, true, sep, scratch);
                        start = nl + 1;
                    }
                    if start < chunk.len() {
                        push_field_single_fast(&chunk[start..], delim, mf, only_delim, zero, false, sep, scratch);
                    }
                    return;
                }
                if odel.len() == 1 {
                    let od = odel[0];
                    for nl in memchr::memchr_iter(sep, chunk) {
                        push_field_mask64_single_odel(&chunk[start..nl], delim, m, mf, od, only_delim, zero, true, sep, scratch);
                        start = nl + 1;
                    }
                    if start < chunk.len() {
                        push_field_mask64_single_odel(&chunk[start..], delim, m, mf, od, only_delim, zero, false, sep, scratch);
                    }
                    return;
                }
            } else if odel.len() == 1 && odel[0] == delim {
                if ranges.len() == 1 && ranges[0].0 >= 2 && ranges[0].1.is_none() {
                    let sf = ranges[0].0;
                    for nl in memchr::memchr_iter(sep, chunk) {
                        push_field_from_fast(&chunk[start..nl], delim, sf, only_delim, zero, true, sep, scratch);
                        start = nl + 1;
                    }
                    if start < chunk.len() {
                        push_field_from_fast(&chunk[start..], delim, sf, only_delim, zero, false, sep, scratch);
                    }
                    return;
                }
                if ranges.len() == 2 && ranges[0].0 == 1 {
                    if let (Some(a), (b, None)) = (ranges[0].1, ranges[1]) {
                        if b > a + 1 {
                            for nl in memchr::memchr_iter(sep, chunk) {
                                push_field_drop_mid_fast(&chunk[start..nl], delim, a, b, only_delim, zero, true, sep, scratch);
                                start = nl + 1;
                            }
                            if start < chunk.len() {
                                push_field_drop_mid_fast(&chunk[start..], delim, a, b, only_delim, zero, false, sep, scratch);
                            }
                            return;
                        }
                    }
                }
            }
            for nl in memchr::memchr_iter(sep, chunk) {
                push_field_ranges_vec(&chunk[start..nl], delim, ranges, max_field, odel, only_delim, zero, true, sep, scratch);
                start = nl + 1;
            }
            if start < chunk.len() {
                push_field_ranges_vec(&chunk[start..], delim, ranges, max_field, odel, only_delim, zero, false, sep, scratch);
            }
        }
    }
}

/// Zero-pipe / zero-thread in-memory `cut` for stdin-only `$(echo/printf ... | cut ...)`.
/// Returns `None` on file operands, `delim == sep`, or option errors (caller falls back).
pub fn cut_in_mem(args: &[String], input: &[u8], c_locale: bool) -> Option<(Vec<u8>, i32)> {
    let mut mode: Option<char> = None;
    let mut spec = String::new();
    let mut delim_set = false;
    let mut delim: u8 = b'\t';
    let mut out_delim: Option<Vec<u8>> = None;
    let mut only_delim = false;
    let mut complement = false;
    let mut zero = false;
    let mut done = false;
    let mut i = 0usize;
    let parse_delim = |v: &str| -> Option<u8> {
        let bs = v.as_bytes();
        if bs.is_empty() { Some(0u8) } else if bs.len() == 1 { Some(bs[0]) } else { None }
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "--complement" { complement = true; }
            else if a == "--only-delimited" { only_delim = true; }
            else if a == "--zero-terminated" { zero = true; }
            else if let Some(v) = a.strip_prefix("--output-delimiter=") {
                out_delim = Some(if v.is_empty() { vec![0u8] } else { v.as_bytes().to_vec() });
            } else if a == "--output-delimiter" {
                i += 1;
                let v = args.get(i)?.as_str();
                out_delim = Some(if v.is_empty() { vec![0u8] } else { v.as_bytes().to_vec() });
            } else if let Some(v) = a.strip_prefix("--delimiter=") {
                delim = parse_delim(v)?; delim_set = true;
            } else if a == "--delimiter" {
                i += 1;
                delim = parse_delim(args.get(i)?)?; delim_set = true;
            } else if let Some(v) = a.strip_prefix("--fields=") {
                if mode.is_some() { return None; }
                mode = Some('f'); spec = v.to_string();
            } else if a == "--fields" {
                if mode.is_some() { return None; }
                i += 1;
                mode = Some('f'); spec = args.get(i)?.clone();
            } else if let Some(v) = a.strip_prefix("--bytes=") {
                if mode.is_some() { return None; }
                mode = Some('b'); spec = v.to_string();
            } else if a == "--bytes" {
                if mode.is_some() { return None; }
                i += 1;
                mode = Some('b'); spec = args.get(i)?.clone();
            } else if let Some(v) = a.strip_prefix("--characters=") {
                if mode.is_some() { return None; }
                mode = Some('c'); spec = v.to_string();
            } else if a == "--characters" {
                if mode.is_some() { return None; }
                i += 1;
                mode = Some('c'); spec = args.get(i)?.clone();
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1usize;
                while k < bs.len() {
                    match bs[k] {
                        b'f' | b'b' | b'c' => {
                            if mode.is_some() { return None; }
                            let val = if k + 1 < bs.len() {
                                a[k + 1..].to_string()
                            } else {
                                i += 1;
                                args.get(i)?.clone()
                            };
                            mode = Some(bs[k] as char);
                            spec = val;
                            break;
                        }
                        b'd' => {
                            let val = if k + 1 < bs.len() {
                                &a[k + 1..]
                            } else {
                                i += 1;
                                args.get(i)?.as_str()
                            };
                            delim = parse_delim(val)?;
                            delim_set = true;
                            break;
                        }
                        b's' => only_delim = true,
                        b'z' => zero = true,
                        b'n' => {}
                        _ => return None,
                    }
                    k += 1;
                }
            } else {
                return None;
            }
        } else if is_dev_stdin(a) {
            // explicit stdin
        } else {
            return None;
        }
        i += 1;
    }
    let mode = mode?;
    if mode != 'f' && (delim_set || only_delim) {
        return None;
    }
    let sep = if zero { 0u8 } else { b'\n' };
    if mode == 'f' && delim == sep {
        return None;
    }
    let ranges = normalize_ranges(parse_ranges(&spec).ok()?, complement);
    let default_f_odel = [delim];
    let odel: &[u8] = match out_delim.as_deref() {
        Some(v) => v,
        None if mode == 'f' => &default_f_odel,
        None => &[],
    };
    let max_field = ranges.last().and_then(|r| r.1);
    let mut out = Vec::with_capacity(input.len());
    cut_chunk_into(input, mode, delim, &ranges, max_field, odel, only_delim, zero, sep, c_locale, &mut out);
    Some((out, 0))
}

#[inline(never)]
pub fn cut_with_locale(args: &[String], io: &Io, cwd: &Path, c_locale: bool) -> i32 {
    let mut mode: Option<char> = None;
    let mut spec = String::new();
    let mut delim_set = false;
    let mut delim: u8 = b'\t';
    let mut out_delim: Option<Vec<u8>> = None;
    let mut only_delim = false;
    let mut complement = false;
    let mut zero = false;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;

    let set_mode = |mode: &mut Option<char>, spec: &mut String, m: char, val: String| -> Result<(), &'static str> {
        if mode.is_some() {
            return Err("only one list may be specified");
        }
        *mode = Some(m);
        *spec = val;
        Ok(())
    };
    let parse_delim = |v: &str| -> Result<u8, &'static str> {
        let bs = crate::shell::decode_raw_bytes(v);
        if bs.is_empty() {
            Ok(0u8)
        } else if bs.len() == 1 {
            Ok(bs[0])
        } else {
            Err("the delimiter must be a single character")
        }
    };
    let parse_out_delim = |v: &str| -> Vec<u8> {
        if v.is_empty() { vec![0u8] } else { crate::shell::decode_raw_bytes(v).into_owned() }
    };

    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "--complement" {
                complement = true;
            } else if a == "--only-delimited" {
                only_delim = true;
            } else if a == "--zero-terminated" {
                zero = true;
            } else if let Some(v) = a.strip_prefix("--output-delimiter=") {
                out_delim = Some(parse_out_delim(v));
            } else if a == "--output-delimiter" {
                if i + 1 >= args.len() {
                    io.err("cut: option '--output-delimiter' requires an argument\n");
                    return 1;
                }
                i += 1;
                out_delim = Some(parse_out_delim(&args[i]));
            } else if let Some(v) = a.strip_prefix("--delimiter=") {
                match parse_delim(v) {
                    Ok(b) => { delim = b; delim_set = true; }
                    Err(e) => { crate::applets::err_msg(io, "cut", &(e)); return 1; }
                }
            } else if a == "--delimiter" {
                if i + 1 >= args.len() {
                    io.err("cut: option '--delimiter' requires an argument\n");
                    return 1;
                }
                i += 1;
                match parse_delim(&args[i]) {
                    Ok(b) => { delim = b; delim_set = true; }
                    Err(e) => { crate::applets::err_msg(io, "cut", &(e)); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--fields=") {
                if let Err(e) = set_mode(&mut mode, &mut spec, 'f', v.to_string()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if a == "--fields" {
                if i + 1 >= args.len() { io.err("cut: option '--fields' requires an argument\n"); return 1; }
                i += 1;
                if let Err(e) = set_mode(&mut mode, &mut spec, 'f', args[i].clone()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if let Some(v) = a.strip_prefix("--bytes=") {
                if let Err(e) = set_mode(&mut mode, &mut spec, 'b', v.to_string()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if a == "--bytes" {
                if i + 1 >= args.len() { io.err("cut: option '--bytes' requires an argument\n"); return 1; }
                i += 1;
                if let Err(e) = set_mode(&mut mode, &mut spec, 'b', args[i].clone()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if let Some(v) = a.strip_prefix("--characters=") {
                if let Err(e) = set_mode(&mut mode, &mut spec, 'c', v.to_string()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if a == "--characters" {
                if i + 1 >= args.len() { io.err("cut: option '--characters' requires an argument\n"); return 1; }
                i += 1;
                if let Err(e) = set_mode(&mut mode, &mut spec, 'c', args[i].clone()) { crate::applets::err_msg(io, "cut", &(e)); return 1; }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'b' | b'c' | b'f' => {
                            let m = bs[k] as char;
                            let val = if k + 1 < bs.len() {
                                a[k + 1..].to_string()
                            } else if i + 1 < args.len() {
                                i += 1;
                                args[i].clone()
                            } else {
                                io.errf(format_args!("cut: option requires an argument -- '{}'\n", m));
                                return 1;
                            };
                            if let Err(e) = set_mode(&mut mode, &mut spec, m, val) {
                                crate::applets::err_msg(io, "cut", &(e));
                                return 1;
                            }
                            break;
                        }
                        b'd' => {
                            let val = if k + 1 < bs.len() {
                                a[k + 1..].to_string()
                            } else if i + 1 < args.len() {
                                i += 1;
                                args[i].clone()
                            } else {
                                io.err("cut: option requires an argument -- 'd'\n");
                                return 1;
                            };
                            match parse_delim(&val) {
                                Ok(b) => { delim = b; delim_set = true; }
                                Err(e) => { crate::applets::err_msg(io, "cut", &(e)); return 1; }
                            }
                            break;
                        }
                        b's' => only_delim = true,
                        b'z' => zero = true,
                        b'n' => {}
                        c => { crate::applets::err_invalid_opt(io, "cut", c as char); return 1; }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "cut", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let mode = match mode { Some(m) => m, None => { io.err("cut: you must specify a list of bytes, characters, or fields\n"); return 1; } };
    if mode != 'f' {
        if delim_set {
            io.err("cut: an input delimiter may be specified only when operating on fields\n");
            return 1;
        }
        if only_delim {
            io.err("cut: suppressing non-delimited lines makes sense only when operating on fields\n");
            return 1;
        }
    }
    let ranges = match parse_ranges(&spec) {
        Ok(r) => normalize_ranges(r, complement),
        Err(e) => { crate::applets::err_val(io, "cut", "invalid range", &(e)); return 1; }
    };
    if files.is_empty() { files.push("-".into()); }
    let sep = if zero { 0u8 } else { b'\n' };
    let default_f_odel = [delim];
    let odel: &[u8] = match out_delim.as_deref() {
        Some(v) => v,
        None if mode == 'f' => &default_f_odel,
        None => &[],
    };
    let Some(mut out_f) = io.fds[1].as_deref() else { return 1 };
    let mut st = 0;

    for f in &files {
        let in_file = match open_in_file(f, io, cwd, "cut") { Ok(x) => x, Err(()) => { st = 1; continue; } };
        if mode == 'f' && delim == sep {
            let mut raw = Vec::new();
            let mut fref = in_file.as_file();
            if let Err(e) = fref.read_to_end(&mut raw) {
                crate::applets::err_io(io, "cut", f, &e);
                st = 1;
                continue;
            }
            if raw.is_empty() {
                continue;
            }
            let mut ob = Vec::with_capacity(raw.len() + 1);
            let ended_with_delim = raw.last() == Some(&delim);
            let data = if ended_with_delim { &raw[..raw.len() - 1] } else { &raw[..] };
            let has_inner_delim = memchr::memchr(delim, data).is_some();
            if !has_inner_delim {
                if !ended_with_delim {
                    if !only_delim {
                        ob.extend_from_slice(&raw);
                        ob.push(sep);
                    }
                } else if in_ranges(1, &ranges) {
                    ob.extend_from_slice(data);
                    ob.push(sep);
                } else if !only_delim {
                    ob.push(sep);
                }
            } else {
                let mut first = true;
                for (idx, field) in data.split(|&b| b == delim).enumerate() {
                    if in_ranges(idx + 1, &ranges) {
                        if !first { ob.extend_from_slice(odel); }
                        ob.extend_from_slice(field);
                        first = false;
                    }
                }
                ob.push(sep);
            }
            if !ob.is_empty() {
                if let Err(e) = out_f.write_all(&ob) { return finish_w(Err(e), st); }
            }
            continue;
        }
        // 256 KiB chunked streaming path for `-b`, `-c` (ASCII & UTF-8 span slicing), and `-f`.
        let max_field = ranges.last().and_then(|r| r.1);
        let mut raw_rd = in_file.as_file();
        let mut chunk_buf = vec![0u8; 256 * 1024];
        let mut scratch = Vec::with_capacity(256 * 1024);
        let mut valid = 0usize;
        let mut eof = false;
        while !eof || valid > 0 {
            while !eof && valid < chunk_buf.len() {
                match raw_rd.read(&mut chunk_buf[valid..]) {
                    Ok(0) => eof = true,
                    Ok(n) => valid += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        crate::applets::err_io(io, "cut", f, &e);
                        st = 1;
                        eof = true;
                        valid = 0;
                        break;
                    }
                }
            }
            if valid == 0 {
                break;
            }
            let cut_at = if eof {
                valid
            } else if let Some(nl) = memchr::memrchr(sep, &chunk_buf[..valid]) {
                nl + 1
            } else {
                chunk_buf.resize(chunk_buf.len() * 2, 0);
                continue;
            };
            let chunk = &chunk_buf[..cut_at];
            scratch.clear();
            cut_chunk_into(chunk, mode, delim, &ranges, max_field, odel, only_delim, zero, sep, c_locale, &mut scratch);
            if !scratch.is_empty() {
                if let Err(e) = out_f.write_all(&scratch) {
                    return finish_w(Err(e), st);
                }
            }
            if cut_at < valid {
                chunk_buf.copy_within(cut_at..valid, 0);
            }
            valid -= cut_at;
        }
    }
    st
}

// ========================================================================= tr

struct TrSetInfo {
    bytes: Vec<u8>,
    has_any_class: bool,
    ends_with_class: bool,
    /// `(start_offset, is_upper)` for every `[:upper:]` / `[:lower:]` class in this set.
    case_classes: Vec<(usize, bool)>,
}

fn expand_tr_set(s: &str, target_len: Option<usize>, is_set2: bool, translating: bool, io: &Io) -> Result<TrSetInfo, String> {
    let decoded = crate::shell::decode_raw_bytes(s);
    let b: &[u8] = decoded.as_ref();
    let mut out: Vec<u8> = Vec::new();
    let mut has_any_class = false;
    let mut ends_with_class = false;
    let mut case_classes: Vec<(usize, bool)> = Vec::new();
    let mut i = 0;
    let parse_atom = |b: &[u8], i: &mut usize| -> u8 {
        if b[*i] == b'\\' && *i + 1 < b.len() {
            *i += 1;
            let c = b[*i];
            match c {
                b'a' => { *i += 1; 0x07 }
                b'b' => { *i += 1; 0x08 }
                b'f' => { *i += 1; 0x0c }
                b'n' => { *i += 1; b'\n' }
                b'r' => { *i += 1; b'\r' }
                b't' => { *i += 1; b'\t' }
                b'v' => { *i += 1; 0x0b }
                b'\\' => { *i += 1; b'\\' }
                b'0'..=b'7' => {
                    // GNU tr: if 3-digit octal exceeds 0377 (first digit >= '4'), consume only 2 octal digits and warn.
                    let d0 = b[*i];
                    let mut v = (d0 - b'0') as u32;
                    *i += 1;
                    if v >= 4 && *i + 1 < b.len() && (b'0'..=b'7').contains(&b[*i]) && (b'0'..=b'7').contains(&b[*i + 1]) {
                        let d1 = b[*i];
                        let d2 = b[*i + 1];
                        io.errf(format_args!(
                            "tr: warning: the ambiguous octal escape \\{}{}{} is being\n\tinterpreted as the 2-byte sequence \\0{}{}, {}\n",
                            d0 as char, d1 as char, d2 as char, d0 as char, d1 as char, d2 as char
                        ));
                    }
                    let max_extra = if v >= 4 { 1 } else { 2 };
                    for _ in 0..max_extra {
                        if *i < b.len() && (b'0'..=b'7').contains(&b[*i]) {
                            v = v * 8 + (b[*i] - b'0') as u32;
                            *i += 1;
                        } else {
                            break;
                        }
                    }
                    v as u8
                }
                other => { *i += 1; other }
            }
        } else {
            let c = b[*i];
            *i += 1;
            c
        }
    };
    let mut star_pos: Option<(usize, u8)> = None;
    while i < b.len() {
        // [:class:]
        if b[i] == b'[' && i + 2 < b.len() && b[i + 1] == b':' {
            if let Some(rel) = memchr::memmem::find(&b[i + 2..], b":]") {
                let cls = std::str::from_utf8(&b[i + 2..i + 2 + rel]).unwrap_or("");
                if is_set2 && translating && !matches!(cls, "upper" | "lower") {
                    return Err("when translating, the only character classes that may appear in string2 are 'upper' and 'lower'".into());
                }
                let start_off = out.len();
                match cls {
                    "alnum" => { out.extend(b'0'..=b'9'); out.extend(b'A'..=b'Z'); out.extend(b'a'..=b'z'); }
                    "alpha" => { out.extend(b'A'..=b'Z'); out.extend(b'a'..=b'z'); }
                    "blank" => { out.push(b'\t'); out.push(b' '); }
                    "cntrl" => { out.extend(0u8..=31); out.push(127); }
                    "digit" => out.extend(b'0'..=b'9'),
                    "graph" => out.extend(33u8..=126),
                    "lower" => { case_classes.push((start_off, false)); out.extend(b'a'..=b'z'); }
                    "print" => out.extend(32u8..=126),
                    "punct" => {
                        for c in 33u8..=126 {
                            if !c.is_ascii_alphanumeric() { out.push(c); }
                        }
                    }
                    "space" => out.extend([b'\t', b'\n', 0x0b, 0x0c, b'\r', b' ']),
                    "upper" => { case_classes.push((start_off, true)); out.extend(b'A'..=b'Z'); }
                    "xdigit" => { out.extend(b'0'..=b'9'); out.extend(b'A'..=b'F'); out.extend(b'a'..=b'f'); }
                    _ => return Err(format!("invalid character class '{}'", cls)),
                }
                has_any_class = true;
                ends_with_class = true;
                i += 2 + rel + 2;
                continue;
            }
        }
        // [=c=] equivalence class
        if b[i] == b'[' && i + 2 < b.len() && b[i + 1] == b'=' {
            if let Some(rel) = memchr::memmem::find(&b[i + 2..], b"=]") {
                let inner_b = &b[i + 2..i + 2 + rel];
                if inner_b.is_empty() {
                    return Err("missing equivalence class character '[==]'".into());
                }
                let mut j = i + 2;
                let ch = parse_atom(b, &mut j);
                if j != i + 2 + rel {
                    return Err(format!("{}: equivalence class operand must be a single character", String::from_utf8_lossy(inner_b)));
                }
                if is_set2 && translating {
                    return Err("[=c=] expressions may not appear in string2 when translating".into());
                }
                out.push(ch);
                ends_with_class = false;
                i = j + 2;
                continue;
            }
        }
        // [c*n] or [c*]
        if b[i] == b'[' && i + 3 < b.len() {
            let mut j = i + 1;
            let ch = parse_atom(b, &mut j);
            if j < b.len() && b[j] == b'*' {
                if let Some(rel) = b[j + 1..].iter().position(|&x| x == b']') {
                    let raw_num = std::str::from_utf8(&b[j + 1..j + 1 + rel]).unwrap_or("");
                    let num_s = raw_num.trim_start_matches(|c: char| c.is_ascii_whitespace());
                    if num_s.is_empty() || num_s.bytes().all(|c| c == b'0') {
                        if !is_set2 {
                            return Err("the [c*] repeat construct may not appear in string1".into());
                        }
                        if !translating {
                            return Err("the [c*] construct may appear in string2 only when translating".into());
                        }
                        if star_pos.is_some() {
                            return Err("only one [c*] repeat construct may appear in string2".into());
                        }
                        star_pos = Some((out.len(), ch));
                    } else {
                        let parsed = if num_s.starts_with('0') {
                            usize::from_str_radix(num_s, 8)
                        } else {
                            num_s.parse::<usize>()
                        };
                        match parsed {
                            Ok(n) => {
                                for _ in 0..n { out.push(ch); }
                            }
                            Err(_) => return Err(format!("invalid repeat count '{}' in [c*n] construct", raw_num)),
                        }
                    }
                    ends_with_class = false;
                    i = j + 1 + rel + 1;
                    continue;
                }
            }
        }
        ends_with_class = false;
        let c1 = parse_atom(b, &mut i);
        if i + 1 < b.len() && b[i] == b'-' {
            i += 1;
            let c2 = parse_atom(b, &mut i);
            if c1 > c2 {
                return Err(format!("range-endpoints of '{}-{}' are in reverse collating sequence order", c1 as char, c2 as char));
            }
            for c in c1..=c2 { out.push(c); }
        } else {
            out.push(c1);
        }
    }
    if let (Some((pos, ch)), Some(tlen)) = (star_pos, target_len) {
        if tlen > out.len() {
            let pad = tlen - out.len();
            for (off, _) in &mut case_classes {
                if *off >= pos {
                    *off += pad;
                }
            }
            out.splice(pos..pos, std::iter::repeat(ch).take(pad));
        }
    }
    Ok(TrSetInfo { bytes: out, has_any_class, ends_with_class, case_classes })
}

struct TrPlan {
    delete: bool,
    squeeze: bool,
    translating: bool,
    del_tbl: [bool; 256],
    sq_tbl: [bool; 256],
    map: [u8; 256],
    single_del: Option<u8>,
    single_sq: Option<u8>,
}

fn tr_compile(args: &[String], io: &Io) -> Result<TrPlan, i32> {
    let (mut delete, mut squeeze, mut complement, mut truncate) = (false, false, false, false);
    let mut sets = Vec::new();
    let mut done = false;
    const TR_LONG: &[&str] = &["--delete", "--squeeze-repeats", "--complement", "--truncate-set1"];
    for a in args {
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a.len() > 1 {
            if a.starts_with("--") {
                match match_long_opt(a, TR_LONG) {
                    Some(("--delete", None)) => delete = true,
                    Some(("--squeeze-repeats", None)) => squeeze = true,
                    Some(("--complement", None)) => complement = true,
                    Some(("--truncate-set1", None)) => truncate = true,
                    _ => { crate::applets::err_unrec_opt(io, "tr", a); return Err(1); }
                }
            } else {
                for c in a[1..].chars() {
                    match c {
                        'd' => delete = true,
                        's' => squeeze = true,
                        'c' | 'C' => complement = true,
                        't' => truncate = true,
                        _ => { crate::applets::err_invalid_opt(io, "tr", c); return Err(1); }
                    }
                }
            }
        } else {
            sets.push(a.clone());
        }
    }
    if sets.is_empty() {
        io.err("tr: missing operand\n");
        return Err(1);
    }
    let max_ops = if delete && !squeeze { 1 } else { 2 };
    if sets.len() > max_ops {
        crate::applets::err_extra(io, "tr", &(sets[max_ops]));
        return Err(1);
    }
    if ((delete && squeeze) || (!delete && !squeeze)) && sets.len() < 2 {
        crate::applets::err_val(io, "tr", "missing operand after", &(sets[0]));
        return Err(1);
    }
    let translating = !delete && sets.len() >= 2;
    let s1_info = match expand_tr_set(&sets[0], None, false, translating, io) {
        Ok(v) => v,
        Err(e) => { crate::applets::err_msg(io, "tr", &(e)); return Err(1); }
    };
    let s1: Vec<u8> = if complement {
        let mut present = [false; 256];
        for &b in &s1_info.bytes { present[b as usize] = true; }
        (0u8..=255).filter(|&b| !present[b as usize]).collect()
    } else {
        s1_info.bytes
    };
    let s2_info = match sets.get(1) {
        Some(x) => match expand_tr_set(x, Some(s1.len()), true, translating, io) {
            Ok(v) => v,
            Err(e) => { crate::applets::err_msg(io, "tr", &(e)); return Err(1); }
        },
        None => TrSetInfo { bytes: Vec::new(), has_any_class: false, ends_with_class: false, case_classes: Vec::new() },
    };
    let s2 = s2_info.bytes;

    if translating {
        if !s1.is_empty() && s2.is_empty() && !truncate {
            io.err("tr: when not truncating set1, string2 must be non-empty\n");
            return Err(1);
        }
        if !truncate && s1.len() > s2.len() && s2_info.ends_with_class {
            io.err("tr: when translating with string1 longer than string2,\nthe latter string must not end with a character class\n");
            return Err(1);
        }
        if complement && s1_info.has_any_class {
            let maps_to_one = s2_info.case_classes.is_empty()
                && (s2.is_empty() || s2.iter().all(|&b| b == s2[0]));
            if !maps_to_one {
                io.err("tr: when translating with complemented character classes,\nstring2 must map all characters in the domain to one\n");
                return Err(1);
            }
        }
        if !complement {
            for &(off2, _) in &s2_info.case_classes {
                if !s1_info.case_classes.iter().any(|&(off1, _)| off1 == off2) {
                    io.err("tr: misaligned [:upper:] and/or [:lower:] construct\n");
                    return Err(1);
                }
            }
        }
    }

    let mut del_tbl = [false; 256];
    let mut sq_tbl = [false; 256];
    let mut map = [0u8; 256];
    for b in 0..256 { map[b] = b as u8; }

    if delete {
        for &b in &s1 { del_tbl[b as usize] = true; }
        if squeeze {
            for &b in &s2 { sq_tbl[b as usize] = true; }
        }
    } else if translating {
        let len = if truncate { s1.len().min(s2.len()) } else { s1.len() };
        if let Some(&last2) = s2.last() {
            for k in 0..len {
                let to = s2.get(k).copied().unwrap_or(last2);
                map[s1[k] as usize] = to;
            }
        }
        if squeeze {
            for &b in &s2 { sq_tbl[b as usize] = true; }
        }
    } else if squeeze {
        for &b in &s1 { sq_tbl[b as usize] = true; }
    }

    let single_del: Option<u8> = if delete && !squeeze {
        let mut found: Option<u8> = None;
        let mut count = 0usize;
        for (idx, &d) in del_tbl.iter().enumerate() {
            if d { found = Some(idx as u8); count += 1; }
        }
        if count == 1 { found } else { None }
    } else {
        None
    };
    let single_sq: Option<u8> = if !delete && squeeze {
        let mut found: Option<u8> = None;
        let mut count = 0usize;
        for (idx, &sq) in sq_tbl.iter().enumerate() {
            if sq { found = Some(idx as u8); count += 1; }
        }
        if count == 1 { found } else { None }
    } else {
        None
    };
    Ok(TrPlan { delete, squeeze, translating, del_tbl, sq_tbl, map, single_del, single_sq })
}

/// In-memory `tr` execution used to fuse `$(echo/printf ... | tr ...)` and `echo/printf ... | tr ...`
/// without creating OS pipes, spawning threads, or allocating 128 KiB streaming buffers.
pub fn tr_in_mem(args: &[String], input: &[u8], io: &Io) -> Result<Vec<u8>, i32> {
    let plan = tr_compile(args, io)?;
    let mut out = Vec::with_capacity(input.len());
    if !plan.delete && !plan.squeeze {
        for &b in input {
            out.push(plan.map[b as usize]);
        }
    } else if let Some(db) = plan.single_del {
        let mut pos = 0usize;
        while let Some(rel) = memchr::memchr(db, &input[pos..]) {
            if rel > 0 {
                out.extend_from_slice(&input[pos..pos + rel]);
            }
            pos += rel + 1;
        }
        if pos < input.len() {
            out.extend_from_slice(&input[pos..]);
        }
    } else if plan.delete && !plan.squeeze {
        for &b in input {
            if !plan.del_tbl[b as usize] {
                out.push(b);
            }
        }
    } else {
        let mut prev: u16 = 256;
        for &b in input {
            if plan.delete && plan.del_tbl[b as usize] {
                continue;
            }
            let c = if plan.delete { b } else { plan.map[b as usize] };
            if plan.squeeze && plan.sq_tbl[c as usize] && prev == c as u16 {
                continue;
            }
            prev = c as u16;
            out.push(c);
        }
    }
    Ok(out)
}

#[inline(never)]
pub fn tr(args: &[String], io: &Io) -> i32 {
    let plan = match tr_compile(args, io) {
        Ok(p) => p,
        Err(st) => return st,
    };
    let TrPlan { delete, squeeze, translating, del_tbl, sq_tbl, map, single_del, single_sq } = plan;

    let mut inp = match io.fds[0].as_deref() { Some(f) => f, None => return 1 };
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut rbuf = vec![0u8; 128 * 1024];
    let mut wbuf = if !delete && !squeeze { Vec::new() } else { vec![0u8; 128 * 1024 + 1] };
    let sq_finder = single_sq.map(|sb| {
        let pair = [sb, sb];
        memchr::memmem::Finder::new(&pair).into_owned()
    });
    let mut prev: u16 = 256;

    loop {
        let n = match inp.read(&mut rbuf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => { crate::applets::err_msg(io, "tr", &(io_err(&e))); return 1; }
        };
        if !delete && !squeeze {
            for b in &mut rbuf[..n] {
                *b = map[*b as usize];
            }
            if let Err(e) = out.write_all(&rbuf[..n]) {
                return finish_w(Err(e), 0);
            }
        } else if let Some(db) = single_del {
            let src = &rbuf[..n];
            let mut pos = 0usize;
            let mut wlen = 0usize;
            while let Some(rel) = memchr::memchr(db, &src[pos..]) {
                if rel > 0 {
                    wbuf[wlen..wlen + rel].copy_from_slice(&src[pos..pos + rel]);
                    wlen += rel;
                }
                pos += rel + 1;
            }
            if pos < n {
                let tail = n - pos;
                wbuf[wlen..wlen + tail].copy_from_slice(&src[pos..n]);
                wlen += tail;
            }
            if let Err(e) = out.write_all(&wbuf[..wlen]) {
                return finish_w(Err(e), 0);
            }
        } else if delete && !squeeze {
            // Branchless compaction avoids branch mispredictions on dense/random deleted chars (e.g. `tr -d '0-9'`).
            let mut wlen = 0usize;
            let dst = &mut wbuf[..n];
            for &b in &rbuf[..n] {
                dst[wlen] = b;
                wlen += usize::from(!del_tbl[b as usize]);
            }
            if let Err(e) = out.write_all(&wbuf[..wlen]) {
                return finish_w(Err(e), 0);
            }
        } else if let Some(sb) = single_sq {
            if translating {
                for b in &mut rbuf[..n] {
                    *b = map[*b as usize];
                }
            }
            let src = &rbuf[..n];
            let finder = sq_finder.as_ref().unwrap();
            let mut pos = 0usize;
            if prev == sb as u16 {
                while pos < n && src[pos] == sb {
                    pos += 1;
                }
            }
            if pos == n {
                continue;
            }
            if let Some(rel) = finder.find(&src[pos..]) {
                let mut wlen = 0usize;
                let mut cur = pos;
                let mut hit = pos + rel;
                loop {
                    let take = hit + 1 - cur;
                    wbuf[wlen..wlen + take].copy_from_slice(&src[cur..hit + 1]);
                    wlen += take;
                    cur = hit + 2;
                    while cur < n && src[cur] == sb {
                        cur += 1;
                    }
                    if cur >= n {
                        break;
                    }
                    match finder.find(&src[cur..]) {
                        Some(r) => hit = cur + r,
                        None => {
                            let tail = n - cur;
                            wbuf[wlen..wlen + tail].copy_from_slice(&src[cur..n]);
                            wlen += tail;
                            break;
                        }
                    }
                }
                prev = if src[n - 1] == sb { sb as u16 } else { 256 };
                if let Err(e) = out.write_all(&wbuf[..wlen]) {
                    return finish_w(Err(e), 0);
                }
            } else {
                prev = if src[n - 1] == sb { sb as u16 } else { 256 };
                if let Err(e) = out.write_all(&src[pos..]) {
                    return finish_w(Err(e), 0);
                }
            }
        } else if !delete && !translating && squeeze {
            let mut wlen = 0usize;
            for &b in &rbuf[..n] {
                if sq_tbl[b as usize] && prev == b as u16 {
                    continue;
                }
                prev = b as u16;
                wbuf[wlen] = b;
                wlen += 1;
            }
            if let Err(e) = out.write_all(&wbuf[..wlen]) {
                return finish_w(Err(e), 0);
            }
        } else {
            let mut wlen = 0usize;
            for &b in &rbuf[..n] {
                if delete && del_tbl[b as usize] {
                    continue;
                }
                let c = if delete { b } else { map[b as usize] };
                if squeeze && sq_tbl[c as usize] && prev == c as u16 {
                    continue;
                }
                prev = c as u16;
                wbuf[wlen] = c;
                wlen += 1;
            }
            if let Err(e) = out.write_all(&wbuf[..wlen]) {
                return finish_w(Err(e), 0);
            }
        }
    }
    finish_w(out.flush(), 0)
}

// ========================================================================= tee

#[inline(never)]
pub fn tee(args: &[String], io: &Io, cwd: &Path) -> i32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TeeErr { Default, Warn, WarnNopipe, Exit, ExitNopipe }
    let mut append = false;
    let mut mode = TeeErr::Default;
    let mut files = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "-a" || a == "--append" { append = true; }
            else if a == "-i" || a == "--ignore-interrupts" {}
            else if a == "-p" || a == "--output-error" || a == "--output-error=warn-nopipe" { mode = TeeErr::WarnNopipe; }
            else if a == "--output-error=warn" { mode = TeeErr::Warn; }
            else if a == "--output-error=exit" { mode = TeeErr::Exit; }
            else if a == "--output-error=exit-nopipe" { mode = TeeErr::ExitNopipe; }
            else if let Some(v) = a.strip_prefix("--output-error=") {
                crate::applets::err_arg_for(io, "tee", &(v), "--output-error");
                return 1;
            } else if !a.starts_with("--") {
                for c in a[1..].chars() {
                    match c {
                        'a' => append = true,
                        'i' => {}
                        'p' => mode = TeeErr::WarnNopipe,
                        _ => { crate::applets::err_invalid_opt(io, "tee", c); return 1; }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "tee", a);
                return 1;
            }
        } else {
            files.push(a.clone());
        }
    }
    let exit_on_err = matches!(mode, TeeErr::Exit | TeeErr::ExitNopipe);
    let ignore_pipe = matches!(mode, TeeErr::WarnNopipe | TeeErr::ExitNopipe);
    let mut st = 0;
    let mut outs: Vec<(String, File, bool)> = Vec::new();
    for f in &files {
        if let Some(fd) = dev_out_fd(f) {
            match io.fds[fd].as_deref().and_then(|fh| fh.try_clone().ok()) {
                Some(fh) => outs.push((f.clone(), fh, true)),
                None => {
                    crate::applets::err_path_msg(io, "tee", f, "Bad file descriptor");
                    if exit_on_err { return 1; }
                    st = 1;
                }
            }
            continue;
        }
        let p = path::resolve(cwd, f);
        let res = crate::umask::open_create(&p, OpenOptions::new().create(true).write(true).append(append).truncate(!append));
        match res {
            Ok(fh) => outs.push((f.clone(), fh, true)),
            Err(e) => {
                crate::applets::err_io(io, "tee", f, &e);
                if exit_on_err { return 1; }
                st = 1;
            }
        }
    }
    let mut inp = match io.fds[0].as_deref() { Some(f) => f, None => return 1 };
    let mut stdout_f = io.fds[1].as_deref();
    let mut stdout_alive = stdout_f.is_some();
    let mut alive_count = (stdout_alive as usize) + outs.len();
    let mut buf = [0u8; 8192];
    let handle_err = |name: &str, e: &std::io::Error, alive: &mut bool, alive_count: &mut usize, st: &mut i32| -> Option<i32> {
        let pipe = is_broken(e);
        if pipe && mode == TeeErr::Default {
            return Some(SIGPIPE);
        }
        *alive = false;
        *alive_count -= 1;
        if pipe && ignore_pipe {
            return None;
        }
        crate::applets::err_io(io, "tee", name, e);
        *st = 1;
        if exit_on_err { Some(1) } else { None }
    };
    while alive_count > 0 {
        let n = match inp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => { crate::applets::err_io(io, "tee", "stdin", &e); st = 1; break; }
        };
        let chunk = &buf[..n];
        if stdout_alive {
            if let Some(ref mut sf) = stdout_f {
                if let Err(e) = sf.write_all(chunk) {
                    if let Some(rc) = handle_err("standard output", &e, &mut stdout_alive, &mut alive_count, &mut st) {
                        return rc;
                    }
                }
            }
        }
        for (name, fh, alive) in &mut outs {
            if !*alive { continue; }
            if let Err(e) = fh.write_all(chunk) {
                if let Some(rc) = handle_err(name, &e, alive, &mut alive_count, &mut st) {
                    return rc;
                }
            }
        }
    }
    st
}

// ========================================================================= tac

fn rfind_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() == 1 {
        return memchr::memrchr(needle[0], hay);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let last = *needle.last()?;
    let mut end = hay.len();
    while end >= needle.len() {
        let p = memchr::memrchr(last, &hay[needle.len() - 1..end])? + (needle.len() - 1);
        let start = p + 1 - needle.len();
        if &hay[start..p + 1] == needle {
            return Some(start);
        }
        end = p;
    }
    None
}

#[inline(never)]
pub fn tac(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut sep = b"\n".to_vec();
    let mut before = false;
    let mut regex_mode = false;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "-b" || a == "--before" { before = true; }
            else if a == "-r" || a == "--regex" { regex_mode = true; }
            else if a == "-s" || a == "--separator" {
                i += 1;
                match args.get(i) {
                    Some(v) => sep = v.as_bytes().to_vec(),
                    None => { io.err("tac: option requires an argument -- 's'\n"); return 1; }
                }
            }
            else if let Some(v) = a.strip_prefix("--separator=") { sep = v.as_bytes().to_vec(); }
            else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'b' => before = true,
                        b'r' => regex_mode = true,
                        b's' => {
                            if k + 1 < bs.len() {
                                sep = a[k + 1..].as_bytes().to_vec();
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(v) => sep = v.as_bytes().to_vec(),
                                    None => { io.err("tac: option requires an argument -- 's'\n"); return 1; }
                                }
                            }
                            break;
                        }
                        _ => { crate::applets::err_invalid_opt_str(io, "tac", a); return 1; }
                    }
                    k += 1;
                }
            }
            else { crate::applets::err_invalid_opt_str(io, "tac", a); return 1; }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let re_sep = if regex_mode {
        let pat = String::from_utf8_lossy(&sep);
        match regex::bytes::Regex::new(&format!("\\A(?:{})", pat)) {
            Ok(r) => Some(r),
            Err(e) => {
                io.errf(format_args!("tac: invalid regular expression: {}\n", e));
                return 1;
            }
        }
    } else {
        if sep.is_empty() { sep.push(0); }
        None
    };
    if files.is_empty() { files.push("-".into()); }
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut st = 0;
    let slen = sep.len();
    for f in &files {
        let in_file = match open_in_file(f, io, cwd, "tac") { Ok(x) => x, Err(()) => { st = 1; continue; } };
        if let Some(ref re) = re_sep {
            let data = match read_contents(in_file.as_file(), f, io, "tac") { Ok(d) => d, Err(()) => { st = 1; continue; } };
            if data.is_empty() { continue; }
            let mut end = data.len();
            let mut limit = data.len();
            let mut skipped_trail = false;
            while limit > 0 {
                let mut found: Option<(usize, usize)> = None;
                let mut p = limit;
                while p > 0 {
                    p -= 1;
                    if let Some(m) = re.find(&data[p..limit]) {
                        found = Some((p, p + m.len()));
                        break;
                    }
                }
                if let Some((p, m_end)) = found {
                    if before {
                        if let Err(e) = out.write_all(&data[p..end]) { return finish_w(Err(e), st); }
                        end = p;
                        limit = p;
                    } else if !skipped_trail && end == data.len() && m_end == end {
                        skipped_trail = true;
                        limit = p;
                    } else {
                        if let Err(e) = out.write_all(&data[m_end..end]) { return finish_w(Err(e), st); }
                        end = m_end;
                        limit = p;
                    }
                } else {
                    break;
                }
            }
            if end > 0 {
                if let Err(e) = out.write_all(&data[..end]) { return finish_w(Err(e), st); }
            }
            continue;
        }
        if let Some((base, len)) = is_seekable_file(in_file.as_file()) {
            if len <= base { continue; }
            let mut fr = in_file.as_file();
            let mut pos = len;
            let mut buf: Vec<u8> = Vec::new();
            let mut checked_trail = false;
            let mut prev_limit = 0usize;
            let mut read_err = false;
            while pos > base {
                let start = pos.saturating_sub(256 * 1024).max(base);
                let chunk_len = (pos - start) as usize;
                let carry = buf.len();
                buf.resize(chunk_len + carry, 0);
                if carry > 0 {
                    buf.copy_within(..carry, chunk_len);
                }
                if let Err(e) = fr.seek(SeekFrom::Start(start)).and_then(|_| fr.read_exact(&mut buf[..chunk_len])) {
                    crate::applets::err_io(io, "tac", f, &e);
                    st = 1;
                    read_err = true;
                    break;
                }
                pos = start;
                let mut end = buf.len();
                if before {
                    if slen == 1 {
                        for p in memchr::memrchr_iter(sep[0], &buf[..end]) {
                            if let Err(e) = out.write_all(&buf[p..end]) { return finish_w(Err(e), st); }
                            end = p;
                        }
                    } else {
                        while end > 0 {
                            if let Some(p) = rfind_bytes(&buf[..end], &sep) {
                                if let Err(e) = out.write_all(&buf[p..end]) { return finish_w(Err(e), st); }
                                end = p;
                            } else {
                                break;
                            }
                        }
                    }
                    buf.truncate(end);
                } else {
                    let mut limit = if !checked_trail {
                        if end < slen && pos > base {
                            continue;
                        }
                        checked_trail = true;
                        if end >= slen && &buf[end - slen..end] == sep.as_slice() { end - slen } else { end }
                    } else {
                        (chunk_len + prev_limit.min(slen - 1)).min(end)
                    };
                    if slen == 1 {
                        for p in memchr::memrchr_iter(sep[0], &buf[..limit]) {
                            if let Err(e) = out.write_all(&buf[p + 1..end]) { return finish_w(Err(e), st); }
                            end = p + 1;
                            limit = p;
                        }
                    } else {
                        while limit > 0 {
                            if let Some(p) = rfind_bytes(&buf[..limit], &sep) {
                                if let Err(e) = out.write_all(&buf[p + slen..end]) { return finish_w(Err(e), st); }
                                end = p + slen;
                                limit = p;
                            } else {
                                break;
                            }
                        }
                    }
                    prev_limit = limit;
                    buf.truncate(end);
                }
            }
            if !read_err && !buf.is_empty() {
                if let Err(e) = out.write_all(&buf) { return finish_w(Err(e), st); }
            }
            if !read_err && is_dev_stdin(f) {
                let _ = fr.seek(SeekFrom::Start(len));
            }
            continue;
        }
        let data = match read_contents(in_file.as_file(), f, io, "tac") { Ok(d) => d, Err(()) => { st = 1; continue; } };
        if data.is_empty() { continue; }
        if before {
            let mut end = data.len();
            while end > 0 {
                if let Some(p) = rfind_bytes(&data[..end], &sep) {
                    if let Err(e) = out.write_all(&data[p..end]) { return finish_w(Err(e), st); }
                    end = p;
                } else {
                    if let Err(e) = out.write_all(&data[..end]) { return finish_w(Err(e), st); }
                    break;
                }
            }
        } else {
            let mut end = data.len();
            let mut limit = if end >= slen && &data[end - slen..end] == sep.as_slice() { end - slen } else { end };
            loop {
                if let Some(p) = rfind_bytes(&data[..limit], &sep) {
                    if let Err(e) = out.write_all(&data[p + slen..end]) { return finish_w(Err(e), st); }
                    end = p + slen;
                    limit = p;
                } else {
                    if let Err(e) = out.write_all(&data[..end]) { return finish_w(Err(e), st); }
                    break;
                }
            }
        }
    }
    finish_w(out.flush(), st)
}

// ========================================================================= paste

#[inline(never)]
pub fn paste(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut delims: Vec<u8> = vec![b'\t'];
    let mut serial = false;
    let mut zero = false;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    let parse_delims = |s: Option<&str>, opt: &str| -> Option<Vec<u8>> {
        let Some(s) = s else {
            crate::applets::err_opt_arg(io, "paste", opt);
            return None;
        };
        let mut v = Vec::new();
        let bs = s.as_bytes();
        let mut k = 0;
        while k < bs.len() {
            if bs[k] == b'\\' {
                if k + 1 >= bs.len() {
                    io.errf(format_args!("paste: delimiter list ends with an unescaped backslash: {}\n", s));
                    return None;
                }
                v.push(match bs[k + 1] {
                    b'n' => b'\n', b't' => b'\t', b'r' => b'\r', b'b' => 0x08,
                    b'f' => 0x0c, b'v' => 0x0b, b'\\' => b'\\', b'0' => 0, o => o,
                });
                k += 2;
            } else {
                v.push(bs[k]);
                k += 1;
            }
        }
        if v.is_empty() { v.push(0); }
        Some(v)
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--serial" { serial = true; }
            else if a == "--zero-terminated" { zero = true; }
            else if let Some(v) = a.strip_prefix("--delimiters=") {
                let Some(d) = parse_delims(Some(v), a) else { return 1; };
                delims = d;
            } else if a == "--delimiters" {
                i += 1;
                let Some(d) = parse_delims(args.get(i).map(|s| s.as_str()), a) else { return 1; };
                delims = d;
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b's' => serial = true,
                        b'z' => zero = true,
                        b'd' => {
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(d) = parse_delims(v, "-d") else { return 1; };
                            delims = d;
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "paste", c as char); return 1; }
                    }
                    k += 1;
                }
            } else { crate::applets::err_unrec_opt(io, "paste", a); return 1; }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() { files.push("-".into()); }
    let sep = if zero { 0u8 } else { b'\n' };
    let Some(mut out_raw) = io.fds[1].as_deref() else { return 1 };

    if serial {
        let mut st = 0;
        let mut rbuf = vec![0u8; 256 * 1024];
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024 + 4096);
        let single_d = if delims.len() == 1 { Some(delims[0]) } else { None };
        for f in &files {
            let mut in_file = match open_reader(f, io, cwd, "paste") {
                Ok(x) => x,
                Err(kind) => {
                    st = 1;
                    if kind == ErrorKind::IsADirectory {
                        out_buf.push(sep);
                    }
                    continue;
                }
            };
            let mut pending_sep = false;
            let mut didx = 0usize;
            loop {
                let n = match in_file.read(&mut rbuf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        if !out_buf.is_empty() {
                            if let Err(we) = out_raw.write_all(&out_buf) { return finish_w(Err(we), st); }
                            out_buf.clear();
                        }
                        crate::applets::err_io(io, "paste", f, &e);
                        st = 1;
                        break;
                    }
                };
                let chunk = &rbuf[..n];
                let mut pos = 0usize;
                for nl in memchr::memchr_iter(sep, chunk) {
                    if pending_sep {
                        let d = match single_d {
                            Some(b) => b,
                            None => {
                                let b = delims[didx];
                                didx += 1;
                                if didx == delims.len() { didx = 0; }
                                b
                            }
                        };
                        if d != 0 { out_buf.push(d); }
                    }
                    out_buf.extend_from_slice(&chunk[pos..nl]);
                    pending_sep = true;
                    pos = nl + 1;
                }
                if pos < n {
                    if pending_sep {
                        let d = match single_d {
                            Some(b) => b,
                            None => {
                                let b = delims[didx];
                                didx += 1;
                                if didx == delims.len() { didx = 0; }
                                b
                            }
                        };
                        if d != 0 { out_buf.push(d); }
                        pending_sep = false;
                    }
                    out_buf.extend_from_slice(&chunk[pos..n]);
                }
                if out_buf.len() >= 256 * 1024 {
                    if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), st); }
                    out_buf.clear();
                }
            }
            out_buf.push(sep);
            if out_buf.len() >= 256 * 1024 {
                if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), st); }
                out_buf.clear();
            }
        }
        if !out_buf.is_empty() {
            if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), st); }
        }
        return finish_w(Ok(()), st);
    }

    // Parallel mode: open all non-stdin files BEFORE reading stdin so missing files do not drain stdin.
    // Directory operands defer their `Is a directory` error to the row loop so valid columns still paste.
    let mut owned: Vec<Option<File>> = Vec::with_capacity(files.len());
    let mut is_dir_col: Vec<bool> = vec![false; files.len()];
    for (idx, f) in files.iter().enumerate() {
        if is_dev_stdin(f) {
            owned.push(None);
        } else {
            let p = path::resolve(cwd, f);
            if p.is_dir() {
                owned.push(None);
                is_dir_col[idx] = true;
                continue;
            }
            match File::open(&p) {
                Ok(file) => {
                    if file.metadata().is_ok_and(|m| m.is_dir()) {
                        owned.push(None);
                        is_dir_col[idx] = true;
                    } else {
                        owned.push(Some(file));
                    }
                }
                Err(e) => {
                    crate::applets::err_io(io, "paste", f, &e);
                    return 1;
                }
            }
        }
    }

    // Fast path for the common 2-file regular-file parallel paste (`paste -d: f1 f2` / `paste f1 f2`):
    // raw 256 KiB buffers + direct `&File` output with zero `BufReader`/`BufWriter` double-buffering.
    if files.len() == 2 && !is_dir_col[0] && !is_dir_col[1] && owned[0].is_some() && owned[1].is_some() {
        let mut f0 = owned[0].take().unwrap();
        let mut f1 = owned[1].take().unwrap();
        let d0 = delims[0];
        let mut b0 = vec![0u8; 256 * 1024];
        let mut b1 = vec![0u8; 256 * 1024];
        let (mut p0, mut e0, mut eof0) = (0usize, 0usize, false);
        let (mut p1, mut e1, mut eof1) = (0usize, 0usize, false);
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024 + 4096);
        let refill = |f: &mut File, buf: &mut Vec<u8>, p: &mut usize, e: &mut usize, eof: &mut bool| -> std::io::Result<()> {
            if *eof { return Ok(()); }
            let rem = *e - *p;
            if *p > 0 && rem > 0 {
                buf.copy_within(*p..*e, 0);
            }
            *p = 0;
            *e = rem;
            if *e == buf.len() {
                buf.resize(buf.len() * 2, 0);
            }
            loop {
                match f.read(&mut buf[*e..]) {
                    Ok(0) => { *eof = true; return Ok(()); }
                    Ok(n) => { *e += n; return Ok(()); }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
        };
        let next_rec = |f: &mut File, buf: &mut Vec<u8>, p: &mut usize, e: &mut usize, eof: &mut bool| -> std::io::Result<Option<(usize, usize)>> {
            loop {
                if *p < *e {
                    if let Some(rel) = memchr::memchr(sep, &buf[*p..*e]) {
                        let s = *p;
                        let end = s + rel;
                        *p = end + 1;
                        return Ok(Some((s, end)));
                    }
                    if *eof {
                        let s = *p;
                        let end = *e;
                        *p = end;
                        return Ok(Some((s, end)));
                    }
                } else if *eof {
                    return Ok(None);
                }
                refill(f, buf, p, e, eof)?;
            }
        };
        loop {
            // Tight inner loop while both buffers have remaining data containing `sep`.
            while p0 < e0 && p1 < e1 {
                let Some(r0) = memchr::memchr(sep, &b0[p0..e0]) else { break };
                let Some(r1) = memchr::memchr(sep, &b1[p1..e1]) else { break };
                out_buf.extend_from_slice(&b0[p0..p0 + r0]);
                if d0 != 0 { out_buf.push(d0); }
                out_buf.extend_from_slice(&b1[p1..p1 + r1]);
                out_buf.push(sep);
                p0 += r0 + 1;
                p1 += r1 + 1;
                if out_buf.len() >= 256 * 1024 {
                    if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), 0); }
                    out_buf.clear();
                }
            }
            let r0 = match next_rec(&mut f0, &mut b0, &mut p0, &mut e0, &mut eof0) {
                Ok(v) => v,
                Err(e) => {
                    if !out_buf.is_empty() { let _ = out_raw.write_all(&out_buf); }
                    crate::applets::err_io(io, "paste", &files[0], &e);
                    return 1;
                }
            };
            let r1 = match next_rec(&mut f1, &mut b1, &mut p1, &mut e1, &mut eof1) {
                Ok(v) => v,
                Err(e) => {
                    if !out_buf.is_empty() { let _ = out_raw.write_all(&out_buf); }
                    crate::applets::err_io(io, "paste", &files[1], &e);
                    return 1;
                }
            };
            if r0.is_none() && r1.is_none() {
                break;
            }
            if let Some((s, end)) = r0 {
                out_buf.extend_from_slice(&b0[s..end]);
            }
            if d0 != 0 { out_buf.push(d0); }
            if let Some((s, end)) = r1 {
                out_buf.extend_from_slice(&b1[s..end]);
            }
            out_buf.push(sep);
            if out_buf.len() >= 256 * 1024 {
                if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), 0); }
                out_buf.clear();
            }
        }
        if !out_buf.is_empty() {
            if let Err(e) = out_raw.write_all(&out_buf) { return finish_w(Err(e), 0); }
        }
        return finish_w(Ok(()), 0);
    }

    let mut stdin_rd = if files.iter().any(|f| is_dev_stdin(f)) {
        let Some(f) = io.fds[0].as_deref() else {
            io.err("paste: -: Bad file descriptor\n");
            return 1;
        };
        Some(BufReader::with_capacity(128 * 1024, f))
    } else {
        None
    };
    let mut readers: Vec<Option<BufReader<&File>>> = owned
        .iter()
        .map(|o| o.as_ref().map(|f| BufReader::with_capacity(128 * 1024, f)))
        .collect();
    let mut eof = vec![false; files.len()];
    let mut stdin_eof = false;
    let mut st = 0;
    let mut row_buf: Vec<u8> = Vec::with_capacity(256 * 1024 + 4096);
    #[inline(always)]
    fn append_record(rd: &mut BufReader<&File>, sep: u8, dst: &mut Vec<u8>) -> std::io::Result<bool> {
        let mut got = false;
        loop {
            let avail = match rd.fill_buf() {
                Ok(b) if b.is_empty() => return Ok(got),
                Ok(b) => b,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            got = true;
            if let Some(pos) = memchr::memchr(sep, avail) {
                dst.extend_from_slice(&avail[..pos]);
                rd.consume(pos + 1);
                return Ok(true);
            }
            let n = avail.len();
            dst.extend_from_slice(avail);
            rd.consume(n);
        }
    }
    let flush_prefix = |out: &mut &File, row_buf: &mut Vec<u8>, prefix_len: usize| -> std::io::Result<()> {
        if prefix_len > 0 {
            out.write_all(&row_buf[..prefix_len])?;
            row_buf.drain(..prefix_len);
        }
        Ok(())
    };
    loop {
        let mut row_start = row_buf.len();
        let mut any = false;
        for idx in 0..files.len() {
            if idx > 0 {
                let d = delims[(idx - 1) % delims.len()];
                if d != 0 {
                    row_buf.push(d);
                }
            }
            if is_dev_stdin(&files[idx]) {
                if !stdin_eof {
                    match append_record(stdin_rd.as_mut().unwrap(), sep, &mut row_buf) {
                        Ok(true) => any = true,
                        Ok(false) => stdin_eof = true,
                        Err(e) => {
                            let _ = flush_prefix(&mut out_raw, &mut row_buf, row_start);
                            crate::applets::err_io(io, "paste", &files[idx], &e);
                            return 1;
                        }
                    }
                }
            } else if !eof[idx] {
                if is_dir_col[idx] {
                    let _ = flush_prefix(&mut out_raw, &mut row_buf, row_start);
                    row_start = 0;
                    io.errf(format_args!("paste: {}: Is a directory\n", files[idx]));
                    st = 1;
                    eof[idx] = true;
                    continue;
                }
                match append_record(readers[idx].as_mut().unwrap(), sep, &mut row_buf) {
                    Ok(true) => any = true,
                    Ok(false) => eof[idx] = true,
                    Err(e) => {
                        let _ = flush_prefix(&mut out_raw, &mut row_buf, row_start);
                        crate::applets::err_io(io, "paste", &files[idx], &e);
                        return 1;
                    }
                }
            }
        }
        if !any {
            row_buf.truncate(row_start);
            break;
        }
        row_buf.push(sep);
        if row_buf.len() >= 256 * 1024 {
            if let Err(e) = out_raw.write_all(&row_buf) { return finish_w(Err(e), st); }
            row_buf.clear();
        }
    }
    if !row_buf.is_empty() {
        if let Err(e) = out_raw.write_all(&row_buf) { return finish_w(Err(e), st); }
    }
    finish_w(Ok(()), st)
}

// ========================================================================= comm

#[cfg(unix)]
extern "C" {
    fn strcoll_l(s1: *const libc::c_char, s2: *const libc::c_char, locale: libc::locale_t) -> libc::c_int;
}

#[cfg(unix)]
struct CollateLocale(libc::locale_t);

#[cfg(unix)]
impl CollateLocale {
    fn new(name: Option<&str>) -> Option<Self> {
        let s = name?;
        let c = std::ffi::CString::new(s).ok()?;
        let loc = unsafe { libc::newlocale(libc::LC_COLLATE_MASK, c.as_ptr(), std::ptr::null_mut()) };
        if loc.is_null() { None } else { Some(Self(loc)) }
    }

    fn cmp_bytes(&self, a: &[u8], b: &[u8]) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        // Handle embedded NUL bytes by comparing NUL-free segments with strcoll_l.
        let mut pa = 0usize;
        let mut pb = 0usize;
        loop {
            let ea = memchr::memchr(0, &a[pa..]).map_or(a.len(), |r| pa + r);
            let eb = memchr::memchr(0, &b[pb..]).map_or(b.len(), |r| pb + r);
            let mut ca = Vec::with_capacity(ea - pa + 1);
            ca.extend_from_slice(&a[pa..ea]);
            ca.push(0);
            let mut cb = Vec::with_capacity(eb - pb + 1);
            cb.extend_from_slice(&b[pb..eb]);
            cb.push(0);
            let r = unsafe { strcoll_l(ca.as_ptr() as *const libc::c_char, cb.as_ptr() as *const libc::c_char, self.0) };
            if r < 0 {
                return Ordering::Less;
            }
            if r > 0 {
                return Ordering::Greater;
            }
            let na = ea < a.len();
            let nb = eb < b.len();
            if !na && !nb {
                return Ordering::Equal;
            }
            if !na {
                return Ordering::Less;
            }
            if !nb {
                return Ordering::Greater;
            }
            pa = ea + 1;
            pb = eb + 1;
        }
    }
}

#[cfg(unix)]
impl Drop for CollateLocale {
    fn drop(&mut self) {
        unsafe { libc::freelocale(self.0); }
    }
}

#[inline(never)]
pub fn comm_with_locale(args: &[String], io: &Io, cwd: &Path, collate_loc: Option<&str>) -> i32 {
    let (mut s1, mut s2, mut s3, mut icase, mut zero, mut total) = (false, false, false, false, false, false);
    // 0 = default (warn once per file + exit 1 at end), 1 = --check-order (stop immediately), 2 = --nocheck-order
    let mut order_mode: u8 = 0;
    let mut odel_opt: Option<Vec<u8>> = None;
    let mut files = Vec::new();
    let mut done = false;
    let mut ai = 0;
    while ai < args.len() {
        let a = args[ai].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--total" { total = true; }
            else if a == "--zero-terminated" { zero = true; }
            else if a == "--check-order" { order_mode = 1; }
            else if a == "--nocheck-order" { order_mode = 2; }
            else if a == "--output-delimiter" || a.starts_with("--output-delimiter=") {
                let v = if let Some(v) = a.strip_prefix("--output-delimiter=") {
                    v
                } else {
                    ai += 1;
                    match args.get(ai) {
                        Some(v) => v.as_str(),
                        None => { io.err("comm: option '--output-delimiter' requires an argument\n"); return 1; }
                    }
                };
                // Empty `--output-delimiter=` means NUL byte in GNU comm.
                let bytes = if v.is_empty() { vec![0u8] } else { v.as_bytes().to_vec() };
                if let Some(ref prev) = odel_opt {
                    if prev != &bytes {
                        io.err("comm: multiple output delimiters specified\n");
                        return 1;
                    }
                }
                odel_opt = Some(bytes);
            } else if !a.starts_with("--") {
                for c in a[1..].chars() {
                    match c {
                        '1' => s1 = true,
                        '2' => s2 = true,
                        '3' => s3 = true,
                        'i' => icase = true,
                        'z' => zero = true,
                        _ => { crate::applets::err_invalid_opt(io, "comm", c); return 1; }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "comm", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        ai += 1;
    }
    if files.len() != 2 {
        io.err("comm: requires two file operands\n");
        return 1;
    }
    let odel = odel_opt.unwrap_or_else(|| vec![b'\t']);
    let in1 = match open_in_file(&files[0], io, cwd, "comm") { Ok(f) => f, Err(()) => return 1 };
    let in2 = match open_in_file(&files[1], io, cwd, "comm") { Ok(f) => f, Err(()) => return 1 };
    let sep = if zero { 0u8 } else { b'\n' };
    let sep_b = [sep];
    let p2: &[u8] = if s1 { b"" } else { &odel };
    let mut p3: Vec<u8> = Vec::new();
    if !s1 { p3.extend_from_slice(&odel); }
    if !s2 { p3.extend_from_slice(&odel); }
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut rd1 = BufReader::with_capacity(256 * 1024, in1.as_file());
    let mut rd2 = BufReader::with_capacity(256 * 1024, in2.as_file());
    let mut cur1 = Vec::new();
    let mut prev1 = Vec::new();
    let mut cur2 = Vec::new();
    let mut prev2 = Vec::new();
    let mut has1 = match read_rec_err(&mut rd1, sep, &mut cur1, io, "comm", &files[0], &mut out) { Ok(b) => b, Err(()) => return 1 };
    let mut has2 = if is_dev_stdin(&files[0]) && is_dev_stdin(&files[1]) {
        false
    } else {
        match read_rec_err(&mut rd2, sep, &mut cur2, io, "comm", &files[1], &mut out) { Ok(b) => b, Err(()) => return 1 }
    };
    let (mut has_prev1, mut has_prev2) = (false, false);
    let (mut c1, mut c2, mut c3) = (0u64, 0u64, 0u64);
    #[cfg(unix)]
    let loc_coll = CollateLocale::new(collate_loc);
    #[cfg(not(unix))]
    let _ = collate_loc;
    let cmp_l = |a: &[u8], b: &[u8]| -> Ordering {
        if icase {
            return a.iter().map(|x| x.to_ascii_lowercase()).cmp(b.iter().map(|x| x.to_ascii_lowercase()));
        }
        #[cfg(unix)]
        if let Some(ref lc) = loc_coll {
            return lc.cmp_bytes(a, b);
        }
        a.cmp(b)
    };
    let (mut bad1, mut bad2, mut seen_unpairable) = (false, false, false);
    while has1 || has2 {
        if order_mode == 1 || (order_mode == 0 && seen_unpairable) {
            if !bad1 && has1 && has_prev1 && cmp_l(&cur1, &prev1) == Ordering::Less {
                let _ = out.flush();
                io.err("comm: file 1 is not in sorted order\n");
                bad1 = true;
                if order_mode == 1 {
                    return 1;
                }
            }
            if !bad2 && has2 && has_prev2 && cmp_l(&cur2, &prev2) == Ordering::Less {
                let _ = out.flush();
                io.err("comm: file 2 is not in sorted order\n");
                bad2 = true;
                if order_mode == 1 {
                    return 1;
                }
            }
        }
        let ord = if !has1 { Ordering::Greater }
            else if !has2 { Ordering::Less }
            else { cmp_l(&cur1, &cur2) };
        match ord {
            Ordering::Less => {
                seen_unpairable = true;
                c1 += 1;
                if !s1 {
                    if let Err(e) = out.write_all(&cur1).and_then(|_| out.write_all(&sep_b)) { return finish_w(Err(e), 0); }
                }
                std::mem::swap(&mut prev1, &mut cur1);
                has_prev1 = true;
                has1 = match read_rec_err(&mut rd1, sep, &mut cur1, io, "comm", &files[0], &mut out) { Ok(b) => b, Err(()) => return 1 };
            }
            Ordering::Greater => {
                seen_unpairable = true;
                c2 += 1;
                if !s2 {
                    if let Err(e) = out.write_all(p2).and_then(|_| out.write_all(&cur2)).and_then(|_| out.write_all(&sep_b)) {
                        return finish_w(Err(e), 0);
                    }
                }
                std::mem::swap(&mut prev2, &mut cur2);
                has_prev2 = true;
                has2 = match read_rec_err(&mut rd2, sep, &mut cur2, io, "comm", &files[1], &mut out) { Ok(b) => b, Err(()) => return 1 };
            }
            Ordering::Equal => {
                c3 += 1;
                if !s3 {
                    if let Err(e) = out.write_all(&p3).and_then(|_| out.write_all(&cur1)).and_then(|_| out.write_all(&sep_b)) {
                        return finish_w(Err(e), 0);
                    }
                }
                std::mem::swap(&mut prev1, &mut cur1);
                std::mem::swap(&mut prev2, &mut cur2);
                has_prev1 = true;
                has_prev2 = true;
                has1 = match read_rec_err(&mut rd1, sep, &mut cur1, io, "comm", &files[0], &mut out) { Ok(b) => b, Err(()) => return 1 };
                has2 = match read_rec_err(&mut rd2, sep, &mut cur2, io, "comm", &files[1], &mut out) { Ok(b) => b, Err(()) => return 1 };
            }
        }
    }
    if total {
        let mut tbuf = Vec::new();
        tbuf.extend_from_slice(c1.to_string().as_bytes());
        tbuf.extend_from_slice(&odel);
        tbuf.extend_from_slice(c2.to_string().as_bytes());
        tbuf.extend_from_slice(&odel);
        tbuf.extend_from_slice(c3.to_string().as_bytes());
        tbuf.extend_from_slice(&odel);
        tbuf.extend_from_slice(b"total");
        tbuf.push(sep);
        let _ = out.write_all(&tbuf);
    }
    let st = if bad1 || bad2 {
        let _ = out.flush();
        io.err("comm: input is not in sorted order\n");
        1
    } else {
        0
    };
    finish_w(out.flush(), st)
}

// ========================================================================= nl

enum NlStyle { All, NonEmpty, None, Regex(regex::bytes::Regex) }

/// Replace unescaped `.` outside `[...]` with `[^\x00]` (GNU nl uses RE_DOT_NOT_NULL).
fn nl_dot_not_null(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() + 8);
    let bs = pat.as_bytes();
    let mut i = 0;
    let mut in_cls = false;
    while i < bs.len() {
        let b = bs[i];
        if !in_cls && b == b'\\' && i + 1 < bs.len() {
            out.push('\\');
            out.push(bs[i + 1] as char);
            i += 2;
            continue;
        }
        if !in_cls && b == b'[' {
            in_cls = true;
            out.push('[');
            i += 1;
            if i < bs.len() && bs[i] == b'^' { out.push('^'); i += 1; }
            if i < bs.len() && bs[i] == b']' { out.push(']'); i += 1; }
            continue;
        }
        if in_cls {
            if b == b'\\' && i + 1 < bs.len() {
                out.push('\\');
                out.push(bs[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b']' { in_cls = false; }
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'.' {
            out.push_str(r"[^\x00]");
            i += 1;
        } else {
            let ch = pat[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[inline(never)]
fn parse_nl_style(s: &str, which: &str, c_locale: bool, io: &Io) -> Option<NlStyle> {
    match s {
        "a" => Some(NlStyle::All),
        "t" => Some(NlStyle::NonEmpty),
        "n" => Some(NlStyle::None),
        _ if s.starts_with('p') => {
            let pat = nl_dot_not_null(&ere_to_rust(&bre_to_ere(&s[1..])));
            match regex::bytes::RegexBuilder::new(&pat).unicode(!c_locale).build() {
                Ok(re) => Some(NlStyle::Regex(re)),
                Err(_) => { io.err("nl: Invalid regular expression\n"); None }
            }
        }
        _ => { io.errf(format_args!("nl: invalid {} numbering style: '{}'\n", which, s)); None }
    }
}

#[inline(never)]
pub fn nl_with_locale(args: &[String], io: &Io, cwd: &Path, c_locale: bool) -> i32 {
    let mut body_s = "t".to_string();
    let mut head_s = "n".to_string();
    let mut foot_s = "n".to_string();
    let mut sec_delim = "\\:".to_string();
    let mut num_fmt = "rn".to_string(); // rn, ln, rz
    let mut width = 6usize;
    let mut sep_s = "\t".to_string();
    let mut start = 1i64;
    let mut incr = 1i64;
    let mut join_blank = 1usize;
    let mut no_renumber = false;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    const LONG_OPTS: &[(&str, u8)] = &[
        ("--body-numbering", b'b'), ("--header-numbering", b'h'), ("--footer-numbering", b'f'),
        ("--section-delimiter", b'd'), ("--number-format", b'n'), ("--number-width", b'w'),
        ("--join-blank-lines", b'l'), ("--number-separator", b's'),
        ("--starting-line-number", b'v'), ("--line-increment", b'i'),
    ];
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            let mut apply = |key: u8, val: Option<&str>| -> bool {
                let Some(v) = val else {
                    io.errf(format_args!("nl: option '-{}' requires an argument\n", key as char));
                    return false;
                };
                let bad_nl = |what: &str, val: &str| {
                    io.errf(format_args!("nl: invalid {}: '{}'\n", what, val));
                    false
                };
                match key {
                    b'b' => body_s = v.to_string(),
                    b'h' => head_s = v.to_string(),
                    b'f' => foot_s = v.to_string(),
                    b'd' => sec_delim = v.to_string(),
                    b'n' => num_fmt = v.to_string(),
                    b's' => sep_s = v.to_string(),
                    b'w' => match v.parse::<usize>() {
                        Ok(n) if n > 0 => width = n.min(65536),
                        _ => return bad_nl("line number field width", v),
                    },
                    b'l' => match v.parse::<usize>() {
                        Ok(n) if n > 0 => join_blank = n,
                        _ => return bad_nl("line number of blank lines", v),
                    },
                    b'v' => match v.parse::<i64>() {
                        Ok(n) => start = n,
                        Err(_) => return bad_nl("starting line number", v),
                    },
                    b'i' => match v.parse::<i64>() {
                        Ok(n) if n > 0 => incr = n,
                        _ => return bad_nl("line number increment", v),
                    },
                    _ => return false,
                }
                true
            };
            if a == "--no-renumber" { no_renumber = true; }
            else if a.starts_with("--") {
                let (opt, inline) = match a.split_once('=') { Some((o, v)) => (o, Some(v)), None => (a, None) };
                let Some(&(_, key)) = LONG_OPTS.iter().find(|&&(o, _)| o == opt) else {
                    crate::applets::err_unrec_opt(io, "nl", a);
                    return 1;
                };
                let v = inline.or_else(|| { i += 1; args.get(i).map(|s| s.as_str()) });
                if !apply(key, v) { return 1; }
            } else {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    let ch = bs[k];
                    if ch == b'p' {
                        no_renumber = true;
                    } else if matches!(ch, b'b' | b'h' | b'f' | b'd' | b'n' | b'w' | b'l' | b's' | b'v' | b'i') {
                        let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                        if !apply(ch, v) { return 1; }
                        break;
                    } else {
                        crate::applets::err_invalid_opt(io, "nl", ch as char);
                        return 1;
                    }
                    k += 1;
                }
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if !matches!(num_fmt.as_str(), "ln" | "rn" | "rz") {
        crate::applets::err_val(io, "nl", "invalid line numbering format:", &(num_fmt));
        return 1;
    }
    let Some(head_st) = parse_nl_style(&head_s, "header", c_locale, io) else { return 1; };
    let Some(body_st) = parse_nl_style(&body_s, "body", c_locale, io) else { return 1; };
    let Some(foot_st) = parse_nl_style(&foot_s, "footer", c_locale, io) else { return 1; };
    let styles = [head_st, body_st, foot_st];
    if sec_delim.len() == 1 {
        sec_delim.push(':');
    }
    let delim_bytes = sec_delim.into_bytes();
    let m_head = delim_bytes.repeat(3);
    let m_body = delim_bytes.repeat(2);
    let m_foot = delim_bytes;
    if files.is_empty() { files.push("-".into()); }
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut line_no = start;
    let mut line_overflow = false;
    let mut section = 1usize; // 0=header, 1=body, 2=footer
    let mut blank_run = 0usize;
    let mut st = 0;
    let blank_pad = " ".repeat(width + sep_s.len());
    let mut line_buf = Vec::new();
    let fmt_mode: u8 = match num_fmt.as_str() { "ln" => 1, "rz" => 2, _ => 0 };
    let sep_bytes = sep_s.as_bytes();
    let pad_spaces = [b' '; 64];
    let pad_zeros = [b'0'; 64];
    let write_pad = |out: &mut BufWriter<&File>, chs: &[u8; 64], mut n: usize| -> std::io::Result<()> {
        while n > 0 {
            let k = n.min(64);
            out.write_all(&chs[..k])?;
            n -= k;
        }
        Ok(())
    };
    for f in &files {
        let in_file = match open_in_file(f, io, cwd, "nl") { Ok(x) => x, Err(()) => { st = 1; continue; } };
        let mut rd = BufReader::with_capacity(64 * 1024, in_file.as_file());
        loop {
            match read_record(&mut rd, b'\n', &mut line_buf) {
                Ok(None) => break,
                Ok(Some(_)) => {}
                Err(e) => { crate::applets::err_io(io, "nl", f, &e); st = 1; break; }
            }
            let l = line_buf.as_slice();
            if !m_foot.is_empty() {
                let next_sec = if l == m_head.as_slice() { Some(0) }
                    else if l == m_body.as_slice() { Some(1) }
                    else if l == m_foot.as_slice() { Some(2) }
                    else { None };
                if let Some(ns) = next_sec {
                    section = ns;
                    blank_run = 0;
                    if !no_renumber { line_no = start; line_overflow = false; }
                    if let Err(e) = out.write_all(b"\n") { return finish_w(Err(e), st); }
                    continue;
                }
            }
            let num_it = match &styles[section] {
                NlStyle::All => {
                    if l.is_empty() {
                        blank_run += 1;
                        if blank_run >= join_blank { blank_run = 0; true } else { false }
                    } else {
                        blank_run = 0;
                        true
                    }
                }
                NlStyle::None => false,
                NlStyle::NonEmpty => !l.is_empty(),
                NlStyle::Regex(re) => re.is_match(l),
            };
            if num_it && line_overflow {
                let _ = out.flush();
                io.err("nl: line number overflow\n");
                return 1;
            }
            let r = (|| -> std::io::Result<()> {
                if num_it {
                    // Fast stack integer formatting (zero std::fmt overhead on millions of lines)
                    let mut num_buf = [0u8; 24];
                    let neg = line_no < 0;
                    let mut u = line_no.unsigned_abs();
                    let mut idx = num_buf.len();
                    if u == 0 {
                        idx -= 1;
                        num_buf[idx] = b'0';
                    } else {
                        while u > 0 {
                            idx -= 1;
                            num_buf[idx] = b'0' + (u % 10) as u8;
                            u /= 10;
                        }
                    }
                    let digits = &num_buf[idx..];
                    let total_len = digits.len() + usize::from(neg);
                    let pad_n = width.saturating_sub(total_len);
                    match fmt_mode {
                        1 => {
                            if neg { out.write_all(b"-")?; }
                            out.write_all(digits)?;
                            write_pad(&mut out, &pad_spaces, pad_n)?;
                        }
                        2 => {
                            if neg { out.write_all(b"-")?; }
                            write_pad(&mut out, &pad_zeros, pad_n)?;
                            out.write_all(digits)?;
                        }
                        _ => {
                            write_pad(&mut out, &pad_spaces, pad_n)?;
                            if neg { out.write_all(b"-")?; }
                            out.write_all(digits)?;
                        }
                    }
                    out.write_all(sep_bytes)?;
                    match line_no.checked_add(incr) {
                        Some(next) => line_no = next,
                        None => line_overflow = true,
                    }
                } else {
                    out.write_all(blank_pad.as_bytes())?;
                }
                out.write_all(l)?;
                out.write_all(b"\n")
            })();
            if let Err(e) = r { return finish_w(Err(e), st); }
        }
    }
    finish_w(out.flush(), st)
}

// ========================================================================= fold

#[inline(never)]
pub fn fold(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut width = 80usize;
    let mut spaces = false;
    let mut by_bytes = false;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--spaces" { spaces = true; }
            else if a == "--bytes" { by_bytes = true; }
            else if let Some(v) = a.strip_prefix("--width=") {
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => width = n,
                    _ => { crate::applets::err_val(io, "fold", "invalid number of columns:", &(v)); return 1; }
                }
            } else if a == "--width" {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(n) if n > 0 => width = n,
                    _ => { io.err("fold: invalid number of columns\n"); return 1; }
                }
            } else if !a.starts_with("--") && a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) {
                match a[1..].parse::<usize>() {
                    Ok(n) if n > 0 => width = n,
                    _ => {
                        crate::applets::err_val(io, "fold", "invalid number of columns:", &a[1..]);
                        return 1;
                    }
                }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b's' => spaces = true,
                        b'b' => by_bytes = true,
                        b'w' => {
                            let v = if k + 1 < bs.len() {
                                Some(&a[k + 1..])
                            } else {
                                i += 1;
                                args.get(i).map(|s| s.as_str())
                            };
                            match v.and_then(|s| s.parse::<usize>().ok()) {
                                Some(n) if n > 0 => width = n,
                                _ => {
                                    crate::applets::err_val(io, "fold", "invalid number of columns:", &(v.unwrap_or("")));
                                    return 1;
                                }
                            }
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "fold", c as char); return 1; }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "fold", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() { files.push("-".into()); }
    let Some(mut out) = out_writer(io) else { return 1 };
    let mut st = 0;
    let mut chunk_buf = vec![0u8; 256 * 1024];
    let mut scratch = Vec::with_capacity(256 * 1024 + 32 * 1024);
    let fold_bytes = |mut cur: &[u8], dst: &mut Vec<u8>| {
        if !spaces {
            while cur.len() > width {
                dst.extend_from_slice(&cur[..width]);
                dst.push(b'\n');
                cur = &cur[width..];
            }
            dst.extend_from_slice(cur);
        } else if by_bytes {
            while cur.len() > width {
                let split_at = memchr::memrchr2(b' ', b'\t', &cur[..width]).map_or(width, |sp| sp + 1);
                dst.extend_from_slice(&cur[..split_at]);
                dst.push(b'\n');
                cur = &cur[split_at..];
            }
            dst.extend_from_slice(cur);
        } else {
            while cur.len() > width {
                let split_at = memchr::memrchr(b' ', &cur[..width]).map_or(width, |sp| sp + 1);
                dst.extend_from_slice(&cur[..split_at]);
                dst.push(b'\n');
                cur = &cur[split_at..];
            }
            dst.extend_from_slice(cur);
        }
    };
    let fold_tabs = |mut cur: &[u8], dst: &mut Vec<u8>| {
        let pick_split = |cur: &[u8], break_idx: usize, last_tab: usize| -> usize {
            if !spaces {
                return break_idx;
            }
            if break_idx > last_tab {
                if let Some(sp) = memchr::memrchr(b' ', &cur[last_tab..break_idx]) {
                    return last_tab + sp + 1;
                }
            }
            if last_tab > 0 { last_tab } else { break_idx }
        };
        loop {
            let mut pos = 0usize;
            let mut col = 0usize;
            let mut last_tab = 0usize;
            let mut split_at = cur.len();
            while pos < cur.len() {
                if col >= width {
                    split_at = pick_split(cur, pos, last_tab);
                    break;
                }
                let rem = width - col;
                let avail_len = cur.len() - pos;
                let scan_len = rem.min(avail_len);
                match memchr::memchr(b'\t', &cur[pos..pos + scan_len]) {
                    None => {
                        if avail_len <= rem {
                            break;
                        }
                        split_at = pick_split(cur, pos + rem, last_tab);
                        break;
                    }
                    Some(rel) => {
                        col += rel;
                        pos += rel;
                        let adv = 8 - (col & 7);
                        if col + adv > width && pos > 0 {
                            split_at = pick_split(cur, pos, last_tab);
                            break;
                        }
                        col += adv;
                        pos += 1;
                        last_tab = pos;
                    }
                }
            }
            dst.extend_from_slice(&cur[..split_at]);
            if split_at >= cur.len() {
                break;
            }
            dst.push(b'\n');
            cur = &cur[split_at..];
        }
    };
    let fold_ctrl = |mut cur: &[u8], dst: &mut Vec<u8>| {
        if memchr::memchr2(b'\r', 0x08, cur).is_none() {
            fold_tabs(cur, dst);
            return;
        }
        loop {
            if cur.len() <= width && memchr::memchr(b'\t', cur).is_none() {
                dst.extend_from_slice(cur);
                break;
            }
            let mut col = 0usize;
            let mut split_at = cur.len();
            let mut last_sp = None;
            for (idx, &b) in cur.iter().enumerate() {
                let adv = if b == b'\t' { 8 - (col % 8) } else if b == 0x08 || b == b'\r' { 0 } else { 1 };
                if col + adv > width && idx > 0 {
                    split_at = if spaces { last_sp.unwrap_or(idx) } else { idx };
                    break;
                }
                if b == b'\r' { col = 0; }
                else if b == 0x08 { col = col.saturating_sub(1); }
                else { col += adv; }
                if b == b' ' || b == b'\t' { last_sp = Some(idx + 1); }
            }
            dst.extend_from_slice(&cur[..split_at]);
            if split_at >= cur.len() { break; }
            dst.push(b'\n');
            cur = &cur[split_at..];
        }
    };
    for f in &files {
        let in_file = match open_in_file(f, io, cwd, "fold") { Ok(x) => x, Err(()) => { st = 1; continue; } };
        let mut raw_rd = in_file.as_file();
        let mut valid = 0usize;
        let mut eof = false;
        while !eof || valid > 0 {
            while !eof && valid < chunk_buf.len() {
                match raw_rd.read(&mut chunk_buf[valid..]) {
                    Ok(0) => eof = true,
                    Ok(n) => valid += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        crate::applets::err_io(io, "fold", f, &e);
                        st = 1;
                        eof = true;
                        valid = 0;
                        break;
                    }
                }
            }
            if valid == 0 {
                break;
            }
            let cut_at = if eof {
                valid
            } else if let Some(nl) = memchr::memrchr(b'\n', &chunk_buf[..valid]) {
                nl + 1
            } else {
                chunk_buf.resize(chunk_buf.len() * 2, 0);
                continue;
            };
            let chunk = &chunk_buf[..cut_at];
            scratch.clear();
            scratch.reserve(chunk.len());
            let chunk_has_ctrl = !by_bytes && memchr::memchr3(b'\t', b'\r', 0x08, chunk).is_some();
            let chunk_has_cr_bs = chunk_has_ctrl && memchr::memchr2(b'\r', 0x08, chunk).is_some();
            let mut start = 0usize;
            if !chunk_has_ctrl {
                for nl in memchr::memchr_iter(b'\n', chunk) {
                    fold_bytes(&chunk[start..nl], &mut scratch);
                    scratch.push(b'\n');
                    start = nl + 1;
                }
                if start < chunk.len() {
                    fold_bytes(&chunk[start..], &mut scratch);
                }
            } else if !chunk_has_cr_bs {
                for nl in memchr::memchr_iter(b'\n', chunk) {
                    fold_tabs(&chunk[start..nl], &mut scratch);
                    scratch.push(b'\n');
                    start = nl + 1;
                }
                if start < chunk.len() {
                    fold_tabs(&chunk[start..], &mut scratch);
                }
            } else {
                for nl in memchr::memchr_iter(b'\n', chunk) {
                    fold_ctrl(&chunk[start..nl], &mut scratch);
                    scratch.push(b'\n');
                    start = nl + 1;
                }
                if start < chunk.len() {
                    fold_ctrl(&chunk[start..], &mut scratch);
                }
            }
            if !scratch.is_empty() {
                if let Err(e) = out.write_all(&scratch) {
                    return finish_w(Err(e), st);
                }
            }
            if cut_at < valid {
                chunk_buf.copy_within(cut_at..valid, 0);
            }
            valid -= cut_at;
        }
    }
    finish_w(out.flush(), st)
}

// ========================================================================= join

#[inline(never)]
pub fn join_with_locale(args: &[String], io: &Io, cwd: &Path, c_locale: bool) -> i32 {
    enum JoinDelim {
        Blank,
        Byte(u8),
        Bytes(Vec<u8>),
    }
    let (mut f1, mut f2) = (1usize, 1usize);
    let mut delim_spec: Option<String> = None;
    let mut empty_delim = false;
    let mut unpair1 = false;
    let mut unpair2 = false;
    let mut only_unpair = false;
    let mut empty_str = String::new();
    let mut icase = false;
    let mut header = false;
    let mut zero = false;
    // 0 = GNU default (warn once per file on disorder after seeing unpairable, continue, exit 1),
    // 1 = --check-order (always check, stop immediately), 2 = --nocheck-order (disabled).
    let mut order_mode: u8 = 0;
    let mut fmt_specs: Vec<String> = Vec::new();
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    let parse_field_num = |v: &str| -> Result<usize, ()> {
        match v.parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(()),
        }
    };
    let bad_field = |v: &str| crate::applets::err_val(io, "join", "invalid field number:", &(v));
    let bad_file = |v: &str| crate::applets::err_val(io, "join", "invalid file number:", &(v));
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--header" { header = true; }
            else if a == "--ignore-case" { icase = true; }
            else if a == "--zero-terminated" { zero = true; }
            else if a == "--check-order" { order_mode = 1; }
            else if a == "--nocheck-order" { order_mode = 2; }
            else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1usize;
                while k < bs.len() {
                    let take = |i: &mut usize, k: usize| -> Option<&str> {
                        if k + 1 < bs.len() {
                            Some(&a[k + 1..])
                        } else {
                            *i += 1;
                            args.get(*i).map(|s| s.as_str())
                        }
                    };
                    match bs[k] {
                        b'i' => icase = true,
                        b'z' => zero = true,
                        b'1' | b'2' | b'j' => {
                            let opt = bs[k];
                            let Some(v) = take(&mut i, k) else {
                                io.errf(format_args!("join: option requires an argument -- '{}'\n", opt as char));
                                return 1;
                            };
                            match parse_field_num(v) {
                                Ok(n) => {
                                    if opt != b'2' { f1 = n; }
                                    if opt != b'1' { f2 = n; }
                                }
                                Err(()) => { bad_field(v); return 1; }
                            }
                            break;
                        }
                        b't' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("join: option requires an argument -- 't'\n");
                                return 1;
                            };
                            if v.is_empty() { empty_delim = true; delim_spec = None; }
                            else { empty_delim = false; delim_spec = Some(v.to_string()); }
                            break;
                        }
                        b'a' | b'v' => {
                            let opt = bs[k];
                            if opt == b'v' { only_unpair = true; }
                            let Some(v) = take(&mut i, k) else {
                                io.errf(format_args!("join: option requires an argument -- '{}'\n", opt as char));
                                return 1;
                            };
                            match v {
                                "1" => unpair1 = true,
                                "2" => unpair2 = true,
                                _ => { bad_file(v); return 1; }
                            }
                            break;
                        }
                        b'e' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("join: option requires an argument -- 'e'\n");
                                return 1;
                            };
                            empty_str = v.to_string();
                            break;
                        }
                        b'o' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("join: option requires an argument -- 'o'\n");
                                return 1;
                            };
                            fmt_specs.push(v.to_string());
                            break;
                        }
                        c => {
                            crate::applets::err_invalid_opt(io, "join", c as char);
                            return 1;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "join", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    let rec_sep = if zero { 0u8 } else { b'\n' };
    let delim = if empty_delim {
        JoinDelim::Byte(rec_sep)
    } else if let Some(ref ds) = delim_spec {
        let too_long = if c_locale { ds.len() != 1 } else { ds.chars().count() != 1 };
        if too_long {
            io.errf(format_args!("join: multi-character tab '{}'\n", ds));
            return 1;
        }
        if ds.len() == 1 {
            JoinDelim::Byte(ds.as_bytes()[0])
        } else {
            JoinDelim::Bytes(ds.as_bytes().to_vec())
        }
    } else {
        JoinDelim::Blank
    };
    if files.len() != 2 { io.err("join: requires two files\n"); return 1; }
    enum JoinFmt {
        Default,
        Auto,
        Cols(Vec<(u8, usize)>), // (0=key, 1=file1, 2=file2; 0-based col idx)
    }
    let parsed_fmt = if fmt_specs.is_empty() {
        JoinFmt::Default
    } else if fmt_specs.len() == 1 && fmt_specs[0] == "auto" {
        JoinFmt::Auto
    } else {
        let mut items = Vec::new();
        for fs in &fmt_specs {
            if fs == "auto" {
                if items.is_empty() && fmt_specs.iter().all(|s| s == "auto") {
                    break;
                }
                crate::applets::err_val(io, "join", "invalid field spec:", fs);
                return 1;
            }
            for item in fs.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|x| !x.is_empty()) {
                if item == "0" {
                    items.push((0u8, 0usize));
                } else if let Some((fno, ci)) = item.split_once('.').and_then(|(f, c)| {
                    let fno = match f { "1" => 1u8, "2" => 2u8, _ => return None };
                    let ci = c.parse::<usize>().ok().filter(|&n| n > 0)?;
                    Some((fno, ci - 1))
                }) {
                    items.push((fno, ci));
                } else {
                    crate::applets::err_val(io, "join", "invalid field spec:", &(item));
                    return 1;
                }
            }
        }
        if items.is_empty() {
            if fmt_specs.iter().all(|s| s == "auto") {
                JoinFmt::Auto
            } else {
                io.err("join: invalid field spec: ''\n");
                return 1;
            }
        } else {
            JoinFmt::Cols(items)
        }
    };
    let in1 = match open_in_file(&files[0], io, cwd, "join") { Ok(f) => f, Err(()) => return 1 };
    let in2 = match open_in_file(&files[1], io, cwd, "join") { Ok(f) => f, Err(()) => return 1 };
    let osep_storage;
    let osep_b: &[u8] = match &delim {
        JoinDelim::Blank => b" ",
        JoinDelim::Byte(b) => { osep_storage = [*b]; &osep_storage }
        JoinDelim::Bytes(bs) => bs.as_slice(),
    };
    let empty_b = empty_str.as_bytes();

    // GNU/POSIX join default field separator is blank (' ' and '\t' only; never \r, \v, \f, or NBSP).
    fn next_ws_tok(line: &[u8], p: &mut usize) -> Option<(usize, usize)> {
        let n = line.len();
        while *p < n && matches!(line[*p], b' ' | b'\t') { *p += 1; }
        let s = *p;
        while *p < n && !matches!(line[*p], b' ' | b'\t') { *p += 1; }
        (*p > s).then_some((s, *p))
    }

    #[inline(never)]
    fn join_split_ranges(line: &[u8], delim: &JoinDelim, out: &mut Vec<(usize, usize)>) {
        out.clear();
        match delim {
            JoinDelim::Byte(d) => {
                let mut s = 0;
                for pos in memchr::memchr_iter(*d, line) {
                    out.push((s, pos));
                    s = pos + 1;
                }
                out.push((s, line.len()));
            }
            JoinDelim::Bytes(ds) => {
                let mut s = 0;
                let dlen = ds.len();
                for pos in memchr::memmem::find_iter(line, ds) {
                    out.push((s, pos));
                    s = pos + dlen;
                }
                out.push((s, line.len()));
            }
            JoinDelim::Blank => {
                let mut p = 0;
                while let Some(r) = next_ws_tok(line, &mut p) { out.push(r); }
            }
        }
    }

    #[inline(always)]
    fn join_key_bounds(line: &[u8], f: usize, delim: &JoinDelim) -> (usize, usize) {
        let target = f.saturating_sub(1);
        match delim {
            JoinDelim::Byte(d) => {
                if target == 0 {
                    return match memchr::memchr(*d, line) {
                        Some(pos) => (0, pos),
                        None => (0, line.len()),
                    };
                }
                let mut s = 0;
                let mut idx = 0;
                for pos in memchr::memchr_iter(*d, line) {
                    if idx == target { return (s, pos); }
                    idx += 1;
                    s = pos + 1;
                }
                if idx == target { (s, line.len()) } else { (0, 0) }
            }
            JoinDelim::Bytes(ds) => {
                let mut s = 0;
                let mut idx = 0;
                let dlen = ds.len();
                for pos in memchr::memmem::find_iter(line, ds) {
                    if idx == target { return (s, pos); }
                    idx += 1;
                    s = pos + dlen;
                }
                if idx == target { (s, line.len()) } else { (0, 0) }
            }
            JoinDelim::Blank => {
                let mut p = 0;
                if target == 0 {
                    return next_ws_tok(line, &mut p).unwrap_or((0, 0));
                }
                let mut idx = 0;
                while let Some((s, e)) = next_ws_tok(line, &mut p) {
                    if idx == target { return (s, e); }
                    idx += 1;
                }
                (0, 0)
            }
        }
    }

    #[inline(always)]
    fn join_key_slice<'a>(line: &'a [u8], f: usize, delim: &JoinDelim) -> &'a [u8] {
        let (s, e) = join_key_bounds(line, f, delim);
        &line[s..e]
    }

    struct JoinReader<'a> {
        file: Option<&'a File>,
        buf: Vec<u8>,
        pos: usize,
        valid: usize,
        eof: bool,
        rec_sep: u8,
        line_no: usize,
        cur: (usize, usize),
        cur_key: (usize, usize),
        has_cur: bool,
    }

    impl<'a> JoinReader<'a> {
        fn new(file: Option<&'a File>, rec_sep: u8) -> Self {
            Self {
                file,
                buf: if file.is_some() { vec![0u8; 256 * 1024] } else { Vec::new() },
                pos: 0,
                valid: 0,
                eof: file.is_none(),
                rec_sep,
                line_no: 0,
                cur: (0, 0),
                cur_key: (0, 0),
                has_cur: false,
            }
        }
        #[inline(always)]
        fn cur_line(&self) -> &[u8] {
            &self.buf[self.cur.0..self.cur.1]
        }
        #[inline(always)]
        fn cur_key(&self) -> &[u8] {
            &self.buf[self.cur_key.0..self.cur_key.1]
        }
        #[inline(always)]
        fn peek_in_buf(&self, f: usize, delim: &JoinDelim) -> Option<((usize, usize), (usize, usize))> {
            let rel = memchr::memchr(self.rec_sep, &self.buf[self.pos..self.valid])?;
            let st = self.pos;
            let en = st + rel;
            let (ks, ke) = join_key_bounds(&self.buf[st..en], f, delim);
            Some(((st, en), (st + ks, st + ke)))
        }
        #[inline(always)]
        fn commit_peek(&mut self, cur: (usize, usize), key: (usize, usize)) {
            self.pos = cur.1 + 1;
            self.line_no += 1;
            self.cur = cur;
            self.cur_key = key;
            self.has_cur = true;
        }
        #[inline]
        fn advance(
            &mut self,
            f: usize,
            delim: &JoinDelim,
            io: &Io,
            name: &str,
            out_batch: &mut Vec<u8>,
            out: &mut BufWriter<&File>,
        ) -> Result<bool, ()> {
            if let Some(rel) = memchr::memchr(self.rec_sep, &self.buf[self.pos..self.valid]) {
                let st = self.pos;
                let en = st + rel;
                self.pos = en + 1;
                self.line_no += 1;
                self.cur = (st, en);
                let (ks, ke) = join_key_bounds(&self.buf[st..en], f, delim);
                self.cur_key = (st + ks, st + ke);
                self.has_cur = true;
                return Ok(true);
            }
            self.advance_refill(f, delim, io, name, out_batch, out)
        }
        #[cold]
        fn advance_refill(
            &mut self,
            f: usize,
            delim: &JoinDelim,
            io: &Io,
            name: &str,
            out_batch: &mut Vec<u8>,
            out: &mut BufWriter<&File>,
        ) -> Result<bool, ()> {
            if !self.eof {
                let rem = self.valid - self.pos;
                if rem > 0 && self.pos > 0 {
                    self.buf.copy_within(self.pos..self.valid, 0);
                }
                self.pos = 0;
                self.valid = rem;
                let mut file = match self.file {
                    Some(fl) => fl,
                    None => {
                        self.eof = true;
                        self.has_cur = false;
                        return Ok(false);
                    }
                };
                loop {
                    if self.valid == self.buf.len() {
                        let new_len = (self.buf.len() * 2).max(256 * 1024);
                        self.buf.resize(new_len, 0);
                    }
                    let old_valid = self.valid;
                    match file.read(&mut self.buf[old_valid..]) {
                        Ok(0) => {
                            self.eof = true;
                            break;
                        }
                        Ok(n) => {
                            self.valid += n;
                            if memchr::memchr(self.rec_sep, &self.buf[old_valid..self.valid]).is_some() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => {
                            if !out_batch.is_empty() {
                                let _ = out.write_all(out_batch);
                                out_batch.clear();
                            }
                            let _ = out.flush();
                            crate::applets::err_io(io, "join", name, &e);
                            return Err(());
                        }
                    }
                }
            }
            if let Some(rel) = memchr::memchr(self.rec_sep, &self.buf[self.pos..self.valid]) {
                let st = self.pos;
                let en = st + rel;
                self.pos = en + 1;
                self.line_no += 1;
                self.cur = (st, en);
                let (ks, ke) = join_key_bounds(&self.buf[st..en], f, delim);
                self.cur_key = (st + ks, st + ke);
                self.has_cur = true;
                return Ok(true);
            }
            if self.pos < self.valid {
                let st = self.pos;
                let en = self.valid;
                self.pos = en;
                self.line_no += 1;
                self.cur = (st, en);
                let (ks, ke) = join_key_bounds(&self.buf[st..en], f, delim);
                self.cur_key = (st + ks, st + ke);
                self.has_cur = true;
                return Ok(true);
            }
            self.has_cur = false;
            Ok(false)
        }
    }

    let cmp_k = |a: &[u8], b: &[u8]| -> Ordering {
        if icase {
            a.iter().map(|x| x.to_ascii_lowercase()).cmp(b.iter().map(|x| x.to_ascii_lowercase()))
        } else {
            a.cmp(b)
        }
    };

    let Some(mut out) = out_writer(io) else { return 1 };
    let mut out_batch: Vec<u8> = Vec::with_capacity(128 * 1024 + 512);
    let mut r1 = JoinReader::new(Some(in1.as_file()), rec_sep);
    let mut r2 = JoinReader::new(if is_dev_stdin(&files[0]) && is_dev_stdin(&files[1]) { None } else { Some(in2.as_file()) }, rec_sep);
    if r1.advance(f1, &delim, io, &files[0], &mut out_batch, &mut out).is_err() { return 1; }
    if r2.advance(f2, &delim, io, &files[1], &mut out_batch, &mut out).is_err() { return 1; }
    let mut rng1: Vec<(usize, usize)> = Vec::new();
    let mut rng2: Vec<(usize, usize)> = Vec::new();

    let auto_cols: Option<Vec<(u8, usize)>> = if matches!(parsed_fmt, JoinFmt::Auto) {
        let nf1 = if r1.has_cur { join_split_ranges(r1.cur_line(), &delim, &mut rng1); rng1.len() } else { 0 };
        let nf2 = if r2.has_cur { join_split_ranges(r2.cur_line(), &delim, &mut rng2); rng2.len() } else { 0 };
        let mut cols = vec![(0u8, 0usize)];
        for idx in 0..nf1 {
            if idx + 1 != f1 { cols.push((1, idx)); }
        }
        for idx in 0..nf2 {
            if idx + 1 != f2 { cols.push((2, idx)); }
        }
        Some(cols)
    } else {
        None
    };
    let spec_cols: Option<&[(u8, usize)]> = match &parsed_fmt {
        JoinFmt::Cols(c) => Some(c.as_slice()),
        JoinFmt::Auto => auto_cols.as_deref(),
        JoinFmt::Default => None,
    };

    let mut write_pair = |out: &mut BufWriter<&File>, out_batch: &mut Vec<u8>, l1: Option<&[u8]>, l2: Option<&[u8]>, key: &[u8]| -> std::io::Result<()> {
        if let Some(sc) = spec_cols {
            if let Some(a1) = l1 { join_split_ranges(a1, &delim, &mut rng1); } else { rng1.clear(); }
            if let Some(a2) = l2 { join_split_ranges(a2, &delim, &mut rng2); } else { rng2.clear(); }
            for (ci_out, &(fno, ci)) in sc.iter().enumerate() {
                if ci_out > 0 { out_batch.extend_from_slice(osep_b); }
                let val = match fno {
                    0 => if key.is_empty() { empty_b } else { key },
                    1 => match (l1, rng1.get(ci)) {
                        (Some(a1), Some(&(a, b))) if a < b => &a1[a..b],
                        _ => empty_b,
                    },
                    2 => match (l2, rng2.get(ci)) {
                        (Some(a2), Some(&(a, b))) if a < b => &a2[a..b],
                        _ => empty_b,
                    },
                    _ => b"",
                };
                out_batch.extend_from_slice(val);
            }
            out_batch.push(rec_sep);
        } else {
            out_batch.extend_from_slice(if key.is_empty() { empty_b } else { key });
            let emit_fields = |buf: &mut Vec<u8>, line: &[u8], skip_f: usize, rng: &mut Vec<(usize, usize)>| {
                match &delim {
                    JoinDelim::Blank if skip_f == 1 => {
                        let mut p = 0usize;
                        let _ = next_ws_tok(line, &mut p);
                        while let Some((a, b)) = next_ws_tok(line, &mut p) {
                            buf.extend_from_slice(osep_b);
                            buf.extend_from_slice(&line[a..b]);
                        }
                    }
                    JoinDelim::Byte(d) if skip_f == 1 && empty_b.is_empty() => {
                        if let Some(first) = memchr::memchr(*d, line) {
                            let rest = &line[first + 1..];
                            if osep_b == [*d] {
                                buf.push(*d);
                                buf.extend_from_slice(rest);
                            } else {
                                let mut s = 0usize;
                                for pos in memchr::memchr_iter(*d, rest) {
                                    buf.extend_from_slice(osep_b);
                                    buf.extend_from_slice(&rest[s..pos]);
                                    s = pos + 1;
                                }
                                buf.extend_from_slice(osep_b);
                                buf.extend_from_slice(&rest[s..]);
                            }
                        }
                    }
                    _ => {
                        join_split_ranges(line, &delim, rng);
                        for (idx, &(a, b)) in rng.iter().enumerate() {
                            if idx + 1 != skip_f {
                                buf.extend_from_slice(osep_b);
                                buf.extend_from_slice(if a < b { &line[a..b] } else { empty_b });
                            }
                        }
                    }
                }
            };
            if let Some(a1) = l1 { emit_fields(out_batch, a1, f1, &mut rng1); }
            if let Some(a2) = l2 { emit_fields(out_batch, a2, f2, &mut rng2); }
            out_batch.push(rec_sep);
        }
        if out_batch.len() >= 128 * 1024 {
            out.write_all(out_batch)?;
            out_batch.clear();
        }
        Ok(())
    };

    if header && (r1.has_cur || r2.has_cur) {
        let k = if r1.has_cur { r1.cur_key() } else { r2.cur_key() };
        if let Err(e) = write_pair(&mut out, &mut out_batch, r1.has_cur.then(|| r1.cur_line()), r2.has_cur.then(|| r2.cur_line()), k) {
            return finish_w(Err(e), 0);
        }
        if r1.has_cur && r1.advance(f1, &delim, io, &files[0], &mut out_batch, &mut out).is_err() { return 1; }
        if r2.has_cur && r2.advance(f2, &delim, io, &files[1], &mut out_batch, &mut out).is_err() { return 1; }
    }

    let mut prev1 = Vec::new();
    let mut prev2 = Vec::new();
    let mut seen_unpairable = false;
    let (mut warned1, mut warned2) = (false, false);
    let mut key1_buf = Vec::new();
    let mut key2_buf = Vec::new();
    let mut grp1: Vec<Vec<u8>> = Vec::new();
    let mut grp2: Vec<Vec<u8>> = Vec::new();

    // Fast-path flags for 1-to-1 matched pairs with default format & join field 1.
    let fast_byte_emit = spec_cols.is_none()
        && f1 == 1
        && f2 == 1
        && empty_b.is_empty()
        && matches!(&delim, JoinDelim::Byte(d) if osep_b == [*d]);
    let fast_blank_emit = spec_cols.is_none()
        && f1 == 1
        && f2 == 1
        && empty_b.is_empty()
        && matches!(&delim, JoinDelim::Blank);

    // GNU join checks sort order at the moment each new line is read from a file.
    macro_rules! check_disorder {
        ($file:expr, $ln:expr, $line:expr, $key:expr, $prev:expr, $warned:expr) => {
            if (order_mode == 1 || (order_mode == 0 && seen_unpairable))
                && !$warned
                && cmp_k($key, $prev) == Ordering::Less
            {
                if !out_batch.is_empty() {
                    let _ = out.write_all(&out_batch);
                    out_batch.clear();
                }
                let _ = out.flush();
                io.errf(format_args!("join: {}:{}: is not sorted: {}\n", $file, $ln, String::from_utf8_lossy($line)));
                $warned = true;
                if order_mode == 1 {
                    return 1;
                }
            }
        };
    }

    while r1.has_cur && r2.has_cur {
        let ord = cmp_k(r1.cur_key(), r2.cur_key());
        match ord {
            Ordering::Less => {
                if unpair1 {
                    if let Err(e) = write_pair(&mut out, &mut out_batch, Some(r1.cur_line()), None, r1.cur_key()) { return finish_w(Err(e), 0); }
                }
                if order_mode != 2 {
                    prev1.clear();
                    prev1.extend_from_slice(r1.cur_key());
                }
                if r1.advance(f1, &delim, io, &files[0], &mut out_batch, &mut out).is_err() { return 1; }
                if r1.has_cur {
                    check_disorder!(files[0], r1.line_no, r1.cur_line(), r1.cur_key(), &prev1, warned1);
                }
                seen_unpairable = true;
            }
            Ordering::Greater => {
                if unpair2 {
                    if let Err(e) = write_pair(&mut out, &mut out_batch, None, Some(r2.cur_line()), r2.cur_key()) { return finish_w(Err(e), 0); }
                }
                if order_mode != 2 {
                    prev2.clear();
                    prev2.extend_from_slice(r2.cur_key());
                }
                if r2.advance(f2, &delim, io, &files[1], &mut out_batch, &mut out).is_err() { return 1; }
                if r2.has_cur {
                    check_disorder!(files[1], r2.line_no, r2.cur_line(), r2.cur_key(), &prev2, warned2);
                }
                seen_unpairable = true;
            }
            Ordering::Equal => {
                // Zero-copy 1-to-1 fast path: peek next records directly inside both 256 KiB chunk buffers.
                if let (Some((nc1, nk1)), Some((nc2, nk2))) = (r1.peek_in_buf(f1, &delim), r2.peek_in_buf(f2, &delim)) {
                    let k1 = r1.cur_key();
                    let k2 = r2.cur_key();
                    let next_k1 = &r1.buf[nk1.0..nk1.1];
                    let next_k2 = &r2.buf[nk2.0..nk2.1];
                    let c1 = cmp_k(next_k1, k1);
                    let c2 = cmp_k(next_k2, k2);
                    if c1 != Ordering::Equal && c2 != Ordering::Equal {
                        if order_mode == 1 || (order_mode == 0 && seen_unpairable) {
                            if c1 == Ordering::Less && !warned1 {
                                check_disorder!(files[0], r1.line_no + 1, &r1.buf[nc1.0..nc1.1], next_k1, k1, warned1);
                            }
                            if c2 == Ordering::Less && !warned2 {
                                check_disorder!(files[1], r2.line_no + 1, &r2.buf[nc2.0..nc2.1], next_k2, k2, warned2);
                            }
                        }
                        if !only_unpair {
                            let l1 = r1.cur_line();
                            let l2 = r2.cur_line();
                            if fast_byte_emit {
                                let k2_rel_end = r2.cur_key.1 - r2.cur.0;
                                out_batch.extend_from_slice(l1);
                                out_batch.extend_from_slice(&l2[k2_rel_end..]);
                                out_batch.push(rec_sep);
                                if out_batch.len() >= 128 * 1024 {
                                    if let Err(e) = out.write_all(&out_batch) { return finish_w(Err(e), 0); }
                                    out_batch.clear();
                                }
                            } else if fast_blank_emit {
                                out_batch.reserve(l1.len() + l2.len() + 2);
                                out_batch.extend_from_slice(k1);
                                let mut p1 = r1.cur_key.1 - r1.cur.0;
                                let mut p2 = r2.cur_key.1 - r2.cur.0;
                                if osep_b.len() == 1 {
                                    let od = osep_b[0];
                                    while let Some((a, b)) = next_ws_tok(l1, &mut p1) {
                                        out_batch.push(od);
                                        out_batch.extend_from_slice(&l1[a..b]);
                                    }
                                    while let Some((a, b)) = next_ws_tok(l2, &mut p2) {
                                        out_batch.push(od);
                                        out_batch.extend_from_slice(&l2[a..b]);
                                    }
                                } else {
                                    while let Some((a, b)) = next_ws_tok(l1, &mut p1) {
                                        out_batch.extend_from_slice(osep_b);
                                        out_batch.extend_from_slice(&l1[a..b]);
                                    }
                                    while let Some((a, b)) = next_ws_tok(l2, &mut p2) {
                                        out_batch.extend_from_slice(osep_b);
                                        out_batch.extend_from_slice(&l2[a..b]);
                                    }
                                }
                                out_batch.push(rec_sep);
                                if out_batch.len() >= 128 * 1024 {
                                    if let Err(e) = out.write_all(&out_batch) { return finish_w(Err(e), 0); }
                                    out_batch.clear();
                                }
                            } else if let Err(e) = write_pair(&mut out, &mut out_batch, Some(l1), Some(l2), k1) {
                                return finish_w(Err(e), 0);
                            }
                        }
                        r1.commit_peek(nc1, nk1);
                        r2.commit_peek(nc2, nk2);
                        continue;
                    }
                }
                // General group / chunk-boundary / EOF path.
                key1_buf.clear();
                key1_buf.extend_from_slice(r1.cur_key());
                key2_buf.clear();
                key2_buf.extend_from_slice(r2.cur_key());
                let mut g1 = 0usize;
                loop {
                    if g1 == grp1.len() { grp1.push(Vec::new()); }
                    grp1[g1].clear();
                    grp1[g1].extend_from_slice(r1.cur_line());
                    g1 += 1;
                    if r1.advance(f1, &delim, io, &files[0], &mut out_batch, &mut out).is_err() { return 1; }
                    if !r1.has_cur {
                        break;
                    }
                    let na = r1.cur_key();
                    if cmp_k(na, &key1_buf) != Ordering::Equal {
                        check_disorder!(files[0], r1.line_no, r1.cur_line(), na, &key1_buf, warned1);
                        break;
                    }
                }
                let mut g2 = 0usize;
                loop {
                    if g2 == grp2.len() { grp2.push(Vec::new()); }
                    grp2[g2].clear();
                    grp2[g2].extend_from_slice(r2.cur_line());
                    g2 += 1;
                    if r2.advance(f2, &delim, io, &files[1], &mut out_batch, &mut out).is_err() { return 1; }
                    if !r2.has_cur {
                        break;
                    }
                    let nb = r2.cur_key();
                    if cmp_k(nb, &key2_buf) != Ordering::Equal {
                        check_disorder!(files[1], r2.line_no, r2.cur_line(), nb, &key2_buf, warned2);
                        break;
                    }
                }
                if !only_unpair {
                    for x in 0..g1 {
                        let k1 = if x == 0 && !icase { key1_buf.as_slice() } else { join_key_slice(&grp1[x], f1, &delim) };
                        for y in 0..g2 {
                            if let Err(e) = write_pair(&mut out, &mut out_batch, Some(&grp1[x]), Some(&grp2[y]), k1) {
                                return finish_w(Err(e), 0);
                            }
                        }
                    }
                }
                if order_mode != 2 {
                    std::mem::swap(&mut prev1, &mut key1_buf);
                    std::mem::swap(&mut prev2, &mut key2_buf);
                }
            }
        }
    }
    while r1.has_cur {
        if unpair1 {
            if let Err(e) = write_pair(&mut out, &mut out_batch, Some(r1.cur_line()), None, r1.cur_key()) { return finish_w(Err(e), 0); }
        }
        if order_mode != 2 {
            prev1.clear();
            prev1.extend_from_slice(r1.cur_key());
        }
        if r1.advance(f1, &delim, io, &files[0], &mut out_batch, &mut out).is_err() { return 1; }
        if r1.has_cur {
            check_disorder!(files[0], r1.line_no, r1.cur_line(), r1.cur_key(), &prev1, warned1);
        }
    }
    while r2.has_cur {
        if unpair2 {
            if let Err(e) = write_pair(&mut out, &mut out_batch, None, Some(r2.cur_line()), r2.cur_key()) { return finish_w(Err(e), 0); }
        }
        if order_mode != 2 {
            prev2.clear();
            prev2.extend_from_slice(r2.cur_key());
        }
        if r2.advance(f2, &delim, io, &files[1], &mut out_batch, &mut out).is_err() { return 1; }
        if r2.has_cur {
            check_disorder!(files[1], r2.line_no, r2.cur_line(), r2.cur_key(), &prev2, warned2);
        }
    }
    if !out_batch.is_empty() {
        if let Err(e) = out.write_all(&out_batch) {
            return finish_w(Err(e), 0);
        }
        out_batch.clear();
    }
    let st = if warned1 || warned2 {
        let _ = out.flush();
        io.err("join: input is not in sorted order\n");
        1
    } else {
        0
    };
    finish_w(out.flush(), st)
}

// ========================================================================= split

#[inline(never)]
pub fn split(args: &[String], io: &Io, cwd: &Path) -> i32 {
    enum ChunkMode {
        Bytes(usize, Option<usize>),
        Lines(usize, Option<usize>),
        RoundRobin(usize, Option<usize>),
    }
    let parse_chunks = |spec: &str| -> Option<ChunkMode> {
        let (kind, rest) = if let Some(r) = spec.strip_prefix("l/") {
            (1u8, r)
        } else if let Some(r) = spec.strip_prefix("r/") {
            (2u8, r)
        } else {
            (0u8, spec)
        };
        let (pick, n) = if let Some((k_s, n_s)) = rest.split_once('/') {
            let k = k_s.parse::<usize>().ok()?;
            let n = n_s.parse::<usize>().ok()?;
            if k == 0 || n == 0 || k > n { return None; }
            (Some(k), n)
        } else {
            let n = rest.parse::<usize>().ok()?;
            if n == 0 { return None; }
            (None, n)
        };
        Some(match kind {
            1 => ChunkMode::Lines(n, pick),
            2 => ChunkMode::RoundRobin(n, pick),
            _ => ChunkMode::Bytes(n, pick),
        })
    };

    let mut lines_per: Option<usize> = Some(1000);
    let mut bytes_per: Option<usize> = None;
    let mut line_bytes: Option<usize> = None;
    let mut chunks_mode: Option<ChunkMode> = None;
    let mut mode_set = false;
    let mut suf_mode: u8 = 0; // 0 = alpha (26), 1 = decimal (10), 2 = hex (16)
    let mut sep: u8 = b'\n';
    let mut suf_len = 2usize;
    let mut explicit_suf_len = false;
    let mut suffix_start: Option<(usize, usize)> = None; // (start_val, raw_digit_len)
    let mut elide_empty = false;
    let mut add_suf = String::new();
    let mut pos_args = Vec::new();
    let mut done = false;
    let mut i = 0;
    let parse_sep = |v: &str| -> Result<u8, ()> {
        if v.is_empty() || v == "\\0" {
            Ok(0u8)
        } else {
            let b = crate::shell::decode_raw_bytes(v);
            if b.len() == 1 { Ok(b[0]) } else { Err(()) }
        }
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "-d" || a == "--numeric-suffixes" { suf_mode = 1; }
            else if let Some(v) = a.strip_prefix("--numeric-suffixes=") {
                match v.parse::<usize>() {
                    Ok(n) => { suf_mode = 1; suffix_start = Some((n, v.len())); }
                    Err(_) => { crate::applets::err_val(io, "split", "invalid start value for numerical suffix:", v); return 1; }
                }
            }
            else if a == "-x" || a == "--hex-suffixes" { suf_mode = 2; }
            else if let Some(v) = a.strip_prefix("--hex-suffixes=") {
                match usize::from_str_radix(v, 16) {
                    Ok(n) => { suf_mode = 2; suffix_start = Some((n, v.len())); }
                    Err(_) => { crate::applets::err_val(io, "split", "invalid start value for hexadecimal suffix:", v); return 1; }
                }
            }
            else if a == "-t" || a == "--separator" {
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("split: option requires an argument -- 't'\n"); return 1; };
                match parse_sep(v) {
                    Ok(b) => sep = b,
                    Err(()) => { crate::applets::err_val(io, "split", "multi-character separator", v); return 1; }
                }
            }
            else if let Some(v) = a.strip_prefix("--separator=").or_else(|| a.strip_prefix("-t")) {
                match parse_sep(v) {
                    Ok(b) => sep = b,
                    Err(()) => { crate::applets::err_val(io, "split", "multi-character separator", v); return 1; }
                }
            }
            else if a == "-e" || a == "--elide-empty-files" { elide_empty = true; }
            else if a == "--additional-suffix" {
                i += 1;
                match args.get(i) {
                    Some(v) => add_suf = v.clone(),
                    None => { io.err("split: option '--additional-suffix' requires an argument\n"); return 1; }
                }
            }
            else if let Some(v) = a.strip_prefix("--additional-suffix=") { add_suf = v.to_string(); }
            else if a == "-l" || a == "--lines" {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("split: option requires an argument -- 'l'\n"); return 1; };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => { lines_per = Some(n); bytes_per = None; line_bytes = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of lines:", v); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-l")) {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => { lines_per = Some(n); bytes_per = None; line_bytes = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of lines:", v); return 1; }
                }
            } else if a == "-b" || a == "--bytes" {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("split: option requires an argument -- 'b'\n"); return 1; };
                match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                    Some(n) if n > 0 => { bytes_per = Some(n); lines_per = None; line_bytes = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--bytes=").or_else(|| a.strip_prefix("-b")) {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                    Some(n) if n > 0 => { bytes_per = Some(n); lines_per = None; line_bytes = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                }
            } else if a == "-C" || a == "--line-bytes" {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("split: option requires an argument -- 'C'\n"); return 1; };
                match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                    Some(n) if n > 0 => { line_bytes = Some(n); lines_per = None; bytes_per = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--line-bytes=").or_else(|| a.strip_prefix("-C")) {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                    Some(n) if n > 0 => { line_bytes = Some(n); lines_per = None; bytes_per = None; chunks_mode = None; mode_set = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                }
            } else if a == "-n" || a == "--number" {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                i += 1;
                let Some(v) = args.get(i).map(|s| s.as_str()) else { io.err("split: option requires an argument -- 'n'\n"); return 1; };
                match parse_chunks(v) {
                    Some(cm) => { chunks_mode = Some(cm); lines_per = None; bytes_per = None; line_bytes = None; mode_set = true; }
                    None => { crate::applets::err_val(io, "split", "invalid number of chunks:", v); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--number=").or_else(|| a.strip_prefix("-n")) {
                if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                match parse_chunks(v) {
                    Some(cm) => { chunks_mode = Some(cm); lines_per = None; bytes_per = None; line_bytes = None; mode_set = true; }
                    None => { crate::applets::err_val(io, "split", "invalid number of chunks:", v); return 1; }
                }
            }
            else if a == "-a" || a == "--suffix-length" {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(n) if n > 0 => { suf_len = n; explicit_suf_len = true; }
                    _ => { io.err("split: invalid suffix length\n"); return 1; }
                }
            }
            else if let Some(v) = a.strip_prefix("--suffix-length=").or_else(|| a.strip_prefix("-a")) {
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => { suf_len = n; explicit_suf_len = true; }
                    _ => { crate::applets::err_val(io, "split", "invalid suffix length:", v); return 1; }
                }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'd' => suf_mode = 1,
                        b'x' => suf_mode = 2,
                        b'e' => elide_empty = true,
                        b't' => {
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("split: option requires an argument -- 't'\n"); return 1; };
                            match parse_sep(v) {
                                Ok(b) => sep = b,
                                Err(()) => { crate::applets::err_val(io, "split", "multi-character separator", v); return 1; }
                            }
                            break;
                        }
                        b'l' => {
                            if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("split: option requires an argument -- 'l'\n"); return 1; };
                            match v.parse::<usize>() {
                                Ok(n) if n > 0 => { lines_per = Some(n); bytes_per = None; chunks_mode = None; mode_set = true; }
                                _ => { crate::applets::err_val(io, "split", "invalid number of lines:", v); return 1; }
                            }
                            break;
                        }
                        b'b' => {
                            if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("split: option requires an argument -- 'b'\n"); return 1; };
                            match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                                Some(n) if n > 0 => { bytes_per = Some(n); lines_per = None; line_bytes = None; chunks_mode = None; mode_set = true; }
                                _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                            }
                            break;
                        }
                        b'C' => {
                            if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("split: option requires an argument -- 'C'\n"); return 1; };
                            match parse_size_u64(v).and_then(|x| usize::try_from(x).ok()) {
                                Some(n) if n > 0 => { line_bytes = Some(n); lines_per = None; bytes_per = None; chunks_mode = None; mode_set = true; }
                                _ => { crate::applets::err_val(io, "split", "invalid number of bytes:", v); return 1; }
                            }
                            break;
                        }
                        b'n' => {
                            if mode_set { io.err("split: cannot split in more than one way\n"); return 1; }
                            let v = if k + 1 < bs.len() { Some(&a[k + 1..]) } else { i += 1; args.get(i).map(|s| s.as_str()) };
                            let Some(v) = v else { io.err("split: option requires an argument -- 'n'\n"); return 1; };
                            match parse_chunks(v) {
                                Some(cm) => { chunks_mode = Some(cm); lines_per = None; bytes_per = None; mode_set = true; }
                                None => { crate::applets::err_val(io, "split", "invalid number of chunks:", v); return 1; }
                            }
                            break;
                        }
                        b'a' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            match v.parse::<usize>() {
                                Ok(n) if n > 0 => { suf_len = n; explicit_suf_len = true; }
                                _ => { crate::applets::err_val(io, "split", "invalid suffix length:", v); return 1; }
                            }
                            break;
                        }
                        _ => { crate::applets::err_invalid_opt_str(io, "split", a); return 1; }
                    }
                    k += 1;
                }
            } else { crate::applets::err_invalid_opt_str(io, "split", a); return 1; }
        } else {
            pos_args.push(a.to_string());
        }
        i += 1;
    }
    let inp = pos_args.first().map(|s| s.as_str()).unwrap_or("-");
    let prefix = pos_args.get(1).map(|s| s.as_str()).unwrap_or("x");
    if let Some(0) = bytes_per {
        io.err("split: invalid byte count\n");
        return 1;
    }
    let (base, alphabet, ch_last): (usize, &[u8], char) = match suf_mode {
        1 => (10, b"0123456789", '9'),
        2 => (16, b"0123456789abcdef", 'f'),
        _ => (26, b"abcdefghijklmnopqrstuvwxyz", 'z'),
    };
    let start_val = suffix_start.map_or(0, |(v, _)| v);
    if !explicit_suf_len {
        if let Some((_, raw_len)) = suffix_start {
            suf_len = suf_len.max(raw_len);
        }
        if let Some(cm) = &chunks_mode {
            let n_chunks = match *cm {
                ChunkMode::Bytes(n, None) | ChunkMode::Lines(n, None) | ChunkMode::RoundRobin(n, None) => n,
                _ => 1,
            };
            let need = start_val.saturating_add(n_chunks);
            while base.checked_pow(suf_len as u32).is_some_and(|cap| cap < need) {
                suf_len += 1;
            }
        }
    }
    let suffix_auto = !explicit_suf_len && suffix_start.is_none() && chunks_mode.is_none();
    let mut auto_prefix = String::new();
    let mut cur_suf_len = suf_len;
    let mut part = start_val;
    let mut next_suf = || -> Result<String, i32> {
        if suffix_auto {
            let threshold = base.checked_pow((cur_suf_len - 1) as u32).and_then(|p| p.checked_mul(base - 1));
            if threshold.is_some_and(|t| part >= t) {
                auto_prefix.push(ch_last);
                cur_suf_len += 1;
                part = 0;
            }
        } else if base.checked_pow(cur_suf_len as u32).is_some_and(|cap| part >= cap) {
            io.err("split: output file suffixes exhausted\n");
            return Err(1);
        }
        let mut n = part;
        part += 1;
        let mut chars = vec![alphabet[0] as char; cur_suf_len];
        for idx in (0..cur_suf_len).rev() {
            let d = n % base;
            n /= base;
            chars[idx] = alphabet[d] as char;
        }
        let mut s = String::with_capacity(auto_prefix.len() + cur_suf_len);
        s.push_str(&auto_prefix);
        for c in chars { s.push(c); }
        Ok(s)
    };
    let mut cur_name = String::new();

    if let Some(cm) = chunks_mode {
        match cm {
            ChunkMode::RoundRobin(n_chunks, pick) => {
                let in_file = match open_in_file(inp, io, cwd, "split") { Ok(f) => f, Err(()) => return 1 };
                let mut rd = BufReader::with_capacity(64 * 1024, in_file.as_file());
                let mut line_buf = Vec::new();
                if let Some(k) = pick {
                    let Some(mut out) = out_writer(io) else { return 1 };
                    let mut idx = 0usize;
                    loop {
                        match read_record_ex(&mut rd, sep, &mut line_buf, false) {
                            Ok(None) => break,
                            Ok(Some(_)) => {
                                if idx % n_chunks + 1 == k {
                                    if let Err(e) = out.write_all(&line_buf) { return finish_w(Err(e), 0); }
                                }
                                idx += 1;
                            }
                            Err(e) => { crate::applets::err_io(io, "split", inp, &e); return 1; }
                        }
                    }
                    return finish_w(out.flush(), 0);
                }
                let mut names = Vec::with_capacity(n_chunks);
                let mut outs: Vec<Option<File>> = Vec::with_capacity(n_chunks);
                for _ in 0..n_chunks {
                    let suf = match next_suf() { Ok(s) => s, Err(c) => return c };
                    let nm = format!("{}{}{}", prefix, suf, add_suf);
                    let f = if elide_empty {
                        None
                    } else {
                        match File::create(path::resolve(cwd, &nm)) {
                            Ok(f) => Some(f),
                            Err(e) => { crate::applets::err_io(io, "split", &nm, &e); return 1; }
                        }
                    };
                    names.push(nm);
                    outs.push(f);
                }
                let mut idx = 0usize;
                loop {
                    match read_record_ex(&mut rd, sep, &mut line_buf, false) {
                        Ok(None) => break,
                        Ok(Some(_)) => {
                            let slot = idx % n_chunks;
                            if outs[slot].is_none() {
                                match File::create(path::resolve(cwd, &names[slot])) {
                                    Ok(f) => outs[slot] = Some(f),
                                    Err(e) => { crate::applets::err_io(io, "split", &names[slot], &e); return 1; }
                                }
                            }
                            if let Err(e) = outs[slot].as_mut().unwrap().write_all(&line_buf) {
                                crate::applets::err_io(io, "split", &names[slot], &e);
                                return 1;
                            }
                            idx += 1;
                        }
                        Err(e) => { crate::applets::err_io(io, "split", inp, &e); return 1; }
                    }
                }
                return 0;
            }
            ChunkMode::Bytes(n_chunks, pick) => {
                let data = match read_all_input(inp, io, cwd, "split") { Ok(d) => d, Err(()) => return 1 };
                let total = data.len();
                let base_sz = if total == 0 { 0 } else { (total / n_chunks).max(1) };
                let range_for = |k: usize| -> (usize, usize) {
                    let s = ((k - 1).saturating_mul(base_sz)).min(total);
                    let e = if k == n_chunks { total } else { (k.saturating_mul(base_sz)).min(total) };
                    (s, e)
                };
                if let Some(k) = pick {
                    let (s, e) = range_for(k);
                    let Some(mut out) = out_writer(io) else { return 1 };
                    if let Err(err) = out.write_all(&data[s..e]) { return finish_w(Err(err), 0); }
                    return finish_w(out.flush(), 0);
                }
                for k in 1..=n_chunks {
                    let (s, e) = range_for(k);
                    if elide_empty && s == e {
                        continue;
                    }
                    let suf = match next_suf() { Ok(s) => s, Err(c) => return c };
                    cur_name = format!("{}{}{}", prefix, suf, add_suf);
                    let mut f = match File::create(path::resolve(cwd, &cur_name)) {
                        Ok(f) => f,
                        Err(e) => { crate::applets::err_io(io, "split", &cur_name, &e); return 1; }
                    };
                    if let Err(err) = f.write_all(&data[s..e]) { crate::applets::err_io(io, "split", &cur_name, &err); return 1; }
                }
                return 0;
            }
            ChunkMode::Lines(n_chunks, pick) => {
                let data = match read_all_input(inp, io, cwd, "split") { Ok(d) => d, Err(()) => return 1 };
                let total = data.len();
                let base_sz = if total == 0 { 0 } else { (total / n_chunks).max(1) };
                let mut pos = 0usize;
                let mut out_stdout = if pick.is_some() { out_writer(io) } else { None };
                if pick.is_some() && out_stdout.is_none() { return 1; }
                for k in 1..=n_chunks {
                    let target_end = if k == n_chunks { total } else { (k.saturating_mul(base_sz)).min(total) };
                    let start = pos;
                    while pos < target_end && pos < total {
                        if let Some(rel) = memchr::memchr(sep, &data[pos..]) {
                            pos += rel + 1;
                        } else {
                            pos = total;
                        }
                    }
                    let slice = &data[start..pos];
                    if let Some(pk) = pick {
                        if k == pk {
                            let out = out_stdout.as_mut().unwrap();
                            if let Err(err) = out.write_all(slice) { return finish_w(Err(err), 0); }
                            return finish_w(out.flush(), 0);
                        }
                    } else if elide_empty && slice.is_empty() {
                        continue;
                    } else {
                        let suf = match next_suf() { Ok(s) => s, Err(c) => return c };
                        cur_name = format!("{}{}{}", prefix, suf, add_suf);
                        let mut f = match File::create(path::resolve(cwd, &cur_name)) {
                            Ok(f) => f,
                            Err(e) => { crate::applets::err_io(io, "split", &cur_name, &e); return 1; }
                        };
                        if let Err(err) = f.write_all(slice) { crate::applets::err_io(io, "split", &cur_name, &err); return 1; }
                    }
                }
                return 0;
            }
        }
    }

    let mut open_part = |cur_name: &mut String| -> Result<File, i32> {
        let suf = next_suf()?;
        *cur_name = format!("{}{}{}", prefix, suf, add_suf);
        let p = path::resolve(cwd, cur_name);
        File::create(&p).map_err(|e| { crate::applets::err_io(io, "split", cur_name, &e); 1 })
    };

    let in_file = match open_in_file(inp, io, cwd, "split") { Ok(f) => f, Err(()) => return 1 };
    let mut rd = BufReader::with_capacity(64 * 1024, in_file.as_file());
    if let Some(bp) = bytes_per {
        let mut cur_out: Option<File> = None;
        let mut rem_in_part = 0usize;
        loop {
            let buf = match rd.fill_buf() {
                Ok(b) if b.is_empty() => break,
                Ok(b) => b,
                Err(e) => { crate::applets::err_io(io, "split", inp, &e); return 1; }
            };
            let n = buf.len();
            let mut pos = 0usize;
            while pos < n {
                if cur_out.is_none() {
                    cur_out = Some(match open_part(&mut cur_name) { Ok(f) => f, Err(c) => return c });
                    rem_in_part = bp;
                }
                let take = (n - pos).min(rem_in_part);
                if let Err(e) = cur_out.as_mut().unwrap().write_all(&buf[pos..pos + take]) {
                    crate::applets::err_io(io, "split", &cur_name, &e);
                    return 1;
                }
                pos += take;
                rem_in_part -= take;
                if rem_in_part == 0 {
                    cur_out = None;
                }
            }
            rd.consume(n);
        }
    } else if let Some(lb) = line_bytes {
        let mut cur_out: Option<File> = None;
        let mut cur_bytes = 0usize;
        let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
        loop {
            match read_record_ex(&mut rd, sep, &mut line_buf, false) {
                Ok(None) => break,
                Ok(Some(_)) => {
                    if line_buf.len() <= lb {
                        if cur_out.is_some() && cur_bytes + line_buf.len() > lb {
                            cur_out = None;
                            cur_bytes = 0;
                        }
                        if cur_out.is_none() {
                            cur_out = Some(match open_part(&mut cur_name) { Ok(f) => f, Err(c) => return c });
                            cur_bytes = 0;
                        }
                        if let Err(e) = cur_out.as_mut().unwrap().write_all(&line_buf) {
                            crate::applets::err_io(io, "split", &cur_name, &e);
                            return 1;
                        }
                        cur_bytes += line_buf.len();
                        if cur_bytes == lb {
                            cur_out = None;
                            cur_bytes = 0;
                        }
                    } else {
                        if cur_out.is_some() {
                            cur_out = None;
                            cur_bytes = 0;
                        }
                        let mut pos = 0usize;
                        while pos < line_buf.len() {
                            let take = (line_buf.len() - pos).min(lb);
                            let mut f = match open_part(&mut cur_name) { Ok(f) => f, Err(c) => return c };
                            if let Err(e) = f.write_all(&line_buf[pos..pos + take]) {
                                crate::applets::err_io(io, "split", &cur_name, &e);
                                return 1;
                            }
                            pos += take;
                            if pos == line_buf.len() && take < lb {
                                cur_out = Some(f);
                                cur_bytes = take;
                            }
                        }
                    }
                }
                Err(e) => { crate::applets::err_io(io, "split", inp, &e); return 1; }
            }
        }
    } else {
        let lp = lines_per.unwrap_or(1000).max(1);
        let mut cur_out: Option<File> = None;
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut rbuf = vec![0u8; 256 * 1024];
        let mut lines_in_part = 0usize;
        let mut raw_in = in_file.as_file();
        loop {
            let n = match raw_in.read(&mut rbuf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => { crate::applets::err_io(io, "split", inp, &e); return 1; }
            };
            let buf = &rbuf[..n];
            let mut pos = 0usize;
            for nl in memchr::memchr_iter(sep, buf) {
                lines_in_part += 1;
                if lines_in_part == lp {
                    if cur_out.is_none() {
                        cur_out = Some(match open_part(&mut cur_name) { Ok(f) => f, Err(c) => return c });
                    }
                    let f = cur_out.as_mut().unwrap();
                    if !out_buf.is_empty() {
                        if let Err(e) = f.write_all(&out_buf) { crate::applets::err_io(io, "split", &cur_name, &e); return 1; }
                        out_buf.clear();
                    }
                    if let Err(e) = f.write_all(&buf[pos..=nl]) { crate::applets::err_io(io, "split", &cur_name, &e); return 1; }
                    cur_out = None;
                    lines_in_part = 0;
                    pos = nl + 1;
                }
            }
            if pos < n {
                if cur_out.is_none() {
                    cur_out = Some(match open_part(&mut cur_name) { Ok(f) => f, Err(c) => return c });
                }
                let tail = &buf[pos..n];
                if out_buf.is_empty() && tail.len() >= 128 * 1024 {
                    if let Err(e) = cur_out.as_mut().unwrap().write_all(tail) {
                        crate::applets::err_io(io, "split", &cur_name, &e);
                        return 1;
                    }
                } else {
                    out_buf.extend_from_slice(tail);
                    if out_buf.len() >= 256 * 1024 {
                        if let Err(e) = cur_out.as_mut().unwrap().write_all(&out_buf) {
                            crate::applets::err_io(io, "split", &cur_name, &e);
                            return 1;
                        }
                        out_buf.clear();
                    }
                }
            }
        }
        if !out_buf.is_empty() {
            if let Some(f) = cur_out.as_mut() {
                if let Err(e) = f.write_all(&out_buf) {
                    crate::applets::err_io(io, "split", &cur_name, &e);
                    return 1;
                }
            }
        }
    }
    0
}

// ========================================================================= shuf

#[inline(never)]
pub fn shuf(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut echo_mode, mut repeat, mut zero) = (false, false, false);
    let mut range: Option<(u64, u64)> = None;
    let mut head_count: Option<usize> = None;
    let mut out_file: Option<String> = None;
    let mut rand_src: Option<String> = None;
    let mut rest = Vec::new();
    let mut done = false;
    let mut i = 0;

    let parse_count = |v: &str, head_count: &mut Option<usize>| -> Result<(), String> {
        let t = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if t.starts_with('+') {
            return Err(format!("invalid line count: '{}'", v));
        }
        let n = t.parse::<usize>().map_err(|_| format!("invalid line count: '{}'", v))?;
        *head_count = Some(head_count.map_or(n, |prev| prev.min(n)));
        Ok(())
    };
    let parse_range = |v: &str| -> Result<(u64, u64), String> {
        let (lo_s, hi_s) = v.split_once('-').ok_or_else(|| format!("invalid input range: '{}'", v))?;
        let lo = lo_s.parse::<u64>().map_err(|_| format!("invalid input range: '{}'", v))?;
        let hi = hi_s.parse::<u64>().map_err(|_| format!("invalid input range: '{}'", v))?;
        if hi < lo {
            return Err(format!("invalid input range: '{}'", v));
        }
        Ok((lo, hi))
    };

    const SHUF_LONG: &[&str] = &[
        "--echo", "--repeat", "--zero-terminated", "--head-count", "--input-range", "--output", "--random-source",
    ];
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a.starts_with("--") {
                match match_long_opt(a, SHUF_LONG) {
                    Some(("--echo", None)) => echo_mode = true,
                    Some(("--repeat", None)) => repeat = true,
                    Some(("--zero-terminated", None)) => zero = true,
                    Some(("--head-count", inline)) => {
                        let v = match inline {
                            Some(x) => x,
                            None => {
                                if i + 1 >= args.len() { io.err("shuf: option '--head-count' requires an argument\n"); return 1; }
                                i += 1;
                                args[i].as_str()
                            }
                        };
                        if let Err(e) = parse_count(v, &mut head_count) { crate::applets::err_msg(io, "shuf", &(e)); return 1; }
                    }
                    Some(("--input-range", inline)) => {
                        let v = match inline {
                            Some(x) => x,
                            None => {
                                if i + 1 >= args.len() { io.err("shuf: option '--input-range' requires an argument\n"); return 1; }
                                i += 1;
                                args[i].as_str()
                            }
                        };
                        if range.is_some() { io.err("shuf: multiple -i options specified\n"); return 1; }
                        match parse_range(v) {
                            Ok(r) => range = Some(r),
                            Err(e) => { crate::applets::err_msg(io, "shuf", &(e)); return 1; }
                        }
                    }
                    Some(("--output", inline)) => {
                        let v = match inline {
                            Some(x) => x.to_string(),
                            None => {
                                if i + 1 >= args.len() { io.err("shuf: option '--output' requires an argument\n"); return 1; }
                                i += 1;
                                args[i].clone()
                            }
                        };
                        if out_file.is_some() { io.err("shuf: multiple output files specified\n"); return 1; }
                        out_file = Some(v);
                    }
                    Some(("--random-source", inline)) => {
                        let v = match inline {
                            Some(x) => x.to_string(),
                            None => {
                                if i + 1 >= args.len() { io.err("shuf: option '--random-source' requires an argument\n"); return 1; }
                                i += 1;
                                args[i].clone()
                            }
                        };
                        if rand_src.as_ref().is_some_and(|prev| prev != &v) {
                            io.err("shuf: multiple random sources specified\n");
                            return 1;
                        }
                        rand_src = Some(v);
                    }
                    _ => {
                        crate::applets::err_unrec_opt(io, "shuf", a);
                        return 1;
                    }
                }
            } else {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'e' => echo_mode = true,
                        b'r' => repeat = true,
                        b'z' => zero = true,
                        b'n' => {
                            let v = if k + 1 < bs.len() {
                                &a[k + 1..]
                            } else if i + 1 < args.len() {
                                i += 1;
                                args[i].as_str()
                            } else {
                                io.err("shuf: option requires an argument -- 'n'\n");
                                return 1;
                            };
                            if let Err(e) = parse_count(v, &mut head_count) { crate::applets::err_msg(io, "shuf", &(e)); return 1; }
                            break;
                        }
                        b'i' => {
                            let v = if k + 1 < bs.len() {
                                &a[k + 1..]
                            } else if i + 1 < args.len() {
                                i += 1;
                                args[i].as_str()
                            } else {
                                io.err("shuf: option requires an argument -- 'i'\n");
                                return 1;
                            };
                            if range.is_some() { io.err("shuf: multiple -i options specified\n"); return 1; }
                            match parse_range(v) {
                                Ok(r) => range = Some(r),
                                Err(e) => { crate::applets::err_msg(io, "shuf", &(e)); return 1; }
                            }
                            break;
                        }
                        b'o' => {
                            let v = if k + 1 < bs.len() {
                                a[k + 1..].to_string()
                            } else if i + 1 < args.len() {
                                i += 1;
                                args[i].clone()
                            } else {
                                io.err("shuf: option requires an argument -- 'o'\n");
                                return 1;
                            };
                            if out_file.is_some() { io.err("shuf: multiple output files specified\n"); return 1; }
                            out_file = Some(v);
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "shuf", c as char); return 1; }
                    }
                    k += 1;
                }
            }
        } else {
            rest.push(a.to_string());
        }
        i += 1;
    }

    if echo_mode && range.is_some() {
        io.err("shuf: cannot combine -e and -i options\n");
        return 1;
    }
    if range.is_some() && !rest.is_empty() {
        crate::applets::err_extra(io, "shuf", &(rest[0]));
        return 1;
    }
    if !echo_mode && range.is_none() && rest.len() > 1 {
        crate::applets::err_extra(io, "shuf", &(rest[1]));
        return 1;
    }

    let mut rand_bytes: Option<(Vec<u8>, usize)> = if let Some(ref rs) = rand_src {
        match input_file(rs, io, cwd) {
            Ok(mut f) => {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while buf.len() < 65536 {
                    match f.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => { crate::applets::err_io(io, "shuf", rs, &e); return 1; }
                    }
                }
                Some((buf, 0))
            }
            Err(e) => { crate::applets::err_io(io, "shuf", rs, &e); return 1; }
        }
    } else {
        None
    };

    let sep = if zero { 0u8 } else { b'\n' };

    let mut st: u64 = if let Some((ref buf, _)) = rand_bytes {
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in buf {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        if h == 0 { 0x9e3779b97f4a7c15 } else { h }
    } else {
        let s = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
            ^ ((std::process::id() as u64) << 32) ^ 0x9e3779b97f4a7c15;
        if s == 0 { 1 } else { s }
    };
    let mut next_rand = || -> Result<u64, ()> {
        if let Some((ref buf, ref mut pos)) = rand_bytes {
            if *pos >= buf.len() {
                if buf.is_empty() {
                    return Err(());
                }
                // Deterministic xorshift seeded from random-source bytes if exhausted past 64 KiB
                st ^= st << 13;
                st ^= st >> 7;
                st ^= st << 17;
                return Ok(st);
            }
            let take = (buf.len() - *pos).min(8);
            let mut raw = [0u8; 8];
            raw[..take].copy_from_slice(&buf[*pos..*pos + take]);
            *pos += take;
            return Ok(u64::from_le_bytes(raw));
        }
        st ^= st << 13;
        st ^= st >> 7;
        st ^= st << 17;
        Ok(st)
    };

    #[inline]
    fn push_u64_sep(out: &mut Vec<u8>, mut v: u64, sep: u8) {
        let mut tmp = [0u8; 21];
        let mut k = 20usize;
        tmp[k] = sep;
        if v == 0 {
            k -= 1;
            tmp[k] = b'0';
        } else {
            while v > 0 {
                k -= 1;
                tmp[k] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        }
        out.extend_from_slice(&tmp[k..]);
    }

    let mut out_bytes: Vec<u8>;
    if let Some((lo, hi)) = range {
        let span = (hi as u128 - lo as u128) + 1;
        let lim_u128 = match head_count {
            Some(n) => if repeat { n as u128 } else { (n as u128).min(span) },
            None => span,
        };
        let lim = lim_u128.min(usize::MAX as u128) as usize;
        out_bytes = Vec::with_capacity(lim.saturating_mul(12).min(64 * 1024 * 1024));
        if repeat {
            for _ in 0..lim {
                let Ok(rv) = next_rand() else {
                    io.errf(format_args!("shuf: {}: end of file\n", rand_src.as_deref().unwrap_or("")));
                    return 1;
                };
                let v = lo.wrapping_add(((rv as u128) % span) as u64);
                push_u64_sep(&mut out_bytes, v, sep);
            }
        } else if (lim as u128).saturating_mul(4) < span {
            // Sparse partial Fisher-Yates for small -n over a large -i range (O(n) time & memory).
            let mut swaps: rustc_hash::FxHashMap<u64, u64> =
                rustc_hash::FxHashMap::with_capacity_and_hasher(lim.saturating_mul(2), Default::default());
            for idx in 0..lim as u64 {
                let Ok(rv) = next_rand() else {
                    io.errf(format_args!("shuf: {}: end of file\n", rand_src.as_deref().unwrap_or("")));
                    return 1;
                };
                let rem = span - idx as u128;
                let j = idx + ((rv as u128) % rem) as u64;
                let vj = swaps.get(&j).copied().unwrap_or_else(|| lo.wrapping_add(j));
                let vi = swaps.get(&idx).copied().unwrap_or_else(|| lo.wrapping_add(idx));
                if j != idx {
                    swaps.insert(j, vi);
                }
                push_u64_sep(&mut out_bytes, vj, sep);
            }
        } else {
            let n = span as usize;
            let mut nums: Vec<u64> = (lo..=hi).collect();
            for idx in 0..lim {
                let Ok(rv) = next_rand() else {
                    io.errf(format_args!("shuf: {}: end of file\n", rand_src.as_deref().unwrap_or("")));
                    return 1;
                };
                let j = idx + ((rv as usize) % (n - idx));
                nums.swap(idx, j);
                push_u64_sep(&mut out_bytes, nums[idx], sep);
            }
        }
    } else {
        let owned_data: Vec<u8>;
        let mut items: Vec<&[u8]> = if echo_mode {
            owned_data = Vec::new();
            rest.iter().map(|s| s.as_bytes()).collect()
        } else {
            let inp = rest.first().map(|s| s.as_str()).unwrap_or("-");
            owned_data = match read_all_input(inp, io, cwd, "shuf") { Ok(d) => d, Err(()) => return 1 };
            split_records(&owned_data, sep)
        };
        if repeat {
            if items.is_empty() {
                if head_count != Some(0) {
                    io.err("shuf: no lines to repeat\n");
                    return 1;
                }
                out_bytes = Vec::new();
            } else {
                let lim = head_count.unwrap_or(items.len());
                let cap = if !owned_data.is_empty() && lim == items.len() {
                    owned_data.len() + 1
                } else {
                    lim.saturating_mul(24).min(64 * 1024 * 1024)
                };
                out_bytes = Vec::with_capacity(cap);
                for _ in 0..lim {
                    let Ok(rv) = next_rand() else {
                        io.errf(format_args!("shuf: {}: end of file\n", rand_src.as_deref().unwrap_or("")));
                        return 1;
                    };
                    let idx = (rv as usize) % items.len();
                    out_bytes.extend_from_slice(items[idx]);
                    out_bytes.push(sep);
                }
            }
        } else {
            let n = items.len();
            let lim = head_count.map_or(n, |k| k.min(n));
            let cap = if !owned_data.is_empty() && lim == n {
                owned_data.len() + 1
            } else {
                lim.saturating_mul(32).min(64 * 1024 * 1024)
            };
            out_bytes = Vec::with_capacity(cap);
            for idx in 0..lim {
                let Ok(rv) = next_rand() else {
                    io.errf(format_args!("shuf: {}: end of file\n", rand_src.as_deref().unwrap_or("")));
                    return 1;
                };
                let j = idx + ((rv as usize) % (n - idx));
                items.swap(idx, j);
                out_bytes.extend_from_slice(items[idx]);
                out_bytes.push(sep);
            }
        }
    }

    if let Some(of) = out_file {
        if let Some(fd) = dev_out_fd(&of) {
            let Some(fh) = io.fds[fd].as_deref() else { return 1 };
            let mut bw = BufWriter::with_capacity(64 * 1024, fh);
            return finish_w(bw.write_all(&out_bytes).and_then(|_| bw.flush()), 0);
        }
        let p = path::resolve(cwd, &of);
        if let Err(e) = std::fs::write(&p, &out_bytes) {
            crate::applets::err_io(io, "shuf", &of, &e);
            return 1;
        }
        return 0;
    }
    let Some(mut bw) = out_writer(io) else { return 1 };
    finish_w(bw.write_all(&out_bytes).and_then(|_| bw.flush()), 0)
}

// ========================================================================= base64

/// Zero-pipe / zero-thread in-memory `base64` for stdin-only `$(echo/printf ... | base64 ...)`.
/// Returns `None` on file operands or option errors (caller falls back to `base64`).
pub fn base64_in_mem(args: &[String], input: &[u8], io: &Io) -> Option<(Vec<u8>, i32)> {
    const ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut decode, mut ignore_garbage) = (false, false);
    let mut wrap = 76usize;
    let mut done = false;
    let mut i = 0usize;
    let parse_wrap = |v: &str| -> Option<usize> {
        let t = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let (neg, digits) = if let Some(r) = t.strip_prefix('+') {
            (false, r)
        } else if let Some(r) = t.strip_prefix('-') {
            (true, r)
        } else {
            (false, t)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = digits.parse::<usize>().ok()?;
        if neg && n != 0 { return None; }
        Some(n)
    };
    let mut seen_stdin = false;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--decode" { decode = true; }
            else if a == "--ignore-garbage" { ignore_garbage = true; }
            else if a == "--wrap" {
                i += 1;
                wrap = parse_wrap(args.get(i)?)?;
            } else if let Some(v) = a.strip_prefix("--wrap=") {
                wrap = parse_wrap(v)?;
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'd' | 'D' => decode = true,
                        'i' => ignore_garbage = true,
                        'w' => {
                            let v = if !chars.as_str().is_empty() {
                                chars.as_str()
                            } else {
                                i += 1;
                                args.get(i)?.as_str()
                            };
                            wrap = parse_wrap(v)?;
                            break;
                        }
                        _ => return None,
                    }
                }
            } else {
                return None;
            }
        } else if !done && a.starts_with('+') && a.len() > 1 {
            return None;
        } else if is_dev_stdin(a) && !seen_stdin {
            seen_stdin = true;
        } else {
            return None;
        }
        i += 1;
    }
    if !decode {
        let est = ((input.len() + 2) / 3) * 4 + if wrap > 0 { ((input.len() + 2) / 3) * 4 / wrap + 2 } else { 0 };
        let mut out = Vec::with_capacity(est);
        let mut col = 0usize;
        let push_ch = |b: u8, out: &mut Vec<u8>, col: &mut usize| {
            out.push(b);
            if wrap > 0 {
                *col += 1;
                if *col == wrap {
                    out.push(b'\n');
                    *col = 0;
                }
            }
        };
        let it = input.chunks_exact(3);
        let rem = it.remainder();
        for ch in it {
            let n = ((ch[0] as usize) << 16) | ((ch[1] as usize) << 8) | (ch[2] as usize);
            push_ch(ENC[(n >> 18) & 63], &mut out, &mut col);
            push_ch(ENC[(n >> 12) & 63], &mut out, &mut col);
            push_ch(ENC[(n >> 6) & 63], &mut out, &mut col);
            push_ch(ENC[n & 63], &mut out, &mut col);
        }
        if !rem.is_empty() {
            let b0 = rem[0] as usize;
            let b1 = if rem.len() > 1 { rem[1] as usize } else { 0 };
            let n = (b0 << 16) | (b1 << 8);
            push_ch(ENC[(n >> 18) & 63], &mut out, &mut col);
            push_ch(ENC[(n >> 12) & 63], &mut out, &mut col);
            push_ch(if rem.len() > 1 { ENC[(n >> 6) & 63] } else { b'=' }, &mut out, &mut col);
            push_ch(b'=', &mut out, &mut col);
        }
        if wrap > 0 && col > 0 {
            out.push(b'\n');
        }
        return Some((out, 0));
    }
    let mut dec_tbl = [255u8; 256];
    for (idx, &c) in ENC.iter().enumerate() { dec_tbl[c as usize] = idx as u8; }
    let mut out = Vec::with_capacity((input.len() / 4) * 3 + 4);
    let mut q = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad_need = 0u8;
    let mut invalid = false;
    for &b in input {
        if b == b'\n' { continue; }
        if pad_need > 0 {
            if b == b'=' {
                pad_need -= 1;
                if pad_need == 0 { qlen = 0; }
                continue;
            }
            if ignore_garbage && dec_tbl[b as usize] >= 64 { continue; }
            invalid = true;
            break;
        }
        if b == b'=' {
            if qlen == 2 {
                if (q[1] & 0x0f) != 0 { invalid = true; break; }
                pad_need = 1;
            } else if qlen == 3 {
                if (q[2] & 0x03) != 0 { invalid = true; break; }
                qlen = 0;
            } else {
                invalid = true;
                break;
            }
            continue;
        }
        let v = dec_tbl[b as usize];
        if v < 64 {
            q[qlen] = v;
            qlen += 1;
            match qlen {
                2 => out.push((q[0] << 2) | (q[1] >> 4)),
                3 => out.push((q[1] << 4) | (q[2] >> 2)),
                4 => { out.push((q[2] << 6) | q[3]); qlen = 0; }
                _ => {}
            }
        } else if !ignore_garbage {
            invalid = true;
            break;
        }
    }
    if !invalid && (qlen != 0 || pad_need != 0) {
        invalid = true;
    }
    if invalid {
        io.err("base64: invalid input\n");
        return Some((out, 1));
    }
    Some((out, 0))
}

/// AVX2 base64 encoder. Encodes 24 input bytes into 32 output bytes per
/// iteration, then finishes with scalar 3-byte groups.
///
/// With `raw_line == 0` the output is contiguous (no newlines) and the number
/// of input bytes consumed is a multiple of 3 (caller handles the <3 remainder).
/// With `raw_line > 0` (a multiple of 3), each complete line of `raw_line` bytes
/// is encoded to `raw_line / 3 * 4` characters followed by '\n'; the number of
/// bytes consumed is a multiple of `raw_line`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn base64_encode_avx2(src: &[u8], dst: &mut [u8], raw_line: usize) -> usize {
    use std::arch::x86_64::*;
    const ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    // Per 128-bit lane: reverse each 3-byte group into a big-endian 24-bit value in a dword.
    let shuf = _mm256_setr_epi8(
        2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1,
        2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1,
    );
    let mask6 = _mm256_set1_epi32(0x3f);
    let c25 = _mm256_set1_epi8(25);
    let c51 = _mm256_set1_epi8(51);
    let c61 = _mm256_set1_epi8(61);
    let off_upper = _mm256_set1_epi8(65);
    let off_lower = _mm256_set1_epi8(71);
    let off_digit = _mm256_set1_epi8(-4);
    let off_special = _mm256_set1_epi8(51);
    let mut i = 0usize;
    let mut o = 0usize;
    loop {
        let end = if raw_line == 0 { src.len() } else { i + raw_line };
        if raw_line != 0 && end > src.len() {
            break;
        }
        while i + 32 <= end {
            let lo = _mm_loadu_si128(src.as_ptr().add(i) as *const __m128i);
            let hi = _mm_loadu_si128(src.as_ptr().add(i + 12) as *const __m128i);
            let v = _mm256_inserti128_si256(_mm256_castsi128_si256(lo), hi, 1);
            let n = _mm256_shuffle_epi8(v, shuf);
            let d0 = _mm256_and_si256(_mm256_srli_epi32(n, 18), mask6);
            let d1 = _mm256_and_si256(_mm256_srli_epi32(n, 12), mask6);
            let d2 = _mm256_and_si256(_mm256_srli_epi32(n, 6), mask6);
            let d3 = _mm256_and_si256(n, mask6);
            let idx = _mm256_or_si256(
                _mm256_or_si256(d0, _mm256_slli_epi32(d1, 8)),
                _mm256_or_si256(_mm256_slli_epi32(d2, 16), _mm256_slli_epi32(d3, 24)),
            );
            // 0..25 -> 'A'+i, 26..51 -> 'a'+(i-26), 52..61 -> '0'+(i-52), 62 -> '+', 63 -> '/'
            let mut out = _mm256_add_epi8(idx, off_upper);
            let lower = _mm256_add_epi8(idx, off_lower);
            out = _mm256_blendv_epi8(out, lower, _mm256_cmpgt_epi8(idx, c25));
            let digit = _mm256_add_epi8(idx, off_digit);
            out = _mm256_blendv_epi8(out, digit, _mm256_cmpgt_epi8(idx, c51));
            // For 62/63: 4*i + 51 (mod 256) yields 43 ('+') and 47 ('/').
            let special = _mm256_add_epi8(_mm256_slli_epi16(idx, 2), off_special);
            out = _mm256_blendv_epi8(out, special, _mm256_cmpgt_epi8(idx, c61));
            _mm256_storeu_si256(dst.as_mut_ptr().add(o) as *mut __m256i, out);
            i += 24;
            o += 32;
        }
        while i + 3 <= end {
            let n = ((src[i] as usize) << 16) | ((src[i + 1] as usize) << 8) | (src[i + 2] as usize);
            dst[o] = ENC[(n >> 18) & 63];
            dst[o + 1] = ENC[(n >> 12) & 63];
            dst[o + 2] = ENC[(n >> 6) & 63];
            dst[o + 3] = ENC[n & 63];
            i += 3;
            o += 4;
        }
        if raw_line == 0 {
            break;
        }
        debug_assert_eq!(i, end);
        dst[o] = b'\n';
        o += 1;
    }
    i
}

/// AVX2 RFC 4648 base64 decoder (32 base64 bytes -> 24 raw bytes per iteration with exact
/// 256-byte nibble-table validation). Stops before any non-alphabet byte (`\n`, `=`, invalid).
/// Returns `(consumed_src_bytes, written_dst_bytes)`.
/// Caller must guarantee `dst.len() >= (src.len() / 4) * 3 + 32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn base64_decode_avx2(src: &[u8], dst: &mut [u8]) -> (usize, usize) {
    use std::arch::x86_64::*;
    let mask_0f = _mm256_set1_epi8(0x0f);
    let slash_v = _mm256_set1_epi8(b'/' as i8);
    // Validation tables: (lut_lo[lo] & lut_hi[hi]) != 0 iff byte is NOT in [A-Za-z0-9+/].
    // Bit 0 (0x01): hi in {0,1,8..15}
    // Bit 1 (0x02): hi == 2 && lo not in {11 ('+'), 15 ('/')}
    // Bit 2 (0x04): hi == 3 && lo >= 10
    // Bit 3 (0x08): hi in {4,6} && lo == 0
    // Bit 4 (0x10): hi in {5,7} && lo >= 11
    let lut_lo = _mm256_setr_epi8(
        0x01 | 0x02 | 0x08, // 0
        0x01 | 0x02,        // 1
        0x01 | 0x02,        // 2
        0x01 | 0x02,        // 3
        0x01 | 0x02,        // 4
        0x01 | 0x02,        // 5
        0x01 | 0x02,        // 6
        0x01 | 0x02,        // 7
        0x01 | 0x02,        // 8
        0x01 | 0x02,        // 9
        0x01 | 0x02 | 0x04, // 10
        0x01 | 0x04 | 0x10, // 11 ('+' = 0x2B valid for hi=2)
        0x01 | 0x02 | 0x04 | 0x10, // 12
        0x01 | 0x02 | 0x04 | 0x10, // 13
        0x01 | 0x02 | 0x04 | 0x10, // 14
        0x01 | 0x04 | 0x10, // 15 ('/' = 0x2F valid for hi=2)
        0x01 | 0x02 | 0x08,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02,
        0x01 | 0x02 | 0x04,
        0x01 | 0x04 | 0x10,
        0x01 | 0x02 | 0x04 | 0x10,
        0x01 | 0x02 | 0x04 | 0x10,
        0x01 | 0x02 | 0x04 | 0x10,
        0x01 | 0x04 | 0x10,
    );
    let lut_hi = _mm256_setr_epi8(
        0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x08, 0x10,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x08, 0x10,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    );
    // Offset table indexed by (hi + (v == '/' ? -1 : 0)):
    // 1 ('/'): +16, 2 ('+'): +19, 3 ('0'-'9'): +4, 4..5 ('A'-'Z'): -65, 6..7 ('a'-'z'): -71
    let lut_roll = _mm256_setr_epi8(
        0, 16, 19, 4, -65, -65, -71, -71, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 16, 19, 4, -65, -65, -71, -71, 0, 0, 0, 0, 0, 0, 0, 0,
    );
    let mult1 = _mm256_set1_epi32(0x0140_0140u32 as i32);
    let mult2 = _mm256_set1_epi32(0x0001_1000u32 as i32);
    let pack_shuf = _mm256_setr_epi8(
        2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1,
        2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1,
    );
    let mut i = 0usize;
    let mut o = 0usize;
    while i + 32 <= src.len() {
        let v = _mm256_loadu_si256(src.as_ptr().add(i) as *const __m256i);
        let lo = _mm256_and_si256(v, mask_0f);
        let hi = _mm256_and_si256(_mm256_srli_epi32(v, 4), mask_0f);
        let err = _mm256_and_si256(
            _mm256_shuffle_epi8(lut_lo, lo),
            _mm256_shuffle_epi8(lut_hi, hi),
        );
        if _mm256_testz_si256(err, err) == 0 {
            break;
        }
        let eq_slash = _mm256_cmpeq_epi8(v, slash_v);
        let roll_idx = _mm256_add_epi8(hi, eq_slash);
        let sextets = _mm256_add_epi8(v, _mm256_shuffle_epi8(lut_roll, roll_idx));
        let m1 = _mm256_maddubs_epi16(sextets, mult1);
        let m2 = _mm256_madd_epi16(m1, mult2);
        let packed = _mm256_shuffle_epi8(m2, pack_shuf);
        let lane0 = _mm256_castsi256_si128(packed);
        let lane1 = _mm256_extracti128_si256(packed, 1);
        _mm_storeu_si128(dst.as_mut_ptr().add(o) as *mut __m128i, lane0);
        _mm_storeu_si128(dst.as_mut_ptr().add(o + 12) as *mut __m128i, lane1);
        i += 32;
        o += 24;
    }
    (i, o)
}

#[inline(never)]
pub fn base64(args: &[String], io: &Io, cwd: &Path) -> i32 {
    const ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut decode, mut ignore_garbage) = (false, false);
    let mut wrap = 76usize;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    let parse_wrap = |v: &str| -> Result<usize, String> {
        let t = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let (neg, digits) = if let Some(r) = t.strip_prefix('+') {
            (false, r)
        } else if let Some(r) = t.strip_prefix('-') {
            (true, r)
        } else {
            (false, t)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("base64: invalid wrap size: '{}'\n", v));
        }
        let n = digits.parse::<usize>().map_err(|_| format!("base64: invalid wrap size: '{}'\n", v))?;
        if neg && n != 0 {
            return Err(format!("base64: invalid wrap size: '{}'\n", v));
        }
        Ok(n)
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "--decode" { decode = true; }
            else if a == "--ignore-garbage" { ignore_garbage = true; }
            else if a == "--wrap" {
                i += 1;
                let Some(v) = args.get(i) else {
                    io.err("base64: option '--wrap' requires an argument\n");
                    return 1;
                };
                match parse_wrap(v) {
                    Ok(w) => wrap = w,
                    Err(e) => { io.err(&e); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--wrap=") {
                match parse_wrap(v) {
                    Ok(w) => wrap = w,
                    Err(e) => { io.err(&e); return 1; }
                }
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'd' | 'D' => decode = true,
                        'i' => ignore_garbage = true,
                        'w' => {
                            let v = if !chars.as_str().is_empty() {
                                chars.as_str()
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => s.as_str(),
                                    None => { io.err("base64: option requires an argument -- 'w'\n"); return 1; }
                                }
                            };
                            match parse_wrap(v) {
                                Ok(w) => wrap = w,
                                Err(e) => { io.err(&e); return 1; }
                            }
                            break;
                        }
                        _ => { crate::applets::err_invalid_opt(io, "base64", c); return 1; }
                    }
                }
            } else { crate::applets::err_unrec_opt(io, "base64", a); return 1; }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.len() > 1 {
        crate::applets::err_extra(io, "base64", &(files[1]));
        return 1;
    }
    let inp = files.first().map(|s| s.as_str()).unwrap_or("-");
    if !decode {
        let mut rd = match open_reader(inp, io, cwd, "base64") {
            Ok(r) => r,
            Err(_) => return 1,
        };
        let mut out_fd = match io.fds[1].as_deref() { Some(f) => f, None => return 1 };
        let aligned_wrap = wrap > 0 && wrap % 4 == 0 && wrap <= 65536;
        let raw_line = if aligned_wrap { (wrap / 4) * 3 } else { 0 };
        let chunk_cap = if aligned_wrap {
            (180 * 1024 / raw_line).max(1) * raw_line
        } else {
            180 * 1024
        };
        let mut in_buf = vec![0u8; chunk_cap];
        let mut out_buf = if aligned_wrap {
            vec![0u8; (chunk_cap / raw_line) * (wrap + 1)]
        } else if wrap == 0 {
            vec![0u8; (chunk_cap / 3) * 4]
        } else {
            Vec::with_capacity((chunk_cap / 3) * 4 + (chunk_cap * 4) / (3 * wrap) + 4)
        };
        #[cfg(target_arch = "x86_64")]
        let has_avx2 = std::is_x86_feature_detected!("avx2");
        let enc_block = |src: &[u8], dst: &mut [u8]| -> usize {
            let mut consumed = 0usize;
            #[cfg(target_arch = "x86_64")]
            if has_avx2 && src.len() >= 32 {
                consumed = unsafe { base64_encode_avx2(src, dst, 0) };
            }
            let mut pos = (consumed / 3) * 4;
            let it = src[consumed..].chunks_exact(3);
            let rem = it.remainder();
            for ch in it {
                let n = ((ch[0] as usize) << 16) | ((ch[1] as usize) << 8) | (ch[2] as usize);
                let d = &mut dst[pos..pos + 4];
                d[0] = ENC[(n >> 18) & 63];
                d[1] = ENC[(n >> 12) & 63];
                d[2] = ENC[(n >> 6) & 63];
                d[3] = ENC[n & 63];
                pos += 4;
            }
            if !rem.is_empty() {
                let b0 = rem[0] as usize;
                let b1 = if rem.len() > 1 { rem[1] as usize } else { 0 };
                let n = (b0 << 16) | (b1 << 8);
                let d = &mut dst[pos..pos + 4];
                d[0] = ENC[(n >> 18) & 63];
                d[1] = ENC[(n >> 12) & 63];
                d[2] = if rem.len() > 1 { ENC[(n >> 6) & 63] } else { b'=' };
                d[3] = b'=';
                pos += 4;
            }
            pos
        };
        let mut col = 0usize;
        let mut eof = false;
        while !eof {
            let mut filled = 0usize;
            while filled < in_buf.len() {
                match rd.read(&mut in_buf[filled..]) {
                    Ok(0) => { eof = true; break; }
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => { crate::applets::err_io(io, "base64", inp, &e); return 1; }
                }
            }
            if filled == 0 { break; }
            let src = &in_buf[..filled];
            let written = if aligned_wrap {
                #[cfg(target_arch = "x86_64")]
                let consumed = if has_avx2 && src.len() >= raw_line {
                    unsafe { base64_encode_avx2(src, &mut out_buf, raw_line) }
                } else {
                    0
                };
                #[cfg(not(target_arch = "x86_64"))]
                let consumed = 0usize;
                if consumed > 0 {
                    let mut pos = (consumed / raw_line) * (wrap + 1);
                    let rest = &src[consumed..];
                    if !rest.is_empty() {
                        pos += enc_block(rest, &mut out_buf[pos..]);
                        out_buf[pos] = b'\n';
                        pos += 1;
                    }
                    pos
                } else {
                    let mut pos = 0usize;
                    for chunk in src.chunks(raw_line) {
                        pos += enc_block(chunk, &mut out_buf[pos..]);
                        out_buf[pos] = b'\n';
                        pos += 1;
                    }
                    pos
                }
            } else if wrap == 0 {
                enc_block(src, &mut out_buf)
            } else {
                out_buf.clear();
                let mut tmp = [0u8; 4];
                for ch in src.chunks(3) {
                    let k = enc_block(ch, &mut tmp);
                    for &b in &tmp[..k] {
                        out_buf.push(b);
                        col += 1;
                        if col == wrap {
                            out_buf.push(b'\n');
                            col = 0;
                        }
                    }
                }
                out_buf.len()
            };
            if let Err(e) = out_fd.write_all(&out_buf[..written]) {
                return finish_w(Err(e), 0);
            }
        }
        if !aligned_wrap && wrap > 0 && col > 0 {
            if let Err(e) = out_fd.write_all(b"\n") {
                return finish_w(Err(e), 0);
            }
        }
        return 0;
    }

    let in_file = match open_in_file(inp, io, cwd, "base64") { Ok(f) => f, Err(()) => return 1 };
    let Some(mut out_f) = io.fds[1].as_deref() else { return 1 };

    let mut dec_tbl = [255u8; 256];
    for (idx, &c) in ENC.iter().enumerate() { dec_tbl[c as usize] = idx as u8; }
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::is_x86_feature_detected!("avx2");
    let mut in_buf = vec![0u8; 256 * 1024];
    let mut decoded = vec![0u8; (256 * 1024 / 4) * 3 + 64];
    let mut q = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad_need = 0u8;
    let mut invalid = false;
    let mut fr = in_file.as_file();
    loop {
        let n = match fr.read(&mut in_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                crate::applets::err_io(io, "base64", inp, &e);
                return 1;
            }
        };
        let mut out_len = 0usize;
        let mut pos = 0usize;
        let buf = &in_buf[..n];
        while pos < n {
            // Fast AVX2 (32B->24B) + scalar 4-byte block decode loop when aligned (qlen == 0 && pad_need == 0).
            if qlen == 0 && pad_need == 0 {
                loop {
                    while pos < n && buf[pos] == b'\n' {
                        pos += 1;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if has_avx2 && pos + 32 <= n {
                        let (c_in, c_out) = unsafe { base64_decode_avx2(&buf[pos..n], &mut decoded[out_len..]) };
                        if c_in > 0 {
                            pos += c_in;
                            out_len += c_out;
                            continue;
                        }
                    }
                    let mut advanced = false;
                    while pos + 4 <= n {
                        let b0 = buf[pos];
                        if b0 == b'\n' {
                            pos += 1;
                            advanced = true;
                            break;
                        }
                        let v0 = dec_tbl[b0 as usize];
                        let v1 = dec_tbl[buf[pos + 1] as usize];
                        let v2 = dec_tbl[buf[pos + 2] as usize];
                        let v3 = dec_tbl[buf[pos + 3] as usize];
                        if (v0 | v1 | v2 | v3) < 64 {
                            decoded[out_len] = (v0 << 2) | (v1 >> 4);
                            decoded[out_len + 1] = (v1 << 4) | (v2 >> 2);
                            decoded[out_len + 2] = (v2 << 6) | v3;
                            out_len += 3;
                            pos += 4;
                        } else {
                            break;
                        }
                    }
                    if !advanced {
                        break;
                    }
                }
                if pos >= n {
                    break;
                }
            }
            let b = buf[pos];
            pos += 1;
            if b == b'\n' { continue; }
            if pad_need > 0 {
                if b == b'=' {
                    pad_need -= 1;
                    if pad_need == 0 { qlen = 0; }
                    continue;
                }
                if ignore_garbage && dec_tbl[b as usize] >= 64 { continue; }
                invalid = true;
                break;
            }
            if b == b'=' {
                if qlen == 2 {
                    if (q[1] & 0x0f) != 0 {
                        invalid = true;
                        break;
                    }
                    pad_need = 1;
                } else if qlen == 3 {
                    if (q[2] & 0x03) != 0 {
                        invalid = true;
                        break;
                    }
                    qlen = 0;
                } else {
                    invalid = true;
                    break;
                }
                continue;
            }
            let v = dec_tbl[b as usize];
            if v < 64 {
                q[qlen] = v;
                qlen += 1;
                match qlen {
                    2 => { decoded[out_len] = (q[0] << 2) | (q[1] >> 4); out_len += 1; }
                    3 => { decoded[out_len] = (q[1] << 4) | (q[2] >> 2); out_len += 1; }
                    4 => { decoded[out_len] = (q[2] << 6) | q[3]; out_len += 1; qlen = 0; }
                    _ => {}
                }
            } else if !ignore_garbage {
                invalid = true;
                break;
            }
        }
        if out_len > 0 {
            if let Err(e) = out_f.write_all(&decoded[..out_len]) {
                return finish_w(Err(e), if invalid { 1 } else { 0 });
            }
        }
        if invalid {
            break;
        }
    }
    if !invalid && (qlen != 0 || pad_need != 0) {
        invalid = true;
    }
    if invalid {
        io.err("base64: invalid input\n");
        return 1;
    }
    0
}

// ========================================================================= od

fn parse_od_offset(s: &str) -> Option<u64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let s = s.strip_prefix('+').unwrap_or(s);
    if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
        return None;
    }
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(h, 16).ok();
    }
    if s.len() > 1 && s.starts_with('0') && s.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return u64::from_str_radix(&s[1..], 8).ok();
    }
    parse_size_u64(s)
}

fn od_named_char(b: u8) -> &'static str {
    const NAMES: [&str; 33] = [
        "nul", "soh", "stx", "etx", "eot", "enq", "ack", "bel",
        "bs", "ht", "nl", "vt", "ff", "cr", "so", "si",
        "dle", "dc1", "dc2", "dc3", "dc4", "nak", "syn", "etb",
        "can", "em", "sub", "esc", "fs", "gs", "rs", "us", "sp",
    ];
    let c = b & 0x7f;
    if c <= 32 { NAMES[c as usize] } else if c == 127 { "del" } else { "" }
}

fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 { let t = b; b = a % b; a = t; }
    a.max(1)
}

fn lcm_usize(a: usize, b: usize) -> usize {
    a / gcd_usize(a, b) * b
}

#[inline(never)]
fn od_fmt_float(fv: f64, f32_bits: Option<u32>) -> String {
    if fv.is_nan() { return if fv.is_sign_negative() { "-nan" } else { "nan" }.into(); }
    if fv.is_infinite() { return if fv.is_sign_negative() { "-inf" } else { "inf" }.into(); }
    if fv == 0.0 { return if fv.is_sign_negative() { "-0" } else { "0" }.into(); }
    let neg = fv.is_sign_negative();
    let abs = fv.abs();
    let max_p = if f32_bits.is_some() { 9 } else { 17 };
    for p in 1..=max_p {
        let mut s = crate::builtins::c_general(abs, p, false, false);
        if neg { s.insert(0, '-'); }
        if let Ok(x) = s.parse::<f64>() {
            let matched = match f32_bits {
                Some(b) => (x as f32).to_bits() == b,
                None => x.to_bits() == fv.to_bits(),
            };
            if matched { return s; }
        }
    }
    let mut s = crate::builtins::c_general(abs, max_p, false, false);
    if neg { s.insert(0, '-'); }
    s
}

#[inline(never)]
pub fn od(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut addr_radix = 'o'; // o, d, x, n
    let mut fmts: Vec<(char, usize, bool)> = Vec::new(); // (type: c, a, x, o, u, d, f; size bytes; z ascii trailer)
    let mut limit: Option<u64> = None;
    let mut skip: u64 = 0;
    let mut width: usize = 16;
    let mut width_explicit = false;
    let mut verbose = false;
    let mut big_endian = false;
    let mut strings_min: Option<usize> = None;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    let parse_type = |s: &str, fmts: &mut Vec<(char, usize, bool)>| -> Result<(), String> {
        let cs: Vec<char> = s.chars().collect();
        if cs.is_empty() {
            return Err(format!("od: invalid type string '{}'\n", s));
        }
        let mut k = 0;
        while k < cs.len() {
            let t = cs[k];
            k += 1;
            let sz = match t {
                'a' | 'c' => 1,
                'd' | 'o' | 'u' | 'x' => {
                    let s_sz = if k < cs.len() && cs[k].is_ascii_digit() {
                        let st = k;
                        while k < cs.len() && cs[k].is_ascii_digit() { k += 1; }
                        cs[st..k].iter().collect::<String>().parse::<usize>().unwrap_or(0)
                    } else if k < cs.len() && matches!(cs[k], 'C' | 'S' | 'I' | 'L') {
                        let v = match cs[k] { 'C' => 1, 'S' => 2, 'I' => 4, _ => 8 };
                        k += 1;
                        v
                    } else {
                        4
                    };
                    if !matches!(s_sz, 1 | 2 | 4 | 8) {
                        return Err(format!("od: invalid type string '{}';\nthis system doesn't provide a {}-byte integral type\n", s, s_sz));
                    }
                    s_sz
                }
                'f' => {
                    let s_sz = if k < cs.len() && cs[k].is_ascii_digit() {
                        let st = k;
                        while k < cs.len() && cs[k].is_ascii_digit() { k += 1; }
                        cs[st..k].iter().collect::<String>().parse::<usize>().unwrap_or(0)
                    } else if k < cs.len() && matches!(cs[k], 'F' | 'D' | 'L') {
                        let v = match cs[k] { 'F' => 4, _ => 8 };
                        k += 1;
                        v
                    } else {
                        8
                    };
                    if !matches!(s_sz, 4 | 8) {
                        return Err(format!("od: invalid type string '{}';\nthis system doesn't provide a {}-byte floating point type\n", s, s_sz));
                    }
                    s_sz
                }
                _ => return Err(format!("od: invalid type string '{}'\n", s)),
            };
            let z = if k < cs.len() && cs[k] == 'z' { k += 1; true } else { false };
            fmts.push((t, sz, z));
        }
        Ok(())
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a != "-" {
            if a == "-v" || a == "--output-duplicates" { verbose = true; }
            else if a == "--endian=big" { big_endian = true; }
            else if a == "--endian=little" { big_endian = false; }
            else if a == "--endian" {
                i += 1;
                match args.get(i).map(|s| s.as_str()) {
                    Some("big") => big_endian = true,
                    Some("little") => big_endian = false,
                    Some(v) => { crate::applets::err_arg_for(io, "od", &(v), "--endian"); return 1; }
                    None => { io.err("od: option '--endian' requires an argument\n"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--endian=") {
                crate::applets::err_arg_for(io, "od", &(v), "--endian");
                return 1;
            } else if a == "--strings" {
                strings_min = Some(3);
            } else if let Some(v) = a.strip_prefix("--strings=") {
                match parse_od_offset(v) {
                    Some(n) => strings_min = Some(n as usize),
                    None => { crate::applets::err_val(io, "od", "invalid -S argument", &(v)); return 1; }
                }
            } else if let Some(v) = if a == "-S" { i += 1; Some(args.get(i).map(|s| s.as_str()).unwrap_or("")) } else { a.strip_prefix("-S") } {
                match parse_od_offset(v) {
                    Some(n) => strings_min = Some(n as usize),
                    None => { crate::applets::err_val(io, "od", "invalid -S argument", &(v)); return 1; }
                }
            } else if a == "-c" { fmts.push(('c', 1, false)); }
            else if a == "-b" { fmts.push(('o', 1, false)); }
            else if a == "-x" || a == "-h" { fmts.push(('x', 2, false)); }
            else if a == "-H" || a == "-X" { fmts.push(('x', 4, false)); }
            else if a == "-o" { fmts.push(('o', 2, false)); }
            else if a == "-O" { fmts.push(('o', 4, false)); }
            else if a == "-d" { fmts.push(('u', 2, false)); }
            else if a == "-D" { fmts.push(('u', 4, false)); }
            else if a == "-s" { fmts.push(('d', 2, false)); }
            else if a == "-i" { fmts.push(('d', 4, false)); }
            else if a == "-l" || a == "-I" || a == "-L" { fmts.push(('d', 8, false)); }
            else if a == "-f" { fmts.push(('f', 4, false)); }
            else if a == "-F" { fmts.push(('f', 8, false)); }
            else if a == "-a" { fmts.push(('a', 1, false)); }
            else if let Some(v) = if a == "-A" || a == "--address-radix" { i += 1; Some(args.get(i).map(|s| s.as_str()).unwrap_or("")) } else { a.strip_prefix("--address-radix=").or_else(|| a.strip_prefix("-A")) } {
                match if v.len() == 1 { v.chars().next() } else { None } {
                    Some(c @ ('d' | 'o' | 'x' | 'n')) => addr_radix = c,
                    _ => { crate::applets::err_val(io, "od", "invalid output address radix", &(v)); return 1; }
                }
            } else if a == "-t" || a == "--format" {
                i += 1;
                match args.get(i) {
                    Some(v) => { if let Err(e) = parse_type(v, &mut fmts) { io.err(&e); return 1; } }
                    None => { io.err("od: option requires an argument -- 't'\n"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--format=").or_else(|| a.strip_prefix("-t")) {
                if let Err(e) = parse_type(v, &mut fmts) { io.err(&e); return 1; }
            } else if let Some(v) = if a == "-N" || a == "--read-bytes" { i += 1; Some(args.get(i).map(|s| s.as_str()).unwrap_or("")) } else { a.strip_prefix("--read-bytes=").or_else(|| a.strip_prefix("-N")) } {
                match parse_od_offset(v) {
                    Some(x) => limit = Some(x),
                    None => { crate::applets::err_val(io, "od", "invalid -N argument", &(v)); return 1; }
                }
            } else if let Some(v) = if a == "-j" || a == "--skip-bytes" { i += 1; Some(args.get(i).map(|s| s.as_str()).unwrap_or("")) } else { a.strip_prefix("--skip-bytes=").or_else(|| a.strip_prefix("-j")) } {
                match parse_od_offset(v) {
                    Some(x) => skip = x,
                    None => { crate::applets::err_val(io, "od", "invalid -j argument", &(v)); return 1; }
                }
            } else if a == "--width" || a == "-w" {
                width = 32;
                width_explicit = true;
            } else if let Some(v) = a.strip_prefix("--width=").or_else(|| a.strip_prefix("-w")) {
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => { width = n; width_explicit = true; }
                    _ => { crate::applets::err_val(io, "od", "invalid width", &(v)); return 1; }
                }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1usize;
                while k < bs.len() {
                    let take = |i: &mut usize, k: usize| -> Option<&str> {
                        if k + 1 < bs.len() {
                            Some(&a[k + 1..])
                        } else {
                            *i += 1;
                            args.get(*i).map(|s| s.as_str())
                        }
                    };
                    match bs[k] {
                        b'c' => fmts.push(('c', 1, false)),
                        b'b' => fmts.push(('o', 1, false)),
                        b'x' | b'h' => fmts.push(('x', 2, false)),
                        b'H' | b'X' => fmts.push(('x', 4, false)),
                        b'o' => fmts.push(('o', 2, false)),
                        b'O' => fmts.push(('o', 4, false)),
                        b'd' => fmts.push(('u', 2, false)),
                        b'D' => fmts.push(('u', 4, false)),
                        b's' => fmts.push(('d', 2, false)),
                        b'i' => fmts.push(('d', 4, false)),
                        b'l' | b'I' | b'L' => fmts.push(('d', 8, false)),
                        b'f' => fmts.push(('f', 4, false)),
                        b'F' => fmts.push(('f', 8, false)),
                        b'a' => fmts.push(('a', 1, false)),
                        b'v' => verbose = true,
                        b'A' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("od: option requires an argument -- 'A'\n");
                                return 1;
                            };
                            match if v.len() == 1 { v.chars().next() } else { None } {
                                Some(c @ ('d' | 'o' | 'x' | 'n')) => addr_radix = c,
                                _ => { crate::applets::err_val(io, "od", "invalid output address radix", &(v)); return 1; }
                            }
                            break;
                        }
                        b't' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("od: option requires an argument -- 't'\n");
                                return 1;
                            };
                            if let Err(e) = parse_type(v, &mut fmts) { io.err(&e); return 1; }
                            break;
                        }
                        b'N' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("od: option requires an argument -- 'N'\n");
                                return 1;
                            };
                            match parse_od_offset(v) {
                                Some(x) => limit = Some(x),
                                None => { crate::applets::err_val(io, "od", "invalid -N argument", &(v)); return 1; }
                            }
                            break;
                        }
                        b'j' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("od: option requires an argument -- 'j'\n");
                                return 1;
                            };
                            match parse_od_offset(v) {
                                Some(x) => skip = x,
                                None => { crate::applets::err_val(io, "od", "invalid -j argument", &(v)); return 1; }
                            }
                            break;
                        }
                        b'S' => {
                            let Some(v) = take(&mut i, k) else {
                                io.err("od: option requires an argument -- 'S'\n");
                                return 1;
                            };
                            match parse_od_offset(v) {
                                Some(n) => strings_min = Some(n as usize),
                                None => { crate::applets::err_val(io, "od", "invalid -S argument", &(v)); return 1; }
                            }
                            break;
                        }
                        b'w' => {
                            if k + 1 < bs.len() {
                                let v = &a[k + 1..];
                                match v.parse::<usize>() {
                                    Ok(n) if n > 0 => { width = n; width_explicit = true; }
                                    _ => { crate::applets::err_val(io, "od", "invalid width", &(v)); return 1; }
                                }
                            } else {
                                width = 32;
                                width_explicit = true;
                            }
                            break;
                        }
                        c => { crate::applets::err_invalid_opt(io, "od", c as char); return 1; }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "od", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if strings_min.is_some() && !fmts.is_empty() {
        io.err("od: no type may be specified when dumping strings\n");
        return 1;
    }
    if fmts.is_empty() && strings_min.is_none() { fmts.push(('o', 2, false)); }
    if files.is_empty() { files.push("-".into()); }

    let lcm_sz = fmts.iter().map(|&(_, s, _)| s.max(1)).fold(1usize, lcm_usize);
    if width_explicit && width % lcm_sz != 0 {
        io.errf(format_args!("od: warning: invalid width {}; using {} instead\n", width, lcm_sz));
        width = lcm_sz;
    }

    // Stream across combined input operands without buffering entire files in RAM.
    let mut st = 0;
    let mut opened_any = false;
    let mut file_idx = 0usize;
    let mut cur_file: Option<InFile<'_>> = None;
    let mut rbuf = vec![0u8; 64 * 1024];
    let mut rpos = 0usize;
    let mut rlen = 0usize;

    fn od_open_next<'a>(
        files: &[String], file_idx: &mut usize, cur_file: &mut Option<InFile<'a>>,
        st: &mut i32, opened_any: &mut bool, io: &'a Io, cwd: &Path,
    ) -> bool {
        while *file_idx < files.len() {
            let f = &files[*file_idx];
            *file_idx += 1;
            match open_in_file(f, io, cwd, "od") {
                Ok(inf) => {
                    *opened_any = true;
                    *cur_file = Some(inf);
                    return true;
                }
                Err(()) => *st = 1,
            }
        }
        false
    }

    // Skip `skip` bytes across combined inputs (seeking on regular files when possible).
    let mut skipped = 0u64;
    while skipped < skip {
        if cur_file.is_none() && !od_open_next(&files, &mut file_idx, &mut cur_file, &mut st, &mut opened_any, io, cwd) {
            break;
        }
        let rem = skip - skipped;
        let f_ref = cur_file.as_ref().unwrap().as_file();
        if let Some((cur, len)) = is_seekable_file(f_ref) {
            let avail = len.saturating_sub(cur);
            if avail <= rem {
                let mut fr = f_ref;
                let _ = fr.seek(SeekFrom::Start(len));
                skipped += avail;
                cur_file = None;
                continue;
            }
            let mut fr = f_ref;
            if fr.seek(SeekFrom::Start(cur + rem)).is_ok() {
                skipped = skip;
                break;
            }
        }
        let want = (rbuf.len() as u64).min(rem) as usize;
        let mut fr = f_ref;
        match fr.read(&mut rbuf[..want]) {
            Ok(0) => cur_file = None,
            Ok(n) => skipped += n as u64,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                crate::applets::err_io(io, "od", &files[file_idx - 1], &e);
                st = 1;
                cur_file = None;
            }
        }
    }
    if skipped < skip {
        io.err("od: cannot skip past end of combined input\n");
        return 1;
    }
    if cur_file.is_none() && file_idx == 0 {
        od_open_next(&files, &mut file_idx, &mut cur_file, &mut st, &mut opened_any, io, cwd);
    }

    let mut rem_limit = limit;
    fn od_refill<'a>(
        files: &[String], file_idx: &mut usize, cur_file: &mut Option<InFile<'a>>, st: &mut i32,
        opened_any: &mut bool,
        rbuf: &mut [u8], rpos: &mut usize, rlen: &mut usize, rem_limit: &mut Option<u64>,
        io: &'a Io, cwd: &Path,
    ) -> bool {
        *rpos = 0;
        *rlen = 0;
        loop {
            if let Some(0) = *rem_limit { return false; }
            if cur_file.is_none() && !od_open_next(files, file_idx, cur_file, st, opened_any, io, cwd) {
                return false;
            }
            let want = match *rem_limit {
                Some(rem) => (rbuf.len() as u64).min(rem) as usize,
                None => rbuf.len(),
            };
            let mut fr = cur_file.as_ref().unwrap().as_file();
            match fr.read(&mut rbuf[..want]) {
                Ok(0) => *cur_file = None,
                Ok(n) => {
                    *rlen = n;
                    if let Some(rem) = rem_limit.as_mut() { *rem -= n as u64; }
                    return true;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::applets::err_io(io, "od", &files[*file_idx - 1], &e);
                    *st = 1;
                    *cur_file = None;
                }
            }
        }
    }

    use std::fmt::Write as _;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    #[inline]
    fn push_od_hex(dst: &mut Vec<u8>, v: u64, digits: usize) {
        dst.push(b' ');
        for sh in (0..digits).rev() {
            dst.push(HEX[((v >> (sh * 4)) & 0xf) as usize]);
        }
    }
    #[inline]
    fn push_od_oct(dst: &mut Vec<u8>, v: u64, digits: usize) {
        dst.push(b' ');
        let mut buf = [b'0'; 24];
        let mut x = v;
        let mut i = digits;
        while i > 0 {
            i -= 1;
            buf[i] = b'0' + (x & 7) as u8;
            x >>= 3;
        }
        dst.extend_from_slice(&buf[..digits]);
    }
    #[inline]
    fn push_od_u64_w(dst: &mut Vec<u8>, v: u64, width: usize) {
        dst.push(b' ');
        let mut buf = [0u8; 24];
        let mut x = v;
        let mut p = buf.len();
        loop {
            p -= 1;
            buf[p] = b'0' + (x % 10) as u8;
            x /= 10;
            if x == 0 { break; }
        }
        let dlen = buf.len() - p;
        for _ in dlen..width { dst.push(b' '); }
        dst.extend_from_slice(&buf[p..]);
    }
    #[inline]
    fn push_od_i64_w(dst: &mut Vec<u8>, v: i64, width: usize) {
        dst.push(b' ');
        let mut buf = [0u8; 24];
        let s = fmt_i64(&mut buf, v);
        for _ in s.len()..width { dst.push(b' '); }
        dst.extend_from_slice(s);
    }
    let write_addr_bytes = |dst: &mut Vec<u8>, off: u64| match addr_radix {
        'n' => {}
        'd' => {
            let mut buf = [b'0'; 24];
            let mut x = off;
            let mut p = buf.len();
            loop {
                p -= 1;
                buf[p] = b'0' + (x % 10) as u8;
                x /= 10;
                if x == 0 { break; }
            }
            let start = p.min(buf.len() - 7);
            dst.extend_from_slice(&buf[start..]);
        }
        'x' => {
            let mut buf = [b'0'; 16];
            let mut x = off;
            let mut p = buf.len();
            loop {
                p -= 1;
                buf[p] = HEX[(x & 0xf) as usize];
                x >>= 4;
                if x == 0 { break; }
            }
            let start = p.min(buf.len() - 6);
            dst.extend_from_slice(&buf[start..]);
        }
        _ => {
            let mut buf = [b'0'; 24];
            let mut x = off;
            let mut p = buf.len();
            loop {
                p -= 1;
                buf[p] = b'0' + (x & 7) as u8;
                x >>= 3;
                if x == 0 { break; }
            }
            let start = p.min(buf.len() - 7);
            dst.extend_from_slice(&buf[start..]);
        }
    };
    let Some(mut out_w) = out_writer(io) else { return 1 };
    let mut out_b: Vec<u8> = Vec::with_capacity(68 * 1024);

    if let Some(min_len) = strings_min {
        let mut cur_str: Vec<u8> = Vec::new();
        let mut str_start = skip;
        let mut cur_off = skip;
        while rpos < rlen || od_refill(&files, &mut file_idx, &mut cur_file, &mut st, &mut opened_any, &mut rbuf, &mut rpos, &mut rlen, &mut rem_limit, io, cwd) {
            for &b in &rbuf[rpos..rlen] {
                if b == 0 {
                    if cur_str.len() >= min_len {
                        if addr_radix != 'n' {
                            write_addr_bytes(&mut out_b, str_start);
                            out_b.push(b' ');
                        }
                        if let Ok(s) = std::str::from_utf8(&cur_str) {
                            out_b.extend_from_slice(s.as_bytes());
                        }
                        out_b.push(b'\n');
                        if out_b.len() >= 64 * 1024 {
                            if let Err(e) = out_w.write_all(&out_b) { return finish_w(Err(e), st); }
                            out_b.clear();
                        }
                    }
                    cur_str.clear();
                    str_start = cur_off + 1;
                } else if (0x20..=0x7e).contains(&b) {
                    if cur_str.is_empty() { str_start = cur_off; }
                    cur_str.push(b);
                } else {
                    cur_str.clear();
                    str_start = cur_off + 1;
                }
                cur_off += 1;
            }
            rpos = rlen;
        }
        if rem_limit == Some(0) && cur_str.len() >= min_len {
            if addr_radix != 'n' {
                write_addr_bytes(&mut out_b, str_start);
                out_b.push(b' ');
            }
            if let Ok(s) = std::str::from_utf8(&cur_str) {
                out_b.extend_from_slice(s.as_bytes());
            }
            out_b.push(b'\n');
        }
        if !out_b.is_empty() {
            if let Err(e) = out_w.write_all(&out_b) { return finish_w(Err(e), st); }
        }
        return finish_w(out_w.flush(), st);
    }

    let addr_pad = match addr_radix { 'n' => b"" as &[u8], 'x' => b"      ", _ => b"       " };
    let base_field_w = |ft: char, step: usize| -> usize {
        match ft {
            'a' | 'c' => 4,
            'x' => step * 2 + 1,
            'o' => match step { 1 => 4, 2 => 7, 4 => 12, _ => 23 },
            'u' => match step { 1 => 4, 2 => 6, 4 => 11, _ => 21 },
            'd' => match step { 1 => 5, 2 => 7, 4 => 12, _ => 21 },
            'f' => if step == 4 { 16 } else { 25 },
            _ => 3,
        }
    };
    let max_line_w = fmts.iter()
        .map(|&(ft, sz, _)| (width / sz.max(1)) * base_field_w(ft, sz.max(1)))
        .max()
        .unwrap_or(0);

    let mut chunk: Vec<u8> = Vec::with_capacity(width);
    let mut prev_chunk: Vec<u8> = Vec::with_capacity(width);
    let mut has_prev = false;
    let mut starred = false;
    let mut off = 0u64;
    let mut fmt_tmp = String::with_capacity(32);
    let single_x1 = fmts.len() == 1 && fmts[0] == ('x', 1, false);
    let single_o2 = fmts.len() == 1 && fmts[0] == ('o', 2, false);
    loop {
        let line: &[u8] = if rlen - rpos >= width {
            let s = &rbuf[rpos..rpos + width];
            rpos += width;
            s
        } else {
            chunk.clear();
            while chunk.len() < width {
                if rpos == rlen && !od_refill(&files, &mut file_idx, &mut cur_file, &mut st, &mut opened_any, &mut rbuf, &mut rpos, &mut rlen, &mut rem_limit, io, cwd) {
                    break;
                }
                let take = (width - chunk.len()).min(rlen - rpos);
                chunk.extend_from_slice(&rbuf[rpos..rpos + take]);
                rpos += take;
            }
            if chunk.is_empty() { break; }
            chunk.as_slice()
        };
        if !verbose && has_prev && line.len() == width && prev_chunk.as_slice() == line {
            if !starred {
                out_b.extend_from_slice(b"*\n");
                starred = true;
                if out_b.len() >= 64 * 1024 {
                    if let Err(e) = out_w.write_all(&out_b) { return finish_w(Err(e), st); }
                    out_b.clear();
                }
            }
            off += line.len() as u64;
            continue;
        }
        starred = false;
        prev_chunk.clear();
        prev_chunk.extend_from_slice(line);
        has_prev = true;
        if single_x1 {
            write_addr_bytes(&mut out_b, skip + off);
            out_b.reserve(line.len() * 3 + 1);
            for &b in line {
                out_b.push(b' ');
                out_b.push(HEX[(b >> 4) as usize]);
                out_b.push(HEX[(b & 0xf) as usize]);
            }
            out_b.push(b'\n');
        } else if single_o2 && !big_endian {
            write_addr_bytes(&mut out_b, skip + off);
            let mut k = 0;
            while k < line.len() {
                let b0 = line[k] as u64;
                let b1 = if k + 1 < line.len() { line[k + 1] as u64 } else { 0 };
                push_od_oct(&mut out_b, b0 | (b1 << 8), 6);
                k += 2;
            }
            out_b.push(b'\n');
        } else {
            for (fi, &(ft, sz, show_z)) in fmts.iter().enumerate() {
                if fi == 0 {
                    write_addr_bytes(&mut out_b, skip + off);
                } else {
                    out_b.extend_from_slice(addr_pad);
                }
                let step = sz.max(1);
                let field_w = base_field_w(ft, step);
                let fields_per_line = (width / step).max(1);
                let pad_width = max_line_w.saturating_sub(fields_per_line * field_w);
                let mut pad_rem = pad_width;
                let mut field_rem = fields_per_line;
                let mut k = 0;
                while k < line.len() {
                    if pad_width != 0 {
                        let next_pad = (field_rem - 1) * pad_width / fields_per_line;
                        for _ in 0..(pad_rem - next_pad) { out_b.push(b' '); }
                        pad_rem = next_pad;
                    }
                    field_rem -= 1;
                    let part = &line[k..(k + step).min(line.len())];
                    let mut raw = [0u8; 8];
                    raw[..part.len()].copy_from_slice(part);
                    if big_endian && step > 1 { raw[..step].reverse(); }
                    let v = u64::from_le_bytes(raw);
                    match ft {
                        'a' => {
                            let name = od_named_char(part[0]);
                            if !name.is_empty() {
                                out_b.push(b' ');
                                for _ in name.len()..3 { out_b.push(b' '); }
                                out_b.extend_from_slice(name.as_bytes());
                            } else {
                                out_b.extend_from_slice(b"   ");
                                out_b.push(part[0] & 0x7f);
                            }
                        }
                        'c' => match part[0] {
                            0 => out_b.extend_from_slice(b"  \\0"),
                            0x07 => out_b.extend_from_slice(b"  \\a"),
                            0x08 => out_b.extend_from_slice(b"  \\b"),
                            0x09 => out_b.extend_from_slice(b"  \\t"),
                            0x0a => out_b.extend_from_slice(b"  \\n"),
                            0x0b => out_b.extend_from_slice(b"  \\v"),
                            0x0c => out_b.extend_from_slice(b"  \\f"),
                            0x0d => out_b.extend_from_slice(b"  \\r"),
                            0x20..=0x7e => { out_b.extend_from_slice(b"   "); out_b.push(part[0]); }
                            b => push_od_oct(&mut out_b, b as u64, 3),
                        },
                        'x' => push_od_hex(&mut out_b, v, step * 2),
                        'o' => {
                            let w = match step { 1 => 3, 2 => 6, 4 => 11, _ => 22 };
                            push_od_oct(&mut out_b, v, w);
                        }
                        'u' => {
                            let w = match step { 1 => 3, 2 => 5, 4 => 10, _ => 20 };
                            push_od_u64_w(&mut out_b, v, w);
                        }
                        'd' => {
                            let sv = match step { 1 => v as i8 as i64, 2 => v as i16 as i64, 4 => v as i32 as i64, _ => v as i64 };
                            let w = match step { 1 => 4, 2 => 6, 4 => 11, _ => 20 };
                            push_od_i64_w(&mut out_b, sv, w);
                        }
                        'f' => {
                            fmt_tmp.clear();
                            if step == 4 {
                                let fv = f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                                let _ = write!(fmt_tmp, " {:>15}", od_fmt_float(fv as f64, Some(fv.to_bits())));
                            } else {
                                let fv = f64::from_le_bytes(raw);
                                let _ = write!(fmt_tmp, " {:>24}", od_fmt_float(fv, None));
                            }
                            out_b.extend_from_slice(fmt_tmp.as_bytes());
                        }
                        _ => push_od_hex(&mut out_b, part[0] as u64, 2),
                    }
                    k += step;
                }
                if show_z {
                    for _ in 0..(field_rem * field_w + pad_rem) { out_b.push(b' '); }
                    out_b.extend_from_slice(b"  >");
                    for &b in line {
                        out_b.push(if (0x20..=0x7e).contains(&b) { b } else { b'.' });
                    }
                    out_b.push(b'<');
                }
                out_b.push(b'\n');
            }
        }
        off += line.len() as u64;
        if out_b.len() >= 64 * 1024 {
            if let Err(e) = out_w.write_all(&out_b) { return finish_w(Err(e), st); }
            out_b.clear();
        }
    }
    if addr_radix != 'n' && opened_any {
        write_addr_bytes(&mut out_b, skip + off);
        out_b.push(b'\n');
    }
    if !out_b.is_empty() {
        if let Err(e) = out_w.write_all(&out_b) { return finish_w(Err(e), st); }
    }
    finish_w(out_w.flush(), st)
}

// ========================================================================= seq

fn dec_places(s: &str) -> usize {
    match s.split_once('.') {
        Some((_, f)) => f.bytes().take_while(|b| b.is_ascii_digit()).count(),
        None => 0,
    }
}

fn seq_looks_like_number(a: &str) -> bool {
    let rest = a.strip_prefix('-').unwrap_or(a);
    let b = rest.as_bytes();
    matches!(b.first(), Some(b'0'..=b'9') | Some(b'.'))
}

/// Exact decimal representation `(mantissa, exp10, print_prec)` where value = `mantissa * 10^exp10`.
fn parse_seq_decimal(s: &str) -> Option<(i128, i32, usize)> {
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() || t != t.trim_end_matches(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let (neg, body) = if let Some(b) = t.strip_prefix('-') {
        (true, b)
    } else if let Some(b) = t.strip_prefix('+') {
        (false, b)
    } else {
        (false, t)
    };
    if body.starts_with("0x") || body.starts_with("0X") {
        return None;
    }
    let (mant_part, exp_part) = match body.find(['e', 'E']) {
        Some(pos) => (&body[..pos], Some(&body[pos + 1..])),
        None => (body, None),
    };
    let (int_part, frac_part) = match mant_part.find('.') {
        Some(pos) => (&mant_part[..pos], Some(&mant_part[pos + 1..])),
        None => (mant_part, None),
    };
    if int_part.is_empty() && frac_part.map_or(true, str::is_empty) {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(fp) = frac_part {
        if !fp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let exp_val: i32 = match exp_part {
        None => 0,
        Some(ep) => {
            if ep.is_empty() { return None; }
            let eb = ep.strip_prefix('+').or_else(|| ep.strip_prefix('-')).unwrap_or(ep);
            if eb.is_empty() || !eb.bytes().all(|b| b.is_ascii_digit()) { return None; }
            ep.parse::<i32>().ok()?
        }
    };
    let frac_len = frac_part.map_or(0, str::len) as i32;
    let mut digits = String::with_capacity(int_part.len() + frac_len as usize);
    digits.push_str(int_part);
    if let Some(fp) = frac_part {
        digits.push_str(fp);
    }
    let trimmed = digits.trim_start_matches('0');
    let mut mag: i128 = 0;
    for b in trimmed.bytes() {
        mag = mag.checked_mul(10)?.checked_add((b - b'0') as i128)?;
    }
    let mant = if neg { mag.checked_neg()? } else { mag };
    let exp10 = exp_val.checked_sub(frac_len)?;
    let print_prec = if exp10 < 0 { (-exp10) as usize } else { 0 };
    Some((mant, exp10, print_prec))
}

fn pow10_i128(n: u32) -> Option<i128> {
    10i128.checked_pow(n)
}

fn fmt_scaled_i128(v: i128, scale_div: i128, prec: usize, width: usize, comma_dec: bool, force_neg: bool) -> String {
    let q = v / scale_div;
    let neg = q < 0 || force_neg;
    let u = q.unsigned_abs();
    let dec = if comma_dec { ',' } else { '.' };
    let body = if prec == 0 {
        u.to_string()
    } else {
        let p10 = 10u128.pow(prec as u32);
        format!("{}{}{:0p$}", u / p10, dec, u % p10, p = prec)
    };
    let total_len = body.len() + usize::from(neg);
    if width > total_len {
        let mut out = String::with_capacity(width);
        if neg { out.push('-'); }
        for _ in 0..(width - total_len) { out.push('0'); }
        out.push_str(&body);
        out
    } else if neg {
        format!("-{}", body)
    } else {
        body
    }
}

fn parse_seq_f64(s: &str) -> Option<(f64, bool)> {
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() || t != t.trim_end_matches(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    if let Some((v, n)) = crate::builtins::parse_hex_float_prefix(t) {
        if n == t.len() && v.is_finite() {
            return Some((v, true));
        }
        return None;
    }
    let v = t.parse::<f64>().ok()?;
    if !v.is_nan() { Some((v, false)) } else { None }
}

struct SeqFmt {
    prefix: String,
    suffix: String,
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    prec: Option<usize>,
    spec: char,
}

fn parse_seq_fmt(fmt: &str) -> Result<SeqFmt, String> {
    let cs: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    let mut prefix = String::new();
    let mut suffix = String::new();
    let mut found: Option<(bool, bool, bool, bool, bool, usize, Option<usize>, char)> = None;
    while i < cs.len() {
        if cs[i] != '%' {
            if found.is_none() { prefix.push(cs[i]); } else { suffix.push(cs[i]); }
            i += 1;
            continue;
        }
        if i + 1 < cs.len() && cs[i + 1] == '%' {
            if found.is_none() { prefix.push('%'); } else { suffix.push('%'); }
            i += 2;
            continue;
        }
        if found.is_some() {
            return Err(format!("seq: format '{}' has too many % directives\n", fmt));
        }
        let mut j = i + 1;
        let (mut left, mut plus, mut space, mut alt, mut zero) = (false, false, false, false, false);
        while j < cs.len() {
            match cs[j] {
                '-' => left = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => alt = true,
                '0' => zero = true,
                '\'' => {}
                _ => break,
            }
            j += 1;
        }
        let ws = j;
        while j < cs.len() && cs[j].is_ascii_digit() { j += 1; }
        let width: usize = if j > ws { cs[ws..j].iter().collect::<String>().parse().unwrap_or(0).min(1024 * 1024) } else { 0 };
        let mut prec: Option<usize> = None;
        if j < cs.len() && cs[j] == '.' {
            j += 1;
            let ps = j;
            while j < cs.len() && cs[j].is_ascii_digit() { j += 1; }
            prec = Some(if j > ps { cs[ps..j].iter().collect::<String>().parse().unwrap_or(0).min(1024) } else { 0 });
        }
        if j < cs.len() && cs[j] == 'L' {
            j += 1;
        }
        if j >= cs.len() {
            return Err(format!("seq: format '{}' ends in %\n", fmt));
        }
        let spec = cs[j];
        if !matches!(spec, 'a' | 'A' | 'e' | 'E' | 'f' | 'F' | 'g' | 'G') {
            return Err(format!("seq: format '{}' has unknown %{} directive\n", fmt, spec));
        }
        found = Some((left, plus, space, alt, zero, width, prec, spec));
        i = j + 1;
    }
    match found {
        Some((left, plus, space, alt, zero, width, prec, spec)) => Ok(SeqFmt {
            prefix, suffix, left, plus, space, alt, zero, width, prec, spec,
        }),
        None => Err(format!("seq: format '{}' has no % directive\n", fmt)),
    }
}

fn format_seq_f_into(sf: &SeqFmt, v: f64, comma_dec: bool, dst: &mut Vec<u8>) {
    let p = sf.prec.unwrap_or(6).min(1024);
    let mut num = match sf.spec {
        'f' | 'F' if p == 0 && sf.alt => format!("{:.0}.", v.abs()),
        'f' | 'F' => format!("{:.*}", p, v.abs()),
        'e' | 'E' => crate::builtins::c_exp(v.abs(), p, sf.spec == 'E', sf.alt),
        'a' | 'A' => crate::builtins::c_hex_float(v.abs(), sf.prec, sf.spec == 'A', sf.alt),
        _ => crate::builtins::c_general(v.abs(), p, sf.spec == 'G', sf.alt),
    };
    if comma_dec && num.contains('.') {
        num = num.replace('.', ",");
    }
    let sign: &[u8] = if v.is_sign_negative() && !v.is_nan() {
        b"-"
    } else if sf.plus {
        b"+"
    } else if sf.space {
        b" "
    } else {
        b""
    };
    let nb = num.as_bytes();
    let body_len = sign.len() + nb.len();
    let zero_pad = sf.zero && !sf.left && v.is_finite();
    dst.extend_from_slice(sf.prefix.as_bytes());
    if body_len < sf.width {
        let pad_len = sf.width - body_len;
        if zero_pad {
            dst.extend_from_slice(sign);
            if matches!(sf.spec, 'a' | 'A') && nb.len() >= 2 {
                dst.extend_from_slice(&nb[..2]);
                dst.resize(dst.len() + pad_len, b'0');
                dst.extend_from_slice(&nb[2..]);
            } else {
                dst.resize(dst.len() + pad_len, b'0');
                dst.extend_from_slice(nb);
            }
        } else if sf.left {
            dst.extend_from_slice(sign);
            dst.extend_from_slice(nb);
            dst.resize(dst.len() + pad_len, b' ');
        } else {
            dst.resize(dst.len() + pad_len, b' ');
            dst.extend_from_slice(sign);
            dst.extend_from_slice(nb);
        }
    } else {
        dst.extend_from_slice(sign);
        dst.extend_from_slice(nb);
    }
    dst.extend_from_slice(sf.suffix.as_bytes());
}

#[inline]
fn push_seq_i64_fmt(sf: &SeqFmt, cur: i64, dst: &mut Vec<u8>) {
    let mut nbuf = [0u8; 24];
    let sign: &[u8] = if cur < 0 {
        b"-"
    } else if sf.plus {
        b"+"
    } else if sf.space {
        b" "
    } else {
        b""
    };
    let mut u = cur.unsigned_abs();
    let mut p = nbuf.len();
    loop {
        p -= 1;
        nbuf[p] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 { break; }
    }
    let digits = &nbuf[p..];
    let body_len = sign.len() + digits.len();
    dst.extend_from_slice(sf.prefix.as_bytes());
    if body_len < sf.width {
        let pad_len = sf.width - body_len;
        if sf.zero && !sf.left {
            dst.extend_from_slice(sign);
            dst.resize(dst.len() + pad_len, b'0');
            dst.extend_from_slice(digits);
        } else if sf.left {
            dst.extend_from_slice(sign);
            dst.extend_from_slice(digits);
            dst.resize(dst.len() + pad_len, b' ');
        } else {
            dst.resize(dst.len() + pad_len, b' ');
            dst.extend_from_slice(sign);
            dst.extend_from_slice(digits);
        }
    } else {
        dst.extend_from_slice(sign);
        dst.extend_from_slice(digits);
    }
    dst.extend_from_slice(sf.suffix.as_bytes());
}

fn seq_raw_width(raw: &str, prec: usize) -> usize {
    let s = raw.trim();
    let s = s.strip_prefix('+').unwrap_or(s);
    if s.contains(['e', 'E', 'x', 'X']) {
        return 0;
    }
    let int_part = s.split(['.', ',']).next().unwrap_or(s);
    int_part.len() + if prec > 0 { 1 + prec } else { 0 }
}

fn push_seq_i128_fmt(sf: &SeqFmt, cur: i128, comma_dec: bool, dst: &mut Vec<u8>) {
    let mut nbuf = [0u8; 44];
    let sign: &[u8] = if cur < 0 {
        b"-"
    } else if sf.plus {
        b"+"
    } else if sf.space {
        b" "
    } else {
        b""
    };
    let mut u = cur.unsigned_abs();
    let mut p = nbuf.len();
    loop {
        p -= 1;
        nbuf[p] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 { break; }
    }
    let digits = &nbuf[p..];
    let prec = sf.prec.unwrap_or(6).min(1024);
    let has_dot = prec > 0 || sf.alt;
    let dec_b = if comma_dec { b',' } else { b'.' };
    let body_len = sign.len() + digits.len() + usize::from(has_dot) + prec;
    dst.extend_from_slice(sf.prefix.as_bytes());
    let write_num = |dst: &mut Vec<u8>| {
        dst.extend_from_slice(digits);
        if has_dot {
            dst.push(dec_b);
            if prec > 0 {
                dst.resize(dst.len() + prec, b'0');
            }
        }
    };
    if body_len < sf.width {
        let pad_len = sf.width - body_len;
        if sf.zero && !sf.left {
            dst.extend_from_slice(sign);
            dst.resize(dst.len() + pad_len, b'0');
            write_num(dst);
        } else if sf.left {
            dst.extend_from_slice(sign);
            write_num(dst);
            dst.resize(dst.len() + pad_len, b' ');
        } else {
            dst.resize(dst.len() + pad_len, b' ');
            dst.extend_from_slice(sign);
            write_num(dst);
        }
    } else {
        dst.extend_from_slice(sign);
        write_num(dst);
    }
    dst.extend_from_slice(sf.suffix.as_bytes());
}

#[inline(never)]
pub fn seq_with_locale(args: &[String], io: &Io, comma_dec: bool) -> i32 {
    let mut sep = "\n".to_string();
    let mut equal_w = false;
    let mut fmt_str: Option<String> = None;
    let mut nums = Vec::new();
    let mut i = 0;
    let mut done = false;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
            i += 1;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 && !seq_looks_like_number(a) {
            if a == "--equal-width" {
                equal_w = true;
            } else if a == "--separator" {
                i += 1;
                match args.get(i) {
                    Some(v) => sep = v.clone(),
                    None => { io.err("seq: option '--separator' requires an argument\n"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--separator=") {
                sep = v.to_string();
            } else if a == "--format" {
                i += 1;
                match args.get(i) {
                    Some(v) => fmt_str = Some(v.clone()),
                    None => { io.err("seq: option '--format' requires an argument\n"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--format=") {
                fmt_str = Some(v.to_string());
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'w' => equal_w = true,
                        's' => {
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                sep = rest.to_string();
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(v) => sep = v.clone(),
                                    None => { io.err("seq: option requires an argument -- 's'\n"); return 1; }
                                }
                            }
                            break;
                        }
                        'f' => {
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                fmt_str = Some(rest.to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(v) => fmt_str = Some(v.clone()),
                                    None => { io.err("seq: option requires an argument -- 'f'\n"); return 1; }
                                }
                            }
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt(io, "seq", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "seq", a);
                return 1;
            }
            i += 1;
            continue;
        }
        // GNU seq stops option parsing at the first operand (`+f:s:w`).
        done = true;
        nums.push(a.to_string());
        i += 1;
    }
    if nums.is_empty() || nums.len() > 3 {
        io.err("seq: invalid number of operands\n");
        return 1;
    }
    if equal_w && fmt_str.is_some() {
        io.err("seq: format string may not be specified when printing equal width strings\n");
        return 1;
    }
    let parsed_fmt = match fmt_str {
        Some(ref f) => match parse_seq_fmt(f) {
            Ok(sf) => Some(sf),
            Err(e) => { io.err(&e); return 1; }
        },
        None => None,
    };
    let (s_first, s_step, s_last) = match nums.len() {
        1 => ("1", "1", nums[0].as_str()),
        2 => (nums[0].as_str(), "1", nums[1].as_str()),
        _ => (nums[0].as_str(), nums[1].as_str(), nums[2].as_str()),
    };

    let Some(mut out) = out_writer(io) else { return 1 };

    // Exact decimal / i128 path (handles integers > i64::MAX, fixed-point > 2^53, scientific notation,
    // and exact decimal endpoint comparisons without floating-point drift).
    if parsed_fmt.is_none() {
        if let (Some((mf, ef, pf)), Some((ms, es, ps)), Some((ml, el, _pl))) =
            (parse_seq_decimal(s_first), parse_seq_decimal(s_step), parse_seq_decimal(s_last))
        {
            let common_exp = ef.min(es).min(el).min(0);
            let scale = (-common_exp) as u32;
            let df = (ef - common_exp) as u32;
            let ds = (es - common_exp) as u32;
            let dl = (el - common_exp) as u32;
            if scale <= 30 {
                if let (Some(p_f), Some(p_s), Some(p_l)) = (pow10_i128(df), pow10_i128(ds), pow10_i128(dl)) {
                    if let (Some(first), Some(step), Some(last)) = (mf.checked_mul(p_f), ms.checked_mul(p_s), ml.checked_mul(p_l)) {
                        if step == 0 {
                            io.err("seq: invalid Zero increment value: '0'\n");
                            return 1;
                        }
                        let prec = pf.max(ps);
                        let scale_div = pow10_i128(scale - prec as u32).unwrap_or(1);
                        let first_neg_zero = first == 0 && s_first.trim_start().starts_with('-');
                        let width = if equal_w {
                            let wf = fmt_scaled_i128(first, scale_div, prec, 0, comma_dec, first_neg_zero).len();
                            let wl = fmt_scaled_i128(last, scale_div, prec, 0, comma_dec, false).len();
                            wf.max(wl).max(seq_raw_width(s_first, prec)).max(seq_raw_width(s_last, prec))
                        } else {
                            0
                        };
                        // Ultra-fast batch i64 path for common integer `seq 1 N`
                        if scale == 0 && !equal_w && !first_neg_zero && sep == "\n" && step > 0 {
                            if let (Ok(f64i), Ok(s64i), Ok(l64i)) = (i64::try_from(first), i64::try_from(step), i64::try_from(last)) {
                                let mut cur = f64i;
                                let mut buf = [0u8; 24];
                                let r = (|| -> std::io::Result<()> {
                                    let mut batch = [0u8; 4096];
                                    let mut bpos = 0usize;
                                    while cur <= l64i {
                                        let s = fmt_i64(&mut buf, cur);
                                        if bpos + s.len() + 1 > batch.len() {
                                            out.write_all(&batch[..bpos])?;
                                            bpos = 0;
                                        }
                                        batch[bpos..bpos + s.len()].copy_from_slice(s);
                                        bpos += s.len();
                                        batch[bpos] = b'\n';
                                        bpos += 1;
                                        cur = match cur.checked_add(s64i) { Some(n) => n, None => break };
                                    }
                                    if bpos > 0 { out.write_all(&batch[..bpos])?; }
                                    out.flush()
                                })();
                                return finish_w(r, 0);
                            }
                        }
                        let mut cur = first;
                        let mut first_out = true;
                        let r = (|| -> std::io::Result<()> {
                            while (step > 0 && cur <= last) || (step < 0 && cur >= last) {
                                if !first_out { out.write_all(sep.as_bytes())?; }
                                let is_first = first_out;
                                first_out = false;
                                let s = fmt_scaled_i128(cur, scale_div, prec, width, comma_dec, is_first && first_neg_zero);
                                out.write_all(s.as_bytes())?;
                                cur = match cur.checked_add(step) { Some(n) => n, None => break };
                            }
                            if !first_out { out.write_all(b"\n")?; }
                            out.flush()
                        })();
                        return finish_w(r, 0);
                    }
                }
            }
        }
    }

    // Fast zero-allocation batch integer path for `seq -f` (e.g. `seq -f 'item_%06g' 1 300000`
    // or `seq -f '%05.0f' 1 300000`) whenever exact integers stay strictly inside `%g`/`%.0f` range.
    if let Some(ref sf) = parsed_fmt {
        if !sf.alt {
            if let (Some((mf, ef, _)), Some((ms, es, _)), Some((ml, el, _))) =
                (parse_seq_decimal(s_first), parse_seq_decimal(s_step), parse_seq_decimal(s_last))
            {
                if ef >= 0 && es >= 0 && el >= 0 && ef <= 15 && es <= 15 && el <= 15 {
                    if let (Some(pf), Some(ps), Some(pl)) =
                        (pow10_i128(ef as u32), pow10_i128(es as u32), pow10_i128(el as u32))
                    {
                        if let (Some(f128), Some(s128), Some(l128)) =
                            (mf.checked_mul(pf), ms.checked_mul(ps), ml.checked_mul(pl))
                        {
                            if let (Ok(fi), Ok(si), Ok(li)) =
                                (i64::try_from(f128), i64::try_from(s128), i64::try_from(l128))
                            {
                                let neg_zero = (fi == 0 && s_first.trim_start().starts_with('-'))
                                    || (si == 0 && s_step.trim_start().starts_with('-'));
                                let int_fmt_ok = if si == 0 || neg_zero {
                                    false
                                } else if matches!(sf.spec, 'f' | 'F') && sf.prec == Some(0) {
                                    true
                                } else if matches!(sf.spec, 'g' | 'G') {
                                    let p = sf.prec.unwrap_or(6).max(1);
                                    if p <= 15 {
                                        let lim = 10u64.pow(p as u32);
                                        fi.unsigned_abs() < lim && li.unsigned_abs() < lim
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                };
                                if int_fmt_ok {
                                    let sep_b = sep.as_bytes();
                                    let mut batch: Vec<u8> = Vec::with_capacity(8192 + sf.prefix.len() + sf.suffix.len() + sf.width + 64);
                                    let mut cur = fi;
                                    let mut first_out = true;
                                    let r = (|| -> std::io::Result<()> {
                                        while (si > 0 && cur <= li) || (si < 0 && cur >= li) {
                                            if !first_out {
                                                batch.extend_from_slice(sep_b);
                                            }
                                            first_out = false;
                                            push_seq_i64_fmt(sf, cur, &mut batch);
                                            if batch.len() >= 8192 {
                                                out.write_all(&batch)?;
                                                batch.clear();
                                            }
                                            cur = match cur.checked_add(si) { Some(n) => n, None => break };
                                        }
                                        if !first_out {
                                            batch.push(b'\n');
                                        }
                                        if !batch.is_empty() {
                                            out.write_all(&batch)?;
                                        }
                                        out.flush()
                                    })();
                                    return finish_w(r, 0);
                                }
                            }
                        }
                    }
                }
            }
        }
        // Exact decimal `i128` driver for `seq -f` (eliminates float endpoint drift such as
        // `seq -f %.1f 0 0.1 0.3` and >2^53 precision loss on `seq -f %.0f`).
        if let (Some((mf, ef, _)), Some((ms, es, _)), Some((ml, el, _))) =
            (parse_seq_decimal(s_first), parse_seq_decimal(s_step), parse_seq_decimal(s_last))
        {
            let common_exp = ef.min(es).min(el).min(0);
            let scale = (-common_exp) as u32;
            let df = (ef - common_exp) as u32;
            let ds = (es - common_exp) as u32;
            let dl = (el - common_exp) as u32;
            if scale <= 30 {
                if let (Some(p_f), Some(p_s), Some(p_l)) = (pow10_i128(df), pow10_i128(ds), pow10_i128(dl)) {
                    if let (Some(first), Some(step), Some(last)) = (mf.checked_mul(p_f), ms.checked_mul(p_s), ml.checked_mul(p_l)) {
                        if step == 0 {
                            io.err("seq: invalid Zero increment value: '0'\n");
                            return 1;
                        }
                        let exact_int_f = scale == 0 && matches!(sf.spec, 'f' | 'F');
                        let first_neg_zero = first == 0 && s_first.trim_start().starts_with('-');
                        let scale_div_f64 = 10_f64.powi(scale as i32);
                        let sep_b = sep.as_bytes();
                        let mut batch: Vec<u8> = Vec::with_capacity(8192);
                        let mut cur = first;
                        let mut first_out = true;
                        let r = (|| -> std::io::Result<()> {
                            while (step > 0 && cur <= last) || (step < 0 && cur >= last) {
                                if !first_out {
                                    batch.extend_from_slice(sep_b);
                                }
                                let is_first = first_out;
                                first_out = false;
                                if exact_int_f && !(is_first && first_neg_zero) {
                                    push_seq_i128_fmt(sf, cur, comma_dec, &mut batch);
                                } else {
                                    let v = if is_first && first_neg_zero {
                                        -0.0
                                    } else {
                                        (cur as f64) / scale_div_f64
                                    };
                                    format_seq_f_into(sf, v, comma_dec, &mut batch);
                                }
                                if batch.len() >= 8192 {
                                    out.write_all(&batch)?;
                                    batch.clear();
                                }
                                cur = match cur.checked_add(step) { Some(n) => n, None => break };
                            }
                            if !first_out {
                                batch.push(b'\n');
                            }
                            if !batch.is_empty() {
                                out.write_all(&batch)?;
                            }
                            out.flush()
                        })();
                        return finish_w(r, 0);
                    }
                }
            }
        }
    }

    // Float / -f / hex-float path
    let (first, h1, step, h2, last, h3) = match (parse_seq_f64(s_first), parse_seq_f64(s_step), parse_seq_f64(s_last)) {
        (Some((a, ha)), Some((b, hb)), Some((c, hc))) => (a, ha, b, hb, c, hc),
        _ => {
            let bad = if parse_seq_f64(s_first).is_none() { s_first } else if parse_seq_f64(s_step).is_none() { s_step } else { s_last };
            crate::applets::err_val(io, "seq", "invalid floating point argument:", &(bad));
            return 1;
        }
    };
    if step == 0.0 {
        io.err("seq: invalid Zero increment value\n");
        return 1;
    }
    let any_hex = h1 || h2 || h3;
    let prec = if any_hex {
        0
    } else {
        let p1 = parse_seq_decimal(s_first).map_or_else(|| dec_places(s_first), |x| x.2);
        let p2 = parse_seq_decimal(s_step).map_or_else(|| dec_places(s_step), |x| x.2);
        p1.max(p2)
    };
    let width = if equal_w && !any_hex {
        format!("{:.p$}", first, p = prec)
            .len()
            .max(format!("{:.p$}", last, p = prec).len())
            .max(seq_raw_width(s_first, prec))
            .max(seq_raw_width(s_last, prec))
    } else {
        0
    };
    let mut k = 0i64;
    let mut first_out = true;
    let sep_b = sep.as_bytes();
    let mut batch: Vec<u8> = Vec::with_capacity(8192);
    let r = (|| -> std::io::Result<()> {
        loop {
            let v = if k == 0 { first } else { first + (k as f64) * step };
            if v.is_nan() || (step > 0.0 && v > last) || (step < 0.0 && v < last) {
                break;
            }
            if !first_out { batch.extend_from_slice(sep_b); }
            first_out = false;
            if let Some(ref sf) = parsed_fmt {
                format_seq_f_into(sf, v, comma_dec, &mut batch);
            } else if any_hex {
                let mut s = if v.is_sign_negative() && v != 0.0 {
                    format!("-{}", crate::builtins::c_general(v.abs(), 6, false, false))
                } else {
                    crate::builtins::c_general(v.abs(), 6, false, false)
                };
                if comma_dec { s = s.replace('.', ","); }
                batch.extend_from_slice(s.as_bytes());
            } else if equal_w {
                let mut s = format!("{:0w$.p$}", v, w = width, p = prec);
                if comma_dec { s = s.replace('.', ","); }
                batch.extend_from_slice(s.as_bytes());
            } else {
                let mut s = format!("{:.p$}", v, p = prec);
                if comma_dec { s = s.replace('.', ","); }
                batch.extend_from_slice(s.as_bytes());
            }
            if batch.len() >= 8192 {
                out.write_all(&batch)?;
                batch.clear();
            }
            k += 1;
            if k > 100_000_000 { break; }
            if first + (k as f64) * step == v { break; }
        }
        if !first_out { batch.push(b'\n'); }
        if !batch.is_empty() { out.write_all(&batch)?; }
        out.flush()
    })();
    finish_w(r, 0)
}

fn fmt_i64(buf: &mut [u8; 24], v: i64) -> &[u8] {
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    let mut p = buf.len();
    loop {
        p -= 1;
        buf[p] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 { break; }
    }
    if neg { p -= 1; buf[p] = b'-'; }
    &buf[p..]
}

// ========================================================================= expr

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExprInt {
    neg: bool,
    /// Little-endian base 10^9 limbs; canonical zero has `limbs.is_empty()` and `neg == false`.
    limbs: Vec<u32>,
}

impl ExprInt {
    const BASE: u64 = 1_000_000_000;

    fn zero() -> Self { Self { neg: false, limbs: Vec::new() } }

    /// Strict GNU `expr` integer grammar: `^-?[0-9]+$` (leading `+` is NOT an integer).
    fn parse_strict(s: &str) -> Option<Self> {
        let (neg, body) = match s.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, s),
        };
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let body = body.trim_start_matches('0');
        if body.is_empty() {
            return Some(Self::zero());
        }
        let mut limbs = Vec::with_capacity((body.len() + 8) / 9);
        let mut end = body.len();
        while end > 0 {
            let start = end.saturating_sub(9);
            let chunk: u32 = body[start..end].parse().ok()?;
            limbs.push(chunk);
            end = start;
        }
        let mut r = Self { neg, limbs };
        r.norm();
        Some(r)
    }

    fn norm(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.limbs.is_empty() {
            self.neg = false;
        }
    }

    fn is_zero(&self) -> bool { self.limbs.is_empty() }

    fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
        a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
    }

    fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let n = a.len().max(b.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u64;
        for i in 0..n {
            let av = a.get(i).copied().unwrap_or(0) as u64;
            let bv = b.get(i).copied().unwrap_or(0) as u64;
            let s = av + bv + carry;
            out.push((s % Self::BASE) as u32);
            carry = s / Self::BASE;
        }
        if carry > 0 { out.push(carry as u32); }
        out
    }

    /// Requires `cmp_mag(a, b) != Less`.
    fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = Vec::with_capacity(a.len());
        let mut borrow = 0i64;
        for i in 0..a.len() {
            let av = a[i] as i64;
            let bv = b.get(i).copied().unwrap_or(0) as i64;
            let mut d = av - bv - borrow;
            if d < 0 {
                d += Self::BASE as i64;
                borrow = 1;
            } else {
                borrow = 0;
            }
            out.push(d as u32);
        }
        out
    }

    fn add(&self, o: &Self) -> Self {
        let mut r = if self.neg == o.neg {
            Self { neg: self.neg, limbs: Self::add_mag(&self.limbs, &o.limbs) }
        } else {
            match Self::cmp_mag(&self.limbs, &o.limbs) {
                Ordering::Less => Self { neg: o.neg, limbs: Self::sub_mag(&o.limbs, &self.limbs) },
                Ordering::Greater => Self { neg: self.neg, limbs: Self::sub_mag(&self.limbs, &o.limbs) },
                Ordering::Equal => Self::zero(),
            }
        };
        r.norm();
        r
    }

    fn sub(&self, o: &Self) -> Self {
        let mut neg_o = o.clone();
        if !neg_o.is_zero() { neg_o.neg = !neg_o.neg; }
        self.add(&neg_o)
    }

    fn mul(&self, o: &Self) -> Self {
        if self.is_zero() || o.is_zero() { return Self::zero(); }
        let mut out = vec![0u64; self.limbs.len() + o.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in o.limbs.iter().enumerate() {
                let prod = (a as u64) * (b as u64) + out[i + j] + carry;
                out[i + j] = prod % Self::BASE;
                carry = prod / Self::BASE;
            }
            out[i + o.limbs.len()] += carry;
        }
        let mut carry = 0u64;
        let mut limbs = Vec::with_capacity(out.len() + 1);
        for v in out {
            let s = v + carry;
            limbs.push((s % Self::BASE) as u32);
            carry = s / Self::BASE;
        }
        if carry > 0 { limbs.push(carry as u32); }
        let mut r = Self { neg: self.neg != o.neg, limbs };
        r.norm();
        r
    }

    fn cmp_val(&self, o: &Self) -> Ordering {
        match (self.neg, o.neg) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => Self::cmp_mag(&self.limbs, &o.limbs),
            (true, true) => Self::cmp_mag(&o.limbs, &self.limbs),
        }
    }

    fn div_rem_mag(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
        if Self::cmp_mag(a, b) == Ordering::Less {
            return (Vec::new(), a.to_vec());
        }
        if b.len() == 1 {
            let d = b[0] as u64;
            let mut q = vec![0u32; a.len()];
            let mut rem = 0u64;
            for i in (0..a.len()).rev() {
                let cur = rem * Self::BASE + a[i] as u64;
                q[i] = (cur / d) as u32;
                rem = cur % d;
            }
            let r = if rem == 0 { Vec::new() } else { vec![rem as u32] };
            return (q, r);
        }
        // Long division in base 10^9 using binary search per quotient limb.
        let mut q = vec![0u32; a.len()];
        let mut rem: Vec<u32> = Vec::new();
        let b_int = Self { neg: false, limbs: b.to_vec() };
        for i in (0..a.len()).rev() {
            if !rem.is_empty() || a[i] != 0 {
                rem.insert(0, a[i]);
            }
            if Self::cmp_mag(&rem, b) == Ordering::Less {
                continue;
            }
            let (mut lo, mut hi) = (1u64, Self::BASE - 1);
            let mut best = 0u64;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let prod = b_int.mul(&Self { neg: false, limbs: vec![mid as u32] });
                match Self::cmp_mag(&prod.limbs, &rem) {
                    Ordering::Greater => hi = mid - 1,
                    _ => {
                        best = mid;
                        lo = mid + 1;
                    }
                }
            }
            q[i] = best as u32;
            let prod = b_int.mul(&Self { neg: false, limbs: vec![best as u32] });
            rem = Self::sub_mag(&rem, &prod.limbs);
            while rem.last() == Some(&0) { rem.pop(); }
        }
        (q, rem)
    }

    fn div_rem(&self, o: &Self) -> Result<(Self, Self), String> {
        if o.is_zero() {
            return Err("division by zero".into());
        }
        let (ql, rl) = Self::div_rem_mag(&self.limbs, &o.limbs);
        let mut q = Self { neg: self.neg != o.neg, limbs: ql };
        let mut r = Self { neg: self.neg, limbs: rl };
        q.norm();
        r.norm();
        Ok((q, r))
    }

    fn to_usize_clamped(&self) -> Option<usize> {
        if self.neg { return None; }
        let mut acc: usize = 0;
        for &l in self.limbs.iter().rev() {
            acc = acc.saturating_mul(Self::BASE as usize).saturating_add(l as usize);
        }
        Some(acc)
    }
}

impl std::fmt::Display for ExprInt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.limbs.is_empty() {
            return f.write_str("0");
        }
        if self.neg { f.write_str("-")?; }
        let mut it = self.limbs.iter().rev();
        if let Some(top) = it.next() {
            write!(f, "{}", top)?;
        }
        for limb in it {
            write!(f, "{:09}", limb)?;
        }
        Ok(())
    }
}

// --- POSIX BRE anchored leftmost-longest matcher with backreferences for `expr` ---

#[derive(Clone)]
enum BreClassItem {
    Ch(u32),
    Range(u32, u32),
    Posix(String),
}

#[derive(Clone)]
enum BreNode {
    Alt(Vec<BreNode>),
    Seq(Vec<BreNode>),
    Rep(Box<BreNode>, usize, Option<usize>),
    Group(usize, Box<BreNode>),
    Backref(usize),
    Dot,
    AnchorStart,
    AnchorEnd,
    Lit(u32),
    Bracket(bool, Vec<BreClassItem>),
}

/// Decode an encoded shell string into logical `u32` units for `expr`:
/// - Literal Unicode scalar `c` (including escaped `U+10FF7F..=U+10FFFF`) -> `c as u32`
/// - Unescaped raw byte `b` (`0x80..=0xFF`) -> `0x200000 + b as u32`
fn expr_decode_units(s: &str) -> Vec<u32> {
    if !crate::shell::has_raw_tunnel(s) {
        return s.chars().map(|c| c as u32).collect();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == crate::shell::RAW_BYTE_ESC {
            if let Some(nx) = it.next() {
                if (0x10FF7F..=0x10FFFF).contains(&(nx as u32)) {
                    out.push(nx as u32);
                    continue;
                }
                out.push(c as u32);
                out.push(nx as u32);
                continue;
            }
        }
        let u = c as u32;
        if (0x10FF80..=0x10FFFF).contains(&u) {
            out.push(0x200000 + (u - crate::shell::RAW_BYTE_BASE));
        } else {
            out.push(u);
        }
    }
    out
}

fn expr_encode_units(units: &[u32]) -> String {
    let mut out = String::with_capacity(units.len());
    for &u in units {
        if u >= 0x200000 {
            let b = u - 0x200000;
            if let Some(ch) = char::from_u32(crate::shell::RAW_BYTE_BASE + b) {
                out.push(ch);
            }
        } else if let Some(ch) = char::from_u32(u) {
            if (0x10FF7F..=0x10FFFF).contains(&u) {
                out.push(crate::shell::RAW_BYTE_ESC);
            }
            out.push(ch);
        }
    }
    out
}

struct BreParser<'a> {
    cs: Vec<u32>,
    pos: usize,
    groups: usize,
    _m: std::marker::PhantomData<&'a ()>,
}

impl<'a> BreParser<'a> {
    fn new(pat: &'a str, c_locale: bool) -> Self {
        let cs = if c_locale {
            crate::shell::decode_raw_bytes(pat).iter().map(|&b| b as u32).collect()
        } else {
            expr_decode_units(pat)
        };
        Self { cs, pos: 0, groups: 0, _m: std::marker::PhantomData }
    }
    fn peek_u(&self) -> Option<u32> { self.cs.get(self.pos).copied() }
    fn peek2_u(&self) -> Option<u32> { self.cs.get(self.pos + 1).copied() }
    fn peek(&self) -> Option<char> { self.peek_u().and_then(char::from_u32) }
    fn peek2(&self) -> Option<char> { self.peek2_u().and_then(char::from_u32) }

    fn parse_alt(&mut self, in_group: bool) -> Result<BreNode, String> {
        let mut branches = vec![self.parse_seq(in_group)?];
        while self.peek() == Some('\\') && self.peek2() == Some('|') {
            self.pos += 2;
            branches.push(self.parse_seq(in_group)?);
        }
        if branches.len() == 1 { Ok(branches.pop().unwrap()) } else { Ok(BreNode::Alt(branches)) }
    }

    fn parse_seq(&mut self, in_group: bool) -> Result<BreNode, String> {
        let mut items: Vec<BreNode> = Vec::new();
        while self.pos < self.cs.len() {
            let cu = self.cs[self.pos];
            if cu == '\\' as u32 {
                match self.peek2_u() {
                    Some(x) if x == '|' as u32 => break,
                    Some(x) if x == ')' as u32 => {
                        if in_group { break; }
                        return Err("Unmatched ) or \\)".into());
                    }
                    Some(x) if x == '(' as u32 => {
                        self.pos += 2;
                        self.groups += 1;
                        let gid = self.groups;
                        let body = self.parse_alt(true)?;
                        if self.peek() != Some('\\') || self.peek2() != Some(')') {
                            return Err("Unmatched ( or \\(".into());
                        }
                        self.pos += 2;
                        let mut node = BreNode::Group(gid, Box::new(body));
                        node = self.parse_quant(node)?;
                        items.push(node);
                        continue;
                    }
                    Some(d) if (b'1' as u32..=b'9' as u32).contains(&d) => {
                        let idx = (d - b'0' as u32) as usize;
                        if idx > self.groups {
                            return Err("Invalid back reference".into());
                        }
                        self.pos += 2;
                        let mut node = BreNode::Backref(idx);
                        node = self.parse_quant(node)?;
                        items.push(node);
                        continue;
                    }
                    Some(esc) => {
                        self.pos += 2;
                        let mut node = BreNode::Lit(esc);
                        node = self.parse_quant(node)?;
                        items.push(node);
                        continue;
                    }
                    None => {
                        return Err("Trailing backslash".into());
                    }
                }
            }
            let node = match char::from_u32(cu) {
                Some('^') if items.is_empty() => {
                    self.pos += 1;
                    BreNode::AnchorStart
                }
                Some('$') if self.at_end_of_branch(in_group) => {
                    self.pos += 1;
                    BreNode::AnchorEnd
                }
                Some('.') => {
                    self.pos += 1;
                    self.parse_quant(BreNode::Dot)?
                }
                Some('*') if items.is_empty() => {
                    self.pos += 1;
                    self.parse_quant(BreNode::Lit('*' as u32))?
                }
                Some('[') => {
                    let b = self.parse_bracket()?;
                    self.parse_quant(b)?
                }
                _ => {
                    self.pos += 1;
                    self.parse_quant(BreNode::Lit(cu))?
                }
            };
            items.push(node);
        }
        Ok(BreNode::Seq(items))
    }

    fn at_end_of_branch(&self, in_group: bool) -> bool {
        let next = self.cs.get(self.pos + 1).copied();
        match next {
            None => true,
            Some(x) if x == '\\' as u32 => {
                let n2 = self.cs.get(self.pos + 2).copied();
                n2 == Some('|' as u32) || (in_group && n2 == Some(')' as u32))
            }
            _ => false,
        }
    }

    fn parse_quant(&mut self, mut node: BreNode) -> Result<BreNode, String> {
        loop {
            match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    node = BreNode::Rep(Box::new(node), 0, None);
                }
                Some('\\') if self.peek2() == Some('+') => {
                    self.pos += 2;
                    node = BreNode::Rep(Box::new(node), 1, None);
                }
                Some('\\') if self.peek2() == Some('?') => {
                    self.pos += 2;
                    node = BreNode::Rep(Box::new(node), 0, Some(1));
                }
                Some('\\') if self.peek2() == Some('{') => {
                    self.pos += 2;
                    let start = self.pos;
                    while self.pos < self.cs.len() && (b'0' as u32..=b'9' as u32).contains(&self.cs[self.pos]) {
                        self.pos += 1;
                    }
                    let min: usize = self.cs[start..self.pos].iter().filter_map(|&u| char::from_u32(u)).collect::<String>().parse().map_err(|_| "Invalid content of \\{\\}".to_string())?;
                    let max = if self.peek() == Some(',') {
                        self.pos += 1;
                        let ms = self.pos;
                        while self.pos < self.cs.len() && (b'0' as u32..=b'9' as u32).contains(&self.cs[self.pos]) {
                            self.pos += 1;
                        }
                        if self.pos == ms {
                            None
                        } else {
                            let m: usize = self.cs[ms..self.pos].iter().filter_map(|&u| char::from_u32(u)).collect::<String>().parse().map_err(|_| "Invalid content of \\{\\}".to_string())?;
                            if m < min { return Err("Invalid content of \\{\\}".into()); }
                            Some(m)
                        }
                    } else {
                        Some(min)
                    };
                    if self.peek() != Some('\\') || self.peek2() != Some('}') {
                        return Err("Unmatched \\{".into());
                    }
                    self.pos += 2;
                    node = BreNode::Rep(Box::new(node), min, max);
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_bracket(&mut self) -> Result<BreNode, String> {
        self.pos += 1; // skip '['
        let neg = if self.peek() == Some('^') { self.pos += 1; true } else { false };
        let mut items = Vec::new();
        let mut first = true;
        while self.pos < self.cs.len() {
            let cu = self.cs[self.pos];
            if cu == ']' as u32 && !first {
                self.pos += 1;
                return Ok(BreNode::Bracket(neg, items));
            }
            first = false;
            if cu == '[' as u32 && self.peek2() == Some(':') {
                if let Some(end) = (self.pos + 2..self.cs.len().saturating_sub(1)).find(|&k| self.cs[k] == ':' as u32 && self.cs[k + 1] == ']' as u32) {
                    let cls: String = self.cs[self.pos + 2..end].iter().filter_map(|&u| char::from_u32(u)).collect();
                    items.push(BreClassItem::Posix(cls));
                    self.pos = end + 2;
                    continue;
                }
            }
            self.pos += 1;
            if self.peek() == Some('-') && self.peek2_u().is_some() && self.peek2_u() != Some(']' as u32) {
                self.pos += 1;
                let hi = self.cs[self.pos];
                self.pos += 1;
                items.push(BreClassItem::Range(cu, hi));
            } else {
                items.push(BreClassItem::Ch(cu));
            }
        }
        Err("Unmatched [ or [^".into())
    }
}

fn bre_posix_class(cls: &str, tok: u32, c_locale: bool) -> bool {
    if c_locale {
        let b = tok as u8;
        match cls {
            "alnum" => b.is_ascii_alphanumeric(),
            "alpha" => b.is_ascii_alphabetic(),
            "blank" => matches!(b, b' ' | b'\t'),
            "cntrl" => b.is_ascii_control(),
            "digit" => b.is_ascii_digit(),
            "graph" => b.is_ascii_graphic(),
            "lower" => b.is_ascii_lowercase(),
            "print" => b.is_ascii_graphic() || b == b' ',
            "punct" => b.is_ascii_punctuation(),
            "space" => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
            "upper" => b.is_ascii_uppercase(),
            "xdigit" => b.is_ascii_hexdigit(),
            _ => false,
        }
    } else {
        let Some(c) = char::from_u32(tok) else { return false };
        match cls {
            "alnum" => c.is_alphanumeric(),
            "alpha" => c.is_alphabetic(),
            "blank" => c == ' ' || c == '\t',
            "cntrl" => c.is_control(),
            "digit" => c.is_ascii_digit(),
            "graph" => !c.is_whitespace() && !c.is_control(),
            "lower" => c.is_lowercase(),
            "print" => !c.is_control(),
            "punct" => c.is_ascii_punctuation(),
            "space" => c.is_whitespace(),
            "upper" => c.is_uppercase(),
            "xdigit" => c.is_ascii_hexdigit(),
            _ => false,
        }
    }
}

#[derive(Clone)]
struct BreState {
    pos: usize,
    caps: [Option<(usize, usize)>; 10],
}

fn bre_dedup_preserve(v: &mut Vec<BreState>) {
    if v.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(v.len());
        v.retain(|s| seen.insert((s.pos, s.caps)));
    }
}

fn bre_eval(node: &BreNode, hay: &[u32], st: &BreState, c_locale: bool, steps: &mut usize, out: &mut Vec<BreState>) {
    if *steps > 200_000 { return; }
    *steps += 1;
    match node {
        BreNode::Lit(ch) => {
            if hay.get(st.pos) == Some(ch) {
                let mut ns = st.clone();
                ns.pos += 1;
                out.push(ns);
            }
        }
        BreNode::Dot => {
            if st.pos < hay.len() {
                let mut ns = st.clone();
                ns.pos += 1;
                out.push(ns);
            }
        }
        BreNode::AnchorStart => {
            if st.pos == 0 { out.push(st.clone()); }
        }
        BreNode::AnchorEnd => {
            if st.pos == hay.len() { out.push(st.clone()); }
        }
        BreNode::Bracket(neg, items) => {
            if let Some(&tok) = hay.get(st.pos) {
                let matched = items.iter().any(|it| match it {
                    BreClassItem::Ch(c) => tok == *c,
                    BreClassItem::Range(lo, hi) => tok >= *lo && tok <= *hi,
                    BreClassItem::Posix(cls) => bre_posix_class(cls, tok, c_locale),
                });
                if matched != *neg {
                    let mut ns = st.clone();
                    ns.pos += 1;
                    out.push(ns);
                }
            }
        }
        BreNode::Backref(idx) => {
            if let Some((a, b)) = st.caps.get(*idx).copied().flatten() {
                let slice = &hay[a..b];
                if hay.get(st.pos..st.pos + slice.len()) == Some(slice) {
                    let mut ns = st.clone();
                    ns.pos += slice.len();
                    out.push(ns);
                }
            }
        }
        BreNode::Group(idx, body) => {
            let start = st.pos;
            let mut mid = Vec::new();
            bre_eval(body, hay, st, c_locale, steps, &mut mid);
            for mut ns in mid {
                if *idx < ns.caps.len() {
                    ns.caps[*idx] = Some((start, ns.pos));
                }
                out.push(ns);
            }
        }
        BreNode::Alt(branches) => {
            for b in branches {
                bre_eval(b, hay, st, c_locale, steps, out);
            }
        }
        BreNode::Seq(items) => {
            let mut cur = vec![st.clone()];
            for it in items {
                let mut next = Vec::new();
                for s in &cur {
                    bre_eval(it, hay, s, c_locale, steps, &mut next);
                }
                if next.is_empty() { return; }
                // Dedup identical states while preserving greedy/left-to-right priority order.
                bre_dedup_preserve(&mut next);
                cur = next;
            }
            out.extend(cur);
        }
        BreNode::Rep(inner, min, max) => {
            let mut cur = vec![st.clone()];
            let mut levels: Vec<Vec<BreState>> = Vec::new();
            let mut count = 0usize;
            loop {
                if count >= *min {
                    levels.push(cur.clone());
                }
                if max.is_some_and(|m| count >= m) {
                    break;
                }
                let mut next = Vec::new();
                for s in &cur {
                    let before = s.pos;
                    let mut stepped = Vec::new();
                    bre_eval(inner, hay, s, c_locale, steps, &mut stepped);
                    for ns in stepped {
                        // Avoid infinite zero-width repetition loops
                        if ns.pos > before || count < *min {
                            next.push(ns);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                bre_dedup_preserve(&mut next);
                cur = next;
                count += 1;
            }
            // Emit greedy longest-first (highest repetition count down to `min`), matching GNU `expr`.
            for lvl in levels.into_iter().rev() {
                out.extend(lvl);
            }
        }
    }
}

fn expr_match(s: &str, pat: &str, c_locale: bool) -> Result<String, String> {
    let mut parser = BreParser::new(pat, c_locale);
    let ast = parser.parse_alt(false)?;
    if parser.pos < parser.cs.len() {
        return Err("Unmatched ) or \\)".into());
    }
    let has_group = parser.groups > 0;
    let raw_bytes = if c_locale { Some(crate::shell::decode_raw_bytes(s)) } else { None };
    let hay: Vec<u32> = if let Some(ref b) = raw_bytes {
        b.iter().map(|&x| x as u32).collect()
    } else {
        expr_decode_units(s)
    };
    let init = BreState { pos: 0, caps: [None; 10] };
    let mut results = Vec::new();
    let mut steps = 0usize;
    bre_eval(&ast, &hay, &init, c_locale, &mut steps, &mut results);
    // GNU/POSIX `expr`: pick maximum total match end, breaking ties by first state in
    // greedy-repetition / left-to-right-alternation order.
    let mut best: Option<BreState> = None;
    for st in results {
        if best.as_ref().map_or(true, |b| st.pos > b.pos) {
            best = Some(st);
        }
    }
    if let Some(st) = best {
        if has_group {
            if let Some((a, b)) = st.caps[1] {
                if let Some(ref rb) = raw_bytes {
                    Ok(crate::shell::encode_raw_bytes(&rb[a..b]))
                } else {
                    Ok(expr_encode_units(&hay[a..b]))
                }
            } else {
                Ok(String::new())
            }
        } else {
            Ok(st.pos.to_string())
        }
    } else if has_group {
        Ok(String::new())
    } else {
        Ok("0".into())
    }
}

struct ExprParser<'a> {
    toks: &'a [String],
    pos: usize,
    c_locale: bool,
}

impl<'a> ExprParser<'a> {
    fn peek(&self) -> Option<&str> { self.toks.get(self.pos).map(|s| s.as_str()) }
    fn next(&mut self) -> Option<&str> {
        let r = self.toks.get(self.pos).map(|s| s.as_str());
        if r.is_some() { self.pos += 1; }
        r
    }
    fn is_truthy(s: &str) -> bool {
        if s.is_empty() { return false; }
        !ExprInt::parse_strict(s).is_some_and(|n| n.is_zero())
    }

    fn parse_or(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_and(eval)?;
        while self.peek() == Some("|") {
            self.next();
            let need_r = eval && !Self::is_truthy(&l);
            let r = self.parse_and(need_r)?;
            if need_r {
                l = if Self::is_truthy(&r) { r } else { "0".into() };
            }
        }
        Ok(l)
    }
    fn parse_and(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_cmp(eval)?;
        while self.peek() == Some("&") {
            self.next();
            let need_r = eval && Self::is_truthy(&l);
            let r = self.parse_cmp(need_r)?;
            if eval && (!Self::is_truthy(&l) || !Self::is_truthy(&r)) {
                l = "0".into();
            }
        }
        Ok(l)
    }
    fn parse_cmp(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_add(eval)?;
        while let Some(op @ ("=" | "==" | "!=" | "<" | "<=" | ">" | ">=")) = self.peek() {
            let op = op.to_string();
            self.next();
            let r = self.parse_add(eval)?;
            if eval {
                let ord = match (ExprInt::parse_strict(&l), ExprInt::parse_strict(&r)) {
                    (Some(a), Some(b)) => a.cmp_val(&b),
                    _ => l.cmp(&r),
                };
                let ok = match op.as_str() {
                    "=" | "==" => ord == Ordering::Equal,
                    "!=" => ord != Ordering::Equal,
                    "<" => ord == Ordering::Less,
                    "<=" => ord != Ordering::Greater,
                    ">" => ord == Ordering::Greater,
                    ">=" => ord != Ordering::Less,
                    _ => false,
                };
                l = if ok { "1".into() } else { "0".into() };
            }
        }
        Ok(l)
    }
    fn parse_add(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_mul(eval)?;
        while let Some(op @ ("+" | "-")) = self.peek() {
            let op = op.to_string();
            self.next();
            let r = self.parse_mul(eval)?;
            if eval {
                let a = ExprInt::parse_strict(&l).ok_or("non-integer argument")?;
                let b = ExprInt::parse_strict(&r).ok_or("non-integer argument")?;
                let res = if op == "+" { a.add(&b) } else { a.sub(&b) };
                l = res.to_string();
            }
        }
        Ok(l)
    }
    fn parse_mul(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_colon(eval)?;
        while let Some(op @ ("*" | "/" | "%")) = self.peek() {
            let op = op.to_string();
            self.next();
            let r = self.parse_colon(eval)?;
            if eval {
                let a = ExprInt::parse_strict(&l).ok_or("non-integer argument")?;
                let b = ExprInt::parse_strict(&r).ok_or("non-integer argument")?;
                let res = match op.as_str() {
                    "*" => a.mul(&b),
                    "/" => a.div_rem(&b)?.0,
                    _ => a.div_rem(&b)?.1,
                };
                l = res.to_string();
            }
        }
        Ok(l)
    }
    fn parse_colon(&mut self, eval: bool) -> Result<String, String> {
        let mut l = self.parse_prim(eval)?;
        while self.peek() == Some(":") {
            self.next();
            let pat = self.parse_prim(eval)?;
            if eval {
                l = expr_match(&l, &pat, self.c_locale)?;
            }
        }
        Ok(l)
    }
    fn parse_prim(&mut self, eval: bool) -> Result<String, String> {
        let t = self.next().ok_or("syntax error: missing argument")?.to_string();
        match t.as_str() {
            "(" => {
                let v = self.parse_or(eval)?;
                if self.next() != Some(")") { return Err("syntax error: expected ')'".into()); }
                Ok(v)
            }
            "+" => self.next().map(|s| s.to_string()).ok_or_else(|| "syntax error".into()),
            "length" => {
                let s = self.parse_prim(eval)?;
                if !eval { return Ok(String::new()); }
                let n = if self.c_locale {
                    crate::shell::decode_raw_bytes(&s).len()
                } else {
                    crate::shell::logical_char_count(&s)
                };
                Ok(n.to_string())
            }
            "match" => {
                let s = self.parse_prim(eval)?;
                let p = self.parse_prim(eval)?;
                if !eval { return Ok(String::new()); }
                expr_match(&s, &p, self.c_locale)
            }
            "substr" => {
                let s = self.parse_prim(eval)?;
                let pos_s = self.parse_prim(eval)?;
                let len_s = self.parse_prim(eval)?;
                if !eval { return Ok(String::new()); }
                let pos = ExprInt::parse_strict(&pos_s).ok_or("non-integer argument")?;
                let len = ExprInt::parse_strict(&len_s).ok_or("non-integer argument")?;
                let (Some(p), Some(l)) = (pos.to_usize_clamped(), len.to_usize_clamped()) else {
                    return Ok(String::new());
                };
                if p == 0 || l == 0 { return Ok(String::new()); }
                if self.c_locale {
                    let raw = crate::shell::decode_raw_bytes(&s);
                    let start = (p - 1).min(raw.len());
                    let end = start.saturating_add(l).min(raw.len());
                    Ok(crate::shell::encode_raw_bytes(&raw[start..end]))
                } else {
                    Ok(crate::shell::logical_char_slice(&s, p - 1, l))
                }
            }
            "index" => {
                let s = self.parse_prim(eval)?;
                let chars = self.parse_prim(eval)?;
                if !eval { return Ok(String::new()); }
                if self.c_locale {
                    let sb = crate::shell::decode_raw_bytes(&s);
                    let cb = crate::shell::decode_raw_bytes(&chars);
                    for (idx, b) in sb.iter().enumerate() {
                        if cb.contains(b) { return Ok((idx + 1).to_string()); }
                    }
                    Ok("0".into())
                } else if crate::shell::has_raw_tunnel(&s) || crate::shell::has_raw_tunnel(&chars) {
                    let su = expr_decode_units(&s);
                    let cu = expr_decode_units(&chars);
                    for (idx, u) in su.iter().enumerate() {
                        if cu.contains(u) { return Ok((idx + 1).to_string()); }
                    }
                    Ok("0".into())
                } else {
                    for (idx, c) in s.chars().enumerate() {
                        if chars.contains(c) { return Ok((idx + 1).to_string()); }
                    }
                    Ok("0".into())
                }
            }
            _ => Ok(t),
        }
    }
}

#[inline(never)]
pub fn expr_with_locale(args: &[String], io: &Io, c_locale: bool) -> i32 {
    let toks = if args.first().map(|s| s.as_str()) == Some("--") { &args[1..] } else { args };
    if toks.is_empty() {
        io.err("expr: missing operand\n");
        return 2;
    }
    let mut p = ExprParser { toks, pos: 0, c_locale };
    match p.parse_or(true) {
        Ok(val) => {
            if p.pos < p.toks.len() {
                crate::applets::err_val(io, "expr", "syntax error: unexpected argument", &(p.toks[p.pos]));
                return 2;
            }
            let raw = crate::shell::decode_raw_bytes(&val);
            let mut out = Vec::with_capacity(raw.len() + 1);
            out.extend_from_slice(&raw);
            out.push(b'\n');
            if let Some(mut w) = out_writer(io) {
                if let Err(e) = w.write_all(&out).and_then(|_| w.flush()) {
                    return if is_broken(&e) { SIGPIPE } else { 2 };
                }
            } else {
                return 2;
            }
            if ExprParser::is_truthy(&val) { 0 } else { 1 }
        }
        Err(e) => {
            crate::applets::err_msg(io, "expr", &(e));
            2
        }
    }
}

// ========================================================================= basename / dirname / yes

pub fn basename_with_posix(args: &[String], io: &Io, _posixly_correct: bool) -> i32 {
    let (mut multi, mut zero) = (false, false);
    let mut suffix: Option<String> = None;
    let mut ops = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--multiple" { multi = true; }
            else if a == "--zero" { zero = true; }
            else if a == "--suffix" {
                i += 1;
                match args.get(i) {
                    Some(v) => { suffix = Some(v.clone()); multi = true; }
                    None => { io.err("basename: option '--suffix' requires an argument\n"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--suffix=") {
                suffix = Some(v.to_string());
                multi = true;
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'a' => multi = true,
                        'z' => zero = true,
                        's' => {
                            multi = true;
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                suffix = Some(rest.to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(v) => suffix = Some(v.clone()),
                                    None => { io.err("basename: option requires an argument -- 's'\n"); return 1; }
                                }
                            }
                            break;
                        }
                        _ => { crate::applets::err_invalid_opt(io, "basename", c); return 1; }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "basename", a);
                return 1;
            }
        } else {
            // GNU basename uses "+as:z" and stops option parsing at the first operand.
            done = true;
            ops.push(a.to_string());
        }
        i += 1;
    }
    if ops.is_empty() {
        io.err("basename: missing operand\n");
        return 1;
    }
    if !multi && ops.len() > 2 {
        crate::applets::err_extra(io, "basename", &(ops[2]));
        return 1;
    }
    if !multi && ops.len() == 2 {
        suffix = Some(ops.pop().unwrap());
    }
    let sep = if zero { b'\0' } else { b'\n' };
    let mut out = Vec::new();
    let raw_suf = suffix.as_deref().map(crate::shell::decode_raw_bytes);
    for s in ops {
        let norm = path::raw_path_with_slashes(&s);
        let mut raw_b = if norm.is_empty() {
            Vec::new()
        } else {
            let mut end = norm.len();
            while end > 0 && norm[end - 1] == b'/' {
                end -= 1;
            }
            if end == 0 {
                vec![b'/']
            } else {
                let start = norm[..end].iter().rposition(|&b| b == b'/').map_or(0, |k| k + 1);
                norm[start..end].to_vec()
            }
        };
        if let Some(ref suf) = raw_suf {
            if !suf.is_empty() && raw_b.len() > suf.len() && raw_b.ends_with(suf.as_ref()) {
                raw_b.truncate(raw_b.len() - suf.len());
            }
        }
        out.extend_from_slice(&raw_b);
        out.push(sep);
    }
    if io.write(1, &out) { 0 } else { SIGPIPE }
}

pub fn dirname_with_posix(args: &[String], io: &Io, posixly_correct: bool) -> i32 {
    let mut zero = false;
    let mut ops = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" { done = true; }
        else if !done && a == "--zero" { zero = true; }
        else if !done && a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            for c in a[1..].chars() {
                if c == 'z' {
                    zero = true;
                } else {
                    crate::applets::err_invalid_opt(io, "dirname", c);
                    return 1;
                }
            }
        } else if !done && a.starts_with("--") {
            crate::applets::err_unrec_opt(io, "dirname", a);
            return 1;
        } else {
            if posixly_correct { done = true; }
            ops.push(a.clone());
        }
    }
    if ops.is_empty() {
        io.err("dirname: missing operand\n");
        return 1;
    }
    let sep = if zero { b'\0' } else { b'\n' };
    let mut out: Vec<u8> = Vec::new();
    for s in ops {
        let norm = path::raw_path_with_slashes(&s);
        if norm.is_empty() {
            out.push(b'.');
        } else {
            let mut end = norm.len();
            while end > 0 && norm[end - 1] == b'/' {
                end -= 1;
            }
            if end == 0 {
                out.push(b'/');
            } else {
                match norm[..end].iter().rposition(|&b| b == b'/') {
                    None => out.push(b'.'),
                    Some(idx) => {
                        let mut d_end = idx;
                        while d_end > 0 && norm[d_end - 1] == b'/' {
                            d_end -= 1;
                        }
                        if d_end == 0 {
                            out.push(b'/');
                        } else {
                            out.extend_from_slice(&norm[..d_end]);
                        }
                    }
                }
            }
        }
        out.push(sep);
    }
    if io.write(1, &out) { 0 } else { SIGPIPE }
}

pub fn yes(args: &[String], io: &Io) -> i32 {
    let mut start = 0;
    if let Some(first) = args.first() {
        if first == "--" {
            start = 1;
        } else if first.starts_with('-') && first.len() > 1 {
            crate::applets::err_invalid_opt_str(io, "yes", first);
            return 1;
        }
    }
    let rest = &args[start..];
    let line = if rest.is_empty() { "y".to_string() } else { rest.join(" ") };
    let line_bytes = crate::shell::decode_raw_bytes(&line);
    let mut chunk = Vec::with_capacity(16 * 1024);
    while chunk.len() < 8 * 1024 {
        chunk.extend_from_slice(&line_bytes);
        chunk.push(b'\n');
    }
    let mut f = match io.fds[1].as_deref() { Some(f) => f, None => return 1 };
    loop {
        if let Err(e) = f.write_all(&chunk) {
            return if is_broken(&e) { SIGPIPE } else { 1 };
        }
    }
}

// ========================================================================= expand

struct ExpandTabs {
    stops: Vec<u64>,
    extend: Option<u64>,
    increment: Option<u64>,
}

impl ExpandTabs {
    fn spaces_at(&self, col: u64) -> u64 {
        if self.stops.is_empty() {
            if let Some(ext) = self.extend {
                return ext - (col % ext);
            }
            if let Some(inc) = self.increment {
                return inc - (col % inc);
            }
            return 8 - (col % 8);
        }
        if self.stops.len() == 1 && self.extend.is_none() && self.increment.is_none() {
            let n = self.stops[0];
            return n - (col % n);
        }
        for &t in &self.stops {
            if t > col {
                return t - col;
            }
        }
        if let Some(ext) = self.extend {
            return ext - (col % ext);
        }
        if let Some(inc) = self.increment {
            let last = *self.stops.last().unwrap();
            return inc - ((col - last) % inc);
        }
        1
    }
}

fn parse_expand_tabs(
    spec: &str,
    stops: &mut Vec<u64>,
    extend: &mut Option<u64>,
    increment: &mut Option<u64>,
    io: &Io,
) -> bool {
    let mut added = false;
    for tok in spec.split(|c: char| c == ',' || c == ' ' || c == '\t') {
        if tok.is_empty() {
            continue;
        }
        if extend.is_some() || increment.is_some() {
            io.err("expand: '/' or '+' specifier only allowed with the last value\n");
            return false;
        }
        let (kind, num_s) = if let Some(rest) = tok.strip_prefix('/') {
            (1u8, rest)
        } else if let Some(rest) = tok.strip_prefix('+') {
            (2u8, rest)
        } else {
            (0u8, tok)
        };
        if num_s.is_empty() || !num_s.bytes().all(|b| b.is_ascii_digit()) {
            io.errf(format_args!("expand: tab size contains invalid character(s): '{}'\n", tok));
            return false;
        }
        let Ok(val) = num_s.parse::<u64>() else {
            io.errf(format_args!("expand: tab stop is too large '{}'\n", num_s));
            return false;
        };
        if val == 0 {
            io.err("expand: tab size cannot be 0\n");
            return false;
        }
        match kind {
            1 => *extend = Some(val),
            2 => *increment = Some(val),
            _ => {
                if stops.last().is_some_and(|&prev| val <= prev) {
                    io.err("expand: tab sizes must be ascending\n");
                    return false;
                }
                stops.push(val);
            }
        }
        added = true;
    }
    if !added {
        io.err("expand: tab size cannot be 0\n");
        return false;
    }
    true
}

fn push_spaces(obuf: &mut Vec<u8>, mut n: u64) {
    const SPACES: [u8; 64] = [b' '; 64];
    while n > 0 {
        let take = n.min(SPACES.len() as u64) as usize;
        obuf.extend_from_slice(&SPACES[..take]);
        n -= take as u64;
    }
}

#[allow(dead_code)]
#[inline(never)]
pub fn expand(args: &[String], io: &Io, cwd: &Path) -> i32 {
    expand_with_locale(args, io, cwd, false)
}

#[inline(never)]
pub fn expand_with_locale(args: &[String], io: &Io, cwd: &Path, c_locale: bool) -> i32 {
    let mut initial = false;
    let mut stops: Vec<u64> = Vec::new();
    let mut extend: Option<u64> = None;
    let mut increment: Option<u64> = None;
    let mut files: Vec<&str> = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a != "-" {
            if a == "--initial" {
                initial = true;
            } else if a == "--tabs" {
                i += 1;
                let Some(v) = args.get(i).map(String::as_str) else {
                    crate::applets::err_opt_arg(io, "expand", "--tabs");
                    return 1;
                };
                if !parse_expand_tabs(v, &mut stops, &mut extend, &mut increment, io) {
                    return 1;
                }
            } else if let Some(v) = a.strip_prefix("--tabs=") {
                if !parse_expand_tabs(v, &mut stops, &mut extend, &mut increment, io) {
                    return 1;
                }
            } else if a.starts_with("--") {
                crate::applets::err_unrec_opt(io, "expand", a);
                return 1;
            } else {
                let mut rest = &a[1..];
                while let Some(c) = rest.chars().next() {
                    match c {
                        'i' => {
                            initial = true;
                            rest = &rest[1..];
                        }
                        't' => {
                            let val = if rest.len() > 1 {
                                &rest[1..]
                            } else {
                                i += 1;
                                let Some(v) = args.get(i).map(String::as_str) else {
                                    io.err("expand: option requires an argument -- 't'\n");
                                    return 1;
                                };
                                v
                            };
                            if !parse_expand_tabs(val, &mut stops, &mut extend, &mut increment, io) {
                                return 1;
                            }
                            break;
                        }
                        '0'..='9' => {
                            if !parse_expand_tabs(rest, &mut stops, &mut extend, &mut increment, io) {
                                return 1;
                            }
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt(io, "expand", c);
                            return 1;
                        }
                    }
                }
            }
        } else {
            files.push(a);
        }
        i += 1;
    }
    if files.is_empty() {
        files.push("-");
    }
    let uniform_w: Option<u64> = if extend.is_none() && increment.is_none() && stops.len() <= 1 {
        Some(stops.first().copied().unwrap_or(8))
    } else {
        None
    };
    let tabs = ExpandTabs { stops, extend, increment };
    let Some(mut out_f) = io.fds[1].as_deref() else { return 1 };
    let mut st = 0;
    let mut col: u64 = 0;
    let mut convert = true;
    let mut rbuf = vec![0u8; 128 * 1024];
    let mut obuf = Vec::with_capacity(256 * 1024);
    const FLUSH_AT: usize = 192 * 1024;
    const SPACES16: [u8; 16] = [b' '; 16];
    let mut wbuf: Vec<u8> = if !initial && uniform_w.is_some_and(|w| w <= 16) {
        vec![0u8; 256 * 1024 + 64]
    } else {
        Vec::new()
    };
    let mut wp: usize = 0;
    for f in files {
        let in_file = match open_in_file(f, io, cwd, "expand") {
            Ok(x) => x,
            Err(()) => { st = 1; continue; }
        };
        let mut fr = in_file.as_file();
        let mut pending = [0u8; 4];
        let mut pending_len = 0usize;
        loop {
            let n = match fr.read(&mut rbuf) {
                Ok(0) => {
                    if pending_len > 0 {
                        if wp > 0 {
                            if let Err(e) = out_f.write_all(&wbuf[..wp]) {
                                return finish_w(Err(e), st);
                            }
                            wp = 0;
                        }
                        obuf.extend_from_slice(&pending[..pending_len]);
                        col = col.saturating_add(pending_len as u64);
                    }
                    break;
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    if wp > 0 {
                        let _ = out_f.write_all(&wbuf[..wp]);
                        wp = 0;
                    }
                    if !obuf.is_empty() {
                        let _ = out_f.write_all(&obuf);
                        obuf.clear();
                    }
                    crate::applets::err_io(io, "expand", f, &e);
                    st = 1;
                    break;
                }
            };
            let chunk = &rbuf[..n];
            let mut pos = 0usize;
            if pending_len > 0 {
                let need = match pending[0] {
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF4 => 4,
                    _ => 1,
                };
                while pending_len < need && pos < chunk.len() && (chunk[pos] & 0xC0) == 0x80 {
                    pending[pending_len] = chunk[pos];
                    pending_len += 1;
                    pos += 1;
                }
                if pending_len < need && pos == chunk.len() {
                    continue;
                }
                if wp > 0 {
                    if let Err(e) = out_f.write_all(&wbuf[..wp]) {
                        return finish_w(Err(e), st);
                    }
                    wp = 0;
                }
                obuf.extend_from_slice(&pending[..pending_len]);
                if !c_locale && pending_len == need && std::str::from_utf8(&pending[..need]).is_ok() {
                    col = col.saturating_add(1);
                } else {
                    col = col.saturating_add(pending_len as u64);
                }
                pending_len = 0;
            }
            if !initial && (c_locale || chunk[pos..].is_ascii()) {
                if let Some(uw) = uniform_w.filter(|&w| w <= 16) {
                    if !obuf.is_empty() {
                        if let Err(e) = out_f.write_all(&obuf) {
                            return finish_w(Err(e), st);
                        }
                        obuf.clear();
                    }
                    let pow2 = uw.is_power_of_two();
                    let mask = uw - 1;
                    while pos < chunk.len() {
                        if wp >= 128 * 1024 {
                            if let Err(e) = out_f.write_all(&wbuf[..wp]) {
                                return finish_w(Err(e), st);
                            }
                            wp = 0;
                        }
                        let sub_end = (pos + 8192).min(chunk.len());
                        let sub = &chunk[pos..sub_end];
                        let dst = &mut wbuf[wp..wp + sub.len() * (uw as usize) + 16];
                        let mut d = 0usize;
                        for &b in sub {
                            if b == b'\t' {
                                let sp = if pow2 {
                                    (uw - (col & mask)) as usize
                                } else {
                                    (uw - (col % uw)) as usize
                                };
                                dst[d..d + 16].copy_from_slice(&SPACES16);
                                d += sp;
                                col = col.saturating_add(sp as u64);
                            } else if b == b'\n' {
                                dst[d] = b'\n';
                                d += 1;
                                col = 0;
                            } else if b == b'\x08' {
                                dst[d] = b'\x08';
                                d += 1;
                                col = col.saturating_sub(1);
                            } else {
                                dst[d] = b;
                                d += 1;
                                col = col.saturating_add(1);
                            }
                        }
                        wp += d;
                        pos = sub_end;
                    }
                } else {
                    if wp > 0 {
                        if let Err(e) = out_f.write_all(&wbuf[..wp]) {
                            return finish_w(Err(e), st);
                        }
                        wp = 0;
                    }
                    let pow2 = uniform_w.is_some_and(u64::is_power_of_two);
                    while pos < chunk.len() {
                        match memchr::memchr3(b'\t', b'\n', b'\x08', &chunk[pos..]) {
                            Some(rel) => {
                                if rel > 0 {
                                    obuf.extend_from_slice(&chunk[pos..pos + rel]);
                                    col = col.saturating_add(rel as u64);
                                    pos += rel;
                                }
                                match chunk[pos] {
                                    b'\t' => {
                                        let sp = match uniform_w {
                                            Some(w) if pow2 => w - (col & (w - 1)),
                                            Some(w) => w - (col % w),
                                            None => tabs.spaces_at(col),
                                        };
                                        push_spaces(&mut obuf, sp);
                                        col = col.saturating_add(sp);
                                    }
                                    b'\n' => {
                                        obuf.push(b'\n');
                                        col = 0;
                                    }
                                    _ => {
                                        obuf.push(b'\x08');
                                        col = col.saturating_sub(1);
                                    }
                                }
                                pos += 1;
                                if obuf.len() >= FLUSH_AT {
                                    if let Err(e) = out_f.write_all(&obuf) {
                                        return finish_w(Err(e), st);
                                    }
                                    obuf.clear();
                                }
                            }
                            None => {
                                obuf.extend_from_slice(&chunk[pos..]);
                                col = col.saturating_add((chunk.len() - pos) as u64);
                                pos = chunk.len();
                            }
                        }
                    }
                }
            } else {
                if wp > 0 {
                    if let Err(e) = out_f.write_all(&wbuf[..wp]) {
                        return finish_w(Err(e), st);
                    }
                    wp = 0;
                }
                let pow2 = uniform_w.is_some_and(u64::is_power_of_two);
                while pos < chunk.len() {
                    if !convert {
                        if let Some(rel) = memchr::memchr(b'\n', &chunk[pos..]) {
                            obuf.extend_from_slice(&chunk[pos..pos + rel + 1]);
                            pos += rel + 1;
                            col = 0;
                            convert = true;
                        } else {
                            obuf.extend_from_slice(&chunk[pos..]);
                            break;
                        }
                        if obuf.len() >= FLUSH_AT {
                            if let Err(e) = out_f.write_all(&obuf) {
                                return finish_w(Err(e), st);
                            }
                            obuf.clear();
                        }
                        continue;
                    }
                    let b = chunk[pos];
                    match b {
                        b'\t' => {
                            let sp = match uniform_w {
                                Some(w) if pow2 => w - (col & (w - 1)),
                                Some(w) => w - (col % w),
                                None => tabs.spaces_at(col),
                            };
                            push_spaces(&mut obuf, sp);
                            col = col.saturating_add(sp);
                            pos += 1;
                        }
                        b'\n' => {
                            obuf.push(b'\n');
                            col = 0;
                            convert = true;
                            pos += 1;
                        }
                        b'\x08' => {
                            obuf.push(b'\x08');
                            col = col.saturating_sub(1);
                            if initial {
                                convert = false;
                            }
                            pos += 1;
                        }
                        b' ' => {
                            let start = pos;
                            while pos < chunk.len() && chunk[pos] == b' ' {
                                pos += 1;
                            }
                            obuf.extend_from_slice(&chunk[start..pos]);
                            col = col.saturating_add((pos - start) as u64);
                        }
                        0..=0x7F => {
                            if initial {
                                convert = false;
                            } else {
                                let start = pos;
                                pos += 1;
                                while pos < chunk.len() {
                                    let c = chunk[pos];
                                    if c >= 0x80 || c == b'\t' || c == b'\n' || c == b'\x08' {
                                        break;
                                    }
                                    pos += 1;
                                }
                                obuf.extend_from_slice(&chunk[start..pos]);
                                col = col.saturating_add((pos - start) as u64);
                            }
                        }
                        _ => {
                            if initial {
                                convert = false;
                            } else if c_locale {
                                obuf.push(b);
                                col = col.saturating_add(1);
                                pos += 1;
                            } else {
                                let need = match b {
                                    0xC2..=0xDF => 2,
                                    0xE0..=0xEF => 3,
                                    0xF0..=0xF4 => 4,
                                    _ => 1,
                                };
                                if need == 1 {
                                    obuf.push(b);
                                    col = col.saturating_add(1);
                                    pos += 1;
                                } else {
                                    let mut end = pos + 1;
                                    while end < chunk.len() && end - pos < need && (chunk[end] & 0xC0) == 0x80 {
                                        end += 1;
                                    }
                                    if end - pos < need && end == chunk.len() {
                                        let plen = end - pos;
                                        pending[..plen].copy_from_slice(&chunk[pos..end]);
                                        pending_len = plen;
                                        break;
                                    }
                                    obuf.extend_from_slice(&chunk[pos..end]);
                                    if end - pos == need && std::str::from_utf8(&chunk[pos..end]).is_ok() {
                                        col = col.saturating_add(1);
                                    } else {
                                        col = col.saturating_add((end - pos) as u64);
                                    }
                                    pos = end;
                                }
                            }
                        }
                    }
                    if obuf.len() >= FLUSH_AT {
                        if let Err(e) = out_f.write_all(&obuf) {
                            return finish_w(Err(e), st);
                        }
                        obuf.clear();
                    }
                }
            }
        }
    }
    if wp > 0 {
        if let Err(e) = out_f.write_all(&wbuf[..wp]) {
            return finish_w(Err(e), st);
        }
    }
    if !obuf.is_empty() {
        if let Err(e) = out_f.write_all(&obuf) {
            return finish_w(Err(e), st);
        }
    }
    st
}

#[cfg(test)]
mod r2_unit_tests {
    use super::*;

    #[test]
    fn fold8_ascii_upper_exact_all_256() {
        for base in 0..=255u8 {
            let mut bytes = [0u8; 8];
            for lane in 0..8 {
                bytes[lane] = base.wrapping_add(lane as u8);
            }
            let got = fold8_ascii_upper(u64::from_ne_bytes(bytes)).to_ne_bytes();
            let want = bytes.map(|b| b.to_ascii_uppercase());
            assert_eq!(got, want, "mismatch for base={base}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn base64_decode_avx2_exact_all_256_lanes() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        const ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut dec_tbl = [255u8; 256];
        for (i, &c) in ENC.iter().enumerate() {
            dec_tbl[c as usize] = i as u8;
        }
        // Exhaustively verify every byte 0..=255 at every lane 0..31.
        let mut dst = [0u8; 64];
        for lane in 0..32 {
            for b in 0..=255u8 {
                let mut src = [b'A'; 32];
                src[lane] = b;
                let (ci, co) = unsafe { base64_decode_avx2(&src, &mut dst) };
                if dec_tbl[b as usize] < 64 {
                    assert_eq!((ci, co), (32, 24), "valid byte {b:#x} rejected at lane {lane}");
                    let mut exp = [0u8; 24];
                    for g in 0..8 {
                        let v0 = dec_tbl[src[g * 4] as usize];
                        let v1 = dec_tbl[src[g * 4 + 1] as usize];
                        let v2 = dec_tbl[src[g * 4 + 2] as usize];
                        let v3 = dec_tbl[src[g * 4 + 3] as usize];
                        exp[g * 3] = (v0 << 2) | (v1 >> 4);
                        exp[g * 3 + 1] = (v1 << 4) | (v2 >> 2);
                        exp[g * 3 + 2] = (v2 << 6) | v3;
                    }
                    assert_eq!(&dst[..24], &exp[..], "decode mismatch for byte {b:#x} at lane {lane}");
                } else {
                    assert_eq!((ci, co), (0, 0), "invalid byte {b:#x} accepted at lane {lane}");
                }
            }
        }
        // Verify multi-vector decode of all 64 alphabet chars mixed.
        let mut src2 = [0u8; 128];
        for i in 0..128 {
            src2[i] = ENC[(i * 7 + 3) & 63];
        }
        let mut dst2 = [0u8; 128];
        let (ci, co) = unsafe { base64_decode_avx2(&src2, &mut dst2) };
        assert_eq!((ci, co), (128, 96));
        for g in 0..32 {
            let v0 = dec_tbl[src2[g * 4] as usize];
            let v1 = dec_tbl[src2[g * 4 + 1] as usize];
            let v2 = dec_tbl[src2[g * 4 + 2] as usize];
            let v3 = dec_tbl[src2[g * 4 + 3] as usize];
            assert_eq!(dst2[g * 3], (v0 << 2) | (v1 >> 4));
            assert_eq!(dst2[g * 3 + 1], (v1 << 4) | (v2 >> 2));
            assert_eq!(dst2[g * 3 + 2], (v2 << 6) | v3);
        }
    }

    #[test]
    fn wc_utf8_chars_only_matches_std_from_utf8() {
        fn ref_count(data: &[u8]) -> u64 {
            let mut carry = [0u8; 4];
            let mut cl = 0usize;
            let (mut w, mut in_w, mut m, mut cur_l, mut max_l) = (0u64, false, 0u64, 0u64, 0u64);
            wc_utf8_chunk(data, &mut carry, &mut cl, false, false, false, true, false, &mut w, &mut in_w, &mut m, &mut cur_l, &mut max_l, true);
            m
        }
        fn fast_count_chunked(data: &[u8], chunk_sz: usize) -> u64 {
            let mut carry = [0u8; 4];
            let mut cl = 0usize;
            let mut m = 0u64;
            for ch in data.chunks(chunk_sz) {
                wc_utf8_chars_only(ch, &mut carry, &mut cl, &mut m, false);
            }
            if cl > 0 {
                wc_utf8_chars_only(&[], &mut carry, &mut cl, &mut m, true);
            }
            m
        }
        let samples: Vec<Vec<u8>> = vec![
            b"hello world 1234567890!".to_vec(),
            "hello 世界 🎉 alpha 测试 βγδ 1234567890\n".as_bytes().to_vec(),
            // Invalid sequences: overlong, surrogate, >U+10FFFF, lone continuations, truncated tails.
            vec![0x80, 0xBF, 0xC0, 0xAF, 0xC1, 0xBF, 0xC2, 0x80, 0xE0, 0x9F, 0x80, 0xE0, 0xA0, 0x80],
            vec![0xED, 0x9F, 0xBF, 0xED, 0xA0, 0x80, 0xED, 0xBF, 0xBF, 0xF0, 0x8F, 0x80, 0x80, 0xF0, 0x90, 0x80, 0x80],
            vec![0xF4, 0x8F, 0xBF, 0xBF, 0xF4, 0x90, 0x80, 0x80, 0xF5, 0x80, 0x80, 0x80, 0xFF, b'A'],
            vec![0xE4, 0xB8, b'A', 0xF0, 0x9F, 0x98, b'B', 0xE4, 0xB8],
            // Deterministic pseudo-random mix of valid UTF-8 + arbitrary bytes.
            {
                let mut v = Vec::new();
                let mut st = 0x1234_5678u32;
                for i in 0..400 {
                    st = st.wrapping_mul(1664525).wrapping_add(1013904223);
                    match i % 5 {
                        0 => v.extend_from_slice("世界".as_bytes()),
                        1 => v.extend_from_slice("🚀".as_bytes()),
                        2 => v.extend_from_slice(b"abcdefghij"),
                        3 => v.push((st >> 24) as u8),
                        _ => {
                            v.push((st >> 24) as u8);
                            v.push((st >> 16) as u8);
                        }
                    }
                }
                v
            },
        ];
        for (si, s) in samples.iter().enumerate() {
            let want = ref_count(s);
            for &csz in &[1usize, 2, 3, 4, 5, 7, 13, 64, 4096] {
                let got = fast_count_chunked(s, csz);
                assert_eq!(got, want, "sample {si} chunk_sz={csz} mismatch");
            }
        }
    }
}
