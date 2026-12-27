//! Child-process bookkeeping: timeouts, Ctrl+C / termination of the whole process tree.
//!
//! * Windows: at start-up flash-sh puts itself into a Job Object with
//!   KILL_ON_JOB_CLOSE. Every process it starts (and their children) is in that job,
//!   so terminating the job kills the whole tree, and if flash-sh itself is killed the
//!   job handle closes and Windows kills the rest.
//! * Unix: every child gets its own process group (when stdin is not a terminal) and we
//!   remember it; on timeout / SIGINT / SIGTERM we SIGKILL each group.
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

#[cfg(not(windows))]
pub(crate) use std::process::Child;
#[cfg(windows)]
mod win_spawn;
#[cfg(windows)]
pub(crate) use win_spawn::{spawn, Child};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects as job;

static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// Bitmask of signals currently ignored by `trap '' SIG` (bit `sig`).
static IGNORED_SIGS: AtomicU64 = AtomicU64::new(0);
/// True once the shell has installed an `EXIT` or catchable signal trap.
static HAS_TRAP: AtomicBool = AtomicBool::new(false);
/// PID of the active foreground child process (used on Unix to interrupt a waited child on trapped signals).
static FG_CHILD_PID: AtomicU32 = AtomicU32::new(0);
#[cfg(unix)]
static UNIX_PENDING_SIGS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_has_trap(has: bool) {
    HAS_TRAP.store(has, Ordering::Release);
}

pub(crate) fn set_sig_ignored(sig: i32, ignored: bool) {
    if (1..=63).contains(&sig) {
        let bit = 1u64 << (sig as u32);
        if ignored {
            IGNORED_SIGS.fetch_or(bit, Ordering::SeqCst);
        } else {
            IGNORED_SIGS.fetch_and(!bit, Ordering::SeqCst);
        }
    }
}

pub(crate) fn set_fg_child(pid: u32) {
    FG_CHILD_PID.store(pid, Ordering::Release);
}

