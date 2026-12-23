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

/// Encode arbitrary raw bytes into a Rust String without losing non-UTF-8 bytes:
/// valid UTF-8 chunks pass through untouched; lone/invalid bytes 0x80..=0xFF are mapped
/// to Supplementary Private Use Area code points U+10FF80..=U+10FFFF (zero `unsafe`).
pub fn encode_raw_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap());
                }
                let bad_len = e.error_len().unwrap_or(rest.len() - valid);
                for &b in &rest[valid..valid + bad_len] {
                    out.push(char::from_u32(0x10FF00 + b as u32).unwrap_or('\u{FFFD}'));
                }
                rest = &rest[valid + bad_len..];
            }
        }
    }
    out
}

/// Restore any U+10FF80..=U+10FFFF raw-byte sentinels back to their original 0x80..=0xFF bytes.
/// Zero-copy fast path when no 0xF4 lead byte is present.
pub fn decode_raw_bytes(s: &str) -> std::borrow::Cow<'_, [u8]> {
    if !s.as_bytes().contains(&0xF4) {
        return std::borrow::Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut tmp = [0u8; 4];
    for c in s.chars() {
        let u = c as u32;
        if (0x10FF80..=0x10FFFF).contains(&u) {
            out.push((u - 0x10FF00) as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
        }
    }
    std::borrow::Cow::Owned(out)
}

impl Io {
    pub fn from_std() -> Io {
        let mut io = Io::default();
        io.fds[0] = dup_std(0).map(Arc::new);
        io.fds[1] = dup_std(1).map(Arc::new);
        io.fds[2] = dup_std(2).map(Arc::new);
        io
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
    #[cfg(unix)]
    {
        use std::os::fd::OwnedFd;
        let (r, w) = std::io::pipe()?;
        Ok((File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w))))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{FromRawHandle, RawHandle};
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Pipes::CreatePipe;
        // 256 KiB kernel buffer (vs 4 KiB default from std::io::pipe) cuts syscall/wakeup
        // round-trips by 64x on multi-megabyte pipelines while staying non-inheritable.
        let mut r: HANDLE = std::ptr::null_mut();
        let mut w: HANDLE = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut r, &mut w, std::ptr::null(), 256 * 1024) };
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
    Continue(usize),
    Return(i32),
    Exit(i32),
    /// Expansion/subscript/readonly error that aborts the current top-level line (caught by `run_program_top`).
    CmdAbort(i32),
    /// Integer-variable arithmetic error (`declare -i` / `n=1/0`): aborts current line in script files, exits in `-c`/`eval`.
    IntArith(i32),
}

/// A failure while applying command redirections: either a normal diagnostic message or a control-flow unwind.
pub enum RedirErr {
    Msg(String),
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
    pub fn insert(&mut self, k: String, v: String) {
        if let Some(e) = self.m.get_mut(&k) {
            e.1 = v;
        } else {
            self.seq += 1;
            self.m.insert(k, (self.seq, v));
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
    #[allow(dead_code)]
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

/// Apply a `declare` case-conversion attribute (`-u` / `-l` / `-c`) to a value.
/// `-c` capitalises only the first character (Unicode-aware, like the existing
/// `-u` / `-l` convention); the rest of the value is left untouched.
pub fn apply_case_attr(case: u8, val: String) -> String {
    match case {
        b'u' => val.to_uppercase(),
        b'l' => val.to_lowercase(),
        b'c' => {
            let mut cs = val.chars();
            match cs.next() {
                Some(f) => f.to_uppercase().collect::<String>() + cs.as_str(),
                None => val,
            }
        }
        _ => val,
    }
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
    pub fn convert(&self, val: String) -> String {
        apply_case_attr(self.case, val)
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
    pub persist_fds: Vec<(usize, Fd)>,
    pub dir_stack: Vec<PathBuf>,
    pub subshell_traps: HashMap<String, String>,
    pub seconds_base: Option<(std::time::Instant, i64)>,
    pub exec_string: Option<String>,
    pub test_v: Vec<(String, bool)>,
    pub hash_tbl: HashMap<String, String>,
    pub arith_warns: Vec<String>,
}

#[derive(Clone)]
pub struct Shell {
    pub local_opts: Option<SetOpts>,
    pub globals: Globals,
    pub locals: Vec<HashMap<String, Var>>,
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
    /// Bitmask of fds (0..63) closed by `m>&n-` / `m<&n-` moves that must stay closed.
    pub moved_closed: u64,
    /// Bumped whenever `trap` sets or clears DEBUG (so functions know whether DEBUG was modified).
    pub trap_debug_gen: u32,
    pub persist_ver: u32,
    /// Fast-path dirty bits checked once per statement in `run_program`:
    /// bit 0 = EXEC_IO pending, bit 1 = persist_fds active, bit 2 = moved_closed != 0.
    pub io_dirty: u8,
    /// Recursion guard for subscripted nameref resolution (separate from `${!x}` read-only `arith_ro`).
    pub nref_depth: u8,
    /// True while top of `self.locals` is a temporary prefix-assignment frame (`K=v cmd`).
    pub temp_frame: bool,
    /// True once `run_exit_trap` has started in this shell (prevents re-firing self-installed EXIT traps).
    pub exit_trap_done: bool,
    /// True while executing a top-level script file (not `-c` / eval / subshell).
    pub in_file_top: bool,
    /// Infrequently used state ($BASH_COMMAND, persisted `{var}` fds), boxed so `Shell::clone()` stays small & fast.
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

/// `exec` with only redirections (`exec >(tee log)`, `exec 3> >(cat)`): they stay in force.
fn is_bare_exec(sc: &SimpleCmd) -> bool {
    sc.words.len() == 1 && matches!(sc.words[0].parts.as_slice(), [WordPart::Lit(t)] if t == "exec")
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
            moved_closed: 0,
            trap_debug_gen: 0,
            persist_ver: 0,
            io_dirty: 0,
            nref_depth: 0,
            temp_frame: false,
            exit_trap_done: false,
            in_file_top: false,
            rare: None,
        };
        for (k, v) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            let v = v.to_string_lossy().to_string();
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
        self.lookup_raw(self.ref_name(name))
    }

    pub fn lookup_raw(&self, name: &str) -> Option<&Var> {
        for f in self.locals.iter().rev() {
            if let Some(v) = f.get(name) {
                return Some(v);
            }
        }
        self.globals.get(name)
    }

    /// Follow at most eight nameref hops without allocating intermediate names.
    pub fn ref_name<'a>(&'a self, mut name: &'a str) -> &'a str {
        if self.has_nref {
            for _ in 0..8 {
                let Some(Var { nref: true, unset: false, val: Value::Str(t), .. }) = self.lookup_raw(name) else { break; };
                if t.is_empty() || t == name { break; }
                name = t;
            }
        }
        name
    }

    // Mutating callers can keep borrowing the input unless it was a reference.
    pub fn resolve_ref<'a>(&self, name: &'a str) -> std::borrow::Cow<'a, str> {
        let target = self.ref_name(name);
        if target == name { std::borrow::Cow::Borrowed(name) } else { std::borrow::Cow::Owned(target.to_owned()) }
    }

    fn lookup_mut(&mut self, name: &str) -> Option<&mut Var> {
        if !self.has_nref { return self.lookup_mut_raw(name); }
        let n = self.resolve_ref(name);
        self.lookup_mut_raw(&n)
    }

    pub fn lookup_mut_raw(&mut self, name: &str) -> Option<&mut Var> {
        // One hash lookup per frame, no unsafe: `find_map` hands the `&mut` out through the
        // iterator, and `globals` is a field disjoint from `locals`, so both borrows are fine.
        // (Returning `f.get_mut(name)` from inside a `for` loop is what NLL rejects.)
        self.locals.iter_mut().rev().find_map(|f| f.get_mut(name)).or_else(|| self.globals.get_mut(name))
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
            "SHELLOPTS" | "BASHOPTS" => Some(Err(err_readonly(name))),
            _ => None,
        }
    }

