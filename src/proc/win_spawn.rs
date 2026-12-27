//! The only Windows launch path. The caller supplies the complete environment
//! and three streams, never inheritable handles or a pre-built command line.
mod command;
#[cfg(test)]
mod tests;

use super::{CommandKind, CommandTree};
use crate::shell::Io;
use std::fs::OpenOptions;
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_CALL_NOT_IMPLEMENTED, ERROR_INSUFFICIENT_BUFFER,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Threading::*;

pub(crate) struct Child {
    pub(super) process: OwnedHandle,
    pub(super) tree: Option<CommandTree>,
    pid: u32,
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_inner(true)
    }

    pub(crate) fn wait_bg(&mut self) -> io::Result<ExitStatus> {
        self.wait_inner(false)
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_for(0)
    }

    fn wait_inner(&mut self, kill_on_sig: bool) -> io::Result<ExitStatus> {
        let process = self.process.as_raw_handle();
        let sig_evt = if crate::jobs::current().is_none() {
            super::sig_event_handle()
        } else {
            null_mut()
        };
        if sig_evt.is_null() {
            return self.wait_for(INFINITE)?.ok_or_else(|| io::ErrorKind::TimedOut.into());
        }
        let handles = [process, sig_evt];
        loop {
            match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(unsafe { GetExitCodeProcess(process, &mut code) })?;
                    if let Some(tree) = self.tree.take() {
                        tree.finish();
                    }
                    return Ok(ExitStatus::from_raw(code));
                }
                x if x == WAIT_OBJECT_0 + 1 => {
                    if let Some(sig) = super::peek_unignored_signal() {
                        if kill_on_sig {
                            let code = 128 + sig as u32;
                            if let Some(tree) = self.tree.take() {
                                tree.terminate_now(code);
                            } else {
                                unsafe { TerminateProcess(process, code) };
                            }
                            let _ = unsafe { WaitForSingleObject(process, 50) };
                            return Ok(ExitStatus::from_raw(code));
                        }
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "signal"));
                    }
                }
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }

    fn wait_for(&mut self, ms: u32) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // Do not use STILL_ACTIVE to poll: 259 is also a valid exit code.
        match unsafe { WaitForSingleObject(process, ms) } {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_OBJECT_0 => {}
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0;
        check(unsafe { GetExitCodeProcess(process, &mut code) })?;
        if let Some(tree) = self.tree.take() {
            tree.finish();
        }
        Ok(Some(ExitStatus::from_raw(code)))
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Legacy console handles have their two low bits set. They aren't kernel
// handles and must not go into HANDLE_LIST. Modern console handles are real.
fn usable(h: HANDLE) -> bool {
    !h.is_null() && h != INVALID_HANDLE_VALUE && (h as isize) > 0 && h as usize & 3 != 3
}

struct Stdio {
    slots: [HANDLE; 3],
    copies: Vec<OwnedHandle>,
    extra_fds: Vec<(usize, usize)>,
}

impl Stdio {
    fn new(io: &Io, pass_extra: bool) -> io::Result<Self> {
        let mut result = Self {
            slots: [null_mut(); 3],
            copies: Vec::with_capacity(3),
            extra_fds: Vec::new(),
        };
        let mut src_to_copy: Vec<(HANDLE, HANDLE)> = Vec::with_capacity(6);
        let process = unsafe { GetCurrentProcess() };
        for i in 0..3 {
            let mut source = io.fds[i].as_ref().map_or(null_mut(), |f| f.as_raw_handle());
            let device;
            if usable(source) {
                // `2>&1` must refer to the same handle in STARTUPINFO, but
                // UpdateProcThreadAttribute accepts it only once in the list.
                if let Some(&(_, existing)) = src_to_copy.iter().find(|&&(s, _)| s == source) {
                    result.slots[i] = existing;
                    continue;
                }
            } else {
                let name = if !source.is_null()
                    && source != INVALID_HANDLE_VALUE
                    && source as usize & 3 == 3
                {
                    if i == 0 { "CONIN$" } else { "CONOUT$" }
                } else {
                    "NUL"
                };
                device = OpenOptions::new().read(i == 0).write(i != 0).open(name)?;
                source = device.as_raw_handle();
                if !usable(source) {
                    return Err(io::Error::other("invalid standard device handle"));
                }
            }
            let mut copy = null_mut();
            check(unsafe {
                DuplicateHandle(process, source, process, &mut copy, 0, 1, DUPLICATE_SAME_ACCESS)
            })?;
            // SAFETY: DuplicateHandle succeeded and we own this new handle.
            result.copies.push(unsafe { OwnedHandle::from_raw_handle(copy) });
            if !usable(copy) {
                return Err(io::Error::other("invalid stdio duplicate"));
            }
            if io.fds[i].is_some() {
                src_to_copy.push((source, copy));
            }
            result.slots[i] = copy;
        }
        if pass_extra {
            let mut add_extra = |fd_num: usize, f: &std::fs::File| -> io::Result<()> {
                let source = f.as_raw_handle();
                if !usable(source) {
                    return Ok(());
                }
                if let Some(&(_, existing)) = src_to_copy.iter().find(|&&(s, _)| s == source) {
                    result.extra_fds.push((fd_num, existing as usize));
                    return Ok(());
                }
                let mut copy = null_mut();
                check(unsafe {
                    DuplicateHandle(process, source, process, &mut copy, 0, 1, DUPLICATE_SAME_ACCESS)
                })?;
                result.copies.push(unsafe { OwnedHandle::from_raw_handle(copy) });
                if usable(copy) {
                    src_to_copy.push((source, copy));
                    result.extra_fds.push((fd_num, copy as usize));
                }
                Ok(())
            };
            for fd_num in 3..10 {
                if let Some(f) = io.fds[fd_num].as_deref() {
                    add_extra(fd_num, f)?;
                }
            }
            if let Some(extra) = io.extra.as_deref() {
                for (fd_num, f) in extra {
                    if *fd_num >= 3 {
                        add_extra(*fd_num, f)?;
                    }
                }
            }
        }
        Ok(result)
    }

    fn extra_fds_env(&self) -> Option<String> {
        if self.extra_fds.is_empty() {
            return None;
        }
        let mut s = String::new();
        for (i, (fd, h)) in self.extra_fds.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(s, "{}:{}", fd, h);
        }
        Some(s)
    }
}

