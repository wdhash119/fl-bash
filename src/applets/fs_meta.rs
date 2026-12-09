//! File metadata applets: `stat`, `file`, `readlink`, `chmod`, `chgrp`, `chown`, `install`, `tree`.
//!
//! Windows has no POSIX mode bits, owner names in `st_mode`, or inode numbers in the Unix sense.
//! The mode shown here (and the mode `chmod` writes back) follows `ls -l`: a directory or a
//! `.exe`/`.bat`/`.cmd`/`.com` file is `0755` (`0555` when read-only), any other file `0644`
//! (`0444`). `chmod`/`chown` therefore emulate POSIX on Windows: `chmod` maps the write bits to
//! the read-only attribute, `chown`/`chgrp` accept and validate the operand and succeed without
//! touching the security descriptor (the same choice MSYS2 makes, so install scripts keep working).
use crate::applets::sys_ops;
use crate::path;
use crate::shell::Io;
use std::fs::{self, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The first `want` bytes of a file (the whole file when it is shorter).
fn read_head(native: &Path, want: u64) -> Vec<u8> {
    let mut buf = vec![];
    if let Ok(mut f) = fs::File::open(native) {
        let _ = (&mut f).take(want).read_to_end(&mut buf);
    }
    buf
}

/// Owner and group names for `stat`. The C library lookups keep pointers to a static buffer, so
/// they are serialized (the same reason `ls -l` holds `UNIX_ID_LOCK`).
#[cfg(unix)]
fn id_names(uid: u32, gid: u32) -> (String, String) {
    static ID_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = ID_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let name = |p: *mut libc::passwd, g: *mut libc::group| -> String {
        if !p.is_null() && unsafe { (*p).pw_name.ne(&std::ptr::null()) } {
            return unsafe { std::ffi::CStr::from_ptr((*p).pw_name) }.to_string_lossy().into_owned();
        }
        if !g.is_null() && unsafe { (*g).gr_name.ne(&std::ptr::null()) } {
            return unsafe { std::ffi::CStr::from_ptr((*g).gr_name) }.to_string_lossy().into_owned();
        }
        String::new()
    };
    unsafe { (name(libc::getpwuid(uid as _), std::ptr::null_mut()), name(std::ptr::null_mut(), libc::getgrgid(gid as _))) }
}

// ------------------------------------------------------------------ metadata helpers

/// Permission bits used for display and by `chmod`.
fn mode_of(p: &Path, m: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let ro = m.permissions().readonly();
        if m.is_dir() || is_win_exe(p) {
            if ro {
                0o555
            } else {
                0o755
            }
        } else if ro {
            0o444
        } else {
            0o644
        }
    }
}

#[cfg(not(unix))]
fn is_win_exe(p: &Path) -> bool {
    let n = p.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    n.ends_with(".exe") || n.ends_with(".bat") || n.ends_with(".cmd") || n.ends_with(".com")
}

/// GNU's `%A` / `ls -l` permission string for a mode (setuid/setgid/sticky included).
fn perm_str(mode: u32) -> String {
    let mut s = [b'-'; 9];
    if mode & 0o400 != 0 {
        s[0] = b'r';
    }
    if mode & 0o200 != 0 {
        s[1] = b'w';
    }
    s[2] = match (mode & 0o100 != 0, mode & 0o4000 != 0) {
        (true, true) => b's',
        (false, true) => b'S',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    if mode & 0o040 != 0 {
        s[3] = b'r';
    }
    if mode & 0o020 != 0 {
        s[4] = b'w';
    }
    s[5] = match (mode & 0o010 != 0, mode & 0o2000 != 0) {
        (true, true) => b's',
        (false, true) => b'S',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    if mode & 0o004 != 0 {
        s[6] = b'r';
    }
    if mode & 0o002 != 0 {
        s[7] = b'w';
    }
    s[8] = match (mode & 0o001 != 0, mode & 0o1000 != 0) {
        (true, true) => b't',
        (false, true) => b'T',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    String::from_utf8(s.to_vec()).unwrap()
}

/// (seconds, nanoseconds) since the Unix epoch, or `None` for a timestamp before 1970.
fn unix_time(t: SystemTime) -> Option<(i64, u32)> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((d.as_secs() as i64, d.subsec_nanos())),
        Err(_) => None,
    }
}

fn offset_str(off: i64) -> String {
    let sign = if off < 0 {
        '-'
    } else {
        '+'
    };
    let a = off.abs();
    format!("{}{:02}{:02}", sign, a / 3600, (a % 3600) / 60)
}

/// GNU's `%y` / `%Y` timestamp: `2026-12-09 12:00:00.000000000 +0800`.
fn fmt_stamp(secs: i64, nanos: u32, utc: bool) -> String {
    let (off, _, _) = sys_ops::resolve_tz_at(None, utc, secs);
    let local = secs + off;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let (y, mo, d) = sys_ops::civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:09} {}",
        y,
        mo,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        nanos,
        offset_str(off)
    )
}

/// GNU's `%F` type word.
fn type_word(m: &Metadata, size: u64) -> String {
    let ft = m.file_type();
    if ft.is_symlink() {
        return "symbolic link".into();
    }
    if ft.is_dir() {
        return "directory".into();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_block_device() {
            return "block special file".into();
        }
        if ft.is_char_device() {
            return "character special file".into();
        }
        if ft.is_fifo() {
            return "fifo".into();
        }
        if ft.is_socket() {
            return "socket".into();
        }
    }
    if size == 0 {
        "regular empty file".into()
    } else {
        "regular file".into()
    }
}

/// The file system a path lives on, as `stat -c %m` prints it.
fn mount_of(native: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path::to_posix(native);
        let ch: Vec<char> = s.chars().collect();
        if s.starts_with("//") {
            // UNC \\server\share\x -> //server/share
            let mut n = 0;
            for (i, c) in ch.iter().enumerate().skip(2) {
                if *c == '/' {
                    n += 1;
                    if n == 2 {
                        return s[..i].to_string();
                    }
                }
            }
            s
        } else if ch.len() >= 3 && ch[0] == '/' && ch[2] == '/' {
            format!("/{}", ch[1])
        } else {
            "/".into()
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let here = match fs::metadata(native) {
            Ok(m) => m.dev(),
            Err(_) => return "/".into(),
        };
        let mut cur = native.to_path_buf();
        let mut last = PathBuf::from("/");
        while let Some(parent) = cur.parent() {
            match fs::metadata(parent) {
                Ok(m) if m.dev() == here => last = parent.to_path_buf(),
                _ => break,
            }
            cur = parent.to_path_buf();
        }
        path::to_posix(&last)
    }
}

// ------------------------------------------------------------------ stat

struct Info {
    disp: String,
    native: PathBuf,
    size: u64,
    blocks: u64,
    ioblock: u64,
    dev: u64,
    inode: u64,
    nlink: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    uname: String,
    gname: String,
    atime: Option<(i64, u32)>,
    mtime: Option<(i64, u32)>,
    ctime: Option<(i64, u32)>,
    btime: Option<(i64, u32)>,
    word: String,
    mount: String,
}

impl Info {
    fn collect(disp: &str, native: &Path, deref: bool) -> Result<Info, std::io::Error> {
        let m = if deref {
            fs::metadata(native)?
        } else {
            fs::symlink_metadata(native)?
        };
        let size = m.len();
        let mode = mode_of(native, &m);
        let mut i = Info {
            disp: disp.to_string(),
            native: native.to_path_buf(),
            size,
            blocks: size.div_ceil(512),
            ioblock: 4096,
            dev: 0,
            inode: 0,
            nlink: 1,
            mode,
            uid: 0,
            gid: 0,
            uname: "user".into(),
            gname: "user".into(),
            atime: unix_time(m.accessed()?),
            mtime: unix_time(m.modified()?),
            ctime: None,
            btime: m.created().ok().and_then(|t| unix_time(t)),
            word: type_word(&m, size),
            mount: mount_of(native),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            i.dev = m.dev();
            i.inode = m.ino();
            i.nlink = m.nlink();
            i.blocks = m.blocks();
            i.ioblock = m.blksize() as u64;
            i.uid = m.uid();
            i.gid = m.gid();
            i.ctime = Some((m.ctime(), m.ctime_nsec() as u32));
            let (un, gn) = id_names(i.uid, i.gid);
            if !un.is_empty() {
                i.uname = un;
            }
            if !gn.is_empty() {
                i.gname = gn;
            }
        }
        #[cfg(windows)]
        {
            // NTFS has no POSIX device/inode pair, so the Unix-only directives (`%d', `%D',
            // `%i') report 0 here; `%s', `%a', `%F', `%y' and friends work on both platforms.
            i.dev = 0;
            i.inode = 0;
            // No ctime on NTFS: creation time is the closest analogue.
            i.ctime = i.btime;
        }
        if i.ctime.is_none() {
            i.ctime = i.mtime;
        }
        Ok(i)
    }

