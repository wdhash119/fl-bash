//! Shell state and the executor (walks the AST and runs it).
use crate::ast::*;
use crate::{applets, builtins, path, proc};
use std::collections::BTreeMap;

/// Hash map with a fast non-cryptographic hasher (variable names are short and not attacker-chosen).
pub type HashMap<K, V> = std::collections::HashMap<K, V, rustc_hash::FxBuildHasher>;

/// Global variables, shared copy-on-write: `$(...)`, pipelines and subshells clone the whole
/// shell, but most of them never assign a global, so the table is only copied on first write.
#[derive(Clone, Default)]
pub struct Globals(Arc<HashMap<String, Var>>);

impl std::ops::Deref for Globals {
    type Target = HashMap<String, Var>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Globals {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub type Fd = Arc<File>;

/// Set when flash-sh runs a script file (not -c / stdin): bash then exits with 1, not 127,
/// after a fatal expansion error (`${x:?}`, set -u).
pub static SCRIPT_FILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set when this process was launched by a parent `flash-sh` (via `Resolved::SelfShell`,
/// `Resolved::Applet`, or `env`), meaning inherited CLI args and OS env vars are already
/// encoded in flash-sh's raw-byte tunnel format and must not be double-escaped.
pub static INHERITED_ENCODED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub static RNG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn fatal_expansion_status() -> i32 {
    if SCRIPT_FILE.load(std::sync::atomic::Ordering::Relaxed) {
        1
    } else {
        127
    }
}

/// The file descriptors a command sees (0..9 inline, >=10 in `extra`). Cloning shares the underlying files.
#[derive(Clone, Default)]
pub struct Io {
    pub fds: [Option<Fd>; 10],
    pub extra: Option<Box<Vec<(usize, Fd)>>>,
}

/// Escape prefix for literal Unicode scalars in `U+10FF7F..=U+10FFFF` inside shell strings so
/// they never collide with the `U+10FF80..=U+10FFFF` raw-byte sentinels (`0x80..=0xFF`).
pub const RAW_BYTE_ESC: char = '\u{10FF7F}';

/// Base code point for raw non-UTF-8 byte sentinels (`RAW_BYTE_BASE + b` for `b in 0x80..=0xFF`).
pub const RAW_BYTE_BASE: u32 = 0x10FF00;

/// Returns `true` iff `s` contains `RAW_BYTE_ESC` (`U+10FF7F`) or any raw-byte sentinel
/// (`U+10FF80..=U+10FFFF`). Fast-paths strings without the UTF-8 lead byte `0xF4`.
#[inline]
pub fn has_raw_tunnel(s: &str) -> bool {
    memchr::memchr(0xF4, s.as_bytes()).is_some()
        && s.chars().any(|c| (0x10FF7F..=0x10FFFF).contains(&(c as u32)))
}

/// Returns `true` iff `s` contains at least one **unescaped** `U+10FF80..=U+10FFFF` sentinel
/// (i.e. at least one genuine non-UTF-8 raw byte). Returns `false` if every `U+10FF7F..=U+10FFFF`
/// character is preceded by `RAW_BYTE_ESC`.
pub fn has_raw_bytes(s: &str) -> bool {
    if memchr::memchr(0xF4, s.as_bytes()).is_none() {
        return false;
    }
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == RAW_BYTE_ESC {
            if let Some(nx) = it.next() {
                if (0x10FF7F..=0x10FFFF).contains(&(nx as u32)) {
                    continue;
                }
            }
        } else if (0x10FF80..=0x10FFFF).contains(&(c as u32)) {
            return true;
        }
    }
    false
}

#[inline]
fn push_escaped_utf8(out: &mut String, s: &str) {
    if !has_raw_tunnel(s) {
        out.push_str(s);
        return;
    }
    for c in s.chars() {
        if (0x10FF7F..=0x10FFFF).contains(&(c as u32)) {
            out.push(RAW_BYTE_ESC);
        }
        out.push(c);
    }
}

/// Encode arbitrary raw bytes into a Rust String losslessly and reversibly (zero `unsafe`):
/// - Valid UTF-8 chunks pass through untouched, except literal scalars in `U+10FF7F..=U+10FFFF`
///   are escaped with a leading `RAW_BYTE_ESC` (`U+10FF7F`).
/// - Invalid UTF-8 bytes `b` (`0x80..=0xFF`) are mapped to unescaped `U+10FF80..=U+10FFFF`.
pub fn encode_raw_bytes(bytes: &[u8]) -> String {
    if memchr::memchr(0xF4, bytes).is_none() {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        if !has_raw_tunnel(s) {
            return s.to_string();
        }
        let mut out = String::with_capacity(bytes.len() + 8);
        push_escaped_utf8(&mut out, s);
        return out;
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                push_escaped_utf8(&mut out, s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    push_escaped_utf8(&mut out, std::str::from_utf8(&rest[..valid]).unwrap());
                }
                let bad_len = e.error_len().unwrap_or(rest.len() - valid);
                for &b in &rest[valid..valid + bad_len] {
                    if b >= 0x80 {
                        out.push(char::from_u32(RAW_BYTE_BASE + b as u32).unwrap_or('\u{FFFD}'));
                    } else {
                        out.push(b as char);
                    }
                }
                rest = &rest[valid + bad_len..];
            }
        }
    }
    out
}

/// Zero-copy `Vec<u8> -> String` variant of `encode_raw_bytes` when `buf` is valid UTF-8 with no `0xF4`.
#[inline]
pub fn encode_raw_vec(buf: Vec<u8>) -> String {
    if memchr::memchr(0xF4, &buf).is_none() {
        String::from_utf8(buf).unwrap_or_else(|e| encode_raw_bytes(e.as_bytes()))
    } else {
        encode_raw_bytes(&buf)
    }
}

/// Zero-copy `&[u8] -> Cow<'_, str>` variant of `encode_raw_bytes` for valid UTF-8 with no raw tunnel.
#[inline]
pub fn encode_raw_cow(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) if !has_raw_tunnel(s) => std::borrow::Cow::Borrowed(s),
        _ => std::borrow::Cow::Owned(encode_raw_bytes(bytes)),
    }
}

/// Restore any unescaped `U+10FF80..=U+10FFFF` raw-byte sentinels back to `0x80..=0xFF`, and
/// unescape `RAW_BYTE_ESC + c` (`c in U+10FF7F..=U+10FFFF`) back to literal UTF-8 bytes of `c`.
/// Zero-copy fast path when no raw-tunnel code points are present.
pub fn decode_raw_bytes(s: &str) -> std::borrow::Cow<'_, [u8]> {
    if !has_raw_tunnel(s) {
        return std::borrow::Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut tmp = [0u8; 4];
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == RAW_BYTE_ESC {
            if let Some(nx) = it.next() {
                if (0x10FF7F..=0x10FFFF).contains(&(nx as u32)) {
                    out.extend_from_slice(nx.encode_utf8(&mut tmp).as_bytes());
                } else {
                    out.extend_from_slice(RAW_BYTE_ESC.encode_utf8(&mut tmp).as_bytes());
                    out.extend_from_slice(nx.encode_utf8(&mut tmp).as_bytes());
                }
            } else {
                out.extend_from_slice(RAW_BYTE_ESC.encode_utf8(&mut tmp).as_bytes());
            }
        } else {
            let u = c as u32;
            if (0x10FF80..=0x10FFFF).contains(&u) {
                out.push((u - RAW_BYTE_BASE) as u8);
            } else {
                out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Count logical characters in an encoded shell string, treating each escaped `RAW_BYTE_ESC + c`
/// (`c in U+10FF7F..=U+10FFFF`) as a single character.
#[inline]
pub fn logical_char_count(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    if !has_raw_tunnel(s) {
        return s.chars().count();
    }
    let mut n = 0usize;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == RAW_BYTE_ESC {
            if let Some(nx) = it.next() {
                if (0x10FF7F..=0x10FFFF).contains(&(nx as u32)) {
                    n += 1;
                    continue;
                }
                n += 2;
                continue;
            }
        }
        n += 1;
    }
    n
}

/// Slice `[start .. start + take)` logical characters from an encoded shell string without ever
/// splitting an escaped `RAW_BYTE_ESC + c` pair.
pub fn logical_char_slice(s: &str, start: usize, take: usize) -> String {
    if take == 0 {
        return String::new();
    }
    if !has_raw_tunnel(s) {
        return s.chars().skip(start).take(take).collect();
    }
    let mut out = String::new();
    let mut idx = 0usize;
    let mut taken = 0usize;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if taken >= take {
            break;
        }
        if c == RAW_BYTE_ESC {
            if let Some(nx) = it.next() {
                if (0x10FF7F..=0x10FFFF).contains(&(nx as u32)) {
                    if idx >= start {
                        out.push(RAW_BYTE_ESC);
                        out.push(nx);
                        taken += 1;
                    }
                    idx += 1;
                    continue;
                }
                if idx >= start {
                    out.push(RAW_BYTE_ESC);
                    taken += 1;
                }
                idx += 1;
                if taken < take {
                    if idx >= start {
                        out.push(nx);
                        taken += 1;
                    }
                    idx += 1;
                }
                continue;
            }
        }
        if idx >= start {
            out.push(c);
            taken += 1;
        }
        idx += 1;
    }
    out
}

/// Encode an `OsStr` from the OS boundary (CLI args / OS env) into shell representation when
/// `already_encoded` is `false`; preserve it verbatim when inherited from a parent `flash-sh`.
pub fn encode_os_str(os: &std::ffi::OsStr, already_encoded: bool) -> String {
    if already_encoded {
        return os.to_string_lossy().into_owned();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        encode_raw_bytes(os.as_bytes())
    }
    #[cfg(not(unix))]
    {
        let s = os.to_string_lossy();
        if has_raw_tunnel(&s) {
            encode_raw_bytes(s.as_bytes())
        } else {
            s.into_owned()
        }
    }
}

impl Io {
    pub fn from_std() -> Io {
        let mut io = Io::default();
        io.fds[0] = dup_std(0).map(Arc::new);
        io.fds[1] = dup_std(1).map(Arc::new);
        io.fds[2] = dup_std(2).map(Arc::new);
        io
    }

    pub fn adopt_inherited_extra_fds(&mut self, spec: Option<&str>) {
        #[cfg(windows)]
        {
            let Some(spec) = spec else { return };
            use std::os::windows::io::{FromRawHandle, RawHandle};
            use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let cur = unsafe { GetCurrentProcess() };
            let std_raw = [
                unsafe { GetStdHandle(STD_INPUT_HANDLE) },
                unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
                unsafe { GetStdHandle(STD_ERROR_HANDLE) },
            ];
            let mut to_close: Vec<HANDLE> = Vec::new();
            for entry in spec.split(',') {
                let Some((fd_s, h_s)) = entry.split_once(':') else { continue };
                let Ok(fd_num) = fd_s.parse::<usize>() else { continue };
                let Ok(raw_val) = h_s.parse::<usize>() else { continue };
                if fd_num < 3 || fd_num > 1023 || raw_val == 0 {
                    continue;
                }
                let raw_h = raw_val as HANDLE;
                if raw_h.is_null() || raw_h == INVALID_HANDLE_VALUE {
                    continue;
                }
                let mut dup: HANDLE = std::ptr::null_mut();
                let ok = unsafe {
                    DuplicateHandle(cur, raw_h, cur, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS)
                };
                if ok != 0 && !dup.is_null() && dup != INVALID_HANDLE_VALUE {
                    let f = unsafe { File::from_raw_handle(dup as RawHandle) };
                    self.set_fd(fd_num, Some(Arc::new(f)));
                }
                if !std_raw.contains(&raw_h) && !to_close.contains(&raw_h) {
                    to_close.push(raw_h);
                }
            }
            for h in to_close {
                unsafe { CloseHandle(h) };
            }
        }
        #[cfg(unix)]
        {
            for fd in 3..10i32 {
                let fl = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                if fl >= 0 && (fl & libc::FD_CLOEXEC) == 0 {
                    if let Some(f) = dup_std(fd) {
                        self.set_fd(fd as usize, Some(Arc::new(f)));
                    }
                }
            }
            if let Some(spec) = spec {
                for entry in spec.split(',') {
                    let Ok(fd) = entry.parse::<i32>() else { continue };
                    if fd >= 10 && fd <= 1023 {
                        let fl = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                        if fl >= 0 && (fl & libc::FD_CLOEXEC) == 0 {
                            if let Some(f) = dup_std(fd) {
                                self.set_fd(fd as usize, Some(Arc::new(f)));
                            }
                        }
                    }
                }
            }
        }
    }
    #[inline(always)]
    pub fn get_fd(&self, n: usize) -> Option<&Fd> {
        if n < 10 {
            self.fds[n].as_ref()
        } else {
            self.get_extra_fd(n)
        }
    }
    #[cold]
    #[inline(never)]
    fn get_extra_fd(&self, n: usize) -> Option<&Fd> {
        self.extra.as_deref()?.iter().find(|(k, _)| *k == n).map(|(_, f)| f)
    }
    #[inline(always)]
    pub fn set_fd(&mut self, n: usize, f: Option<Fd>) {
        if n < 10 {
            self.fds[n] = f;
        } else {
            self.set_extra_fd(n, f);
        }
    }
    #[cold]
    #[inline(never)]
    fn set_extra_fd(&mut self, n: usize, f: Option<Fd>) {
        match f {
            Some(file) => {
                let v = self.extra.get_or_insert_with(|| Box::new(Vec::new()));
                if let Some((_, slot)) = v.iter_mut().find(|(k, _)| *k == n) {
                    *slot = file;
                } else {
                    v.push((n, file));
                }
            }
            None => {
                if let Some(v) = self.extra.as_deref_mut() {
                    v.retain(|(k, _)| *k != n);
                }
            }
        }
    }
    pub fn alloc_fd(&self) -> usize {
        let mut n = 10;
        while self.get_fd(n).is_some() {
            n += 1;
        }
        n
    }
    pub fn write(&self, fd: usize, data: &[u8]) -> bool {
        match self.get_fd(fd) {
            Some(f) if fd == 2 => {
                flush_out();
                write_raw(f, data)
            }
            Some(f) => buffered_write(f, data),
            None => false,
        }
    }
    pub fn out(&self, s: &str) -> bool {
        self.write(1, &decode_raw_bytes(s))
    }
    #[inline(never)]
    pub fn outf(&self, args: std::fmt::Arguments<'_>) -> bool {
        let mut s = String::new();
        let _ = std::fmt::write(&mut s, args);
        self.out(&s)
    }
    #[cold]
    #[inline(never)]
    pub fn err(&self, s: &str) {
        self.write(2, &decode_raw_bytes(s));
    }
    #[cold]
    #[inline(never)]
    pub fn errf(&self, args: std::fmt::Arguments<'_>) {
        let mut s = String::new();
        let _ = std::fmt::write(&mut s, args);
        self.err(&s);
    }
}

// ------------------------------------------------------------------ output buffering (r4)
//
// Builtins (echo, printf, ...) used to make one write() system call per call. Writes to a *pipe*
// are now collected per thread, up to 16 KiB or 50 ms, and flushed before anything that could
// observe the order: starting a process, an in-process applet, a pipeline, $(...), read, wait,
// and the end of the thread / script. Regular files and consoles are still written directly,
// so `echo x > f; [ -s f ]` and interactive output behave exactly as before.

const OUTBUF_MAX: usize = 16 * 1024;
const OUTBUF_AGE: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Default)]
struct OutBuf {
    fd: Option<Fd>,
    data: Vec<u8>,
    since: Option<std::time::Instant>,
    /// last "is this a pipe?" answer; the Weak keeps the allocation (and so the address) unique
    kind: Option<(std::sync::Weak<File>, bool)>,
}

impl OutBuf {
    fn flush(&mut self) -> bool {
        let ok = match self.fd.take() {
            Some(f) if !self.data.is_empty() => write_raw(&f, &self.data),
            _ => true,
        };
        self.data.clear();
        self.since = None;
        ok
    }
}

thread_local! {
    static OUTBUF: std::cell::RefCell<OutBuf> = std::cell::RefCell::new(OutBuf::default());
    /// set when a write hit a closed pipe: the command list stops with status 141 (SIGPIPE)
    pub static PIPE_BROKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn outbuf_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FLASH_SH_NO_OUTBUF").is_none())
}

fn write_raw(f: &Fd, data: &[u8]) -> bool {
    crate::builtins::before_fd_write(f);
    match (&**f).write_all(data) {
        Ok(()) => true,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232) {
                PIPE_BROKEN.with(|b| b.set(true));
            }
            false
        }
    }
}

#[cfg(unix)]
fn is_pipe(f: &File) -> bool {
    use std::os::unix::fs::FileTypeExt;
    f.metadata().map(|m| m.file_type().is_fifo() || m.file_type().is_socket()).unwrap_or(false)
}

#[cfg(windows)]
fn is_pipe(f: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    unsafe { windows_sys::Win32::Storage::FileSystem::GetFileType(f.as_raw_handle() as _) == 3 /* FILE_TYPE_PIPE */ }
}

fn buffered_write(f: &Fd, data: &[u8]) -> bool {
    if !outbuf_enabled() {
        return write_raw(f, data);
    }
    OUTBUF.with(|b| {
        let mut b = b.borrow_mut();
        let same = b.fd.as_ref().is_some_and(|g| Arc::ptr_eq(g, f));
        if !same {
            if !b.flush() {
                return false;
            }
            let pipe = match &b.kind {
                Some((w, k)) if std::sync::Weak::ptr_eq(w, &Arc::downgrade(f)) => *k,
                _ => {
                    let k = is_pipe(f);
                    b.kind = Some((Arc::downgrade(f), k));
                    k
                }
            };
            if !pipe || data.len() >= OUTBUF_MAX {
                return write_raw(f, data);
            }
            b.fd = Some(f.clone());
            b.since = Some(std::time::Instant::now());
        }
        b.data.extend_from_slice(data);
        if b.data.len() >= OUTBUF_MAX || b.since.is_some_and(|t| t.elapsed() >= OUTBUF_AGE) {
            return b.flush();
        }
        true
    })
}

/// Write out this thread's buffered builtin output (see above).
pub fn flush_out() {
    OUTBUF.with(|b| {
        if let Ok(mut b) = b.try_borrow_mut() {
            b.flush();
        }
    });
}

#[cfg(unix)]
fn dup_std(n: i32) -> Option<File> {
    use std::os::fd::BorrowedFd;
    if n < 0 || unsafe { libc::fcntl(n, libc::F_GETFD) } < 0 {
        return None;
    }
    let b = unsafe { BorrowedFd::borrow_raw(n) };
    b.try_clone_to_owned().ok().map(File::from)
}

#[cfg(windows)]
fn dup_std(n: i32) -> Option<File> {
    use std::os::windows::io::AsHandle;
    let h = match n {
        0 => std::io::stdin().as_handle().try_clone_to_owned(),
        1 => std::io::stdout().as_handle().try_clone_to_owned(),
        _ => std::io::stderr().as_handle().try_clone_to_owned(),
    };
    h.ok().map(File::from)
}

pub fn make_pipe() -> std::io::Result<(File, File)> {
    make_pipe_sized(256 * 1024)
}

pub fn make_pipe_sized(win_buf: u32) -> std::io::Result<(File, File)> {
    #[cfg(unix)]
    {
        let _ = win_buf;
        use std::os::fd::OwnedFd;
        let (r, w) = std::io::pipe()?;
        Ok((File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w))))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{FromRawHandle, RawHandle};
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Pipes::CreatePipe;
        let mut r: HANDLE = std::ptr::null_mut();
        let mut w: HANDLE = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut r, &mut w, std::ptr::null(), win_buf) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { Ok((File::from_raw_handle(r as RawHandle), File::from_raw_handle(w as RawHandle))) }
    }
}

/// Non-local control flow.
#[derive(Debug, Clone)]
pub enum Flow {
    Break(usize),
    BreakErr(usize),
    Continue(usize),
    Return(i32),
    Exit(i32),
    /// Expansion/subscript/readonly error that aborts the current top-level line (caught by `run_top_line`).
    CmdAbort(i32),
    /// Arithmetic expansion / negative-substring error (`$(( 1+ ))`, `${s:0:-9}`): aborts current
    /// top-level line without triggering `set -e`; exits with `fatal_status()` under `set -o posix`.
    ArithAbort(i32),
    /// Integer-variable arithmetic error (`declare -i` / `n=1/0`): aborts current line in script files, exits in `-c`/`eval`.
    IntArith(i32),
}

/// A failure while applying command redirections: either a normal diagnostic message or a control-flow unwind.
pub enum RedirErr {
    Msg(String),
    MsgAt(String, Option<Fd>),
    Flow(Flow),
}

impl From<String> for RedirErr {
    fn from(s: String) -> Self { RedirErr::Msg(s) }
}
impl From<Flow> for RedirErr {
    fn from(f: Flow) -> Self { RedirErr::Flow(f) }
}

pub type R<T> = Result<T, Flow>;

/// Associative array that lists its keys in the order bash does: bash keeps them in a hash
/// table of 1024 buckets (FNV-1 hash of the key), walks the buckets in order and puts the newest
/// key first within a bucket. Scripts' output (`${!h[@]}`, `declare -p`) then matches bash.
#[derive(Clone, Debug, Default)]
pub struct AMap {
    m: HashMap<String, (u64, String)>,
    seq: u64,
}

fn bash_hash_bucket(s: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for b in s.bytes() {
        h = h.wrapping_mul(16777619);
        h ^= b as u32;
    }
    h & 1023
}

impl AMap {
    pub fn get(&self, k: &str) -> Option<&String> {
        self.m.get(k).map(|x| &x.1)
    }
    pub fn get_mut(&mut self, k: &str) -> Option<&mut String> {
        self.m.get_mut(k).map(|x| &mut x.1)
    }
    pub fn insert(&mut self, k: String, v: String) {
        match self.m.entry(k) {
            std::collections::hash_map::Entry::Occupied(mut o) => {
                o.get_mut().1 = v;
            }
            std::collections::hash_map::Entry::Vacant(va) => {
                self.seq += 1;
                va.insert((self.seq, v));
            }
        }
    }
    pub fn remove(&mut self, k: &str) -> Option<String> {
        self.m.remove(k).map(|x| x.1)
    }
    pub fn contains_key(&self, k: &str) -> bool {
        self.m.contains_key(k)
    }
    pub fn len(&self) -> usize {
        self.m.len()
    }
    pub fn is_empty(&self) -> bool {
        self.m.is_empty()
    }
    /// entries in bash's order
    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        let mut v: Vec<(u32, u64, &String, &String)> =
            self.m.iter().map(|(k, (q, val))| (bash_hash_bucket(k), *q, k, val)).collect();
        // Insertion sequence uniquely breaks bucket ties; no stable sort or second Vec needed.
        crate::applets::sort_cold(&mut v, |a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        v.into_iter().map(|(_, _, k, val)| (k, val))
    }
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(k, _)| k)
    }
    pub fn values(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(_, v)| v)
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Str(String),
    Int(i64),
    Arr(BTreeMap<usize, String>),
    Assoc(AMap),
}

#[derive(Clone, Debug)]
pub struct Var {
    pub val: Value,
    pub exported: bool,
    pub readonly: bool,
    pub integer: bool,
    pub case: u8, // 0, or the persistent declare -u/-l attribute
    /// `local x` without value: declared but unset
    pub unset: bool,
    /// `declare -n` / `local -n`: the value is the name of the variable this one refers to
    pub nref: bool,
}

/// bash's error-message context prefix for a malformed trap action. RETURN is
/// empty: bash silently ignores parse errors in RETURN trap actions.
fn trap_err_ctx(name: &str) -> &'static str {
    match name {
        "EXIT" => "exit trap: ",
        "ERR" => "error trap: ",
        "DEBUG" => "debug trap: ",
        "RETURN" => "",
        _ => "trap: ",
    }
}

impl Var {
    pub fn new(s: String) -> Var {
        Var { val: Value::Str(s), exported: false, readonly: false, integer: false, case: 0, unset: false, nref: false }
    }
    pub fn flags(&self) -> String {
        let mut flags = String::new();
        match self.val {
            Value::Arr(_) => flags.push('a'),
            Value::Assoc(_) => flags.push('A'),
            _ => {}
        }
        if self.integer { flags.push('i'); }
        if self.nref { flags.push('n'); }
        if self.readonly { flags.push('r'); }
        if self.exported { flags.push('x'); }
        if self.case != 0 { flags.push(self.case as char); }
        flags
    }
    pub fn apply_case(case: u8, val: String) -> String {
        match case {
            b'u' => val.to_uppercase(),
            b'l' => val.to_lowercase(),
            b'c' => {
                let mut chars = val.chars();
                let Some(first) = chars.next() else { return val };
                let mut out = String::with_capacity(val.len());
                for c in first.to_uppercase() {
                    out.push(c);
                }
                for c in chars {
                    for lc in c.to_lowercase() {
                        out.push(lc);
                    }
                }
                out
            }
            _ => val,
        }
    }
    pub fn convert(&self, val: String) -> String {
        Self::apply_case(self.case, val)
    }
    pub fn scalar(&self) -> Option<String> {
        if self.unset {
            return None;
        }
        match &self.val {
            Value::Str(s) => Some(s.clone()),
            Value::Int(n) => Some(n.to_string()),
            Value::Arr(m) => m.get(&0).cloned(),
            Value::Assoc(m) => m.get("0").cloned(),
        }
    }
}

// Shell flags changed by 'set', distinct from shopt. 'local -' saves only
// these flags, without cloning the shopt names or allocating per call.
#[derive(Clone, Copy, Default, Debug)]
pub struct SetOpts {
    pub errexit: bool,
    pub noexec: bool,
    pub posix: bool,
    pub errtrace: bool,
    pub functrace: bool,
    pub nounset: bool,
    pub pipefail: bool,
    pub xtrace: bool,
    pub noglob: bool,
    pub noclobber: bool,
    pub allexport: bool,
    pub nobraceexpand: bool,
    pub monitor: bool,
}

#[derive(Clone, Default, Debug)]
pub struct Opts {
    pub set: SetOpts,
    pub inherit_errexit: bool,
    pub lastpipe: bool,
    pub localvar_unset: bool,
    pub varredir_close: bool,
    pub nullglob: bool,
    pub dotglob: bool,
    pub failglob: bool,
    pub globstar: bool,
    pub nocasematch: bool,
    pub nocaseglob: bool,
    pub xpg_echo: bool,
    pub expand_aliases: bool,
    /// Other shopt names whose state differs from the default.
    pub misc_shopt: Vec<String>,
}

impl std::ops::Deref for Opts {
    type Target = SetOpts;
    fn deref(&self) -> &SetOpts { &self.set }
}
impl std::ops::DerefMut for Opts {
    fn deref_mut(&mut self) -> &mut SetOpts { &mut self.set }
}
impl Opts {
    pub fn extglob(&self) -> bool {
        self.misc_shopt.iter().any(|x| x == "extglob")
    }
    pub fn extdebug(&self) -> bool {
        self.misc_shopt.iter().any(|x| x == "extdebug")
    }
    pub fn extquote(&self) -> bool {
        !self.misc_shopt.iter().any(|x| x == "extquote")
    }
    pub fn globskipdots(&self) -> bool {
        !self.misc_shopt.iter().any(|x| x == "globskipdots")
    }
    pub fn shopt_enabled(&self, name: &str) -> bool {
        crate::builtins::shopt_is_enabled(self, name)
    }
}

#[derive(Clone, Debug)]
pub struct FuncEntry {
    pub name: Arc<str>,
    pub body: Arc<Command>,
    pub src: Arc<str>,
    pub def_source: Arc<str>,
    pub exported: bool,
    pub readonly: bool,
}

#[derive(Clone, Debug)]
pub enum CallFrame {
    Func { entry: Arc<FuncEntry>, call_line: usize },
    Script { func: &'static str, source: Arc<str>, call_line: usize },
}

impl CallFrame {
    pub fn func_name(&self) -> &str {
        match self {
            CallFrame::Func { entry, .. } => &entry.name,
            CallFrame::Script { func, .. } => func,
        }
    }
    pub fn def_source(&self) -> &str {
        match self {
            CallFrame::Func { entry, .. } => &entry.def_source,
            CallFrame::Script { source, .. } => source,
        }
    }
    pub fn call_line(&self) -> usize {
        match self {
            CallFrame::Func { call_line, .. } | CallFrame::Script { call_line, .. } => *call_line,
        }
    }
}

#[derive(Clone, Default)]
pub struct RareShell {
    pub bash_command: String,
    pub temp_saved: Vec<(usize, Option<Fd>)>,
    pub pipe_outsubs: Vec<u32>,
    pub dir_stack: Vec<PathBuf>,
    pub subshell_traps: HashMap<String, String>,
    pub seconds_base: Option<(std::time::Instant, i64)>,
    pub exec_string: Option<String>,
    pub from_stdin: bool,
    pub disabled_builtins: Vec<String>,
    pub test_v: Vec<(String, bool)>,
    pub hash_tbl: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
    pub arith_warns: Vec<String>,
    pub exit_trap_status: Option<i32>,
}

#[derive(Clone)]
pub struct Shell {
    pub local_opts: Option<SetOpts>,
    pub globals: Globals,
    pub locals: Vec<Option<HashMap<String, Var>>>,
    pub funcs: HashMap<String, Arc<FuncEntry>>,
    pub pos: Vec<String>,
    pub arg0: String,
    pub status: i32,
    pub opts: Opts,
    pub cwd: PathBuf,
    pub cond_depth: usize,
    pub call_frames: Vec<CallFrame>,
    pub func_depth: usize,
    pub loop_depth: usize,
    pub last_bg: Option<u32>,
    pub jobs: crate::jobs::Table,
    /// $BASHPID: the process id for the main shell, a shell-side id for thread subshells.
    pub bashpid: u32,
    pub in_trap: bool,
    /// counts $(...) runs: an assignment-only command takes the status of its last one
    pub cmdsubs: u64,
    /// set once any nameref exists, so plain scripts skip the resolution step
    pub has_nref: bool,
    /// $_ : last argument of the previous simple command
    pub last_arg: String,
    /// while a trap runs, $LINENO reports the line that triggered it (like bash)
    pub trap_line: Option<usize>,
    pub traps: HashMap<String, String>,
    pub subshell: usize,
    /// inside `( )` or `$( )`: a fatal expansion error (`set -u`) ends it with status 1, as in
    /// bash, not the 127 of the main shell or a pipeline element
    pub paren_sub: bool,
    pub line: usize,
    pub start: std::time::Instant,
    pub shell_pid: u32,
    pub getopts_sub: usize,
    pub source_depth: usize,
    /// > 0 while a `${!x}` target's subscript is evaluated: arithmetic may only read
    /// (no `=`, compound assignment, `++` or `--`), even through variable values
    pub arith_ro: u32,
    /// a fatal error inside a builtin that reports by status (`read 'a[1+]'`): the status
    /// the shell exits with once the builtin returns, like bash's expansion errors
    pub pending_exit: Option<i32>,
    /// Current file creation mask (`umask`), defaults to 0o022.
    pub umask: u32,
    /// True if `set -- ...` replaced positional parameters inside the current `source` frame.
    pub pos_replaced: bool,
    /// True if the current function frame declared a local `OPTIND` (to restore `getopts_sub`).
    pub optind_local: bool,
    /// Bumped whenever `trap` sets or clears DEBUG (so functions know whether DEBUG was modified).
    pub trap_debug_gen: u32,
    pub trap_err_gen: u32,
    /// Recursion guard for subscripted nameref resolution (separate from `${!x}` read-only `arith_ro`).
    pub nref_depth: u8,
    /// True while top of `self.locals` is a temporary prefix-assignment frame (`K=v cmd`).
    pub temp_frame: bool,
    /// True once `run_exit_trap` has started in this shell (prevents re-firing self-installed EXIT traps).
    pub exit_trap_done: bool,
    /// True while executing a top-level script file (not `-c` / eval / subshell).
    pub in_file_top: bool,
    /// Sticky flag set if `FUNCNEST` was ever defined, letting `call_function` skip lookup.
    pub has_funcnest: bool,
    /// Cached flag: true when global `PIPESTATUS` is a plain `[0]` array (skips HashMap+BTreeMap checks per command).
    pub pipestatus_zero: bool,
    /// Set by `exec_builtin` when a bare `exec` / `command exec` commits persistent redirections.
    pub bare_exec_persisted: bool,
    /// Infrequently used state ($BASH_COMMAND, saved temp fds), boxed so `Shell::clone()` stays small & fast.
    pub rare: Option<Box<RareShell>>,
}


pub enum Resolved {
    Applet,
    Path(PathBuf),
    /// `sh` / `bash`: this flash-sh itself, started again (see `self_shell`)
    SelfShell,
    NotFound,
}

/// `/dev/stdin` `/dev/stdout` `/dev/stderr` `/dev/fd/N`: the descriptor they name.
fn dev_std_fd(target: &str) -> Option<usize> {
    match target {
        "/dev/stdin" => Some(0),
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => target.strip_prefix("/dev/fd/")?.parse::<usize>().ok(),
    }
}

/// `sh` and `bash` run this flash-sh. Always on Windows (there is no sh there, and `bash` on
/// PATH is usually System32\bash.exe, the WSL launcher); elsewhere only when PATH has neither
/// (FLASH_SH_SELF_SH=1 forces it, for tests). FLASH_SH_SELF_SH=0 turns it off.
pub fn self_shell(name: &str) -> bool {
    if name != "sh" && name != "bash" {
        return false;
    }
    match std::env::var("FLASH_SH_SELF_SH").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => path::IS_WIN,
    }
}

#[cold]
#[inline(never)]
fn err_readonly(name: &str) -> String {
    format!("{}: readonly variable", name)
}

#[cold]
#[inline(never)]
fn err_bad_sub(name: &str, idx: Option<i64>) -> String {
    match idx {
        Some(i) => format!("{}[{}]: bad array subscript", name, i),
        None => format!("{}: bad array subscript", name),
    }
}

#[cold]
#[inline(never)]
fn err_bad_fd(target: &str) -> String {
    format!("{}: Bad file descriptor", target)
}

#[cold]
#[inline(never)]
fn err_target_io(target: &str, e: &std::io::Error) -> String {
    format!("{}: {}", target, io_err_text(e))
}

impl Shell {
    pub fn new(arg0: &str, args: Vec<String>) -> Shell {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut sh = Shell {
            globals: Globals::default(),
            locals: vec![],
            funcs: HashMap::default(),
            pos: args,
            arg0: arg0.to_string(),
            status: 0,
            opts: Opts::default(),
            local_opts: None,
            cwd,
            cond_depth: 0,
            call_frames: vec![],
            func_depth: 0,
            loop_depth: 0,
            last_bg: None,
            jobs: crate::jobs::Table::default(),
            bashpid: std::process::id(),
            in_trap: false,
            cmdsubs: 0,
            has_nref: false,
            last_arg: String::new(),
            trap_line: None,
            traps: HashMap::default(),
            subshell: 0,
            paren_sub: false,
            line: 0,
            start: std::time::Instant::now(),
            shell_pid: std::process::id(),
            getopts_sub: 1,
            source_depth: 0,
            arith_ro: 0,
            pending_exit: None,
            umask: crate::umask::process_umask(),
            pos_replaced: false,
            optind_local: false,
            trap_debug_gen: 0,
            trap_err_gen: 0,
            nref_depth: 0,
            temp_frame: false,
            exit_trap_done: false,
            in_file_top: false,
            has_funcnest: false,
            pipestatus_zero: false,
            bare_exec_persisted: false,
            rare: None,
        };
        let inherited_encoded = INHERITED_ENCODED.load(std::sync::atomic::Ordering::Relaxed);
        for (k, v) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            let v = encode_os_str(&v, inherited_encoded);
            if let Some(rest) = k.strip_prefix("BASH_FUNC_").and_then(|s| s.strip_suffix("%%")) {
                if !rest.is_empty() && (v.starts_with("() ") || v.starts_with("(){")) {
                    let body_src = v[2..].trim();
                    let def = format!("{}() {}", rest, body_src);
                    if let Ok(prog) = crate::parser::parse_script(&def) {
                        if let Some(item) = prog.items.first() {
                            if let Some(Command::FuncDef(_, body, src)) = item.cmd.first.cmds.first().map(|c| c.as_ref()) {
                                sh.funcs.insert(
                                    rest.to_string(),
                                    Arc::new(FuncEntry {
                                        name: Arc::from(rest),
                                        body: body.clone(),
                                        src: src.clone(),
                                        def_source: Arc::from("environment"),
                                        exported: true,
                                        readonly: false,
                                    }),
                                );
                                continue;
                            }
                        }
                    }
                }
            }
            let k = if path::IS_WIN && k.eq_ignore_ascii_case("PATH") { "PATH".to_string() } else { k };
            if k == "FUNCNEST" {
                sh.has_funcnest = true;
            }
            let mut var = Var::new(v);
            var.exported = true;
            sh.globals.insert(k, var);
        }
        let no_auto_home = sh.globals.remove("FLASH_SH_NO_HOME").is_some();
        if path::IS_WIN {
            // Like Git Bash: a native HOME (C:\Users\x) is shown to scripts as /c/Users/x, so
            // `cd ~; [ "$PWD" = "$HOME" ]` holds. It is converted back for native children.
            if let Some(h) = sh.get_str("HOME") {
                let b = h.as_bytes();
                if b.len() >= 2 && b[1] == b':' || h.contains('\\') {
                    if let Some(v) = sh.globals.get_mut("HOME") {
                        v.val = Value::Str(path::native_to_posix_w(&h, true));
                    }
                }
            }
            if !no_auto_home && sh.get_str("HOME").is_none() {
                if let Some(up) = sh.get_str("USERPROFILE") {
                    let mut v = Var::new(path::native_to_posix_w(&up, true));
                    v.exported = true;
                    sh.globals.insert("HOME".into(), v);
                }
            }
        }
        let pwd = path::to_posix(&sh.cwd);
        let mut v = Var::new(pwd);
        v.exported = true;
        sh.globals.insert("PWD".into(), v);
        sh.globals.insert("IFS".into(), Var::new(" \t\n".into()));
        sh.globals.insert("OPTIND".into(), Var { integer: true, ..Var::new("1".into()) });
        sh.globals.insert("BASH_VERSION".into(), Var::new("5.2.0(1)-flash".into()));
        let mut vi = BTreeMap::new();
        for (i, s) in ["5", "2", "0", "1", "release", if path::IS_WIN { "x86_64-pc-msys" } else { "x86_64-pc-linux-gnu" }].iter().enumerate() {
            vi.insert(i, (*s).to_string());
        }
        sh.globals.insert("BASH_VERSINFO".into(), Var { val: Value::Arr(vi), readonly: true, ..Var::new(String::new()) });
        if let Ok(exe) = std::env::current_exe() {
            sh.globals.insert("BASH".into(), Var::new(path::to_posix(&exe)));
        }
        sh.globals.insert("FLASH_SH".into(), Var::new(env!("CARGO_PKG_VERSION").into()));
        let os = if path::IS_WIN { "msys" } else { "linux-gnu" };
        sh.globals.insert("OSTYPE".into(), Var::new(os.into()));
        let shlvl = sh.get_str("SHLVL").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0).max(0) + 1;
        let mut sv = Var::new(shlvl.to_string());
        sv.exported = true;
        sh.globals.insert("SHLVL".into(), sv);
        sh.globals.insert("PPID".into(), Var { readonly: true, integer: true, ..Var::new(parent_pid().to_string()) });
        let (uid, euid) = current_uids();
        sh.globals.insert("UID".into(), Var { readonly: true, integer: true, ..Var::new(uid.to_string()) });
        sh.globals.insert("EUID".into(), Var { readonly: true, integer: true, ..Var::new(euid.to_string()) });
        // bash marks these dynamic specials integer as well. Placeholders carry the attribute
        // for `declare -i` listings / `declare -p`; reads still go through get_special_str.
        for n in ["BASHPID", "HISTCMD", "RANDOM", "SRANDOM"] {
            sh.globals.insert(n.into(), Var { integer: true, unset: true, ..Var::new(String::new()) });
        }
        sh
    }

    // ------------------------------------------------------------ variables

    pub fn lookup(&self, name: &str) -> Option<&Var> {
        let target = self.ref_name_checked(name)?;
        self.lookup_raw(target)
    }

    pub fn lookup_raw(&self, name: &str) -> Option<&Var> {
        for f in self.locals.iter().rev().flatten() {
            if let Some(v) = f.get(name) {
                return Some(v);
            }
        }
        self.globals.get(name)
    }

    /// Follow nameref hops, returning `None` if a circular name reference is detected.
    pub fn ref_name_checked<'a>(&'a self, mut name: &'a str) -> Option<&'a str> {
        if !self.has_nref {
            return Some(name);
        }
        let mut seen: [&str; 16] = [""; 16];
        let mut nseen = 0usize;
        loop {
            let Some(Var { nref: true, unset: false, val: Value::Str(t), .. }) = self.lookup_raw(name) else {
                return Some(name);
            };
            if t.is_empty() {
                return Some(name);
            }
            let ts = t.as_str();
            if ts == name || seen[..nseen].contains(&ts) {
                return None;
            }
            if nseen >= seen.len() {
                return None;
            }
            seen[nseen] = name;
            nseen += 1;
            name = ts;
        }
    }

    pub fn is_circular_ref(&self, name: &str) -> bool {
        self.has_nref && self.ref_name_checked(name).is_none()
    }

    /// Follow at most eight nameref hops without allocating intermediate names.
    pub fn ref_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.ref_name_checked(name).unwrap_or(name)
    }

    // Mutating callers can keep borrowing the input unless it was a reference.
    pub fn resolve_ref<'a>(&self, name: &'a str) -> std::borrow::Cow<'a, str> {
        let target = self.ref_name(name);
        if target == name { std::borrow::Cow::Borrowed(name) } else { std::borrow::Cow::Owned(target.to_owned()) }
    }

    fn lookup_mut(&mut self, name: &str) -> Option<&mut Var> {
        if !self.has_nref { return self.lookup_mut_raw(name); }
        let target = self.ref_name_checked(name)?.to_owned();
        self.lookup_mut_raw(&target)
    }

    pub fn lookup_mut_raw(&mut self, name: &str) -> Option<&mut Var> {
        // One hash lookup per frame, no unsafe: `find_map` hands the `&mut` out through the
        // iterator, and `globals` is a field disjoint from `locals`, so both borrows are fine.
        // (Returning `f.get_mut(name)` from inside a `for` loop is what NLL rejects.)
        self.locals.iter_mut().rev().flatten().find_map(|f| f.get_mut(name)).or_else(|| self.globals.get_mut(name))
    }

    pub fn is_nameref(&self, name: &str) -> bool {
        self.lookup_raw(name).is_some_and(|v| v.nref && !v.unset)
    }

    pub fn current_source(&self) -> String {
        self.call_frames
            .last()
            .map(|f| f.def_source().to_string())
            .unwrap_or_else(|| self.arg0.clone())
    }

    pub fn funcname_vec(&self) -> Vec<String> {
        if self.func_depth == 0 {
            return vec![];
        }
        self.call_frames.iter().rev().map(|f| f.func_name().to_string()).collect()
    }

    pub fn bash_source_vec(&self) -> Vec<String> {
        self.call_frames.iter().rev().map(|f| f.def_source().to_string()).collect()
    }

    pub fn bash_lineno_vec(&self) -> Vec<String> {
        self.call_frames.iter().rev().map(|f| f.call_line().to_string()).collect()
    }

    pub fn dirstack_vec(&self) -> Vec<String> {
        let mut out = vec![path::to_posix(&self.cwd)];
        if let Some(r) = self.rare.as_deref() {
            for d in r.dir_stack.iter().rev() {
                out.push(path::to_posix(d));
            }
        }
        out
    }

    #[inline(never)]
    fn get_special_str(&self, name: &str) -> Option<Option<String>> {
        match name {
            "RANDOM" => {
                // xorshift seeded from the clock, or from `RANDOM=n` (then reproducible, like bash)
                use std::sync::atomic::Ordering::SeqCst;
                let mut x = RNG.load(SeqCst);
                if x == 0 {
                    x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
                }
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                RNG.store(x, SeqCst);
                Some(Some(((x >> 33) % 32768).to_string()))
            }
            "SRANDOM" => {
                let mut b = [0u8; 4];
                if !fill_random(&mut b) {
                    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
                    b = (n as u32).to_ne_bytes();
                }
                Some(Some(u32::from_ne_bytes(b).to_string()))
            }
            "EPOCHSECONDS" => Some(Some(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs().to_string())),
            "EPOCHREALTIME" => {
                let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
                Some(Some(format!("{}.{:06}", d.as_secs(), d.subsec_micros())))
            }
            "_" => Some(Some(self.last_arg.clone())),
            "SECONDS" => {
                let secs = match self.rare.as_deref().and_then(|r| r.seconds_base) {
                    Some((t, base)) => base.saturating_add(t.elapsed().as_secs() as i64).max(0),
                    None => self.start.elapsed().as_secs() as i64,
                };
                Some(Some(secs.to_string()))
            }
            "LINENO" => Some(Some(self.trap_line.unwrap_or(self.line).to_string())),
            "BASHPID" => Some(Some(self.bashpid.to_string())),
            "HISTCMD" => Some(Some("0".into())),
            "BASH_SUBSHELL" => Some(Some(self.subshell.to_string())),
            "BASH_COMMAND" => Some(Some(self.rare.as_deref().map_or_else(String::new, |r| r.bash_command.clone()))),
            "SHELLOPTS" => Some(Some(builtins::shellopts_string(self))),
            "BASHOPTS" => Some(Some(builtins::bashopts_string(self))),
            "BASH_EXECUTION_STRING" => Some(self.rare.as_deref().and_then(|r| r.exec_string.clone())),
            "DIRSTACK" => Some(Some(path::to_posix(&self.cwd))),
            "FUNCNAME" => Some(if self.func_depth > 0 {
                self.call_frames.last().map(|f| f.func_name().to_string())
            } else {
                None
            }),
            "BASH_SOURCE" => Some(self.call_frames.last().map(|f| f.def_source().to_string())),
            "BASH_LINENO" => Some(self.call_frames.last().map(|f| f.call_line().to_string())),
            "BASH_ALIASES" => Some(self.rare.as_deref().and_then(|r| r.aliases.get("0").cloned())),
            _ => None,
        }
    }

    pub fn get_str(&self, name: &str) -> Option<String> {
        if may_be_special_read(name) {
            if let Some(v) = self.get_special_str(name) {
                return v;
            }
        }
        self.lookup(name).and_then(|v| v.scalar())
    }

    // A nameref can denote one element, not a scalar named literally "a[i]".
    // Resolve the subscript at access time with the same inert parser used by
    // read/printf. Report failures through the caller (also used by arithmetic).
    fn ref_element(&mut self, target: &str) -> Result<(String, String, i64), String> {
        if self.nref_depth < 8 {
            self.nref_depth += 1;
            let result = self.elem_target(target, &Io::default());
            self.nref_depth -= 1;
            if let Ok(Ok(crate::expand::ElemTarget::Elem(n, k, i))) = result {
                return Ok((n, k, i));
            }
        }
        Err(err_bad_sub(target, None))
    }

    pub fn scalar_value(&mut self, name: &str) -> Result<Option<String>, String> {
        if self.has_nref {
            let target = self.resolve_ref(name);
            if let std::borrow::Cow::Owned(t) = target {
                if !t.contains('[') { return Ok(self.lookup_raw(&t).and_then(Var::scalar)); }
                let (n, k, i) = self.ref_element(&t)?;
                return Ok(self.get_elem(&n, &k, i));
            }
        }
        Ok(self.get_str(name))
    }

    pub fn is_set(&self, name: &str) -> bool {
        if may_be_special_read(name) {
            match name {
                "RANDOM" | "SRANDOM" | "EPOCHSECONDS" | "EPOCHREALTIME" | "SECONDS" | "LINENO"
                | "BASHPID" | "HISTCMD" | "BASH_SUBSHELL" | "BASH_COMMAND" | "SHELLOPTS" | "BASHOPTS" | "DIRSTACK" | "_" => return true,
                "BASH_EXECUTION_STRING" => return self.rare.as_deref().is_some_and(|r| r.exec_string.is_some()),
                "FUNCNAME" => return self.func_depth > 0,
                "BASH_SOURCE" | "BASH_LINENO" => return !self.call_frames.is_empty(),
                "BASH_ALIASES" => return self.rare.as_deref().is_some_and(|r| r.aliases.contains_key("0")),
                _ => {}
            }
        }
        self.lookup(name).is_some_and(|v| !v.unset && match &v.val {
            Value::Str(_) | Value::Int(_) => true,
            Value::Arr(m) => m.contains_key(&0),
            Value::Assoc(m) => m.contains_key("0"),
        })
    }

    // A declaration with -g selects the destination only: RHS expansion
    // and arithmetic still see the ordinary dynamically scoped environment.
    pub fn binding(&self, name: &str, global: bool) -> Option<&Var> {
        if global { self.globals.get(name) } else { self.lookup(name) }
    }

    pub fn binding_mut(&mut self, name: &str, global: bool) -> Option<&mut Var> {
        if global { self.globals.get_mut(name) } else { self.lookup_mut(name) }
    }

    fn eval_int_val(&mut self, val: &str, append: bool, old: Option<&str>) -> Result<String, String> {
        let n = crate::arith::eval(val, self)?;
        let total = if append {
            old.and_then(crate::arith::plain_int).unwrap_or(0).wrapping_add(n)
        } else {
            n
        };
        Ok(total.to_string())
    }

    pub fn set_var(&mut self, name: &str, val: String) -> Result<(), String> {
        self.set_scalar_mode(name, val, false, false)
    }

    #[cold]
    #[inline(never)]
    fn handle_special_write(&mut self, name: &str, val: &str, append: bool) -> Option<Result<(), String>> {
        match name {
            "OPTIND" => {
                self.getopts_sub = 1;
                None
            }
            "PATH" => {
                if let Some(r) = self.rare.as_deref_mut() { r.hash_tbl.clear(); }
                None
            }
            "PIPESTATUS" => {
                self.pipestatus_zero = false;
                None
            }
            "RANDOM" => {
                let seed: u64 = val.trim().parse().unwrap_or(0);
                RNG.store(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1, std::sync::atomic::Ordering::SeqCst);
                Some(Ok(()))
            }
            "SECONDS" => {
                let base = if append {
                    let cur = self.get_str("SECONDS").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                    cur.saturating_add(val.trim().parse::<i64>().unwrap_or(0))
                } else {
                    val.trim().parse::<i64>().unwrap_or(0)
                };
                self.rare.get_or_insert_with(Default::default).seconds_base = Some((std::time::Instant::now(), base));
                Some(Ok(()))
            }
            "FUNCNEST" => {
                self.has_funcnest = true;
                None
            }
            "SHELLOPTS" | "BASHOPTS" => Some(Err(err_readonly(name))),
            _ => None,
        }
    }

    fn set_scalar_mode(&mut self, name: &str, val: String, global: bool, append: bool) -> Result<(), String> {
        if !global && self.is_circular_ref(name) {
            return Err(format!("warning: {}: circular name reference", name));
        }
        if name.len() >= 4 && matches!(name.as_bytes()[0], b'B' | b'F' | b'O' | b'P' | b'R' | b'S') {
            if let Some(r) = self.handle_special_write(name, &val, append) {
                return r;
            }
        }
        let allexport = self.opts.allexport;
        if !append {
            if let Some(v) = self.binding_mut(name, global) {
                if v.readonly {
                    return Err(err_readonly(name));
                }
                if !v.integer {
                    v.unset = false;
                    let val = v.convert(val);
                    match &mut v.val {
                        Value::Arr(m) => { m.insert(0, val); }
                        Value::Assoc(m) => { m.insert("0".into(), val); }
                        Value::Str(s) => *s = val,
                        Value::Int(_) => v.val = Value::Str(val),
                    }
                    if allexport { v.exported = true; }
                    return Ok(());
                }
            }
        } else if !self.has_nref {
            // Amortized O(1) in-place string append (`s+="..."`), avoiding O(N²) full-string copies.
            // Variables with case conversion (-u/-l) must fall through so Bash converts the entire
            // combined string (e.g. `x=old; declare -u x; x+=a` -> `OLDA`).
            if let Some(v) = self.binding_mut(name, global) {
                if v.readonly {
                    return Err(err_readonly(name));
                }
                if !v.integer && v.case == 0 {
                    if let Value::Str(s) = &mut v.val {
                        if v.unset {
                            s.clear();
                            v.unset = false;
                        }
                        s.push_str(&val);
                        if allexport { v.exported = true; }
                        return Ok(());
                    }
                }
            }
        }
        if !global && self.has_nref {
            if self.is_circular_ref(name) {
                return Err(format!("warning: {}: circular name reference", name));
            }
            let target = self.resolve_ref(name);
            if let std::borrow::Cow::Owned(t) = target {
                if t.contains('[') {
                    let (n, k, i) = self.ref_element(&t)?;
                    return self.set_elem_mode(&n, &k, i, val, append);
                }
            }
        }
        let (is_ro, is_int) = match self.binding(name, global) {
            Some(v) => (v.readonly, v.integer),
            None => (false, false),
        };
        if is_ro {
            return Err(err_readonly(name));
        }
        let val = if is_int {
            let old = if append { self.binding(name, global).and_then(Var::scalar) } else { None };
            self.eval_int_val(&val, append, old.as_deref())?
        } else if append {
            let old = if global {
                self.binding(name, true).and_then(Var::scalar)
            } else {
                self.scalar_value(name)?
            };
            old.unwrap_or_default() + &val
        } else {
            val
        };
        if let Some(v) = self.binding_mut(name, global) {
            if v.readonly {
                return Err(err_readonly(name));
            }
            v.unset = false;
            let val = v.convert(val);
            match &mut v.val {
                Value::Arr(m) => { m.insert(0, val); }
                Value::Assoc(m) => { m.insert("0".into(), val); }
                Value::Str(s) => *s = val,
                Value::Int(_) => v.val = Value::Str(val),
            }
            if allexport { v.exported = true; }
            return Ok(());
        }
        let name = if global { name.to_owned() } else { self.resolve_ref(name).into_owned() };
        let mut v = Var::new(val);
        v.exported = allexport;
        self.globals.insert(name, v);
        Ok(())
    }

    /// Like `set_var`, reusing an existing `Value::Str` heap allocation in place (used by `read`
    /// loops so 1M-line reads allocate zero `String`s per iteration).
    pub fn set_var_str(&mut self, name: &str, val: &str) -> Result<(), String> {
        let is_special = name.len() >= 4
            && matches!(name.as_bytes()[0], b'B' | b'F' | b'O' | b'P' | b'R' | b'S')
            && matches!(name, "PATH" | "PIPESTATUS" | "RANDOM" | "OPTIND" | "SECONDS" | "SHELLOPTS" | "BASHOPTS" | "FUNCNEST");
        if !is_special && !self.has_nref {
            let allexport = self.opts.allexport;
            if let Some(Var { val: Value::Str(s), readonly: false, integer: false, case: 0, unset, exported, .. }) = self.lookup_mut(name) {
                *unset = false;
                *exported |= allexport;
                s.clear();
                s.push_str(val);
                return Ok(());
            }
        }
        self.set_var(name, val.to_owned())
    }

    /// Store an integer directly in `Value::Int(i64)` when safe (no decimal formatting or
    /// parsing overhead across arithmetic loops; converted lazily if read as text).
    pub fn set_var_int(&mut self, name: &str, v: i64) -> Result<(), String> {
        self.set_var_int_scoped(name, v, false)
    }

    pub fn set_var_int_scoped(&mut self, name: &str, v: i64, global: bool) -> Result<(), String> {
        let is_special = name.len() >= 3
            && matches!(name.as_bytes()[0], b'B' | b'F' | b'I' | b'O' | b'P' | b'R' | b'S')
            && matches!(name, "PIPESTATUS" | "RANDOM" | "OPTIND" | "IFS" | "SECONDS" | "SHELLOPTS" | "BASHOPTS" | "FUNCNEST");
        if !is_special && !self.has_nref {
            let allexport = self.opts.allexport;
            if let Some(var) = self.binding_mut(name, global) {
                if var.readonly {
                    return Err(err_readonly(name));
                }
                if matches!(var.val, Value::Str(_) | Value::Int(_)) && !var.nref {
                    var.unset = false;
                    var.val = Value::Int(v);
                    if allexport {
                        var.exported = true;
                    }
                    return Ok(());
                }
            } else if !self.has_nref {
                let mut var = Var { val: Value::Int(v), ..Var::new(String::new()) };
                var.exported = allexport;
                self.globals.insert(name.to_string(), var);
                return Ok(());
            }
        }
        self.set_scalar_mode(name, v.to_string(), global, false)
    }

    pub fn set_elem(&mut self, name: &str, key: &str, idx: i64, val: String) -> Result<(), String> {
        self.set_elem_mode(name, key, idx, val, false)
    }

    pub fn set_elem_mode(&mut self, name: &str, key: &str, idx: i64, val: String, append: bool) -> Result<(), String> {
        if self.is_circular_ref(name) {
            return Err(format!("warning: {}: circular name reference", name));
        }
        let resolved = if self.has_nref { Some(self.resolve_ref(name).into_owned()) } else { None };
        let name = resolved.as_deref().unwrap_or(name);
        if self.has_nref && name.contains('[') {
            return Err(err_bad_sub(name, None));
        }
        if name == "PIPESTATUS" {
            self.pipestatus_zero = false;
        }
        let (is_ro, is_int, is_assoc) = match self.lookup_raw(name) {
            Some(v) => (v.readonly, v.integer, matches!(v.val, Value::Assoc(_))),
            None => (false, false, false),
        };
        if is_ro {
            return Err(err_readonly(name));
        }
        if is_assoc && key.is_empty() {
            return Err(format!("{}[]: bad array subscript", name));
        }
        let val = if is_int {
            let old = if append { self.get_elem(name, key, idx) } else { None };
            self.eval_int_val(&val, append, old.as_deref())?
        } else if append {
            self.get_elem(name, key, idx).unwrap_or_default() + &val
        } else {
            val
        };
        let v = if let Some(v) = self.lookup_mut_raw(name) {
            v
        } else {
            self.globals.entry(name.to_string()).or_insert_with(|| Var {
                val: Value::Arr(BTreeMap::new()),
                ..Var::new(String::new())
            })
        };
        if v.readonly {
            return Err(err_readonly(name));
        }
        let was_set = !v.unset;
        let val = v.convert(val);
        match &mut v.val {
            Value::Assoc(m) => {
                if let Some(slot) = m.get_mut(key) {
                    *slot = val;
                } else {
                    m.insert(key.to_string(), val);
                }
            }
            Value::Arr(m) => {
                // a negative index counts from the end; before the first element it is an
                // error (bash: "a[-9]: bad array subscript"), never a write to element 0
                let i = if idx < 0 { m.keys().last().map_or(0, |k| *k as i64 + 1) + idx } else { idx };
                if i < 0 {
                    return Err(err_bad_sub(name, Some(idx)));
                }
                m.insert(i as usize, val);
            }
            Value::Str(s) => {
                // a scalar is element 0 of a one-element array
                let i = if idx < 0 { i64::from(was_set) + idx } else { idx };
                if i < 0 {
                    return Err(err_bad_sub(name, Some(idx)));
                }
                let mut m = BTreeMap::new();
                if was_set { m.insert(0usize, std::mem::take(s)); }
                m.insert(i as usize, val);
                v.val = Value::Arr(m);
            }
            Value::Int(n) => {
                let i = if idx < 0 { i64::from(was_set) + idx } else { idx };
                if i < 0 {
                    return Err(err_bad_sub(name, Some(idx)));
                }
                let mut m = BTreeMap::new();
                if was_set { m.insert(0usize, n.to_string()); }
                m.insert(i as usize, val);
                v.val = Value::Arr(m);
            }
        }
        v.unset = false;
        Ok(())
    }

    pub fn set_array(&mut self, name: &str, vals: Vec<String>) -> Result<(), String> {
        if name == "PIPESTATUS" {
            self.pipestatus_zero = false;
        }
        let mut m: BTreeMap<usize, String> = vals.into_iter().enumerate().collect();
        if let Some(v) = self.lookup_mut(name) {
            if v.readonly {
                return Err(err_readonly(name));
            }
            v.unset = false;
            if v.case != 0 {
                for s in m.values_mut() { *s = v.convert(std::mem::take(s)); }
            }
            v.val = Value::Arr(m);
            return Ok(());
        }
        let name = self.resolve_ref(name).into_owned();
        self.globals.insert(name, Var { val: Value::Arr(m), ..Var::new(String::new()) });
        Ok(())
    }

    pub fn unset_var(&mut self, name: &str) -> Result<(), String> {
        let name = self.resolve_ref(name);
        self.unset_raw(&name)
    }

    pub fn unset_raw(&mut self, name: &str) -> Result<(), String> {
        if self.lookup_raw(name).is_some_and(|v| v.readonly) {
            return Err(format!("{}: cannot unset: readonly variable", name));
        }
        if name == "PATH" {
            if let Some(r) = self.rare.as_deref_mut() { r.hash_tbl.clear(); }
        }
        if name == "PIPESTATUS" {
            self.pipestatus_zero = false;
        }
        let current = self.locals.len();
        for (i, slot) in self.locals.iter_mut().enumerate().rev() {
            let Some(frame) = slot.as_mut() else { continue };
            if let Some(v) = frame.get_mut(name) {
                // A local in a caller is removed, exposing the next outer binding.
                // The current frame (or localvar_unset) keeps an unset shadow.
                if i + 1 == current || self.opts.localvar_unset {
                    v.unset = true;
                    v.nref = false;
                    v.val = Value::Str(String::new());
                } else {
                    frame.remove(name);
                }
                return Ok(());
            }
        }
        self.globals.remove(name);
        Ok(())
    }

    pub fn declare_local_inherit(&mut self, name: &str, inherit: bool) {
        let len = self.locals.len();
        if len == 0 || self.locals[len - 1].as_ref().is_some_and(|f| f.contains_key(name)) { return; }
        let global_var = self.globals.get(name);
        if global_var.is_some_and(|v| v.readonly) { return; }
        if name == "FUNCNEST" {
            self.has_funcnest = true;
        }
        if name == "OPTIND" {
            self.getopts_sub = 1;
            self.optind_local = true;
        }
        let var = if inherit {
            match self.locals[..len - 1].iter().rev().flatten().find_map(|f| f.get(name)).or(global_var) {
                Some(v) => {
                    let mut c = v.clone();
                    c.readonly = false;
                    c
                }
                None => Var { unset: true, ..Var::new(String::new()) },
            }
        } else {
            let exported = global_var.is_some_and(|v| v.exported)
                || self.locals[..len - 1].iter().rev().flatten().any(|f| f.get(name).is_some_and(|v| v.exported));
            Var { unset: true, exported, ..Var::new(String::new()) }
        };
        let top = self.locals[len - 1].get_or_insert_with(|| {
            FRAME_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default()
        });
        top.insert(name.to_string(), var);
    }

    pub fn get_exported(&self, k: &str, temps: &[(String, String)]) -> Option<String> {
        if let Some((_, v)) = temps.iter().rev().find(|(tk, _)| tk == k) {
            return Some(v.clone());
        }
        for f in self.locals.iter().rev().flatten() {
            if let Some(v) = f.get(k) {
                if v.exported {
                    if let Some(s) = v.scalar() { return Some(s); }
                }
            }
        }
        self.globals.get(k).filter(|v| v.exported).and_then(|v| v.scalar())
    }

    pub fn is_c_locale(&self, temps: &[(String, String)]) -> bool {
        for k in ["LC_ALL", "LC_CTYPE", "LANG"] {
            if let Some(v) = self.get_exported(k, temps) {
                if !v.is_empty() {
                    return crate::applets::text::is_c_locale_val(Some(v.as_str()));
                }
            }
        }
        false
    }

    pub fn export_env(&self) -> Vec<(String, String)> {
        let mut seen: HashMap<String, String> = HashMap::default();
        for (k, v) in self.globals.iter() {
            if v.exported {
                if let Some(s) = v.scalar() {
                    seen.insert(k.clone(), s);
                }
            }
        }
        for f in self.locals.iter().flatten() {
            for (k, v) in f {
                if v.exported {
                    if let Some(s) = v.scalar() {
                        seen.insert(k.clone(), s);
                    }
                }
            }
        }
        if path::IS_WIN {
            if let Some(h) = seen.get_mut("HOME") {
                if h.starts_with('/') {
                    *h = path::to_native(h);
                }
            }
        }
        for (name, entry) in &self.funcs {
            if entry.exported {
                seen.insert(format!("BASH_FUNC_{}%%", name), format!("() {}", entry.src));
            }
        }
        seen.into_iter().collect()
    }

    pub fn ifs(&self) -> String {
        self.get_str("IFS").unwrap_or_else(|| " \t\n".into())
    }

    /// Borrowed `IFS` view without allocating `" \t\n".to_string()` on every `read` step.
    pub fn ifs_str(&self) -> &str {
        match self.lookup("IFS") {
            Some(v) if !v.unset => match &v.val {
                Value::Str(s) => s.as_str(),
                Value::Int(_) => "",
                Value::Arr(m) => m.get(&0).map(|s| s.as_str()).unwrap_or(""),
                Value::Assoc(m) => m.get("0").map(|s| s.as_str()).unwrap_or(""),
            },
            _ => " \t\n",
        }
    }

    pub fn set_cwd(&mut self, p: PathBuf, io: &Io) -> bool {
        let old_pwd = self.get_str("PWD");
        self.cwd = p;
        let mut ok = true;
        if let Some(old) = old_pwd {
            match self.set_var("OLDPWD", old) {
                Ok(()) => {
                    if let Some(v) = self.globals.get_mut("OLDPWD") {
                        v.exported = true;
                    }
                }
                Err(e) => {
                    self.errmsg(io, &e);
                    ok = false;
                }
            }
        }
        match self.set_var("PWD", path::to_posix(&self.cwd)) {
            Ok(()) => {
                if let Some(v) = self.globals.get_mut("PWD") {
                    v.exported = true;
                }
            }
            Err(e) => {
                if ok {
                    self.errmsg(io, &e);
                }
                ok = false;
            }
        }
        ok
    }

    /// Name used as the error prefix: the source of the innermost call frame (the sourced
    /// file, or the file a running function was defined in), falling back to `$0`.
    #[cold]
    #[inline(never)]
    pub fn err_script_name(&self) -> String {
        let cur = self.current_source();
        if cur.is_empty() { "flash-sh".to_string() } else { cur }
    }

    #[cold]
    #[inline(never)]
    pub fn errmsg(&self, io: &Io, msg: &str) {
        let name = self.err_script_name();
        if self.line > 0 {
            io.errf(format_args!("{}: line {}: {}\n", name, self.line, msg));
        } else {
            io.errf(format_args!("{}: {}\n", name, msg));
        }
    }

    #[cold]
    #[inline(never)]
    pub fn errf(&self, io: &Io, args: std::fmt::Arguments<'_>) {
        self.errmsg(io, &args.to_string());
    }

    #[cold]
    #[inline(never)]
    fn redir_errmsg(&self, io: &Io, err: RedirErr) -> R<i32> {
        match err {
            RedirErr::Msg(e) => {
                self.errmsg(io, &e);
                Ok(1)
            }
            RedirErr::MsgAt(e, fd2) => {
                if let Some(f) = fd2 {
                    let mut eio = Io::default();
                    eio.fds[2] = Some(f);
                    self.errmsg(&eio, &e);
                }
                Ok(1)
            }
            RedirErr::Flow(f) => Err(f),
        }
    }

    #[cold]
    #[inline(never)]
    pub fn err_kv(&self, io: &Io, cmd: &str, msg: &str) {
        self.errf(io, format_args!("{}: {}", cmd, msg));
    }

    #[cold]
    #[inline(never)]
    pub fn err_kv2(&self, io: &Io, cmd: &str, a: &str, msg: &str) {
        self.errf(io, format_args!("{}: {}: {}", cmd, a, msg));
    }

    // Trace the command on the caller's descriptors, before its own redirections.
    // PS4 is a literal prefix here; do not parse or run it as a script.
    fn trace(&self, io: &Io, text: &str) {
        let fd = self.get_str("BASH_XTRACEFD").and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| io.fds.get(n).is_some_and(Option::is_some)).unwrap_or(2);
        let mut line = self.get_str("PS4").unwrap_or_else(|| "+ ".into());
        line.push_str(text);
        line.push('\n');
        io.write(fd, &decode_raw_bytes(&line));
    }

    #[inline]
    pub fn is_builtin_enabled(&self, name: &str) -> bool {
        builtins::is_builtin(name)
            && !self
                .rare
                .as_deref()
                .is_some_and(|r| r.disabled_builtins.iter().any(|x| x == name))
    }

    pub fn flags_string(&self) -> String {
        let mut s = String::new();
        if self.opts.errexit {
            s.push('e');
        }
        s.push('h');
        if self.opts.nounset {
            s.push('u');
        }
        if self.opts.xtrace {
            s.push('x');
        }
        if self.opts.noglob {
            s.push('f');
        }
        if self.opts.functrace {
            s.push('T');
        }
        if !self.opts.nobraceexpand {
            s.push('B');
        }
        if self.opts.monitor {
            s.push('m');
        }
        if let Some(r) = self.rare.as_deref() {
            if r.from_stdin {
                s.push('s');
            }
            if r.exec_string.is_some() {
                s.push('c');
            }
        }
        s
    }

    // ------------------------------------------------------------ execution

    #[inline]
    pub fn temp_saved_mark(&self) -> usize {
        self.rare.as_deref().map_or(0, |r| r.temp_saved.len())
    }

    #[inline]
    pub fn apply_temp_redirs(&mut self, redirs: &[Redir], io: &mut Io) -> Result<usize, RedirErr> {
        let mark = self.temp_saved_mark();
        if !redirs.is_empty() {
            self.apply_redirs_in_place(redirs, io, Some(mark))?;
        }
        Ok(mark)
    }

    pub fn restore_temp_redirs(&mut self, mark: usize, io: &mut Io) {
        let Some(r) = self.rare.as_deref_mut() else { return };
        if r.temp_saved.len() <= mark {
            return;
        }
        flush_out();
        for (fd, prev) in r.temp_saved.drain(mark..).rev() {
            io.set_fd(fd, prev);
        }
    }

    pub fn run_program(&mut self, prog: &Program, io: &mut Io) -> R<i32> {
        let mut st = self.status;
        for item in &prog.items {
            if item.background {
                st = self.run_background(&item.cmd, io);
            } else {
                st = self.run_andor(&item.cmd, io)?;
            }
            self.status = st;
        }
        Ok(st)
    }

    pub fn aliases_for_parser(&self) -> Option<HashMap<String, String>> {
        if !self.opts.expand_aliases {
            return None;
        }
        let r = self.rare.as_deref()?;
        if r.aliases.is_empty() {
            None
        } else {
            Some(r.aliases.clone())
        }
    }

    fn run_top_line(
        &mut self,
        items: &[ListItem],
        io: &mut Io,
        file_top: bool,
        st: &mut i32,
    ) -> R<()> {
        for item in items {
            if self.opts.noexec {
                break;
            }
            let res = if item.background {
                Ok(self.run_background(&item.cmd, io))
            } else {
                self.run_andor(&item.cmd, io)
            };
            match res {
                Ok(s) => {
                    *st = s;
                    self.status = s;
                }
                Err(Flow::CmdAbort(s)) => {
                    *st = s;
                    self.status = s;
                    if self.opts.errexit || self.opts.posix {
                        return Err(Flow::Exit(s));
                    }
                    break;
                }
                Err(Flow::ArithAbort(s)) => {
                    *st = s;
                    self.status = s;
                    if self.opts.posix {
                        return Err(Flow::Exit(self.fatal_status()));
                    }
                    break;
                }
                Err(Flow::IntArith(s)) if file_top => {
                    *st = s;
                    self.status = s;
                    break;
                }
                Err(Flow::IntArith(s)) => return Err(Flow::Exit(s)),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn emit_parse_warnings(&mut self, warnings: Vec<(usize, String)>, io: &Io) {
        for (wline, wmsg) in warnings {
            let saved = self.line;
            self.line = wline;
            self.errmsg(io, &wmsg);
            self.line = saved;
        }
    }

    /// Incrementally parse and execute one logical line at a time (Bash's parse-then-execute
    /// top-level loop), supporting `grammar/parse-incremental`, `alias`, and mid-script `set -n`.
    pub fn run_source_incremental(
        &mut self,
        src: &str,
        io: &mut Io,
        file_top: bool,
        exit_on_syntax: bool,
        err_prefix: Option<&str>,
    ) -> R<i32> {
        if self.opts.noexec {
            return match crate::parser::parse_script_with_warnings(src) {
                Ok((_, warnings)) => {
                    self.emit_parse_warnings(warnings, io);
                    Ok(0)
                }
                Err(e) => {
                    if let Some(pref) = err_prefix {
                        io.errf(format_args!("{}: line {}: {}\n", pref, e.line, e.msg));
                    } else {
                        let saved = self.line;
                        self.line = e.line;
                        self.errmsg(io, &e.msg);
                        self.line = saved;
                    }
                    if exit_on_syntax { Err(Flow::Exit(2)) } else { Ok(2) }
                }
            };
        }
        let prev_file_top = self.in_file_top;
        if file_top {
            self.in_file_top = true;
        }
        let mut st = self.status;
        let mut ran_any = false;
        let mut parser = crate::parser::Parser::new(src);
        let out: R<i32> = (|| {
            loop {
                parser.set_aliases(self.aliases_for_parser());
                match parser.parse_next_line() {
                    Ok(Some(items)) => {
                        let warns = parser.take_warnings();
                        if !warns.is_empty() {
                            self.emit_parse_warnings(warns, io);
                        }
                        if !self.opts.noexec {
                            if !items.is_empty() {
                                ran_any = true;
                            }
                            self.run_top_line(&items, io, file_top, &mut st)?;
                        }
                    }
                    Ok(None) => {
                        let warns = parser.take_warnings();
                        if !warns.is_empty() {
                            self.emit_parse_warnings(warns, io);
                        }
                        break;
                    }
                    Err(e) => {
                        let warns = parser.take_warnings();
                        if !warns.is_empty() {
                            self.emit_parse_warnings(warns, io);
                        }
                        if let Some(pref) = err_prefix {
                            if pref == "eval" {
                                self.err_kv(io, "eval", &e.msg);
                            } else {
                                io.errf(format_args!("{}: line {}: {}\n", pref, e.line, e.msg));
                            }
                        } else {
                            let saved = self.line;
                            self.line = e.line;
                            self.errmsg(io, &e.msg);
                            self.line = saved;
                        }
                        return if exit_on_syntax { Err(Flow::Exit(2)) } else { Ok(2) };
                    }
                }
            }
            if !ran_any {
                self.status = 0;
                Ok(0)
            } else {
                Ok(st)
            }
        })();
        self.in_file_top = prev_file_top;
        out
    }

    /// Read and execute commands line-by-line from stdin (`-s` / bare `flash-sh`), leaving
    /// unread stdin lines available to commands like `read` executed by the script.
    pub fn run_stdin_stream(&mut self, io: &mut Io) -> R<i32> {
        let prev_file_top = self.in_file_top;
        self.in_file_top = true;
        let mut st = self.status;
        let mut pending = String::new();
        let mut start_line = 1usize;
        let mut first_line = true;
        let out: R<i32> = (|| {
            loop {
                crate::builtins::note_other_reader();
                let line_opt = read_one_stdin_line(io);
                let eof = match line_opt {
                    Some(raw) => {
                        let mut s = encode_raw_vec(raw);
                        if first_line {
                            first_line = false;
                            if let Some(rest) = s.strip_prefix('\u{feff}') {
                                s = rest.to_owned();
                            }
                        }
                        pending.push_str(&s);
                        false
                    }
                    None => true,
                };
                if pending.is_empty() {
                    if eof {
                        break;
                    }
                    continue;
                }
                let mut parser = crate::parser::Parser::new_with_line(&pending, start_line);
                parser.set_aliases(self.aliases_for_parser());
                parser.set_eof_is_incomplete(!eof);
                let mut parsed_items: Vec<Vec<ListItem>> = vec![];
                let mut err_opt: Option<crate::parser::ParseError> = None;
                loop {
                    match parser.parse_next_line() {
                        Ok(Some(items)) => parsed_items.push(items),
                        Ok(None) => break,
                        Err(e) => {
                            err_opt = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = err_opt {
                    if !eof && e.incomplete {
                        continue;
                    }
                    let warns = parser.take_warnings();
                    if !warns.is_empty() {
                        self.emit_parse_warnings(warns, io);
                    }
                    let saved = self.line;
                    self.line = e.line;
                    self.errmsg(io, &e.msg);
                    self.line = saved;
                    return Err(Flow::Exit(2));
                }
                let warns = parser.take_warnings();
                if !warns.is_empty() {
                    self.emit_parse_warnings(warns, io);
                }
                start_line += pending.bytes().filter(|&b| b == b'\n').count();
                pending.clear();
                if !self.opts.noexec {
                    for items in &parsed_items {
                        self.run_top_line(items, io, true, &mut st)?;
                    }
                }
                if eof {
                    break;
                }
            }
            Ok(st)
        })();
        self.in_file_top = prev_file_top;
        out
    }

    /// Run a script source string (used by -c, stdin, traps, tests).
    pub fn run_source(&mut self, src: &str, io: &mut Io) -> R<i32> {
        self.run_source_mode(src, io, false)
    }

    /// Run a script source string, optionally with script-file top-level recovery semantics.
    pub fn run_source_mode(&mut self, src: &str, io: &mut Io, file_top: bool) -> R<i32> {
        self.run_source_incremental(src, io, file_top, true, None)
    }

    fn run_background(&mut self, ao: &Arc<AndOr>, io: &Io) -> i32 {
        let text = crate::jobs::andor_src(ao) + " &";
        // `cmd args &` with an external program / applet: start the process right here so $! is
        // its real PID (kill -0 $!, wait $!, ps all see the same number as in bash).
        if let Some(r) = self.try_bg_process(ao, io, &text) {
            return r;
        }
        let mut sub = self.subshell_clone();
        let id = sub.bashpid;
        let ao = Arc::clone(ao);
        let mut io2 = io.clone();
        let ctl = Arc::new(crate::jobs::JobCtl::default());
        let ctl2 = ctl.clone();
        // runs alongside this shell: never defer `read`'s hand-back on what it can reach; and
        // everything this shell printed so far must come out before the job's output
        flush_out();
        builtins::hand_off(io);
        let h = std::thread::spawn(move || {
            crate::jobs::set_current(Some(ctl2));
            let _um = crate::umask::scope(sub.umask);
            let st = match sub.run_andor(&ao, &mut io2) {
                Ok(s) => s,
                Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                Err(_) => 0,
            };
            sub.status = st;
            let st = sub.run_exit_trap(&mut io2).unwrap_or(st);
            crate::shell::flush_out();
            sub.finish_procsub_jobs(&mut io2);
            // the job is a subshell: `>(cmd)` it still holds (an `exec >(…)`) end with it
            crate::shell::run_outsubs_since(0, true);
            crate::builtins::settle_read_window();
            crate::shell::flush_out();
            st
        });
        self.jobs.add(id, crate::jobs::Kind::Thread(Some(h)), ctl, text);
        self.last_bg = Some(id);
        0
    }

    fn try_bg_process(&mut self, ao: &AndOr, io: &Io, text: &str) -> Option<i32> {
        if !ao.rest.is_empty() || ao.first.cmds.len() != 1 || ao.first.negate {
            return None;
        }
        let sc = match &*ao.first.cmds[0] {
            Command::Simple(sc) => sc,
            _ => return None,
        };
        if !sc.decl_assigns.is_empty() || sc.words.is_empty() {
            return None;
        }
        // only when the command name is a plain word that is not a function / builtin
        let name = sc.words[0].as_plain()?;
        if self.funcs.contains_key(&name) || self.is_builtin_enabled(&name) || name == "timeout" || name.contains('=') {
            return None;
        }
        if matches!(self.resolve_command(&name), Resolved::NotFound) {
            return None;
        }
        let argv = match self.expand_words(&sc.words, io) {
            Ok(a) if !a.is_empty() => a,
            _ => return None,
        };
        let mut temps = vec![];
        for a in &sc.assigns {
            let v = match &a.value {
                AssignValue::Scalar(w) => self.expand_nosplit(w, io).ok()?,
                AssignValue::Array(ws) => self.expand_words(ws, io).ok()?.join(" "),
            };
            temps.push((a.name.clone(), v));
        }
        let io2 = match self.apply_redirs(&sc.redirs, io) {
            Ok(x) => x,
            Err(e) => {
                let _ = self.redir_errmsg(io, e);
                return Some(1);
            }
        };
        let mut cmd = match self.build_command(&argv, &temps) {
            Ok(c) => c,
            Err(_) => return None,
        };
        match spawn_with_io(&mut cmd, &io2, proc::CommandKind::Background) {
            Ok(c) => {
                let pid = c.id();
                let ctl = Arc::new(crate::jobs::JobCtl::default());
                self.jobs.add(pid, crate::jobs::Kind::Child(c), ctl, text.to_string());
                self.last_bg = Some(pid);
                Some(0)
            }
            Err(_) => None,
        }
    }

    pub fn run_andor(&mut self, ao: &AndOr, io: &mut Io) -> R<i32> {
        if ao.rest.is_empty() {
            return self.run_pipeline(&ao.first, io);
        }
        self.run_andor_chain(ao, io)
    }

    fn run_andor_chain(&mut self, ao: &AndOr, io: &mut Io) -> R<i32> {
        let n = ao.rest.len();
        let mut st = self.in_cond(|s| s.run_pipeline(&ao.first, io))?;
        for (i, (op, pl)) in ao.rest.iter().enumerate() {
            let go = match op {
                AndOrOp::And => st == 0,
                AndOrOp::Or => st != 0,
            };
            if go {
                st = if i == n - 1 { self.run_pipeline(pl, io)? } else { self.in_cond(|s| s.run_pipeline(pl, io))? };
            }
            self.status = st;
        }
        Ok(st)
    }

    pub fn in_cond<T>(&mut self, f: impl FnOnce(&mut Shell) -> R<T>) -> R<T> {
        self.cond_depth += 1;
        let r = f(self);
        self.cond_depth -= 1;
        r
    }

    #[cold]
    #[inline(never)]
    fn run_timed_pipeline(&mut self, pl: &Pipeline, posix: bool, io: &mut Io) -> R<i32> {
        let t0 = std::time::Instant::now();
        let c0 = cpu_times();
        let r = self.run_pipeline_body(pl.negate, &pl.cmds, io);
        let real = t0.elapsed().as_secs_f64();
        let c1 = cpu_times();
        let fmt = match self.get_str("TIMEFORMAT") {
            Some(f) if !posix => f,
            _ if posix => "real %2R\nuser %2U\nsys %2S".to_string(),
            _ => "\nreal\t%3lR\nuser\t%3lU\nsys\t%3lS".to_string(),
        };
        if !fmt.is_empty() {
            flush_out();
            let txt = format_times(&fmt, real, (c1.0 - c0.0).max(0.0), (c1.1 - c0.1).max(0.0));
            io.err(&(txt + "\n"));
        }
        r
    }

    pub fn run_pipeline(&mut self, pl: &Pipeline, io: &mut Io) -> R<i32> {
        if let Some(posix) = pl.time {
            return self.run_timed_pipeline(pl, posix, io);
        }
        self.run_pipeline_body(pl.negate, &pl.cmds, io)
    }

    #[inline(always)]
    fn run_pipeline_body(&mut self, negate: bool, cmds: &[Arc<Command>], io: &mut Io) -> R<i32> {
        if cmds.is_empty() {
            self.set_pipestatus(&[0]);
            let st = if negate { 1 } else { 0 };
            self.status = st;
            return Ok(st);
        }
        let had_err_trap = self.traps.contains_key("ERR");
        let (st, handled) = if let [cmd] = cmds {
            let result = if negate {
                self.in_cond(|s| s.run_stage(cmd, io))?
            } else {
                self.run_stage(cmd, io)?
            };
            self.set_pipestatus(&[result.0]);
            result
        } else {
            let (st, all, flow) = self.run_multi_pipeline(negate, cmds, io);
            if let Some(f) = flow {
                if !matches!(f, Flow::Exit(_)) {
                    self.set_pipestatus(&all);
                }
                return Err(f);
            }
            self.set_pipestatus(&all);
            (st, false)
        };
        let st = if negate { (st == 0) as i32 } else { st };
        self.status = st;
        if st != 0 && !negate && !handled && self.cond_depth == 0 {
            if had_err_trap && !self.in_trap && self.traps.contains_key("ERR") {
                let _ = self.run_trap("ERR", io)?;
            }
            if self.opts.errexit { return Err(Flow::Exit(st)); }
        }
        Ok(st)
    }

    /// $PIPESTATUS (r4). Only rewritten when it changes, so plain loops pay nothing.
    #[inline]
    fn set_pipestatus(&mut self, v: &[i32]) {
        if self.pipestatus_zero && !self.has_nref && v == [0] {
            return;
        }
        self.set_pipestatus_slow(v);
    }

    #[inline(never)]
    fn set_pipestatus_slow(&mut self, v: &[i32]) {
        // Immutable check first so subshells sharing CoW `Arc<Globals>` do NOT trigger
        // `Arc::make_mut` (deep-cloning large arrays/maps) when PIPESTATUS is already `v`.
        if let Some(Var { val: Value::Arr(m), unset: false, readonly: false, exported: false, integer: false, case: 0, nref: false }) =
            self.globals.get("PIPESTATUS")
        {
            if m.len() == v.len() && m.last_key_value().is_some_and(|(&k, _)| k == v.len() - 1) {
                if v == [0] && m.first_key_value().is_some_and(|(_, s)| s == "0") {
                    self.pipestatus_zero = true;
                    return;
                }
                if m.values().zip(v).all(|(a, b)| a.parse::<i32>().ok() == Some(*b)) {
                    self.pipestatus_zero = v == [0];
                    return;
                }
            }
        }
        // Same shape as last time (a plain 0..n array): rewrite only the changed elements in
        // place, no new map, keys or strings. Anything unusual falls through to a fresh array.
        if let Some(Var { val: Value::Arr(m), unset: false, readonly: false, exported: false, integer: false, case: 0, nref: false }) =
            self.globals.get_mut("PIPESTATUS")
        {
            // A dense map of n nonnegative keys has maximum n-1. In the
            // common one-command success case avoid two tree walks and parsing.
            if m.len() == v.len() && m.last_key_value().is_some_and(|(&k, _)| k == v.len() - 1) {
                if v == [0] && m.first_key_value().is_some_and(|(_, s)| s == "0") {
                    self.pipestatus_zero = true;
                    return;
                }
                use std::fmt::Write as _;
                for (a, b) in m.values_mut().zip(v) {
                    if a.parse::<i32>().ok() != Some(*b) {
                        a.clear();
                        let _ = write!(a, "{}", b);
                    }
                }
                self.pipestatus_zero = v == [0];
                return;
            }
        }
        let mut m = BTreeMap::new();
        for (i, s) in v.iter().enumerate() {
            m.insert(i, s.to_string());
        }
        self.globals.insert("PIPESTATUS".into(), Var { val: Value::Arr(m), ..Var::new(String::new()) });
        self.pipestatus_zero = v == [0];
    }

    /// True if a `Word` can be expanded without mutating shell state, running commands, or
    /// triggering `nounset` errors. Used to skip `subshell_clone()` for pure applet pipeline stages.
    fn is_pure_pipeline_word(&self, w: &Word) -> bool {
        fn pure_part(p: &WordPart, nounset: bool) -> bool {
            match p {
                WordPart::Lit(_) | WordPart::SQ(_) | WordPart::ExtQuote(..) | WordPart::Tilde(_) => true,
                WordPart::DQ(parts) => parts.iter().all(|x| pure_part(x, nounset)),
                WordPart::Param(pe) => {
                    !nounset
                        && !matches!(pe.name.as_str(), "RANDOM" | "BASH_SUBSHELL" | "BASHPID")
                        && matches!(pe.op, ParamOp::Plain | ParamOp::Length)
                        && matches!(pe.sub, Subscript::None | Subscript::At | Subscript::Star)
                }
                WordPart::CmdSub(_) | WordPart::ProcSub(_, _) | WordPart::Arith(_) => false,
            }
        }
        w.parts.iter().all(|p| pure_part(p, self.opts.nounset))
    }

    /// Try to prepare a pipeline stage as a stateless in-process applet (avoids deep-cloning
    /// `Shell` env/funcs/aliases/traps). Returns `Ok(Some((argv, tz)))` if eligible,
    /// `Ok(None)` to use full subshell execution, or `Err(status)` if word expansion failed
    /// (e.g. `failglob`, preventing duplicate error messages on fallback).
    fn try_prepare_fast_stage(&mut self, cmd: &Command, io: &Io) -> Result<Option<(Vec<String>, Option<String>)>, i32> {
        if !crate::fast::enabled() || self.opts.xtrace {
            return Ok(None);
        }
        let Command::Simple(sc) = cmd else { return Ok(None) };
        if !sc.redirs.is_empty() || !sc.assigns.is_empty() || sc.words.is_empty() {
            return Ok(None);
        }
        if !sc.words.iter().all(|w| self.is_pure_pipeline_word(w)) {
            return Ok(None);
        }
        let argv = match self.expand_words(&sc.words, io) {
            Ok(v) => v,
            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => return Err(s),
            Err(_) => return Err(1),
        };
        let Some(name) = argv.first() else { return Ok(None) };
        if self.funcs.contains_key(name) || self.is_builtin_enabled(name) {
            return Ok(None);
        }
        if !applets::has(name) || !matches!(self.resolve_command(name), Resolved::Applet) {
            return Ok(None);
        }
        if dev_special_enabled() && argv[1..].iter().any(|a| dev_kind(a).is_some()) {
            return Ok(None);
        }
        if !crate::fast::is_stateless_applet(name, &argv[1..]) {
            return Ok(None);
        }
        let tz = crate::fast::applet_ctx(self, name.as_str(), &[]);
        Ok(Some((argv, tz)))
    }

    /// Run a single pure in-memory pipeline stage (`&[u8]` -> `Vec<u8>`) without OS pipes or threads.
    /// Returns `None` if the applet or its arguments require files, external env, or fallback.
    pub fn try_run_in_mem_stage(&self, name: &str, args: &[String], input: &[u8], io: &Io) -> Option<(Vec<u8>, i32)> {
        let ctx = crate::fast::applet_ctx(self, name, &[]);
        match name {
            "tr" => Some(match crate::applets::text::tr_in_mem(args, input, io) {
                Ok(out) => (out, 0),
                Err(st) => (Vec::new(), st),
            }),
            "wc" => crate::applets::text::wc_in_mem(args, input, ctx.as_deref()),
            "cut" => crate::applets::text::cut_in_mem(args, input, ctx.as_deref() == Some("C")),
            "base64" => crate::applets::text::base64_in_mem(args, input, io),
            "head" => crate::applets::text::head_in_mem(args, input),
            "tail" => crate::applets::text::tail_in_mem(args, input),
            "sed" => crate::applets::sed::run_in_mem(args, input, ctx.as_deref() == Some("C"), io, self.cwd.clone()),
            "awk" | "gawk" => crate::applets::awk::run_in_mem(args, input, io, self.cwd.clone()),
            "jq" => crate::applets::jq::run_in_mem(args, input, io, self.cwd.clone()),
            "grep" | "egrep" | "fgrep" => {
                let mut a: Vec<String> = Vec::with_capacity(args.len() + 1);
                match name {
                    "egrep" => a.push("-E".into()),
                    "fgrep" => a.push("-F".into()),
                    _ => {}
                }
                a.extend_from_slice(args);
                crate::applets::grep::run_in_mem(a, input, io, self.cwd.clone())
            }
            _ => None,
        }
    }

    /// Zero-pipe fusion for common 2..=8 stage stateless pipelines when `!lastpipe && !pipefail`.
    #[inline(never)]
    fn try_fuse_pipeline(&mut self, cmds: &[Arc<Command>], io: &Io) -> Option<(i32, Vec<i32>, Option<Flow>)> {
        fn lit_stage(cmd: &Command) -> Option<(&str, usize)> {
            let Command::Simple(sc) = cmd else { return None };
            if !sc.redirs.is_empty() || !sc.assigns.is_empty() { return None; }
            match sc.words.first()?.parts.as_slice() {
                [WordPart::Lit(s)] => Some((s.as_str(), sc.words.len())),
                _ => None,
            }
        }
        fn parse_head_lines(args: &[String]) -> Option<usize> {
            let (mut count, mut i) = (10usize, 0);
            while i < args.len() {
                let a = args[i].as_str();
                if a == "-q" || a == "--quiet" || a == "--silent" { i += 1; continue; }
                let val = if a == "-n" || a == "--lines" { i += 1; args.get(i)?.as_str() }
                    else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-n")) { v }
                    else if a.starts_with('-') && a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) { &a[1..] }
                    else { return None; };
                let v = val.strip_prefix('+').unwrap_or(val);
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return None; }
                count = v.parse::<usize>().ok().filter(|&n| n > 0)?;
                i += 1;
            }
            Some(count)
        }
        let (n0, w0) = lit_stage(&cmds[0])?;
        let (n1, w1) = lit_stage(&cmds[1])?;
        if cmds.len() == 2 && n0 == "cat" && (w0 == 2 || w0 == 3) && matches!(n1, "grep" | "egrep" | "fgrep") {
            let Ok(Some((argv0, _))) = self.try_prepare_fast_stage(&cmds[0], io) else { return None };
            let cf = match &argv0[1..] {
                [f] if !f.starts_with('-') => f.as_str(),
                [a, f] if a == "--" && f != "-" => f.as_str(),
                _ => return None,
            };
            let fh = std::fs::File::open(crate::path::resolve(&self.cwd, cf)).ok()?;
            if !fh.metadata().is_ok_and(|m| m.is_file()) { return None; }
            match self.try_prepare_fast_stage(&cmds[1], io) {
                Ok(Some((argv1, tz1))) => {
                    let mut io_g = io.clone();
                    io_g.fds[0] = Some(Arc::new(fh));
                    let st = crate::fast::try_run_stateless(&argv1, &self.cwd, tz1.as_deref(), &io_g).unwrap_or(1);
                    flush_out();
                    return Some((st, vec![0, st], None));
                }
                Err(st1) => return Some((st1, vec![0, st1], None)),
                Ok(None) => return None,
            }
        }
        if cmds.len() == 2 && n0 == "sort" && n1 == "head" && w1 <= 4 {
            let Ok(Some((argv0, _))) = self.try_prepare_fast_stage(&cmds[0], io) else { return None };
            if argv0[1..].iter().any(|a| a == "--zero-terminated" || (a.starts_with('-') && !a.starts_with("--") && a.contains('z'))) {
                return None;
            }
            let Ok(Some((argv1, _))) = self.try_prepare_fast_stage(&cmds[1], io) else { return None };
            let k = parse_head_lines(&argv1[1..])?;
            let sort_ctx = crate::fast::applet_ctx(self, "sort", &[]);
            let st0 = crate::applets::text::sort_limit_with_ctx(&argv0[1..], Some(k), io, &self.cwd, sort_ctx.as_deref());
            flush_out();
            return Some(if st0 == 141 { (141, vec![141, 141], None) } else { (0, vec![st0, 0], None) });
        }
        if matches!(n0, "echo" | "printf")
            && self.traps.is_empty()
            && !self.has_nref
            && !self.opts.nounset
            && !self.opts.failglob
            && (self.funcs.is_empty() || !self.funcs.contains_key(n0))
        {
            if let Command::Simple(sc0) = &*cmds[0] {
                if sc0.words[1..].iter().all(|w| self.is_pure_pipeline_word(w)) {
                    let mut stages: Vec<(Vec<String>, Option<String>)> = Vec::with_capacity(cmds.len() - 1);
                    let mut all_ok = true;
                    for c in &cmds[1..] {
                        if let Ok(Some(st)) = self.try_prepare_fast_stage(c, io) {
                            stages.push(st);
                        } else {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        if let Ok(args0) = self.expand_words(&sc0.words[1..], io) {
                            let produced = if n0 == "echo" {
                                Some((builtins::echo_bytes(&args0, self.opts.xpg_echo), 0))
                            } else {
                                builtins::printf_capture(self, &args0, io)
                            };
                            if let Some((in_bytes, st0)) = produced {
                                // Try running the entire stage chain purely in RAM.
                                let mut cur = in_bytes;
                                let mut statuses = Vec::with_capacity(cmds.len());
                                statuses.push(st0);
                                let mut chain_ok = true;
                                for (argv_k, _) in &stages {
                                    if let Some((next, st_k)) = self.try_run_in_mem_stage(&argv_k[0], &argv_k[1..], &cur, io) {
                                        cur = next;
                                        statuses.push(st_k);
                                    } else {
                                        chain_ok = false;
                                        break;
                                    }
                                }
                                if chain_ok {
                                    let last_st = *statuses.last().unwrap_or(&0);
                                    let st_out = if cur.is_empty() {
                                        last_st
                                    } else {
                                        use std::io::Write as _;
                                        if let Some(f) = io.fds[1].as_deref() {
                                            let mut w = f;
                                            match w.write_all(&cur) {
                                                Ok(()) => last_st,
                                                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 141,
                                                Err(_) => 1,
                                            }
                                        } else {
                                            1
                                        }
                                    };
                                    if let Some(last) = statuses.last_mut() {
                                        *last = st_out;
                                    }
                                    flush_out();
                                    return Some((st_out, statuses, None));
                                }
                                if cmds.len() == 2 && cur.len() <= 3500 {
                                    let (ref argv1, ref tz1) = stages[0];
                                    if let Ok((r, mut w)) = make_pipe() {
                                        use std::io::Write as _;
                                        let _ = w.write_all(&cur);
                                        drop(w);
                                        let mut io_g = io.clone();
                                        io_g.fds[0] = Some(Arc::new(r));
                                        let st1 = crate::fast::try_run_stateless(argv1, &self.cwd, tz1.as_deref(), &io_g).unwrap_or(1);
                                        flush_out();
                                        return Some((st1, vec![st0, st1], None));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn run_multi_pipeline(&mut self, negate: bool, cmds: &[Arc<Command>], io: &mut Io) -> (i32, Vec<i32>, Option<Flow>) {
        enum StageWait {
            Thread(std::thread::JoinHandle<i32>),
            Done(i32),
        }
        flush_out();
        let n = cmds.len();
        let lastpipe = self.opts.lastpipe && !self.opts.monitor;
        // the stages run at the same time (see builtins::Window: deferred `read` hand-back)
        builtins::hand_off_pipeline(io);
        if (2..=8).contains(&n) && !lastpipe && !self.opts.pipefail && crate::fast::enabled() && !self.opts.xtrace {
            if let Some(res) = self.try_fuse_pipeline(cmds, io) {
                return res;
            }
        }
        let mut handles: Vec<StageWait> = vec![];
        let mut last_here: Option<i32> = None;
        let mut last_flow: Option<Flow> = None;
        let mut next_in: Option<Fd> = io.fds[0].clone();
        for (i, cmd) in cmds.iter().enumerate() {
            if i == n - 1 && lastpipe {
                // shopt -s lastpipe: the last command runs in this shell (`... | read x` keeps x)
                // as a full single-stage command (sets PIPESTATUS=(st), runs ERR trap, honors set -e).
                // Under `set -e` with a negated pipeline (`! ... | cmd`), GNU bash suppresses ERR/errexit in the last stage.
                // Replace only fd 0 in place so `exec >file` inside lastpipe persists directly in `io`.
                let lp_mark = self.temp_saved_mark();
                let prev_in = std::mem::replace(&mut io.fds[0], next_in.take());
                self.rare.get_or_insert_with(Default::default).temp_saved.push((0, prev_in));
                let r = if negate && self.opts.errexit {
                    self.in_cond(|s| s.run_pipeline_body(false, std::slice::from_ref(cmd), io))
                } else {
                    self.run_pipeline_body(false, std::slice::from_ref(cmd), io)
                };
                self.restore_temp_redirs(lp_mark, io);
                last_here = Some(match r {
                    Ok(s) => s,
                    Err(f) => {
                        let s = match f {
                            Flow::Exit(s) | Flow::Return(s) | Flow::CmdAbort(s) | Flow::ArithAbort(s) | Flow::IntArith(s) => s,
                            _ => 0,
                        };
                        last_flow = Some(f);
                        s
                    }
                });
                break;
            }
            let mut io2 = io.clone();
            io2.fds[0] = next_in.take();
            if i < n - 1 {
                match make_pipe() {
                    Ok((r, w)) => {
                        io2.fds[1] = Some(Arc::new(w));
                        let r = Arc::new(r);
                        builtins::register_owned(&r);
                        next_in = Some(r);
                    }
                    Err(e) => {
                        self.errf(io, format_args!("pipe: {}", e));
                        return (1, vec![1], None);
                    }
                }
            }
            // Fast path: pure stateless in-process applet stages skip cloning `Shell` (env/funcs/traps).
            // The final stage also runs directly on the current thread (avoiding an extra OS thread).
            match self.try_prepare_fast_stage(cmd, &io2) {
                Ok(Some((argv, tz))) => {
                    if i == n - 1 {
                        let st = crate::fast::try_run_stateless(&argv, &self.cwd, tz.as_deref(), &io2).unwrap_or(1);
                        flush_out();
                        drop(io2);
                        last_here = Some(st);
                        break;
                    }
                    let cwd = self.cwd.clone();
                    let ctl = crate::jobs::current();
                    let um = self.umask;
                    handles.push(StageWait::Thread(std::thread::spawn(move || {
                        crate::jobs::set_current(ctl);
                        let _um = crate::umask::scope(um);
                        let st = crate::fast::try_run_stateless(&argv, &cwd, tz.as_deref(), &io2).unwrap_or(1);
                        crate::shell::flush_out();
                        drop(io2);
                        st
                    })));
                    continue;
                }
                Err(st) => {
                    flush_out();
                    drop(io2);
                    if i == n - 1 {
                        last_here = Some(st);
                        break;
                    }
                    handles.push(StageWait::Done(st));
                    continue;
                }
                Ok(None) => {}
            }
            let mut sub = self.subshell_clone();
            sub.jobs.inherit(&self.jobs);
            sub.paren_sub = false;
            let cmd = Arc::clone(cmd);
            let ctl = crate::jobs::current();
            handles.push(StageWait::Thread(std::thread::spawn(move || {
                crate::jobs::set_current(ctl);
                let _um = crate::umask::scope(sub.umask);
                // A `( ... )` stage is already inside the pipeline subshell; do not double-increment BASH_SUBSHELL.
                let r = if let Command::Compound(Compound::Subshell(p), redirs) = &*cmd {
                    sub.paren_sub = true;
                    match sub.apply_redirs_in_place(redirs, &mut io2, None) {
                        Ok(()) => sub.run_program(p, &mut io2),
                        Err(e) => sub.redir_errmsg(&io2, e),
                    }
                } else {
                    sub.run_command(&cmd, &mut io2)
                };
                let st = match r {
                    Ok(s) => s,
                    Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                    Err(_) => 0,
                };
                // the stage is a subshell: an EXIT trap set inside it runs when it ends
                sub.status = st;
                let st = sub.run_exit_trap(&mut io2).unwrap_or(st);
                crate::shell::flush_out();
                sub.finish_procsub_jobs(&mut io2);
                // and so do the `>(cmd)` it still has (an `exec >(…)` in it)
                crate::shell::run_outsubs_since(0, true);
                crate::builtins::settle_read_window();
                crate::shell::flush_out();
                drop(io2);
                st
            })));
        }
        drop(next_in);
        let mut statuses = vec![];
        for h in handles {
            statuses.push(match h {
                StageWait::Thread(jh) => jh.join().unwrap_or(1),
                StageWait::Done(s) => s,
            });
        }
        if let Some(s) = last_here {
            statuses.push(s);
        }
        let st = if self.opts.pipefail {
            statuses.iter().rev().find(|&&s| s != 0).copied().unwrap_or(0)
        } else {
            *statuses.last().unwrap_or(&0)
        };
        (st, statuses, last_flow)
    }

    fn run_command(&mut self, cmd: &Command, io: &mut Io) -> R<i32> {
        self.run_stage(cmd, io).map(|(st, _)| st)
    }

    /// A group forwards the status of its last list, whose ERR / -e rules have
    /// already run. A failure opening the group's redirects is a new error.
    fn run_stage(&mut self, cmd: &Command, io: &mut Io) -> R<(i32, bool)> {
        if let Some(sig) = crate::jobs::cancelled() {
            return Err(Flow::Exit(128 + sig));
        }
        if crate::proc::has_pending_signal() {
            self.check_pending_signals(io)?;
        }
        if PIPE_BROKEN.with(|b| b.get()) {
            return Err(Flow::Exit(141));
        }
        // `>(cmd)` expanded while this command runs: cmd reads the file once the command is done
        let mark = outsub_mark();
        let pipe_outsub_mark = self.rare.as_deref().map_or(0, |r| r.pipe_outsubs.len());
        let mut handled = false;
        let r = match cmd {
            Command::Simple(sc) => {
                let prev_bep = std::mem::replace(&mut self.bare_exec_persisted, false);
                let res = self.run_simple(sc, io);
                let persisted = std::mem::replace(&mut self.bare_exec_persisted, prev_bep);
                if persisted {
                    persist_outsubs_since(mark);
                    if let Some(rare) = self.rare.as_deref_mut() {
                        if rare.pipe_outsubs.len() > pipe_outsub_mark {
                            rare.pipe_outsubs.truncate(pipe_outsub_mark);
                        }
                    }
                } else {
                    run_outsubs_since(mark, false);
                    self.reap_pipe_outsubs_since(pipe_outsub_mark);
                }
                res
            }
            Command::FuncDef(name, body, src) => {
                if self.funcs.get(name).is_some_and(|e| e.readonly) {
                    self.errf(io, format_args!("{}: readonly function", name));
                    return Ok((1, false));
                }
                let def_source = Arc::from(self.current_source());
                let exported = self.funcs.get(name).is_some_and(|e| e.exported);
                self.funcs.insert(
                    name.clone(),
                    Arc::new(FuncEntry {
                        name: Arc::from(name.as_str()),
                        body: body.clone(),
                        src: src.clone(),
                        def_source,
                        exported,
                        readonly: false,
                    }),
                );
                Ok(0)
            }
            Command::Compound(Compound::Subshell(p), redirs) => {
                let mut sub = self.subshell_clone();
                sub.paren_sub = true;
                let mut sub_io = io.clone();
                let res = match sub.apply_redirs_in_place(redirs, &mut sub_io, None) {
                    Ok(()) => {
                        let _um = crate::umask::scope(sub.umask);
                        let r = sub.run_program(p, &mut sub_io);
                        let st = match r {
                            Ok(s) => s,
                            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                            Err(_) => 0,
                        };
                        sub.status = st;
                        let st = sub.run_exit_trap(&mut sub_io).unwrap_or(st);
                        flush_out();
                        sub.finish_procsub_jobs(&mut sub_io);
                        Ok(st)
                    }
                    Err(e) => self.redir_errmsg(io, e),
                };
                // a subshell's own `exec >(…)` ends with it
                run_outsubs_since(mark, true);
                self.reap_pipe_outsubs_since(pipe_outsub_mark);
                res
            }
            Command::Compound(c, redirs) => {
                let redir_mark = match self.apply_temp_redirs(redirs, io) {
                    Ok(m) => m,
                    Err(e) => return self.redir_errmsg(io, e).map(|s| (s, false)),
                };
                handled = matches!(c, Compound::Brace(_) | Compound::If(..) | Compound::While(..)
                    | Compound::For(..) | Compound::ArithFor(..) | Compound::Case(..));
                let mut r = self.run_compound(c, io);
                if !redirs.is_empty()
                    && self.in_file_top
                    && self.subshell == 0
                    && matches!(c, Compound::Brace(_))
                    && self.opts.errexit
                    && self.traps.contains_key("EXIT")
                {
                    if let Err(Flow::Exit(s)) = r {
                        self.status = s;
                        if let Some(code) = self.run_exit_trap(io) {
                            r = Err(Flow::Exit(code));
                        }
                    }
                }
                self.restore_temp_redirs(redir_mark, io);
                run_outsubs_since(mark, false);
                self.reap_pipe_outsubs_since(pipe_outsub_mark);
                r
            }
        };
        r.map(|st| (st, handled))
    }

    #[cold]
    #[inline(never)]
    fn reap_pipe_outsubs_since(&mut self, mark: usize) {
        let pids: Vec<u32> = match self.rare.as_deref_mut() {
            Some(r) if r.pipe_outsubs.len() > mark => r.pipe_outsubs.drain(mark..).collect(),
            _ => return,
        };
        // Flush OUT_BUF first so any buffered output reaches the pipe and OUT_BUF releases its
        // clone of the pipe write end before joining the consumer thread.
        flush_out();
        for pid in pids {
            if let Some(idx) = self.jobs.list.iter().position(|e| e.pid == pid) {
                self.jobs.reap(idx);
            }
        }
    }

    /// Close shell-owned descriptors and wait for any pending process-substitution jobs
    /// before shell/subshell exit so `exec > >(cmd)` drains completely.
    pub fn finish_procsub_jobs(&mut self, io: &mut Io) {
        flush_out();
        *io = Io::default();
        if let Some(r) = self.rare.as_deref_mut() {
            r.temp_saved.clear();
            r.pipe_outsubs.clear();
        }
        loop {
            let Some(idx) = self.jobs.list.iter().position(|e| e.procsub) else {
                break;
            };
            self.jobs.reap(idx);
        }
    }

    fn run_compound(&mut self, c: &Compound, io: &mut Io) -> R<i32> {
        match c {
            Compound::Brace(p) => self.run_program(p, io),
            Compound::Subshell(p) => {
                let mut sub = self.subshell_clone();
                sub.paren_sub = true;
                let mut sub_io = io.clone();
                let _um = crate::umask::scope(sub.umask);
                let r = sub.run_program(p, &mut sub_io);
                let st = match r {
                    Ok(s) => s,
                    Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                    Err(_) => 0,
                };
                sub.status = st;
                let st = sub.run_exit_trap(&mut sub_io).unwrap_or(st);
                flush_out();
                sub.finish_procsub_jobs(&mut sub_io);
                Ok(st)
            }
            Compound::If(arms, els) => {
                for (cond, body) in arms {
                    let st = self.in_cond(|s| s.run_program(cond, io))?;
                    if st == 0 {
                        return self.run_program(body, io);
                    }
                }
                match els {
                    Some(b) => self.run_program(b, io),
                    None => Ok(0),
                }
            }
            Compound::While(cond, body, until) => {
                if !*until
                    && self.traps.is_empty()
                    && !self.opts.xtrace
                    && !self.opts.errexit
                    && !self.has_nref
                {
                    if let Some(res) = self.try_eval_while_read(cond, body, io) {
                        return res;
                    }
                }
                let mut st = 0;
                self.loop_depth += 1;
                let r = (|| -> R<i32> {
                    loop {
                        let c = self.in_cond(|s| s.run_program(cond, io))?;
                        if (c == 0) == *until {
                            break;
                        }
                        match self.run_program(body, io) {
                            Ok(s) => st = s,
                            Err(Flow::Break(n)) => {
                                if n > 1 {
                                    return Err(Flow::Break(n - 1));
                                }
                                st = 0;
                                break;
                            }
                            Err(Flow::BreakErr(n)) => {
                                if n > 1 {
                                    return Err(Flow::BreakErr(n - 1));
                                }
                                st = 1;
                                break;
                            }
                            Err(Flow::Continue(n)) => {
                                if n > 1 {
                                    return Err(Flow::Continue(n - 1));
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(st)
                })();
                self.loop_depth -= 1;
                let st = r?;
                Ok(st)
            }
            Compound::For(var, items, body) => self.run_for(var, items, body, io),
            Compound::ArithFor(init, cond, step, body, line) => self.run_arith_for(init, cond, step, body, *line, io),
            Compound::Case(word, arms) => self.run_case(word, arms, io),
            Compound::Cond(e, line) => {
                self.line = *line;
                if !self.traps.is_empty() {
                    match self.maybe_debug_cmd(|| "[[ ... ]]".to_string(), io)? {
                        Some(Ok(true)) => return Ok(0),
                        Some(Err(e)) => return Err(e),
                        _ => {}
                    }
                }
                if self.opts.xtrace {
                    self.trace(io, "[[ ... ]]");
                }
                let r = self.eval_cond(e, io)?;
                Ok(match r {
                    Some(true) => 0,
                    Some(false) => 1,
                    None => 2,
                })
            }
            Compound::Arith(w, line) => Ok({
                self.line = *line;
                if !self.traps.is_empty() {
                    match self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)? {
                        Some(Ok(true)) => return Ok(0),
                        Some(Err(e)) => return Err(e),
                        _ => {}
                    }
                }
                match self.arith_cmd(w, io)? {
                    Some(v) if v != 0 => 0,
                    _ => 1,
                }
            }),
        }
    }

    /// Outlined fast loop for `while [IFS=...] read -r vars...; do ((...)); done`
    /// draining complete `\n`-terminated lines directly from `READ_WIN` chunks with
    /// zero per-line AST dispatch, zero TLS/atomic overhead, and register-file arithmetic.
    #[inline(never)]
    fn try_eval_while_read(&mut self, cond: &Program, body: &Program, io: &mut Io) -> Option<R<i32>> {
        if cond.items.len() != 1 || cond.items[0].background || !cond.items[0].cmd.rest.is_empty() {
            return None;
        }
        let cpl = &cond.items[0].cmd.first;
        if cpl.negate || cpl.time.is_some() || cpl.cmds.len() != 1 {
            return None;
        }
        let Command::Simple(sc) = &*cpl.cmds[0] else {
            return None;
        };
        if !sc.decl_assigns.is_empty()
            || !sc.redirs.is_empty()
            || sc.words.len() < 2
            || sc.words.len() > 16
            || sc.assigns.len() > 1
            || (!self.funcs.is_empty() && self.funcs.contains_key("read"))
        {
            return None;
        }
        match sc.words[0].parts.as_slice() {
            [WordPart::Lit(t)] if t == "read" => {}
            _ => return None,
        }
        if body.items.len() != 1 || body.items[0].background || !body.items[0].cmd.rest.is_empty() {
            return None;
        }
        let bpl = &body.items[0].cmd.first;
        if bpl.negate || bpl.time.is_some() || bpl.cmds.len() != 1 {
            return None;
        }
        let Command::Compound(Compound::Arith(bw, bline), bredirs) = &*bpl.cmds[0] else {
            return None;
        };
        if !bredirs.is_empty() {
            return None;
        }
        let [WordPart::Lit(b_src)] = bw.parts.as_slice() else {
            return None;
        };
        if b_src.contains("__fl_once") {
            return None;
        }
        let ifs_override: Option<&str> = if sc.assigns.is_empty() {
            None
        } else {
            let a = &sc.assigns[0];
            if a.name != "IFS"
                || a.index.is_some()
                || a.append
                || self.lookup("IFS").is_some_and(|v| v.readonly)
            {
                return None;
            }
            match &a.value {
                AssignValue::Scalar(w) => match w.parts.as_slice() {
                    [] => Some(""),
                    [WordPart::Lit(s)] | [WordPart::SQ(s)] => Some(s.as_str()),
                    _ => return None,
                },
                _ => return None,
            }
        };
        let mut raw = false;
        let mut opts_done = false;
        let mut rvars = [""; 8];
        let mut nvars = 0usize;
        for w in &sc.words[1..] {
            let s = match w.parts.as_slice() {
                [] => "",
                [WordPart::Lit(s)] | [WordPart::SQ(s)] => s.as_str(),
                _ => return None,
            };
            if !opts_done && nvars == 0 && s.starts_with('-') && s.len() > 1 {
                if s == "--" {
                    opts_done = true;
                    continue;
                }
                if s == "-r" {
                    raw = true;
                    continue;
                }
                return None;
            }
            if nvars >= rvars.len() || !is_plain_reg_ident(s) || rvars[..nvars].contains(&s) {
                return None;
            }
            rvars[nvars] = s;
            nvars += 1;
        }
        if !raw {
            return None;
        }
        let is_reply = nvars == 0;
        if is_reply {
            rvars[0] = "REPLY";
            nvars = 1;
        }
        for &vn in &rvars[..nvars] {
            if let Some(v) = self.lookup_raw(vn) {
                if v.readonly || v.integer || v.nref || v.case != 0 || !matches!(v.val, Value::Str(_) | Value::Int(_)) {
                    return None;
                }
            }
        }
        #[derive(Clone, Copy)]
        enum SplitMode {
            Reply,
            Empty,
            SingleNonWs(u8),
            WsOnly(bool, bool, bool),
        }
        let eff_ifs = ifs_override.unwrap_or_else(|| self.ifs_str());
        let mode = if is_reply {
            SplitMode::Reply
        } else if eff_ifs.is_empty() {
            SplitMode::Empty
        } else if eff_ifs.len() == 1 {
            let b = eff_ifs.as_bytes()[0];
            if matches!(b, b' ' | b'\t' | b'\n') {
                SplitMode::WsOnly(b == b' ', b == b'\t', b == b'\n')
            } else if b < 0x80 {
                SplitMode::SingleNonWs(b)
            } else {
                return None;
            }
        } else if eff_ifs.bytes().all(|b| b == b' ' || b == b'\t' || b == b'\n') {
            SplitMode::WsOnly(eff_ifs.contains(' '), eff_ifs.contains('\t'), eff_ifs.contains('\n'))
        } else {
            return None;
        };
        let b_comp = match crate::arith::compile(b_src) {
            Ok(Some(c)) => c,
            _ => return None,
        };
        let once_c = match crate::arith::compile("__fl_once") {
            Ok(Some(c)) => c,
            _ => return None,
        };
        let once_s = match crate::arith::compile("__fl_once=0") {
            Ok(Some(c)) => c,
            _ => return None,
        };
        let rl = crate::arith::try_compile_reg_loop(&once_c, Some(&once_s), Some(&b_comp))?;
        let mut rvar_to_reg: [Option<usize>; 8] = [None; 8];
        let mut reg_is_rvar = [false; 8];
        for (k, &vn) in rvars[..nvars].iter().enumerate() {
            if let Some(ri) = rl.vars.iter().position(|v| v == vn) {
                rvar_to_reg[k] = Some(ri);
                reg_is_rvar[ri] = true;
            }
        }
        let mut last_fields: Vec<String> = vec![String::new(); nvars];
        let mut regs = [0i64; 8];
        let mut st = 0i32;
        let bline = *bline;
        self.loop_depth += 1;
        let res: R<i32> = (|| {
            loop {
                let mut reload_ok = !self.opts.allexport
                    && !self.has_nref
                    && self.traps.is_empty()
                    && !self.opts.xtrace
                    && !self.opts.errexit;
                if reload_ok {
                    for (ri, vname) in rl.vars.iter().enumerate().skip(1) {
                        if reg_is_rvar[ri] {
                            continue;
                        }
                        let is_w = (rl.iter_written & (1u8 << ri)) != 0;
                        match self.lookup_raw(vname) {
                            Some(v) if !v.unset => {
                                if (is_w && v.readonly) || v.nref || v.case != 0 {
                                    reload_ok = false;
                                    break;
                                }
                                match &v.val {
                                    Value::Int(n) => regs[ri] = *n,
                                    Value::Str(s) => match crate::arith::plain_int(s) {
                                        Some(n) => regs[ri] = n,
                                        None => {
                                            reload_ok = false;
                                            break;
                                        }
                                    },
                                    _ => {
                                        reload_ok = false;
                                        break;
                                    }
                                }
                            }
                            Some(v) => {
                                if self.opts.nounset || (is_w && v.readonly) || v.nref || v.case != 0 {
                                    reload_ok = false;
                                    break;
                                }
                                regs[ri] = 0;
                            }
                            None => {
                                if self.opts.nounset {
                                    reload_ok = false;
                                    break;
                                }
                                regs[ri] = 0;
                            }
                        }
                    }
                }
                if reload_ok {
                    let mut drained_any = false;
                    let mut cancelled_sig: Option<i32> = None;
                    let mut iter_count = 0usize;
                    let _ = builtins::drain_read_win_chunk(io, 0, |line| {
                        let mut fields_slice = [""; 8];
                        if (iter_count & 4095) == 0 {
                            if let Some(sig) = crate::jobs::cancelled() {
                                cancelled_sig = Some(sig);
                                return false;
                            }
                        }
                        let line_s = if line.is_ascii() {
                            std::str::from_utf8(line).unwrap()
                        } else if memchr::memchr(0xF4, line).is_none() {
                            match std::str::from_utf8(line) {
                                Ok(s) => s,
                                Err(_) => return false,
                            }
                        } else {
                            return false;
                        };
                        let bytes = line_s.as_bytes();
                        match mode {
                            SplitMode::Reply => {
                                fields_slice[0] = line_s;
                            }
                            SplitMode::Empty => {
                                fields_slice[0] = line_s;
                                for slot in &mut fields_slice[1..nvars] {
                                    *slot = "";
                                }
                            }
                            SplitMode::SingleNonWs(sep) => {
                                let mut pos = 0usize;
                                for idx in 0..nvars {
                                    fields_slice[idx] = if pos >= bytes.len() {
                                        ""
                                    } else if idx + 1 == nvars {
                                        match memchr::memchr(sep, &bytes[pos..]) {
                                            None => &line_s[pos..],
                                            Some(rel) => {
                                                let j = pos + rel;
                                                if j + 1 == bytes.len() {
                                                    &line_s[pos..j]
                                                } else {
                                                    &line_s[pos..]
                                                }
                                            }
                                        }
                                    } else {
                                        match memchr::memchr(sep, &bytes[pos..]) {
                                            Some(rel) => {
                                                let f = &line_s[pos..pos + rel];
                                                pos += rel + 1;
                                                f
                                            }
                                            None => {
                                                let f = &line_s[pos..];
                                                pos = bytes.len();
                                                f
                                            }
                                        }
                                    };
                                }
                            }
                            SplitMode::WsOnly(sp, tb, nl) => {
                                let is_ws = |b: u8| (b == b' ' && sp) || (b == b'\t' && tb) || (b == b'\n' && nl);
                                let mut pos = 0usize;
                                while pos < bytes.len() && is_ws(bytes[pos]) {
                                    pos += 1;
                                }
                                for idx in 0..nvars {
                                    fields_slice[idx] = if pos >= bytes.len() {
                                        ""
                                    } else if idx + 1 == nvars {
                                        let mut end = bytes.len();
                                        while end > pos && is_ws(bytes[end - 1]) {
                                            end -= 1;
                                        }
                                        &line_s[pos..end]
                                    } else {
                                        let fst = pos;
                                        while pos < bytes.len() && !is_ws(bytes[pos]) {
                                            pos += 1;
                                        }
                                        let f = &line_s[fst..pos];
                                        while pos < bytes.len() && is_ws(bytes[pos]) {
                                            pos += 1;
                                        }
                                        f
                                    };
                                }
                            }
                        }
                        let saved_regs = regs;
                        for k in 0..nvars {
                            if let Some(vr) = rvar_to_reg[k] {
                                match crate::arith::plain_int(fields_slice[k]) {
                                    Some(nv) => regs[vr] = nv,
                                    None => {
                                        regs = saved_regs;
                                        return false;
                                    }
                                }
                            }
                        }
                        regs[0] = 1;
                        match crate::arith::run_reg_loop(&rl, &mut regs) {
                            Ok((iter_st, _)) => {
                                st = iter_st;
                                drained_any = true;
                                iter_count += 1;
                                for k in 0..nvars {
                                    last_fields[k].clear();
                                    last_fields[k].push_str(fields_slice[k]);
                                }
                                true
                            }
                            Err(_) => {
                                regs = saved_regs;
                                false
                            }
                        }
                    });
                    if drained_any {
                        for k in 0..nvars {
                            let _ = self.set_var_str(rvars[k], &last_fields[k]);
                        }
                        for (ri, vname) in rl.vars.iter().enumerate().skip(1) {
                            if (rl.iter_written & (1u8 << ri)) != 0 {
                                let _ = self.set_var_int(vname, regs[ri]);
                            }
                        }
                        self.line = bline;
                        self.status = st;
                        self.set_pipestatus(&[st]);
                    }
                    if let Some(sig) = cancelled_sig {
                        return Err(Flow::Exit(128 + sig));
                    }
                }
                let c = self.in_cond(|s| s.run_program(cond, io))?;
                if c != 0 {
                    break;
                }
                self.line = bline;
                let r = crate::arith::eval_compiled_cmd(&b_comp, b_src, self);
                let bv = self.arith_eval_result(r, io)?;
                st = match bv {
                    Some(v) if v != 0 => 0,
                    _ => 1,
                };
                self.status = st;
                self.set_pipestatus(&[st]);
            }
            Ok(st)
        })();
        self.loop_depth -= 1;
        Some(res)
    }

    /// Outlined register-VM fast path for `for x in "${a[@]}"; do ((...)); done` (zero-clone)
    /// and `for x in <list>; do ((...)); done`.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn try_run_for_arith_reg(
        &mut self,
        var: &str,
        arr_name: Option<&str>,
        list_opt: Option<&[String]>,
        b_src: &str,
        b_comp: &crate::arith::Compiled,
        b_line: usize,
        io: &Io,
    ) -> Option<R<i32>> {
        if self.opts.allexport
            || self.has_nref
            || !self.traps.is_empty()
            || b_src.contains("__fl_once")
            || var == "__fl_once"
            || !is_plain_reg_ident(var)
        {
            return None;
        }
        if let Some(v) = self.lookup_raw(var) {
            if v.readonly || v.nref || v.integer || v.case != 0 || !matches!(v.val, Value::Str(_) | Value::Int(_)) {
                return None;
            }
        }
        let once_c = match crate::arith::compile("__fl_once") {
            Ok(Some(c)) => c,
            _ => return None,
        };
        let once_s = match crate::arith::compile("__fl_once=0") {
            Ok(Some(c)) => c,
            _ => return None,
        };
        let rl = crate::arith::try_compile_reg_loop(&once_c, Some(&once_s), Some(b_comp))?;
        let var_reg = rl.vars.iter().position(|v| v == var);
        let mut regs = [0i64; 8];
        for (ri, vname) in rl.vars.iter().enumerate().skip(1) {
            if var_reg == Some(ri) {
                continue;
            }
            let is_w = (rl.iter_written & (1u8 << ri)) != 0;
            match self.lookup_raw(vname) {
                Some(v) if !v.unset => {
                    if (is_w && v.readonly) || v.nref || v.case != 0 {
                        return None;
                    }
                    match &v.val {
                        Value::Int(n) => regs[ri] = *n,
                        Value::Str(s) => match crate::arith::plain_int(s) {
                            Some(n) => regs[ri] = n,
                            None => return None,
                        },
                        _ => return None,
                    }
                }
                Some(v) => {
                    if self.opts.nounset || (is_w && v.readonly) || v.nref || v.case != 0 {
                        return None;
                    }
                    regs[ri] = 0;
                }
                None => {
                    if self.opts.nounset {
                        return None;
                    }
                    regs[ri] = 0;
                }
            }
        }
        let mut st = 0i32;
        let mut ran_any = false;
        let mut done = 0usize;
        let mut bailed = false;
        let mut cancelled_sig: Option<i32> = None;
        let mut last_elem: Option<String> = None;
        let mut remaining: Option<Vec<String>> = None;
        if let Some(aname) = arr_name {
            let Some(Var { val: Value::Arr(m), unset: false, .. }) = self.lookup_raw(aname) else {
                return None;
            };
            if self.opts.nounset && m.is_empty() {
                return None;
            }
            let mut last_ref: Option<&str> = None;
            for elem in m.values() {
                if (done & 4095) == 0 {
                    if let Some(sig) = crate::jobs::cancelled() {
                        cancelled_sig = Some(sig);
                        break;
                    }
                }
                let saved_regs = regs;
                if let Some(vr) = var_reg {
                    match crate::arith::plain_int(elem) {
                        Some(nv) => regs[vr] = nv,
                        None => {
                            bailed = true;
                            break;
                        }
                    }
                }
                regs[0] = 1;
                match crate::arith::run_reg_loop(&rl, &mut regs) {
                    Ok((iter_st, _)) => {
                        st = iter_st;
                        ran_any = true;
                        last_ref = Some(elem.as_str());
                        done += 1;
                    }
                    Err(_) => {
                        regs = saved_regs;
                        bailed = true;
                        break;
                    }
                }
            }
            if bailed {
                remaining = Some(m.values().skip(done).cloned().collect());
            }
            if let Some(lr) = last_ref {
                last_elem = Some(lr.to_owned());
            }
        } else if let Some(items) = list_opt {
            let mut last_ref: Option<&str> = None;
            for elem in items {
                if (done & 4095) == 0 {
                    if let Some(sig) = crate::jobs::cancelled() {
                        cancelled_sig = Some(sig);
                        break;
                    }
                }
                let saved_regs = regs;
                if let Some(vr) = var_reg {
                    match crate::arith::plain_int(elem) {
                        Some(nv) => regs[vr] = nv,
                        None => {
                            bailed = true;
                            break;
                        }
                    }
                }
                regs[0] = 1;
                match crate::arith::run_reg_loop(&rl, &mut regs) {
                    Ok((iter_st, _)) => {
                        st = iter_st;
                        ran_any = true;
                        last_ref = Some(elem.as_str());
                        done += 1;
                    }
                    Err(_) => {
                        regs = saved_regs;
                        bailed = true;
                        break;
                    }
                }
            }
            if bailed {
                remaining = Some(items[done..].to_vec());
            }
            if let Some(lr) = last_ref {
                last_elem = Some(lr.to_owned());
            }
        } else {
            return None;
        }
        if ran_any {
            let var_written = var_reg.map_or(false, |vr| (rl.iter_written & (1u8 << vr)) != 0);
            if !var_written {
                if let Some(le) = last_elem {
                    let _ = self.set_var(var, le);
                }
            }
            for (ri, vname) in rl.vars.iter().enumerate().skip(1) {
                if (rl.iter_written & (1u8 << ri)) != 0 {
                    let _ = self.set_var_int(vname, regs[ri]);
                }
            }
            self.line = b_line;
            self.status = st;
            self.set_pipestatus(&[st]);
        }
        if let Some(sig) = cancelled_sig {
            return Some(Err(Flow::Exit(128 + sig)));
        }
        if !bailed {
            return Some(Ok(st));
        }
        let rem = remaining.unwrap_or_default();
        self.loop_depth += 1;
        let r = (|| -> R<i32> {
            for it in rem {
                if let Err(e) = self.set_var(var, it) {
                    self.errmsg(io, &e);
                    return Ok(1);
                }
                self.line = b_line;
                let res = crate::arith::eval_compiled_cmd(b_comp, b_src, self);
                let bv = self.arith_eval_result(res, io)?;
                st = match bv {
                    Some(v) if v != 0 => 0,
                    _ => 1,
                };
                self.status = st;
                self.set_pipestatus(&[st]);
            }
            Ok(st)
        })();
        self.loop_depth -= 1;
        Some(r)
    }

    #[inline(never)]
    fn run_for(&mut self, var: &str, items: &Option<Vec<Word>>, body: &Program, io: &mut Io) -> R<i32> {
        // Bash validates the `for` variable name at execution time (not parse time),
        // before expanding the word list.
        let valid_ident = {
            let mut bs = var.bytes();
            bs.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bs.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        if !valid_ident {
            self.errf(io, format_args!("`{}': not a valid identifier", var));
            return Ok(1);
        }
        // Detect single `"${arr[@]}"` word for direct array snapshot / zero-clone arith loop.
        let arr_at_name: Option<&str> = if !self.has_nref {
            if let Some(ws) = items {
                if let [w] = ws.as_slice() {
                    if let [WordPart::DQ(inner)] = w.parts.as_slice() {
                        if let [WordPart::Param(pe)] = inner.as_slice() {
                            if matches!(pe.sub, Subscript::At)
                                && matches!(pe.op, ParamOp::Plain)
                                && !may_be_special_read(&pe.name)
                                && pe.name != "@"
                                && pe.name != "*"
                            {
                                Some(pe.name.as_str())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        // Pre-compile a single-`((...))` loop body once outside the loop (mirrors ArithFor).
        let body_arith_static: Option<(&str, Option<crate::arith::Compiled>, usize)> = if !self.opts.errexit
            && !self.opts.xtrace
            && !self.traps.contains_key("ERR")
            && !self.traps.contains_key("DEBUG")
            && body.items.len() == 1
            && !body.items[0].background
            && body.items[0].cmd.rest.is_empty()
            && !body.items[0].cmd.first.negate
            && body.items[0].cmd.first.time.is_none()
            && body.items[0].cmd.first.cmds.len() == 1
        {
            if let Command::Compound(Compound::Arith(bw, bline), redirs) = &*body.items[0].cmd.first.cmds[0] {
                if redirs.is_empty() {
                    match bw.parts.as_slice() {
                        [WordPart::Lit(t)] => crate::arith::compile(t).ok().map(|c| (t.as_str(), c, *bline)),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        // Zero-clone fast path for `for x in "${a[@]}"; do ((...)); done`.
        if let Some(aname) = arr_at_name {
            if aname != var {
                if let Some((b_src, Some(ref b_comp), b_line)) = body_arith_static {
                    if let Some(res) = self.try_run_for_arith_reg(var, Some(aname), None, b_src, b_comp, b_line, io) {
                        return res;
                    }
                }
            }
        }
        let list: Vec<String> = match items {
            Some(ws) => {
                let snap = arr_at_name.and_then(|aname| {
                    let v = self.lookup_raw(aname)?;
                    if v.unset {
                        return None;
                    }
                    match &v.val {
                        Value::Arr(m) if !self.opts.nounset || !m.is_empty() => Some(m.values().cloned().collect()),
                        Value::Assoc(m) if !self.opts.nounset || !m.is_empty() => Some(m.values().cloned().collect()),
                        _ => None,
                    }
                });
                match snap {
                    Some(v) => v,
                    None => self.expand_words(ws, io)?,
                }
            }
            None => self.pos.clone(),
        };
        if let Some((b_src, Some(ref b_comp), b_line)) = body_arith_static {
            if let Some(res) = self.try_run_for_arith_reg(var, None, Some(&list), b_src, b_comp, b_line, io) {
                return res;
            }
        }
        let mut st = 0;
        self.loop_depth += 1;
        let r = (|| -> R<i32> {
            if let Some((b_src, ref b_comp, b_line)) = body_arith_static {
                for it in list {
                    if let Err(e) = self.set_var(var, it) {
                        self.errmsg(io, &e);
                        return Ok(1);
                    }
                    self.line = b_line;
                    let bv = match b_comp {
                        None => Some(0),
                        Some(e) => {
                            let r = crate::arith::eval_compiled_cmd(e, b_src, self);
                            self.arith_eval_result(r, io)?
                        }
                    };
                    st = match bv {
                        Some(v) if v != 0 => 0,
                        _ => 1,
                    };
                    self.status = st;
                    self.set_pipestatus(&[st]);
                }
                return Ok(st);
            }
            for it in list {
                if let Err(e) = self.set_var(var, it) {
                    self.errmsg(io, &e);
                    return Ok(1);
                }
                if !self.traps.is_empty() {
                    match self.maybe_debug_cmd(|| format!("for {} in ...", var), io)? {
                        Some(Ok(true)) => continue,
                        Some(Err(Flow::Break(n))) => {
                            if n > 1 { return Err(Flow::Break(n - 1)); }
                            st = 0;
                            break;
                        }
                        Some(Err(Flow::Continue(n))) => {
                            if n > 1 { return Err(Flow::Continue(n - 1)); }
                            continue;
                        }
                        Some(Err(e)) => return Err(e),
                        _ => {}
                    }
                }
                match self.run_program(body, io) {
                    Ok(s) => st = s,
                    Err(Flow::Break(n)) => {
                        if n > 1 {
                            return Err(Flow::Break(n - 1));
                        }
                        st = 0;
                        break;
                    }
                    Err(Flow::BreakErr(n)) => {
                        if n > 1 {
                            return Err(Flow::BreakErr(n - 1));
                        }
                        st = 1;
                        break;
                    }
                    Err(Flow::Continue(n)) => {
                        if n > 1 {
                            return Err(Flow::Continue(n - 1));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(st)
        })();
        self.loop_depth -= 1;
        r
    }

    /// Outlined fast path for `for ((i=0; i<N; i++)); do a+=($i); done` and `a+=("pre$i")`.
    #[inline(never)]
    fn try_arith_for_array_push(&mut self, cond: &Word, step: &Word, body: &Program) -> Option<R<i32>> {
        if self.opts.errexit
            || self.opts.xtrace
            || self.opts.allexport
            || self.has_nref
            || !self.traps.is_empty()
        {
            return None;
        }
        let [WordPart::Lit(cs)] = cond.parts.as_slice() else { return None };
        let [WordPart::Lit(ss)] = step.parts.as_slice() else { return None };
        if body.items.len() != 1 || body.items[0].background || !body.items[0].cmd.rest.is_empty() {
            return None;
        }
        let pl = &body.items[0].cmd.first;
        if pl.negate || pl.time.is_some() || pl.cmds.len() != 1 {
            return None;
        }
        let Command::Simple(sc) = &*pl.cmds[0] else { return None };
        if !sc.words.is_empty() || !sc.redirs.is_empty() || !sc.decl_assigns.is_empty() || sc.assigns.len() != 1 {
            return None;
        }
        let a = &sc.assigns[0];
        if !a.append || a.index.is_some() || a.name == "PIPESTATUS" {
            return None;
        }
        let AssignValue::Array(ws) = &a.value else { return None };
        if ws.len() != 1 {
            return None;
        }
        // Parse `step` as `var++` or `++var`.
        let st_trim = ss.trim();
        let var = if let Some(v) = st_trim.strip_suffix("++") {
            v.trim()
        } else if let Some(v) = st_trim.strip_prefix("++") {
            v.trim()
        } else {
            return None;
        };
        if !is_plain_reg_ident(var) || var == a.name {
            return None;
        }
        // Parse `cond` as `var < rhs` or `var <= rhs`.
        let c_trim = cs.trim();
        let rest = c_trim.strip_prefix(var)?.trim_start();
        let (inclusive, rhs_s) = if let Some(r) = rest.strip_prefix("<=") {
            (true, r.trim())
        } else if let Some(r) = rest.strip_prefix('<') {
            if r.starts_with('<') {
                return None;
            }
            (false, r.trim())
        } else {
            return None;
        };
        let rhs_val = if let Some(n) = crate::arith::plain_int(rhs_s) {
            n
        } else if is_plain_reg_ident(rhs_s) && rhs_s != var && rhs_s != a.name {
            match self.lookup_raw(rhs_s) {
                Some(Var { val: Value::Int(n), unset: false, nref: false, .. }) => *n,
                Some(Var { val: Value::Str(s), unset: false, nref: false, .. }) => crate::arith::plain_int(s)?,
                _ => return None,
            }
        } else {
            return None;
        };
        if inclusive && rhs_val == i64::MAX {
            return None;
        }
        let end_excl = if inclusive { rhs_val + 1 } else { rhs_val };
        // Match element word: unquoted `$var`, quoted `"$var"`, or quoted `"pre$var"`.
        let (prefix, unquoted) = match ws[0].parts.as_slice() {
            [WordPart::Param(vp)]
                if vp.name == var && matches!(vp.sub, Subscript::None) && matches!(vp.op, ParamOp::Plain) =>
            {
                ("", true)
            }
            [WordPart::DQ(inner)] => match inner.as_slice() {
                [WordPart::Param(vp)]
                    if vp.name == var && matches!(vp.sub, Subscript::None) && matches!(vp.op, ParamOp::Plain) =>
                {
                    ("", false)
                }
                [WordPart::Lit(pre) | WordPart::SQ(pre), WordPart::Param(vp)]
                    if vp.name == var && matches!(vp.sub, Subscript::None) && matches!(vp.op, ParamOp::Plain) =>
                {
                    (pre.as_str(), false)
                }
                _ => return None,
            },
            _ => return None,
        };
        if unquoted && self.ifs_str() != " \t\n" {
            return None;
        }
        // Validate loop var initial integer value and mutability.
        let start = match self.lookup_raw(var) {
            Some(v) if !v.unset => {
                if v.readonly || v.nref || v.case != 0 {
                    return None;
                }
                match &v.val {
                    Value::Int(n) => *n,
                    Value::Str(s) => crate::arith::plain_int(s)?,
                    _ => return None,
                }
            }
            Some(v) => {
                if self.opts.nounset || v.readonly || v.nref || v.case != 0 {
                    return None;
                }
                0
            }
            None => {
                if self.opts.nounset {
                    return None;
                }
                0
            }
        };
        // Validate target array is an existing mutable plain indexed array.
        if !matches!(
            self.binding(&a.name, false),
            Some(Var { val: Value::Arr(_), readonly: false, integer: false, case: 0, unset: false, .. })
        ) {
            return None;
        }
        if start >= end_excl {
            return Some(Ok(0));
        }
        let mut cur = start;
        let mut nb = [0u8; 24];
        let mut cancelled_sig: Option<i32> = None;
        {
            let Some(Var { val: Value::Arr(map), .. }) = self.binding_mut(&a.name, false) else {
                return None;
            };
            let mut next = map.keys().last().map_or(0, |k| k + 1);
            let mut iter_n = 0usize;
            while cur < end_excl {
                if (iter_n & 4095) == 0 {
                    if let Some(sig) = crate::jobs::cancelled() {
                        cancelled_sig = Some(sig);
                        break;
                    }
                }
                let nl = fmt_i64_bytes(cur, &mut nb);
                let ns = std::str::from_utf8(&nb[..nl]).unwrap();
                let s = if prefix.is_empty() {
                    ns.to_owned()
                } else {
                    let mut out = String::with_capacity(prefix.len() + nl);
                    out.push_str(prefix);
                    out.push_str(ns);
                    out
                };
                map.insert(next, s);
                next += 1;
                cur += 1;
                iter_n += 1;
            }
        }
        let _ = self.set_var_int(var, cur);
        self.last_arg.clear();
        self.line = sc.line;
        self.status = 0;
        self.set_pipestatus(&[0]);
        if let Some(sig) = cancelled_sig {
            return Some(Err(Flow::Exit(128 + sig)));
        }
        Some(Ok(0))
    }

    /// Outlined fast path for `for ((...)); do case $((...)) in INT|*) ((...));; esac; done`.
    #[inline(never)]
    fn try_arith_for_case(
        &mut self,
        cond_static: &Option<(&str, Option<crate::arith::Compiled>)>,
        step_static: &Option<(&str, Option<crate::arith::Compiled>)>,
        body: &Program,
        io: &Io,
    ) -> Option<R<i32>> {
        if self.opts.errexit
            || self.opts.xtrace
            || self.opts.allexport
            || self.has_nref
            || !self.traps.is_empty()
        {
            return None;
        }
        let (c_src, c_comp) = match cond_static {
            Some((src, Some(c))) => (*src, c),
            _ => return None,
        };
        let (s_src, s_comp) = match step_static {
            Some((src, Some(c))) => (*src, c),
            _ => return None,
        };
        if body.items.len() != 1 || body.items[0].background || !body.items[0].cmd.rest.is_empty() {
            return None;
        }
        let pl = &body.items[0].cmd.first;
        if pl.negate || pl.time.is_some() || pl.cmds.len() != 1 {
            return None;
        }
        let Command::Compound(Compound::Case(cw, arms), redirs) = &*pl.cmds[0] else {
            return None;
        };
        if !redirs.is_empty() {
            return None;
        }
        let aw = match cw.parts.as_slice() {
            [WordPart::Arith(aw)] => aw,
            [WordPart::DQ(inner)] => match inner.as_slice() {
                [WordPart::Arith(aw)] => aw,
                _ => return None,
            },
            _ => return None,
        };
        let [WordPart::Lit(subj_src)] = aw.parts.as_slice() else { return None };
        let subj_comp = match crate::arith::compile(subj_src) {
            Ok(Some(c)) => c,
            _ => return None,
        };
        enum FastPat {
            Int(i64),
            Wild,
        }
        struct FastArm<'a> {
            pats: Vec<FastPat>,
            body: Option<(&'a str, Option<crate::arith::Compiled>, usize)>,
        }
        let mut fast_arms: Vec<FastArm<'_>> = Vec::with_capacity(arms.len());
        for (pats, abody, term) in arms {
            if *term != CaseTerm::Break {
                return None;
            }
            let mut fpats = Vec::with_capacity(pats.len());
            for p in pats {
                match p.parts.as_slice() {
                    [WordPart::Lit(ps)] if ps == "*" => fpats.push(FastPat::Wild),
                    [WordPart::Lit(ps)] | [WordPart::SQ(ps)] if ps != "-0" => {
                        let k = crate::arith::plain_int(ps)?;
                        fpats.push(FastPat::Int(k));
                    }
                    _ => return None,
                }
            }
            let fbody = if abody.items.is_empty() {
                None
            } else {
                if abody.items.len() != 1 || abody.items[0].background || !abody.items[0].cmd.rest.is_empty() {
                    return None;
                }
                let apl = &abody.items[0].cmd.first;
                if apl.negate || apl.time.is_some() || apl.cmds.len() != 1 {
                    return None;
                }
                let Command::Compound(Compound::Arith(bw, bline), aredirs) = &*apl.cmds[0] else {
                    return None;
                };
                if !aredirs.is_empty() {
                    return None;
                }
                let [WordPart::Lit(asrc)] = bw.parts.as_slice() else { return None };
                let acomp = crate::arith::compile(asrc).ok()?;
                Some((asrc.as_str(), acomp, *bline))
            };
            fast_arms.push(FastArm { pats: fpats, body: fbody });
        }
        let mut st = 0i32;
        let mut iter_n = 0usize;
        self.loop_depth += 1;
        let res: R<i32> = (|| {
            loop {
                if (iter_n & 4095) == 0 {
                    if let Some(sig) = crate::jobs::cancelled() {
                        return Err(Flow::Exit(128 + sig));
                    }
                }
                let cr = crate::arith::eval_compiled_cmd(c_comp, c_src, self);
                match self.arith_eval_result(cr, io)? {
                    Some(0) => break,
                    Some(_) => {}
                    None => return Ok(1),
                }
                let sr = crate::arith::eval_compiled_cmd(&subj_comp, subj_src, self);
                let subj = self.arith_word_result(sr, io)?;
                st = 0;
                for arm in &fast_arms {
                    let mut hit = false;
                    for fp in &arm.pats {
                        if match fp {
                            FastPat::Wild => true,
                            FastPat::Int(k) => *k == subj,
                        } {
                            hit = true;
                            break;
                        }
                    }
                    if hit {
                        if let Some((asrc, ref acomp, aline)) = arm.body {
                            self.line = aline;
                            let bv = match acomp {
                                None => Some(0),
                                Some(e) => {
                                    let ar = crate::arith::eval_compiled_cmd(e, asrc, self);
                                    self.arith_eval_result(ar, io)?
                                }
                            };
                            st = match bv {
                                Some(v) if v != 0 => 0,
                                _ => 1,
                            };
                        }
                        break;
                    }
                }
                self.status = st;
                let stepr = crate::arith::eval_compiled_cmd(s_comp, s_src, self);
                if self.arith_eval_result(stepr, io)?.is_none() {
                    return Ok(1);
                }
                iter_n += 1;
            }
            self.set_pipestatus(&[st]);
            Ok(st)
        })();
        self.loop_depth -= 1;
        Some(res)
    }

    /// Outlined fast path for `for ((...)); do <single simple cmd>; done` (e.g. `printf -v`,
    /// assignments, functions) avoiding 6 layers of `run_program`/`run_stage` dispatch per iteration.
    #[inline(never)]
    fn try_arith_for_simple_cmd(
        &mut self,
        cond_static: &Option<(&str, Option<crate::arith::Compiled>)>,
        step_static: &Option<(&str, Option<crate::arith::Compiled>)>,
        cond: &Word,
        step: &Word,
        body: &Program,
        io: &mut Io,
    ) -> Option<R<i32>> {
        if self.opts.errexit
            || self.opts.xtrace
            || !self.traps.is_empty()
        {
            return None;
        }
        if body.items.len() != 1 || body.items[0].background || !body.items[0].cmd.rest.is_empty() {
            return None;
        }
        let pl = &body.items[0].cmd.first;
        if pl.negate || pl.time.is_some() || pl.cmds.len() != 1 {
            return None;
        }
        let Command::Simple(sc) = &*pl.cmds[0] else {
            return None;
        };
        if !sc.redirs.is_empty() {
            return None;
        }
        if let Some(w0) = sc.words.first() {
            match w0.parts.as_slice() {
                [WordPart::Lit(c)] if c != "exec" => {}
                _ => return None,
            }
        }
        let mut st = 0i32;
        self.loop_depth += 1;
        let res: R<i32> = (|| {
            loop {
                let empty = cond.parts.is_empty() || matches!(cond_static, Some((_, None)));
                if !empty {
                    if !self.traps.is_empty() {
                        match self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)? {
                            Some(Ok(true)) => {}
                            Some(Err(Flow::Break(n))) => {
                                if n > 1 { return Err(Flow::Break(n - 1)); }
                                st = 0;
                                break;
                            }
                            Some(Err(e)) => return Err(e),
                            _ => {}
                        }
                    }
                    let cv = match cond_static {
                        Some((_, None)) => Some(1),
                        Some((src, Some(e))) => {
                            let r = crate::arith::eval_compiled_cmd(e, src, self);
                            self.arith_eval_result(r, io)?
                        }
                        None => {
                            let s = self.expand_nosplit(cond, io)?;
                            if s.trim().is_empty() {
                                Some(1)
                            } else {
                                let r = crate::arith::eval_cmd(&s, self);
                                self.arith_eval_result(r, io)?
                            }
                        }
                    };
                    match cv {
                        Some(0) => break,
                        Some(_) => {}
                        None => return Ok(1),
                    }
                }
                let iter_res = if self.traps.is_empty() && !self.opts.errexit && !self.opts.xtrace {
                    if let Some(sig) = crate::jobs::cancelled() {
                        return Err(Flow::Exit(128 + sig));
                    }
                    if crate::proc::has_pending_signal() {
                        self.check_pending_signals(io)?;
                    }
                    if PIPE_BROKEN.with(|b| b.get()) {
                        return Err(Flow::Exit(141));
                    }
                    let mark = outsub_mark();
                    let pipe_outsub_mark = self.rare.as_deref().map_or(0, |r| r.pipe_outsubs.len());
                    self.line = sc.line;
                    let r = self.run_simple_inner(sc, io);
                    run_outsubs_since(mark, false);
                    self.reap_pipe_outsubs_since(pipe_outsub_mark);
                    match r {
                        Ok(s) => {
                            self.set_pipestatus(&[s]);
                            self.status = s;
                            if s != 0 && self.cond_depth == 0 {
                                if self.opts.errexit {
                                    return Err(Flow::Exit(s));
                                }
                            }
                            Ok(s)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    self.run_program(body, io)
                };
                match iter_res {
                    Ok(s) => st = s,
                    Err(Flow::Break(n)) => {
                        if n > 1 {
                            return Err(Flow::Break(n - 1));
                        }
                        st = 0;
                        break;
                    }
                    Err(Flow::BreakErr(n)) => {
                        if n > 1 {
                            return Err(Flow::BreakErr(n - 1));
                        }
                        st = 1;
                        break;
                    }
                    Err(Flow::Continue(n)) => {
                        if n > 1 {
                            return Err(Flow::Continue(n - 1));
                        }
                    }
                    Err(e) => return Err(e),
                }
                if !self.traps.is_empty() && !step.parts.is_empty() {
                    match self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)? {
                        Some(Ok(true)) => continue,
                        Some(Err(Flow::Break(n))) => {
                            if n > 1 { return Err(Flow::Break(n - 1)); }
                            st = 0;
                            break;
                        }
                        Some(Err(e)) => return Err(e),
                        _ => {}
                    }
                }
                let sv = match step_static {
                    Some((_, None)) => Some(0),
                    Some((src, Some(e))) => {
                        let r = crate::arith::eval_compiled_cmd(e, src, self);
                        self.arith_eval_result(r, io)?
                    }
                    None => self.arith_cmd(step, io)?,
                };
                if sv.is_none() {
                    return Ok(1);
                }
            }
            Ok(st)
        })();
        self.loop_depth -= 1;
        Some(res)
    }

    #[inline(never)]
    fn run_arith_for(&mut self, init: &Word, cond: &Word, step: &Word, body: &Program, line: usize, io: &mut Io) -> R<i32> {
        self.line = line;
        let mut st = 0;
        if !self.traps.is_empty() && !init.parts.is_empty() {
            if matches!(self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)?, Some(Ok(true))) {
                // skipped by extdebug
            } else if self.arith_cmd(init, io)?.is_none() {
                return Ok(1);
            }
        } else if self.arith_cmd(init, io)?.is_none() {
            return Ok(1);
        }
        // Outlined fast path for `for ((i=0; i<N; i++)); do a+=($i); done`.
        if let Some(res) = self.try_arith_for_array_push(cond, step, body) {
            return res;
        }
        // Pre-compile static `cond`, `step`, and single-`((...))` body once outside the loop.
        let cond_static = match cond.parts.as_slice() {
            [WordPart::Lit(t)] => crate::arith::compile(t).ok().map(|c| (t.as_str(), c)),
            _ => None,
        };
        let step_static = match step.parts.as_slice() {
            [WordPart::Lit(t)] => crate::arith::compile(t).ok().map(|c| (t.as_str(), c)),
            _ => None,
        };
        let body_arith_static: Option<(&str, Option<crate::arith::Compiled>, usize)> = if !self.opts.errexit
            && !self.opts.xtrace
            && !self.traps.contains_key("ERR")
            && !self.traps.contains_key("DEBUG")
            && body.items.len() == 1
            && !body.items[0].background
            && body.items[0].cmd.rest.is_empty()
            && !body.items[0].cmd.first.negate
            && body.items[0].cmd.first.time.is_none()
            && body.items[0].cmd.first.cmds.len() == 1
        {
            if let Command::Compound(Compound::Arith(bw, bline), redirs) = &*body.items[0].cmd.first.cmds[0] {
                if redirs.is_empty() {
                    match bw.parts.as_slice() {
                        [WordPart::Lit(t)] => crate::arith::compile(t).ok().map(|c| (t.as_str(), c, *bline)),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if body_arith_static.is_none() {
            if let Some(res) = self.try_arith_for_case(&cond_static, &step_static, body, io) {
                return res;
            }
            if let Some(res) = self.try_arith_for_simple_cmd(&cond_static, &step_static, cond, step, body, io) {
                return res;
            }
        }
        self.loop_depth += 1;
        let r = (|| -> R<i32> {
            if let Some((bsrc, ref bc_opt, bline)) = body_arith_static {
                // Ultra-fast register-file VM for pure-integer `for ((...)); do ((...)); done` loops.
                if !cond.parts.is_empty()
                    && !self.opts.allexport
                    && !self.has_nref
                    && self.traps.is_empty()
                {
                    if let Some((_, Some(ref cond_c))) = cond_static {
                        let step_c_opt = match &step_static {
                            Some((_, opt)) => Some(opt.as_ref()),
                            None if step.parts.is_empty() => Some(None),
                            None => None,
                        };
                        if let Some(step_c) = step_c_opt {
                            if let Some(rl) = crate::arith::try_compile_reg_loop(cond_c, step_c, bc_opt.as_ref()) {
                                let mut regs = [0i64; 8];
                                let mut init_ok = true;
                                let all_written = rl.cond_written | rl.iter_written;
                                for (ri, vname) in rl.vars.iter().enumerate() {
                                    let is_w = (all_written & (1u8 << ri)) != 0;
                                    match self.lookup_raw(vname) {
                                        Some(v) if !v.unset => {
                                            if (is_w && v.readonly) || v.nref || v.case != 0 {
                                                init_ok = false;
                                                break;
                                            }
                                            match &v.val {
                                                Value::Int(n) => regs[ri] = *n,
                                                Value::Str(s) => match crate::arith::plain_int(s) {
                                                    Some(n) => regs[ri] = n,
                                                    None => {
                                                        init_ok = false;
                                                        break;
                                                    }
                                                },
                                                _ => {
                                                    init_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        Some(v) => {
                                            if self.opts.nounset || (is_w && v.readonly) || v.nref || v.case != 0 {
                                                init_ok = false;
                                                break;
                                            }
                                            regs[ri] = 0;
                                        }
                                        None => {
                                            if self.opts.nounset {
                                                init_ok = false;
                                                break;
                                            }
                                            regs[ri] = 0;
                                        }
                                    }
                                }
                                if init_ok {
                                    match crate::arith::run_reg_loop(&rl, &mut regs) {
                                        Ok((loop_st, ran_any)) => {
                                            let mask = if ran_any { all_written } else { rl.cond_written };
                                            for (ri, vname) in rl.vars.iter().enumerate() {
                                                if (mask & (1u8 << ri)) != 0 {
                                                    let _ = self.set_var_int(vname, regs[ri]);
                                                }
                                            }
                                            if ran_any {
                                                self.line = bline;
                                                self.status = loop_st;
                                            }
                                            return Ok(loop_st);
                                        }
                                        Err((loop_st, ran_any)) => {
                                            // Flush last clean state and let the standard loop emit the exact Bash error.
                                            let mask = if ran_any { all_written } else { rl.cond_written };
                                            for (ri, vname) in rl.vars.iter().enumerate() {
                                                if (mask & (1u8 << ri)) != 0 {
                                                    let _ = self.set_var_int(vname, regs[ri]);
                                                }
                                            }
                                            st = loop_st;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                loop {
                    let empty = cond.parts.is_empty() || matches!(cond_static, Some((_, None)));
                    if !empty {
                        let cv = match &cond_static {
                            Some((_, None)) => Some(1),
                            Some((src, Some(e))) => {
                                let r = crate::arith::eval_compiled_cmd(e, src, self);
                                self.arith_eval_result(r, io)?
                            }
                            None => {
                                let s = self.expand_nosplit(cond, io)?;
                                if s.trim().is_empty() {
                                    Some(1)
                                } else {
                                    let r = crate::arith::eval_cmd(&s, self);
                                    self.arith_eval_result(r, io)?
                                }
                            }
                        };
                        match cv {
                            Some(0) => break,
                            Some(_) => {}
                            None => return Ok(1),
                        }
                    }
                    self.line = bline;
                    let bv = match bc_opt {
                        None => Some(0),
                        Some(e) => {
                            let r = crate::arith::eval_compiled_cmd(e, bsrc, self);
                            self.arith_eval_result(r, io)?
                        }
                    };
                    st = match bv {
                        Some(v) if v != 0 => 0,
                        _ => 1,
                    };
                    self.status = st;
                    let sv = match &step_static {
                        Some((_, None)) => Some(0),
                        Some((src, Some(e))) => {
                            let r = crate::arith::eval_compiled_cmd(e, src, self);
                            self.arith_eval_result(r, io)?
                        }
                        None => self.arith_cmd(step, io)?,
                    };
                    if sv.is_none() {
                        return Ok(1);
                    }
                }
                return Ok(st);
            }
            loop {
                let empty = cond.parts.is_empty() || matches!(cond_static, Some((_, None)));
                if !empty {
                    if !self.traps.is_empty() {
                        match self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)? {
                            Some(Ok(true)) => {}
                            Some(Err(Flow::Break(n))) => {
                                if n > 1 { return Err(Flow::Break(n - 1)); }
                                st = 0;
                                break;
                            }
                            Some(Err(e)) => return Err(e),
                            _ => {}
                        }
                    }
                    let cv = match &cond_static {
                        Some((_, None)) => Some(1),
                        Some((src, Some(e))) => {
                            let r = crate::arith::eval_compiled_cmd(e, src, self);
                            self.arith_eval_result(r, io)?
                        }
                        None => {
                            let s = self.expand_nosplit(cond, io)?;
                            if s.trim().is_empty() {
                                Some(1)
                            } else {
                                let r = crate::arith::eval_cmd(&s, self);
                                self.arith_eval_result(r, io)?
                            }
                        }
                    };
                    match cv {
                        Some(0) => break,
                        Some(_) => {}
                        None => return Ok(1),
                    }
                }
                match self.run_program(body, io) {
                    Ok(s) => st = s,
                    Err(Flow::Break(n)) => {
                        if n > 1 {
                            return Err(Flow::Break(n - 1));
                        }
                        st = 0;
                        break;
                    }
                    Err(Flow::BreakErr(n)) => {
                        if n > 1 {
                            return Err(Flow::BreakErr(n - 1));
                        }
                        st = 1;
                        break;
                    }
                    Err(Flow::Continue(n)) => {
                        if n > 1 {
                            return Err(Flow::Continue(n - 1));
                        }
                    }
                    Err(e) => return Err(e),
                }
                if !self.traps.is_empty() && !step.parts.is_empty() {
                    match self.maybe_debug_cmd(|| "(( ... ))".to_string(), io)? {
                        Some(Ok(true)) => continue,
                        Some(Err(Flow::Break(n))) => {
                            if n > 1 { return Err(Flow::Break(n - 1)); }
                            st = 0;
                            break;
                        }
                        Some(Err(e)) => return Err(e),
                        _ => {}
                    }
                }
                let sv = match &step_static {
                    Some((_, None)) => Some(0),
                    Some((src, Some(e))) => {
                        let r = crate::arith::eval_compiled_cmd(e, src, self);
                        self.arith_eval_result(r, io)?
                    }
                    None => self.arith_cmd(step, io)?,
                };
                if sv.is_none() {
                    return Ok(1);
                }
            }
            Ok(st)
        })();
        self.loop_depth -= 1;
        r
    }

    #[inline(never)]
    fn run_case(&mut self, word: &Word, arms: &[(Vec<Word>, Program, CaseTerm)], io: &mut Io) -> R<i32> {
        if !self.traps.is_empty() {
            match self.maybe_debug_cmd(|| "case ...".to_string(), io)? {
                Some(Ok(true)) => return Ok(0),
                Some(Err(e)) => return Err(e),
                _ => {}
            }
        }
        // Zero-allocation subject for literals, `$((...))`, plain scalar `$x` / `"$x"` (up to 256 B),
        // and stack-formatted integers (`Value::Int`), immune to body mutations on `;;&`.
        let mut subj_stack = [0u8; 256];
        let borrowed_lit: Option<&str> = match word.parts.as_slice() {
            [WordPart::Lit(t)] | [WordPart::SQ(t)] => Some(t.as_str()),
            _ => None,
        };
        let stack_len: Option<usize> = if borrowed_lit.is_some() {
            None
        } else {
            let arith_opt = match word.parts.as_slice() {
                [WordPart::Arith(aw)] => Some(aw),
                [WordPart::DQ(inner)] => match inner.as_slice() {
                    [WordPart::Arith(aw)] => Some(aw),
                    _ => None,
                },
                _ => None,
            };
            if let Some(aw) = arith_opt {
                let n = self.arith_word(aw, io)?;
                Some(fmt_i64_bytes(n, &mut subj_stack))
            } else if !self.has_nref {
                let pe_opt = match word.parts.as_slice() {
                    [WordPart::Param(pe)] => Some(pe),
                    [WordPart::DQ(inner)] => match inner.as_slice() {
                        [WordPart::Param(pe)] => Some(pe),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(pe) = pe_opt {
                    if matches!(pe.sub, Subscript::None)
                        && matches!(pe.op, ParamOp::Plain)
                        && !may_be_special_read(&pe.name)
                    {
                        match self.lookup(&pe.name) {
                            Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                Some(fmt_i64_bytes(*n, &mut subj_stack))
                            }
                            Some(Var { val: Value::Str(s), unset: false, .. }) if s.len() <= subj_stack.len() => {
                                subj_stack[..s.len()].copy_from_slice(s.as_bytes());
                                Some(s.len())
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        let subject_owned;
        let subject: &str = if let Some(lit) = borrowed_lit {
            lit
        } else if let Some(len) = stack_len {
            std::str::from_utf8(&subj_stack[..len]).unwrap()
        } else {
            subject_owned = self.expand_nosplit(word, io)?;
            subject_owned.as_str()
        };
        let nocase = self.opts.nocasematch;
        let extglob = self.opts.extglob();
        let mut i = 0;
        let mut fall = false;
        let mut st = 0;
        while i < arms.len() {
            let (pats, body, term) = &arms[i];
            let mut hit = fall;
            if !hit {
                for p in pats {
                    let matched = match p.parts.as_slice() {
                        [WordPart::Lit(ps)] => {
                            if let Some(m) = fast_case_lit_match(subject, ps, extglob, nocase) {
                                m
                            } else {
                                cond_glob_get(ps, nocase).matches(subject)
                            }
                        }
                        [WordPart::SQ(ps)] if !nocase => subject == ps.as_str(),
                        [WordPart::SQ(ps)] if subject.is_ascii() && ps.is_ascii() => subject.eq_ignore_ascii_case(ps),
                        _ => {
                            let mut pat = self.expand_pattern(p, io)?;
                            pat.nocase = nocase;
                            pat.matches(subject)
                        }
                    };
                    if matched {
                        hit = true;
                        break;
                    }
                }
            }
            if hit {
                if body.items.is_empty() {
                    st = 0;
                } else if !self.opts.errexit
                    && !self.opts.xtrace
                    && self.traps.is_empty()
                    && body.items.len() == 1
                    && !body.items[0].background
                    && body.items[0].cmd.rest.is_empty()
                    && !body.items[0].cmd.first.negate
                    && body.items[0].cmd.first.time.is_none()
                    && body.items[0].cmd.first.cmds.len() == 1
                {
                    if let Command::Compound(Compound::Arith(bw, bline), redirs) = &*body.items[0].cmd.first.cmds[0] {
                        if redirs.is_empty() {
                            self.line = *bline;
                            st = match self.arith_cmd(bw, io)? {
                                Some(v) if v != 0 => 0,
                                _ => 1,
                            };
                            self.status = st;
                            self.set_pipestatus(&[st]);
                        } else {
                            st = self.run_program(body, io)?;
                        }
                    } else {
                        st = self.run_program(body, io)?;
                    }
                } else {
                    st = self.run_program(body, io)?;
                }
                match term {
                    CaseTerm::Break => return Ok(st),
                    CaseTerm::Fallthrough => fall = true,
                    CaseTerm::Continue => fall = false,
                }
            }
            i += 1;
        }
        Ok(st)
    }

    /// Zero-parse integer read for `$1`..`$9`, plain scalar `$x`, `${x:-N}`, `${m[$k]:-N}`, `${m[$k]}`.
    /// Only returns `Some(n)` when the value is strictly a plain decimal integer (no expressions,
    /// no nounset errors, no namerefs) so all error / complex cases fall through to the full parser.
    fn try_param_as_i64(&self, pe: &ParamExp) -> Option<i64> {
        if self.has_nref {
            return None;
        }
        let default_int = |op: &ParamOp| -> Option<(bool, i64)> {
            if let ParamOp::Default(colon, w) = op {
                let s = match w.parts.as_slice() {
                    [WordPart::Lit(t)] | [WordPart::SQ(t)] => t.as_str(),
                    _ => return None,
                };
                return Some((*colon, crate::arith::plain_int(s)?));
            }
            None
        };
        match &pe.sub {
            Subscript::None => {
                if matches!(pe.op, ParamOp::Plain)
                    && pe.name.len() == 1
                    && (b'1'..=b'9').contains(&pe.name.as_bytes()[0])
                {
                    let idx = (pe.name.as_bytes()[0] - b'1') as usize;
                    return self.pos.get(idx).and_then(|s| crate::arith::plain_int(s));
                }
                if may_be_special_read(&pe.name) {
                    return None;
                }
                if matches!(pe.op, ParamOp::Plain) {
                    return match self.lookup(&pe.name) {
                        Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
                        Some(Var { val: Value::Str(s), unset: false, .. }) => crate::arith::plain_int(s),
                        _ => None,
                    };
                }
                if matches!(pe.op, ParamOp::Length) {
                    return match self.lookup(&pe.name) {
                        Some(Var { val: Value::Str(s), unset: false, .. }) => {
                            Some((if s.is_ascii() { s.len() } else { s.chars().count() }) as i64)
                        }
                        Some(Var { val: Value::Int(n), unset: false, .. }) => {
                            let mut nb = [0u8; 24];
                            Some(fmt_i64_bytes(*n, &mut nb) as i64)
                        }
                        Some(Var { unset: true, .. }) | None if !self.opts.nounset => Some(0),
                        _ => None,
                    };
                }
                let (colon, def_n) = default_int(&pe.op)?;
                match self.lookup(&pe.name) {
                    Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
                    Some(Var { val: Value::Str(s), unset: false, .. }) => {
                        if s.is_empty() && colon {
                            Some(def_n)
                        } else {
                            crate::arith::plain_int(s)
                        }
                    }
                    Some(Var { unset: true, .. }) | None => Some(def_n),
                    _ => None,
                }
            }
            Subscript::Index(idx_w) => {
                if may_be_special_read(&pe.name) {
                    return None;
                }
                let is_plain = matches!(pe.op, ParamOp::Plain);
                let def_opt = if is_plain { None } else { Some(default_int(&pe.op)?) };
                let Some(var) = self.lookup(&pe.name) else {
                    return None;
                };
                if var.unset {
                    return None;
                }
                match &var.val {
                    Value::Arr(arr) => {
                        let idx_i: i64 = match idx_w.parts.as_slice() {
                            [WordPart::Lit(t)] | [WordPart::SQ(t)] => crate::arith::plain_int(t)?,
                            [WordPart::Param(kp)]
                                if matches!(kp.sub, Subscript::None)
                                    && matches!(kp.op, ParamOp::Plain)
                                    && !may_be_special_read(&kp.name) =>
                            {
                                match self.lookup(&kp.name) {
                                    Some(Var { val: Value::Int(n), unset: false, .. }) => *n,
                                    Some(Var { val: Value::Str(s), unset: false, .. }) => crate::arith::plain_int(s)?,
                                    _ => return None,
                                }
                            }
                            _ => return None,
                        };
                        if idx_i < 0 {
                            return None;
                        }
                        match arr.get(&(idx_i as usize)) {
                            Some(s) => {
                                if s.is_empty() {
                                    if let Some((true, def_n)) = def_opt {
                                        Some(def_n)
                                    } else {
                                        None
                                    }
                                } else {
                                    crate::arith::plain_int(s)
                                }
                            }
                            None => def_opt.map(|(_, d)| d),
                        }
                    }
                    Value::Assoc(map) => {
                        let mut kbuf = [0u8; 128];
                        let key_s: &str = match idx_w.parts.as_slice() {
                            [WordPart::Lit(t)] | [WordPart::SQ(t)] if !t.is_empty() => t.as_str(),
                            [WordPart::Param(kp)]
                                if matches!(kp.sub, Subscript::None)
                                    && matches!(kp.op, ParamOp::Plain)
                                    && !may_be_special_read(&kp.name) =>
                            {
                                match self.lookup(&kp.name) {
                                    Some(Var { val: Value::Str(s), unset: false, .. }) if !s.is_empty() => s.as_str(),
                                    Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                        let len = fmt_i64_bytes(*n, &mut kbuf);
                                        std::str::from_utf8(&kbuf[..len]).unwrap()
                                    }
                                    _ => return None,
                                }
                            }
                            _ => return None,
                        };
                        match map.get(key_s) {
                            Some(s) => {
                                if s.is_empty() {
                                    if let Some((true, def_n)) = def_opt {
                                        Some(def_n)
                                    } else {
                                        None
                                    }
                                } else {
                                    crate::arith::plain_int(s)
                                }
                            }
                            None => def_opt.map(|(_, d)| d),
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Zero-parse fast path for `(( var op= $param ))` / `(( var = $param ))` (e.g. `(( s += $1 ))`).
    /// Bypasses string concatenation, lexing, AST allocation, and `PARSE_CACHE` thrashing.
    #[inline(never)]
    fn try_fast_param_arith_cmd(&mut self, w: &Word) -> Option<i64> {
        if self.has_nref || self.opts.allexport {
            return None;
        }
        let (pre, pe) = match w.parts.as_slice() {
            [WordPart::Lit(pre), WordPart::Param(pe)] => (pre.as_str(), pe),
            [WordPart::Lit(pre), WordPart::Param(pe), WordPart::Lit(post)] if post.trim().is_empty() => {
                (pre.as_str(), pe)
            }
            _ => return None,
        };
        let pre = pre.trim();
        let (var_part, op) = if let Some(v) = pre.strip_suffix("+=") {
            (v, b'+')
        } else if let Some(v) = pre.strip_suffix("-=") {
            (v, b'-')
        } else if let Some(v) = pre.strip_suffix("*=") {
            (v, b'*')
        } else if let Some(v) = pre.strip_suffix("/=") {
            (v, b'/')
        } else if let Some(v) = pre.strip_suffix("%=") {
            (v, b'%')
        } else if let Some(v) = pre.strip_suffix('=') {
            if matches!(v.as_bytes().last(), Some(b'=' | b'!' | b'<' | b'>' | b'&' | b'^' | b'|')) {
                return None;
            }
            (v, b'=')
        } else {
            return None;
        };
        let var = var_part.trim();
        let vb = var.as_bytes();
        if vb.is_empty()
            || !(vb[0].is_ascii_alphabetic() || vb[0] == b'_')
            || !vb[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
            || may_be_special_read(var)
            || matches!(var, "OPTIND" | "PATH" | "RANDOM" | "SECONDS" | "FUNCNEST" | "SHELLOPTS" | "BASHOPTS")
        {
            return None;
        }
        let rhs = self.try_param_as_i64(pe)?;
        if matches!(op, b'/' | b'%') && rhs == 0 {
            return None;
        }
        let old = match self.lookup_raw(var) {
            Some(v) => {
                if v.readonly || v.nref || v.case != 0 {
                    return None;
                }
                if op == b'=' {
                    0
                } else if v.unset {
                    if self.opts.nounset {
                        return None;
                    }
                    0
                } else {
                    match &v.val {
                        Value::Int(n) => *n,
                        Value::Str(s) => {
                            if s.trim().is_empty() {
                                0
                            } else {
                                crate::arith::plain_int(s)?
                            }
                        }
                        _ => return None,
                    }
                }
            }
            None => {
                if op != b'=' && self.opts.nounset {
                    return None;
                }
                0
            }
        };
        if matches!(op, b'/' | b'%') && old == i64::MIN && rhs == -1 {
            return None;
        }
        let nv = match op {
            b'=' => rhs,
            b'+' => old.wrapping_add(rhs),
            b'-' => old.wrapping_sub(rhs),
            b'*' => old.wrapping_mul(rhs),
            b'/' => old.wrapping_div(rhs),
            b'%' => old.wrapping_rem(rhs),
            _ => unreachable!(),
        };
        self.set_var_int(var, nv).ok()?;
        Some(nv)
    }

    /// Zero-parse fast path for `$(( $param op CONST ))` / `$(( ${m[$k]:-0} + 1 ))` / `$(( CONST op $param ))`.
    #[inline(never)]
    fn try_fast_param_arith_word(&self, w: &Word) -> Option<i64> {
        if self.has_nref {
            return None;
        }
        let apply_op = |lhs: i64, op: u8, rhs: i64| -> Option<i64> {
            match op {
                b'+' => Some(lhs.wrapping_add(rhs)),
                b'-' => Some(lhs.wrapping_sub(rhs)),
                b'*' => Some(lhs.wrapping_mul(rhs)),
                b'/' if rhs != 0 && !(lhs == i64::MIN && rhs == -1) => Some(lhs.wrapping_div(rhs)),
                b'%' if rhs != 0 && !(lhs == i64::MIN && rhs == -1) => Some(lhs.wrapping_rem(rhs)),
                _ => None,
            }
        };
        let tail_opt: Option<(&ParamExp, &str)> = match w.parts.as_slice() {
            [WordPart::Param(pe), WordPart::Lit(tail)] => Some((pe, tail.as_str())),
            [WordPart::Lit(lead), WordPart::Param(pe), WordPart::Lit(tail)] if lead.trim().is_empty() => {
                Some((pe, tail.as_str()))
            }
            _ => None,
        };
        if let Some((pe, tail)) = tail_opt {
            let t = tail.trim();
            let tb = t.as_bytes();
            if tb.len() >= 2 && matches!(tb[0], b'+' | b'-' | b'*' | b'/' | b'%') {
                let op = tb[0];
                let next = tb[1];
                if next == b'=' || next == op {
                    return None;
                }
                let rhs = crate::arith::plain_int(t[1..].trim())?;
                let lhs = self.try_param_as_i64(pe)?;
                return apply_op(lhs, op, rhs);
            }
        }
        // Flat additive chain with params/vars/ints, e.g. `$(( n + ${#a} + ${#b} ))` or `$(( a - $b + 1 ))`.
        if w.parts.len() >= 2 {
            let mut acc: i64 = 0;
            let mut sign: i64 = 1;
            let mut expect_term = true;
            let mut any_term = false;
            let eval_ident = |tok: &str| -> Option<i64> {
                if let Some(n) = crate::arith::plain_int(tok) {
                    return Some(n);
                }
                let tb = tok.as_bytes();
                if tb.is_empty()
                    || !(tb[0].is_ascii_alphabetic() || tb[0] == b'_')
                    || !tb[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    || may_be_special_read(tok)
                {
                    return None;
                }
                match self.lookup(tok) {
                    Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
                    Some(Var { val: Value::Str(s), unset: false, .. }) => {
                        if s.trim().is_empty() { Some(0) } else { crate::arith::plain_int(s) }
                    }
                    Some(Var { unset: true, .. }) | None if !self.opts.nounset => Some(0),
                    _ => None,
                }
            };
            for part in &w.parts {
                match part {
                    WordPart::Param(pe) => {
                        if !expect_term {
                            return None;
                        }
                        let v = self.try_param_as_i64(pe)?;
                        acc = if sign >= 0 { acc.wrapping_add(v) } else { acc.wrapping_sub(v) };
                        expect_term = false;
                        any_term = true;
                    }
                    WordPart::Lit(lit) => {
                        let bs = lit.as_bytes();
                        let mut i = 0usize;
                        while i < bs.len() {
                            while i < bs.len() && bs[i].is_ascii_whitespace() {
                                i += 1;
                            }
                            if i >= bs.len() {
                                break;
                            }
                            let c = bs[i];
                            if c == b'+' || c == b'-' {
                                if expect_term || bs.get(i + 1) == Some(&c) || bs.get(i + 1) == Some(&b'=') {
                                    return None;
                                }
                                sign = if c == b'+' { 1 } else { -1 };
                                expect_term = true;
                                i += 1;
                            } else if c.is_ascii_alphanumeric() || c == b'_' {
                                if !expect_term {
                                    return None;
                                }
                                let start = i;
                                while i < bs.len() && (bs[i].is_ascii_alphanumeric() || bs[i] == b'_') {
                                    i += 1;
                                }
                                let v = eval_ident(&lit[start..i])?;
                                acc = if sign >= 0 { acc.wrapping_add(v) } else { acc.wrapping_sub(v) };
                                expect_term = false;
                                any_term = true;
                            } else {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                }
            }
            if any_term && !expect_term {
                return Some(acc);
            }
        }
        None
    }

    /// The `(( ))` command and the three parts of `for (( ; ; ))`: like bash, an evaluation
    /// error there (readonly variable, division by 0, bad syntax) prints the message and
    /// makes the command fail with status 1 (`None`) instead of ending the script. An
    /// expansion error, and `set -u` on an unset name, still go the fatal way as before.
    pub fn arith_cmd(&mut self, w: &Word, io: &Io) -> R<Option<i64>> {
        if w.parts.len() >= 2 {
            if let Some(v) = self.try_fast_param_arith_cmd(w) {
                return Ok(Some(v));
            }
        }
        let owned;
        let s: &str = match w.parts.as_slice() {
            [WordPart::Lit(t)] => t.as_str(),
            _ => {
                owned = self.expand_nosplit(w, io)?;
                &owned
            }
        };
        let r = crate::arith::eval_cmd(s, self);
        self.arith_eval_result(r, io)
    }

    #[inline]
    pub fn flush_arith_warns(&mut self, io: &Io) {
        if self.rare.is_some() {
            self.flush_arith_warns_slow(io);
        }
    }

    #[cold]
    #[inline(never)]
    fn flush_arith_warns_slow(&mut self, io: &Io) {
        if let Some(warns) = self.rare.as_deref_mut().and_then(|r| {
            if r.arith_warns.is_empty() { None } else { Some(std::mem::take(&mut r.arith_warns)) }
        }) {
            for w in warns {
                self.errmsg(io, &w);
            }
        }
    }

    fn arith_eval_result(&mut self, res: Result<i64, (String, bool)>, io: &Io) -> R<Option<i64>> {
        self.flush_arith_warns(io);
        match res {
            Ok(v) => Ok(Some(v)),
            Err((e, is_sub)) => {
                // bash: `((: 1/0 : division by 0 (...)`; a readonly name or array subscript error is reported bare
                if !is_sub && crate::arith::is_expr_err(&e) {
                    self.errf(io, format_args!("((: {}", e));
                } else {
                    self.errmsg(io, &e);
                }
                if crate::arith::is_unbound(&e) {
                    Err(Flow::Exit(self.fatal_status()))
                } else if is_sub && crate::arith::is_expr_err(&e) {
                    Err(Flow::IntArith(1))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn arith_word_result(&mut self, res: Result<i64, (String, bool)>, io: &Io) -> R<i64> {
        self.flush_arith_warns(io);
        match res {
            Ok(v) => Ok(v),
            Err((e, is_sub)) => {
                self.errmsg(io, &e);
                // `set -u` and an unset name: like any unbound expansion (127 for -c, 1 for a
                // script file); bad array subscript aborts the line (or `-c` with 1); other
                // arithmetic expansion errors abort the command (and exit under `set -o posix`).
                if crate::arith::is_unbound(&e) {
                    Err(Flow::Exit(self.fatal_status()))
                } else if is_sub && crate::arith::is_expr_err(&e) {
                    Err(Flow::IntArith(1))
                } else {
                    Err(Flow::ArithAbort(1))
                }
            }
        }
    }

    pub fn arith_word(&mut self, w: &Word, io: &Io) -> R<i64> {
        if w.parts.len() >= 2 {
            if let Some(v) = self.try_fast_param_arith_word(w) {
                return Ok(v);
            }
        }
        // `(( i < 10 ))`: plain text needs no expansion - evaluate it in place, no copy
        let owned;
        let s: &str = match w.parts.as_slice() {
            [WordPart::Lit(t)] => t.as_str(),
            _ => {
                owned = self.expand_nosplit(w, io)?;
                &owned
            }
        };
        let res = crate::arith::eval_cmd(s, self);
        self.arith_word_result(res, io)
    }

    /// `[[ a -eq b ]]` operand: an arithmetic error prints `[[: ...` and makes this comparison
    /// false (bash: `[[ 1/0 -eq 1 || 1 -eq 1 ]]` is true, `[[ ! 1/0 -eq 1 ]]` too).
    fn cond_arith(&mut self, s: &str, io: &Io) -> R<Option<i64>> {
        if let Some(n) = crate::arith::plain_int(s) {
            return Ok(Some(n));
        }
        match crate::arith::eval(s, self) {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                if crate::arith::is_expr_err(&e) {
                    self.errf(io, format_args!("[[: {}", e));
                } else {
                    self.errmsg(io, &e);
                }
                if crate::arith::is_unbound(&e) {
                    return Err(Flow::Exit(self.fatal_status()));
                }
                Ok(None)
            }
        }
    }

    /// Zero-allocation helper reading a plain decimal literal or scalar integer variable from a `Word`.
    /// Used by `[[ $i -gt N ]]` and `[ "$i" -gt N ]` hot loops.
    fn try_word_as_i64(&self, w: &Word, allow_unquoted_var: bool) -> Option<i64> {
        match w.parts.as_slice() {
            [WordPart::Lit(s)] | [WordPart::SQ(s)] => crate::arith::plain_int(s),
            [WordPart::DQ(inner)] => match inner.as_slice() {
                [WordPart::SQ(s)] | [WordPart::Lit(s)] => crate::arith::plain_int(s),
                [WordPart::Param(pe)]
                    if matches!(pe.sub, Subscript::None)
                        && matches!(pe.op, ParamOp::Plain)
                        && !(may_be_special_read(&pe.name) && is_special_arith_var(&pe.name)) =>
                {
                    match self.lookup_raw(&pe.name) {
                        Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
                        Some(Var { val: Value::Str(s), unset: false, .. }) => crate::arith::plain_int(s),
                        _ => None,
                    }
                }
                _ => None,
            },
            [WordPart::Param(pe)]
                if allow_unquoted_var
                    && matches!(pe.sub, Subscript::None)
                    && matches!(pe.op, ParamOp::Plain)
                    && !(may_be_special_read(&pe.name) && is_special_arith_var(&pe.name)) =>
            {
                match self.lookup_raw(&pe.name) {
                    Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
                    Some(Var { val: Value::Str(s), unset: false, .. }) => crate::arith::plain_int(s),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn eval_cond(&mut self, e: &CondExpr, io: &Io) -> R<Option<bool>> {
        Ok(Some(match e {
            CondExpr::And(a, b) => match self.eval_cond(a, io)? {
                None => return Ok(None),
                Some(false) => false,
                Some(true) => match self.eval_cond(b, io)? {
                    None => return Ok(None),
                    Some(v) => v,
                },
            },
            CondExpr::Or(a, b) => match self.eval_cond(a, io)? {
                Some(true) => true,
                Some(false) | None => match self.eval_cond(b, io)? {
                    None => return Ok(None),
                    Some(v) => v,
                },
            },
            CondExpr::Not(a) => match self.eval_cond(a, io)? {
                Some(true) => false,
                Some(false) | None => true,
            },
            CondExpr::Word(w) => !self.expand_nosplit(w, io)?.is_empty(),
            CondExpr::Unary(op, w) => {
                let v = self.expand_nosplit(w, io)?;
                if op == "-v" {
                    return Ok(Some(self.var_test_set(&v, io)?));
                }
                builtins::test_unary(self, io, op, &v)
            }
            CondExpr::Binary(op, a, b) => {
                if matches!(op.as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge") && !self.has_nref {
                    if let (Some(li), Some(ri)) = (self.try_word_as_i64(a, true), self.try_word_as_i64(b, true)) {
                        return Ok(Some(match op.as_str() {
                            "-eq" => li == ri,
                            "-ne" => li != ri,
                            "-lt" => li < ri,
                            "-le" => li <= ri,
                            "-gt" => li > ri,
                            _ => li >= ri,
                        }));
                    }
                }
                if matches!(op.as_str(), "==" | "=" | "!=") && !self.has_nref {
                    if let [WordPart::Param(pe)] = a.parts.as_slice() {
                        if matches!(pe.sub, Subscript::None)
                            && matches!(pe.op, ParamOp::Plain)
                            && !(may_be_special_read(&pe.name) && is_special_arith_var(&pe.name))
                        {
                            if let Some(Var { val: Value::Str(l), unset: false, .. }) = self.lookup_raw(&pe.name) {
                                match b.parts.as_slice() {
                                    [WordPart::Lit(ps)] => {
                                        let m = cond_glob_get(ps, self.opts.nocasematch).matches(l);
                                        return Ok(Some(if op == "!=" { !m } else { m }));
                                    }
                                    [WordPart::SQ(ps)] if !self.opts.nocasematch => {
                                        let m = l.as_str() == ps.as_str();
                                        return Ok(Some(if op == "!=" { !m } else { m }));
                                    }
                                    [WordPart::SQ(ps)] if l.is_ascii() && ps.is_ascii() => {
                                        let m = l.eq_ignore_ascii_case(ps);
                                        return Ok(Some(if op == "!=" { !m } else { m }));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                if op == "=~" && !self.has_nref {
                    // Zero-allocation stack-buffer fast path for `[[ "pre$var" =~ lit ]]` / `[[ "$var" =~ lit ]]`.
                    let stack_lhs = |sh: &Shell, buf: &mut [u8; 256]| -> Option<usize> {
                        let parts = match a.parts.as_slice() {
                            [WordPart::DQ(inner)] => inner.as_slice(),
                            other => other,
                        };
                        let mut len = 0usize;
                        for p in parts {
                            match p {
                                WordPart::Lit(t) | WordPart::SQ(t) => {
                                    let tb = t.as_bytes();
                                    if len + tb.len() > buf.len() { return None; }
                                    buf[len..len + tb.len()].copy_from_slice(tb);
                                    len += tb.len();
                                }
                                WordPart::Param(pe)
                                    if matches!(pe.sub, Subscript::None)
                                        && matches!(pe.op, ParamOp::Plain)
                                        && !may_be_special_read(&pe.name) =>
                                {
                                    match sh.lookup(&pe.name) {
                                        Some(Var { val: Value::Str(s), unset: false, .. }) => {
                                            let sb = s.as_bytes();
                                            if len + sb.len() > buf.len() { return None; }
                                            buf[len..len + sb.len()].copy_from_slice(sb);
                                            len += sb.len();
                                        }
                                        Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                            let mut nb = [0u8; 24];
                                            let nl = fmt_i64_bytes(*n, &mut nb);
                                            if len + nl > buf.len() { return None; }
                                            buf[len..len + nl].copy_from_slice(&nb[..nl]);
                                            len += nl;
                                        }
                                        Some(Var { unset: true, .. }) | None if !sh.opts.nounset => {}
                                        _ => return None,
                                    }
                                }
                                _ => return None,
                            }
                        }
                        Some(len)
                    };
                    let mut rbuf = [0u8; 256];
                    let re_fast: Option<&str> = match b.parts.as_slice() {
                        [WordPart::Lit(re_lit)] => Some(re_lit.as_str()),
                        [WordPart::Param(pe)]
                            if matches!(pe.sub, Subscript::None)
                                && matches!(pe.op, ParamOp::Plain)
                                && !may_be_special_read(&pe.name) =>
                        {
                            match self.lookup(&pe.name) {
                                Some(Var { val: Value::Str(s), unset: false, .. }) if s.len() <= rbuf.len() => {
                                    rbuf[..s.len()].copy_from_slice(s.as_bytes());
                                    std::str::from_utf8(&rbuf[..s.len()]).ok()
                                }
                                Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                    let nl = fmt_i64_bytes(*n, &mut rbuf);
                                    std::str::from_utf8(&rbuf[..nl]).ok()
                                }
                                Some(Var { unset: true, .. }) | None if !self.opts.nounset => Some(""),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(re_lit) = re_fast {
                        let mut lbuf = [0u8; 256];
                        if let Some(llen) = stack_lhs(self, &mut lbuf) {
                            let l_str = std::str::from_utf8(&lbuf[..llen]).unwrap();
                            let nocase = self.opts.nocasematch;
                            if let Some(sr) = crate::applets::grep::parse_simple_re(re_lit) {
                                if let Some(found) = sr.find(l_str, nocase) {
                                    return Ok(Some(match found {
                                        Some((s, e)) => {
                                            set_rematch_single(self, &l_str[s..e]);
                                            true
                                        }
                                        None => {
                                            clear_rematch(self);
                                            false
                                        }
                                    }));
                                }
                            }
                            let Some(m) = cond_regex_match(self, io, l_str, re_lit, nocase) else {
                                return Ok(None);
                            };
                            return Ok(Some(m));
                        }
                    }
                }
                let l = self.expand_nosplit(a, io)?;
                match op.as_str() {
                    "==" | "=" | "!=" => {
                        let m = match b.parts.as_slice() {
                            [WordPart::Lit(ps)] => cond_glob_get(ps, self.opts.nocasematch).matches(&l),
                            [WordPart::SQ(ps)] if !self.opts.nocasematch => l.as_str() == ps.as_str(),
                            [WordPart::SQ(ps)] if l.is_ascii() && ps.is_ascii() => l.eq_ignore_ascii_case(ps),
                            _ => {
                                let mut pat = self.expand_pattern(b, io)?;
                                pat.nocase = self.opts.nocasematch;
                                pat.matches(&l)
                            }
                        };
                        if op == "!=" {
                            !m
                        } else {
                            m
                        }
                    }
                    "=~" => {
                        let owned;
                        let re_raw: &str = match b.parts.as_slice() {
                            [WordPart::Lit(t)] => t.as_str(),
                            _ => {
                                owned = self.expand_regex(b, io)?;
                                &owned
                            }
                        };
                        let nocase = self.opts.nocasematch;
                        if let Some(sr) = crate::applets::grep::parse_simple_re(re_raw) {
                            if let Some(found) = sr.find(&l, nocase) {
                                match found {
                                    Some((s, e)) => {
                                        let matched = if s == 0 && e == l.len() { l } else { l[s..e].to_string() };
                                        let _ = self.set_array("BASH_REMATCH", vec![matched]);
                                        true
                                    }
                                    None => {
                                        let _ = self.set_array("BASH_REMATCH", vec![]);
                                        false
                                    }
                                }
                            } else {
                                let Some(m) = cond_regex_match(self, io, &l, re_raw, nocase) else { return Ok(None) };
                                m
                            }
                        } else {
                            let Some(m) = cond_regex_match(self, io, &l, re_raw, nocase) else { return Ok(None) };
                            m
                        }
                    }
                    "<" => l < self.expand_nosplit(b, io)?,
                    ">" => l > self.expand_nosplit(b, io)?,
                    _ => {
                        let r = self.expand_nosplit(b, io)?;
                        if matches!(op.as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge") {
                            // operands that are already plain decimal numbers skip the arithmetic evaluator
                            let Some(li) = self.cond_arith(&l, io)? else { return Ok(Some(false)) };
                            let Some(ri) = self.cond_arith(&r, io)? else { return Ok(Some(false)) };
                            match op.as_str() {
                                "-eq" => li == ri,
                                "-ne" => li != ri,
                                "-lt" => li < ri,
                                "-le" => li <= ri,
                                "-gt" => li > ri,
                                _ => li >= ri,
                            }
                        } else {
                            match builtins::test_binary(self, op, &l, &r) {
                                Some(b) => b,
                                None => return Ok(None),
                            }
                        }
                    }
                }
            }
        }))
    }

    /// `[[ -v NAME ]]` / `test -v NAME`. Like bash, an element's subscript is arithmetic on
    /// its text (no `$` expansion; an associative array's key is the text): an arithmetic error
    /// is printed and ends the script with status 1, an index before the first element prints
    /// "NAME: bad array subscript" and is false. No default index is ever substituted.
    pub fn var_test_set(&mut self, v: &str, io: &Io) -> R<bool> {
        if !v.contains('[') {
            return Ok(self.is_set(v));
        }
        let (name, key) = match crate::expand::split_subscripted(v) {
            Some(x) => x,
            None => return Ok(false),
        };
        let val = match self.lookup(name) {
            Some(x) if !x.unset => &x.val,
            _ => return Ok(false),
        };
        if matches!(val, Value::Assoc(_)) {
            if !self.opts.misc_shopt.iter().any(|x| x == "assoc_expand_once")
                && key.contains(['$', '\\', '\'', '"', '`'])
            {
                if let Ok(w) = crate::parser::parse_subscript(key) {
                    if crate::expand::inert_parts(&w.parts) {
                        let k = self.expand_nosplit(&w, io)?;
                        return Ok(matches!(self.lookup(name).filter(|x| !x.unset).map(|x| &x.val), Some(Value::Assoc(m)) if m.contains_key(&k)));
                    }
                }
            }
            return Ok(matches!(val, Value::Assoc(m) if m.contains_key(key)));
        }
        match key {
            "" => return Ok(false),
            "@" | "*" => {
                return Ok(match val {
                    Value::Arr(m) => !m.is_empty(),
                    _ => true,
                })
            }
            _ => {}
        }
        let idx = match crate::arith::eval(key, self) {
            Ok(i) => i,
            Err(e) => {
                self.errmsg(io, &e);
                if crate::arith::is_unbound(&e) {
                    return Err(Flow::Exit(self.fatal_status()));
                }
                return Err(Flow::Exit(1));
            }
        };
        // Evaluating an index can change the array. Reborrow instead of cloning
        // every element before evaluation. Only negative indices need the end.
        let Some(val) = self.lookup(name).filter(|v| !v.unset).map(|v| &v.val) else { return Ok(false); };
        let i = match val {
            Value::Arr(m) if idx < 0 => m.keys().next_back().map_or(0, |k| *k as i64 + 1) + idx,
            _ => idx,
        };
        if i < 0 {
            self.errf(io, format_args!("{}: bad array subscript", name));
            return Ok(false);
        }
        Ok(match val {
            Value::Arr(m) => m.contains_key(&(i as usize)),
            _ => i == 0,
        })
    }

    // ------------------------------------------------------- simple commands

    #[cold]
    #[inline(never)]
    fn maybe_debug_cmd(&mut self, cmd_src: impl FnOnce() -> String, io: &mut Io) -> R<Option<Result<bool, Flow>>> {
        if !self.in_trap && self.traps.contains_key("DEBUG") {
            self.rare.get_or_insert_with(Default::default).bash_command = cmd_src();
            match self.run_trap("DEBUG", io) {
                Ok(rc) => {
                    if self.opts.extdebug() && rc != 0 {
                        if rc == 2 && (self.func_depth > 0 || self.source_depth > 0) {
                            return Err(Flow::Return(0));
                        }
                        return Ok(Some(Ok(true)));
                    }
                }
                Err(f @ (Flow::Break(_) | Flow::Continue(_))) => {
                    return Ok(Some(Err(f)));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    #[cold]
    #[inline(never)]
    fn maybe_debug_simple(&mut self, sc: &SimpleCmd, io: &mut Io) -> R<Option<Result<bool, Flow>>> {
        self.maybe_debug_cmd(|| crate::jobs::simple_cmd_src(sc), io)
    }

    fn run_simple(&mut self, sc: &SimpleCmd, io: &mut Io) -> R<i32> {
        self.line = sc.line;
        let defer_flow = if !self.traps.is_empty() {
            match self.maybe_debug_simple(sc, io)? {
                Some(Ok(true)) => return Ok(0),
                Some(Err(f)) => Some(f),
                _ => None,
            }
        } else {
            None
        };
        let r = self.run_simple_inner(sc, io);
        if let Some(f) = defer_flow {
            if r.is_ok() {
                return Err(f);
            }
        }
        r
    }

    fn run_assign_only(&mut self, sc: &SimpleCmd, io: &mut Io) -> R<i32> {
        // assignments only (+ redirections). `$?` inside still reads the previous status.
        if !sc.assigns.is_empty() {
            self.last_arg.clear();
        }
        let subs_before = self.cmdsubs;
        let mut st = 0;
        for a in &sc.assigns {
            if let Err(e) = self.do_assign(a, io, false)? {
                self.errmsg(io, &e);
                if crate::arith::is_unbound(&e) {
                    return Err(Flow::Exit(self.fatal_status()));
                }
                if crate::arith::is_expr_err(&e) {
                    return Err(Flow::IntArith(1));
                }
                if e.contains("readonly") || e.ends_with(": bad array subscript") || e.ends_with(": circular name reference") {
                    return Err(Flow::CmdAbort(1));
                }
                st = 1;
            }
        }
        if st == 0 && self.cmdsubs != subs_before {
            st = self.status;
        }
        if !sc.redirs.is_empty() {
            let redir_mark = match self.apply_temp_redirs(&sc.redirs, io) {
                Ok(m) => m,
                Err(e) => return self.redir_errmsg(io, e),
            };
            self.restore_temp_redirs(redir_mark, io);
        }
        if self.opts.xtrace && !sc.assigns.is_empty() {
            let mut t = String::new();
            for a in &sc.assigns {
                if !t.is_empty() { t.push(' '); }
                t.push_str(&a.name);
                t.push('=');
                if let Some(v) = self.get_str(&a.name) {
                    t.push_str(&quote_for_trace(&v));
                }
            }
            self.trace(io, &t);
        }
        Ok(st)
    }

    /// Outlined zero-allocation fast path for `printf -v VAR [--] FMT args...` with plain literals,
    /// scalar variables, `"pre$var"`, and pure `$((...))` expressions.
    #[inline(never)]
    fn try_fast_printf_v(&mut self, sc: &SimpleCmd, io: &mut Io) -> R<Option<i32>> {
        let vname = match sc.words[2].parts.as_slice() {
            [WordPart::SQ(v)] => v.as_str(),
            [WordPart::Lit(v)] if v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => v.as_str(),
            _ => return Ok(None),
        };
        let (fmt_idx, allow_dash_fmt) = match sc.words[3].parts.as_slice() {
            [WordPart::Lit(s)] if s == "--" && sc.words.len() >= 5 => (4usize, true),
            _ => (3usize, false),
        };
        let fmt_s: &str = match sc.words[fmt_idx].parts.as_slice() {
            [WordPart::Lit(f)]
                if (allow_dash_fmt || !f.starts_with('-'))
                    && !f.as_bytes().iter().any(|&b| matches!(b, b'{' | b'*' | b'?' | b'[')) =>
            {
                f.as_str()
            }
            [WordPart::SQ(f)] if allow_dash_fmt || !f.starts_with('-') => f.as_str(),
            [WordPart::DQ(parts)] => match parts.as_slice() {
                [] => "",
                [WordPart::SQ(f)] | [WordPart::Lit(f)] if allow_dash_fmt || !f.starts_with('-') => f.as_str(),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let arg_words = &sc.words[fmt_idx + 1..];
        if arg_words.len() > 8 {
            return Ok(None);
        }
        let mut stack_buf = [0u8; 512];
        let mut stack_pos = 0usize;
        let mut arg_ranges = [(0usize, 0usize); 8];
        let mut is_stack = [false; 8];
        let mut borrowed = [""; 8];
        let nargs = arg_words.len();
        let mut default_ifs_cache: Option<bool> = None;
        let mut ok = true;
        for (idx, w) in arg_words.iter().enumerate() {
            let (simple_param, quoted): (Option<&str>, bool) = match w.parts.as_slice() {
                [WordPart::Param(pe)]
                    if matches!(pe.sub, Subscript::None) && matches!(pe.op, ParamOp::Plain) =>
                {
                    (Some(pe.name.as_str()), false)
                }
                [WordPart::DQ(inner)] => match inner.as_slice() {
                    [WordPart::Param(pe)]
                        if matches!(pe.sub, Subscript::None) && matches!(pe.op, ParamOp::Plain) =>
                    {
                        (Some(pe.name.as_str()), true)
                    }
                    _ => (None, true),
                },
                _ => (None, false),
            };
            if let Some(pn) = simple_param {
                let ifs_ok = quoted || *default_ifs_cache.get_or_insert_with(|| self.ifs_str() == " \t\n");
                if !self.has_nref && !may_be_special_read(pn) && ifs_ok {
                    match self.lookup(pn) {
                        Some(Var { val: Value::Int(nv), unset: false, .. }) if stack_pos + 24 <= stack_buf.len() => {
                            let len = fmt_i64_bytes(*nv, &mut stack_buf[stack_pos..]);
                            arg_ranges[idx] = (stack_pos, stack_pos + len);
                            stack_pos += len;
                            is_stack[idx] = true;
                            continue;
                        }
                        Some(Var { val: Value::Str(sv), unset: false, .. })
                            if stack_pos + sv.len() <= stack_buf.len()
                                && (quoted
                                    || (!sv.is_empty()
                                        && !sv.as_bytes().iter().any(|&b| {
                                            matches!(b, b' ' | b'\t' | b'\n' | b'*' | b'?' | b'[' | b'(')
                                        }))) =>
                        {
                            let len = sv.len();
                            stack_buf[stack_pos..stack_pos + len].copy_from_slice(sv.as_bytes());
                            arg_ranges[idx] = (stack_pos, stack_pos + len);
                            stack_pos += len;
                            is_stack[idx] = true;
                            continue;
                        }
                        _ => {}
                    }
                }
                ok = false;
                break;
            }
            match w.parts.as_slice() {
                [] => {
                    borrowed[idx] = "";
                }
                [WordPart::Lit(s)] if !s.as_bytes().iter().any(|&b| matches!(b, b'{' | b'*' | b'?' | b'[')) => {
                    borrowed[idx] = s.as_str();
                }
                [WordPart::SQ(s)] => {
                    borrowed[idx] = s.as_str();
                }
                [WordPart::Arith(aw)] => {
                    let ifs_ok = *default_ifs_cache.get_or_insert_with(|| self.ifs_str() == " \t\n");
                    if !self.has_nref && ifs_ok && stack_pos + 24 <= stack_buf.len() {
                        if let [WordPart::Lit(t)] = aw.parts.as_slice() {
                            if !t.contains('=') && !t.contains("++") && !t.contains("--") && !t.contains('[') {
                                if let Ok(n) = crate::arith::eval_cmd(t, self) {
                                    let len = fmt_i64_bytes(n, &mut stack_buf[stack_pos..]);
                                    arg_ranges[idx] = (stack_pos, stack_pos + len);
                                    stack_pos += len;
                                    is_stack[idx] = true;
                                    continue;
                                }
                            }
                        }
                    }
                    ok = false;
                    break;
                }
                [WordPart::DQ(inner)] => match inner.as_slice() {
                    [] => borrowed[idx] = "",
                    [WordPart::SQ(s)] | [WordPart::Lit(s)] => borrowed[idx] = s.as_str(),
                    [WordPart::Lit(pre) | WordPart::SQ(pre), WordPart::Param(pe)]
                        if !self.has_nref
                            && matches!(pe.sub, Subscript::None)
                            && matches!(pe.op, ParamOp::Plain)
                            && !may_be_special_read(&pe.name) =>
                    {
                        match self.lookup(&pe.name) {
                            Some(Var { val: Value::Int(nv), unset: false, .. })
                                if stack_pos + pre.len() + 24 <= stack_buf.len() =>
                            {
                                let start = stack_pos;
                                stack_buf[stack_pos..stack_pos + pre.len()].copy_from_slice(pre.as_bytes());
                                stack_pos += pre.len();
                                let nlen = fmt_i64_bytes(*nv, &mut stack_buf[stack_pos..]);
                                stack_pos += nlen;
                                arg_ranges[idx] = (start, stack_pos);
                                is_stack[idx] = true;
                            }
                            Some(Var { val: Value::Str(sv), unset: false, .. })
                                if stack_pos + pre.len() + sv.len() <= stack_buf.len() =>
                            {
                                let start = stack_pos;
                                stack_buf[stack_pos..stack_pos + pre.len()].copy_from_slice(pre.as_bytes());
                                stack_pos += pre.len();
                                stack_buf[stack_pos..stack_pos + sv.len()].copy_from_slice(sv.as_bytes());
                                stack_pos += sv.len();
                                arg_ranges[idx] = (start, stack_pos);
                                is_stack[idx] = true;
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    [WordPart::Arith(aw)] if !self.has_nref && stack_pos + 24 <= stack_buf.len() => {
                        if let [WordPart::Lit(t)] = aw.parts.as_slice() {
                            if !t.contains('=') && !t.contains("++") && !t.contains("--") && !t.contains('[') {
                                if let Ok(n) = crate::arith::eval_cmd(t, self) {
                                    let len = fmt_i64_bytes(n, &mut stack_buf[stack_pos..]);
                                    arg_ranges[idx] = (stack_pos, stack_pos + len);
                                    stack_pos += len;
                                    is_stack[idx] = true;
                                    continue;
                                }
                            }
                        }
                        ok = false;
                        break;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                },
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut slices = [""; 8];
            for idx in 0..nargs {
                slices[idx] = if is_stack[idx] {
                    let (s, e) = arg_ranges[idx];
                    std::str::from_utf8(&stack_buf[s..e]).unwrap()
                } else {
                    borrowed[idx]
                };
            }
            if builtins::printf_v_fast(self, vname, fmt_s, &slices[..nargs]) {
                self.last_arg.clear();
                self.last_arg.push_str(if nargs > 0 { slices[nargs - 1] } else { fmt_s });
                self.after_builtin(io)?;
                return Ok(Some(0));
            }
        }
        Ok(None)
    }

    fn run_simple_inner(&mut self, sc: &SimpleCmd, io: &mut Io) -> R<i32> {
        if sc.words.is_empty() {
            return self.run_assign_only(sc, io);
        }
        if !sc.decl_assigns.is_empty() {
            // perf: `local a=$1 b=x` inside a function (plain scalar assignments only, no options,
            // no redirections) - the same steps `declare` takes, without building its argument list.
            if matches!(sc.words[0].parts.as_slice(), [WordPart::Lit(t)] if t == "local")
                && self.func_depth > 0
                && sc.redirs.is_empty()
                && !self.opts.xtrace
                && sc.decl_assigns.len() + 1 == sc.words.len()
                && sc.decl_assigns.iter().all(|(_, a)| a.index.is_none() && matches!(a.value, AssignValue::Scalar(_)))
                && !self.funcs.contains_key("local")
            {
                let mut st = 0;
                let inherit = !self.opts.misc_shopt.is_empty()
                    && self.opts.misc_shopt.iter().any(|x| x == "localvar_inherit");
                let top_idx = self.locals.len() - 1;
                for (_, a) in &sc.decl_assigns {
                    if !inherit
                        && !self.has_nref
                        && !self.opts.allexport
                        && !a.append
                        && a.name != "OPTIND"
                        && a.name != "FUNCNEST"
                        && !self.locals[top_idx].as_ref().is_some_and(|f| f.contains_key(&a.name))
                        && !self.globals.contains_key(&a.name)
                        && !self.locals[..top_idx].iter().flatten().any(|f| f.contains_key(&a.name))
                    {
                        if let AssignValue::Scalar(w) = &a.value {
                            let val_opt = match w.parts.as_slice() {
                                [WordPart::Param(pe)]
                                    if matches!(pe.sub, Subscript::None)
                                        && matches!(pe.op, ParamOp::Plain)
                                        && pe.name.len() == 1
                                        && matches!(pe.name.as_bytes()[0], b'1'..=b'9') =>
                                {
                                    let idx = (pe.name.as_bytes()[0] - b'1') as usize;
                                    match self.pos.get(idx) {
                                        Some(s) => Some(s.clone()),
                                        None if !self.opts.nounset => Some(String::new()),
                                        None => None,
                                    }
                                }
                                _ => None,
                            };
                            let val = match val_opt {
                                Some(v) => v,
                                None => self.expand_nosplit(w, io)?,
                            };
                            let top = self.locals[top_idx].get_or_insert_with(|| {
                                FRAME_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default()
                            });
                            top.insert(a.name.clone(), Var::new(val));
                            continue;
                        }
                    }
                    self.declare_local_inherit(&a.name, inherit);
                    if self.lookup(&a.name).map_or(false, |v| v.readonly) {
                        self.errf(io, format_args!("{}: readonly variable", a.name));
                        st = 1;
                        continue;
                    }
                    if let Err(e) = self.do_assign(a, io, false)? {
                        if crate::arith::is_expr_err(&e) {
                            self.errf(io, format_args!("local: {}", e));
                            return Err(Flow::IntArith(1));
                        }
                        self.errmsg(io, &e);
                        if crate::arith::is_unbound(&e) {
                            return Err(Flow::Exit(self.fatal_status()));
                        }
                        st = 1;
                    }
                }
                return Ok(st);
            }
            let first = self.expand_words(&sc.words[..1], io)?;
            if let Some(name) = first.first().cloned() {
                if matches!(name.as_str(), "local" | "declare" | "typeset" | "export" | "readonly") && !self.funcs.contains_key(&name) {
                    let mut dargs = vec![];
                    for (i, w) in sc.words.iter().enumerate().skip(1) {
                        if let Some((_, a)) = sc.decl_assigns.iter().find(|(j, _)| *j == i) {
                            dargs.push(builtins::DeclArg::Assign(a));
                        } else {
                            for s in self.expand_words(std::slice::from_ref(w), io)? {
                                dargs.push(builtins::DeclArg::Word(s));
                            }
                        }
                    }
                    if self.opts.xtrace {
                        self.trace(io, &format!("{} ...", name));
                    }
                    let temps = self.eval_prefix_assigns(&sc.assigns, io)?;
                    let redir_mark = match self.apply_temp_redirs(&sc.redirs, io) {
                        Ok(m) => m,
                        Err(e) => {
                            let st = self.redir_errmsg(io, e)?;
                            return if self.opts.posix && builtins::is_special_builtin(&name) {
                                Err(Flow::Exit(st))
                            } else {
                                Ok(st)
                            };
                        }
                    };
                    let r = if self.opts.posix && builtins::is_special_builtin(&name) {
                        let mut err_res = None;
                        for (k, v) in temps {
                            if let Err(e) = self.set_var(&k, v) {
                                self.errmsg(io, &e);
                                err_res = Some(Err(Flow::Exit(1)));
                                break;
                            }
                        }
                        match err_res {
                            Some(e) => e,
                            None => builtins::declare(self, &name, dargs, io),
                        }
                    } else {
                        self.with_temps(temps, |s| builtins::declare(s, &name, dargs, io))
                    };
                    self.restore_temp_redirs(redir_mark, io);
                    return r;
                }
            }
        }
        if sc.decl_assigns.is_empty()
            && sc.redirs.is_empty()
            && !self.opts.xtrace
            && !self.has_nref
            && !sc.words.is_empty()
            && sc.words.len() <= 16
            && matches!(sc.words[0].parts.as_slice(), [WordPart::Lit(t)] if t == "read")
            && (self.funcs.is_empty() || !self.funcs.contains_key("read"))
            && sc.assigns.len() <= 1
        {
            let plain_ifs: Option<Option<&str>> = if sc.assigns.is_empty() {
                Some(None)
            } else {
                let a = &sc.assigns[0];
                if a.name == "IFS"
                    && a.index.is_none()
                    && !a.append
                    && !self.lookup("IFS").is_some_and(|v| v.readonly)
                {
                    match &a.value {
                        AssignValue::Scalar(w) => match w.parts.as_slice() {
                            [] => Some(Some("")),
                            [WordPart::Lit(s)] | [WordPart::SQ(s)] => Some(Some(s.as_str())),
                            _ => None,
                        },
                        _ => None,
                    }
                } else {
                    None
                }
            };
            if let Some(ifs_ovr) = plain_ifs {
                let mut args_buf = [""; 15];
                let mut ok = true;
                let n = sc.words.len() - 1;
                for (i, w) in sc.words[1..].iter().enumerate() {
                    let s = match w.parts.as_slice() {
                        [] => "",
                        [WordPart::Lit(s)] | [WordPart::SQ(s)] => s.as_str(),
                        _ => {
                            ok = false;
                            break;
                        }
                    };
                    if ifs_ovr.is_some() && (s == "IFS" || s.starts_with("IFS[")) {
                        ok = false;
                        break;
                    }
                    args_buf[i] = s;
                }
                if ok {
                    self.last_arg.clear();
                    self.last_arg.push_str(if n > 0 { args_buf[n - 1] } else { "read" });
                    let r = builtins::read_fast(self, &args_buf[..n], ifs_ovr, io);
                    self.after_builtin(io)?;
                    return r;
                }
            }
        }
        if sc.assigns.is_empty() && sc.redirs.is_empty() && !self.opts.xtrace {
            // Fast path for no-op `:` / `true` / `false` (zero argv Vec allocation in loops).
            if sc.words.len() == 1 {
                if let [WordPart::Lit(cmd)] = sc.words[0].parts.as_slice() {
                    if (cmd == ":" || cmd == "true" || cmd == "false")
                        && (self.funcs.is_empty() || !self.funcs.contains_key(cmd.as_str()))
                    {
                        self.last_arg.clear();
                        self.last_arg.push_str(cmd);
                        return Ok(if cmd == "false" { 1 } else { 0 });
                    }
                }
            }
            // Zero-allocation fast path for common `[ LHS OP RHS ]` / `test LHS OP RHS` integer/string checks.
            if !self.has_nref && sc.words.len() >= 3 && sc.words.len() <= 5 {
                if let [WordPart::Lit(cmd)] = sc.words[0].parts.as_slice() {
                    let is_bracket = cmd == "[";
                    if (is_bracket || cmd == "test")
                        && (self.funcs.is_empty() || !self.funcs.contains_key(cmd.as_str()))
                        && (!is_bracket || matches!(sc.words.last().unwrap().parts.as_slice(), [WordPart::Lit(t)] if t == "]"))
                    {
                        let targs = if is_bracket {
                            &sc.words[1..sc.words.len() - 1]
                        } else {
                            &sc.words[1..]
                        };
                        let default_ifs = self.ifs_str() == " \t\n";
                        if targs.len() == 3 {
                            if let [WordPart::Lit(op)] = targs[1].parts.as_slice() {
                                if matches!(op.as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge") {
                                    if let (Some(li), Some(ri)) = (
                                        self.try_word_as_i64(&targs[0], default_ifs),
                                        self.try_word_as_i64(&targs[2], default_ifs),
                                    ) {
                                        let ok = match op.as_str() {
                                            "-eq" => li == ri,
                                            "-ne" => li != ri,
                                            "-lt" => li < ri,
                                            "-le" => li <= ri,
                                            "-gt" => li > ri,
                                            _ => li >= ri,
                                        };
                                        self.last_arg.clear();
                                        if is_bracket {
                                            self.last_arg.push(']');
                                        } else {
                                            let mut b = [0u8; 24];
                                            let mut mag = ri.unsigned_abs();
                                            let mut pos = 24;
                                            if mag == 0 {
                                                pos -= 1;
                                                b[pos] = b'0';
                                            } else {
                                                while mag > 0 {
                                                    pos -= 1;
                                                    b[pos] = b'0' + (mag % 10) as u8;
                                                    mag /= 10;
                                                }
                                            }
                                            if ri < 0 {
                                                pos -= 1;
                                                b[pos] = b'-';
                                            }
                                            self.last_arg.push_str(std::str::from_utf8(&b[pos..]).unwrap());
                                        }
                                        return Ok(if ok { 0 } else { 1 });
                                    }
                                }
                            }
                        } else if targs.len() == 2 {
                            if let [WordPart::Lit(op)] = targs[0].parts.as_slice() {
                                if op == "-z" || op == "-n" {
                                    let empty_opt: Option<(bool, Option<&str>)> = match targs[1].parts.as_slice() {
                                        [WordPart::DQ(inner)] => match inner.as_slice() {
                                            [] => Some((true, Some(""))),
                                            [WordPart::SQ(s)] | [WordPart::Lit(s)] => Some((s.is_empty(), Some(s.as_str()))),
                                            [WordPart::Param(pe)]
                                                if matches!(pe.sub, Subscript::None)
                                                    && matches!(pe.op, ParamOp::Plain)
                                                    && !may_be_special_read(&pe.name) =>
                                            {
                                                match self.lookup_raw(&pe.name) {
                                                    Some(Var { val: Value::Str(s), unset: false, .. }) => {
                                                        Some((s.is_empty(), if is_bracket { None } else { Some(s.as_str()) }))
                                                    }
                                                    Some(Var { val: Value::Int(_), unset: false, .. }) if is_bracket => {
                                                        Some((false, None))
                                                    }
                                                    _ => None,
                                                }
                                            }
                                            _ => None,
                                        },
                                        _ => None,
                                    };
                                    if let Some((is_emp, last_s)) = empty_opt {
                                        let ok = if op == "-z" { is_emp } else { !is_emp };
                                        let last_copy = last_s.map(|s| s.to_owned());
                                        self.last_arg.clear();
                                        if is_bracket {
                                            self.last_arg.push(']');
                                        } else if let Some(ls) = last_copy {
                                            self.last_arg.push_str(&ls);
                                        }
                                        return Ok(if ok { 0 } else { 1 });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            // Outlined zero-allocation fast path for `printf -v VAR [--] FMT args...`.
            if sc.words.len() >= 4
                && sc.words.len() <= 13
                && matches!(sc.words[0].parts.as_slice(), [WordPart::Lit(c)] if c == "printf")
                && matches!(sc.words[1].parts.as_slice(), [WordPart::Lit(f)] if f == "-v")
                && (self.funcs.is_empty() || !self.funcs.contains_key("printf"))
            {
                if let Some(st) = self.try_fast_printf_v(sc, io)? {
                    return Ok(st);
                }
            }
        }
        // Fast function-call path: avoids allocating argv[0] (the function name) and double-cloning argv[1..].
        if !self.funcs.is_empty()
            && sc.assigns.is_empty()
            && sc.redirs.is_empty()
            && sc.decl_assigns.is_empty()
            && !self.opts.xtrace
        {
            if let Some([WordPart::Lit(fname)]) = sc.words.first().map(|w| w.parts.as_slice()) {
                if !fname.as_bytes().iter().any(|&b| matches!(b, b'{' | b'*' | b'?' | b'[' | b'~')) {
                    if let Some(entry) = self.funcs.get(fname).cloned() {
                        let mut pos = POS_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
                        if sc.words.len() == 2 && !self.has_nref {
                            let mut fast_pushed = false;
                            let (pe_opt, quoted) = match sc.words[1].parts.as_slice() {
                                [WordPart::Param(pe)] => (Some(pe), false),
                                [WordPart::DQ(inner)] => match inner.as_slice() {
                                    [WordPart::Param(pe)] => (Some(pe), true),
                                    _ => (None, true),
                                },
                                _ => (None, false),
                            };
                            if let Some(pe) = pe_opt {
                                if matches!(pe.sub, Subscript::None)
                                    && matches!(pe.op, ParamOp::Plain)
                                    && !may_be_special_read(&pe.name)
                                    && (quoted || self.ifs_str() == " \t\n")
                                {
                                    if let Some(Var { val: Value::Int(n), unset: false, .. }) = self.lookup(&pe.name) {
                                        let mut nb = [0u8; 24];
                                        let len = fmt_i64_bytes(*n, &mut nb);
                                        let ns = std::str::from_utf8(&nb[..len]).unwrap();
                                        if let Some(first) = pos.first_mut() {
                                            first.clear();
                                            first.push_str(ns);
                                            pos.truncate(1);
                                        } else {
                                            pos.push(ns.to_owned());
                                        }
                                        fast_pushed = true;
                                    }
                                }
                            }
                            if !fast_pushed {
                                pos.clear();
                                self.expand_words_into(&sc.words[1..], io, &mut pos)?;
                            }
                        } else if sc.words.len() > 1 {
                            pos.clear();
                            self.expand_words_into(&sc.words[1..], io, &mut pos)?;
                        } else {
                            pos.clear();
                        }
                        self.last_arg.clear();
                        self.last_arg.push_str(pos.last().map_or(fname.as_str(), String::as_str));
                        return self.call_function_owned(fname, entry, pos, io);
                    }
                }
            }
        }
        let mut argv = self.expand_words(&sc.words, io)?;
        if argv.is_empty() {
            return self.run_assign_only(sc, io);
        }
        if self.opts.xtrace {
            let mut t = String::new();
            for a in &argv {
                if !t.is_empty() { t.push(' '); }
                t.push_str(&quote_for_trace(a));
            }
            self.trace(io, &t);
        }
        let name: &str = &argv[0];
        // reuse the buffer instead of a new String per command
        self.last_arg.clear();
        self.last_arg.push_str(argv.last().map_or("", |s| s.as_str()));
        // temporary assignments (evaluated left-to-right so `K=1 M=$K cmd` sees `K=1`)
        let temps = self.eval_prefix_assigns(&sc.assigns, io)?;
        let func_entry = if self.funcs.is_empty() { None } else { self.funcs.get(name).cloned() };
        let unix_bin_bi: Option<String> = if func_entry.is_none() && path::IS_WIN {
            win_unix_bin_cmd(&path::decode_path(name))
                .filter(|c| {
                    matches!(*c, "echo" | "printf" | "true" | "false" | "pwd" | "test" | "[" | "kill")
                        && self.is_builtin_enabled(c)
                        && find_exe_variant(&path::resolve(&self.cwd, name), self).is_none()
                })
                .map(str::to_string)
        } else {
            None
        };
        let is_bi = func_entry.is_none() && (self.is_builtin_enabled(name) || unix_bin_bi.is_some());
        // Zero-syscall fast path for `read ... <<< ...` / `read ... << ...` on fd 0
        // (avoids creating an OS pipe + kernel ReadFile/WriteFile round-trip on every loop iteration).
        if is_bi
            && name == "read"
            && sc.redirs.len() == 1
            && matches!(sc.redirs[0].op, RedirOp::HereString | RedirOp::HereDoc)
            && sc.redirs[0].fd.unwrap_or(0) == 0
            && sc.redirs[0].fd_var.is_none()
            && !argv[1..].iter().any(|a| a.starts_with('-') && a.len() > 1 && (a.contains('u') || a.contains('t')))
        {
            let r = &sc.redirs[0];
            let text = if r.op == RedirOp::HereDoc {
                let w = r.heredoc.as_ref().and_then(|s| s.get().cloned()).unwrap_or(Word { parts: vec![] });
                self.expand_heredoc(&w, io)?
            } else {
                let mut s = self.expand_nosplit(&r.target, io)?;
                if let Some(z) = s.find('\0') {
                    s.truncate(z);
                }
                s.push('\n');
                s
            };
            let bytes = decode_raw_bytes(&text);
            let res = self.with_temps(temps, |s| builtins::read_from_slice(s, &argv[1..], &bytes, io));
            self.after_builtin(io)?;
            return res;
        }
        let exec_idx = self.exec_invocation_index(&argv, unix_bin_bi.as_deref());
        let is_posix_special = self.opts.posix
            && is_bi
            && builtins::is_special_builtin(unix_bin_bi.as_deref().unwrap_or(name));
        if func_entry.is_none() && !is_bi && !sc.redirs.is_empty() && redirs_may_mutate(&sc.redirs) {
            let mut io2 = match self.subshell_clone().apply_redirs(&sc.redirs, io) {
                Ok(x) => x,
                Err(e) => return self.redir_errmsg(io, e),
            };
            return self.run_applet_or_external(&mut argv, &temps, &mut io2);
        }
        let redir_mark = match self.apply_temp_redirs(&sc.redirs, io) {
            Ok(m) => m,
            Err(e) => {
                let st = self.redir_errmsg(io, e)?;
                return if is_posix_special { Err(Flow::Exit(st)) } else { Ok(st) };
            }
        };
        if let Some(entry) = func_entry {
            let r = self.with_temps(temps, |s| s.call_function(name, entry, &argv, io));
            self.restore_temp_redirs(redir_mark, io);
            return r;
        }
        if is_bi {
            if let Some(bi_name) = unix_bin_bi {
                argv[0] = bi_name;
            }
            let name = argv[0].as_str();
            if !builtins::keeps_read_window(name) {
                builtins::note_other_reader();
            }
            if let Some(eidx) = exec_idx {
                if eidx == 0 && self.opts.posix {
                    for (k, v) in &temps {
                        if let Err(e) = self.set_var(k, v.clone()) {
                            self.errmsg(io, &e);
                            self.restore_temp_redirs(redir_mark, io);
                            return Err(Flow::Exit(1));
                        }
                    }
                }
                let r = self.exec_builtin(&argv[eidx..], temps, io, Some(redir_mark));
                self.restore_temp_redirs(redir_mark, io);
                return r;
            }
            let r = if self.opts.posix && builtins::is_special_builtin(name) {
                let mut err_res = None;
                for (k, v) in temps {
                    if let Err(e) = self.set_var(&k, v) {
                        self.errmsg(io, &e);
                        err_res = Some(Err(Flow::Exit(1)));
                        break;
                    }
                }
                match err_res {
                    Some(e) => e,
                    None => builtins::run(self, &argv, io),
                }
            } else {
                self.with_temps(temps, |s| builtins::run(s, &argv, io))
            };
            self.restore_temp_redirs(redir_mark, io);
            self.after_builtin(io)?;
            return r;
        }
        let r = self.run_applet_or_external(&mut argv, &temps, io);
        self.restore_temp_redirs(redir_mark, io);
        r
    }

    fn run_applet_or_external(&mut self, argv: &mut [String], temps: &[(String, String)], io: &mut Io) -> R<i32> {
        let name = argv[0].as_str();
        // anything from here on (applets, child processes) may read our files: `read`'s window goes
        builtins::note_other_reader();
        // `head -c 16 /dev/urandom` with an applet on Windows (no /dev there): the device file
        // argument becomes `-` and stdin a pipe fed with zeros / random bytes
        let resolved_applet_name: Option<String> = {
            let name_dec = path::decode_path(name);
            let cand = if applets::has(name) {
                Some(name)
            } else {
                win_unix_bin_cmd(&name_dec).filter(|c| applets::has(c))
            };
            if let Some(c) = cand {
                if matches!(self.resolve_command_with_path(name, temp_path(temps)), Resolved::Applet) {
                    Some(c.to_string())
                } else {
                    None
                }
            } else {
                None
            }
        };
        let applet = resolved_applet_name.is_some();
        if let Some(ref an) = resolved_applet_name {
            if argv[0] != *an {
                argv[0] = an.clone();
            }
        }
        let mut saved_dev0: Option<Option<Fd>> = None;
        if applet && dev_special_enabled() {
            // Only a single device with no explicit stdin operand can use the pipe.
            let mut devices = argv.iter().enumerate().skip(1)
                .filter_map(|(i, a)| dev_kind(a).map(|random| (i, random)));
            if let Some((i, random)) = devices.next() {
                if devices.next().is_none() && !argv[1..].iter().any(|a| a == "-") {
                    if let Some(f) = dev_pipe(random) {
                        saved_dev0 = Some(io.fds[0].replace(f));
                        argv[i] = "-".into();
                    }
                }
            }
        }
        let name = argv[0].as_str();
        let res = if applet && name == "timeout" {
            Ok(crate::timeout::run(self, argv, temps, io))
        } else if applet && crate::fast::enabled()
            && temps.iter().all(|(k, _)| {
                k.starts_with("LC_")
                    || k == "LANG"
                    || (matches!(name, "date" | "touch" | "ls") && k == "TZ")
                    || (name == "du" && matches!(k.as_str(), "DU_BLOCK_SIZE" | "BLOCK_SIZE" | "BLOCKSIZE"))
                    || (matches!(name, "cp" | "mv") && matches!(k.as_str(), "SIMPLE_BACKUP_SUFFIX" | "VERSION_CONTROL"))
                    || (matches!(name, "ls" | "basename" | "dirname") && k == "POSIXLY_CORRECT")
            })
        {
            flush_out();
            match crate::fast::try_run(self, argv, temps, io) {
                Some(st) => Ok(st),
                None => self.run_external(argv, temps, io),
            }
        } else {
            self.run_external(argv, temps, io)
        };
        if let Some(orig0) = saved_dev0 {
            io.fds[0] = orig0;
        }
        res
    }

    /// If `argv` invokes the `exec` builtin directly or through `command [-p]* [--] ...`,
    /// returns the index of `"exec"` in `argv`. Returns `None` if shadowed by a function,
    /// disabled, or called via `command -v`/`-V` or invalid options.
    fn exec_invocation_index(&self, argv: &[String], unix_bin_bi: Option<&str>) -> Option<usize> {
        if argv.is_empty() {
            return None;
        }
        let name0 = unix_bin_bi.unwrap_or(argv[0].as_str());
        if name0 == "exec" {
            return if !self.funcs.contains_key("exec") && self.is_builtin_enabled("exec") {
                Some(0)
            } else {
                None
            };
        }
        if name0 != "command" || self.funcs.contains_key("command") || !self.is_builtin_enabled("command") {
            return None;
        }
        let mut i = 0usize;
        while i < argv.len() && argv[i] == "command" && self.is_builtin_enabled("command") {
            i += 1;
            while i < argv.len() && argv[i].starts_with('-') && argv[i].len() > 1 {
                let a = argv[i].as_str();
                if a == "--" {
                    i += 1;
                    break;
                }
                if !a[1..].bytes().all(|b| b == b'p') {
                    return None;
                }
                i += 1;
            }
        }
        if i < argv.len() && argv[i] == "exec" && self.is_builtin_enabled("exec") {
            Some(i)
        } else {
            None
        }
    }

    fn eval_prefix_assigns(&mut self, assigns: &[Assign], io: &Io) -> R<Vec<(String, String)>> {
        if assigns.is_empty() {
            return Ok(vec![]);
        }
        if assigns.len() == 1 {
            let a = &assigns[0];
            let v = match &a.value {
                AssignValue::Scalar(w) => self.expand_nosplit(w, io)?,
                AssignValue::Array(ws) => self.expand_words(ws, io)?.join(" "),
            };
            return Ok(vec![(a.name.clone(), v)]);
        }
        let frame = FRAME_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
        self.locals.push(Some(frame));
        let mut temps = Vec::with_capacity(assigns.len());
        let res: R<()> = (|| {
            for a in assigns {
                let v = match &a.value {
                    AssignValue::Scalar(w) => self.expand_nosplit(w, io)?,
                    AssignValue::Array(ws) => self.expand_words(ws, io)?.join(" "),
                };
                if let Some(Some(f)) = self.locals.last_mut() {
                    let mut var = Var::new(v.clone());
                    var.exported = true;
                    f.insert(a.name.clone(), var);
                }
                temps.push((a.name.clone(), v));
            }
            Ok(())
        })();
        self.release_frame();
        res?;
        Ok(temps)
    }

    pub fn exec_builtin(&mut self, argv: &[String], temps: Vec<(String, String)>, io: &mut Io, persist_mark: Option<usize>) -> R<i32> {
        let mut clear_env = false;
        let mut login_dash = false;
        let mut arg0_override: Option<String> = None;
        let mut idx = 1usize;
        while idx < argv.len() {
            let a = argv[idx].as_str();
            if a == "--" {
                idx += 1;
                break;
            }
            if !a.starts_with('-') || a.len() == 1 {
                break;
            }
            let bs = a.as_bytes();
            let mut k = 1;
            while k < bs.len() {
                match bs[k] {
                    b'c' => clear_env = true,
                    b'l' => login_dash = true,
                    b'a' => {
                        let name = if k + 1 < bs.len() {
                            a[k + 1..].to_string()
                        } else {
                            idx += 1;
                            match argv.get(idx) {
                                Some(s) => s.clone(),
                                None => {
                                    self.errmsg(io, "exec: -a: option requires an argument");
                                    return Ok(2);
                                }
                            }
                        };
                        arg0_override = Some(name);
                        break;
                    }
                    c => {
                        self.errf(io, format_args!("exec: -{}: invalid option", c as char));
                        return Ok(2);
                    }
                }
                k += 1;
            }
            idx += 1;
        }
        let rest = &argv[idx..];
        if rest.is_empty() {
            // Bare `exec` / `command exec`: commit the redirections already applied to `io` by
            // discarding the rollback entries from `persist_mark`, immediately dropping replaced
            // `Arc<File>` handles (so pipes/files close before the next command such as `wait`).
            if let Some(mark) = persist_mark {
                flush_out();
                if let Some(r) = self.rare.as_deref_mut() {
                    r.temp_saved.truncate(mark);
                }
                self.bare_exec_persisted = true;
            }
            return Ok(0);
        }
        if !clear_env && arg0_override.is_none() && !login_dash
            && self.is_builtin_enabled(&rest[0]) && matches!(self.resolve_command(&rest[0]), Resolved::NotFound)
        {
            let st = self.with_temps(temps, |s| builtins::run(s, rest, io))?;
            return Err(Flow::Exit(st));
        }
        let eff_arg0 = match (arg0_override, login_dash) {
            (Some(a0), true) => Some(format!("-{}", a0)),
            (Some(a0), false) => Some(a0),
            (None, true) => Some(format!("-{}", rest[0])),
            (None, false) => None,
        };
        let st = self.run_external_opts(rest, &temps, io, clear_env, eff_arg0.as_deref())?;
        Err(Flow::Exit(st))
    }

    fn with_temps(&mut self, temps: Vec<(String, String)>, f: impl FnOnce(&mut Shell) -> R<i32>) -> R<i32> {
        if temps.is_empty() {
            return f(self);
        }
        let mut frame = FRAME_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
        for (k, v) in temps {
            let mut var = Var::new(v);
            var.exported = true;
            frame.insert(k, var);
        }
        self.locals.push(Some(frame));
        let prev_tf = std::mem::replace(&mut self.temp_frame, true);
        let r = f(self);
        self.temp_frame = prev_tf;
        self.release_frame();
        r
    }

    fn release_frame(&mut self) {
        if let Some(Some(mut f)) = self.locals.pop() {
            if f.capacity() <= 64 {
                f.clear();
                FRAME_POOL.with(|p| {
                    let mut p = p.borrow_mut();
                    if p.len() < 16 { p.push(f); }
                });
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_func_traps(&mut self, entry_functrace: bool, r: &mut R<i32>, io: &mut Io) {
        if !self.in_trap
            && !matches!(r, Err(Flow::Exit(_) | Flow::CmdAbort(_) | Flow::ArithAbort(_) | Flow::IntArith(_)))
            && self.traps.contains_key("RETURN")
        {
            // In Bash, `$?` inside a RETURN trap is the status of the last command executed
            // before `return`, NOT the numeric argument passed to `return N`.
            if let Ok(s) = &*r {
                self.status = *s;
            }
            if let Err(e) = self.run_trap("RETURN", io) { *r = Err(e); }
        }
        if !entry_functrace && !self.opts.functrace {
            self.traps.remove("RETURN");
        }
    }

    #[cold]
    #[inline(never)]
    fn run_func_with_traps(&mut self, body: &Command, io: &mut Io) -> R<i32> {
        let entry_functrace = self.opts.functrace;
        let entry_errtrace = self.opts.errtrace;
        let (saved_debug, saved_return) = if !entry_functrace {
            (
                self.traps.remove("DEBUG").map(|c| (c, self.trap_debug_gen)),
                self.traps.remove("RETURN"),
            )
        } else {
            (None, None)
        };
        let saved_err = if !entry_errtrace {
            self.traps.remove("ERR").map(|c| (c, self.trap_err_gen))
        } else {
            None
        };
        let mut r = if entry_functrace && !self.in_trap && self.traps.contains_key("DEBUG") {
            match self.run_trap("DEBUG", io) {
                Ok(rc) if self.opts.extdebug() && rc != 0 => Ok(0),
                Ok(_) => self.run_command(body, io),
                Err(e) => Err(e),
            }
        } else {
            self.run_command(body, io)
        };
        if !self.traps.is_empty() {
            self.finish_func_traps(entry_functrace, &mut r, io);
        }
        if let Some((old_dbg, gen)) = saved_debug {
            if self.trap_debug_gen == gen {
                self.traps.insert("DEBUG".into(), old_dbg);
            }
        }
        if let Some((old_err, gen)) = saved_err {
            if self.trap_err_gen == gen {
                self.traps.insert("ERR".into(), old_err);
            }
        }
        if let Some(old_ret) = saved_return {
            if !self.opts.functrace {
                self.traps.insert("RETURN".into(), old_ret);
            }
        }
        r
    }

    pub fn call_function(&mut self, name: &str, entry: Arc<FuncEntry>, argv: &[String], io: &mut Io) -> R<i32> {
        let mut pos = POS_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
        let src = &argv[1..];
        let reuse = pos.len().min(src.len());
        for i in 0..reuse {
            pos[i].clear();
            pos[i].push_str(&src[i]);
        }
        if src.len() > reuse {
            pos.extend_from_slice(&src[reuse..]);
        } else {
            pos.truncate(src.len());
        }
        self.call_function_owned(name, entry, pos, io)
    }

    pub fn call_function_owned(&mut self, name: &str, entry: Arc<FuncEntry>, pos: Vec<String>, io: &mut Io) -> R<i32> {
        let user_limit = if self.has_funcnest {
            self.lookup("FUNCNEST").and_then(|v| match &v.val {
                Value::Int(n) if !v.unset => Some(*n as usize).filter(|_| *n > 0),
                Value::Str(s) if !v.unset => s.trim().parse::<usize>().ok().filter(|&n| n > 0),
                _ => v.scalar().and_then(|s| s.trim().parse::<usize>().ok()).filter(|&n| n > 0),
            })
        } else {
            None
        };
        // Hard cap protects both the main stack (8 MiB on Windows GNU) and 2 MiB pipeline/test worker stacks.
        const HARD_MAX_NEST: usize = 200;
        let limit = user_limit.map(|n| n.min(HARD_MAX_NEST)).unwrap_or(HARD_MAX_NEST);
        if self.func_depth >= limit {
            self.errf(io, format_args!("{}: maximum function nesting level exceeded ({})", name, limit));
            return Err(Flow::Exit(1));
        }
        let saved = std::mem::replace(&mut self.pos, pos);
        let saved_pos_replaced = std::mem::replace(&mut self.pos_replaced, false);
        let saved_optind_local = std::mem::replace(&mut self.optind_local, false);
        // bash restores the caller's line when the function returns: `$LINENO` and an ERR
        // trap that fires on the call site see the call line, not the last body line
        let saved_line = self.line;
        let saved_getopts_sub = self.getopts_sub;
        // Lazy local frame: `None` skips TLS `FRAME_POOL` access and empty-HashMap lookups for functions with no locals.
        self.locals.push(None);
        self.func_depth += 1;
        self.call_frames.push(CallFrame::Func { entry: Arc::clone(&entry), call_line: self.line });
        let saved_loop = std::mem::replace(&mut self.loop_depth, 0);
        let outer_opts = self.local_opts.take();
        let r = if self.traps.is_empty() {
            let entry_ft = self.opts.functrace;
            // Fast path for single-statement `{ cmd; }` function bodies when no traps/errexit/xtrace.
            let mut r = if !self.opts.errexit && !self.opts.xtrace {
                if let Command::Compound(Compound::Brace(prog), redirs) = &*entry.body {
                    if redirs.is_empty()
                        && prog.items.len() == 1
                        && !prog.items[0].background
                        && prog.items[0].cmd.rest.is_empty()
                        && !prog.items[0].cmd.first.negate
                        && prog.items[0].cmd.first.time.is_none()
                        && prog.items[0].cmd.first.cmds.len() == 1
                    {
                        self.run_stage(&prog.items[0].cmd.first.cmds[0], io).map(|(st, _)| {
                            self.set_pipestatus(&[st]);
                            self.status = st;
                            st
                        })
                    } else {
                        self.run_command(&entry.body, io)
                    }
                } else {
                    self.run_command(&entry.body, io)
                }
            } else {
                self.run_command(&entry.body, io)
            };
            if !self.traps.is_empty() {
                self.finish_func_traps(entry_ft, &mut r, io);
            }
            r
        } else {
            self.run_func_with_traps(&entry.body, io)
        };
        if let Some(flags) = std::mem::replace(&mut self.local_opts, outer_opts) {
            if flags.posix != self.opts.posix { self.opts.inherit_errexit = flags.posix; }
            self.opts.set = flags;
        }
        self.loop_depth = saved_loop;
        self.func_depth -= 1;
        self.call_frames.pop();
        self.line = saved_line;
        if std::mem::replace(&mut self.optind_local, saved_optind_local) {
            self.getopts_sub = saved_getopts_sub;
        }
        self.release_frame();
        self.pos_replaced = saved_pos_replaced;
        let mut finished_pos = std::mem::replace(&mut self.pos, saved);
        if finished_pos.capacity() <= 32 {
            finished_pos.truncate(4);
            finished_pos.retain(|s| s.capacity() <= 64);
            for s in &mut finished_pos {
                s.clear();
            }
            POS_POOL.with(|p| {
                let mut p = p.borrow_mut();
                if p.len() < 16 {
                    p.push(finished_pos);
                }
            });
        }
        match r {
            Ok(s) => Ok(s),
            Err(Flow::Return(s)) => {
                self.status = s;
                Ok(s)
            }
            Err(Flow::Break(_)) | Err(Flow::Continue(_)) => Ok(0),
            Err(Flow::BreakErr(_)) => Ok(1),
            Err(e) => Err(e),
        }
    }

    pub fn resolve_command(&self, name: &str) -> Resolved {
        self.resolve_command_with_path(name, None)
    }

    pub fn resolve_command_with_path(&self, name: &str, path_override: Option<&str>) -> Resolved {
        let name_dec = path::decode_path(name);
        let has_sep = name_dec.contains('/') || (path::IS_WIN && name_dec.contains('\\'));
        let lookup_name: &str = if has_sep {
            let p = path::resolve(&self.cwd, name);
            if let Some(f) = find_exe_variant(&p, self) {
                return Resolved::Path(f);
            }
            if let Some(cmd) = win_unix_bin_cmd(&name_dec) {
                cmd
            } else {
                return Resolved::NotFound;
            }
        } else {
            name
        };
        if path_override.is_none() && !has_sep {
            if let Some(p) = self.rare.as_deref().and_then(|r| r.hash_tbl.get(lookup_name)) {
                let pb = PathBuf::from(p);
                if !crate::builtins::shopt_is_enabled(&self.opts, "checkhash")
                    || find_exe_variant(&pb, self).is_some()
                {
                    return Resolved::Path(pb);
                }
            }
        }
        if applets::has(lookup_name) && !applets::path_first(lookup_name) && std::env::var_os("FLASH_SH_NO_APPLETS").is_none() {
            return Resolved::Applet;
        }
        if self_shell(lookup_name) {
            return Resolved::SelfShell;
        }
        let owned_path;
        let pathv: &str = match path_override {
            Some(p) => p,
            None => {
                owned_path = self.get_str("PATH").unwrap_or_default();
                &owned_path
            }
        };
        // Remembered lookups (like bash's `hash`): a PATH search costs one file-system probe per
        // directory and per PATHEXT extension, hundreds on Windows. A hit is re-checked with a
        // single probe; the table is dropped when PATH (or, for relative entries, the cwd) changes.
        if path_override.is_none() {
            if let Some(cached) = cmd_cache_get(pathv, &self.cwd, lookup_name) {
                return match cached {
                    Some(p) => Resolved::Path(p),
                    None => Resolved::Applet,
                };
            }
        }
        for dir in split_path_list(pathv) {
            if dir.is_empty() {
                continue;
            }
            let d = path::resolve(&self.cwd, &dir);
            if let Some(f) = find_exe_variant(&path::join_raw(&d, lookup_name), self) {
                if path_override.is_none() {
                    cmd_cache_put(pathv, &self.cwd, lookup_name, Some(&f));
                }
                return Resolved::Path(f);
            }
        }
        if applets::has(lookup_name) {
            if path_override.is_none() && applets::path_first(lookup_name) {
                cmd_cache_put(pathv, &self.cwd, lookup_name, None);
            }
            return Resolved::Applet;
        }
        if (lookup_name == "sh" || lookup_name == "bash") && std::env::var("FLASH_SH_SELF_SH").as_deref() != Ok("0") {
            return Resolved::SelfShell;
        }
        Resolved::NotFound
    }

    /// Every PATH entry that has an executable `name` (for `type -a` / `which -a`).
    pub fn all_path_hits(&self, name: &str) -> Vec<PathBuf> {
        let pathv = self.get_str("PATH").unwrap_or_default();
        let mut v: Vec<PathBuf> = vec![];
        for dir in split_path_list(&pathv) {
            if dir.is_empty() {
                continue;
            }
            let d = path::resolve(&self.cwd, &dir);
            if let Some(f) = find_exe_variant(&path::join_raw(&d, name), self) {
                if !v.contains(&f) {
                    v.push(f);
                }
            }
        }
        v
    }

    /// build_command, but `bash` in argv[0] always means this flash-sh (used by `timeout` to run builtins)
    pub fn build_self_or_command(&self, argv: &[String], temps: &[(String, String)]) -> Result<std::process::Command, (i32, String)> {
        if argv.len() > 3 && argv[0] == "bash" && argv[1] == "-c" && argv[2] == "\"$@\"" && argv[3] == "flash-sh" {
            return self.build_resolved(argv, temps, Resolved::SelfShell);
        }
        self.build_command(argv, temps)
    }

    pub fn build_command(&self, argv: &[String], temps: &[(String, String)]) -> Result<std::process::Command, (i32, String)> {
        self.build_resolved(argv, temps, self.resolve_command_with_path(&argv[0], temp_path(temps)))
    }

    fn build_resolved(&self, argv: &[String], temps: &[(String, String)], resolved: Resolved) -> Result<std::process::Command, (i32, String)> {
        self.build_resolved_opts(argv, temps, resolved, false, None)
    }

    fn build_resolved_opts(
        &self,
        argv: &[String],
        temps: &[(String, String)],
        resolved: Resolved,
        clear_env: bool,
        arg0_override: Option<&str>,
    ) -> Result<std::process::Command, (i32, String)> {
        let name = &argv[0];
        let is_applet = matches!(resolved, Resolved::Applet);
        let is_self_shell = matches!(resolved, Resolved::SelfShell);
        let eff_var = |key: &str| -> Option<String> {
            temps
                .iter()
                .rev()
                .find(|(k, _)| if path::IS_WIN { k.eq_ignore_ascii_case(key) } else { k == key })
                .map(|(_, v)| v.clone())
                .or_else(|| if clear_env { None } else { self.get_exported(key, &[]) })
        };
        let no_pathconv = path::IS_WIN && path::is_no_pathconv(eff_var("MSYS_NO_PATHCONV").as_deref());
        let arg_conv_excl = if path::IS_WIN { eff_var("MSYS2_ARG_CONV_EXCL") } else { None };
        let mut cmd = match resolved {
            Resolved::NotFound => {
                let name_dec = path::decode_path(name);
                let has_sep = name_dec.contains('/') || (path::IS_WIN && name_dec.contains('\\'));
                if has_sep {
                    let full = path::resolve(&self.cwd, name);
                    if full.is_dir() {
                        return Err((126, format!("{}: Is a directory", name)));
                    }
                    if full.is_file() {
                        return Err((126, format!("{}: Permission denied", name)));
                    }
                    return Err((127, format!("{}: No such file or directory", name)));
                }
                return Err((127, format!("{}: command not found", name)));
            }
            Resolved::Applet => {
                let exe = self_exe().map_err(|e| (126, e))?;
                let mut c = std::process::Command::new(exe);
                let name_dec = path::decode_path(name);
                let app_name = win_unix_bin_cmd(&name_dec).unwrap_or(name.as_str());
                c.arg(app_name);
                // These applets either handle paths themselves or take text.
                // In particular, /x/,/x/p is a sed program, not a drive path.
                if matches!(app_name, "basename" | "dirname" | "expr" | "seq" | "tr" | "yes" | "printenv"
                    | "uname" | "whoami" | "sleep" | "sed" | "grep" | "egrep" | "fgrep"
                    | "cat" | "head" | "tail" | "wc" | "cut" | "od" | "sort" | "expand" | "env") {
                    c.args(&argv[1..]);
                } else {
                    for x in &argv[1..] { c.arg(path::convert_arg_with_env(x, no_pathconv, arg_conv_excl.as_deref())); }
                }
                c
            }
            Resolved::SelfShell => {
                // the script / -c text and its arguments go through untouched: flash-sh reads
                // POSIX and native paths itself
                let exe = self_exe().map_err(|e| (126, e))?;
                let mut c = std::process::Command::new(exe);
                c.args(&argv[1..]);
                c
            }
            Resolved::Path(p) => {
                let mut c = None;
                if path::IS_WIN {
                    if let Some((interp, extra)) = shebang_for(&p, self) {
                        let mut cc = std::process::Command::new(interp);
                        for e in extra {
                            cc.arg(e);
                        }
                        cc.arg(&p);
                        c = Some(cc);
                    }
                }
                let mut c = c.unwrap_or_else(|| std::process::Command::new(&p));
                for x in &argv[1..] {
                    let conv = path::convert_arg_with_env(x, no_pathconv, arg_conv_excl.as_deref());
                    if !has_raw_tunnel(&conv) {
                        c.arg(conv);
                    } else {
                        #[cfg(unix)]
                        {
                            use std::os::unix::ffi::OsStrExt;
                            let dec = decode_raw_bytes(&conv);
                            c.arg(std::ffi::OsStr::from_bytes(&dec));
                        }
                        #[cfg(not(unix))]
                        {
                            let dec = decode_raw_bytes(&conv);
                            if let Ok(s) = std::str::from_utf8(&dec) {
                                c.arg(s);
                            } else {
                                c.arg(conv);
                            }
                        }
                    }
                }
                c
            }
        };
        #[cfg(unix)]
        if let Some(a0) = arg0_override {
            if !is_applet {
                use std::os::unix::process::CommandExt;
                cmd.arg0(a0);
            }
        }
        #[cfg(not(unix))]
        let _ = arg0_override;
        cmd.current_dir(&self.cwd);
        crate::umask::apply_to_command(&mut cmd);
        cmd.env_clear();
        let pass_encoded_env = is_applet || is_self_shell;
        let apply_env = |cmd: &mut std::process::Command, k: &str, v: &str| {
            if pass_encoded_env {
                cmd.env(k, v);
                return;
            }
            if !has_raw_tunnel(v) {
                let val = path::convert_env_val_with_env(k, v, no_pathconv, arg_conv_excl.as_deref());
                cmd.env(k, val);
                return;
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let dec = decode_raw_bytes(v);
                cmd.env(k, std::ffi::OsStr::from_bytes(&dec));
            }
            #[cfg(not(unix))]
            {
                let dec = decode_raw_bytes(v);
                if let Ok(s) = std::str::from_utf8(&dec) {
                    cmd.env(k, s);
                } else {
                    cmd.env(k, v);
                }
            }
        };
        if !clear_env {
            for (k, v) in self.export_env() {
                apply_env(&mut cmd, &k, &v);
            }
        }
        for (k, v) in temps {
            apply_env(&mut cmd, k, v);
        }
        if is_applet {
            cmd.env("FLASH_SH_APPLET", "1");
            cmd.env_remove("FLASH_SH_ENCODED");
        } else if is_self_shell {
            cmd.env_remove("FLASH_SH_APPLET");
            cmd.env("FLASH_SH_ENCODED", "1");
        } else {
            cmd.env_remove("FLASH_SH_APPLET");
            cmd.env_remove("FLASH_SH_ENCODED");
        }
        Ok(cmd)
    }

    pub fn run_external(&mut self, argv: &[String], temps: &[(String, String)], io: &mut Io) -> R<i32> {
        self.run_external_opts(argv, temps, io, false, None)
    }

    fn run_external_opts(
        &mut self,
        argv: &[String],
        temps: &[(String, String)],
        io: &mut Io,
        clear_env: bool,
        arg0_override: Option<&str>,
    ) -> R<i32> {
        let path_override = temp_path(temps);
        let arg0_dec = path::decode_path(&argv[0]);
        let arg0_has_sep = arg0_dec.contains('/') || (path::IS_WIN && arg0_dec.contains('\\'));
        let checkhash = crate::builtins::shopt_is_enabled(&self.opts, "checkhash");
        let stale_hash = path_override.is_none()
            && checkhash
            && !arg0_has_sep
            && self
                .rare
                .as_deref()
                .and_then(|r| r.hash_tbl.get(&argv[0]))
                .map_or(false, |p| find_exe_variant(std::path::Path::new(p), self).is_none());
        if stale_hash {
            if let Some(r) = self.rare.as_deref_mut() {
                r.hash_tbl.remove(&argv[0]);
            }
        }
        let resolved = self.resolve_command_with_path(&argv[0], path_override);
        if stale_hash {
            if let Resolved::Path(ref p) = resolved {
                self.rare
                    .get_or_insert_with(Default::default)
                    .hash_tbl
                    .insert(argv[0].clone(), p.to_string_lossy().into_owned());
            }
        }
        let mut cmd = match self.build_resolved_opts(argv, temps, resolved, clear_env, arg0_override) {
            Ok(c) => c,
            Err((code, msg)) => {
                if code == 127
                    && !arg0_has_sep
                    && !self.call_frames.iter().any(|f| f.func_name() == "command_not_found_handle")
                {
                    if let Some(handler) = self.funcs.get("command_not_found_handle").cloned() {
                        let mut hargs = Vec::with_capacity(argv.len() + 1);
                        hargs.push("command_not_found_handle".to_string());
                        hargs.extend(argv.iter().cloned());
                        return self.call_function("command_not_found_handle", handler, &hargs, io);
                    }
                }
                self.errmsg(io, &msg);
                return Ok(code);
            }
        };
        let keep_desc = temps
            .iter()
            .rev()
            .find(|(k, _)| {
                if path::IS_WIN {
                    k.eq_ignore_ascii_case("FLASH_SH_KEEP_DESCENDANTS")
                } else {
                    k == "FLASH_SH_KEEP_DESCENDANTS"
                }
            })
            .map(|(_, v)| v == "1")
            .or_else(|| self.get_str("FLASH_SH_KEEP_DESCENDANTS").map(|v| v == "1"));
        let child = spawn_with_io_keep(&mut cmd, io, proc::CommandKind::External, keep_desc);
        drop(cmd);
        match child {
            Ok(mut c) => {
                let pid = c.id();
                proc::set_fg_child(pid);
                let st = c.wait().map(proc::status_code).unwrap_or(1);
                proc::set_fg_child(0);
                proc::unregister(pid);
                self.status = st;
                if proc::has_pending_signal() {
                    self.check_pending_signals(io)?;
                }
                Ok(st)
            }
            Err(e) => {
                self.errf(io, format_args!("{}: {}", argv[0], e));
                Ok(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 })
            }
        }
    }

    // ---------------------------------------------------------- redirections

    pub fn apply_redirs(&mut self, redirs: &[Redir], io: &Io) -> Result<Io, RedirErr> {
        let mut out = io.clone();
        self.apply_redirs_in_place(redirs, &mut out, None)?;
        Ok(out)
    }

    #[inline]
    fn save_fd_once(&mut self, mark: Option<usize>, io: &Io, fd: usize) {
        let Some(m) = mark else { return };
        let saved = &mut self.rare.get_or_insert_with(Default::default).temp_saved;
        if !saved[m..].iter().any(|(k, _)| *k == fd) {
            saved.push((fd, io.get_fd(fd).cloned()));
        }
    }

    pub fn apply_redirs_in_place(&mut self, redirs: &[Redir], io: &mut Io, save_mark: Option<usize>) -> Result<(), RedirErr> {
        if redirs.is_empty() {
            return Ok(());
        }
        flush_out();
        let mut allocated_untracked: Vec<usize> = Vec::new();
        let res: Result<(), RedirErr> = (|| {
        for r in redirs {
            if matches!(r.op, RedirOp::HereDoc | RedirOp::HereString) {
                let fd = if r.fd_var.is_some() {
                    io.alloc_fd()
                } else {
                    let n = r.fd.unwrap_or(0) as usize;
                    if n > 1023 {
                        return Err(RedirErr::Msg(format!("{}: bad file descriptor", n)));
                    }
                    n
                };
                let text = if r.op == RedirOp::HereDoc {
                    let w = r.heredoc.as_ref().and_then(|s| s.get().cloned()).unwrap_or(Word { parts: vec![] });
                    self.expand_heredoc(&w, io)?
                } else {
                    let mut s = self.expand_nosplit(&r.target, io)?;
                    if let Some(z) = s.find('\0') {
                        s.truncate(z);
                    }
                    s.push('\n');
                    s
                };
                let bytes = decode_raw_bytes(&text);
                // Small heredocs/herestrings fit directly inside the pipe's kernel buffer
                // without spawning an OS writer thread (eliminates thread-creation overhead).
                const INLINE_LIMIT: usize = if cfg!(windows) { 64 * 1024 } else { 4096 };
                let pipe_cap = if bytes.len() <= INLINE_LIMIT {
                    (bytes.len().max(4096) as u32).min(64 * 1024)
                } else {
                    256 * 1024
                };
                let (rd, mut wr) = make_pipe_sized(pipe_cap).map_err(|e| RedirErr::Msg(e.to_string()))?;
                if bytes.len() <= INLINE_LIMIT {
                    let _ = wr.write_all(&bytes);
                    drop(wr);
                } else {
                    let owned = bytes.into_owned();
                    std::thread::spawn(move || {
                        let _ = wr.write_all(&owned);
                    });
                }
                let rd = Arc::new(rd);
                builtins::register_owned(&rd);
                if r.fd_var.is_none() || self.opts.varredir_close {
                    self.save_fd_once(save_mark, io, fd);
                } else {
                    allocated_untracked.push(fd);
                }
                io.set_fd(fd, Some(rd));
                if let Some(var) = &r.fd_var {
                    if let Err(e) = self.set_fd_var(var, fd.to_string(), io) {
                        io.set_fd(fd, None);
                        return Err(e);
                    }
                }
                continue;
            }
            let mut fd = if r.fd_var.is_none() {
                let default_fd = match r.op {
                    RedirOp::In | RedirOp::InOut | RedirOp::DupIn => 0,
                    _ => 1,
                };
                let n = r.fd.unwrap_or(default_fd) as usize;
                if n > 1023 {
                    return Err(RedirErr::Msg(format!("{}: bad file descriptor", n)));
                }
                n
            } else {
                0
            };
            // Live streaming pipe for `< <(cmd)` input redirection: avoids blocking until EOF
            // into a temp file, enabling `read -t` timeout (rc=142) and streaming pipelines.
            if r.op == RedirOp::In {
                if let [WordPart::ProcSub(prog, true)] = r.target.parts.as_slice() {
                    if r.fd_var.is_some() {
                        fd = io.alloc_fd();
                    }
                    let (rd, wr) = make_pipe().map_err(|e| RedirErr::Msg(format!("pipe: {}", io_err_text(&e))))?;
                    flush_out();
                    builtins::hand_off(io);
                    let mut sub = self.subshell_clone();
                    sub.jobs.inherit(&self.jobs);
                    sub.paren_sub = true;
                    sub.opts.errexit &= sub.opts.inherit_errexit;
                    let mut io_w = io.clone();
                    io_w.fds[1] = Some(Arc::new(wr));
                    let prog = Arc::clone(prog);
                    let pid = crate::jobs::synthetic_id();
                    let ctl = Arc::new(crate::jobs::JobCtl::default());
                    let ctl2 = Arc::clone(&ctl);
                    let handle = std::thread::spawn(move || {
                        crate::jobs::set_current(Some(ctl2));
                        let _um = crate::umask::scope(sub.umask);
                        let mark = outsub_mark();
                        let st = match sub.run_program(&prog, &mut io_w) {
                            Ok(s) => s,
                            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                            Err(_) => 0,
                        };
                        sub.status = st;
                        let st = sub.run_exit_trap(&mut io_w).unwrap_or(st);
                        flush_out();
                        sub.finish_procsub_jobs(&mut io_w);
                        run_outsubs_since(mark, true);
                        flush_out();
                        drop(io_w);
                        drop(sub);
                        crate::jobs::set_current(None);
                        st
                    });
                    self.jobs.add_procsub(pid, crate::jobs::Kind::Thread(Some(handle)), ctl, "<(...)".to_string());
                    self.last_bg = Some(pid);
                    let rd = Arc::new(rd);
                    builtins::register_owned(&rd);
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    io.set_fd(fd, Some(rd));
                    if let Some(var) = &r.fd_var {
                        if let Err(e) = self.set_fd_var(var, fd.to_string(), io) {
                            io.set_fd(fd, None);
                            return Err(e);
                        }
                    }
                    continue;
                }
            }
            // Live streaming pipe for `> >(cmd)` / `N> >(cmd)` output process substitution:
            // connects fd directly to a live consumer job so `exec 4> >(cmd); ...; exec 4>&-; wait $!`
            // streams in real time and returns the consumer's exit status via `wait $!`.
            if matches!(r.op, RedirOp::Out | RedirOp::Clobber | RedirOp::Append) {
                if let [WordPart::ProcSub(prog, false)] = r.target.parts.as_slice() {
                    if r.fd_var.is_some() {
                        fd = io.alloc_fd();
                    }
                    let (rd, wr) = make_pipe().map_err(|e| RedirErr::Msg(format!("pipe: {}", io_err_text(&e))))?;
                    flush_out();
                    builtins::hand_off(io);
                    let mut sub = self.subshell_clone();
                    sub.jobs.inherit(&self.jobs);
                    sub.paren_sub = true;
                    sub.opts.errexit &= sub.opts.inherit_errexit;
                    let mut io_c = io.clone();
                    io_c.fds[0] = Some(Arc::new(rd));
                    let prog = Arc::clone(prog);
                    let pid = crate::jobs::synthetic_id();
                    let ctl = Arc::new(crate::jobs::JobCtl::default());
                    let ctl2 = Arc::clone(&ctl);
                    let handle = std::thread::spawn(move || {
                        crate::jobs::set_current(Some(ctl2));
                        let _um = crate::umask::scope(sub.umask);
                        let mark = outsub_mark();
                        let st = match sub.run_program(&prog, &mut io_c) {
                            Ok(s) => s,
                            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
                            Err(_) => 0,
                        };
                        sub.status = st;
                        let st = sub.run_exit_trap(&mut io_c).unwrap_or(st);
                        flush_out();
                        sub.finish_procsub_jobs(&mut io_c);
                        run_outsubs_since(mark, true);
                        flush_out();
                        drop(io_c);
                        drop(sub);
                        crate::jobs::set_current(None);
                        st
                    });
                    self.jobs.add_procsub(pid, crate::jobs::Kind::Thread(Some(handle)), ctl, ">(...)".to_string());
                    self.last_bg = Some(pid);
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.rare.get_or_insert_with(Default::default).pipe_outsubs.push(pid);
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    let wr = Arc::new(wr);
                    io.set_fd(fd, Some(wr));
                    if let Some(var) = &r.fd_var {
                        if let Err(e) = self.set_fd_var(var, fd.to_string(), io) {
                            io.set_fd(fd, None);
                            return Err(e);
                        }
                    }
                    continue;
                }
            }
            let target = self.expand_redirect(&r.target, io)?;
            if let Some(var) = &r.fd_var {
                if matches!(r.op, RedirOp::DupOut | RedirOp::DupIn) && target == "-" {
                    let Some(n) = self.get_fd_var(var, io)?.and_then(|s| s.parse::<usize>().ok()) else {
                        return Err(RedirErr::Msg(err_bad_fd(var)));
                    };
                    self.save_fd_once(save_mark, io, n);
                    io.set_fd(n, None);
                    continue;
                }
                fd = io.alloc_fd();
            }
            match r.op {
                RedirOp::DupOut | RedirOp::DupIn => {
                    if target == "-" {
                        self.save_fd_once(save_mark, io, fd);
                        io.set_fd(fd, None);
                    } else if let Ok(n) = target.trim_end_matches('-').parse::<usize>() {
                        let Some(f) = io.get_fd(n).cloned() else {
                            return Err(RedirErr::Msg(err_bad_fd(&target)));
                        };
                        let dst_was_open = io.get_fd(fd).is_some();
                        if r.fd_var.is_none() || self.opts.varredir_close {
                            self.save_fd_once(save_mark, io, fd);
                        } else {
                            allocated_untracked.push(fd);
                        }
                        io.set_fd(fd, Some(f));
                        if target.ends_with('-') {
                            if dst_was_open {
                                self.save_fd_once(save_mark, io, n);
                            }
                            io.set_fd(n, None);
                        }
                    } else if r.op == RedirOp::DupOut && r.fd.is_none() && r.fd_var.is_none() {
                        // >&file  == &>file
                        let f = self.open_out(&target, false, false, io)?;
                        self.save_fd_once(save_mark, io, 1);
                        self.save_fd_once(save_mark, io, 2);
                        io.fds[1] = Some(f.clone());
                        io.fds[2] = Some(f);
                    } else {
                        return Err(RedirErr::Msg(format!("{}: ambiguous redirect", target)));
                    }
                }
                RedirOp::In if dev_special_enabled() && dev_kind(&target).is_some() => {
                    let f = dev_pipe(dev_kind(&target).unwrap()).ok_or_else(|| RedirErr::Msg(format!("{}: cannot open", target)))?;
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    io.set_fd(fd, Some(f));
                }
                RedirOp::In if dev_std_fd(&target).is_some() => {
                    // `< /dev/stdin`, `< /dev/fd/3`: the shell's current descriptor (bash on
                    // Linux opens /proc/self/fd/N, Git Bash emulates it)
                    let n = dev_std_fd(&target).unwrap();
                    match io.get_fd(n).cloned() {
                        Some(f) => {
                            if r.fd_var.is_none() || self.opts.varredir_close {
                                self.save_fd_once(save_mark, io, fd);
                            } else {
                                allocated_untracked.push(fd);
                            }
                            io.set_fd(fd, Some(f));
                        }
                        None => return Err(RedirErr::Msg(err_bad_fd(&target))),
                    }
                }
                RedirOp::In => {
                    let p = path::resolve(&self.cwd, &target);
                    let f = File::open(&p).map_err(|e| err_target_io(&target, &e))?;
                    let f = Arc::new(f);
                    builtins::register_owned(&f);
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    io.set_fd(fd, Some(f));
                }
                RedirOp::InOut => {
                    builtins::note_write_open();
                    let p = path::resolve(&self.cwd, &target);
                    let mut oo = std::fs::OpenOptions::new();
                    oo.read(true).write(true).create(true).truncate(false);
                    let f = crate::umask::open_create(&p, &oo)
                        .map_err(|e| err_target_io(&target, &e))?;
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    io.set_fd(fd, Some(Arc::new(f)));
                }
                RedirOp::Out | RedirOp::Clobber | RedirOp::Append => {
                    let f = self.open_out(&target, r.op == RedirOp::Append, r.op == RedirOp::Clobber, io)?;
                    if r.fd_var.is_none() || self.opts.varredir_close {
                        self.save_fd_once(save_mark, io, fd);
                    } else {
                        allocated_untracked.push(fd);
                    }
                    io.set_fd(fd, Some(f));
                }
                RedirOp::AndOut | RedirOp::AndAppend => {
                    let f = self.open_out(&target, r.op == RedirOp::AndAppend, false, io)?;
                    self.save_fd_once(save_mark, io, 1);
                    self.save_fd_once(save_mark, io, 2);
                    io.fds[1] = Some(f.clone());
                    io.fds[2] = Some(f);
                }
                _ => {}
            }
            if let Some(var) = &r.fd_var {
                if let Err(e) = self.set_fd_var(var, fd.to_string(), io) {
                    io.set_fd(fd, None);
                    return Err(e);
                }
            }
        }
        Ok(())
        })();
        match res {
            Ok(()) => Ok(()),
            Err(RedirErr::Msg(m)) => {
                let err_fd2 = io.fds[2].clone();
                if let Some(m_idx) = save_mark {
                    self.restore_temp_redirs(m_idx, io);
                }
                for ufd in allocated_untracked {
                    io.set_fd(ufd, None);
                }
                Err(RedirErr::MsgAt(m, err_fd2))
            }
            Err(e) => {
                if let Some(m_idx) = save_mark {
                    self.restore_temp_redirs(m_idx, io);
                }
                for ufd in allocated_untracked {
                    io.set_fd(ufd, None);
                }
                Err(e)
            }
        }
    }

    fn set_fd_var(&mut self, var: &str, val: String, io: &Io) -> Result<(), RedirErr> {
        if !var.contains('[') {
            return self.set_var(var, val).map_err(RedirErr::Msg);
        }
        match self.elem_target(var, io) {
            Ok(Ok(crate::expand::ElemTarget::Var(n))) => self.set_var(&n, val).map_err(RedirErr::Msg),
            Ok(Ok(crate::expand::ElemTarget::Elem(n, k, i))) => self.set_elem(&n, &k, i, val).map_err(RedirErr::Msg),
            Ok(Ok(crate::expand::ElemTarget::All)) => Err(RedirErr::Msg(format!("{}: bad array subscript", var))),
            Ok(Err(crate::expand::TargetErr::Invalid)) => Err(RedirErr::Msg(format!("`{}': not a valid identifier", var))),
            Ok(Err(crate::expand::TargetErr::BadSub)) => Err(RedirErr::Msg(String::new())),
            Err(f) => Err(RedirErr::Flow(f)),
        }
    }

    fn get_fd_var(&mut self, var: &str, io: &Io) -> Result<Option<String>, RedirErr> {
        if !var.contains('[') {
            return Ok(self.get_str(var));
        }
        match self.elem_target(var, io) {
            Ok(Ok(crate::expand::ElemTarget::Var(n))) => Ok(self.get_str(&n)),
            Ok(Ok(crate::expand::ElemTarget::Elem(n, k, i))) => Ok(self.get_elem(&n, &k, i)),
            Ok(_) => Ok(None),
            Err(f) => Err(RedirErr::Flow(f)),
        }
    }

    /// Open an output redirection target. `/dev/stdout`, `/dev/stderr` and `/dev/fd/N` are the
    /// shell's *current* descriptors (`cur`), as with bash: `{ echo x >/dev/stdout; } >f` writes
    /// to f, and `x=$(echo y >/dev/stdout)` captures y. (Before 1.0.3 they were the descriptors
    /// flash-sh was started with, so such output escaped redirections and `$(…)`.)
    fn open_out(&self, target: &str, append: bool, clobber: bool, cur: &Io) -> Result<Fd, String> {
        builtins::note_write_open();
        if let Some(n) = dev_std_fd(target) {
            return cur.get_fd(n).cloned().ok_or_else(|| err_bad_fd(target));
        }
        let p = path::resolve(&self.cwd, target);
        if self.opts.noclobber && !append && !clobber && p.is_file() {
            return Err(format!("{}: cannot overwrite existing file", target));
        }
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create(true);
        if append {
            oo.append(true);
        } else {
            oo.truncate(true);
        }
        crate::umask::open_create(&p, &oo).map(Arc::new).map_err(|e| err_target_io(target, &e))
    }

    // ------------------------------------------------------------ assignments

    /// Zero-allocation fast path for simple single-param assignments (`y=${x##*/}`, `z=${y%.*}`,
    /// `t=${s//pat/rep}`, `x=${s:3:8}`, `x=${s,,}`, `n=${#s}`). Outlined with a single 256-byte
    /// stack buffer so `do_assign` stays compact for arithmetic/literal loops.
    #[inline(never)]
    fn try_fast_param_assign(&mut self, dst_name: &str, w: &Word) -> Option<Result<(), String>> {
        let parts_slice: &[WordPart] = match w.parts.as_slice() {
            [WordPart::DQ(inner)] => inner.as_slice(),
            other => other,
        };
        let (pre_s, pe, suf_s): (&str, &ParamExp, &str) = match parts_slice {
            [WordPart::Param(pe)] => ("", pe, ""),
            [WordPart::Param(pe), WordPart::Lit(suf) | WordPart::SQ(suf)] => ("", pe, suf.as_str()),
            [WordPart::Lit(pre) | WordPart::SQ(pre), WordPart::Param(pe)] => (pre.as_str(), pe, ""),
            [WordPart::Lit(pre) | WordPart::SQ(pre), WordPart::Param(pe), WordPart::Lit(suf) | WordPart::SQ(suf)] => {
                (pre.as_str(), pe, suf.as_str())
            }
            _ => return None,
        };
        if !matches!(pe.sub, Subscript::None) || may_be_special_read(&pe.name) {
            return None;
        }
        let pre_b = pre_s.as_bytes();
        let suf_b = suf_s.as_bytes();
        if pre_b.len() + suf_b.len() >= 256 {
            return None;
        }
        let mut stack = [0u8; 256];
        let total_len: usize = match &pe.op {
            ParamOp::RemPrefix(..) | ParamOp::RemSuffix(..) if pre_b.is_empty() && suf_b.is_empty() => {
                let Var { val: Value::Str(src), unset: false, .. } = self.lookup(&pe.name)? else {
                    return None;
                };
                let (lo, hi) = crate::expand::try_fast_strip_bounds(src, &pe.op)?;
                let len = hi - lo;
                if len > stack.len() {
                    return None;
                }
                stack[..len].copy_from_slice(&src.as_bytes()[lo..hi]);
                len
            }
            ParamOp::Replace(..) if !self.opts.nocasematch => {
                let Var { val: Value::Str(src), unset: false, .. } = self.lookup(&pe.name)? else {
                    return None;
                };
                stack[..pre_b.len()].copy_from_slice(pre_b);
                let avail = stack.len() - pre_b.len() - suf_b.len();
                let mid = crate::expand::try_fast_replace_into(
                    src,
                    &pe.op,
                    &mut stack[pre_b.len()..pre_b.len() + avail],
                )?;
                let end_mid = pre_b.len() + mid;
                stack[end_mid..end_mid + suf_b.len()].copy_from_slice(suf_b);
                end_mid + suf_b.len()
            }
            ParamOp::Substr(off_w, len_w) => {
                let parse_non_octal_i64 = |raw: &str| -> Option<i64> {
                    let ts = raw.trim();
                    let digits = ts.strip_prefix('-').or_else(|| ts.strip_prefix('+')).unwrap_or(ts);
                    if digits.is_empty() || (digits.len() > 1 && digits.starts_with('0')) {
                        return None;
                    }
                    ts.parse::<i64>().ok()
                };
                let eval_simple_i64 = |sh: &Shell, word: &Word| -> Option<i64> {
                    match word.parts.as_slice() {
                        [WordPart::Lit(t)] | [WordPart::SQ(t)] => {
                            if let Some(v) = parse_non_octal_i64(t) {
                                return Some(v);
                            }
                            let ts = t.trim();
                            let b = ts.as_bytes();
                            if !b.is_empty()
                                && (b[0].is_ascii_alphabetic() || b[0] == b'_')
                                && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_')
                                && !may_be_special_read(ts)
                            {
                                if let Some(Var { val: Value::Str(vs), unset: false, .. }) = sh.lookup(ts) {
                                    return parse_non_octal_i64(vs);
                                }
                            }
                            None
                        }
                        [WordPart::Param(vp)]
                            if matches!(vp.sub, Subscript::None)
                                && matches!(vp.op, ParamOp::Plain)
                                && !may_be_special_read(&vp.name) =>
                        {
                            if let Some(Var { val: Value::Str(vs), unset: false, .. }) = sh.lookup(&vp.name) {
                                parse_non_octal_i64(vs)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                };
                let o = eval_simple_i64(self, off_w)?;
                let l_opt = match len_w {
                    None => None,
                    Some(lw) => Some(eval_simple_i64(self, lw)?),
                };
                let Var { val: Value::Str(src), unset: false, .. } = self.lookup(&pe.name)? else {
                    return None;
                };
                if !src.is_ascii() {
                    return None;
                }
                let n = src.len() as i64;
                let (s0, e0) = if (o < 0 && n + o < 0) || o > n {
                    (0usize, 0usize)
                } else {
                    let start = if o < 0 { n + o } else { o };
                    match l_opt {
                        None => (start as usize, n as usize),
                        Some(l) if l >= 0 => (start as usize, (start + l).min(n) as usize),
                        Some(l) if n + l >= start => (start as usize, (n + l) as usize),
                        Some(_) => return None,
                    }
                };
                let mid = e0 - s0;
                let tot = pre_b.len() + mid + suf_b.len();
                if tot > stack.len() {
                    return None;
                }
                stack[..pre_b.len()].copy_from_slice(pre_b);
                stack[pre_b.len()..pre_b.len() + mid].copy_from_slice(&src.as_bytes()[s0..e0]);
                stack[pre_b.len() + mid..tot].copy_from_slice(suf_b);
                tot
            }
            ParamOp::Case(all, mode, None) => {
                let Var { val: Value::Str(src), unset: false, .. } = self.lookup(&pe.name)? else {
                    return None;
                };
                let tot = pre_b.len() + src.len() + suf_b.len();
                if !src.is_ascii() || tot > stack.len() {
                    return None;
                }
                stack[..pre_b.len()].copy_from_slice(pre_b);
                let mid_slice = &mut stack[pre_b.len()..pre_b.len() + src.len()];
                mid_slice.copy_from_slice(src.as_bytes());
                if *all {
                    match mode {
                        1 => mid_slice.make_ascii_uppercase(),
                        0 => mid_slice.make_ascii_lowercase(),
                        _ => {
                            for b in mid_slice.iter_mut() {
                                if b.is_ascii_uppercase() {
                                    *b = b.to_ascii_lowercase();
                                } else {
                                    *b = b.to_ascii_uppercase();
                                }
                            }
                        }
                    }
                } else if let Some(b0) = mid_slice.first_mut() {
                    match mode {
                        1 => *b0 = b0.to_ascii_uppercase(),
                        0 => *b0 = b0.to_ascii_lowercase(),
                        _ => {
                            *b0 = if b0.is_ascii_uppercase() {
                                b0.to_ascii_lowercase()
                            } else {
                                b0.to_ascii_uppercase()
                            };
                        }
                    }
                }
                stack[pre_b.len() + src.len()..tot].copy_from_slice(suf_b);
                tot
            }
            ParamOp::Length if pre_b.len() + suf_b.len() + 24 <= stack.len() => {
                let Var { val: Value::Str(src), unset: false, .. } = self.lookup(&pe.name)? else {
                    return None;
                };
                if !src.is_ascii() {
                    return None;
                }
                let mut nb = [0u8; 24];
                let nlen = fmt_i64_bytes(src.len() as i64, &mut nb);
                let tot = pre_b.len() + nlen + suf_b.len();
                stack[..pre_b.len()].copy_from_slice(pre_b);
                stack[pre_b.len()..pre_b.len() + nlen].copy_from_slice(&nb[..nlen]);
                stack[pre_b.len() + nlen..tot].copy_from_slice(suf_b);
                tot
            }
            _ => return None,
        };
        let s = std::str::from_utf8(&stack[..total_len]).unwrap();
        Some(self.set_var_str(dst_name, s))
    }

    /// Outlined zero-allocation in-place associative-array update for `m[$k]=<simple>`:
    /// handles `$((...))`, `"lit"`, `$v`, `"pre$v"`, `"pre$((...))"`.
    #[inline(never)]
    fn try_fast_assoc_assign(
        &mut self,
        name: &str,
        idx: &Word,
        w: &Word,
        io: &Io,
    ) -> R<Option<Result<(), String>>> {
        let is_assoc = matches!(self.lookup(name).map(|v| &v.val), Some(Value::Assoc(_)));
        if !is_assoc {
            return Ok(None);
        }
        let mut kbuf = [0u8; 128];
        let klen: Option<usize> = match idx.parts.as_slice() {
            [WordPart::Lit(t)] | [WordPart::SQ(t)] if !t.is_empty() && t.len() <= kbuf.len() => {
                kbuf[..t.len()].copy_from_slice(t.as_bytes());
                Some(t.len())
            }
            [WordPart::Param(kp)]
                if matches!(kp.sub, Subscript::None)
                    && matches!(kp.op, ParamOp::Plain)
                    && !may_be_special_read(&kp.name) =>
            {
                match self.lookup(&kp.name) {
                    Some(Var { val: Value::Str(s), unset: false, .. })
                        if !s.is_empty() && s.len() <= kbuf.len() =>
                    {
                        kbuf[..s.len()].copy_from_slice(s.as_bytes());
                        Some(s.len())
                    }
                    Some(Var { val: Value::Int(n), unset: false, .. }) => {
                        Some(fmt_i64_bytes(*n, &mut kbuf))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(kl) = klen else { return Ok(None) };
        let mut vbuf = [0u8; 128];
        let vlen: Option<usize> = match w.parts.as_slice() {
            [WordPart::Arith(aw)] => {
                let n = self.arith_word(aw, io)?;
                Some(fmt_i64_bytes(n, &mut vbuf))
            }
            [WordPart::Lit(t)] | [WordPart::SQ(t)] if t.len() <= vbuf.len() => {
                vbuf[..t.len()].copy_from_slice(t.as_bytes());
                Some(t.len())
            }
            [WordPart::Param(vp)]
                if matches!(vp.sub, Subscript::None)
                    && matches!(vp.op, ParamOp::Plain)
                    && !may_be_special_read(&vp.name) =>
            {
                match self.lookup(&vp.name) {
                    Some(Var { val: Value::Str(s), unset: false, .. }) if s.len() <= vbuf.len() => {
                        vbuf[..s.len()].copy_from_slice(s.as_bytes());
                        Some(s.len())
                    }
                    Some(Var { val: Value::Int(n), unset: false, .. }) => {
                        Some(fmt_i64_bytes(*n, &mut vbuf))
                    }
                    _ => None,
                }
            }
            [WordPart::DQ(inner)] => match inner.as_slice() {
                [] => Some(0),
                [WordPart::Lit(t)] | [WordPart::SQ(t)] if t.len() <= vbuf.len() => {
                    vbuf[..t.len()].copy_from_slice(t.as_bytes());
                    Some(t.len())
                }
                [WordPart::Param(vp)]
                    if matches!(vp.sub, Subscript::None)
                        && matches!(vp.op, ParamOp::Plain)
                        && !may_be_special_read(&vp.name) =>
                {
                    match self.lookup(&vp.name) {
                        Some(Var { val: Value::Str(s), unset: false, .. }) if s.len() <= vbuf.len() => {
                            vbuf[..s.len()].copy_from_slice(s.as_bytes());
                            Some(s.len())
                        }
                        Some(Var { val: Value::Int(n), unset: false, .. }) => {
                            Some(fmt_i64_bytes(*n, &mut vbuf))
                        }
                        _ => None,
                    }
                }
                [WordPart::SQ(pre) | WordPart::Lit(pre), WordPart::Param(vp)]
                    if pre.len() <= 96
                        && matches!(vp.sub, Subscript::None)
                        && matches!(vp.op, ParamOp::Plain)
                        && !may_be_special_read(&vp.name) =>
                {
                    match self.lookup(&vp.name) {
                        Some(Var { val: Value::Str(s), unset: false, .. })
                            if pre.len() + s.len() <= vbuf.len() =>
                        {
                            vbuf[..pre.len()].copy_from_slice(pre.as_bytes());
                            vbuf[pre.len()..pre.len() + s.len()].copy_from_slice(s.as_bytes());
                            Some(pre.len() + s.len())
                        }
                        Some(Var { val: Value::Int(n), unset: false, .. }) => {
                            vbuf[..pre.len()].copy_from_slice(pre.as_bytes());
                            let mut nb = [0u8; 24];
                            let nl = fmt_i64_bytes(*n, &mut nb);
                            vbuf[pre.len()..pre.len() + nl].copy_from_slice(&nb[..nl]);
                            Some(pre.len() + nl)
                        }
                        _ => None,
                    }
                }
                [WordPart::SQ(pre) | WordPart::Lit(pre), WordPart::Arith(aw)] if pre.len() <= 96 => {
                    let n = self.arith_word(aw, io)?;
                    vbuf[..pre.len()].copy_from_slice(pre.as_bytes());
                    let mut nb = [0u8; 24];
                    let nl = fmt_i64_bytes(n, &mut nb);
                    vbuf[pre.len()..pre.len() + nl].copy_from_slice(&nb[..nl]);
                    Some(pre.len() + nl)
                }
                _ => None,
            },
            _ => None,
        };
        let Some(vl) = vlen else { return Ok(None) };
        let key_s = std::str::from_utf8(&kbuf[..kl]).unwrap();
        let val_s = std::str::from_utf8(&vbuf[..vl]).unwrap();
        let allexport = self.opts.allexport;
        if let Some(var) = self.lookup_mut_raw(name) {
            if !var.readonly && !var.integer && var.case == 0 {
                if let Value::Assoc(m) = &mut var.val {
                    if let Some(slot) = m.get_mut(key_s) {
                        slot.clear();
                        slot.push_str(val_s);
                    } else {
                        m.insert(key_s.to_owned(), val_s.to_owned());
                    }
                    var.unset = false;
                    if allexport {
                        var.exported = true;
                    }
                    return Ok(Some(Ok(())));
                }
            }
        }
        Ok(None)
    }

    /// Outlined fast path for single-element push `a+=($i)` / `a+=("v$i")` / `a+=("$x")` / `a+=(lit)`
    /// onto an existing mutable plain indexed array (single target HashMap lookup on fast values).
    #[inline(never)]
    fn try_fast_array_push(
        &mut self,
        name: &str,
        w: &Word,
        io: &Io,
    ) -> R<bool> {
        let fast_val: Option<String> = match w.parts.as_slice() {
            [WordPart::Param(vp)]
                if matches!(vp.sub, Subscript::None)
                    && matches!(vp.op, ParamOp::Plain)
                    && !may_be_special_read(&vp.name)
                    && self.ifs_str() == " \t\n" =>
            {
                match self.lookup(&vp.name) {
                    Some(Var { val: Value::Int(n), unset: false, .. }) => {
                        let mut nb = [0u8; 24];
                        let nl = fmt_i64_bytes(*n, &mut nb);
                        Some(std::str::from_utf8(&nb[..nl]).unwrap().to_owned())
                    }
                    Some(Var { val: Value::Str(s), unset: false, .. })
                        if !s.is_empty()
                            && !s.as_bytes().iter().any(|&b| {
                                matches!(b, b' ' | b'\t' | b'\n' | b'*' | b'?' | b'[' | b'\\' | b'(')
                            }) =>
                    {
                        Some(s.clone())
                    }
                    _ => return Ok(false),
                }
            }
            [WordPart::SQ(t)] => Some(t.clone()),
            [WordPart::Lit(t)]
                if !t.is_empty()
                    && !t.as_bytes().iter().any(|&b| {
                        matches!(b, b'[' | b'{' | b'*' | b'?' | b'\\' | b'(')
                    }) =>
            {
                Some(t.clone())
            }
            [WordPart::DQ(inner)] => {
                match inner.as_slice() {
                    [] => Some(String::new()),
                    [WordPart::SQ(t)] | [WordPart::Lit(t)] => Some(t.clone()),
                    [WordPart::Param(vp)]
                        if matches!(vp.sub, Subscript::None)
                            && matches!(vp.op, ParamOp::Plain)
                            && !may_be_special_read(&vp.name) =>
                    {
                        match self.lookup(&vp.name) {
                            Some(Var { val: Value::Str(s), unset: false, .. }) => Some(s.clone()),
                            Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                let mut nb = [0u8; 24];
                                let nl = fmt_i64_bytes(*n, &mut nb);
                                Some(std::str::from_utf8(&nb[..nl]).unwrap().to_owned())
                            }
                            _ => None,
                        }
                    }
                    [WordPart::SQ(pre) | WordPart::Lit(pre), WordPart::Param(vp)]
                        if matches!(vp.sub, Subscript::None)
                            && matches!(vp.op, ParamOp::Plain)
                            && !may_be_special_read(&vp.name) =>
                    {
                        match self.lookup(&vp.name) {
                            Some(Var { val: Value::Str(s), unset: false, .. }) => {
                                let mut out = String::with_capacity(pre.len() + s.len());
                                out.push_str(pre);
                                out.push_str(s);
                                Some(out)
                            }
                            Some(Var { val: Value::Int(n), unset: false, .. }) => {
                                let mut nb = [0u8; 24];
                                let nl = fmt_i64_bytes(*n, &mut nb);
                                let mut out = String::with_capacity(pre.len() + nl);
                                out.push_str(pre);
                                out.push_str(std::str::from_utf8(&nb[..nl]).unwrap());
                                Some(out)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            _ => return Ok(false),
        };
        if let Some(val) = fast_val {
            if let Some(Var { val: Value::Arr(map), readonly: false, integer: false, case: 0, unset: false, .. }) =
                self.binding_mut(name, false)
            {
                let next = map.keys().last().map_or(0, |k| k + 1);
                map.insert(next, val);
                return Ok(true);
            }
            return Ok(false);
        }
        let ready_arr = matches!(
            self.binding(name, false),
            Some(Var { val: Value::Arr(_), readonly: false, integer: false, case: 0, unset: false, .. })
        );
        if !ready_arr {
            return Ok(false);
        }
        let val = self.expand_nosplit(w, io)?;
        if let Some(var) = self.binding_mut(name, false) {
            if let Value::Arr(map) = &mut var.val {
                let next = map.keys().last().map_or(0, |k| k + 1);
                map.insert(next, val);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns Ok(Err(msg)) for a non-fatal assignment error.
    pub fn do_assign(&mut self, a: &Assign, io: &Io, global: bool) -> R<Result<(), String>> {
        match &a.value {
            AssignValue::Scalar(w) => {
                if a.index.is_none() && !a.append {
                    if let [WordPart::Arith(aw)] = w.parts.as_slice() {
                        let n = self.arith_word(aw, io)?;
                        return Ok(self.set_var_int_scoped(&a.name, n, global));
                    }
                    // Zero-allocation fast path for `k="prefix$((arith))"` (e.g. `k="k$((i%100))"`).
                    if !global && !self.has_nref {
                        if let [WordPart::DQ(inner)] = w.parts.as_slice() {
                            if let [WordPart::SQ(pre) | WordPart::Lit(pre), WordPart::Arith(aw)] = inner.as_slice() {
                                if pre.len() <= 96 {
                                    let n = self.arith_word(aw, io)?;
                                    let mut stack = [0u8; 128];
                                    stack[..pre.len()].copy_from_slice(pre.as_bytes());
                                    let mut nb = [0u8; 24];
                                    let nlen = fmt_i64_bytes(n, &mut nb);
                                    stack[pre.len()..pre.len() + nlen].copy_from_slice(&nb[..nlen]);
                                    let s = std::str::from_utf8(&stack[..pre.len() + nlen]).unwrap();
                                    return Ok(self.set_var_str(&a.name, s));
                                }
                            }
                        }
                    }
                    // Zero-allocation fast paths for `y=${x##*/}`, `z=${y%.*}`, `t=${s//pat/rep}`,
                    // `x=${s:3:8}`, `x=${s,,}`, `n=${#s}` (outlined to keep `do_assign` frame tiny).
                    if !global && !self.has_nref {
                        if let Some(res) = self.try_fast_param_assign(&a.name, w) {
                            return Ok(res);
                        }
                    }
                }
                if a.index.is_none() && a.append && !global && !self.has_nref {
                    // Zero-allocation in-place append for `s+="lit"` / `s+='lit'` / `s+=lit`.
                    let lit_opt: Option<&str> = match w.parts.as_slice() {
                        [] => Some(""),
                        [WordPart::Lit(t)] | [WordPart::SQ(t)] => Some(t.as_str()),
                        [WordPart::DQ(inner)] => match inner.as_slice() {
                            [] => Some(""),
                            [WordPart::SQ(t)] | [WordPart::Lit(t)] => Some(t.as_str()),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(lit) = lit_opt {
                        let is_special = a.name.len() >= 4
                            && matches!(a.name.as_bytes()[0], b'B' | b'F' | b'O' | b'P' | b'R' | b'S')
                            && matches!(
                                a.name.as_str(),
                                "OPTIND" | "PATH" | "RANDOM" | "SECONDS" | "FUNCNEST" | "SHELLOPTS" | "BASHOPTS"
                            );
                        if !is_special && !self.has_nref {
                            let allexport = self.opts.allexport;
                            if let Some(v) = self.binding_mut(&a.name, false) {
                                if !v.readonly && !v.integer && v.case == 0 {
                                    if let Value::Str(s) = &mut v.val {
                                        if v.unset {
                                            s.clear();
                                            v.unset = false;
                                        }
                                        s.push_str(lit);
                                        if allexport {
                                            v.exported = true;
                                        }
                                        return Ok(Ok(()));
                                    }
                                }
                            }
                        }
                    }
                }
                // Outlined zero-allocation in-place associative-array update for `m[$k]=<simple>`.
                if !global && !a.append && !self.has_nref {
                    if let Some(idx) = &a.index {
                        if let Some(res) = self.try_fast_assoc_assign(&a.name, idx, w, io)? {
                            return Ok(res);
                        }
                    }
                }
                let v = self.expand_nosplit(w, io)?;
                if let Some(idx) = &a.index {
                    if idx.parts.is_empty() {
                        return Ok(Err(format!("{}[]: bad array subscript", a.name)));
                    }
                    let is_assoc = matches!(self.binding(&a.name, global).map(|v| &v.val), Some(Value::Assoc(_)));
                    let (key, i) = if is_assoc {
                        let key = self.expand_nosplit(idx, io)?;
                        if !global && !a.append && !self.has_nref && !key.is_empty() {
                            if let Some(var) = self.lookup_mut_raw(&a.name) {
                                if !var.readonly && !var.integer && var.case == 0 {
                                    if let Value::Assoc(m) = &mut var.val {
                                        if let Some(slot) = m.get_mut(&key) {
                                            *slot = v;
                                        } else {
                                            m.insert(key, v);
                                        }
                                        var.unset = false;
                                        return Ok(Ok(()));
                                    }
                                }
                            }
                        }
                        (key, 0)
                    } else {
                        let i = self.arith_word(idx, io)?;
                        (i.to_string(), i)
                    };
                    return Ok(self.set_elem_mode(&a.name, &key, i, v, a.append));
                }
                Ok(self.set_scalar_mode(&a.name, v, global, a.append))
            }
            AssignValue::Array(ws) => {
                // Outlined fast path for single-element push `a+=($i)` / `a+=("v$i")` onto an existing plain indexed array.
                if a.append && !global && !self.has_nref && ws.len() == 1 && a.name != "PIPESTATUS" {
                    if self.try_fast_array_push(&a.name, &ws[0], io)? {
                        return Ok(Ok(()));
                    }
                }
                let is_assoc = matches!(self.binding(&a.name, global).map(|v| &v.val), Some(Value::Assoc(_)));
                if is_assoc {
                    // Bash selects [key]=value / [key]+=value or alternating key/value from the
                    // first word. Expand all words before replacing the old map.
                    let explicit = ws.first().is_some_and(|w| split_compound_elem(w).is_some());
                    let mut entries: Vec<(String, bool, String)> = Vec::with_capacity(ws.len());
                    let mut mixed_err: Option<String> = None;
                    if explicit {
                        for w in ws {
                            if let Some((kw, app, vw)) = split_compound_elem(w) {
                                let k = self.expand_nosplit(&kw, io)?;
                                let v = self.expand_nosplit(&vw, io)?;
                                entries.push((k, app, v));
                            } else {
                                let bad = self.expand_nosplit(w, io)?;
                                mixed_err = Some(format!(
                                    "{}: {}: must use subscript when assigning associative array",
                                    a.name, bad
                                ));
                                break;
                            }
                        }
                    } else {
                        let mut it = ws.iter();
                        while let Some(kw) = it.next() {
                            let k = self.expand_nosplit(kw, io)?;
                            let v = match it.next() {
                                Some(vw) => self.expand_nosplit(vw, io)?,
                                None => String::new(),
                            };
                            entries.push((k, false, v));
                        }
                    }
                    let (is_ro, is_int, case) = match self.binding(&a.name, global) {
                        Some(v) => (v.readonly, v.integer, v.case),
                        None => return Ok(Ok(())),
                    };
                    if is_ro { return Ok(Err(err_readonly(&a.name))); }
                    if a.name == "PIPESTATUS" {
                        self.pipestatus_zero = false;
                    }
                    if let Some(var) = self.binding_mut(&a.name, global) {
                        if let Value::Assoc(map) = &mut var.val {
                            if !a.append { *map = AMap::default(); }
                        }
                        var.unset = false;
                    }
                    for (key, elem_append, val) in entries {
                        if key.is_empty() { self.errmsg(io, "bad array subscript"); return Ok(Ok(())); }
                        let val = if is_int {
                            let old = if elem_append {
                                self.binding(&a.name, global).and_then(|v| match &v.val {
                                    Value::Assoc(m) => m.get(&key).cloned(),
                                    _ => None,
                                })
                            } else { None };
                            match self.eval_int_val(&val, elem_append, old.as_deref()) {
                                Ok(s) => s,
                                Err(e) => return Ok(Err(e)),
                            }
                        } else if elem_append {
                            let old = self.binding(&a.name, global).and_then(|v| match &v.val {
                                Value::Assoc(m) => m.get(&key).cloned(),
                                _ => None,
                            });
                            old.unwrap_or_default() + &val
                        } else {
                            val
                        };
                        let val = Var::apply_case(case, val);
                        if let Some(Var { val: Value::Assoc(map), .. }) = self.binding_mut(&a.name, global) {
                            map.insert(key, val);
                        }
                    }
                    if let Some(e) = mixed_err {
                        return Ok(Err(e));
                    }
                    return Ok(Ok(()));
                }
                // Fast path: plain non-append indexed array with no `[k]=` subscripts (`a=({1..20000})`).
                let has_sub = ws.iter().any(|w| split_compound_elem(w).is_some());
                if !has_sub && !a.append {
                    let expanded = self.expand_words(ws, io)?;
                    let mut is_int = false;
                    let mut case = 0u8;
                    if let Some(var) = self.binding(&a.name, global) {
                        if var.readonly {
                            return Ok(Err(err_readonly(&a.name)));
                        }
                        is_int = var.integer;
                        case = var.case;
                    }
                    let mut m = BTreeMap::new();
                    for (idx, mut val) in expanded.into_iter().enumerate() {
                        if is_int {
                            val = match self.eval_int_val(&val, false, None) {
                                Ok(s) => s,
                                Err(e) => return Ok(Err(e)),
                            };
                        }
                        val = Var::apply_case(case, val);
                        m.insert(idx, val);
                    }
                    if a.name == "PIPESTATUS" {
                        self.pipestatus_zero = false;
                    }
                    if let Some(var) = self.binding_mut(&a.name, global) {
                        var.val = Value::Arr(m);
                        var.unset = false;
                    } else {
                        self.globals.insert(a.name.clone(), Var { val: Value::Arr(m), ..Var::new(String::new()) });
                    }
                    return Ok(Ok(()));
                }
                let mut vals: Vec<(Option<i64>, bool, String)> = vec![];
                for w in ws {
                    if let Some((kw, app, vw)) = split_compound_elem(w) {
                        let i = self.arith_word(&kw, io)?;
                        let v = self.expand_nosplit(&vw, io)?;
                        vals.push((Some(i), app, v));
                        continue;
                    }
                    for s in self.expand_words(std::slice::from_ref(w), io)? {
                        vals.push((None, false, s));
                    }
                }
                // All expansions have completed. Update in-place for plain append/assign
                // without moving the BTreeMap out when no arithmetic or keyed subscripts apply.
                let mut is_int = false;
                let mut case = 0u8;
                let mut m = BTreeMap::new();
                if let Some(var) = self.binding_mut(&a.name, global) {
                    if var.readonly {
                        return Ok(Err(err_readonly(&a.name)));
                    }
                    is_int = var.integer;
                    case = var.case;
                    if !is_int && vals.iter().all(|(i, app, _)| i.is_none() && !app) {
                        if !a.append || var.unset {
                            var.val = Value::Arr(BTreeMap::new());
                        } else if let Value::Str(s) = &mut var.val {
                            let mut mm = BTreeMap::new();
                            mm.insert(0usize, std::mem::take(s));
                            var.val = Value::Arr(mm);
                        } else if let Value::Int(n) = var.val {
                            let mut mm = BTreeMap::new();
                            mm.insert(0usize, n.to_string());
                            var.val = Value::Arr(mm);
                        }
                        var.unset = false;
                        if let Value::Arr(map) = &mut var.val {
                            let mut next = map.keys().last().map_or(0, |k| k + 1);
                            for (_, _, v) in vals {
                                let v = Var::apply_case(case, v);
                                map.insert(next, v);
                                next += 1;
                            }
                        }
                        return Ok(Ok(()));
                    }
                    if a.append && !var.unset {
                        match &mut var.val {
                            Value::Arr(old) => m = std::mem::take(old),
                            Value::Str(s) => { m.insert(0usize, std::mem::take(s)); }
                            Value::Int(n) => { m.insert(0usize, n.to_string()); }
                            _ => {}
                        }
                    }
                }
                let mut next = m.keys().last().map_or(0, |k| k + 1);
                for (i, elem_append, v) in vals {
                    let idx = match i {
                        // `[-1]=v` counts from the end; before the first element bash reports
                        // "[-9]=v: bad array subscript" and skips it (no write to element 0)
                        Some(x) if x < 0 => {
                            let r = m.keys().last().map_or(0, |k| *k as i64 + 1) + x;
                            if r < 0 {
                                self.errf(io, format_args!("[{}]={}: bad array subscript", x, v));
                                continue;
                            }
                            r as usize
                        }
                        Some(x) => x as usize,
                        None => next,
                    };
                    let v = if is_int {
                        let old = if elem_append { m.get(&idx).cloned() } else { None };
                        match self.eval_int_val(&v, elem_append, old.as_deref()) {
                            Ok(s) => s,
                            Err(e) => {
                                if a.name == "PIPESTATUS" {
                                    self.pipestatus_zero = false;
                                }
                                if let Some(var) = self.binding_mut(&a.name, global) {
                                    var.val = Value::Arr(m);
                                    var.unset = false;
                                }
                                return Ok(Err(e));
                            }
                        }
                    } else if elem_append {
                        m.get(&idx).cloned().unwrap_or_default() + &v
                    } else {
                        v
                    };
                    let v = Var::apply_case(case, v);
                    m.insert(idx, v);
                    next = idx + 1;
                }
                if a.name == "PIPESTATUS" {
                    self.pipestatus_zero = false;
                }
                if let Some(v) = self.binding_mut(&a.name, global) {
                    v.val = Value::Arr(m);
                    v.unset = false;
                } else {
                    self.globals.insert(a.name.clone(), Var { val: Value::Arr(m), ..Var::new(String::new()) });
                }
                Ok(Ok(()))
            }
        }
    }

    pub fn get_elem(&self, name: &str, key: &str, idx: i64) -> Option<String> {
        match &self.lookup(name).filter(|v| !v.unset)?.val {
            Value::Str(s) => {
                if idx == 0 {
                    Some(s.clone())
                } else {
                    None
                }
            }
            Value::Int(n) => {
                if idx == 0 {
                    Some(n.to_string())
                } else {
                    None
                }
            }
            Value::Arr(m) => {
                let i = if idx < 0 {
                    let len = m.keys().last().map_or(0, |k| *k as i64 + 1);
                    len + idx
                } else {
                    idx
                };
                if i < 0 {
                    return None;
                }
                m.get(&(i as usize)).cloned()
            }
            Value::Assoc(m) => m.get(key).cloned(),
        }
    }

    /// Parse and run a trap action. Unlike `run_source`, a syntax error in the
    /// action is reported with bash's trap context prefix but does NOT abort the
    /// script or change the exit status: bash treats a malformed trap action as a
    /// failed trap command, not a fatal parse error. Only an explicit `exit N`
    /// inside the action propagates as `Flow::Exit`. RETURN actions are silent on
    /// parse errors, matching bash.
    fn run_trap_source(&mut self, cmd: &str, io: &mut Io, ctx: &str, line_base: usize) -> R<i32> {
        match crate::parser::parse_script_with_warnings(cmd) {
            Ok((parsed, warnings)) => {
                for (line, msg) in warnings {
                    let saved = self.line;
                    self.line = line;
                    self.errmsg(io, &msg);
                    self.line = saved;
                }
                if self.opts.noexec {
                    Ok(0)
                } else {
                    let mut st = self.status;
                    self.run_top_line(&parsed.items, io, false, &mut st)?;
                    Ok(st)
                }
            }
            Err(e) => {
                if !ctx.is_empty() {
                    let name = self.err_script_name();
                    // bash reports ERR/DEBUG trap parse errors relative to the line that
                    // triggered the trap (trigger + action line - 1); EXIT and signal
                    // traps use the action-internal line as is
                    let reported = if line_base > 0 && e.line > 0 { line_base + e.line - 1 } else { e.line };
                    io.errf(format_args!("{}: {}line {}: {}\n", name, ctx, reported, e.msg));
                }
                Ok(self.status)
            }
        }
    }

    /// Run the EXIT trap (once). Returns the exit status if the trap itself ran `exit N`.
    pub fn run_exit_trap(&mut self, io: &mut Io) -> Option<i32> {
        if self.exit_trap_done {
            return None;
        }
        if let Some(t) = self.traps.remove("EXIT") {
            self.exit_trap_done = true;
            if t.is_empty() {
                return None;
            }
            let st = self.status;
            self.rare.get_or_insert_with(Default::default).exit_trap_status = Some(st);
            let r = self.run_trap_source(&t, io, "exit trap: ", 0);
            if let Some(rare) = self.rare.as_mut() {
                rare.exit_trap_status = None;
            }
            self.status = st;
            self.traps.remove("EXIT");
            if let Err(Flow::Exit(n)) = r {
                return Some(n);
            }
        }
        None
    }

    /// Exit status for a fatal expansion error here (see `paren_sub`).
    pub fn fatal_status(&self) -> i32 {
        if self.paren_sub || self.opts.errexit {
            1
        } else {
            fatal_expansion_status()
        }
    }

    /// A copy of the shell for a subshell: own $BASHPID, traps reset (ignored signals stay ignored).
    pub fn subshell_clone(&self) -> Shell {
        let mut sub = self.clone();
        sub.subshell += 1;
        sub.loop_depth = 0;
        sub.exit_trap_done = false;
        sub.bare_exec_persisted = false;
        if let Some(rare) = sub.rare.as_mut() {
            rare.exit_trap_status = None;
            rare.temp_saved.clear();
            rare.pipe_outsubs.clear();
        }
        sub.bashpid = crate::jobs::synthetic_id();
        if !self.traps.is_empty() {
            sub.rare.get_or_insert_with(Default::default).subshell_traps = self.traps.clone();
        }
        sub.traps.retain(|k, v| {
            v.is_empty()
                || (self.opts.errtrace && k == "ERR")
                || (self.opts.functrace && (k == "DEBUG" || k == "RETURN"))
        });
        sub
    }

    /// Run a trap's command text with $? and $PIPESTATUS preserved; control flow propagates.
    pub fn run_trap(&mut self, name: &str, io: &mut Io) -> R<i32> {
        let cmd = match self.traps.get(name) {
            Some(c) if !c.is_empty() => c.clone(),
            _ => return Ok(0),
        };
        if self.in_trap {
            return Ok(0);
        }
        self.in_trap = true;
        let st = self.status;
        let line = self.line;
        let saved_ps = self.globals.get("PIPESTATUS").cloned();
        self.trap_line = Some(line);
        let base = if name == "ERR" || name == "DEBUG" { line } else { 0 };
        let r = self.run_trap_source(&cmd, io, trap_err_ctx(name), base);
        let trap_rc = match &r {
            Ok(c) => *c,
            Err(Flow::Return(n)) => *n,
            _ => self.status,
        };
        self.trap_line = None;
        self.in_trap = false;
        self.status = st;
        self.line = line;
        if let Some(ps) = saved_ps {
            self.pipestatus_zero = false;
            self.globals.insert("PIPESTATUS".into(), ps);
        }
        match r {
            Err(Flow::Exit(n)) => Err(Flow::Exit(n)),
            Err(Flow::Return(n)) => Err(Flow::Return(n)),
            Err(Flow::Break(n)) => Err(Flow::Break(n)),
            Err(Flow::Continue(n)) => Err(Flow::Continue(n)),
            _ => Ok(trap_rc),
        }
    }

    /// Synchronize signal-trap / ignored-signal flags to `crate::proc` (top-level shell only).
    pub fn sync_proc_traps(&self) {
        if self.subshell > 0 {
            return;
        }
        let has_any = self.traps.iter().any(|(k, _)| {
            k == "EXIT" || crate::jobs::sig_num(k).is_some()
        });
        crate::proc::set_has_trap(has_any);
        for &(num, name) in crate::jobs::SIGNALS {
            let ign = self.traps.get(name).is_some_and(|cmd| cmd.is_empty());
            crate::proc::set_sig_ignored(num, ign);
        }
    }

    /// Deliver any pending external soft/OS signals (`kill` / `timeout`) to this shell.
    pub fn check_pending_signals(&mut self, io: &mut Io) -> R<()> {
        if self.subshell > 0 {
            return Ok(());
        }
        while let Some(sig) = crate::proc::take_pending_signal() {
            let name = crate::jobs::sig_name(sig);
            match name.and_then(|n| self.traps.get(n).cloned()) {
                Some(cmd) if cmd.is_empty() => {}
                Some(_) => {
                    if let Some(n) = name {
                        self.run_trap(n, io)?;
                    }
                }
                None => {
                    flush_out();
                    return Err(Flow::Exit(128 + sig));
                }
            }
        }
        Ok(())
    }

    /// After a builtin: deliver a signal the script sent to itself (`kill -TERM $$`).
    #[inline]
    fn after_builtin(&mut self, io: &mut Io) -> R<()> {
        if crate::proc::has_pending_signal() {
            self.check_pending_signals(io)?;
        }
        if SELF_SIG_ANY.load(std::sync::atomic::Ordering::Relaxed) {
            self.after_builtin_self_sig(io)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn after_builtin_self_sig(&mut self, io: &mut Io) -> R<()> {
        let pend: Vec<String> = SIG_TRAP_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
        for cmd in pend {
            let st = self.status;
            let r = self.run_trap_source(&cmd, io, "trap: ", 0);
            self.status = st;
            if let Err(Flow::Exit(n)) = r {
                return Err(Flow::Exit(n));
            }
        }
        let sig = SELF_SIGNAL.with(|s| s.replace(0));
        if sig != 0 {
            flush_out();
            return Err(Flow::Exit(128 + sig));
        }
        Ok(())
    }
}

struct CondFastCap1 {
    anchored_start: bool,
    anchored_end: bool,
    prefix: Vec<u8>,
    class: Box<[bool; 256]>,
    suffix: Vec<u8>,
}

impl CondFastCap1 {
    /// Returns `Some((full_s, full_e, cap_s, cap_e))` if matched.
    #[inline]
    fn find(&self, hay: &str) -> Option<(usize, usize, usize, usize)> {
        let b = hay.as_bytes();
        let plen = self.prefix.len();
        let slen = self.suffix.len();
        if self.anchored_start && self.anchored_end {
            if b.len() <= plen + slen {
                return None;
            }
            if !b.starts_with(&self.prefix) || !b.ends_with(&self.suffix) {
                return None;
            }
            let cs = plen;
            let ce = b.len() - slen;
            if b[cs..ce].iter().all(|&x| self.class[x as usize]) {
                return Some((0, b.len(), cs, ce));
            }
            return None;
        }
        if self.anchored_start {
            if b.len() <= plen + slen || !b.starts_with(&self.prefix) {
                return None;
            }
            let cs = plen;
            let mut ce = cs;
            while ce < b.len() && self.class[b[ce] as usize] {
                ce += 1;
            }
            if ce > cs && b[ce..].starts_with(&self.suffix) {
                return Some((0, ce + slen, cs, ce));
            }
            return None;
        }
        let mut pos = 0usize;
        while pos < b.len() {
            let rel = memchr::memmem::find(&b[pos..], &self.prefix)?;
            let hit = pos + rel;
            let cs = hit + plen;
            let mut ce = cs;
            while ce < b.len() && self.class[b[ce] as usize] {
                ce += 1;
            }
            if ce > cs && b[ce..].starts_with(&self.suffix) {
                let me = ce + slen;
                if !self.anchored_end || me == b.len() {
                    return Some((hit, me, cs, ce));
                }
            }
            pos = hit + 1;
        }
        None
    }
}

fn parse_cond_fast_cap1(pat: &str, nocase: bool) -> Option<CondFastCap1> {
    if nocase || pat.is_empty() {
        return None;
    }
    let mut bs = pat.as_bytes();
    let anchored_start = if bs.first() == Some(&b'^') {
        bs = &bs[1..];
        true
    } else {
        false
    };
    let anchored_end = if bs.last() == Some(&b'$') {
        bs = &bs[..bs.len() - 1];
        true
    } else {
        false
    };
    let is_meta = |b: u8| b < 0x20 || b >= 0x80 || b"^$.[]|()*+?{}\\".contains(&b);
    let mut i = 0usize;
    let mut prefix = Vec::new();
    while i < bs.len() && bs[i] != b'(' {
        if is_meta(bs[i]) {
            return None;
        }
        prefix.push(bs[i]);
        i += 1;
    }
    if i + 5 > bs.len() || bs[i] != b'(' || bs[i + 1] != b'[' {
        return None;
    }
    i += 2;
    if bs.get(i) == Some(&b'^') {
        return None;
    }
    let mut lut = [false; 256];
    let body_start = i;
    while i < bs.len() {
        let b = bs[i];
        if b == b']' && i > body_start {
            break;
        }
        if b == b'\\' || b >= 0x80 || (b == b'[' && bs.get(i + 1) == Some(&b':')) {
            return None;
        }
        if bs.get(i + 1) == Some(&b'-') && bs.get(i + 2).is_some_and(|&hi| hi != b']' && hi < 0x80 && hi != b'\\') {
            let hi = bs[i + 2];
            if b > hi {
                return None;
            }
            for c in b..=hi {
                lut[c as usize] = true;
            }
            i += 3;
        } else {
            lut[b as usize] = true;
            i += 1;
        }
    }
    if i + 3 > bs.len() || bs[i] != b']' || bs[i + 1] != b'+' || bs[i + 2] != b')' {
        return None;
    }
    i += 3;
    let mut suffix = Vec::new();
    while i < bs.len() {
        if is_meta(bs[i]) {
            return None;
        }
        suffix.push(bs[i]);
        i += 1;
    }
    if !lut.iter().any(|&v| v) {
        return None;
    }
    if !anchored_start && prefix.is_empty() {
        return None;
    }
    if !(anchored_start && anchored_end) && !suffix.is_empty() && lut[suffix[0] as usize] {
        return None;
    }
    if !anchored_start && anchored_end && !suffix.is_empty() {
        return None;
    }
    Some(CondFastCap1 { anchored_start, anchored_end, prefix, class: Box::new(lut), suffix })
}

struct CondRegex {
    re: regex::Regex,
    posix_alts: Option<(usize, Vec<(regex::Regex, Vec<usize>)>)>,
    fast_cap1: Option<CondFastCap1>,
    fixed_cap1: Option<(usize, usize)>,
    cap_locs: std::cell::RefCell<Option<regex::CaptureLocations>>,
}

/// If `pat` is case-sensitive and has the shape `PREFIX(INNER)SUFFIX` with plain literal
/// `PREFIX`/`SUFFIX` and a single non-nested capturing group `(INNER)`, returns `Some((pre, suf))`
/// so `[[ $s =~ pat ]]` can use pure-DFA `find` instead of the NFA capture engine.
fn cond_single_fixed_cap1(pat: &str, nocase: bool) -> Option<(usize, usize)> {
    if nocase {
        return None;
    }
    let bs = pat.as_bytes();
    let mut open = None;
    for (i, &b) in bs.iter().enumerate() {
        if b == b'(' {
            open = Some(i);
            break;
        }
        if b >= 0x80 || b == b'\n' || b"^$.[]|)*+?{}\\".contains(&b) {
            return None;
        }
    }
    let open = open?;
    if bs.get(open + 1) == Some(&b'?') {
        return None;
    }
    let mut i = open + 1;
    let mut in_class = false;
    let mut close = None;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    if bs.get(i + 1) == Some(&b'^') {
                        i += 1;
                    }
                    if bs.get(i + 1) == Some(&b']') {
                        i += 1;
                    }
                }
                b'(' => return None,
                b')' => {
                    close = Some(i);
                    break;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let close = close?;
    let suffix = &bs[close + 1..];
    if suffix.iter().any(|&b| b >= 0x80 || b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    Some((open, suffix.len()))
}

thread_local! {
    /// emptied function-local variable tables, reused by call_function
    static FRAME_POOL: std::cell::RefCell<Vec<HashMap<String, Var>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// emptied positional-argument Vecs, reused by call_function_owned
    static POS_POOL: std::cell::RefCell<Vec<Vec<String>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// bounded O(1) cache for `[[ =~ ]]` compiled regexes (avoids recompiling and preserves DFA cache via Rc)
    static COND_RE_CACHE: std::cell::RefCell<crate::applets::grep::BoundedReCache<Option<std::rc::Rc<CondRegex>>>> =
        std::cell::RefCell::new(crate::applets::grep::BoundedReCache::new(2048));
    /// bounded O(1) cache for literal glob patterns in `[[ == ]]` and `case`
    static COND_GLOB_CACHE: std::cell::RefCell<crate::applets::grep::BoundedReCache<std::rc::Rc<crate::pattern::Pattern>>> =
        std::cell::RefCell::new(crate::applets::grep::BoundedReCache::new(1024));
}

#[inline]
fn fmt_i64_bytes(n: i64, dst: &mut [u8]) -> usize {
    let mut tmp = [0u8; 24];
    let mut v = n.unsigned_abs();
    let mut pos = tmp.len();
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        pos -= 1;
        tmp[pos] = b'-';
    }
    let len = tmp.len() - pos;
    dst[..len].copy_from_slice(&tmp[pos..]);
    len
}

fn cond_glob_get(raw: &str, nocase: bool) -> std::rc::Rc<crate::pattern::Pattern> {
    COND_GLOB_CACHE.with(|c| {
        if let Some(hit) = c.borrow().get(raw, nocase) {
            return hit;
        }
        let chars: Vec<(char, bool)> = raw.chars().map(|ch| (ch, false)).collect();
        let mut pat = crate::pattern::compile(&chars);
        pat.nocase = nocase;
        let rc = std::rc::Rc::new(pat);
        c.borrow_mut().insert(raw, nocase, rc.clone());
        rc
    })
}

#[inline]
fn is_plain_reg_ident(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    if !b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_') {
        return false;
    }
    !matches!(
        name,
        "RANDOM" | "SRANDOM" | "EPOCHSECONDS" | "EPOCHREALTIME" | "_" | "SECONDS" | "LINENO"
        | "BASHPID" | "BASH_SUBSHELL" | "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO"
        | "SHELLOPTS" | "BASHOPTS" | "DIRSTACK" | "BASH_EXECUTION_STRING"
        | "OPTIND" | "PATH" | "IFS" | "FUNCNEST" | "PIPESTATUS"
    )
}

#[inline]
fn fast_case_lit_match(subject: &str, pat: &str, extglob: bool, nocase: bool) -> Option<bool> {
    let pb = pat.as_bytes();
    if pb == b"*" {
        return Some(true);
    }
    let has_meta = |s: &[u8]| {
        s.iter().any(|&b| {
            matches!(b, b'*' | b'?' | b'[' | b'\\') || (extglob && b == b'(')
        })
    };
    if !has_meta(pb) {
        if !nocase {
            return Some(subject == pat);
        }
        if subject.is_ascii() && pat.is_ascii() {
            return Some(subject.eq_ignore_ascii_case(pat));
        }
        return None;
    }
    if nocase {
        return None;
    }
    if pb[0] == b'*' {
        let rest = &pb[1..];
        if !rest.is_empty() && rest[rest.len() - 1] == b'*' {
            let mid = &rest[..rest.len() - 1];
            if !has_meta(mid) {
                return Some(mid.is_empty() || memchr::memmem::find(subject.as_bytes(), mid).is_some());
            }
        } else if !has_meta(rest) {
            return Some(subject.as_bytes().ends_with(rest));
        }
    } else if pb[pb.len() - 1] == b'*' {
        let pre = &pb[..pb.len() - 1];
        if !has_meta(pre) {
            return Some(subject.as_bytes().starts_with(pre));
        }
    }
    None
}

fn cond_regex_get(raw: &str, nocase: bool) -> Option<std::rc::Rc<CondRegex>> {
    COND_RE_CACHE.with(|c| {
        if let Some(hit) = c.borrow().get(raw, nocase) {
            return hit;
        }
        let pat = crate::applets::grep::ere_to_rust(raw);
        let src = if nocase { format!("(?i){}", pat) } else { pat.clone() };
        let compiled = regex::Regex::new(&src).ok().map(|re| {
            let posix_alts = crate::applets::grep::expand_posix_alts_caps(raw, 64).and_then(|(total_caps, branches)| {
                let mut v = Vec::with_capacity(branches.len());
                for (b, map) in branches {
                    let bp = crate::applets::grep::ere_to_rust(&b);
                    let bs = if nocase { format!("(?i){}", bp) } else { bp };
                    let bre = regex::Regex::new(&bs).ok()?;
                    if bre.captures_len() != map.len() {
                        return None;
                    }
                    v.push((bre, map));
                }
                Some((total_caps, v))
            });
            let fast_cap1 = if posix_alts.is_none() {
                parse_cond_fast_cap1(&pat, nocase)
            } else {
                None
            };
            let fixed_cap1 = if posix_alts.is_none() && fast_cap1.is_none() {
                cond_single_fixed_cap1(&pat, nocase)
            } else {
                None
            };
            std::rc::Rc::new(CondRegex { re, posix_alts, fast_cap1, fixed_cap1, cap_locs: std::cell::RefCell::new(None) })
        });
        c.borrow_mut().insert(raw, nocase, compiled.clone());
        compiled
    })
}

fn set_rematch_from_spans(sh: &mut Shell, hay: &str, spans: &[Option<(usize, usize)>]) {
    let n = spans.len();
    if let Some(Var { val: Value::Arr(arr), readonly: false, case: 0, nref: false, unset, .. }) =
        sh.lookup_mut("BASH_REMATCH")
    {
        *unset = false;
        for (i, sp) in spans.iter().enumerate() {
            let text = sp.map_or("", |(s, e)| &hay[s..e]);
            if let Some(slot) = arr.get_mut(&i) {
                slot.clear();
                slot.push_str(text);
            } else {
                arr.insert(i, text.to_string());
            }
        }
        if arr.len() > n {
            arr.split_off(&n);
        }
        return;
    }
    let v: Vec<String> = spans
        .iter()
        .map(|sp| sp.map_or(String::new(), |(s, e)| hay[s..e].to_string()))
        .collect();
    let _ = sh.set_array("BASH_REMATCH", v);
}

fn set_rematch_pair(sh: &mut Shell, s0: &str, s1: &str) {
    if let Some(Var { val: Value::Arr(arr), readonly: false, case: 0, nref: false, unset, .. }) =
        sh.lookup_mut("BASH_REMATCH")
    {
        *unset = false;
        for (i, text) in [(0usize, s0), (1usize, s1)] {
            if let Some(slot) = arr.get_mut(&i) {
                slot.clear();
                slot.push_str(text);
            } else {
                arr.insert(i, text.to_string());
            }
        }
        if arr.len() > 2 {
            arr.split_off(&2);
        }
        return;
    }
    let _ = sh.set_array("BASH_REMATCH", vec![s0.to_string(), s1.to_string()]);
}

fn set_rematch_from_locs(sh: &mut Shell, hay: &str, locs: &regex::CaptureLocations) {
    let n = locs.len();
    if let Some(Var { val: Value::Arr(arr), readonly: false, case: 0, nref: false, unset, .. }) =
        sh.lookup_mut("BASH_REMATCH")
    {
        *unset = false;
        for i in 0..n {
            let text = locs.get(i).map_or("", |(s, e)| &hay[s..e]);
            if let Some(slot) = arr.get_mut(&i) {
                slot.clear();
                slot.push_str(text);
            } else {
                arr.insert(i, text.to_string());
            }
        }
        if arr.len() > n {
            arr.split_off(&n);
        }
        return;
    }
    let v: Vec<String> = (0..n)
        .map(|i| locs.get(i).map_or(String::new(), |(s, e)| hay[s..e].to_string()))
        .collect();
    let _ = sh.set_array("BASH_REMATCH", v);
}

fn set_rematch_single(sh: &mut Shell, s: &str) {
    if let Some(Var { val: Value::Arr(arr), readonly: false, case: 0, nref: false, unset, .. }) =
        sh.lookup_mut("BASH_REMATCH")
    {
        *unset = false;
        if let Some(slot) = arr.get_mut(&0) {
            slot.clear();
            slot.push_str(s);
        } else {
            arr.insert(0, s.to_string());
        }
        if arr.len() > 1 {
            arr.split_off(&1);
        }
        return;
    }
    let _ = sh.set_array("BASH_REMATCH", vec![s.to_string()]);
}

fn clear_rematch(sh: &mut Shell) {
    if let Some(Var { val: Value::Arr(arr), readonly: false, case: 0, nref: false, unset, .. }) =
        sh.lookup_mut("BASH_REMATCH")
    {
        *unset = false;
        arr.clear();
        return;
    }
    let _ = sh.set_array("BASH_REMATCH", vec![]);
}

fn posix_spans_better(cand: &[Option<(usize, usize)>], best: &[Option<(usize, usize)>]) -> bool {
    let (cs0, ce0) = cand[0].unwrap();
    let (bs0, be0) = best[0].unwrap();
    if cs0 != bs0 {
        return cs0 < bs0;
    }
    if ce0 != be0 {
        return ce0 > be0;
    }
    let n = cand.len().min(best.len());
    for i in 1..n {
        match (cand[i], best[i]) {
            (Some((cs, ce)), Some((bs, be))) if (ce - cs) != (be - bs) => {
                return (ce - cs) > (be - bs);
            }
            (Some(_), None) => return true,
            (None, Some(_)) => return false,
            _ => {}
        }
    }
    false
}

fn cond_regex_match(sh: &mut Shell, io: &Io, l: &str, re_raw: &str, nocase: bool) -> Option<bool> {
    match cond_regex_get(re_raw, nocase) {
        Some(cr) => {
            if let Some((total_caps, ref alts)) = cr.posix_alts {
                let mut best: Option<Vec<Option<(usize, usize)>>> = None;
                let mut cand: Vec<Option<(usize, usize)>> = vec![None; total_caps];
                for (alt, map) in alts {
                    let mut locs = alt.capture_locations();
                    if alt.captures_read(&mut locs, l).is_some() {
                        cand.fill(None);
                        for (li, &gi) in map.iter().enumerate() {
                            cand[gi] = locs.get(li);
                        }
                        if best.as_ref().is_none_or(|b| posix_spans_better(&cand, b)) {
                            best = Some(cand.clone());
                        }
                    }
                }
                match best {
                    Some(spans) => {
                        set_rematch_from_spans(sh, l, &spans);
                        Some(true)
                    }
                    None => {
                        clear_rematch(sh);
                        Some(false)
                    }
                }
            } else if let Some(ref fc) = cr.fast_cap1 {
                match fc.find(l) {
                    Some((fs, fe, cs, ce)) => {
                        set_rematch_pair(sh, &l[fs..fe], &l[cs..ce]);
                        Some(true)
                    }
                    None => {
                        clear_rematch(sh);
                        Some(false)
                    }
                }
            } else if cr.re.captures_len() == 1 {
                match cr.re.find(l) {
                    Some(m) => {
                        set_rematch_single(sh, m.as_str());
                        Some(true)
                    }
                    None => {
                        clear_rematch(sh);
                        Some(false)
                    }
                }
            } else if let Some((pre, suf)) = cr.fixed_cap1 {
                match cr.re.find(l) {
                    Some(m) => {
                        let (ms, me) = (m.start(), m.end());
                        set_rematch_pair(sh, &l[ms..me], &l[ms + pre..me - suf]);
                        Some(true)
                    }
                    None => {
                        clear_rematch(sh);
                        Some(false)
                    }
                }
            } else {
                let mut locs = cr.cap_locs.borrow_mut().take().unwrap_or_else(|| cr.re.capture_locations());
                let matched = cr.re.captures_read(&mut locs, l).is_some();
                if matched {
                    set_rematch_from_locs(sh, l, &locs);
                } else {
                    clear_rematch(sh);
                }
                *cr.cap_locs.borrow_mut() = Some(locs);
                Some(matched)
            }
        }
        None => {
            sh.errf(io, format_args!("[[: invalid regular expression '{}'", re_raw));
            None
        }
    }
}

static TEMPS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A pending `>(cmd)`: cmd runs with the file as its stdin once the command that wrote the file
/// is done. `seq` orders the entries, `thread` is the thread (pipeline stage, command
/// substitution reader side…) that expanded it, and `persistent` marks one opened by a bare
/// `exec >(…)`, whose file stays the shell's output until the shell (or subshell) ends.
struct OutSub {
    seq: u64,
    thread: std::thread::ThreadId,
    persistent: bool,
    path: PathBuf,
    prog: Arc<Program>,
    sh: Shell,
    io: Io,
}
static OUTSUBS: Mutex<Vec<OutSub>> = Mutex::new(Vec::new());
static OUTSUB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// entries in OUTSUBS: lets every command skip the lock when there are none (the usual case)
static OUTSUB_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn register_temp(p: PathBuf) {
    TEMPS.lock().unwrap().push(p);
}

pub fn register_outsub(p: PathBuf, prog: Arc<Program>, sh: Shell, io: Io) {
    let seq = OUTSUB_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let thread = std::thread::current().id();
    let mut v = OUTSUBS.lock().unwrap();
    v.push(OutSub { seq, thread, persistent: false, path: p, prog, sh, io });
    OUTSUB_PENDING.store(v.len(), std::sync::atomic::Ordering::SeqCst);
}

/// The sequence number the next `>(cmd)` will get: a command notes it before it runs, and
/// afterwards hands it to `run_outsubs_since` / `persist_outsubs_since`.
#[inline]
pub fn outsub_mark() -> u64 {
    OUTSUB_SEQ.load(std::sync::atomic::Ordering::Acquire)
}

fn run_outsub(o: OutSub) {
    let OutSub { path, prog, mut sh, io, .. } = o;
    if let Ok(f) = File::open(&path) {
        let mut io2 = io.clone();
        io2.fds[0] = Some(Arc::new(f));
        let _um = crate::umask::scope(sh.umask);
        let _ = sh.run_program(&prog, &mut io2);
        flush_out();
        sh.finish_procsub_jobs(&mut io2);
    }
    // `io` (and with it any pipe write end the consumer writes to) is dropped here, so a reader
    // downstream (`| wc`, `$(…)`) sees end of file
}

/// Run the `>(cmd)` consumers this thread registered since `mark` (the writer is done with
/// their files). `with_persistent` also runs those kept by a bare `exec`: used when a subshell,
/// a pipeline stage or a command substitution ends, as its `exec` redirections end with it.
/// Before 1.0.3 they all ran only when flash-sh exited, while still holding the Io they were
/// expanded in: `x=$(echo hi > >(cat))` and `echo x | tee >(cat) | cat` waited for ever.
#[inline]
pub fn run_outsubs_since(mark: u64, with_persistent: bool) {
    if OUTSUB_PENDING.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    run_outsubs_since_slow(mark, with_persistent);
}

#[cold]
#[inline(never)]
fn run_outsubs_since_slow(mark: u64, with_persistent: bool) {
    let me = std::thread::current().id();
    let mine: Vec<OutSub> = {
        let mut v = OUTSUBS.lock().unwrap();
        let mut keep = Vec::with_capacity(v.len());
        let mut mine = vec![];
        for o in v.drain(..) {
            if o.thread == me && o.seq >= mark && (with_persistent || !o.persistent) {
                mine.push(o);
            } else {
                keep.push(o);
            }
        }
        *v = keep;
        OUTSUB_PENDING.store(v.len(), std::sync::atomic::Ordering::SeqCst);
        mine
    };
    for o in mine {
        run_outsub(o);
    }
}

/// `exec >(cmd)` (no command): the file stays open as the shell's output, so its consumer waits
/// until the shell or subshell ends.
pub fn persist_outsubs_since(mark: u64) {
    if OUTSUB_PENDING.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        return;
    }
    let me = std::thread::current().id();
    for o in OUTSUBS.lock().unwrap().iter_mut() {
        if o.thread == me && o.seq >= mark {
            o.persistent = true;
        }
    }
}

/// Run pending `>(cmd)` consumers (with their file as stdin) and delete temp files.
pub fn flush_procsubs() {
    loop {
        let subs: Vec<OutSub> = std::mem::take(&mut *OUTSUBS.lock().unwrap());
        OUTSUB_PENDING.store(0, std::sync::atomic::Ordering::SeqCst);
        if subs.is_empty() {
            break;
        }
        for o in subs {
            run_outsub(o);
        }
    }
    for p in std::mem::take(&mut *TEMPS.lock().unwrap()) {
        let _ = std::fs::remove_file(p);
    }
}

/// Monotonic flag set once `kill` sends a self-signal so `after_builtin` skips TLS checks in normal scripts.
pub static SELF_SIG_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    /// trap commands for signals the script sent to itself, run after the current builtin
    pub static SIG_TRAP_PENDING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// a signal the script sent to itself with no trap: the shell (or subshell) ends with 128+sig
    pub static SELF_SIGNAL: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// Split a compound array word `[key]=val` or `[key]+=val` into `(key_word, append, val_word)`.
fn split_compound_elem(w: &Word) -> Option<(Word, bool, Word)> {
    let WordPart::Lit(first) = w.parts.first()? else { return None };
    if !first.starts_with('[') {
        return None;
    }
    let mut key_parts: Vec<WordPart> = Vec::new();
    let mut depth = 0usize;
    for (pi, part) in w.parts.iter().enumerate() {
        if let WordPart::Lit(s) = part {
            let bytes = s.as_bytes();
            let start = if pi == 0 { depth = 1; 1 } else { 0 };
            let mut i = start;
            while i < bytes.len() {
                match bytes[i] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            let (append, val_off) = if bytes.get(i + 1) == Some(&b'=') {
                                (false, i + 2)
                            } else if bytes.get(i + 1) == Some(&b'+') && bytes.get(i + 2) == Some(&b'=') {
                                (true, i + 3)
                            } else {
                                return None;
                            };
                            if i > start {
                                key_parts.push(WordPart::Lit(s[start..i].to_owned()));
                            }
                            let mut val_parts = Vec::new();
                            if val_off < s.len() {
                                val_parts.push(WordPart::Lit(s[val_off..].to_owned()));
                            }
                            val_parts.extend_from_slice(&w.parts[pi + 1..]);
                            return Some((Word { parts: key_parts }, append, Word { parts: val_parts }));
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            if start < s.len() {
                key_parts.push(WordPart::Lit(s[start..].to_owned()));
            }
        } else {
            key_parts.push(part.clone());
        }
    }
    None
}

fn word_may_mutate(w: &Word) -> bool {
    w.parts.iter().any(|p| match p {
        WordPart::Arith(_) | WordPart::CmdSub(_) => true,
        WordPart::DQ(inner) => inner.iter().any(|x| match x {
            WordPart::Arith(_) | WordPart::CmdSub(_) => true,
            WordPart::Param(pe) => param_may_mutate(pe),
            _ => false,
        }),
        WordPart::Param(pe) => param_may_mutate(pe),
        _ => false,
    })
}

fn param_may_mutate(pe: &ParamExp) -> bool {
    matches!(pe.op, ParamOp::Assign(..) | ParamOp::Substr(..))
        || matches!(&pe.sub, Subscript::Index(w) if word_may_mutate(w))
        || match &pe.op {
            ParamOp::Default(_, w) | ParamOp::Alt(_, w) | ParamOp::Error(_, w)
            | ParamOp::RemPrefix(_, w) | ParamOp::RemSuffix(_, w) => word_may_mutate(w),
            ParamOp::Replace(_, p, r) => word_may_mutate(p) || word_may_mutate(r),
            ParamOp::Case(_, _, Some(w)) => word_may_mutate(w),
            ParamOp::IndirectOp(inner) => matches!(**inner, ParamOp::Assign(..)),
            _ => false,
        }
}

fn redirs_may_mutate(redirs: &[Redir]) -> bool {
    redirs.iter().any(|r| {
        word_may_mutate(&r.target)
            || r.heredoc.as_ref().and_then(|s| s.get()).is_some_and(word_may_mutate)
    })
}

/// Applet pipelines keep only the parent end. Neither original pipe end is
/// inheritable; the child receives its end through the normal stdio path.
pub(crate) fn spawn_piped(
    cmd: &mut std::process::Command,
    io: &Io,
    fd: usize,
) -> std::io::Result<(proc::Child, File)> {
    let (read, write) = make_pipe()?;
    let (child_end, parent_end) = if fd == 0 { (read, write) } else { (write, read) };
    let mut streams = io.clone();
    streams.fds[fd] = Some(Arc::new(child_end));
    let child = spawn_with_io(cmd, &streams, proc::CommandKind::External)?;
    Ok((child, parent_end))
}

pub(crate) fn spawn_with_io(
    cmd: &mut std::process::Command,
    io: &Io,
    kind: proc::CommandKind,
) -> std::io::Result<proc::Child> {
    spawn_with_io_keep(cmd, io, kind, None)
}

pub(crate) fn spawn_with_io_keep(
    cmd: &mut std::process::Command,
    io: &Io,
    kind: proc::CommandKind,
    keep_desc: Option<bool>,
) -> std::io::Result<proc::Child> {
    // the child (and whatever it leaves running) can read these: settle `read`'s window first
    // and never defer its hand-back on them again
    builtins::hand_off(io);
    flush_out();
    proc::configure(cmd);
    #[cfg(windows)]
    let c = proc::spawn(cmd, io, kind, keep_desc)?;
    #[cfg(not(windows))]
    let c = {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        let _ = (kind, keep_desc);
        let mk = |f: &Option<Fd>| -> std::io::Result<Stdio> {
            match f {
                Some(f) => Ok(Stdio::from(f.try_clone()?)),
                None => Ok(Stdio::null()),
            }
        };
        cmd.stdin(mk(&io.fds[0])?)
            .stdout(mk(&io.fds[1])?)
            .stderr(mk(&io.fds[2])?);
        let mut keep_extra: Vec<(i32, File)> = Vec::new();
        for fd_num in 3..10usize {
            if let Some(f) = io.fds[fd_num].as_deref() {
                keep_extra.push((fd_num as i32, f.try_clone()?));
            }
        }
        if let Some(extra) = io.extra.as_deref() {
            for (fd_num, f) in extra {
                if *fd_num >= 3 && *fd_num <= 1023 {
                    keep_extra.push((*fd_num as i32, f.try_clone()?));
                }
            }
        }
        if !keep_extra.is_empty() {
            let high_fds: Vec<String> = keep_extra
                .iter()
                .filter(|(t, _)| *t >= 10)
                .map(|(t, _)| t.to_string())
                .collect();
            if !high_fds.is_empty() {
                cmd.env("FLASH_SH_EXTRA_FDS", high_fds.join(","));
            }
            let mut pair_buf = [(0i32, 0i32); 64];
            let pair_len = keep_extra.len().min(pair_buf.len());
            for (slot, (t, f)) in pair_buf.iter_mut().zip(keep_extra.iter()).take(pair_len) {
                *slot = (*t, f.as_raw_fd());
            }
            unsafe {
                cmd.pre_exec(move || {
                    // Stack-only (async-signal-safe, zero heap allocation after fork).
                    let mut work = pair_buf;
                    let n = pair_len;
                    let mut max_fd = 3i32;
                    for &(t, s) in &work[..n] {
                        if t >= max_fd { max_fd = t + 1; }
                        if s >= max_fd { max_fd = s + 1; }
                    }
                    // Relocate any source fd that matches another pair's target fd so cycles
                    // (e.g. 3<->4) and chains never clobber an uncopied source.
                    for i in 0..n {
                        let target = work[i].0;
                        for j in 0..n {
                            if j != i && work[j].1 == target {
                                let moved = libc::fcntl(work[j].1, libc::F_DUPFD_CLOEXEC, max_fd);
                                if moved < 0 {
                                    return Err(std::io::Error::last_os_error());
                                }
                                work[j].1 = moved;
                                max_fd = moved + 1;
                            }
                        }
                    }
                    for &(target, src) in &work[..n] {
                        if src != target {
                            if libc::dup2(src, target) < 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                        }
                        let fl = libc::fcntl(target, libc::F_GETFD);
                        if fl >= 0 {
                            let _ = libc::fcntl(target, libc::F_SETFD, fl & !libc::FD_CLOEXEC);
                        }
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn()?;
        drop(keep_extra);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        child
    };
    proc::register(&c);
    crate::jobs::note_child(c.id());
    Ok(c)
}

/// On Windows, when a script invokes `/bin/<cmd>`, `/usr/bin/<cmd>`, or `/usr/local/bin/<cmd>`
/// and no physical executable exists there, extract `<cmd>` so POSIX standard utilities resolve
/// cleanly without requiring Git Bash / MSYS2.
pub(crate) fn win_unix_bin_cmd(name: &str) -> Option<&str> {
    if !path::IS_WIN {
        return None;
    }
    for prefix in ["/bin/", "/usr/bin/", "/usr/local/bin/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if !rest.is_empty() && !rest.contains(['/', '\\']) {
                return Some(rest);
            }
        }
    }
    None
}

struct CmdCache {
    path: String,
    cwd: PathBuf,
    /// `Some(path)` = cached external executable on PATH; `None` = cached `path_first` applet fallback.
    map: Vec<(String, Option<PathBuf>)>,
}

static CMD_CACHE: Mutex<Option<CmdCache>> = Mutex::new(None);

fn path_has_relative(pathv: &str) -> bool {
    split_path_list(pathv).iter().any(|d| d.is_empty() || !(d.starts_with('/') || std::path::Path::new(d).is_absolute()))
}

fn cmd_cache_get(pathv: &str, cwd: &std::path::Path, name: &str) -> Option<Option<PathBuf>> {
    let g = CMD_CACHE.lock().ok()?;
    let c = g.as_ref()?;
    if c.path != pathv || (c.cwd != cwd && path_has_relative(pathv)) {
        return None;
    }
    let (_, entry) = c.map.iter().find(|(k, _)| k == name)?;
    match entry {
        Some(p) => {
            if p.is_file() {
                Some(Some(p.clone()))
            } else {
                None
            }
        }
        None => Some(None),
    }
}

fn cmd_cache_put(pathv: &str, cwd: &std::path::Path, name: &str, p: Option<&std::path::Path>) {
    if let Ok(mut g) = CMD_CACHE.lock() {
        let fresh = match g.as_ref() {
            Some(c) => c.path != pathv || c.cwd != cwd,
            None => true,
        };
        if fresh {
            *g = Some(CmdCache { path: pathv.to_string(), cwd: cwd.to_path_buf(), map: Vec::new() });
        }
        if let Some(c) = g.as_mut() {
            let val = p.map(|x| x.to_path_buf());
            if let Some(slot) = c.map.iter_mut().find(|(k, _)| k == name) {
                slot.1 = val;
            } else {
                c.map.push((name.to_string(), val));
            }
        }
    }
}

/// `hash -r`: forget remembered command locations.
pub fn cmd_cache_clear() {
    if let Ok(mut g) = CMD_CACHE.lock() {
        *g = None;
    }
}

/// Path of our own executable (cached: applets re-run it).
fn self_exe() -> Result<PathBuf, String> {
    static EXE: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().map_err(|e| e.to_string())).clone()
}

pub fn io_err_text(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".into(),
        std::io::ErrorKind::IsADirectory => "Is a directory".into(),
        _ => {
            let s = e.to_string();
            match s.find(" (os error") {
                Some(i) => s[..i].to_string(),
                None => s,
            }
        }
    }
}

pub fn split_path_list(v: &str) -> Vec<String> {
    if path::IS_WIN {
        let mut out = vec![];
        for piece in v.split(';') {
            if !piece.contains(':') {
                out.push(piece.to_string());
                continue;
            }
            // Split on ':' except when it is a Windows drive prefix like `C:\...` or `C:/...`
            let bytes = piece.as_bytes();
            let mut start = 0usize;
            let mut i = 0usize;
            while i < bytes.len() {
                if bytes[i] == b':' {
                    let is_drive = i == start + 1
                        && bytes[start].is_ascii_alphabetic()
                        && (i + 1 == bytes.len() || bytes[i + 1] == b'\\' || bytes[i + 1] == b'/');
                    if !is_drive {
                        out.push(piece[start..i].to_string());
                        start = i + 1;
                    }
                }
                i += 1;
            }
            out.push(piece[start..].to_string());
        }
        out
    } else {
        v.split(':').map(|s| s.to_string()).collect()
    }
}

fn pathext(sh: &Shell) -> Vec<String> {
    sh.get_str("PATHEXT")
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn temp_path(temps: &[(String, String)]) -> Option<&str> {
    temps.iter().rev().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str())
}

fn find_exe_variant(p: &std::path::Path, sh: &Shell) -> Option<PathBuf> {
    if !path::IS_WIN {
        if p.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = p.metadata() {
                    if m.permissions().mode() & 0o111 == 0 {
                        return None;
                    }
                }
            }
            return Some(p.to_path_buf());
        }
        return None;
    }
    let exts = pathext(sh);
    let has_ext = p
        .extension()
        .map(|e| exts.contains(&format!(".{}", e.to_string_lossy().to_ascii_lowercase())))
        .unwrap_or(false);
    if has_ext && p.is_file() {
        return Some(p.to_path_buf());
    }
    for e in &exts {
        let mut s = p.as_os_str().to_owned();
        s.push(e);
        let c = PathBuf::from(s);
        if c.is_file() {
            return Some(c);
        }
    }
    // extension-less script with a shebang
    if p.is_file() && shebang_for(p, sh).is_some() {
        return Some(p.to_path_buf());
    }
    None
}

/// Windows only: how to run a `#!` script. Returns (program, extra args).
fn shebang_for(p: &std::path::Path, sh: &Shell) -> Option<(PathBuf, Vec<String>)> {
    thread_local! {
        static SHEBANG_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            SHEBANG_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let depth = SHEBANG_DEPTH.with(|d| {
        let cur = d.get();
        d.set(cur + 1);
        cur
    });
    let _guard = Guard;
    if depth >= 8 {
        return None;
    }
    let mut f = File::open(p).ok()?;
    let mut buf = [0u8; 256];
    let n = f.read(&mut buf).ok()?;
    if n < 2 || &buf[..2] != b"#!" {
        return None;
    }
    let line = String::from_utf8_lossy(&buf[2..n]);
    let line = line.lines().next()?.trim().to_string();
    let mut parts = line.split_whitespace().map(|s| s.to_string());
    let mut prog = parts.next()?;
    let mut rest: Vec<String> = parts.collect();
    let base = |s: &str| s.rsplit(['/', '\\']).next().unwrap_or(s).to_string();
    if base(&prog) == "env" && !rest.is_empty() {
        prog = rest.remove(0);
        while rest.first().map_or(false, |a| a.starts_with('-')) {
            rest.remove(0);
        }
    }
    let b = base(&prog);
    if matches!(b.as_str(), "sh" | "bash" | "dash" | "zsh" | "flash-sh") {
        return Some((std::env::current_exe().ok()?, rest));
    }
    let candidates = if b.starts_with("python") { vec![b.clone(), "python".to_string(), "py".to_string()] } else { vec![b.clone()] };
    for c in candidates {
        if let Resolved::Path(pp) = sh.resolve_command(&c) {
            return Some((pp, rest));
        }
    }
    None
}

pub fn quote_for_trace(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./=:,+@%^".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[inline]
fn may_be_special_read(name: &str) -> bool {
    let b = name.as_bytes();
    if b.len() == 1 {
        b[0] == b'_'
    } else {
        b.len() >= 6 && matches!(b[0], b'B' | b'D' | b'E' | b'F' | b'H' | b'L' | b'R' | b'S')
    }
}

#[inline(never)]
fn is_special_arith_var(name: &str) -> bool {
    matches!(
        name,
        "RANDOM" | "SRANDOM" | "EPOCHSECONDS" | "EPOCHREALTIME" | "_" | "SECONDS" | "LINENO"
        | "BASHPID" | "HISTCMD" | "BASH_SUBSHELL" | "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO"
        | "SHELLOPTS" | "BASHOPTS" | "DIRSTACK" | "BASH_EXECUTION_STRING"
    )
}

impl crate::arith::ArithEnv for Shell {
    fn get_int_fast(&self, name: &str) -> Option<i64> {
        if may_be_special_read(name) && is_special_arith_var(name) {
            return None;
        }
        match self.lookup(name) {
            Some(Var { val: Value::Int(n), unset: false, .. }) => Some(*n),
            Some(Var { val: Value::Str(s), unset: false, .. }) => crate::arith::plain_int(s),
            _ => None,
        }
    }
    fn get_var(&mut self, name: &str, idx: Option<i64>) -> Result<Option<String>, String> {
        Ok(match idx {
            None => return self.scalar_value(name),
            Some(i) => match self.get_elem(name, &i.to_string(), i) {
                Some(v) => Some(v),
                None if self.lookup(name).is_some_and(|v| !v.unset && matches!(v.val, Value::Arr(_) | Value::Assoc(_))) => {
                    Some(String::new())
                }
                None => None,
            },
        })
    }
    fn set_var(&mut self, name: &str, idx: Option<i64>, v: i64) -> Result<(), String> {
        if self.arith_ro > 0 {
            return Err(crate::arith::RO_MSG.to_string());
        }
        match idx {
            None => self.set_var_int(name, v),
            Some(i) => {
                if !self.has_nref && i >= 0 && name != "PIPESTATUS" {
                    if let Some(var) = self.lookup_mut_raw(name) {
                        if !var.readonly && !var.integer && var.case == 0 {
                            if let Value::Arr(m) = &mut var.val {
                                let mut nb = [0u8; 24];
                                let nlen = fmt_i64_bytes(v, &mut nb);
                                let s = std::str::from_utf8(&nb[..nlen]).unwrap();
                                let idx_u = i as usize;
                                if let Some(slot) = m.get_mut(&idx_u) {
                                    slot.clear();
                                    slot.push_str(s);
                                } else {
                                    m.insert(idx_u, s.to_string());
                                }
                                var.unset = false;
                                return Ok(());
                            }
                        }
                    }
                }
                if self.has_nref {
                    let resolved = self.resolve_ref(name).into_owned();
                    if resolved.contains('[') {
                        self.rare
                            .get_or_insert_with(Default::default)
                            .arith_warns
                            .push(err_bad_sub(&resolved, None));
                        return Ok(());
                    }
                }
                self.set_elem(name, &i.to_string(), i, v.to_string())
            }
        }
    }
    fn nounset(&self) -> bool {
        self.opts.nounset
    }
    fn is_assoc(&self, name: &str) -> bool {
        matches!(self.lookup(name).map(|v| &v.val), Some(Value::Assoc(_)))
    }
    fn get_key(&mut self, name: &str, key: &str) -> Result<Option<String>, String> {
        Ok(self.get_elem(name, key, 0))
    }
    fn get_key_int_fast(&self, name: &str, key: &str) -> Option<i64> {
        if let Some(Var { val: Value::Assoc(m), unset: false, .. }) = self.lookup(name) {
            return match m.get(key) {
                Some(s) => crate::arith::plain_int(s),
                None if !self.opts.nounset => Some(0),
                None => None,
            };
        }
        None
    }
    fn get_arr_int_fast(&self, name: &str, idx: i64) -> Option<i64> {
        if let Some(Var { val: Value::Arr(m), unset: false, .. }) = self.lookup(name) {
            let k = if idx >= 0 {
                idx as usize
            } else {
                let r = m.keys().last().map_or(0, |k| *k as i64 + 1) + idx;
                if r < 0 {
                    return None;
                }
                r as usize
            };
            return match m.get(&k) {
                Some(s) => crate::arith::plain_int(s),
                None if !self.opts.nounset => Some(0),
                None => None,
            };
        }
        None
    }
    fn set_key(&mut self, name: &str, key: &str, v: i64) -> Result<(), String> {
        if self.arith_ro > 0 {
            return Err(crate::arith::RO_MSG.to_string());
        }
        if !self.has_nref && !key.is_empty() {
            if let Some(var) = self.lookup_mut_raw(name) {
                if !var.readonly && !var.integer && var.case == 0 {
                    if let Value::Assoc(m) = &mut var.val {
                        let mut nb = [0u8; 24];
                        let nlen = fmt_i64_bytes(v, &mut nb);
                        let s = std::str::from_utf8(&nb[..nlen]).unwrap();
                        if let Some(slot) = m.get_mut(key) {
                            slot.clear();
                            slot.push_str(s);
                        } else {
                            m.insert(key.to_string(), s.to_string());
                        }
                        var.unset = false;
                        return Ok(());
                    }
                }
            }
        }
        self.set_elem(name, key, 0, v.to_string())
    }
    fn read_only(&self) -> bool {
        self.arith_ro > 0
    }
}

/// ((self_user, self_sys), (child_user, child_sys)) CPU seconds for the `times` builtin.
pub(crate) fn cpu_times_pair() -> ((f64, f64), (f64, f64)) {
    #[cfg(unix)]
    {
        let read = |who| {
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            if unsafe { libc::getrusage(who, &mut ru) } == 0 {
                (
                    ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1e6,
                    ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1e6,
                )
            } else {
                (0.0, 0.0)
            }
        };
        (read(libc::RUSAGE_SELF), read(libc::RUSAGE_CHILDREN))
    }
    #[cfg(not(unix))]
    {
        (cpu_times(), (0.0, 0.0))
    }
}

fn parent_pid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getppid() as u32 }
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct ProcessBasicInformation {
            reserved1: usize,
            peb_base: usize,
            reserved2: [usize; 2],
            unique_pid: usize,
            inherited_from_pid: usize,
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn NtQueryInformationProcess(
                process_handle: *mut core::ffi::c_void,
                process_information_class: u32,
                process_information: *mut ProcessBasicInformation,
                process_information_length: u32,
                return_length: *mut u32,
            ) -> i32;
        }
        let mut pbi = ProcessBasicInformation {
            reserved1: 0,
            peb_base: 0,
            reserved2: [0; 2],
            unique_pid: 0,
            inherited_from_pid: 0,
        };
        let mut ret_len = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                windows_sys::Win32::System::Threading::GetCurrentProcess() as *mut core::ffi::c_void,
                0,
                &mut pbi,
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &mut ret_len,
            )
        };
        if status == 0 { pbi.inherited_from_pid as u32 } else { 0 }
    }
    #[cfg(not(any(unix, windows)))]
    {
        0
    }
}

fn current_uids() -> (u32, u32) {
    #[cfg(unix)]
    {
        unsafe { (libc::getuid(), libc::geteuid()) }
    }
    #[cfg(not(unix))]
    {
        (1000, 1000)
    }
}

/// (user, system) CPU seconds of this process and its waited-for children (Unix); this process
/// only on Windows (child processes run in their own accounting).
fn cpu_times() -> (f64, f64) {
    #[cfg(unix)]
    {
        let mut u = 0.0;
        let mut k = 0.0;
        for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            if unsafe { libc::getrusage(who, &mut ru) } == 0 {
                u += ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1e6;
                k += ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1e6;
            }
        }
        (u, k)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut a, mut b, mut k, mut u) = (z, z, z, z);
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u) };
        if ok == 0 {
            return (0.0, 0.0);
        }
        let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64 / 1e7;
        (f(u), f(k))
    }
    #[cfg(not(any(unix, windows)))]
    {
        (0.0, 0.0)
    }
}

/// bash's TIMEFORMAT: %[p][l]R / U / S, %P, %%. Digits p = 0..3 (default 3); l = MMmSS.FFs.
pub fn format_times(fmt: &str, real: f64, user: f64, sys: f64) -> String {
    let cs: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '%' {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= cs.len() {
            out.push('%');
            break;
        }
        if cs[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        if cs[i] == 'P' {
            use std::fmt::Write as _;
            let p = if real > 0.0 { (user + sys) / real * 100.0 } else { 0.0 };
            let _ = write!(out, "{:.2}", p);
            i += 1;
            continue;
        }
        let mut prec = 3usize;
        if cs[i].is_ascii_digit() {
            prec = (cs[i] as usize - '0' as usize).min(3);
            i += 1;
        }
        let mut long = false;
        if i < cs.len() && cs[i] == 'l' {
            long = true;
            i += 1;
        }
        let v = match cs.get(i) {
            Some('R') => real,
            Some('U') => user,
            Some('S') => sys,
            _ => {
                out.push('%');
                continue;
            }
        };
        i += 1;
        // truncate (bash does not round)
        let scale = 10f64.powi(prec as i32);
        let v = (v * scale).floor() / scale;
        use std::fmt::Write as _;
        if long {
            let m = (v / 60.0).floor();
            let sec = v - m * 60.0;
            let _ = write!(out, "{}m{:.*}s", m as u64, prec, sec);
        } else {
            let _ = write!(out, "{:.*}", prec, v);
        }
    }
    out
}

/// `/dev/zero`, `/dev/urandom`, `/dev/random` for reading on systems without them (Windows;
/// FLASH_SH_FAKE_DEV=1 turns this on elsewhere, for tests).
pub fn dev_special_enabled() -> bool {
    path::IS_WIN || std::env::var_os("FLASH_SH_FAKE_DEV").is_some()
}

/// Some(true) = random bytes, Some(false) = zeros.
pub fn dev_kind(s: &str) -> Option<bool> {
    match s {
        "/dev/zero" => Some(false),
        "/dev/urandom" | "/dev/random" => Some(true),
        _ => None,
    }
}

/// A pipe whose other end a thread keeps filling (zeros or OS random bytes) until the reader closes it.
pub fn dev_pipe(random: bool) -> Option<Fd> {
    let (r, mut w) = make_pipe().ok()?;
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if random && !fill_random(&mut buf) {
                return;
            }
            if w.write_all(&buf).is_err() {
                return;
            }
        }
    });
    Some(Arc::new(r))
}

/// Fill buf from the operating system's CSPRNG.
pub(crate) fn fill_random(buf: &mut [u8]) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
        unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0 }
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
    }
}

/// Generate `len` cryptographically random ASCII alphanumeric characters (falling back to
/// timestamp/PID mixing only if the OS CSPRNG is unavailable).
pub(crate) fn random_alnum(len: usize) -> String {
    const ALPH: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut raw = vec![0u8; len.max(1)];
    let ok = fill_random(&mut raw);
    let mut out = String::with_capacity(len);
    if ok {
        for &b in &raw[..len] {
            out.push(ALPH[(b as usize) % ALPH.len()] as char);
        }
        return out;
    }
    let mut state: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
        ^ ((std::process::id() as u64) << 32)
        ^ (&len as *const usize as u64);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push(ALPH[(state as usize) % ALPH.len()] as char);
    }
    out
}

/// Atomically create a new private file (`O_CREAT | O_EXCL`, mode `0600` on Unix).
pub(crate) fn open_private_temp_file(path: &std::path::Path) -> std::io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Atomically create a new private directory (mode `0700` on Unix).
pub(crate) fn create_private_temp_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[allow(unused_mut)]
    let mut db = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        db.mode(0o700);
    }
    db.create(path)
}

/// Read exactly one line (up to and including `\n`) from `io`'s stdin one byte at a time so
/// subsequent `read` builtins in a `-s` script observe the immediately following stdin line.
fn read_one_stdin_line(io: &Io) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let mut stdin_lock;
    let mut file_ref;
    let reader: &mut dyn Read = match &io.fds[0] {
        Some(f) => {
            file_ref = f.as_ref();
            &mut file_ref
        }
        None => {
            stdin_lock = std::io::stdin().lock();
            &mut stdin_lock
        }
    };
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return if buf.is_empty() { None } else { Some(buf) },
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    return Some(buf);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return if buf.is_empty() { None } else { Some(buf) },
        }
    }
}

#[cfg(test)]
mod raw_byte_codec_tests {
    use super::*;
    use std::borrow::Cow;

    #[test]
    fn roundtrip_pua_boundary_and_raw_bytes() {
        let cases: &[&[u8]] = &[
            b"",
            b"hello world",
            b"\xe5\x90\x88",                                     // valid UTF-8 "合"
            b"\xba\xcf\xb2\xa2",                                 // GBK "合并"
            b"\xf4\x80\x80\x80",                                 // U+100000 (0xF4 lead, outside tunnel)
            b"\xf4\x8f\xbd\xbe",                                 // U+10FF7E (one below RAW_BYTE_ESC)
            b"\xf4\x8f\xbd\xbf",                                 // U+10FF7F (RAW_BYTE_ESC)
            b"\xf4\x8f\xbe\x80",                                 // U+10FF80 (collides in old codec)
            b"\xf4\x8f\xbf\xbf",                                 // U+10FFFF (max Unicode scalar)
            b"\x80",                                             // lone raw 0x80
            b"\xff",                                             // lone raw 0xFF
            b"\xf4",                                             // lone raw 0xF4
            b"\xf4\x8f\xbe\x80\x80",                             // U+10FF80 + raw 0x80
            b"\x80\xf4\x8f\xbe\x80",                             // raw 0x80 + U+10FF80
            b"\xf4\x8f\xbd\xbf\x80",                             // U+10FF7F + raw 0x80
            b"\xf4\x8f\xbd\xbf\xf4\x8f\xbe\x80",                 // U+10FF7F + U+10FF80
            b"\xf4\x8f\xbf\xbf\xff\xf4\x8f\xbd\xbf\x80",         // U+10FFFF + 0xFF + U+10FF7F + 0x80
            b"\xf4\x8f\xbe",                                     // truncated 3-byte prefix of U+10FF80
        ];
        for &raw in cases {
            let enc = encode_raw_bytes(raw);
            let dec = decode_raw_bytes(&enc);
            assert_eq!(dec.as_ref(), raw, "roundtrip failed for {:02x?}", raw);
            // Idempotence across repeated encode/decode cycles
            let enc2 = encode_raw_bytes(&dec);
            assert_eq!(enc2, enc, "re-encode mismatch for {:02x?}", raw);
            assert_eq!(decode_raw_bytes(&enc2).as_ref(), raw);
            // encode_raw_vec and encode_raw_cow match encode_raw_bytes
            assert_eq!(encode_raw_vec(raw.to_vec()), enc);
            assert_eq!(encode_raw_cow(raw).as_ref(), enc.as_str());
        }
        // Exhaustive single raw bytes 0x80..=0xFF
        for b in 0x80u8..=0xFF {
            let enc = encode_raw_bytes(&[b]);
            assert!(has_raw_bytes(&enc));
            assert!(has_raw_tunnel(&enc));
            assert_eq!(decode_raw_bytes(&enc).as_ref(), &[b]);
        }
    }

    #[test]
    fn concatenation_composability() {
        let pieces: &[&[u8]] = &[
            b"",
            b"a",
            b"\x80",
            b"\xff",
            b"\xf4",
            b"\xf4\x8f\xbe",
            b"\xf4\x8f\xbd\xbf", // U+10FF7F
            b"\xf4\x8f\xbe\x80", // U+10FF80
            b"\xf4\x8f\xbf\xbf", // U+10FFFF
            b"\xba\xcf",
            b"\xe5\x90\x88",
        ];
        for &a in pieces {
            let ea = encode_raw_bytes(a);
            for &b in pieces {
                let eb = encode_raw_bytes(b);
                let mut combined_enc = String::with_capacity(ea.len() + eb.len());
                combined_enc.push_str(&ea);
                combined_enc.push_str(&eb);
                let mut expected = Vec::with_capacity(a.len() + b.len());
                expected.extend_from_slice(a);
                expected.extend_from_slice(b);
                assert_eq!(
                    decode_raw_bytes(&combined_enc).as_ref(),
                    expected.as_slice(),
                    "concat mismatch for {:02x?} + {:02x?}",
                    a,
                    b
                );
            }
        }
    }

    #[test]
    fn has_raw_bytes_vs_has_raw_tunnel_and_fast_paths() {
        // Plain UTF-8 / non-tunnel 0xF4 -> both false, zero-copy Cow::Borrowed
        for s in ["", "ascii", "合", "\u{100000}", "\u{10FF7E}"] {
            assert!(!has_raw_bytes(s));
            assert!(!has_raw_tunnel(s));
            assert!(matches!(decode_raw_bytes(s), Cow::Borrowed(_)));
            assert!(matches!(encode_raw_cow(s.as_bytes()), Cow::Borrowed(_)));
        }
        // Escaped literal U+10FF7F / U+10FF80 / U+10FFFF -> tunnel=true, raw_bytes=false
        for raw in [
            &b"\xf4\x8f\xbd\xbf"[..],
            &b"\xf4\x8f\xbe\x80"[..],
            &b"\xf4\x8f\xbf\xbf"[..],
            &b"\xf4\x8f\xbd\xbf\xf4\x8f\xbe\x80"[..],
        ] {
            let enc = encode_raw_bytes(raw);
            assert!(has_raw_tunnel(&enc), "expected tunnel for {:02x?}", raw);
            assert!(!has_raw_bytes(&enc), "expected no raw bytes for valid UTF-8 {:02x?}", raw);
        }
        // Mixtures containing at least one real invalid byte -> both true
        for raw in [
            &b"\x80"[..],
            &b"\xff"[..],
            &b"\xba\xcf\xb2\xa2"[..],
            &b"\xf4\x8f\xbe\x80\x80"[..],
            &b"\x80\xf4\x8f\xbe\x80"[..],
            &b"\xf4\x8f\xbd\xbf\x80"[..],
        ] {
            let enc = encode_raw_bytes(raw);
            assert!(has_raw_tunnel(&enc), "expected tunnel for {:02x?}", raw);
            assert!(has_raw_bytes(&enc), "expected raw bytes for {:02x?}", raw);
        }
        // Dangling/unpaired RAW_BYTE_ESC must never swallow a following normal char
        assert_eq!(decode_raw_bytes("\u{10FF7F}").as_ref(), "\u{10FF7F}".as_bytes());
        assert_eq!(decode_raw_bytes("\u{10FF7F}a").as_ref(), "\u{10FF7F}a".as_bytes());
        assert!(!has_raw_bytes("\u{10FF7F}"));
        assert!(!has_raw_bytes("\u{10FF7F}a"));
        assert!(has_raw_bytes("\u{10FF7F}a\u{10FF80}"));
        assert_eq!(
            decode_raw_bytes("\u{10FF7F}a\u{10FF80}").as_ref(),
            &[0xf4, 0x8f, 0xbd, 0xbf, b'a', 0x80]
        );
    }

    #[test]
    fn logical_char_count_and_slice() {
        let u80 = encode_raw_bytes(b"\xf4\x8f\xbe\x80");
        assert_eq!(logical_char_count(&u80), 1);
        assert_eq!(logical_char_slice(&u80, 0, 1), u80);
        assert_eq!(logical_char_slice(&u80, 1, 1), "");

        let mix = encode_raw_bytes(b"\xf4\x8f\xbe\x80\x80a");
        assert_eq!(logical_char_count(&mix), 3);
        assert_eq!(decode_raw_bytes(&logical_char_slice(&mix, 0, 1)).as_ref(), b"\xf4\x8f\xbe\x80");
        assert_eq!(decode_raw_bytes(&logical_char_slice(&mix, 1, 1)).as_ref(), b"\x80");
        assert_eq!(decode_raw_bytes(&logical_char_slice(&mix, 2, 1)).as_ref(), b"a");
        assert_eq!(decode_raw_bytes(&logical_char_slice(&mix, 0, 2)).as_ref(), b"\xf4\x8f\xbe\x80\x80");
    }
}