// Word-aligned backing storage. Delete the list before releasing either
// the storage or the attribute values, which Windows borrows until deletion.
struct Attributes(Vec<usize>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || bytes == 0 {
            return Err(err);
        }
        let mut words = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(words.as_mut_ptr().cast(), count, 0, &mut bytes)
        })?;
        Ok(Self(words))
    }

    fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    fn add(&mut self, key: u32, values: &[HANDLE]) -> io::Result<()> {
        check(unsafe {
            UpdateProcThreadAttribute(
                self.ptr(),
                0,
                key as usize,
                values.as_ptr().cast(),
                size_of_val(values),
                null_mut(),
                null(),
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.ptr()) }
    }
}

fn unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error().map(|n| n as u32),
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_CALL_NOT_IMPLEMENTED)
    )
}

pub(crate) fn spawn(cmd: &Command, io: &Io, kind: CommandKind, keep_desc: Option<bool>) -> io::Result<Child> {
    let mut launch = command::Launch::new(cmd)?;
    let tree = CommandTree::prepare(kind, keep_desc)?;
    let streams = Stdio::new(io, launch.is_self)?;
    if let Some(ef) = streams.extra_fds_env() {
        launch.append_env("FLASH_SH_EXTRA_FDS", &ef);
    }
    create(&launch, &streams, tree, false)
}

fn create(
    launch: &command::Launch,
    streams: &Stdio,
    tree: Option<CommandTree>,
    mut suspended: bool,
) -> io::Result<Child> {
    let handles: Vec<_> = streams.copies.iter().map(AsRawHandle::as_raw_handle).collect();
    let job = tree.as_ref().map(|t| t.job.as_raw_handle());
    loop {
        let atomic = job.is_some() && !suspended;
        let mut attrs = Attributes::new(1 + u32::from(atomic))?;
        attrs.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        if atomic {
            if let Err(e) = attrs.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, job.as_slice()) {
                if !unsupported(&e) {
                    return Err(e);
                }
                suspended = true;
                continue;
            }
        }
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [si.StartupInfo.hStdInput, si.StartupInfo.hStdOutput, si.StartupInfo.hStdError] =
            streams.slots;
        si.lpAttributeList = attrs.ptr();
        let mut pi = PROCESS_INFORMATION::default();
        let mut flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        if !super::console_attached() {
            flags |= CREATE_NO_WINDOW;
        }
        if suspended {
            flags |= CREATE_SUSPENDED;
        }
        // CreateProcessW can modify the input buffer, including on a failed
        // attempt. Every attempt has the same mandatory, nonempty whitelist.
        let mut line = launch.line.clone();
        let result = check(unsafe {
            CreateProcessW(
                launch.exe.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                flags,
                launch.env.as_ptr().cast(),
                launch.cwd.as_ref().map_or(null(), |d| d.as_ptr()),
                std::ptr::addr_of!(si).cast(),
                &mut pi,
            )
        });
        if let Err(e) = result {
            if atomic && unsupported(&e) {
                suspended = true;
                continue;
            }
            return Err(e);
        }
        // SAFETY: CreateProcessW transferred both handles to the caller.
        let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess) };
        let _thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread) };
        if suspended {
            // Older Windows: no user code may run until assignment succeeds.
            let job = job.expect("suspended launch requires a job");
            let admission = check(unsafe { AssignProcessToJobObject(job, pi.hProcess) }).and_then(
                |()| match unsafe { ResumeThread(pi.hThread) } {
                    1 => Ok(()),
                    u32::MAX => Err(io::Error::last_os_error()),
                    _ => Err(io::Error::other("unexpected initial thread suspend count")),
                },
            );
            if let Err(err) = admission {
                // No PID lookup or job-wide kill: this exact process never
                // became a registered child and must not be left suspended.
                unsafe {
                    if TerminateProcess(pi.hProcess, 1) != 0 {
                        WaitForSingleObject(pi.hProcess, 1000);
                    }
                }
                return Err(err);
            }
        }
        return Ok(Child {
            process,
            tree,
            pid: pi.dwProcessId,
        });
    }
}