    /// One `stat` directive value; `None` = not a directive this build knows.
    fn directive(&self, c: char) -> Option<String> {
        let t = |v: Option<(i64, u32)>| v.map(|(s, _)| s.to_string()).unwrap_or_else(|| "-".into());
        let stamp = |v: Option<(i64, u32)>| match v {
            Some((s, n)) => fmt_stamp(s, n, false),
            None => "-".into(),
        };
        Some(match c {
            'a' => format!("{:o}", self.mode),
            'A' => perm_str(self.mode),
            'b' => self.blocks.to_string(),
            'B' => "512".into(),
            'c' => t(self.ctime),
            'd' => self.dev.to_string(),
            'D' => format!("{:x}", self.dev),
            'f' => format!("{:x}", self.mode),
            'F' => self.word.clone(),
            'g' => self.gid.to_string(),
            'G' => self.gname.clone(),
            'h' => self.nlink.to_string(),
            'i' => self.inode.to_string(),
            'm' => self.mount.clone(),
            'n' => self.disp.clone(),
            'o' => self.ioblock.to_string(),
            's' => self.size.to_string(),
            'T' => self.type_detail(),
            't' => format!("{:x}", (self.dev >> 8) & 0xff),
            'u' => self.uid.to_string(),
            'U' => self.uname.clone(),
            'w' => stamp(self.btime),
            'W' => t(self.btime),
            'x' => stamp(self.atime),
            'X' => t(self.atime),
            'y' => stamp(self.mtime),
            'Y' => t(self.mtime),
            'z' | 'Z' | 'C' => "-".into(),
            _ => return None,
        })
    }

    /// GNU's `%T`: the file(1)-style type word (only reads the file when asked for).
    fn type_detail(&self) -> String {
        match fs::symlink_metadata(&self.native) {
            Ok(m) if m.is_dir() => "directory".into(),
            Ok(m) if m.file_type().is_symlink() => "symbolic link".into(),
            Ok(m) if m.len() == 0 => "empty".into(),
            _ => describe(&read_head(&self.native, 8192), self.size),
        }
    }

    /// GNU's default multi-line layout.
    fn render_default(&self) -> String {
        let t = |v: Option<(i64, u32)>| match v {
            Some((s, n)) => fmt_stamp(s, n, false),
            None => "-".into(),
        };
        format!(
            "  File: {}\n  Size: {:<14}\tBlocks: {:<9}\tIO Block: {:<6}\t{}\nDevice: {:016x}h/{:<11}\tInode: {:<11}  Links: {}\nAccess: ({:04o}/{:>10})  Uid: ({:>5}/{:>8})   Gid: ({:>5}/{:>8})\nAccess: {}\nModify: {}\nChange: {}\n Birth: {}\n",
            self.disp,
            self.size,
            self.blocks,
            self.ioblock,
            self.word,
            self.dev,
            self.dev,
            self.inode,
            self.nlink,
            self.mode,
            perm_str(self.mode),
            self.uid,
            self.uname,
            self.gid,
            self.gname,
            t(self.atime),
            t(self.mtime),
            t(self.ctime),
            t(self.btime),
        )
    }
}