#[cfg(windows)]
mod win_sig {
    use std::ffi::c_void;
    use std::ptr::null;
    use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcessId, OpenEventW, ResetEvent, SetEvent,
    };

    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
    const FILE_MAP_RW: u32 = 0x0006; // FILE_MAP_WRITE | FILE_MAP_READ
    const EVENT_MODIFY_STATE: u32 = 0x0002;

    extern "system" {
        fn CreateFileMappingW(
            hfile: HANDLE,
            attrs: *const c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> HANDLE;
        fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> HANDLE;
        fn MapViewOfFile(
            mapping: HANDLE,
            access: u32,
            off_high: u32,
            off_low: u32,
            bytes: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(addr: *const c_void) -> i32;
    }

    static SIG_EVT: AtomicIsize = AtomicIsize::new(0);
    static SIG_MAP: AtomicIsize = AtomicIsize::new(0);
    static SIG_VIEW: AtomicUsize = AtomicUsize::new(0);

    fn wide_name(prefix: &str, pid: u32) -> Vec<u16> {
        let mut s = String::with_capacity(prefix.len() + 12);
        s.push_str(prefix);
        use std::fmt::Write as _;
        let _ = write!(s, "{}", pid);
        let mut w: Vec<u16> = s.encode_utf16().collect();
        w.push(0);
        w
    }

    pub(crate) fn init() {
        if SIG_EVT.load(Ordering::Acquire) != 0 {
            return;
        }
        unsafe {
            let pid = GetCurrentProcessId();
            let mname = wide_name("Local\\flash-sh-sig-", pid);
            let map = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                null(),
                PAGE_READWRITE,
                0,
                8,
                mname.as_ptr(),
            );
            if map.is_null() {
                return;
            }
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, 8);
            if view.is_null() {
                CloseHandle(map);
                return;
            }
            *(view as *mut u64) = 0;
            let ename = wide_name("Local\\flash-sh-evt-", pid);
            let evt = CreateEventW(null(), 1, 0, ename.as_ptr());
            if evt.is_null() {
                UnmapViewOfFile(view);
                CloseHandle(map);
                return;
            }
            SIG_MAP.store(map as isize, Ordering::Release);
            SIG_VIEW.store(view as usize, Ordering::Release);
            SIG_EVT.store(evt as isize, Ordering::Release);
        }
    }

    pub(crate) fn send(pid: u32, sig: i32) -> bool {
        if !(1..=63).contains(&sig) || sig == 9 {
            return false;
        }
        unsafe {
            let ename = wide_name("Local\\flash-sh-evt-", pid);
            let evt = OpenEventW(EVENT_MODIFY_STATE, 0, ename.as_ptr());
            if evt.is_null() {
                return false;
            }
            let mname = wide_name("Local\\flash-sh-sig-", pid);
            let map = OpenFileMappingW(FILE_MAP_RW, 0, mname.as_ptr());
            if map.is_null() {
                CloseHandle(evt);
                return false;
            }
            let view = MapViewOfFile(map, FILE_MAP_RW, 0, 0, 8);
            if view.is_null() {
                CloseHandle(map);
                CloseHandle(evt);
                return false;
            }
            (*(view as *const AtomicU64)).fetch_or(1u64 << (sig as u32), Ordering::SeqCst);
            UnmapViewOfFile(view);
            CloseHandle(map);
            SetEvent(evt);
            CloseHandle(evt);
            true
        }
    }

    #[inline]
    pub(crate) fn event_handle() -> HANDLE {
        SIG_EVT.load(Ordering::Acquire) as HANDLE
    }

    #[inline]
    fn mask() -> Option<&'static AtomicU64> {
        let p = SIG_VIEW.load(Ordering::Acquire);
        if p == 0 { None } else { Some(unsafe { &*(p as *const AtomicU64) }) }
    }

    #[inline]
    pub(crate) fn has_pending() -> bool {
        mask().is_some_and(|m| m.load(Ordering::Acquire) != 0)
    }

    pub(crate) fn peek_unignored(ignored: u64) -> Option<i32> {
        let m = mask()?;
        loop {
            let cur = m.load(Ordering::Acquire);
            if cur == 0 {
                let evt = event_handle();
                if !evt.is_null() {
                    unsafe { ResetEvent(evt) };
                    if m.load(Ordering::SeqCst) != 0 {
                        unsafe { SetEvent(evt) };
                        continue;
                    }
                }
                return None;
            }
            let active = cur & !ignored;
            if active != 0 {
                return Some(active.trailing_zeros() as i32);
            }
            // Only ignored signals are set: clear them and reset event if empty.
            let prev = m.fetch_and(!cur, Ordering::SeqCst);
            if (prev & !cur) == 0 {
                let evt = event_handle();
                if !evt.is_null() {
                    unsafe { ResetEvent(evt) };
                    if m.load(Ordering::SeqCst) != 0 {
                        unsafe { SetEvent(evt) };
                    }
                }
            }
        }
    }

    pub(crate) fn take_pending() -> Option<i32> {
        let m = mask()?;
        loop {
            let cur = m.load(Ordering::Acquire);
            if cur == 0 {
                let evt = event_handle();
                if !evt.is_null() {
                    unsafe { ResetEvent(evt) };
                    if m.load(Ordering::SeqCst) != 0 {
                        unsafe { SetEvent(evt) };
                        continue;
                    }
                }
                return None;
            }
            let sig = cur.trailing_zeros() as i32;
            let bit = 1u64 << (sig as u32);
            let prev = m.fetch_and(!bit, Ordering::SeqCst);
            if (prev & bit) != 0 {
                if (prev & !bit) == 0 {
                    let evt = event_handle();
                    if !evt.is_null() {
                        unsafe { ResetEvent(evt) };
                        if m.load(Ordering::SeqCst) != 0 {
                            unsafe { SetEvent(evt) };
                        }
                    }
                }
                return Some(sig);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn try_soft_signal(pid: u32, sig: i32) -> bool {
    win_sig::send(pid, sig)
}

#[cfg(windows)]
pub(crate) fn sig_event_handle() -> windows_sys::Win32::Foundation::HANDLE {
    win_sig::event_handle()
}

#[inline]
pub(crate) fn has_pending_signal() -> bool {
    #[cfg(windows)]
    {
        win_sig::has_pending()
    }
    #[cfg(unix)]
    {
        UNIX_PENDING_SIGS.load(Ordering::Acquire) != 0
    }
}

pub(crate) fn peek_unignored_signal() -> Option<i32> {
    let ign = IGNORED_SIGS.load(Ordering::Acquire);
    #[cfg(windows)]
    {
        win_sig::peek_unignored(ign)
    }
    #[cfg(unix)]
    {
        let cur = UNIX_PENDING_SIGS.load(Ordering::Acquire);
        let active = cur & !ign;
        if active != 0 {
            Some(active.trailing_zeros() as i32)
        } else {
            if cur != 0 {
                UNIX_PENDING_SIGS.fetch_and(!cur, Ordering::SeqCst);
            }
            None
        }
    }
}

pub(crate) fn take_pending_signal() -> Option<i32> {
    #[cfg(windows)]
    {
        win_sig::take_pending()
    }
    #[cfg(unix)]
    {
        loop {
            let cur = UNIX_PENDING_SIGS.load(Ordering::Acquire);
            if cur == 0 {
                return None;
            }
            let sig = cur.trailing_zeros() as i32;
            let bit = 1u64 << (sig as u32);
            if (UNIX_PENDING_SIGS.fetch_and(!bit, Ordering::SeqCst) & bit) != 0 {
                return Some(sig);
            }
        }
    }
}

#[cfg(windows)]
static JOB: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(windows)]
const STD_HANDLES: [u32; 3] = [
    windows_sys::Win32::System::Console::STD_INPUT_HANDLE,
    windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE,
    windows_sys::Win32::System::Console::STD_ERROR_HANDLE,
];

#[cfg(windows)]
fn std_stream_is_console(which: u32) -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle};
    unsafe {
        let h = GetStdHandle(which);
        let mut mode = 0u32;
        !h.is_null() && h as isize != -1 && GetConsoleMode(h, &mut mode) != 0
    }
}

