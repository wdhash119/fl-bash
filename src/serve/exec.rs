//! Streaming isolated command execution with process-tree timeout & cancellation (`EXEC` / `CANCEL`).
//!
//! Each `EXEC` request spawns `current_exe() --standby` and dispatches an `FSH1` frame:
//! - Full OS process isolation per command (env/cwd/traps never leak into `--serve`).
//! - Real-time streaming of stdout and stderr chunks over FSH2.
//! - Deterministic process-tree cleanup on timeout or `CANCEL` (Unix process group `killpg`;
//!   Windows Job Object inside `--standby` + `taskkill /T /F` on cancel).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::fs::expand_user_path;
use super::json::{JsonBuf, JsonVal};
use super::{FrameWriter, FLAG_BINARY, FLAG_END, MSG_EXEC_EXIT, MSG_EXEC_STDERR, MSG_EXEC_STDOUT};

pub struct ActiveExec {
    pub pid: u32,
    pub cancelled: Arc<AtomicBool>,
}

pub type ExecRegistry = Arc<Mutex<HashMap<u32, ActiveExec>>>;

/// Kill the whole process tree of an `EXEC` child (Unix: `-pgid`; Windows: `taskkill /T /F`).
pub fn kill_exec_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        if pid <= i32::MAX as u32 && pid > 1 {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
        libc::kill(pid as i32, libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(150));
        if pid <= i32::MAX as u32 && pid > 1 {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn write_fsh1_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn build_fsh1_frame(timeout_ms: u64, cwd: &str, cmd: &str, env_pairs: &[(String, String)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64 + cwd.len() + cmd.len());
    buf.extend_from_slice(b"FSH1");
    buf.extend_from_slice(&timeout_ms.to_le_bytes());
    write_fsh1_str(&mut buf, cwd);
    write_fsh1_str(&mut buf, cmd);
    buf.extend_from_slice(&(env_pairs.len() as u32).to_le_bytes());
    for (k, v) in env_pairs {
        write_fsh1_str(&mut buf, k);
        write_fsh1_str(&mut buf, v);
    }
    buf
}

fn build_merged_env(req: &JsonVal) -> Vec<(String, String)> {
    let mut map: Vec<(String, String)> = std::env::vars().collect();
    if let Some(obj) = req.get("env").and_then(JsonVal::as_obj) {
        for (k, v) in obj {
            let Some(vs) = v.as_str() else { continue };
            if let Some(existing) = map.iter_mut().find(|(ek, _)| {
                if cfg!(windows) {
                    ek.eq_ignore_ascii_case(k)
                } else {
                    ek == k
                }
            }) {
                existing.1 = vs.to_string();
            } else {
                map.push((k.clone(), vs.to_string()));
            }
        }
    }
    map
}

pub fn handle_exec(
    req_id: u32,
    req: &JsonVal,
    writer: &FrameWriter,
    registry: &ExecRegistry,
) -> Result<(), (String, String)> {
    let cmd_str = req
        .get_str("cmd")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'cmd'".into()))?;
    let cwd = req
        .get_str("cwd")
        .filter(|s| !s.trim().is_empty())
        .map(|s| expand_user_path(s).to_string_lossy().into_owned())
        .unwrap_or_default();
    let timeout_ms = req.get_u64("timeout_ms").unwrap_or(0);
    let env_pairs = build_merged_env(req);

    let exe = std::env::current_exe()
        .map_err(|e| ("INTERNAL_ERROR".into(), format!("cannot locate flash-sh exe: {}", e)))?;

    let mut child_cmd = Command::new(&exe);
    child_cmd
        .arg("--standby")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        child_cmd.process_group(0);
    }

    let mut child = child_cmd
        .spawn()
        .map_err(|e| ("SPAWN_ERROR".into(), format!("failed to spawn worker: {}", e)))?;

    let pid = child.id();
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut reg = registry.lock().unwrap();
        reg.insert(
            req_id,
            ActiveExec {
                pid,
                cancelled: cancelled.clone(),
            },
        );
    }

    let mut child_stdout = child.stdout.take().expect("piped stdout");
    let mut child_stderr = child.stderr.take().expect("piped stderr");
    let mut child_stdin = child.stdin.take().expect("piped stdin");

    // 1. Wait for 4-byte readiness magic "FSHR" from `--standby`.
    let mut ready = [0u8; 4];
    if let Err(e) = child_stdout.read_exact(&mut ready) {
        let _ = child.kill();
        let _ = child.wait();
        registry.lock().unwrap().remove(&req_id);
        return Err(("WORKER_ERROR".into(), format!("standby handshake failed: {}", e)));
    }
    if &ready != b"FSHR" {
        let _ = child.kill();
        let _ = child.wait();
        registry.lock().unwrap().remove(&req_id);
        return Err(("WORKER_ERROR".into(), "invalid standby readiness magic".into()));
    }

    // 2. Write FSH1 payload and close stdin to trigger execution.
    let started_at = Instant::now();
    let frame = build_fsh1_frame(timeout_ms, &cwd, cmd_str, &env_pairs);
    let _ = child_stdin.write_all(&frame);
    drop(child_stdin);

    // 3. Outer timeout watchdog (grace +2s over standby's internal timeout).
    let done_flag = Arc::new(AtomicBool::new(false));
    let timed_out_flag = Arc::new(AtomicBool::new(false));
    if timeout_ms > 0 {
        let done_c = done_flag.clone();
        let to_c = timed_out_flag.clone();
        let grace_ms = timeout_ms.saturating_add(2_000);
        std::thread::spawn(move || {
            let step = Duration::from_millis(50);
            let deadline = Instant::now() + Duration::from_millis(grace_ms);
            while Instant::now() < deadline {
                if done_c.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(step);
            }
            if !done_c.load(Ordering::Relaxed) {
                to_c.store(true, Ordering::SeqCst);
                kill_exec_tree(pid);
            }
        });
    }

    // 4. Stream stderr on a helper thread while streaming stdout on this thread.
    let writer_err = writer.clone();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match child_stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = writer_err.send(req_id, MSG_EXEC_STDERR, FLAG_BINARY, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut out_buf = [0u8; 8192];
    loop {
        match child_stdout.read(&mut out_buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = writer.send(req_id, MSG_EXEC_STDOUT, FLAG_BINARY, &out_buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let _ = stderr_thread.join();
    let status = child.wait();
    done_flag.store(true, Ordering::SeqCst);
    registry.lock().unwrap().remove(&req_id);

    let exit_code = match status {
        Ok(st) => crate::proc::status_code(st),
        Err(_) => -1,
    };
    let was_cancelled = cancelled.load(Ordering::SeqCst);
    let was_timed_out = timed_out_flag.load(Ordering::SeqCst)
        || (timeout_ms > 0
            && exit_code == 124
            && started_at.elapsed().as_millis() as u64 >= timeout_ms.saturating_sub(150));

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.i64("exit_code", exit_code as i64);
        o.bool("timed_out", was_timed_out);
        o.bool("cancelled", was_cancelled);
    });
    let _ = writer.send(req_id, MSG_EXEC_EXIT, FLAG_END, &jb.into_bytes());
    Ok(())
}