/// Expand a `stat` format string. `escapes` is false for `--printf` (which still expands
/// backslash escapes; the difference from `-c`/`--format` is only the added newline).
fn expand_format(fmt: &str, info: &Info, io: &Io) -> Option<String> {
    let b = fmt.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if i + 1 < b.len() => {
                i += 1;
                let esc = match b[i] {
                    b'n' => '\n',
                    b't' => '\t',
                    b'r' => '\r',
                    b'0' => '\0',
                    b'\\' => '\\',
                    b'a' => '\x07',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'v' => '\x0b',
                    c => {
                        out.push('\\');
                        c as char
                    }
                };
                out.push(esc);
                i += 1;
            }
            b'%' if i + 1 < b.len() => {
                i += 1;
                let mut neg = false;
                let mut pad = ' ';
                while i < b.len() && matches!(b[i], b'-' | b'0' | b'+' | b' ' | b'#') {
                    if b[i] == b'-' {
                        neg = true;
                    } else if b[i] == b'0' {
                        pad = '0';
                    }
                    i += 1;
                }
                let wstart = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                let width: usize = fmt[wstart..i].parse().unwrap_or(0);
                if i >= b.len() {
                    out.push('%');
                    break;
                }
                let c = fmt[i..].chars().next().unwrap();
                i += c.len_utf8();
                if c == '%' {
                    out.push('%');
                    continue;
                }
                let v = match info.directive(c) {
                    Some(v) => v,
                    None => {
                        io.err(&format!("stat: '%{}': unrecognized directive\n", c));
                        return None;
                    }
                };
                if width == 0 {
                    out.push_str(&v);
                } else if neg {
                    out.push_str(&v);
                    for _ in v.chars().count()..width {
                        out.push(pad);
                    }
                } else {
                    for _ in v.chars().count()..width {
                        out.push(pad);
                    }
                    out.push_str(&v);
                }
            }
            _ => {
                let c = fmt[i..].chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    Some(out)
}

/// `stat [-L] [-c FORMAT | --format=FORMAT | --printf=FORMAT] FILE...`
pub fn stat(args: &[String], io: &Io, cwd: &Path) -> i32 {
    const USAGE: &str = "Usage: stat [OPTION]... FILE...\nDisplay file (default) or file system status.\n\n  -L, --dereference     follow links\n  -c, --format=FORMAT   use the specified FORMAT instead of the default\n      --printf=FORMAT   like --format, but interpret backslash escapes, and do not\n                        output a mandatory trailing newline\n  -f, --file-system     display file system status instead of file status\n";
    let mut deref = false;
    let mut fmt: Option<(String, bool)> = None;
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "-L" || a == "--dereference" {
                deref = true;
            } else if a == "-f" || a == "--file-system" {
                io.err("stat: -f/--file-system is not supported\n");
                return 1;
            } else if a == "-c" || a == "--format" {
                i += 1;
                match args.get(i) {
                    Some(v) => fmt = Some((v.clone(), true)),
                    None => {
                        io.err("stat: option requires an argument\nTry 'stat --help' for more information.\n");
                        return 1;
                    }
                }
            } else if a == "--printf" {
                i += 1;
                match args.get(i) {
                    Some(v) => fmt = Some((v.clone(), false)),
                    None => {
                        io.err("stat: option '--printf' requires an argument\n");
                        return 1;
                    }
                }
            } else if let Some(v) = a.strip_prefix("--format=") {
                fmt = Some((v.to_string(), true));
            } else if let Some(v) = a.strip_prefix("--printf=") {
                fmt = Some((v.to_string(), false));
            } else if a == "--help" {
                io.out(USAGE);
                return 0;
            } else if a == "--version" {
                io.out("stat (flash-sh)\n");
                return 0;
            } else if a.starts_with("--") {
                io.err(&format!("stat: unrecognized option '{}'\n", a));
                return 1;
            } else {
                // bundled single letters; GNU also tolerates the obsolete -d/-t as no-ops
                for c in a[1..].chars() {
                    match c {
                        'L' => deref = true,
                        'd' | 't' | 'A' | 'i' | 'n' => {}
                        _ => {
                            io.err(&format!("stat: unrecognized option -- '{}'\n", c));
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
        io.err("stat: missing operand\nTry 'stat --help' for more information.\n");
        return 1;
    }
    let mut st = 0;
    for f in &files {
        let native = path::resolve(cwd, f);
        let info = match Info::collect(f, &native, deref) {
            Ok(v) => v,
            Err(e) => {
                io.err(&format!("stat: cannot stat '{}': {}\n", f, crate::shell::io_err_text(&e)));
                st = 1;
                continue;
            }
        };
        let text = match &fmt {
            Some((p, nl)) => match expand_format(p, &info, io) {
                Some(s) => {
                    if *nl {
                        s + "\n"
                    } else {
                        s
                    }
                }
                None => return 1,
            },
            None => info.render_default(),
        };
        if !io.out(&text) {
            return 141;
        }
    }
    st
}

// ------------------------------------------------------------------ file

/// (mime type, charset) of the leading bytes.
fn magic_mime(b: &[u8]) -> (String, String) {
    let starts = |sig: &[u8]| b.starts_with(sig);
    if starts(b"\x7fELF") {
        return ("application/x-executable".into(), "binary".into());
    }
    if starts(b"MZ") {
        return ("application/vnd.microsoft.portable-executable".into(), "binary".into());
    }
    if starts(b"\x1f\x8b") {
        return ("application/gzip".into(), "binary".into());
    }
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") {
        return ("application/zip".into(), "binary".into());
    }
    if starts(b"\x89PNG\r\n\x1a\n") {
        return ("image/png".into(), "binary".into());
    }
    if starts(b"\xff\xd8\xff") {
        return ("image/jpeg".into(), "binary".into());
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return ("image/gif".into(), "binary".into());
    }
    if starts(b"%PDF-") {
        return ("application/pdf".into(), "binary".into());
    }
    if starts(b"BZh") {
        return ("application/x-bzip2".into(), "binary".into());
    }
    if starts(b"\xfd7zXZ\x00") {
        return ("application/x-xz".into(), "binary".into());
    }
    if starts(b"\x28\xb5\x2f\xfd") {
        return ("application/zstd".into(), "binary".into());
    }
    if starts(b"7z\xbc\xaf\x27\x1c") {
        return ("application/x-7z-compressed".into(), "binary".into());
    }
    if starts(b"Rar!\x1a\x07") {
        return ("application/x-rar-compressed".into(), "binary".into());
    }
    if starts(b"\0asm") {
        return ("application/wasm".into(), "binary".into());
    }
    if starts(b"ID3") || (b.len() > 1 && b[0] == 0xff && (b[1] & 0xe0) == 0xe0) {
        return ("audio/mpeg".into(), "binary".into());
    }
    if b.len() > 261 && &b[257..262] == b"ustar" {
        return ("application/x-tar".into(), "binary".into());
    }
    if b.len() > 12 && &b[4..8] == b"ftyp" {
        return ("video/mp4".into(), "binary".into());
    }
    if b.len() > 8 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return ("image/webp".into(), "binary".into());
    }
    if b.iter().all(|&c| c < 0x80) {
        let ascii = !b.iter().any(|&c| c < 0x20 && c != b'\t' && c != b'\n' && c != b'\r') && !b.contains(&0);
        if ascii {
            return ("text/plain".into(), "us-ascii".into());
        }
        return ("application/octet-stream".into(), "binary".into());
    }
    match std::str::from_utf8(b) {
        Ok(_) => ("text/plain".into(), "utf-8".into()),
        Err(_) => ("application/octet-stream".into(), "binary".into()),
    }
}

/// True when the buffer holds a line longer than GNU file(1)'s "very long lines" threshold.
fn line_too_long(b: &[u8]) -> bool {
    let limit = 4096;
    let mut run = 0usize;
    for c in b {
        if *c == b'\n' {
            if run > limit {
                return true;
            }
            run = 0;
        } else {
            run += 1;
            if run > limit {
                return true;
            }
        }
    }
    false
}

/// A short human description of the leading bytes (GNU `file` subset).
fn describe(b: &[u8], size: u64) -> String {
    let has = |sig: &[u8]| b.starts_with(sig);
    if has(b"\x7fELF") && b.len() > 18 {
        let class = if b[4] == 2 {
            "64-bit"
        } else {
            "32-bit"
        };
        let kind = match b[16] {
            2 => "executable",
            3 => "shared object",
            4 => "core file",
            _ => "object",
        };
        let arch = match u16::from_le_bytes([b[18], b[19]]) {
            0x3e => "x86-64",
            3 => "Intel 80386",
            0x28 => "ARM",
            0xf7 => "ARM aarch64",
            0xb7 => "AArch64",
            0xf3 => "RISC-V",
            _ => "unknown",
        };
        return format!("ELF {} LSB {}, {}", class, kind, arch);
    }
    if has(b"MZ") && b.len() > 0x40 {
        let pe = u32::from_le_bytes([b[0x3c], b[0x3d], b[0x3e], b[0x3f]]) as usize;
        if pe + 26 < b.len() && &b[pe..pe + 4] == b"PE\0\0" {
            let machine = u16::from_le_bytes([b[pe + 4], b[pe + 5]]);
            let opts = pe + 24;
            let magic = u16::from_le_bytes([b[opts], b[opts + 1]]);
            let chars = u16::from_le_bytes([b[pe + 22], b[pe + 23]]);
            let subsystem = if opts + 68 < b.len() {
                u16::from_le_bytes([b[opts + 68], b[opts + 69]])
            } else {
                0
            };
            let pe_kind = if magic == 0x20b {
                "PE32+"
            } else {
                "PE32"
            };
            let obj = if chars & 0x2000 != 0 {
                "DLL"
            } else if subsystem == 2 {
                "executable (GUI)"
            } else {
                "executable (console)"
            };
            let arch = match machine {
                0x8664 => "x86-64",
                0x14c => "Intel 80386",
                0xaa64 => "ARM aarch64",
                _ => "unknown",
            };
            return format!("{} {} {}, for MS Windows", pe_kind, obj, arch);
        }
        return "DOS/Windows executable (MZ)".into();
    }
    if has(b"\x1f\x8b") {
        return "gzip compressed data".into();
    }
    if has(b"PK\x03\x04") {
        return "Zip archive data".into();
    }
    if has(b"PK\x05\x06") {
        return "Zip archive data, empty".into();
    }
    if has(b"\x89PNG\r\n\x1a\n") && b.len() > 24 {
        let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
        return format!("PNG image data, {} x {}", w, h);
    }
    if has(b"\xff\xd8\xff") {
        return "JPEG image data".into();
    }
    if has(b"GIF87a") || has(b"GIF89a") {
        return "GIF image data".into();
    }
    if has(b"%PDF-") {
        let v = b[5..std::cmp::min(b.len(), 8)]
            .iter()
            .map(|c| *c as char)
            .collect::<String>();
        return format!("PDF document, version {}", v);
    }
    if has(b"BZh") {
        return "bzip2 compressed data".into();
    }
    if has(b"\xfd7zXZ\x00") {
        return "XZ compressed data".into();
    }
    if has(b"\x28\xb5\x2f\xfd") {
        return "zstd compressed data".into();
    }
    if has(b"7z\xbc\xaf\x27\x1c") {
        return "7-zip archive data".into();
    }
    if has(b"Rar!\x1a\x07") {
        return "RAR archive data".into();
    }
    if has(b"\0asm") && b.len() > 7 {
        let v = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        return format!("WebAssembly (wasm) binary module version 0x{:x}", v);
    }
    if has(b"ID3") {
        return "Audio MP3 (ID3 tag)".into();
    }
    if b.len() > 261 && &b[257..262] == b"ustar" {
        if b.len() > 265 && &b[257..263] == b"ustar " {
            return "POSIX tar archive".into();
        }
        return "POSIX tar archive (GNU)".into();
    }
    if b.len() > 12 && &b[4..8] == b"ftyp" {
        let brand = b[8..12].iter().map(|c| *c as char).collect::<String>();
        return format!("ISO Media/MP4 data, brand {}", brand);
    }
    if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return "RIFF/WEBP (Web Picture), WebP image data".into();
    }
    if b.len() > 3 && &b[0..3] == b"BM" {
        return "MS Windows bitmap (BMP) image data".into();
    }
    if b.contains(&0) {
        if size < 4096 {
            return "very short file (no magic)".into();
        }
        return "data".into();
    }
    let crlf = b.windows(2).any(|w| w == b"\r\n");
    let bare_lf = b.starts_with(b"\n") || b.windows(2).any(|w| w[0] != b'\r' && w[1] == b'\n');
    let ends = match (crlf, bare_lf) {
        (true, true) => ", with CRLF, LF line terminators",
        (true, false) => ", with CRLF line terminators",
        _ => "",
    };
    let long_s = if line_too_long(b) {
        ", with very long lines"
    } else {
        ""
    };
    let suffix = format!("{}{}", long_s, ends);
    if b.iter().all(|&c| c < 0x80) {
        if b.iter().any(|&c| c < 0x20 && c != b'\t' && c != b'\n' && c != b'\r') {
            return "data".into();
        }
        return format!("ASCII text{}", suffix);
    }
    match std::str::from_utf8(b) {
        Ok(_) => format!("Unicode text, UTF-8 text{}", suffix),
        Err(_) => "data".into(),
    }
}

/// `file [-b] [-i|--mime-type] [-h] FILE...` (GNU file subset: magic table + text sniff).
pub fn file_cmd(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut brief = false;
    let mut mime = false;
    let mut mime_type = false;
    let mut no_deref = false;
    let mut sep = ": ".to_string();
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "-b" || a == "--brief" || a == "-B" {
                brief = true;
            } else if a == "-h" || a == "--no-dereference" {
                no_deref = true;
            } else if a == "-i" {
                mime = true;
            } else if a == "--mime-type" {
                mime_type = true;
            } else if a == "--mime-encoding" {
                mime = true;
            } else if a == "--mime" {
                mime = true;
                brief = true;
            } else if a == "-L" {
                no_deref = false;
            } else if a == "-n" || a == "-k" || a == "-c" {
                // separator/no-check options: accepted, `-F` style separators handled below
            } else if a == "-F" || a == "--separator" {
                i += 1;
                sep = args.get(i).cloned().unwrap_or_else(|| ": ".into());
            } else if let Some(v) = a.strip_prefix("--separator=") {
                sep = v.to_string();
            } else if a == "-e" || a.starts_with("-e") || a == "-E" {
                // class exclusions are accepted and ignored
            } else if a == "--help" {
                io.out("Usage: file [OPTION]... FILE...\nDetermine file type.\n\n  -b, --brief     do not include file names in the output\n  -h, --no-dereference   do not follow symbolic links\n  -i, --mime    print an MIME type string (with charset)\n      --mime-type        print the MIME type only\n");
                return 0;
            } else if a == "--version" {
                io.out("file (flash-sh)\n");
                return 0;
            } else if a.starts_with("--") {
                io.err(&format!("file: unrecognized option '{}'\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'b' | 'B' => brief = true,
                        'h' => no_deref = true,
                        'i' => mime = true,
                        'L' => no_deref = false,
                        'e' | 'E' | 'n' | 'k' | 'c' | 'z' | '0' | 'N' | 'p' | 's' | 'v' => {}
                        _ => {
                            io.err(&format!("file: unrecognized option -- '{}'\n", c));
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
        io.err("file: no files specified\nTry 'file --help' for more information.\n");
        return 1;
    }
    let st = 0;
    for f in &files {
        let native = path::resolve(cwd, f);
        let m = if no_deref {
            fs::symlink_metadata(&native)
        } else {
            fs::metadata(&native).or_else(|_| fs::symlink_metadata(&native))
        };
        let m = match m {
            Ok(m) => m,
            Err(e) => {
                io.err(&format!("{}: cannot open `{}' ({})\n", f, f, crate::shell::io_err_text(&e)));
                continue;
            }
        };
        let label = if brief {
            String::new()
        } else {
            format!("{}{}", f, sep)
        };
        if m.is_dir() {
            let d = if mime || mime_type {
                "inode/directory".to_string()
            } else {
                "directory".to_string()
            };
            io.out(&format!("{}{}\n", label, d));
            continue;
        }
        if m.file_type().is_symlink() {
            let t = fs::read_link(&native).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
            let d = if mime || mime_type {
                "text/plain".to_string()
            } else {
                format!("symbolic link to {}", path::to_posix(Path::new(&t)))
            };
            io.out(&format!("{}{}\n", label, d));
            continue;
        }
        let mut buf = vec![];
        match fs::File::open(&native) {
            Ok(mut rd) => {
                let _ = (&mut rd).take(8192).read_to_end(&mut buf);
            }
            Err(e) => {
                io.err(&format!("{}: cannot open `{}' ({})\n", f, f, crate::shell::io_err_text(&e)));
                continue;
            }
        }
        if m.len() == 0 {
            let d = if mime || mime_type {
                "inode/x-empty".to_string()
            } else {
                "empty".to_string()
            };
            io.out(&format!("{}{}\n", label, d));
            continue;
        }
        if mime_type {
            io.out(&format!("{}\n", magic_mime(&buf).0));
            continue;
        }
        if mime {
            let (t, cs) = magic_mime(&buf);
            io.out(&format!("{}{}; charset={}\n", label, t, cs));
            continue;
        }
        io.out(&format!("{}{}\n", label, describe(&buf, m.len())));
    }
    st
}

// ------------------------------------------------------------------ readlink

/// Strip the `\\?\` verbatim prefix that `fs::canonicalize` returns on Windows.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().into_owned();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

/// Canonicalize like GNU `readlink -f` (all but the last component must exist), `-e` (all
/// components must exist) or `-m` (nothing has to exist).
fn canonicalize(abs: &Path, mode: char) -> Result<PathBuf, std::io::Error> {
    match mode {
        'e' => fs::canonicalize(abs).map(strip_verbatim),
        'f' => {
            let name = abs
                .file_name()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid argument"))?;
            let parent = abs.parent().unwrap_or(Path::new("."));
            let mut out = fs::canonicalize(parent).map(strip_verbatim)?;
            out.push(name);
            Ok(out)
        }
        _ => {
            if let Ok(c) = fs::canonicalize(abs) {
                return Ok(strip_verbatim(c));
            }
            // the deepest existing ancestor, then the remaining components verbatim
            let mut cur = path::normalize(abs);
            let mut tail: Vec<std::ffi::OsString> = vec![];
            while let Some(name) = cur.file_name().map(|x| x.to_os_string()) {
                if let Ok(c) = fs::canonicalize(&cur) {
                    let mut out = strip_verbatim(c);
                    for t in tail.into_iter().rev() {
                        out.push(t);
                    }
                    return Ok(out);
                }
                tail.push(name);
                if !cur.pop() {
                    break;
                }
            }
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory"))
        }
    }
}

/// `readlink [-n] [-z] [-f|-e|-m] NAME...` — print the target of a symbolic link, or with
/// `-f`/`-e`/`-m` the resolved path (`-f` is the usual `readlink -f` idiom for "absolute path";
/// `realpath` does the same thing). Like GNU readlink, most errors are silent unless `-v` is
/// given, and a name that is not a link simply produces no output.
pub fn readlink(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut nonl = false;
    let mut zero = false;
    let mut quiet = true;
    let mut mode = '\0';
    let mut names: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: readlink [OPTION]... NAME...\nPrint the target of a symbolic link, or the resolved file name.\n\n  -f, --canonicalize            resolve every symlink in every component (all but the\n                            last component must exist)\n  -e, --canonicalize-existing resolve every symlink; all components must exist\n  -m, --canonicalize-missing  resolve a name as if the components existed\n  -n, --no-newline            do not output the closing delimiter\n  -z, --zero                  end each output line with NUL\n");
                return 0;
            } else if a == "--version" {
                io.out("readlink (flash-sh)\n");
                return 0;
            } else if a == "--canonicalize" {
                mode = 'f';
            } else if a == "--canonicalize-existing" {
                mode = 'e';
            } else if a == "--canonicalize-missing" {
                mode = 'm';
            } else if a == "--no-newline" {
                nonl = true;
            } else if a == "--zero" {
                zero = true;
            } else if a == "--quiet" || a == "--silent" {
                quiet = true;
            } else if a.starts_with("--") {
                io.err(&format!("readlink: unrecognized option '{}'\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'f' => mode = 'f',
                        'e' => mode = 'e',
                        'm' => mode = 'm',
                        'n' => nonl = true,
                        'z' => zero = true,
                        'q' | 's' => quiet = true,
                        'v' => quiet = false,
                        _ => {
                            io.err(&format!("readlink: invalid option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            names.push(a.to_string());
        }
        i += 1;
    }
    if names.is_empty() {
        io.err("readlink: missing operand\nTry 'readlink --help' for more information.\n");
        return 1;
    }
    let sep = if nonl {
        ""
    } else if zero {
        "\0"
    } else {
        "\n"
    };
    let mut st = 0;
    for n in &names {
        let native = path::resolve(cwd, n);
        let out = if mode == '\0' {
            match fs::symlink_metadata(&native) {
                Ok(m) if m.file_type().is_symlink() => match fs::read_link(&native) {
                    Ok(t) => {
                        let ts = t.to_string_lossy().into_owned();
                        let abs = t.is_absolute() || (path::IS_WIN && (ts.len() > 2 && ts.as_bytes()[1] == b':'));
                        Ok(if abs { path::to_posix(&t) } else { ts })
                    }
                    Err(e) => Err(crate::shell::io_err_text(&e)),
                },
                Ok(_) => Err("Invalid argument".into()),
                Err(e) => Err(crate::shell::io_err_text(&e)),
            }
        } else {
            match canonicalize(&native, mode) {
                Ok(p) => Ok(path::to_posix(&p)),
                Err(e) => Err(crate::shell::io_err_text(&e)),
            }
        };
        match out {
            Ok(s) => {
                if !io.out(&format!("{}{}", s, sep)) {
                    return 141;
                }
            }
            Err(msg) => {
                if !quiet {
                    io.err(&format!("readlink: {}: {}\n", n, msg));
                }
                st = 1;
            }
        }
    }
    st
}

// ------------------------------------------------------------------ chmod

/// One symbolic-mode clause: which classes (`who`), the operator, and the permission letters.
/// `omitted` marks a clause with no `who` part (`+x`), the only case where GNU chmod lets the
/// umask discard bits.
struct Clause {
    who: u32,
    op: char,
    items: Vec<char>,
    omitted: bool,
}

/// Apply symbolic clauses to a mode, as GNU chmod does.
fn apply_clauses(cur: u32, dir: bool, clauses: &[Clause], umask: u32) -> u32 {
    let mut m = cur;
    for cl in clauses {
        let off = if cl.omitted { umask & 0o777 } else { 0 };
        for ci in 0..3u32 {
            if cl.who & (1 << ci) == 0 {
                continue;
            }
            let sh = 6 - ci * 3;
            let (mut v, mut sp, mut mask) = (0u32, 0u32, 7u32 << sh);
            for &p in &cl.items {
                match p {
                    'r' => v |= 4 << sh,
                    'w' => v |= 2 << sh,
                    'x' => v |= 1 << sh,
                    'X' => {
                        if dir || m & 0o111 != 0 {
                            v |= 1 << sh;
                        }
                    }
                    's' => {
                        if ci == 0 {
                            sp |= 0o4000;
                            mask |= 0o4000;
                        } else if ci == 1 {
                            sp |= 0o2000;
                            mask |= 0o2000;
                        }
                    }
                    't' => {
                        if ci == 2 {
                            sp |= 0o1000;
                            mask |= 0o1000;
                        }
                    }
                    'u' | 'g' | 'o' => {
                        let src = match p {
                            'u' => 6,
                            'g' => 3,
                            _ => 0,
                        };
                        v |= ((m >> src) & 7) << sh;
                    }
                    _ => {}
                }
            }
            m = match cl.op {
                '=' => (m & !mask) | ((v | sp) & !off),
                '+' => m | ((v | sp) & !off),
                _ => m & !(v | sp),
            };
        }
    }
    m
}

fn parse_symbolic(s: &str) -> Result<Vec<Clause>, ()> {
    let mut clauses = vec![];
    for part in s.split(',') {
        let ch: Vec<char> = part.chars().collect();
        let mut i = 0;
        let mut who = 0u32;
        while i < ch.len() && matches!(ch[i], 'u' | 'g' | 'o' | 'a') {
            match ch[i] {
                'u' => who |= 1,
                'g' => who |= 2,
                'o' => who |= 4,
                _ => who |= 7,
            }
            i += 1;
        }
        let omitted = who == 0;
        if omitted {
            who = 7;
        }
        if i >= ch.len() {
            return Err(());
        }
        let op = ch[i];
        if !matches!(op, '=' | '+' | '-') {
            return Err(());
        }
        let items: Vec<char> = ch[i + 1..].to_vec();
        if items.iter().any(|c| !matches!(c, 'r' | 'w' | 'x' | 'X' | 's' | 't' | 'u' | 'g' | 'o')) {
            return Err(());
        }
        clauses.push(Clause { who, op, items, omitted });
    }
    if clauses.is_empty() {
        return Err(());
    }
    Ok(clauses)
}

/// An octal mode like `644`, `0644` or `2755`.
fn parse_octal(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) || s.chars().count() > 4 {
        return None;
    }
    u32::from_str_radix(s, 8).ok().map(|m| m & 0o7777)
}

/// Store an `install -m` / `chmod` mode operand: octal, or symbolic as a fallback.
fn set_mode_spec(v: &str, oct: &mut Option<u32>, sym: &mut Option<Vec<Clause>>) {
    match parse_octal(v) {
        Some(o) => *oct = Some(o),
        None => *sym = parse_symbolic(v).ok(),
    }
}

/// Write `mode` back to `p`. Windows keeps only the write bits (the read-only attribute).
fn set_mode(p: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::symlink_metadata(p)?.permissions();
        perms.set_readonly(mode & 0o222 == 0);
        fs::set_permissions(p, perms)
    }
}

/// Every path under `root`, the root first (pre-order, without following symbolic links).
fn walk_preorder(root: &Path, follow: bool, out: &mut Vec<PathBuf>) {
    out.push(root.to_path_buf());
    let m = if follow {
        fs::metadata(root)
    } else {
        fs::symlink_metadata(root)
    };
    if m.map(|m| !m.is_dir()).unwrap_or(true) {
        return;
    }
    let mut kids: Vec<PathBuf> = match fs::read_dir(root) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(_) => return,
    };
    kids.sort();
    for k in kids {
        walk_preorder(&k, follow, out);
    }
}

/// `chmod [-R] [-c|-v] [-f] [--reference=RFILE] MODE FILE...`
pub fn chmod(args: &[String], io: &Io, cwd: &Path) -> i32 {
    const TRY: &str = "Try 'chmod --help' for more information.\n";
    let mut recursive = false;
    let mut changes = false;
    let mut verbose = false;
    let mut force = false;
    let mut follow = false;
    let mut reference: Option<String> = None;
    let mut operands: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: chmod [OPTION]... MODE[,MODE]... FILE...\nChange the permissions of each FILE.\n\n  -R, --recursive        change files and directories recursively\n  -c, --changes          report only the files whose mode is actually changed\n  -v, --verbose          report every change\n  -f, --silent, --quiet  suppress most error messages\n  -h, --no-dereference   affect the link itself (Windows: the target is changed)\n  -L, -H, -P             which symbolic links to follow while recursing\n      --reference=RFILE  use RFILE's mode instead of a MODE operand\n");
                return 0;
            } else if a == "--version" {
                io.out("chmod (flash-sh)\n");
                return 0;
            } else if a == "-R" || a == "--recursive" {
                recursive = true;
            } else if a == "-c" || a == "--changes" {
                changes = true;
            } else if a == "-v" || a == "--verbose" {
                verbose = true;
            } else if a == "-f" || a == "--silent" || a == "--quiet" {
                force = true;
            } else if a == "-h" || a == "--no-dereference" {
                follow = false;
            } else if a == "-L" {
                follow = true;
            } else if a == "-H" || a == "-P" {
                follow = false;
            } else if a == "--reference" {
                i += 1;
                reference = args.get(i).cloned();
            } else if let Some(v) = a.strip_prefix("--reference=") {
                reference = Some(v.to_string());
            } else if a.starts_with("--") {
                io.err(&format!("chmod: unrecognized option '{}'\n{}", a, TRY));
                return 1;
            } else if parse_octal(a).is_some() || parse_symbolic(a).is_ok() {
                // `chmod -w file`: a mode operand that starts with a dash
                operands.push(a.to_string());
            } else {
                for c in a[1..].chars() {
                    match c {
                        'R' => recursive = true,
                        'c' => changes = true,
                        'v' => verbose = true,
                        'f' => force = true,
                        'h' => follow = false,
                        'L' => follow = true,
                        'H' | 'P' => follow = false,
                        _ => {
                            io.err(&format!("chmod: unrecognized option -- '{}'\n{}", c, TRY));
                            return 1;
                        }
                    }
                }
            }
        } else {
            operands.push(a.to_string());
        }
        i += 1;
    }
    if operands.is_empty() && reference.is_none() {
        io.err(if operands.is_empty() {
            "chmod: missing operand\n"
        } else {
            "chmod: missing operand after '--reference'\n"
        });
        io.err(TRY);
        return 1;
    }
    // the mode operand is the first operand unless --reference was given
    let (clauses, octal, files) = if reference.is_some() {
        (vec![], None, operands)
    } else {
        if operands.len() < 2 {
            io.err(&format!("chmod: missing operand after '{}'\n{}", operands.first().cloned().unwrap_or_default(), TRY));
            return 1;
        }
        let mode = operands.remove(0);
        if let Some(o) = parse_octal(&mode) {
            (vec![], Some(o), operands)
        } else {
            match parse_symbolic(&mode) {
                Ok(c) => (c, None, operands),
                Err(_) => {
                    io.err(&format!("chmod: invalid mode: '{}'\n{}", mode, TRY));
                    return 1;
                }
            }
        }
    };
    let ref_mode = match &reference {
        Some(r) => {
            let p = path::resolve(cwd, r);
            match fs::metadata(&p) {
                Ok(m) => Some(mode_of(&p, &m)),
                Err(e) => {
                    io.err(&format!("chmod: failed to get attributes of '{}': {}\n", r, crate::shell::io_err_text(&e)));
                    return 1;
                }
            }
        }
        None => None,
    };
    let mut st = 0;
    for f in &files {
        let native = path::resolve(cwd, f);
        let mut targets = vec![];
        if recursive {
            walk_preorder(&native, follow, &mut targets);
        } else {
            targets.push(native.clone());
        }
        let many = targets.len() > 1;
        for t in targets {
            let rel = if many {
                path::to_posix(&t)
            } else {
                f.clone()
            };
            let m = match fs::symlink_metadata(&t) {
                Ok(m) => m,
                Err(e) => {
                    if !force {
                        io.err(&format!("chmod: changing permissions of '{}': {}\n", rel, crate::shell::io_err_text(&e)));
                    }
                    st = 1;
                    continue;
                }
            };
            let old = mode_of(&t, &m);
            let dir = m.is_dir();
            let new = match octal {
                Some(o) => o,
                None => match ref_mode {
                    Some(rm) => rm,
                    None => apply_clauses(old, dir, &clauses, crate::umask::effective()),
                },
            };
            if set_mode(&t, new).is_err() {
                if !force {
                    let e = fs::symlink_metadata(&t).err().unwrap_or_else(|| std::io::Error::from_raw_os_error(1));
                    io.err(&format!("chmod: changing permissions of '{}': {}\n", rel, crate::shell::io_err_text(&e)));
                }
                st = 1;
                continue;
            }
            if (verbose || changes) && (verbose || new != old) {
                io.out(&format!(
                    "mode of '{}' changed from 0{:03o} ({}) to 0{:03o} ({})\n",
                    rel,
                    old,
                    perm_str(old),
                    new,
                    perm_str(new)
                ));
            }
        }
    }
    st
}

// ------------------------------------------------------------------ chown / chgrp

/// Resolve a POSIX user or group name to an id (Unix only); `None` = unknown name.
#[cfg(unix)]
fn name_to_id(name: &str, group: bool) -> Option<u32> {
    if let Ok(n) = name.parse::<u32>() {
        return Some(n);
    }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let c = std::ffi::CString::new(name).ok()?;
    unsafe {
        if group {
            let g = libc::getgrnam(c.as_ptr());
            (!g.is_null()).then(|| (*g).gr_gid as u32)
        } else {
            let p = libc::getpwnam(c.as_ptr());
            (!p.is_null()).then(|| (*p).pw_uid as u32)
        }
    }
}

/// `chown [OWNER][:[GROUP]] FILE...` and `chgrp [GROUP] FILE...`.
///
/// On Windows the NT security descriptor is left alone and the change succeeds as a documented
/// no-op (MSYS2's chown/chgrp do the same, so `install`-style scripts keep working); the operand
/// is still validated and a missing file is still an error.
fn id_change(args: &[String], io: &Io, cwd: &Path, name: &str, group_only: bool) -> i32 {
    let try_ = format!("Try '{} --help' for more information.\n", name);
    let mut recursive = false;
    let mut verbose = false;
    let mut changes = false;
    let mut force = false;
    let mut follow = false;
    let mut reference: Option<String> = None;
    let mut operands: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                if group_only {
                    io.out("Usage: chgrp [OPTION]... GROUP FILE...\nChange the group of each FILE to GROUP.\n\n  -R, --recursive   change files and directories recursively\n  -c, --changes     report only the files whose group is changed\n  -v, --verbose     report every change\n  -f, --silent      suppress most error messages\n      --reference=RFILE  use RFILE's group instead of a GROUP operand\n");
                } else {
                    io.out("Usage: chown [OPTION]... [OWNER][:[GROUP]] FILE...\nChange the owner and/or group of each FILE.\n\n  -R, --recursive   change files and directories recursively\n  -c, --changes     report only the files whose ownership is changed\n  -v, --verbose     report every change\n  -f, --silent      suppress most error messages\n      --reference=RFILE  use RFILE's owner and group instead of an operand\n");
                }
                return 0;
            } else if a == "--version" {
                io.out(&format!("{} (flash-sh)\n", name));
                return 0;
            } else if a == "-R" || a == "--recursive" {
                recursive = true;
            } else if a == "-v" || a == "--verbose" {
                verbose = true;
            } else if a == "-c" || a == "--changes" {
                changes = true;
            } else if a == "-f" || a == "--silent" || a == "--quiet" {
                force = true;
            } else if a == "-h" || a == "--no-dereference" {
                follow = false;
            } else if a == "-L" || a == "--dereference" {
                follow = true;
            } else if a == "-H" || a == "-P" {
                follow = false;
            } else if a.starts_with("--from") || a == "--preserve-root" || a == "--no-preserve-root" {
                // `--from` is accepted; the current owner is not known on Windows
            } else if a == "--reference" {
                i += 1;
                reference = args.get(i).cloned();
            } else if a.starts_with("--reference=") {
                reference = Some(a[12..].to_string());
            } else if a.starts_with("--") {
                io.err(&format!("{}: unrecognized option '{}'\n{}", name, a, try_));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'R' => recursive = true,
                        'v' => verbose = true,
                        'c' => changes = true,
                        'f' => force = true,
                        'h' => follow = false,
                        'L' => follow = true,
                        'H' | 'P' => follow = false,
                        _ => {
                            io.err(&format!("{}: unrecognized option -- '{}'\n{}", name, c, try_));
                            return 1;
                        }
                    }
                }
            }
        } else {
            operands.push(a.to_string());
        }
        i += 1;
    }
    if reference.is_none() && operands.len() < 2 {
        io.err(&format!(
            "{}: missing operand after '{}'\n{}",
            name,
            operands.first().cloned().unwrap_or_default(),
            try_
        ));
        return 1;
    }
    let (want_user, want_group, files) = if reference.is_some() {
        (None, None, operands)
    } else {
        let spec = operands.remove(0);
        let sep = spec.find([':', '.']);
        let (want_user, want_group) = match sep {
            Some(c) => {
                let (a, b) = (&spec[..c], &spec[c + 1..]);
                (
                    if a.is_empty() {
                        None
                    } else {
                        Some(a.to_string())
                    },
                    if b.is_empty() {
                        None
                    } else {
                        Some(b.to_string())
                    },
                )
            }
            None => {
                if group_only {
                    (None, Some(spec.clone()))
                } else {
                    (Some(spec.clone()), None)
                }
            }
        };
        let want_user = want_user.filter(|s| !s.is_empty());
        let want_group = want_group.filter(|s| !s.is_empty());
        if want_user.is_none() && want_group.is_none() {
            io.err(&format!("{}: missing operand\n{}", name, try_));
            return 1;
        }
        (want_user, want_group, operands)
    };
    #[cfg(unix)]
    {
        if let Some(u) = &want_user {
            if name_to_id(u, false).is_none() {
                io.err(&format!("{}: invalid user: '{}'\n{}", name, u, try_));
                return 1;
            }
        }
        if let Some(g) = &want_group {
            if name_to_id(g, true).is_none() {
                io.err(&format!("{}: invalid group: '{}'\n{}", name, g, try_));
                return 1;
            }
        }
    }
    let label = match (&want_user, &want_group) {
        (Some(u), Some(g)) => format!("{}:{}", u, g),
        (Some(u), None) => u.clone(),
        (None, Some(g)) => g.clone(),
        (None, None) => match &reference {
            Some(r) => r.clone(),
            None => String::new(),
        },
    };
    let mut st = 0;
    for f in &files {
        let native = path::resolve(cwd, f);
        let mut targets = vec![];
        if recursive {
            walk_preorder(&native, follow, &mut targets);
        } else {
            targets.push(native.clone());
        }
        let many = targets.len() > 1;
        for t in targets {
            let rel = if many {
                path::to_posix(&t)
            } else {
                f.clone()
            };
            let cur = match fs::symlink_metadata(&t) {
                Ok(m) => m,
                Err(e) => {
                    if !force {
                        io.err(&format!("{}: cannot access '{}': {}\n", name, rel, crate::shell::io_err_text(&e)));
                    }
                    st = 1;
                    continue;
                }
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let (uid, gid) = (
                    want_user.as_deref().and_then(|u| name_to_id(u, false)).map(|v| v as libc::uid_t).unwrap_or(u32::MAX as libc::uid_t),
                    want_group.as_deref().and_then(|g| name_to_id(g, true)).map(|v| v as libc::gid_t).unwrap_or(u32::MAX as libc::gid_t),
                );
                let uid = if uid == u32::MAX as libc::uid_t { -1 } else { uid as libc::uid_t };
                let gid = if gid == u32::MAX as libc::gid_t { -1 } else { gid as libc::gid_t };
                let c = match std::ffi::CString::new(t.to_string_lossy().into_owned()) {
                    Ok(c) => c,
                    Err(_) => {
                        st = 1;
                        continue;
                    }
                };
                let changed = (uid >= 0 && uid as u32 != cur.uid()) || (gid >= 0 && gid as u32 != cur.gid());
                if unsafe { libc::chown(c.as_ptr(), uid, gid) } != 0 {
                    if !force {
                        let e = std::io::Error::last_os_error();
                        io.err(&format!("{}: changing ownership of '{}': {}\n", name, rel, crate::shell::io_err_text(&e)));
                    }
                    st = 1;
                    continue;
                }
                if verbose || (changes && changed) {
                    let word = if group_only { "group" } else { "ownership" };
                    if changed {
                        io.out(&format!("changed {} of '{}' to {}\n", word, rel, label));
                    } else {
                        let (un, gn) = id_names(cur.uid(), cur.gid());
                        let who = if group_only { gn } else { un };
                        io.out(&format!("{} of '{}' retained as {}\n", word, rel, who));
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = cur;
                if verbose || changes {
                    io.out(&format!("changed {} of '{}' to {}\n", if group_only { "group" } else { "ownership" }, rel, label));
                }
            }
        }
    }
    st
}

pub fn chown(args: &[String], io: &Io, cwd: &Path) -> i32 {
    id_change(args, io, cwd, "chown", false)
}

pub fn chgrp(args: &[String], io: &Io, cwd: &Path) -> i32 {
    id_change(args, io, cwd, "chgrp", true)
}

// ------------------------------------------------------------------ install

/// `install [-d] [-m MODE] [-o OWNER] [-g GROUP] [-C] [-s] [-t DIR] [-v] [SRC]... DEST`
///
/// The copy plus the mode change, as make/autotools use it. The default mode of an installed
/// file is `0777 & !umask` (755 in a normal shell); `-m` sets it exactly. `-o`/`-g`/`-s` are
/// accepted; owner and group follow the `chown` rules above and stripping is a no-op.
pub fn install(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut dir_mode = false;
    let mut create_leading = false;
    let mut mode_octal: Option<u32> = None;
    let mut mode_sym: Option<Vec<Clause>> = None;
    let mut target_dir: Option<String> = None;
    let mut no_target_dir = false;
    let mut verbose = false;
    let mut compare = false;
    let mut operands: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: install [OPTION]... [-T] SRC DEST\n   or: install [OPTION]... SRC... DIRECTORY\n   or: install -d DIRECTORY...\nCopy files and set their attributes.\n\n  -d, --directory           treat operands as directories and create them\n  -D                        create all leading components of DEST except the last, then copy SRC to DEST\n  -m, --mode=MODE           set the mode (octal or symbolic) instead of rwxr-xr-x\n  -t, --target-directory=D  copy all SRC operands into directory D\n  -T, --no-target-directory treat DEST as a normal file\n  -C, --compare             do not change mtime or mode unless the content differs\n  -v, --verbose             print what is being done\n  -o, -g, -s, -S, -b        accepted (owner/group/strip/backup options)\n");
                return 0;
            } else if a == "--version" {
                io.out("install (flash-sh)\n");
                return 0;
            } else if a == "-d" || a == "--directory" {
                dir_mode = true;
            } else if a == "-D" {
                create_leading = true;
            } else if a == "-c" || a == "-s" || a == "-S" || a == "-b" || a == "-o" || a == "-g" || a == "-p" || a == "-v" {
                if a == "-v" {
                    verbose = true;
                } else if a == "-o" || a == "-g" || a == "-S" {
                    i += 1; // the argument belongs to the option
                }
            } else if a == "-C" || a == "--compare" {
                compare = true;
            } else if a == "-T" || a == "--no-target-directory" {
                no_target_dir = true;
            } else if a == "-t" || a == "--target-directory" {
                i += 1;
                target_dir = args.get(i).cloned();
            } else if let Some(v) = a.strip_prefix("--target-directory=") {
                target_dir = Some(v.to_string());
            } else if a == "-m" || a == "--mode" {
                i += 1;
                if let Some(v) = args.get(i) {
                    set_mode_spec(v, &mut mode_octal, &mut mode_sym);
                }
            } else if let Some(v) = a.strip_prefix("--mode=") {
                set_mode_spec(v, &mut mode_octal, &mut mode_sym);
            } else if a.starts_with("--") {
                io.err(&format!("install: unrecognized option '{}'\nTry 'install --help' for more information.\n", a));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'd' => dir_mode = true,
                        'D' => create_leading = true,
                        'v' => verbose = true,
                        'C' => compare = true,
                        'T' => no_target_dir = true,
                        'c' | 's' | 'p' => {}
                        'o' | 'g' | 'S' => {
                            i += 1;
                        }
                        'm' => {
                            i += 1;
                            if let Some(v) = args.get(i) {
                                set_mode_spec(v, &mut mode_octal, &mut mode_sym);
                            }
                        }
                        _ => {
                            io.err(&format!("install: unrecognized option -- '{}'\nTry 'install --help' for more information.\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            operands.push(a.to_string());
        }
        i += 1;
    }
    if operands.is_empty() {
        io.err(if dir_mode {
            "install: missing destination file operand after '-d'\n"
        } else {
            "install: missing destination file operand\n"
        });
        io.err("Try 'install --help' for more information.\n");
        return 1;
    }
    let default_mode = 0o777 & !crate::umask::effective();
    let want_mode = |dir: bool| -> u32 {
        match (&mode_octal, &mode_sym) {
            (Some(o), _) => *o,
            (None, Some(cl)) => apply_clauses(default_mode, dir, cl, crate::umask::effective()),
            (None, None) => default_mode,
        }
    };
    if dir_mode {
        let want = want_mode(true);
        let mut st = 0;
        for d in &operands {
            let native = path::resolve(cwd, d);
            if native == Path::new("/") || native.as_os_str().is_empty() {
                continue;
            }
            if fs::metadata(&native).map(|m| m.is_dir()).unwrap_or(false) {
                continue;
            }
            // create one component at a time so `-v` can report each new directory, naming it
            // the way the operand spells it (GNU prints `install: creating directory 'a/b'`)
            let root = if d.starts_with('/') {
                "/"
            } else if path::IS_WIN && d.len() > 1 && d.as_bytes()[1] == b':' {
                &d[..2]
            } else {
                ""
            };
            let parts: Vec<&str> = d.split(['/', '\\']).filter(|x| !x.is_empty()).collect();
            let root_is_first = !root.is_empty() && parts.first().map(|x| x.eq_ignore_ascii_case(root)).unwrap_or(false);
            let mut disp = root.to_string();
            for (idx, part) in parts.iter().enumerate() {
                if idx == 0 && root_is_first {
                    continue;
                }
                disp = if disp.is_empty() {
                    part.to_string()
                } else if disp.ends_with('/') {
                    format!("{}{}", disp, part)
                } else {
                    format!("{}/{}", disp, part)
                };
                let cur = path::resolve(cwd, &disp);
                if fs::metadata(&cur).map(|m| m.is_dir()).unwrap_or(false) {
                    continue;
                }
                if let Err(e) = fs::create_dir(&cur) {
                    if e.kind() != std::io::ErrorKind::AlreadyExists {
                        io.err(&format!("install: cannot create directory '{}': {}\n", disp, crate::shell::io_err_text(&e)));
                        st = 1;
                        break;
                    }
                } else {
                    if verbose {
                        io.out(&format!("install: creating directory '{}'\n", disp));
                    }
                    let _ = set_mode(&cur, want);
                }
            }
        }
        return st;
    }
    // the operand that names the destination, kept for the `-v` message GNU prints
    let dest_operand = target_dir.clone().or_else(|| operands.last().cloned());
    let (sources, dest_dir, dest_file) = if let Some(t) = &target_dir {
        (operands.clone(), Some(path::resolve(cwd, t)), None)
    } else if no_target_dir || operands.len() == 1 {
        if operands.len() != 2 {
            io.err(&format!(
                "install: missing destination file operand after '{}'\nTry 'install --help' for more information.\n",
                operands.last().cloned().unwrap_or_default()
            ));
            return 1;
        }
        (vec![operands[0].clone()], None, Some(path::resolve(cwd, &operands[1])))
    } else {
        let dst = operands.last().unwrap().clone();
        let dpath = path::resolve(cwd, &dst);
        if fs::metadata(&dpath).map(|m| m.is_dir()).unwrap_or(false) {
            (operands[..operands.len() - 1].to_vec(), Some(dpath), None)
        } else if operands.len() > 2 {
            io.err(&format!("install: target '{}' is not a directory\n", dst));
            return 1;
        } else {
            (vec![operands[0].clone()], None, Some(dpath))
        }
    };
    if sources.is_empty() {
        io.err("install: missing file operand\nTry 'install --help' for more information.\n");
        return 1;
    }
    let want = want_mode(false);
    let mut st = 0;
    for s in &sources {
        let sp = path::resolve(cwd, s);
        let sm = match fs::metadata(&sp) {
            Ok(m) => m,
            Err(e) => {
                io.err(&format!("install: cannot stat '{}': {}\n", s, crate::shell::io_err_text(&e)));
                st = 1;
                continue;
            }
        };
        if sm.is_dir() {
            io.err(&format!("install: omitting directory '{}'\n", s));
            st = 1;
            continue;
        }
        let name = sp.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| std::ffi::OsString::from(s));
        let name_disp = name.to_string_lossy().into_owned();
        let dp = match (&dest_dir, &dest_file) {
            (Some(d), _) => {
                if create_leading && !fs::metadata(d).map(|m| m.is_dir()).unwrap_or(false) {
                    if let Err(e) = fs::create_dir_all(d) {
                        io.err(&format!("install: cannot create directory '{}': {}\n", path::to_posix(d), crate::shell::io_err_text(&e)));
                        st = 1;
                        continue;
                    }
                }
                if !fs::metadata(d).map(|m| m.is_dir()).unwrap_or(false) {
                    io.err(&format!("install: cannot create '{}': Not a directory\n", path::to_posix(d)));
                    st = 1;
                    continue;
                }
                let mut x = d.clone();
                x.push(name);
                x
            }
            (_, Some(f)) => f.clone(),
            (None, None) => PathBuf::from(name),
        };
        if compare && fs::metadata(&dp).is_ok() {
            let same = fs::read(&sp).ok().zip(fs::read(&dp).ok()).map(|(a, b)| a == b).unwrap_or(false);
            if same {
                continue;
            }
        }
        if let Some(par) = dp.parent() {
            if !par.as_os_str().is_empty() && !fs::metadata(par).map(|m| m.is_dir()).unwrap_or(false) {
                if create_leading {
                    if let Err(e) = fs::create_dir_all(par) {
                        io.err(&format!("install: cannot create directory '{}': {}\n", path::to_posix(par), crate::shell::io_err_text(&e)));
                        st = 1;
                        continue;
                    }
                } else {
                    io.err(&format!("install: cannot create '{}': No such file or directory\n", path::to_posix(&dp)));
                    st = 1;
                    continue;
                }
            }
        }
        match fs::copy(&sp, &dp) {
            Ok(_) => {
                // fs::copy carries the source's permissions across; install sets its own mode.
                if set_mode(&dp, want).is_err() {
                    st = 1;
                }
                if verbose {
                    // GNU names the destination the way the operand spells it
                    let dst_disp = match (&dest_operand, &dest_dir) {
                        (Some(o), Some(_)) => {
                            let o = o.trim_end_matches(['/']).trim_end_matches('\\');
                            if o.is_empty() {
                                name_disp.clone()
                            } else {
                                format!("{}/{}", o, name_disp)
                            }
                        }
                        (Some(o), None) => o.clone(),
                        (None, _) => path::to_posix(&dp),
                    };
                    io.out(&format!("'{}' -> '{}'\n", s, dst_disp));
                }
            }
            Err(e) => {
                io.err(&format!("install: cannot create '{}': {}\n", path::to_posix(&dp), crate::shell::io_err_text(&e)));
                st = 1;
            }
        }
    }
    st
}

// ------------------------------------------------------------------ tree

/// The state of one `tree` listing; `walk` recurses so a subtree follows its own line.
struct TreeCtx<'a> {
    io: &'a Io,
    out: String,
    ndirs: usize,
    nfiles: usize,
    err: i32,
    all: bool,
    dirs_only: bool,
    max: usize,
    exclude: &'a Option<crate::pattern::Pattern>,
    only: &'a Option<crate::pattern::Pattern>,
    dirsfirst: bool,
    nosort: bool,
    reverse: bool,
    show_size: bool,
    fullpath: bool,
    quote: bool,
    follow_links: bool,
    prune: bool,
    branch: (&'static str, &'static str, &'static str, &'static str),
}

