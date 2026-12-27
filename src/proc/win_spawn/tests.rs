use super::*;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::System::JobObjects::{
    JobObjectBasicAccountingInformation, QueryInformationJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
};

#[test]
fn whitelist_deduplicates_merged_streams() -> io::Result<()> {
    let mut io = Io::default();
    let (_reader, writer) = crate::shell::make_pipe()?;
    io.fds[1] = Some(Arc::new(writer));
    io.fds[2] = io.fds[1].clone();
    let streams = Stdio::new(&io, false)?;
    assert_eq!(streams.copies.len(), 2); // NUL for closed stdin, one shared writer
    assert_eq!(streams.slots[1], streams.slots[2]);
    for copy in &streams.copies {
        let mut flags = 0;
        check(unsafe { GetHandleInformation(copy.as_raw_handle(), &mut flags) })?;
        assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
    }
    assert!(!usable(null_mut()));
    assert!(!usable(INVALID_HANDLE_VALUE));
    assert!(!usable(7usize as HANDLE)); // legacy console pseudo-handle
    Ok(())
}

fn probe() -> io::Result<command::Launch> {
    // Run this test binary in list-only mode, with private NUL streams.
    let mut cmd = crate::proc::inherited_command(std::env::current_exe()?);
    command::Launch::new(cmd.arg("--list"))
}

#[test]
fn suspended_fallback_assigns_before_resume() -> io::Result<()> {
    let tree = CommandTree::prepare(CommandKind::Timeout, None)?.unwrap();
    let job = tree.job.try_clone()?;
    let mut child = create(&probe()?, &Stdio::new(&Io::default(), false)?, Some(tree), true)?;
    assert!(child.wait_for(5000)?.unwrap().success());
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    check(unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            std::ptr::addr_of_mut!(info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    })?;
    assert_eq!((info.TotalProcesses, info.ActiveProcesses), (1, 0));
    Ok(())
}

#[test]
fn suspended_fallback_rejects_a_sealed_job() -> io::Result<()> {
    let tree = CommandTree::prepare(CommandKind::External, None)?.unwrap();
    assert!(CommandTree::set_limits(&tree.job, true));
    let job = tree.job.try_clone()?;
    assert!(create(&probe()?, &Stdio::new(&Io::default(), false)?, Some(tree), true).is_err());
    assert_eq!(CommandTree::active(&job), Some(0));
    Ok(())
}