    fn set_scalar_mode(&mut self, name: &str, val: String, global: bool, append: bool) -> Result<(), String> {
        if name.len() >= 4 && matches!(name.as_bytes()[0], b'B' | b'O' | b'P' | b'R' | b'S') {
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
        }
        if !global && self.has_nref {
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
        let is_special = name.len() >= 6
            && matches!(name.as_bytes()[0], b'B' | b'O' | b'R' | b'S')
            && matches!(name, "RANDOM" | "OPTIND" | "SECONDS" | "SHELLOPTS" | "BASHOPTS");
        if !is_special {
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
            && matches!(name.as_bytes()[0], b'B' | b'I' | b'O' | b'R' | b'S')
            && matches!(name, "RANDOM" | "OPTIND" | "IFS" | "SECONDS" | "SHELLOPTS" | "BASHOPTS");
        if !is_special {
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
        let resolved = if self.has_nref { Some(self.resolve_ref(name).into_owned()) } else { None };
        let name = resolved.as_deref().unwrap_or(name);
        if self.has_nref && name.contains('[') {
            return Err(err_bad_sub(name, None));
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
                m.insert(key.to_string(), val);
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
        let mut m = BTreeMap::new();
        for (i, v) in vals.into_iter().enumerate() {
            m.insert(i, v);
        }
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
        let current = self.locals.len();
        for (i, frame) in self.locals.iter_mut().enumerate().rev() {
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
        if len == 0 || self.locals[len - 1].contains_key(name) { return; }
        let global_var = self.globals.get(name);
        if global_var.is_some_and(|v| v.readonly) { return; }
        if name == "OPTIND" {
            self.getopts_sub = 1;
            self.optind_local = true;
        }
        let var = if inherit {
            match self.locals[..len - 1].iter().rev().find_map(|f| f.get(name)).or(global_var) {
                Some(v) => {
                    let mut c = v.clone();
                    c.readonly = false;
                    c
                }
                None => Var { unset: true, ..Var::new(String::new()) },
            }
        } else {
            let exported = global_var.is_some_and(|v| v.exported)
                || self.locals[..len - 1].iter().rev().any(|f| f.get(name).is_some_and(|v| v.exported));
            Var { unset: true, exported, ..Var::new(String::new()) }
        };
        self.locals[len - 1].insert(name.to_string(), var);
    }

    pub fn get_exported(&self, k: &str, temps: &[(String, String)]) -> Option<String> {
        if let Some((_, v)) = temps.iter().rev().find(|(tk, _)| tk == k) {
            return Some(v.clone());
        }
        for f in self.locals.iter().rev() {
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
        for f in &self.locals {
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
        s.push('c');
        s
    }

    // ------------------------------------------------------------ execution

    #[cold]
    #[inline(never)]
    fn apply_moved_closed(&mut self, cur: &mut Option<Io>, io: &Io, clear: bool, update_top: bool) {
        let mut mask = if clear { std::mem::replace(&mut self.moved_closed, 0) } else { self.moved_closed };
        let io_mut = cur.get_or_insert_with(|| io.clone());
        while mask != 0 {
            let fd = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            io_mut.set_fd(fd, None);
        }
        if update_top {
            TOP_IO.with(|t| {
                if let Some(top) = t.borrow_mut().as_mut() {
                    *top = io_mut.clone();
                }
            });
        }
    }

    #[cold]
    #[inline(never)]
    fn persist_fd(&mut self, fd: usize, f: Fd) {
        let fds = &mut self.rare.get_or_insert_with(Default::default).persist_fds;
        if let Some((_, slot)) = fds.iter_mut().find(|(k, _)| *k == fd) {
            *slot = f;
        } else {
            fds.push((fd, f));
        }
        self.persist_ver = self.persist_ver.wrapping_add(1);
        self.io_dirty |= 2;
    }

    #[cold]
    #[inline(never)]
    fn sync_program_io(&mut self, cur: &mut Option<Io>, io: &Io, pver: &mut u32) {
        if self.io_dirty & 1 != 0 {
            self.io_dirty &= !1;
            if let Some(n) = EXEC_IO.with(|e| e.borrow_mut().take()) {
                TOP_IO.with(|t| *t.borrow_mut() = Some(n.clone()));
                *cur = Some(n);
                *pver = self.persist_ver;
            }
        }
        if self.persist_ver != *pver {
            self.apply_persist_fds(cur, io, true);
            *pver = self.persist_ver;
        }
        if self.moved_closed != 0 {
            self.apply_moved_closed(cur, io, true, true);
            self.io_dirty &= !4;
        }
    }

    #[cold]
    #[inline(never)]
    fn apply_persist_fds(&self, cur: &mut Option<Io>, io: &Io, update_top: bool) {
        let Some(r) = self.rare.as_deref() else { return };
        let io_mut = cur.get_or_insert_with(|| io.clone());
        for (fd, f) in &r.persist_fds {
            io_mut.set_fd(*fd, Some(f.clone()));
        }
        if update_top {
            TOP_IO.with(|t| {
                if let Some(top) = t.borrow_mut().as_mut() {
                    *top = io_mut.clone();
                }
            });
        }
    }

    pub fn run_program(&mut self, prog: &Program, io: &Io) -> R<i32> {
        let mut st = self.status;
        let mut cur: Option<Io> = None;
        let mut pver = self.persist_ver;
        for item in &prog.items {
            let io_now = cur.as_ref().unwrap_or(io);
            if item.background {
                st = self.run_background(&item.cmd, io_now);
            } else {
                st = self.run_andor(&item.cmd, io_now)?;
            }
            self.status = st;
            if self.io_dirty != 0 {
                self.sync_program_io(&mut cur, io, &mut pver);
            }
        }
        Ok(st)
    }

    /// Top-level program execution (`-c`, script file, `source`, `eval`): catches per-line
    /// `Flow::CmdAbort` (and in script/sourced files `Flow::IntArith`), skipping any remaining
    /// `;`-separated items on the same logical line before continuing on the next line.
    pub fn run_program_top(&mut self, prog: &Program, io: &Io, file_top: bool) -> R<i32> {
        let prev_file_top = self.in_file_top;
        if file_top {
            self.in_file_top = true;
        }
        let mut st = self.status;
        let mut cur: Option<Io> = None;
        let mut pver = self.persist_ver;
        let mut idx = 0;
        let out: R<i32> = (|| {
            while idx < prog.items.len() {
                let item = &prog.items[idx];
                let io_now = cur.as_ref().unwrap_or(io);
                let res = if item.background {
                    Ok(self.run_background(&item.cmd, io_now))
                } else {
                    self.run_andor(&item.cmd, io_now)
                };
                match res {
                    Ok(s) => {
                        st = s;
                        self.status = st;
                        if self.io_dirty != 0 {
                            self.sync_program_io(&mut cur, io, &mut pver);
                        }
                        idx += 1;
                    }
                    Err(Flow::CmdAbort(s)) => {
                        st = s;
                        self.status = st;
                        if self.opts.errexit || self.opts.posix {
                            return Err(Flow::Exit(st));
                        }
                        while idx < prog.items.len() && !prog.items[idx].nl_after {
                            idx += 1;
                        }
                        idx += 1;
                    }
                    Err(Flow::IntArith(s)) if file_top => {
                        st = s;
                        self.status = st;
                        if self.opts.errexit || self.opts.posix {
                            return Err(Flow::Exit(st));
                        }
                        while idx < prog.items.len() && !prog.items[idx].nl_after {
                            idx += 1;
                        }
                        idx += 1;
                    }
                    Err(Flow::IntArith(s)) => return Err(Flow::Exit(s)),
                    Err(e) => return Err(e),
                }
            }
            Ok(st)
        })();
        self.in_file_top = prev_file_top;
        out
    }

    /// Run a script source string (used by -c, stdin, traps, tests).
    pub fn run_source(&mut self, src: &str, io: &Io) -> R<i32> {
        self.run_source_mode(src, io, false)
    }

    /// Run a script source string, optionally with script-file top-level recovery semantics.
    pub fn run_source_mode(&mut self, src: &str, io: &Io, file_top: bool) -> R<i32> {
        let (parsed, warnings) = crate::parser::parse_script_collect(src);
        for (line, msg) in warnings {
            let saved = self.line;
            self.line = line;
            self.errmsg(io, &msg);
            self.line = saved;
        }
        match parsed {
            Ok(_) if self.opts.noexec => Ok(0),
            Ok(p) => self.run_program_top(&p, io, file_top),
            Err(e) => {
                let saved = self.line;
                self.line = e.line;
                self.errmsg(io, &e.msg);
                self.line = saved;
                Err(Flow::Exit(2))
            }
        }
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
        let io2 = io.clone();
        let ctl = Arc::new(crate::jobs::JobCtl::default());
        let ctl2 = ctl.clone();
        // runs alongside this shell: never defer `read`'s hand-back on what it can reach; and
        // everything this shell printed so far must come out before the job's output
        flush_out();
        builtins::hand_off(io);
        let h = std::thread::spawn(move || {
            crate::jobs::set_current(Some(ctl2));
            let _um = crate::umask::scope(sub.umask);
            TOP_IO.with(|t| *t.borrow_mut() = Some(io2.clone()));
            let st = match sub.run_andor(&ao, &io2) {
                Ok(s) => s,
                Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
                Err(_) => 0,
            };
            sub.status = st;
            let st = sub.run_exit_trap(&io2).unwrap_or(st);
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
        if self.funcs.contains_key(&name) || builtins::is_builtin(&name) || name == "timeout" || name.contains('=') {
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
            Err(RedirErr::Msg(e)) => {
                self.errmsg(io, &e);
                return Some(1);
            }
            Err(RedirErr::Flow(_)) => return None,
        };
        let mut cmd = match self.build_command(&argv, &temps) {
            Ok(c) => c,
            Err(_) => return None,
        };
        match spawn_with_io(&mut cmd, &io2) {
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

    pub fn run_andor(&mut self, ao: &AndOr, io: &Io) -> R<i32> {
        if ao.rest.is_empty() {
            return self.run_pipeline(&ao.first, io);
        }
        self.run_andor_chain(ao, io)
    }

    fn run_andor_chain(&mut self, ao: &AndOr, io: &Io) -> R<i32> {
        let n = ao.rest.len();
        let mut pver = self.persist_ver;
        let mut st = self.in_cond(|s| s.run_pipeline(&ao.first, io))?;
        let mut cur: Option<Io> = None;
        for (i, (op, pl)) in ao.rest.iter().enumerate() {
            if self.persist_ver != pver {
                self.apply_persist_fds(&mut cur, io, false);
                pver = self.persist_ver;
            }
            if self.moved_closed != 0 {
                self.apply_moved_closed(&mut cur, io, false, false);
            }
            let go = match op {
                AndOrOp::And => st == 0,
                AndOrOp::Or => st != 0,
            };
            if go {
                let io_now = cur.as_ref().unwrap_or(io);
                st = if i == n - 1 { self.run_pipeline(pl, io_now)? } else { self.in_cond(|s| s.run_pipeline(pl, io_now))? };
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
    fn run_timed_pipeline(&mut self, pl: &Pipeline, posix: bool, io: &Io) -> R<i32> {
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

    pub fn run_pipeline(&mut self, pl: &Pipeline, io: &Io) -> R<i32> {
        if let Some(posix) = pl.time {
            return self.run_timed_pipeline(pl, posix, io);
        }
        self.run_pipeline_body(pl.negate, &pl.cmds, io)
    }

    #[inline(always)]
    fn run_pipeline_body(&mut self, negate: bool, cmds: &[Arc<Command>], io: &Io) -> R<i32> {
        let (st, handled) = if let [cmd] = cmds {
            let result = if negate {
                self.in_cond(|s| s.run_stage(cmd, io))?
            } else {
                self.run_stage(cmd, io)?
            };
            self.set_pipestatus(&[result.0]);
            result
        } else {
            let (st, all, flow) = self.run_multi_pipeline(cmds, io);
            self.set_pipestatus(&all);
            if let Some(f) = flow {
                return Err(f);
            }
            (st, false)
        };
        let st = if negate { (st == 0) as i32 } else { st };
        self.status = st;
        if st != 0 && !negate && !handled && self.cond_depth == 0 {
            if !self.in_trap && self.traps.contains_key("ERR") && (self.func_depth == 0 || self.opts.errtrace) {
                self.run_trap("ERR", io)?;
            }
            if self.opts.errexit { return Err(Flow::Exit(st)); }
        }
        Ok(st)
    }

    /// $PIPESTATUS (r4). Only rewritten when it changes, so plain loops pay nothing.
    fn set_pipestatus(&mut self, v: &[i32]) {
        // Same shape as last time (a plain 0..n array): rewrite only the changed elements in
        // place, no new map, keys or strings. Anything unusual falls through to a fresh array.
        if let Some(Var { val: Value::Arr(m), unset: false, readonly: false, exported: false, integer: false, case: 0, nref: false }) =
            self.globals.get_mut("PIPESTATUS")
        {
            // A dense map of n nonnegative keys has maximum n-1. In the
            // common one-command success case avoid two tree walks and parsing.
            if m.len() == v.len() && m.last_key_value().is_some_and(|(&k, _)| k == v.len() - 1) {
                if v == [0] && m.first_key_value().is_some_and(|(_, s)| s == "0") { return; }
                use std::fmt::Write as _;
                for (a, b) in m.values_mut().zip(v) {
                    if a.parse::<i32>().ok() != Some(*b) {
                        a.clear();
                        let _ = write!(a, "{}", b);
                    }
                }
                return;
            }
        }
        let mut m = BTreeMap::new();
        for (i, s) in v.iter().enumerate() {
            m.insert(i, s.to_string());
        }
        self.globals.insert("PIPESTATUS".into(), Var { val: Value::Arr(m), ..Var::new(String::new()) });
    }

    /// True if a `Word` can be expanded without mutating shell state, running commands, or
    /// triggering `nounset` errors. Used to skip `subshell_clone()` for pure applet pipeline stages.
    fn is_pure_pipeline_word(&self, w: &Word) -> bool {
        fn pure_part(p: &WordPart, nounset: bool) -> bool {
            match p {
                WordPart::Lit(_) | WordPart::SQ(_) | WordPart::Tilde(_) => true,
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
            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => return Err(s),
            Err(_) => return Err(1),
        };
        let Some(name) = argv.first() else { return Ok(None) };
        if self.funcs.contains_key(name) || builtins::is_builtin(name) {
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

    /// Zero-pipe fusion for common 2-stage stateless pipelines when `!lastpipe && !pipefail`.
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
        if n0 == "cat" && (w0 == 2 || w0 == 3) && matches!(n1, "grep" | "egrep" | "fgrep") {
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
        if n0 == "sort" && n1 == "head" && w1 <= 4 {
            let Ok(Some((argv0, _))) = self.try_prepare_fast_stage(&cmds[0], io) else { return None };
            if argv0[1..].iter().any(|a| a == "--zero-terminated" || (a.starts_with('-') && !a.starts_with("--") && a.contains('z'))) {
                return None;
            }
            let Ok(Some((argv1, _))) = self.try_prepare_fast_stage(&cmds[1], io) else { return None };
            let k = parse_head_lines(&argv1[1..])?;
            let st0 = crate::applets::text::sort_limit(&argv0[1..], Some(k), io, &self.cwd);
            flush_out();
            return Some(if st0 == 141 { (141, vec![141, 141], None) } else { (0, vec![st0, 0], None) });
        }
        None
    }

    fn run_multi_pipeline(&mut self, cmds: &[Arc<Command>], io: &Io) -> (i32, Vec<i32>, Option<Flow>) {
        enum StageWait {
            Thread(std::thread::JoinHandle<i32>),
            Done(i32),
        }
        flush_out();
        let n = cmds.len();
        let lastpipe = self.opts.lastpipe && !self.opts.monitor;
        // the stages run at the same time (see builtins::Window: deferred `read` hand-back)
        builtins::hand_off_pipeline(io);
        if n == 2 && !lastpipe && !self.opts.pipefail && crate::fast::enabled() && !self.opts.xtrace {
            if let Some(res) = self.try_fuse_pipeline(cmds, io) {
                return res;
            }
        }
        let mut handles: Vec<StageWait> = vec![];
        let mut last_here: Option<i32> = None;
        let mut last_flow: Option<Flow> = None;
        let mut next_in: Option<Fd> = io.fds[0].clone();
        for (i, cmd) in cmds.iter().enumerate() {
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
            if i == n - 1 && lastpipe {
                // shopt -s lastpipe: the last command runs in this shell (`... | read x` keeps x)
                let r = self.run_command(cmd, &io2);
                flush_out();
                drop(io2);
                last_here = Some(match r {
                    Ok(s) => s,
                    Err(f) => {
                        let s = match f {
                            Flow::Exit(s) | Flow::Return(s) | Flow::CmdAbort(s) | Flow::IntArith(s) => s,
                            _ => 0,
                        };
                        last_flow = Some(f);
                        s
                    }
                });
                break;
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
                TOP_IO.with(|t| *t.borrow_mut() = Some(io2.clone()));
                // A `( ... )` stage is already inside the pipeline subshell; do not double-increment BASH_SUBSHELL.
                let r = if let Command::Compound(Compound::Subshell(p), redirs) = &*cmd {
                    sub.paren_sub = true;
                    match sub.apply_redirs_cow(redirs, &io2) {
                        Ok(io3) => {
                            let r = sub.run_program(p, &io3);
                            drop(io3);
                            r
                        }
                        Err(RedirErr::Msg(e)) => {
                            sub.errmsg(&io2, &e);
                            Ok(1)
                        }
                        Err(RedirErr::Flow(f)) => Err(f),
                    }
                } else {
                    sub.run_command(&cmd, &io2)
                };
                let st = match r {
                    Ok(s) => s,
                    Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
                    Err(_) => 0,
                };
                // the stage is a subshell: an EXIT trap set inside it runs when it ends
                sub.status = st;
                let st = sub.run_exit_trap(&io2).unwrap_or(st);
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

    fn run_command(&mut self, cmd: &Command, io: &Io) -> R<i32> {
        self.run_stage(cmd, io).map(|(st, _)| st)
    }

    /// A group forwards the status of its last list, whose ERR / -e rules have
    /// already run. A failure opening the group's redirects is a new error.
    fn run_stage(&mut self, cmd: &Command, io: &Io) -> R<(i32, bool)> {
        if let Some(sig) = crate::jobs::cancelled() {
            return Err(Flow::Exit(128 + sig));
        }
        if PIPE_BROKEN.with(|b| b.get()) {
            return Err(Flow::Exit(141));
        }
        // `>(cmd)` expanded while this command runs: cmd reads the file once the command is done
        let mark = outsub_mark();
        let mut handled = false;
        let r = match cmd {
            Command::Simple(sc) => self.run_simple(sc, io),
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
            Command::Compound(c, redirs) => {
                let saved_moved = self.moved_closed;
                self.moved_closed = 0;
                self.io_dirty &= !4;
                let io2 = match self.apply_redirs_cow(redirs, io) {
                    Ok(x) => x,
                    Err(RedirErr::Msg(e)) => {
                        self.moved_closed = saved_moved;
                        if saved_moved != 0 { self.io_dirty |= 4; }
                        self.errmsg(io, &e);
                        return Ok((1, false));
                    }
                    Err(RedirErr::Flow(f)) => {
                        self.moved_closed = saved_moved;
                        if saved_moved != 0 { self.io_dirty |= 4; }
                        return Err(f);
                    }
                };
                let my_moved = std::mem::replace(&mut self.moved_closed, 0);
                self.io_dirty &= !4;
                handled = matches!(c, Compound::Brace(_) | Compound::If(..) | Compound::While(..)
                    | Compound::For(..) | Compound::ArithFor(..) | Compound::Case(..));
                let mut r = self.run_compound(c, &io2);
                if !redirs.is_empty()
                    && self.in_file_top
                    && self.subshell == 0
                    && matches!(c, Compound::Brace(_))
                    && self.opts.errexit
                    && self.traps.contains_key("EXIT")
                {
                    if let Err(Flow::Exit(s)) = r {
                        self.status = s;
                        if let Some(code) = self.run_exit_trap(&io2) {
                            r = Err(Flow::Exit(code));
                        }
                    }
                }
                drop(io2);
                let inner_moved = self.moved_closed;
                self.moved_closed = if matches!(c, Compound::Subshell(_)) {
                    saved_moved
                } else {
                    saved_moved | my_moved | inner_moved
                };
                if self.moved_closed != 0 {
                    self.io_dirty |= 4;
                } else {
                    self.io_dirty &= !4;
                }
                // a subshell's own `exec >(…)` ends with it
                run_outsubs_since(mark, matches!(c, Compound::Subshell(_)));
                r
            }
        };
        if let Command::Simple(sc) = cmd {
            if is_bare_exec(sc) {
                persist_outsubs_since(mark);
            } else {
                run_outsubs_since(mark, false);
            }
        }
        r.map(|st| (st, handled))
    }

    fn run_compound(&mut self, c: &Compound, io: &Io) -> R<i32> {
        match c {
            Compound::Brace(p) => self.run_program(p, io),
            Compound::Subshell(p) => {
                let mut sub = self.subshell_clone();
                sub.paren_sub = true;
                let saved_top = TOP_IO.with(|t| t.borrow_mut().replace(io.clone()));
                let _um = crate::umask::scope(sub.umask);
                let r = sub.run_program(p, io);
                TOP_IO.with(|t| *t.borrow_mut() = saved_top);
                let st = match r {
                    Ok(s) => s,
                    Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
                    Err(_) => 0,
                };
                sub.status = st;
                let st = sub.run_exit_trap(io).unwrap_or(st);
                flush_out();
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
            Compound::For(var, items, body) => {
                let list: Vec<String> = match items {
                    Some(ws) => self.expand_words(ws, io)?,
                    None => self.pos.clone(),
                };
                let mut st = 0;
                self.loop_depth += 1;
                let r = (|| -> R<i32> {
                    for it in list {
                        if let Err(e) = self.set_var(var, it) {
                            self.errmsg(io, &e);
                            return Ok(1);
                        }
                        match self.run_program(body, io) {
                            Ok(s) => st = s,
                            Err(Flow::Break(n)) => {
                                if n > 1 {
                                    return Err(Flow::Break(n - 1));
                                }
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
            Compound::ArithFor(init, cond, step, body, line) => {
                self.line = *line;
                let mut st = 0;
                if self.arith_cmd(init, io)?.is_none() {
                    return Ok(1);
                }
                // Pre-compile static `cond` and `step` once outside the loop.
                let cond_static = match cond.parts.as_slice() {
                    [WordPart::Lit(t)] => match crate::arith::compile(t) {
                        Ok(c) => Some((t.as_str(), c)),
                        Err(e) => {
                            if self.arith_eval_result(Err(e), io)?.is_none() {
                                return Ok(1);
                            }
                            None
                        }
                    },
                    _ => None,
                };
                let step_static = match step.parts.as_slice() {
                    [WordPart::Lit(t)] => crate::arith::compile(t).ok().map(|c| (t.as_str(), c)),
                    _ => None,
                };
                self.loop_depth += 1;
                let r = (|| -> R<i32> {
                    loop {
                        let empty = cond.parts.is_empty();
                        if !empty {
                            let cv = match &cond_static {
                                Some((_, None)) => Some(0),
                                Some((src, Some(e))) => {
                                    let r = crate::arith::eval_compiled(e, src, self);
                                    self.arith_eval_result(r, io)?
                                }
                                None => self.arith_cmd(cond, io)?,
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
                                break;
                            }
                            Err(Flow::Continue(n)) => {
                                if n > 1 {
                                    return Err(Flow::Continue(n - 1));
                                }
                            }
                            Err(e) => return Err(e),
                        }
                        let sv = match &step_static {
                            Some((_, None)) => Some(0),
                            Some((src, Some(e))) => {
                                let r = crate::arith::eval_compiled(e, src, self);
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
            Compound::Case(word, arms) => {
                let subject = self.expand_nosplit(word, io)?;
                let mut i = 0;
                let mut fall = false;
                let mut st = 0;
                while i < arms.len() {
                    let (pats, body, term) = &arms[i];
                    let mut hit = fall;
                    if !hit {
                        for p in pats {
                            let mut pat = self.expand_pattern(p, io)?;
                            pat.nocase = self.opts.nocasematch;
                            if pat.matches(&subject) {
                                hit = true;
                                break;
                            }
                        }
                    }
                    if hit {
                        st = self.run_program(body, io)?;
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
            Compound::Cond(e, line) => {
                self.line = *line;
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
                match self.arith_cmd(w, io)? {
                    Some(v) if v != 0 => 0,
                    _ => 1,
                }
            }),
        }
    }

    /// The `(( ))` command and the three parts of `for (( ; ; ))`: like bash, an evaluation
    /// error there (readonly variable, division by 0, bad syntax) prints the message and
    /// makes the command fail with status 1 (`None`) instead of ending the script. An
    /// expansion error, and `set -u` on an unset name, still go the fatal way as before.
    pub fn arith_cmd(&mut self, w: &Word, io: &Io) -> R<Option<i64>> {
        let owned;
        let s: &str = match w.parts.as_slice() {
            [WordPart::Lit(t)] => t.as_str(),
            _ => {
                owned = self.expand_nosplit(w, io)?;
                &owned
            }
        };
        let r = crate::arith::eval(s, self);
        self.arith_eval_result(r, io)
    }

    pub fn flush_arith_warns(&mut self, io: &Io) {
        if let Some(warns) = self.rare.as_deref_mut().and_then(|r| {
            if r.arith_warns.is_empty() { None } else { Some(std::mem::take(&mut r.arith_warns)) }
        }) {
            for w in warns {
                self.errmsg(io, &w);
            }
        }
    }

    fn arith_eval_result(&mut self, res: Result<i64, String>, io: &Io) -> R<Option<i64>> {
        self.flush_arith_warns(io);
        match res {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                // bash: `((: 1/0 : division by 0 (...)`; a readonly name is reported bare
                if crate::arith::is_expr_err(&e) {
                    self.errf(io, format_args!("((: {}", e));
                } else {
                    self.errmsg(io, &e);
                }
                if crate::arith::is_unbound(&e) {
                    Err(Flow::Exit(self.fatal_status()))
                } else {
                    Ok(None)
                }
            }
        }
    }

    pub fn arith_word(&mut self, w: &Word, io: &Io) -> R<i64> {
        // `(( i < 10 ))`: plain text needs no expansion - evaluate it in place, no copy
        let owned;
        let s: &str = match w.parts.as_slice() {
            [WordPart::Lit(t)] => t.as_str(),
            _ => {
                owned = self.expand_nosplit(w, io)?;
                &owned
            }
        };
        let res = crate::arith::eval(s, self);
        self.flush_arith_warns(io);
        match res {
            Ok(v) => Ok(v),
            Err(e) => {
                self.errmsg(io, &e);
                // `set -u` and an unset name: like any unbound expansion (127 for -c, 1 for a
                // script file); other arithmetic expansion errors abort the current top-level line with 1
                if crate::arith::is_unbound(&e) {
                    Err(Flow::Exit(self.fatal_status()))
                } else {
                    Err(Flow::CmdAbort(1))
                }
            }
        }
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
                builtins::test_unary(self, op, &v)
            }
            CondExpr::Binary(op, a, b) => {
                let l = self.expand_nosplit(a, io)?;
                match op.as_str() {
                    "==" | "=" | "!=" => {
                        let mut pat = self.expand_pattern(b, io)?;
                        pat.nocase = self.opts.nocasematch;
                        let m = pat.matches(&l);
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
                        let compiled = cond_regex_get(re_raw, nocase);
                        match compiled {
                            Some(re) => {
                                if re.captures_len() == 1 {
                                    match re.find(&l) {
                                        Some(m) => {
                                            let _ = self.set_array("BASH_REMATCH", vec![m.as_str().to_string()]);
                                            true
                                        }
                                        None => {
                                            let _ = self.set_array("BASH_REMATCH", vec![]);
                                            false
                                        }
                                    }
                                } else {
                                    match re.captures(&l) {
                                        Some(c) => {
                                            let v: Vec<String> =
                                                (0..c.len()).map(|i| c.get(i).map_or(String::new(), |m| m.as_str().to_string())).collect();
                                            let _ = self.set_array("BASH_REMATCH", v);
                                            true
                                        }
                                        None => {
                                            let _ = self.set_array("BASH_REMATCH", vec![]);
                                            false
                                        }
                                    }
                                }
                            }
                            None => {
                                self.errf(io, format_args!("[[: invalid regular expression '{}'", re_raw));
                                return Ok(None);
                            }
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
    fn maybe_debug_simple(&mut self, sc: &SimpleCmd, io: &Io) -> R<()> {
        if !self.in_trap && self.traps.contains_key("DEBUG") {
            self.rare.get_or_insert_with(Default::default).bash_command = crate::jobs::simple_cmd_src(sc);
            self.run_trap("DEBUG", io)?;
        }
        Ok(())
    }

    fn run_simple(&mut self, sc: &SimpleCmd, io: &Io) -> R<i32> {
        self.line = sc.line;
        if !self.traps.is_empty() {
            self.maybe_debug_simple(sc, io)?;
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
                let inherit = self.opts.misc_shopt.iter().any(|x| x == "localvar_inherit");
                for (_, a) in &sc.decl_assigns {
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
                    let io2 = match self.apply_redirs_cow(&sc.redirs, io) {
                        Ok(x) => x,
                        Err(RedirErr::Msg(e)) => {
                            self.errmsg(io, &e);
                            return Ok(1);
                        }
                        Err(RedirErr::Flow(f)) => return Err(f),
                    };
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
                    if self.opts.posix && builtins::is_special_builtin(&name) {
                        for (k, v) in temps {
                            if let Err(e) = self.set_var(&k, v) {
                                self.errmsg(&io2, &e);
                                return Err(Flow::Exit(1));
                            }
                        }
                        return builtins::declare(self, &name, dargs, &io2);
                    }
                    return self.with_temps(temps, |s| builtins::declare(s, &name, dargs, &io2));
                }
            }
        }
        let mut argv = self.expand_words(&sc.words, io)?;
        if argv.is_empty() {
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
                    if e.contains("readonly") || e.ends_with(": bad array subscript") {
                        return Err(Flow::CmdAbort(1));
                    }
                    st = 1;
                }
            }
            if st == 0 && self.cmdsubs != subs_before {
                st = self.status;
            }
            if !sc.redirs.is_empty() {
                match self.apply_redirs(&sc.redirs, io) {
                    Ok(_) => {}
                    Err(RedirErr::Msg(e)) => {
                        self.errmsg(io, &e);
                        return Ok(1);
                    }
                    Err(RedirErr::Flow(f)) => return Err(f),
                }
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
            return Ok(st);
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
        let is_bi = func_entry.is_none() && builtins::is_builtin(name);
        let redir_res = if func_entry.is_none() && !is_bi && !sc.redirs.is_empty() && redirs_may_mutate(&sc.redirs) {
            self.subshell_clone().apply_redirs(&sc.redirs, io).map(std::borrow::Cow::Owned)
        } else {
            self.apply_redirs_cow(&sc.redirs, io)
        };
        let mut io2 = match redir_res {
            Ok(x) => x,
            Err(RedirErr::Msg(e)) => {
                self.errmsg(io, &e);
                return Ok(1);
            }
            Err(RedirErr::Flow(f)) => return Err(f),
        };
        if let Some(entry) = func_entry {
            return self.with_temps(temps, |s| s.call_function(name, entry, &argv, &io2));
        }
        if is_bi {
            if !builtins::keeps_read_window(name) {
                builtins::note_other_reader();
            }
            if name == "exec" {
                return self.exec_builtin(&argv, temps, &io2);
            }
            let r = if self.opts.posix && builtins::is_special_builtin(name) {
                for (k, v) in temps {
                    if let Err(e) = self.set_var(&k, v) {
                        self.errmsg(&io2, &e);
                        return Err(Flow::Exit(1));
                    }
                }
                builtins::run(self, &argv, &io2)
            } else {
                self.with_temps(temps, |s| builtins::run(s, &argv, &io2))
            };
            self.after_builtin(&io2)?;
            return r;
        }
        // anything from here on (applets, child processes) may read our files: `read`'s window goes
        builtins::note_other_reader();
        // `head -c 16 /dev/urandom` with an applet on Windows (no /dev there): the device file
        // argument becomes `-` and stdin a pipe fed with zeros / random bytes
        let applet = applets::has(name) && matches!(self.resolve_command(name), Resolved::Applet);
        if applet && dev_special_enabled() {
            // Only a single device with no explicit stdin operand can use the pipe.
            let mut devices = argv.iter().enumerate().skip(1)
                .filter_map(|(i, a)| dev_kind(a).map(|random| (i, random)));
            if let Some((i, random)) = devices.next() {
                if devices.next().is_none() && !argv[1..].iter().any(|a| a == "-") {
                    if let Some(f) = dev_pipe(random) {
                        io2.to_mut().fds[0] = Some(f);
                        argv[i] = "-".into();
                    }
                }
            }
        }
        let name = argv[0].as_str();
        if applet && name == "timeout" {
            return Ok(crate::timeout::run(self, &argv, &temps, &io2));
        }
        if applet && crate::fast::enabled()
            && temps.iter().all(|(k, _)| {
                k.starts_with("LC_")
                    || k == "LANG"
                    || (matches!(name, "date" | "touch") && k == "TZ")
                    || (name == "du" && matches!(k.as_str(), "DU_BLOCK_SIZE" | "BLOCK_SIZE" | "BLOCKSIZE"))
                    || (matches!(name, "ls" | "basename" | "dirname") && k == "POSIXLY_CORRECT")
            })
        {
            flush_out();
            if let Some(st) = crate::fast::try_run(self, &argv, &temps, &io2) {
                return Ok(st);
            }
        }
        self.run_external(&argv, &temps, &io2)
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
        self.locals.push(frame);
        let mut temps = Vec::with_capacity(assigns.len());
        let res: R<()> = (|| {
            for a in assigns {
                let v = match &a.value {
                    AssignValue::Scalar(w) => self.expand_nosplit(w, io)?,
                    AssignValue::Array(ws) => self.expand_words(ws, io)?.join(" "),
                };
                if let Some(f) = self.locals.last_mut() {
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

    pub fn exec_builtin(&mut self, argv: &[String], temps: Vec<(String, String)>, io2: &Io) -> R<i32> {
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
                                    self.errmsg(io2, "exec: -a: option requires an argument");
                                    return Ok(2);
                                }
                            }
                        };
                        arg0_override = Some(name);
                        break;
                    }
                    c => {
                        self.errf(io2, format_args!("exec: -{}: invalid option", c as char));
                        return Ok(2);
                    }
                }
                k += 1;
            }
            idx += 1;
        }
        let rest = &argv[idx..];
        if rest.is_empty() {
            // `exec >file` : redirections become permanent. We cannot change the caller's Io
            // from here, so the top level handles this through self.exec_io.
            if let Some(r) = self.rare.as_deref_mut() {
                r.persist_fds.retain(|(n, _)| io2.get_fd(*n).is_some());
                if r.persist_fds.is_empty() {
                    self.io_dirty &= !2;
                }
            }
            EXEC_IO.with(|e| *e.borrow_mut() = Some(io2.clone()));
            self.io_dirty |= 1;
            return Ok(0);
        }
        if !clear_env && arg0_override.is_none() && !login_dash
            && builtins::is_builtin(&rest[0]) && matches!(self.resolve_command(&rest[0]), Resolved::NotFound)
        {
            let st = self.with_temps(temps, |s| builtins::run(s, rest, io2))?;
            return Err(Flow::Exit(st));
        }
        let eff_arg0 = match (arg0_override, login_dash) {
            (Some(a0), true) => Some(format!("-{}", a0)),
            (Some(a0), false) => Some(a0),
            (None, true) => Some(format!("-{}", rest[0])),
            (None, false) => None,
        };
        let st = self.run_external_opts(rest, &temps, io2, clear_env, eff_arg0.as_deref())?;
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
        self.locals.push(frame);
        let prev_tf = std::mem::replace(&mut self.temp_frame, true);
        let r = f(self);
        self.temp_frame = prev_tf;
        self.release_frame();
        r
    }

    fn release_frame(&mut self) {
        if let Some(mut f) = self.locals.pop() {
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
    fn finish_func_traps(&mut self, entry_functrace: bool, r: &mut R<i32>, io: &Io) {
        if !self.in_trap
            && !matches!(r, Err(Flow::Exit(_) | Flow::CmdAbort(_) | Flow::IntArith(_)))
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
    fn run_func_with_traps(&mut self, body: &Command, io: &Io) -> R<i32> {
        let entry_functrace = self.opts.functrace;
        let (saved_debug, saved_return) = if !entry_functrace {
            (
                self.traps.remove("DEBUG").map(|c| (c, self.trap_debug_gen)),
                self.traps.remove("RETURN"),
            )
        } else {
            (None, None)
        };
        let mut r = if entry_functrace && !self.in_trap && self.traps.contains_key("DEBUG") {
            match self.run_trap("DEBUG", io) {
                Ok(()) => self.run_command(body, io),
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
        if let Some(old_ret) = saved_return {
            if !self.opts.functrace {
                self.traps.insert("RETURN".into(), old_ret);
            }
        }
        r
    }

    pub fn call_function(&mut self, name: &str, entry: Arc<FuncEntry>, argv: &[String], io: &Io) -> R<i32> {
        let user_limit = self
            .lookup("FUNCNEST")
            .and_then(|v| match &v.val {
                Value::Int(n) if !v.unset => Some(*n as usize).filter(|_| *n > 0),
                Value::Str(s) if !v.unset => s.trim().parse::<usize>().ok().filter(|&n| n > 0),
                _ => v.scalar().and_then(|s| s.trim().parse::<usize>().ok()).filter(|&n| n > 0),
            });
        // Hard cap protects both the main stack (8 MiB on Windows GNU) and 2 MiB pipeline/test worker stacks.
        const HARD_MAX_NEST: usize = 200;
        let limit = user_limit.map(|n| n.min(HARD_MAX_NEST)).unwrap_or(HARD_MAX_NEST);
        if self.func_depth >= limit {
            self.errf(io, format_args!("{}: maximum function nesting level exceeded ({})", name, limit));
            return Err(Flow::Exit(1));
        }
        let saved = std::mem::replace(&mut self.pos, argv[1..].to_vec());
        let saved_pos_replaced = std::mem::replace(&mut self.pos_replaced, false);
        let saved_optind_local = std::mem::replace(&mut self.optind_local, false);
        // bash restores the caller's line when the function returns: `$LINENO` and an ERR
        // trap that fires on the call site see the call line, not the last body line
        let saved_line = self.line;
        let saved_getopts_sub = self.getopts_sub;
        // reuse an emptied local-variable table (keeps its allocation) instead of a new one per call
        let frame = FRAME_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
        self.locals.push(frame);
        self.func_depth += 1;
        self.call_frames.push(CallFrame::Func { entry: Arc::clone(&entry), call_line: self.line });
        let saved_loop = std::mem::replace(&mut self.loop_depth, 0);
        let outer_opts = self.local_opts.take();
        let r = if self.traps.is_empty() {
            let entry_ft = self.opts.functrace;
            let mut r = self.run_command(&entry.body, io);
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
        self.pos = saved;
        match r {
            Ok(s) => Ok(s),
            Err(Flow::Return(s)) => {
                self.status = s;
                Ok(s)
            }
            Err(Flow::Break(_)) | Err(Flow::Continue(_)) => Ok(0),
            Err(e) => Err(e),
        }
    }

    pub fn resolve_command(&self, name: &str) -> Resolved {
        let has_sep = name.contains('/') || (path::IS_WIN && name.contains('\\'));
        if has_sep {
            let p = path::resolve(&self.cwd, name);
            if let Some(f) = find_exe_variant(&p, self) {
                return Resolved::Path(f);
            }
            return Resolved::NotFound;
        }
        if let Some(p) = self.rare.as_deref().and_then(|r| r.hash_tbl.get(name)) {
            let pb = PathBuf::from(p);
            if !crate::builtins::shopt_is_enabled(&self.opts, "checkhash")
                || find_exe_variant(&pb, self).is_some()
            {
                return Resolved::Path(pb);
            }
        }
        if applets::has(name) && !applets::path_first(name) && std::env::var_os("FLASH_SH_NO_APPLETS").is_none() {
            return Resolved::Applet;
        }
        if self_shell(name) {
            return Resolved::SelfShell;
        }
        let pathv = self.get_str("PATH").unwrap_or_default();
        // Remembered lookups (like bash's `hash`): a PATH search costs one file-system probe per
        // directory and per PATHEXT extension, hundreds on Windows. A hit is re-checked with a
        // single probe; the table is dropped when PATH (or, for relative entries, the cwd) changes.
        if let Some(p) = cmd_cache_get(&pathv, &self.cwd, name) {
            return Resolved::Path(p);
        }
        for dir in split_path_list(&pathv) {
            if dir.is_empty() {
                continue;
            }
            let d = path::resolve(&self.cwd, &dir);
            if let Some(f) = find_exe_variant(&d.join(name), self) {
                cmd_cache_put(&pathv, &self.cwd, name, &f);
                return Resolved::Path(f);
            }
        }
        if applets::has(name) {
            return Resolved::Applet;
        }
        if (name == "sh" || name == "bash") && std::env::var("FLASH_SH_SELF_SH").as_deref() != Ok("0") {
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
            if let Some(f) = find_exe_variant(&d.join(name), self) {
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
        self.build_resolved(argv, temps, self.resolve_command(&argv[0]))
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
        let exported_env = if clear_env { Vec::new() } else { self.export_env() };
        // Argument path-conversion policy: prefix assignments (temps) take part just like exported vars.
        let arg_conv = path::ArgConv::from_env_pairs(
            exported_env
                .iter()
                .chain(temps.iter())
                .map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let mut cmd = match resolved {
            Resolved::NotFound => {
                let has_sep = name.contains('/') || (path::IS_WIN && name.contains('\\'));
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
                c.arg(name);
                // These applets either handle paths themselves or take text.
                // In particular, /x/,/x/p is a sed program, not a drive path.
                if matches!(name.as_str(), "basename" | "dirname" | "expr" | "seq" | "tr" | "yes" | "printenv"
                    | "uname" | "whoami" | "sleep" | "sed" | "grep" | "egrep" | "fgrep"
                    | "cat" | "head" | "tail" | "wc" | "cut" | "od" | "sort" | "env") {
                    c.args(&argv[1..]);
                } else {
                    for x in &argv[1..] { c.arg(arg_conv.convert(x)); }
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
                    c.arg(arg_conv.convert(x));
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
        for (k, v) in exported_env {
            cmd.env(k, v);
        }
        for (k, v) in temps {
            cmd.env(k, v);
        }
        if is_applet {
            cmd.env("FLASH_SH_APPLET", "1");
        } else {
            cmd.env_remove("FLASH_SH_APPLET");
        }
        Ok(cmd)
    }

    pub fn run_external(&mut self, argv: &[String], temps: &[(String, String)], io: &Io) -> R<i32> {
        self.run_external_opts(argv, temps, io, false, None)
    }

    fn run_external_opts(
        &mut self,
        argv: &[String],
        temps: &[(String, String)],
        io: &Io,
        clear_env: bool,
        arg0_override: Option<&str>,
    ) -> R<i32> {
        let checkhash = crate::builtins::shopt_is_enabled(&self.opts, "checkhash");
        let stale_hash = checkhash
            && !argv[0].contains('/')
            && !(path::IS_WIN && argv[0].contains('\\'))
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
        let resolved = self.resolve_command(&argv[0]);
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
                    && !argv[0].contains('/')
                    && !(path::IS_WIN && argv[0].contains('\\'))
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
        let child = spawn_with_io(&mut cmd, io);
        drop(cmd);
        match child {
            Ok(mut c) => {
                let st = c.wait().map(proc::status_code).unwrap_or(1);
                proc::unregister(c.id());
                Ok(st)
            }
            Err(e) => {
                self.errf(io, format_args!("{}: {}", argv[0], e));
                Ok(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 })
            }
        }
    }

    // ---------------------------------------------------------- redirections

    /// Like apply_redirs, but without redirections hands back the caller's Io itself: cloning
    /// it costs an atomic increment + decrement per open fd, on every command.
    pub fn apply_redirs_cow<'a>(&mut self, redirs: &[Redir], io: &'a Io) -> Result<std::borrow::Cow<'a, Io>, RedirErr> {
        if redirs.is_empty() {
            return Ok(std::borrow::Cow::Borrowed(io));
        }
        self.apply_redirs(redirs, io).map(std::borrow::Cow::Owned)
    }

    pub fn apply_redirs(&mut self, redirs: &[Redir], io: &Io) -> Result<Io, RedirErr> {
        if redirs.is_empty() {
            return Ok(io.clone());
        }
        let mut out = io.clone();
        for r in redirs {
            if matches!(r.op, RedirOp::HereDoc | RedirOp::HereString) {
                let fd = if r.fd_var.is_some() {
                    out.alloc_fd()
                } else {
                    let n = r.fd.unwrap_or(0) as usize;
                    if n > 1023 {
                        return Err(RedirErr::Msg(format!("{}: bad file descriptor", n)));
                    }
                    n
                };
                let text = if r.op == RedirOp::HereDoc {
                    let w = r.heredoc.as_ref().and_then(|s| s.get().cloned()).unwrap_or(Word { parts: vec![] });
                    self.expand_heredoc(&w, &out)?
                } else {
                    let mut s = self.expand_nosplit(&r.target, &out)?;
                    if let Some(z) = s.find('\0') {
                        s.truncate(z);
                    }
                    s.push('\n');
                    s
                };
                let bytes = decode_raw_bytes(&text).into_owned();
                let (rd, wr) = make_pipe().map_err(|e| RedirErr::Msg(e.to_string()))?;
                std::thread::spawn(move || {
                    let mut wr = wr;
                    let _ = wr.write_all(&bytes);
                });
                let rd = Arc::new(rd);
                builtins::register_owned(&rd);
                out.set_fd(fd, Some(rd.clone()));
                if let Some(var) = &r.fd_var {
                    self.set_var(var, fd.to_string())?;
                    if !self.opts.varredir_close {
                        self.persist_fd(fd, rd);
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
            let target = self.expand_redirect(&r.target, &out)?;
            if let Some(var) = &r.fd_var {
                if matches!(r.op, RedirOp::DupOut | RedirOp::DupIn) && target == "-" {
                    let Some(n) = self.get_str(var).and_then(|s| s.parse::<usize>().ok()) else {
                        return Err(RedirErr::Msg(err_bad_fd(var)));
                    };
                    out.set_fd(n, None);
                    continue;
                }
                fd = out.alloc_fd();
            }
            match r.op {
                RedirOp::DupOut | RedirOp::DupIn => {
                    if target == "-" {
                        out.set_fd(fd, None);
                    } else if let Ok(n) = target.trim_end_matches('-').parse::<usize>() {
                        let Some(f) = out.get_fd(n).cloned() else {
                            return Err(RedirErr::Msg(err_bad_fd(&target)));
                        };
                        let dst_was_open = out.get_fd(fd).is_some();
                        out.set_fd(fd, Some(f));
                        if target.ends_with('-') {
                            out.set_fd(n, None);
                            if !dst_was_open && n < 64 {
                                self.moved_closed |= 1u64 << n;
                                self.io_dirty |= 4;
                            }
                        }
                    } else if r.op == RedirOp::DupOut && r.fd.is_none() && r.fd_var.is_none() {
                        // >&file  == &>file
                        let f = self.open_out(&target, false, false, &out)?;
                        out.fds[1] = Some(f.clone());
                        out.fds[2] = Some(f);
                    } else {
                        return Err(RedirErr::Msg(format!("{}: ambiguous redirect", target)));
                    }
                }
                RedirOp::In if dev_special_enabled() && dev_kind(&target).is_some() => {
                    let f = dev_pipe(dev_kind(&target).unwrap()).ok_or_else(|| RedirErr::Msg(format!("{}: cannot open", target)))?;
                    out.set_fd(fd, Some(f));
                }
                RedirOp::In if dev_std_fd(&target).is_some() => {
                    // `< /dev/stdin`, `< /dev/fd/3`: the shell's current descriptor (bash on
                    // Linux opens /proc/self/fd/N, Git Bash emulates it)
                    let n = dev_std_fd(&target).unwrap();
                    match out.get_fd(n).cloned() {
                        Some(f) => out.set_fd(fd, Some(f)),
                        None => return Err(RedirErr::Msg(err_bad_fd(&target))),
                    }
                }
                RedirOp::In => {
                    let p = path::resolve(&self.cwd, &target);
                    let f = File::open(&p).map_err(|e| err_target_io(&target, &e))?;
                    let f = Arc::new(f);
                    builtins::register_owned(&f);
                    out.set_fd(fd, Some(f));
                }
                RedirOp::InOut => {
                    builtins::note_write_open();
                    let p = path::resolve(&self.cwd, &target);
                    let mut oo = std::fs::OpenOptions::new();
                    oo.read(true).write(true).create(true).truncate(false);
                    let f = crate::umask::open_create(&p, &oo)
                        .map_err(|e| err_target_io(&target, &e))?;
                    out.set_fd(fd, Some(Arc::new(f)));
                }
                RedirOp::Out | RedirOp::Clobber | RedirOp::Append => {
                    let f = self.open_out(&target, r.op == RedirOp::Append, r.op == RedirOp::Clobber, &out)?;
                    out.set_fd(fd, Some(f));
                }
                RedirOp::AndOut | RedirOp::AndAppend => {
                    let f = self.open_out(&target, r.op == RedirOp::AndAppend, false, &out)?;
                    out.fds[1] = Some(f.clone());
                    out.fds[2] = Some(f);
                }
                _ => {}
            }
            if let Some(var) = &r.fd_var {
                self.set_var(var, fd.to_string())?;
                if !self.opts.varredir_close {
                    if let Some(f) = out.get_fd(fd) {
                        self.persist_fd(fd, f.clone());
                    }
                }
            }
        }
        Ok(out)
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

    /// Returns Ok(Err(msg)) for a non-fatal assignment error.
    pub fn do_assign(&mut self, a: &Assign, io: &Io, global: bool) -> R<Result<(), String>> {
        match &a.value {
            AssignValue::Scalar(w) => {
                if a.index.is_none() && !a.append {
                    if let [WordPart::Arith(aw)] = w.parts.as_slice() {
                        let n = self.arith_word(aw, io)?;
                        return Ok(self.set_var_int_scoped(&a.name, n, global));
                    }
                }
                let v = self.expand_nosplit(w, io)?;
                if let Some(idx) = &a.index {
                    let is_assoc = matches!(self.binding(&a.name, global).map(|v| &v.val), Some(Value::Assoc(_)));
                    let (key, i) = if is_assoc {
                        (self.expand_nosplit(idx, io)?, 0)
                    } else {
                        let i = self.arith_word(idx, io)?;
                        (i.to_string(), i)
                    };
                    return Ok(self.set_elem_mode(&a.name, &key, i, v, a.append));
                }
                Ok(self.set_scalar_mode(&a.name, v, global, a.append))
            }
            AssignValue::Array(ws) => {
                let is_assoc = matches!(self.binding(&a.name, global).map(|v| &v.val), Some(Value::Assoc(_)));
                if is_assoc {
                    // Bash selects [key]=value / [key]+=value or alternating key/value from the
                    // first word. Expand all words before replacing the old map.
                    let explicit = ws.first().is_some_and(|w| split_compound_elem(w).is_some());
                    let mut entries: Vec<(String, bool, String)> = Vec::with_capacity(ws.len());
                    if explicit {
                        for w in ws {
                            if let Some((kw, app, vw)) = split_compound_elem(w) {
                                let k = self.expand_nosplit(&kw, io)?;
                                let v = self.expand_nosplit(&vw, io)?;
                                entries.push((k, app, v));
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
                        let val = apply_case_attr(case, val);
                        if let Some(Var { val: Value::Assoc(map), .. }) = self.binding_mut(&a.name, global) {
                            map.insert(key, val);
                        }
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
                    for s in self.expand_word(w, io)? {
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
                                let v = apply_case_attr(case, v);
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
                    let v = apply_case_attr(case, v);
                    m.insert(idx, v);
                    next = idx + 1;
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
    fn run_trap_source(&mut self, cmd: &str, io: &Io, ctx: &str, line_base: usize) -> R<i32> {
        let (parsed, warnings) = crate::parser::parse_script_collect(cmd);
        for (line, msg) in warnings {
            let saved = self.line;
            self.line = line;
            self.errmsg(io, &msg);
            self.line = saved;
        }
        match parsed {
            Ok(_) if self.opts.noexec => Ok(0),
            Ok(p) => self.run_program_top(&p, io, false),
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
    pub fn run_exit_trap(&mut self, io: &Io) -> Option<i32> {
        if self.exit_trap_done {
            return None;
        }
        if let Some(t) = self.traps.remove("EXIT") {
            self.exit_trap_done = true;
            if t.is_empty() {
                return None;
            }
            let st = self.status;
            let r = self.run_trap_source(&t, io, "exit trap: ", 0);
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
        sub.moved_closed = 0;
        sub.io_dirty &= !5;
        sub.subshell += 1;
        sub.loop_depth = 0;
        sub.exit_trap_done = false;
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

    /// Run a trap's command text with $? and $PIPESTATUS preserved; `exit` inside it propagates.
    pub fn run_trap(&mut self, name: &str, io: &Io) -> R<()> {
        let cmd = match self.traps.get(name) {
            Some(c) if !c.is_empty() => c.clone(),
            _ => return Ok(()),
        };
        if self.in_trap {
            return Ok(());
        }
        self.in_trap = true;
        let st = self.status;
        let line = self.line;
        let saved_ps = self.globals.get("PIPESTATUS").cloned();
        self.trap_line = Some(line);
        let base = if name == "ERR" || name == "DEBUG" { line } else { 0 };
        let r = self.run_trap_source(&cmd, io, trap_err_ctx(name), base);
        self.trap_line = None;
        self.in_trap = false;
        self.status = st;
        self.line = line;
        if let Some(ps) = saved_ps {
            self.globals.insert("PIPESTATUS".into(), ps);
        }
        match r {
            Err(Flow::Exit(n)) => Err(Flow::Exit(n)),
            _ => Ok(()),
        }
    }

    /// After a builtin: deliver a signal the script sent to itself (`kill -TERM $$`).
    fn after_builtin(&mut self, io: &Io) -> R<()> {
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

thread_local! {
    /// emptied function-local variable tables, reused by call_function
    static FRAME_POOL: std::cell::RefCell<Vec<HashMap<String, Var>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// small MRU cache for `[[ =~ ]]` compiled regexes (avoids recompiling and preserves DFA cache via Rc)
    static COND_RE_CACHE: std::cell::RefCell<Vec<(String, bool, Option<std::rc::Rc<regex::Regex>>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn cond_regex_get(raw: &str, nocase: bool) -> Option<std::rc::Rc<regex::Regex>> {
    COND_RE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if let Some(pos) = cache.iter().position(|(k, nc, _)| *nc == nocase && k == raw) {
            if pos > 0 {
                let item = cache.remove(pos);
                cache.insert(0, item);
            }
            return cache[0].2.clone();
        }
        let pat = crate::applets::grep::ere_to_rust(raw);
        let src = if nocase { format!("(?i){}", pat) } else { pat };
        let compiled = regex::Regex::new(&src).ok().map(std::rc::Rc::new);
        if cache.len() >= 16 {
            cache.pop();
        }
        cache.insert(0, (raw.to_owned(), nocase, compiled.clone()));
        compiled
    })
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
pub fn outsub_mark() -> u64 {
    OUTSUB_SEQ.load(std::sync::atomic::Ordering::SeqCst)
}

fn run_outsub(o: OutSub) {
    let OutSub { path, prog, mut sh, io, .. } = o;
    if let Ok(f) = File::open(&path) {
        let mut io2 = io.clone();
        io2.fds[0] = Some(Arc::new(f));
        let _um = crate::umask::scope(sh.umask);
        let _ = sh.run_program(&prog, &io2);
        flush_out();
    }
    // `io` (and with it any pipe write end the consumer writes to) is dropped here, so a reader
    // downstream (`| wc`, `$(…)`) sees end of file
}

/// Run the `>(cmd)` consumers this thread registered since `mark` (the writer is done with
/// their files). `with_persistent` also runs those kept by a bare `exec`: used when a subshell,
/// a pipeline stage or a command substitution ends, as its `exec` redirections end with it.
/// Before 1.0.3 they all ran only when flash-sh exited, while still holding the Io they were
/// expanded in: `x=$(echo hi > >(cat))` and `echo x | tee >(cat) | cat` waited for ever.
pub fn run_outsubs_since(mark: u64, with_persistent: bool) {
    if OUTSUB_PENDING.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        return;
    }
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

thread_local! {
    /// trap commands for signals the script sent to itself, run after the current builtin
    pub static SIG_TRAP_PENDING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// a signal the script sent to itself with no trap: the shell (or subshell) ends with 128+sig
    pub static SELF_SIGNAL: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// `exec >file` with no command: the new Io to use for the rest of the current program.
    pub static EXEC_IO: std::cell::RefCell<Option<Io>> = const { std::cell::RefCell::new(None) };
    /// Shell's top-level descriptors (updated by bare `exec`), used by `exit` to run EXIT traps.
    pub static TOP_IO: std::cell::RefCell<Option<Io>> = const { std::cell::RefCell::new(None) };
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

pub fn spawn_with_io(cmd: &mut std::process::Command, io: &Io) -> std::io::Result<std::process::Child> {
    use std::process::Stdio;
    // the child (and whatever it leaves running) can read these: settle `read`'s window first
    // and never defer its hand-back on them again
    builtins::hand_off(io);
    let mk = |f: &Option<Fd>| -> std::io::Result<Stdio> {
        match f {
            Some(f) => Ok(Stdio::from(f.try_clone()?)),
            None => Ok(Stdio::null()),
        }
    };
    cmd.stdin(mk(&io.fds[0])?);
    cmd.stdout(mk(&io.fds[1])?);
    cmd.stderr(mk(&io.fds[2])?);
    flush_out();
    proc::configure(cmd);
    let c = cmd.spawn()?;
    proc::register(&c);
    crate::jobs::note_child(c.id());
    // release our copies of the stdio handles held inside `cmd`
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(c)
}

struct CmdCache {
    path: String,
    cwd: PathBuf,
    map: Vec<(String, PathBuf)>,
}

static CMD_CACHE: Mutex<Option<CmdCache>> = Mutex::new(None);

fn path_has_relative(pathv: &str) -> bool {
    split_path_list(pathv).iter().any(|d| d.is_empty() || !(d.starts_with('/') || std::path::Path::new(d).is_absolute()))
}

fn cmd_cache_get(pathv: &str, cwd: &std::path::Path, name: &str) -> Option<PathBuf> {
    let g = CMD_CACHE.lock().ok()?;
    let c = g.as_ref()?;
    if c.path != pathv || (c.cwd != cwd && path_has_relative(pathv)) {
        return None;
    }
    let (_, p) = c.map.iter().find(|(k, _)| k == name)?;
    if p.is_file() {
        Some(p.clone())
    } else {
        None
    }
}

fn cmd_cache_put(pathv: &str, cwd: &std::path::Path, name: &str, p: &std::path::Path) {
    if let Ok(mut g) = CMD_CACHE.lock() {
        let fresh = match g.as_ref() {
            Some(c) => c.path != pathv || c.cwd != cwd,
            None => true,
        };
        if fresh {
            *g = Some(CmdCache { path: pathv.to_string(), cwd: cwd.to_path_buf(), map: Vec::new() });
        }
        if let Some(c) = g.as_mut() {
            if let Some(slot) = c.map.iter_mut().find(|(k, _)| k == name) {
                slot.1 = p.to_path_buf();
            } else {
                c.map.push((name.to_string(), p.to_path_buf()));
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
    fn set_key(&mut self, name: &str, key: &str, v: i64) -> Result<(), String> {
        if self.arith_ro > 0 {
            return Err(crate::arith::RO_MSG.to_string());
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