impl<'a> TreeCtx<'a> {
    fn kept(&self, name: &str) -> bool {
        if !self.all && name.starts_with('.') {
            return false;
        }
        if self.exclude.as_ref().map(|p| p.matches(name)).unwrap_or(false) {
            return false;
        }
        if let Some(o) = self.only.as_ref() {
            return o.matches(name);
        }
        true
    }

    /// List the children of `dir`; `depth` is 1 for the children of the starting directory.
    fn walk(&mut self, dir: &Path, prefix: &str, depth: usize) {
        if depth > self.max {
            return;
        }
        let mut entries: Vec<(String, PathBuf, bool, u64)> = vec![];
        match fs::read_dir(dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !self.kept(&name) {
                        continue;
                    }
                    let p = e.path();
                    let m = if self.follow_links {
                        fs::metadata(&p).or_else(|_| fs::symlink_metadata(&p))
                    } else {
                        fs::symlink_metadata(&p)
                    };
                    match m {
                        Ok(m) => {
                            if self.dirs_only && !m.is_dir() {
                                continue;
                            }
                            entries.push((name, p, m.is_dir(), m.len()));
                        }
                        Err(_) => continue,
                    }
                }
            }
            Err(e) => {
                self.io.err(&format!("tree: {}: {}\n", path::to_posix(dir), crate::shell::io_err_text(&e)));
                self.err = 1;
                return;
            }
        }
        if !self.nosort {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            if self.reverse {
                entries.reverse();
            }
        }
        if self.dirsfirst {
            entries.sort_by(|a, b| b.2.cmp(&a.2));
        }
        let n = entries.len();
        for (k, (name, p, isdir, size)) in entries.into_iter().enumerate() {
            let last = k + 1 == n;
            if self.prune && isdir && !dir_has_content(&p, self.all, self.follow_links, self.exclude.as_ref(), self.only.as_ref()) {
                continue;
            }
            let label = if self.quote {
                format!("\"{}\"", name)
            } else {
                name.clone()
            };
            let shown = if self.fullpath { path::to_posix(&p) } else { label.clone() };
            let link_tail = if !self.follow_links && fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                match fs::read_link(&p) {
                    Ok(t) => format!(" -> {}", path::to_posix(&t)),
                    Err(_) => String::new(),
                }
            } else {
                String::new()
            };
            let size_col = if self.show_size {
                format!("[{:5}]  ", if isdir { 0u64 } else { size })
            } else {
                String::new()
            };
            self.out.push_str(&format!(
                "{}{}{}{}{}\n",
                prefix,
                if last { self.branch.1 } else { self.branch.0 },
                size_col,
                shown,
                link_tail
            ));
            if isdir {
                self.ndirs += 1;
                let cont = if last { self.branch.3 } else { self.branch.2 };
                self.walk(&p, &format!("{}{}", prefix, cont), depth + 1);
            } else {
                self.nfiles += 1;
            }
        }
    }
}