/// Whether this process has a console (visible, headless, or ConPTY).
#[cfg(windows)]
fn console_attached() -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleCP, GetConsoleOutputCP, GetConsoleWindow};
    unsafe {
        if GetConsoleCP() != 0 || GetConsoleOutputCP() != 0 || !GetConsoleWindow().is_null() {
            return true;
        }
    }
    STD_HANDLES.into_iter().any(std_stream_is_console)
}

/// Detach from an owned visible console when stdio is fully redirected.
#[cfg(windows)]
pub fn hide_own_console_if_noninteractive() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::System::Threading::{GetStartupInfoW, STARTF_USESHOWWINDOW, STARTUPINFOW};
    if unsafe { GetConsoleWindow() }.is_null() || STD_HANDLES.into_iter().any(std_stream_is_console) {
        return;
    }
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    unsafe { GetStartupInfoW(&mut si) };
    // Keep an explicitly hidden console (e.g. CREATE_NEW_CONSOLE + SW_HIDE): it is
    // already invisible and callers rely on it for isolated Ctrl+C/Ctrl+Break delivery.
    if (si.dwFlags & STARTF_USESHOWWINDOW) != 0 && si.wShowWindow == 0 {
        return;
    }
    let mut pids = [0u32; 64];
    // Only detach when we are the sole attached process (never hide a shared terminal).
    if unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) } == 1 {
        unsafe { FreeConsole() };
    }
}

#[cfg(not(windows))]
pub fn hide_own_console_if_noninteractive() {}