/// True when `p` holds at least one entry that `tree` would list.
fn dir_has_content(
    p: &Path,
    all: bool,
    follow_links: bool,
    exclude: Option<&crate::pattern::Pattern>,
    only: Option<&crate::pattern::Pattern>,
) -> bool {
    let rd = match fs::read_dir(p) {
        Ok(rd) => rd,
        Err(_) => return false,
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !all && name.starts_with('.') {
            continue;
        }
        if exclude.map(|x| x.matches(&name)).unwrap_or(false) {
            continue;
        }
        if let Some(o) = only {
            if !o.matches(&name) {
                continue;
            }
        }
        let path = e.path();
        let ok = if follow_links {
            fs::metadata(&path).is_ok()
        } else {
            fs::symlink_metadata(&path).is_ok()
        };
        if ok {
            return true;
        }
    }
    false
}

/// `tree [-a] [-d] [-L N] [-I PAT] [--dirsfirst] [--charset ascii] [DIR]`
pub fn tree(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut all = false;
    let mut dirs_only = false;
    let mut level: Option<usize> = None;
    let mut exclude: Option<crate::pattern::Pattern> = None;
    let mut only: Option<crate::pattern::Pattern> = None;
    let mut dirsfirst = false;
    let mut ascii = false;
    let mut noreport = false;
    let mut nosort = false;
    let mut reverse = false;
    let mut show_size = false;
    let mut fullpath = false;
    let mut quote = false;
    let mut follow_links = false;
    let mut prune = false;
    let mut dirs: Vec<String> = vec![];
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--help" {
                io.out("Usage: tree [options...] [dirs]\nList the contents of directories in a tree-like format.\n\n  -a, --all             include directory entries whose names begin with a dot (.)\n  -d, --dirs-only       list directories only\n  -L level              max display depth of the tree\n  -I PAT                do not list files whose name matches the glob PAT\n  -Q, --quote-names     quote file names with double quotes\n  -s, --size            print the size of each file in bytes\n  -f, --fullpath        print the full path on each line\n  -r                    sort in reverse (alphabetical) order\n  -n                    do not sort (list in directory order)\n  -p, --noreport        suppress the printout of directories/files at the end\n  -A, --charset ascii   use ASCII line drawing characters\n  -l                    go through symbolic links that refer to directories\n      --dirsfirst       list directories before files\n      --prune           do not print empty directories\n");
                return 0;
            } else if a == "--version" {
                io.out("tree (flash-sh)\n");
                return 0;
            } else if a == "--dirsfirst" {
                dirsfirst = true;
            } else if a == "--charset" {
                i += 1;
                ascii = args.get(i).map(|v| v == "ascii").unwrap_or(false);
            } else if let Some(v) = a.strip_prefix("--charset=") {
                ascii = v == "ascii";
            } else if a == "-A" {
                ascii = true;
            } else if a == "-U" {
                ascii = false;
            } else if a == "--noreport" {
                noreport = true;
            } else if a == "--prune" {
                prune = true;
            } else if a == "-a" || a == "--all" {
                all = true;
            } else if a == "-d" || a == "--dirs-only" || a == "--directories-first" {
                dirs_only = true;
            } else if a == "-Q" || a == "--quote-names" {
                quote = true;
            } else if a == "-s" || a == "--size" {
                show_size = true;
            } else if a == "-f" || a == "--fullpath" {
                fullpath = true;
            } else if a == "-r" {
                reverse = true;
            } else if a == "-n" {
                nosort = true;
            } else if a == "-l" {
                follow_links = true;
            } else if a == "-C" || a == "-h" || a == "-F" || a == "-x" || a == "--charset-native" {
                // colour / size-suffix / classify / one-filesystem options: no effect here
            } else if a == "-L" || a == "-I" || a == "-P" {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if a == "-L" {
                    level = v.trim().parse::<usize>().ok();
                } else if a == "-I" {
                    exclude = Some(crate::pattern::compile_str(&v));
                } else {
                    only = Some(crate::pattern::compile_str(&v));
                }
            } else if let Some(v) = a.strip_prefix("-I") {
                exclude = Some(crate::pattern::compile_str(v));
            } else if let Some(v) = a.strip_prefix("-L") {
                level = v.trim().parse::<usize>().ok();
            } else if a.starts_with("--") {
                io.err(&format!("tree: invalid option -- '{}'\n", &a[2..]));
                return 1;
            } else {
                for c in a[1..].chars() {
                    match c {
                        'a' => all = true,
                        'd' => dirs_only = true,
                        'Q' => quote = true,
                        's' => show_size = true,
                        'f' => fullpath = true,
                        'r' => reverse = true,
                        'n' => nosort = true,
                        'l' => follow_links = true,
                        'A' => ascii = true,
                        'C' | 'h' | 'F' | 'x' | 'p' => {}
                        'L' | 'I' | 'P' => {
                            i += 1;
                            let v = args.get(i).cloned().unwrap_or_default();
                            if c == 'L' {
                                level = v.trim().parse::<usize>().ok();
                            } else {
                                exclude = Some(crate::pattern::compile_str(&v));
                            }
                            break;
                        }
                        _ => {
                            io.err(&format!("tree: invalid option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
        } else {
            dirs.push(a.to_string());
        }
        i += 1;
    }
    if dirs.is_empty() {
        dirs.push(".".into());
    }
    let branch = if ascii {
        ("|-- ", "`-- ", "|   ", "    ")
    } else {
        ("├── ", "└── ", "│   ", "    ")
    };
    let max = level.unwrap_or(usize::MAX);
    let mut total_dirs = 0usize;
    let mut total_files = 0usize;
    let mut out = String::new();
    let mut st = 0;
    for d in &dirs {
        let native = path::resolve(cwd, d);
        match fs::metadata(&native) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                io.err(&format!("tree: {}: not a directory\n", d));
                st = 1;
                continue;
            }
            Err(e) => {
                io.err(&format!("tree: {}: {}\n", d, crate::shell::io_err_text(&e)));
                st = 1;
                continue;
            }
        }
        let head = if quote {
            format!("\"{}\"", if fullpath { path::to_posix(&native) } else { d.clone() })
        } else if fullpath {
            path::to_posix(&native)
        } else {
            d.clone()
        };
        out.push_str(&head);
        out.push('\n');
        // GNU tree prints a subtree directly after its own line, so the walk is recursive
        let mut ctx = TreeCtx {
            io,
            out: String::new(),
            ndirs: 0,
            nfiles: 0,
            err: 0,
            all,
            dirs_only,
            max,
            exclude: &exclude,
            only: &only,
            dirsfirst,
            nosort,
            reverse,
            show_size,
            fullpath,
            quote,
            follow_links,
            prune,
            branch,
        };
        ctx.walk(&native, "", 1);
        out.push_str(&ctx.out);
        if ctx.err != 0 {
            st = 1;
        }
        total_dirs += ctx.ndirs;
        total_files += ctx.nfiles;
    }
    if !noreport {
        out.push('\n');
        if dirs_only {
            out.push_str(&format!("{} director{}\n", total_dirs, if total_dirs == 1 { "y" } else { "ies" }));
        } else {
            out.push_str(&format!(
                "{} director{}, {}\n",
                total_dirs,
                if total_dirs == 1 {
                    "y"
                } else {
                    "ies"
                },
                match total_files {
                    1 => "1 file".to_string(),
                    n => format!("{} files", n),
                }
            ));
        }
    }
    if !io.out(&out) {
        return 141;
    }
    st
}