#[cfg(unix)]
static OWN_GROUPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
static SIG_PIPE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
static SIG_PIPE_R: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// The helper thread that reads the self-pipe is started lazily, just before the first child
/// process (see `configure`): a script that never runs one does not pay for a thread at startup.
#[cfg(unix)]
static SIG_THREAD: std::sync::Once = std::sync::Once::new();
#[cfg(unix)]
static SIG_THREAD_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
unsafe fn errno_ptr() -> Option<*mut libc::c_int> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "redox"))]
    {
        Some(libc::__errno_location())
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly"))]
    {
        Some(libc::__error())
    }
    #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
    {
        Some(libc::__errno())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "redox",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        None
    }
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    if (1..=63).contains(&sig) && HAS_TRAP.load(Ordering::Acquire) {
        let bit = 1u64 << (sig as u32);
        if (IGNORED_SIGS.load(Ordering::Acquire) & bit) != 0 {
            return;
        }
        UNIX_PENDING_SIGS.fetch_or(bit, Ordering::SeqCst);
        let fg = FG_CHILD_PID.load(Ordering::Acquire);
        if fg > 1 && fg <= i32::MAX as u32 {
            unsafe {
                if OWN_GROUPS.load(Ordering::Acquire) {
                    libc::kill(-(fg as i32), sig);
                }
                libc::kill(fg as i32, sig);
            }
        }
        return;
    }
    if !SIG_THREAD_UP.load(std::sync::atomic::Ordering::SeqCst) {
        // no child process was ever started, so there is nothing to kill: leave right here
        // (async-signal-safe), with the same status the helper thread would use
        unsafe { libc::_exit(128 + sig) }
    }
    let b = sig as u8;
    let wr = SIG_PIPE_W.load(std::sync::atomic::Ordering::Relaxed);
    if wr >= 0 {
        unsafe {
            let ep = errno_ptr();
            let saved = ep.map(|p| *p);
            let _ = libc::write(wr, &b as *const u8 as *const libc::c_void, 1);
            if let (Some(p), Some(e)) = (ep, saved) {
                *p = e;
            }
        }
    }
}

#[cfg(unix)]
fn start_sig_thread() {
    SIG_THREAD.call_once(|| {
        let rd = SIG_PIPE_R.load(std::sync::atomic::Ordering::SeqCst);
        if rd < 0 {
            return;
        }
        let spawned = std::thread::Builder::new().spawn(move || loop {
            let mut b = [0u8; 1];
            let n = unsafe { libc::read(rd, b.as_mut_ptr() as *mut libc::c_void, 1) };
            if n == 1 {
                kill_all_and_exit(128 + b[0] as i32, None);
            }
            if n == 0 {
                break;
            }
        });
        if spawned.is_ok() {
            SIG_THREAD_UP.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });
}

/// Called once by the main shell process (not by applets).
pub fn init() {
    #[cfg(unix)]
    unsafe {
        OWN_GROUPS.store(libc::isatty(0) == 0, std::sync::atomic::Ordering::SeqCst);
        // Self-pipe: the handler only writes the signal number into a pipe; a helper thread
        // reads it and does the real work (killing children is not async-signal-safe).
        // Earlier versions *blocked* the signals and used sigwait, but a blocked mask is
        // inherited by every child process, so `kill -TERM` / Ctrl+C never reached them.
        let mut fds = [0 as libc::c_int; 2];
        if libc::pipe(fds.as_mut_ptr()) == 0 {
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            let fl = libc::fcntl(fds[1], libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(fds[1], libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
            SIG_PIPE_W.store(fds[1], std::sync::atomic::Ordering::SeqCst);
            SIG_PIPE_R.store(fds[0], std::sync::atomic::Ordering::SeqCst);
            for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_signal as *const () as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(s, &sa, std::ptr::null_mut());
            }
            // the reader thread starts with the first child process (start_sig_thread)
        }
    }
    #[cfg(windows)]
    unsafe {
        win_sig::init();
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        // The Job Object is created lazily, just before the first child process (ensure_job):
        // a script that never starts one does not pay for three kernel calls at startup.
        unsafe extern "system" fn handler(ctrl: u32) -> i32 {
            // CTRL_C_EVENT=0, CTRL_BREAK_EVENT=1, CLOSE=2
            let code = if ctrl == 0 || ctrl == 1 { 130 } else { 143 };
            kill_all_and_exit(code, None)
        }
        // A parent that started us with CREATE_NEW_PROCESS_GROUP (or that ignores Ctrl+C) leaves
        // Ctrl+C disabled for us; turn it back on so the handler below sees it.
        SetConsoleCtrlHandler(None, 0);
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

/// Windows: put flash-sh into a Job Object with KILL_ON_JOB_CLOSE, once, before the first child
/// process is created (children inherit the job, so terminating it kills the whole tree, and if
/// flash-sh itself dies the job handle closes and Windows kills the rest). No-op elsewhere.
pub fn ensure_job() {
    #[cfg(windows)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            use windows_sys::Win32::System::JobObjects::*;
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if !job.is_null() {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if configured != 0 && AssignProcessToJobObject(job, GetCurrentProcess()) != 0 {
                    JOB.store(job as isize, std::sync::atomic::Ordering::SeqCst);
                } else {
                    windows_sys::Win32::Foundation::CloseHandle(job);
                }
            }
        });
    }
}

/// Prepare a command so we can kill its whole tree later.
pub fn configure(_cmd: &mut Command) {
    ensure_job();
    #[cfg(unix)]
    start_sig_thread();
    #[cfg(unix)]
    {
        if OWN_GROUPS.load(std::sync::atomic::Ordering::SeqCst) {
            use std::os::unix::process::CommandExt;
            _cmd.process_group(0);
        }
    }
}

/// The native Windows launcher consumes a complete environment from Command::get_envs.
/// Shell and `env` already build one explicitly. Snapshot inherited variables for the
/// other applets before they apply their own overrides/removals.
pub(crate) fn inherited_command(exe: std::path::PathBuf) -> Command {
    let mut cmd = Command::new(exe);
    if cfg!(windows) {
        cmd.env_clear().envs(std::env::vars_os());
    }
    cmd
}

/// `env` and `find -exec` / `xargs` inherit the applet's standard streams.
pub(crate) fn status(cmd: &mut Command) -> io::Result<std::process::ExitStatus> {
    #[cfg(not(windows))]
    return cmd.status();
    #[cfg(windows)]
    {
        let mut child = crate::shell::spawn_with_io(
            cmd,
            &crate::shell::Io::from_std(),
            CommandKind::External,
        )?;
        let result = child.wait();
        unregister(child.id());
        result
    }
}

pub fn register(c: &Child) {
    CHILDREN.lock().unwrap().push(c.id());
}

pub fn unregister(pid: u32) {
    {
        let mut v = CHILDREN.lock().unwrap();
        if let Some(i) = v.iter().position(|&p| p == pid) {
            v.swap_remove(i);
        }
    }
    crate::jobs::unnote_child(pid);
}

pub(crate) enum CommandKind {
    Background,
    External,
    Timeout,
}

/// One waited command, never the shell's outer JOB or a sibling pipeline stage.
#[cfg(windows)]
struct CommandTree {
    job: OwnedHandle,
    reap_on_exit: bool,
}

pub(crate) fn signal(child: &Child, sig: i32) {
    if !(1..=64).contains(&sig) {
        return;
    }
    #[cfg(windows)]
    unsafe {
        if sig != 9 && try_soft_signal(child.id(), sig) {
            return;
        }
        let code = 128 + sig as u32;
        if let Some(tree) = &child.tree {
            if job::TerminateJobObject(tree.job.as_raw_handle(), code) != 0 {
                return;
            }
        }
        windows_sys::Win32::System::Threading::TerminateProcess(
            child.process.as_raw_handle(),
            code,
        );
    }
    #[cfg(unix)]
    unsafe {
        let pid = child.id();
        if pid > 1 && pid <= i32::MAX as u32 {
            libc::kill(-(pid as i32), sig);
        }
        if pid > 0 && pid <= i32::MAX as u32 {
            libc::kill(pid as i32, sig);
        }
    }
}

#[cfg(windows)]
impl CommandTree {
    fn prepare(kind: CommandKind, keep_desc_override: Option<bool>) -> io::Result<Option<Self>> {
        // Thread-backed `cmd &` also waits synchronously. Only a background
        // `timeout` needs its own job, and only for explicit expiry.
        // Setting `FLASH_SH_KEEP_DESCENDANTS=1` opts out of reaping surviving
        // grandchildren when a foreground external command exits.
        let keep_desc = keep_desc_override.unwrap_or_else(|| {
            matches!(
                std::env::var_os("FLASH_SH_KEEP_DESCENDANTS").as_deref(),
                Some(v) if v == "1"
            )
        });
        let reap_on_exit = crate::jobs::current().is_none() && !keep_desc;
        if matches!(kind, CommandKind::Background)
            || (!reap_on_exit && !matches!(kind, CommandKind::Timeout))
        {
            return Ok(None);
        }
        // NULL security attributes: the shell alone owns this anonymous job.
        let raw = unsafe { job::CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        if reap_on_exit && !Self::set_limits(&job, false) {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self { job, reap_on_exit }))
    }

    fn terminate_now(self, code: u32) {
        let _ = Self::set_limits(&self.job, true);
        let _ = unsafe { job::TerminateJobObject(self.job.as_raw_handle(), code) };
    }

    /// After saving the root status, before any pipeline / substitution join.
    fn finish(self) {
        use std::time::{Duration, Instant};
        if !self.reap_on_exit || Self::active(&self.job) == Some(0) {
            return;
        }
        // A failed query isn't evidence of an empty tree. KILL_ON_JOB_CLOSE
        // remains armed even if sealing or termination fails.
        let _ = Self::set_limits(&self.job, true);
        if unsafe { job::TerminateJobObject(self.job.as_raw_handle(), 137) } == 0 {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(50);
        while matches!(Self::active(&self.job), Some(n) if n != 0) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn set_limits(job: &OwnedHandle, seal: bool) -> bool {
        let mut info = job::JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let limits = &mut info.BasicLimitInformation;
        limits.LimitFlags = job::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if seal {
            limits.LimitFlags |= job::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            limits.ActiveProcessLimit = 0;
        }
        unsafe {
            job::SetInformationJobObject(
                job.as_raw_handle(),
                job::JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(info).cast(),
                std::mem::size_of_val(&info) as u32,
            ) != 0
        }
    }

    fn active(job: &OwnedHandle) -> Option<u32> {
        let mut info = job::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            job::QueryInformationJobObject(
                job.as_raw_handle(),
                job::JobObjectBasicAccountingInformation,
                std::ptr::addr_of_mut!(info).cast(),
                std::mem::size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(info.ActiveProcesses)
    }
}

pub fn kill_all_and_exit(code: i32, msg: Option<&str>) -> ! {
    use std::io::Write;
    crate::shell::flush_out();
    let _ = std::io::stdout().flush();
    if let Some(m) = msg {
        eprintln!("{}", m);
    }
    let _ = std::io::stderr().flush();
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        let job = JOB.load(std::sync::atomic::Ordering::SeqCst);
        if job != 0 {
            TerminateJobObject(job as _, code as u32);
        }
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        for pid in CHILDREN.lock().map(|v| v.clone()).unwrap_or_default() {
            if pid == 0 {
                continue;
            }
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, code as u32);
                CloseHandle(h);
            }
        }
    }
    #[cfg(unix)]
    unsafe {
        let own = OWN_GROUPS.load(std::sync::atomic::Ordering::SeqCst);
        for pid in CHILDREN.lock().map(|v| v.clone()).unwrap_or_default() {
            if pid == 0 || pid > i32::MAX as u32 {
                continue;
            }
            if own && pid > 1 {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

/// Convert a non-negative finite timeout in seconds into a `Duration`, clamped to 100 years
/// so extreme values never panic in `Duration::from_secs_f64` or overflow `Instant`.
pub fn safe_duration(secs: f64) -> Option<std::time::Duration> {
    const MAX_TIMEOUT_SECS: f64 = 3_153_600_000.0; // 100 years
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let clamped = secs.min(MAX_TIMEOUT_SECS);
    std::time::Duration::try_from_secs_f64(clamped).ok()
}

pub fn start_timeout(secs: f64) {
    let Some(dur) = safe_duration(secs) else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(dur);
        kill_all_and_exit(124, Some(&format!("flash-sh: timed out after {}s, process tree killed", secs)));
    });
}

/// `timeout` started as an applet process (from xargs, find -exec, env ...): nothing to set up;
/// the child gets its own process group / Job Object in timeout::run.
pub fn init_applet_tree() {}

/// Applet processes: restore default SIGPIPE so `yes | head` terminates quietly.
pub fn applet_init() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// Exit status of a finished child, bash style (128+signal on Unix).
pub fn status_code(st: std::process::ExitStatus) -> i32 {
    if let Some(c) = st.code() {
        return win_signal_status(c);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(s) = st.signal() {
            return 128 + s;
        }
    }
    1
}

/// MSYS/Cygwin programs (Git Bash's sh, coreutils) killed by a signal report the exit code
/// `signal << 8` to a native parent (TERM -> 3840, INT -> 512). Git Bash shows these as 128+n;
/// so do we. Other codes are passed through.
pub fn win_signal_status(c: i32) -> i32 {
    if cfg!(windows) && c > 255 && c & 0xff == 0 && (1..=64).contains(&(c >> 8)) {
        128 + (c >> 8)
    } else {
        c
    }
}
