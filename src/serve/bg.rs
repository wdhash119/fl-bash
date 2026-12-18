//! Detached managed background jobs (`BG_START` / `BG_LIST` / `BG_STATUS` / `BG_LOGS` / `BG_STOP`).
//!
//! Background jobs are spawned completely detached from `--serve` (`setsid` on Unix,
//! `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS` on Windows) so they survive SSH disconnects.
//! Job metadata is persisted under `~/.proma/jobs/<job_id>.json` and output is redirected to
//! `~/.proma/logs/<job_id>.log`, enabling full management across reconnects.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::fs::{atomic_write_bytes, display_path, expand_user_path, home_dir};
use super::json::{parse_json, JsonBuf, JsonVal};

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

struct BgJobRecord {
    job_id: String,
    pid: u32,
    cmd: String,
    cwd: String,
    log_path: String,
    started_at_ms: u64,
    proc_start_ticks: Option<u64>,
}

fn jobs_dir() -> PathBuf {
    home_dir().join(".proma").join("jobs")
}

fn logs_dir() -> PathBuf {
    home_dir().join(".proma").join("logs")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sanitize_job_id(raw: &str) -> Result<String, (String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 96
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(("INVALID_PARAM".into(), "invalid 'job_id'".into()));
    }
    Ok(trimmed.to_string())
}

/// Read Linux `/proc/<pid>/stat` field 22 (`starttime`) to guard against PID reuse.
#[cfg(target_os = "linux")]
fn read_proc_start_ticks(pid: u32) -> Option<u64> {
    let content = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let rparen = content.rfind(')')?;
    let rest = content.get(rparen + 2..)?;
    // Field 3 is index 0 in `rest`, so field 22 (starttime) is index 19.
    rest.split_whitespace().nth(19)?.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
fn read_proc_start_ticks(_pid: u32) -> Option<u64> {
    None
}

fn is_pid_alive(pid: u32, expected_ticks: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(cur_ticks) = read_proc_start_ticks(pid) else {
            return false;
        };
        if let Some(exp) = expected_ticks {
            if cur_ticks != exp {
                return false;
            }
        }
        // Check zombie state ('Z'): treat zombies as not running.
        if let Ok(content) = fs::read_to_string(format!("/proc/{}/stat", pid)) {
            if let Some(rparen) = content.rfind(')') {
                if content.get(rparen + 2..rparen + 3) == Some("Z") {
                    return false;
                }
            }
        }
        true
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = expected_ticks;
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        let _ = expected_ticks;
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{
                GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            };
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == 259 // STILL_ACTIVE
        }
    }
}

fn kill_bg_process(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        if pid <= i32::MAX as u32 && pid > 1 {
            libc::kill(-(pid as i32), sig);
        }
        libc::kill(pid as i32, sig);
    }
    #[cfg(windows)]
    {
        let mut args = vec!["/PID".to_string(), pid.to_string(), "/T".to_string()];
        if force {
            args.push("/F".to_string());
        }
        let _ = Command::new("taskkill")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn save_job_record(rec: &BgJobRecord) -> Result<(), String> {
    let dir = jobs_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create jobs dir failed: {}", e))?;
    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("job_id", &rec.job_id);
        o.u64("pid", rec.pid as u64);
        o.str("cmd", &rec.cmd);
        o.str("cwd", &rec.cwd);
        o.str("log_path", &rec.log_path);
        o.u64("started_at_ms", rec.started_at_ms);
        o.opt_u64("proc_start_ticks", rec.proc_start_ticks);
    });
    atomic_write_bytes(&dir.join(format!("{}.json", rec.job_id)), &jb.into_bytes())
}

fn load_job_record(job_id: &str) -> Result<BgJobRecord, (String, String)> {
    let path = jobs_dir().join(format!("{}.json", job_id));
    let raw = fs::read_to_string(&path)
        .map_err(|_| ("JOB_NOT_FOUND".into(), format!("background job not found: {}", job_id)))?;
    let val = parse_json(&raw)
        .map_err(|e| ("CORRUPT_JOB".into(), format!("corrupt job metadata: {}", e)))?;
    Ok(BgJobRecord {
        job_id: val.get_str("job_id").unwrap_or(job_id).to_string(),
        pid: val.get_u32("pid").unwrap_or(0),
        cmd: val.get_str("cmd").unwrap_or("").to_string(),
        cwd: val.get_str("cwd").unwrap_or("").to_string(),
        log_path: val.get_str("log_path").unwrap_or("").to_string(),
        started_at_ms: val.get_u64("started_at_ms").unwrap_or(0),
        proc_start_ticks: val.get_u64("proc_start_ticks"),
    })
}

fn job_to_json(o: &mut super::json::JsonObj, rec: &BgJobRecord) {
    let running = is_pid_alive(rec.pid, rec.proc_start_ticks);
    let log_size = fs::metadata(&rec.log_path).map(|m| m.len()).unwrap_or(0);
    o.str("job_id", &rec.job_id);
    o.u64("pid", rec.pid as u64);
    o.bool("running", running);
    o.str("cmd", &rec.cmd);
    o.str("cwd", &rec.cwd);
    o.str("log_path", &rec.log_path);
    o.u64("log_size", log_size);
    o.u64("started_at_ms", rec.started_at_ms);
}

pub fn handle_bg_start(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let cmd_str = req
        .get_str("cmd")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'cmd'".into()))?;
    let cwd_path = req
        .get_str("cwd")
        .filter(|s| !s.trim().is_empty())
        .map(expand_user_path)
        .unwrap_or_else(home_dir);

    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let started_at_ms = now_ms();
    let job_id = match req.get_str("job_id").filter(|s| !s.trim().is_empty()) {
        Some(custom) => sanitize_job_id(custom)?,
        None => format!("bg-{}-{}-{}", started_at_ms, std::process::id(), seq),
    };

    let log_path = match req.get_str("log_path").filter(|s| !s.trim().is_empty()) {
        Some(p) => expand_user_path(p),
        None => logs_dir().join(format!("{}.log", job_id)),
    };
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ("IO_ERROR".into(), format!("create log dir failed: {}", e)))?;
    }

    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|e| ("IO_ERROR".into(), format!("open log file failed: {}", e)))?;
    let log_file_err = log_file
        .try_clone()
        .map_err(|e| ("IO_ERROR".into(), format!("clone log fd failed: {}", e)))?;

    let exe = std::env::current_exe()
        .map_err(|e| ("INTERNAL_ERROR".into(), format!("cannot locate flash-sh exe: {}", e)))?;

    let mut command = Command::new(&exe);
    command
        .arg("-c")
        .arg(cmd_str)
        .current_dir(&cwd_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_err));

    if let Some(env_obj) = req.get("env").and_then(JsonVal::as_obj) {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                command.env(k, vs);
            }
        }
    }

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    let child = command
        .spawn()
        .map_err(|e| ("SPAWN_ERROR".into(), format!("bg spawn failed: {}", e)))?;
    let pid = child.id();
    let proc_start_ticks = read_proc_start_ticks(pid);

    // Reap in a detached background thread so the child doesn't become a zombie while `--serve` runs.
    std::thread::spawn(move || {
        let mut c = child;
        let _ = c.wait();
    });

    let rec = BgJobRecord {
        job_id,
        pid,
        cmd: cmd_str.to_string(),
        cwd: display_path(&cwd_path),
        log_path: display_path(&log_path),
        started_at_ms,
        proc_start_ticks,
    };
    save_job_record(&rec).map_err(|e| ("IO_ERROR".into(), e))?;

    let mut jb = JsonBuf::new();
    jb.obj(|o| job_to_json(o, &rec));
    Ok(jb.into_bytes())
}

pub fn handle_bg_list(_req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let dir = jobs_dir();
    let mut records: Vec<BgJobRecord> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json") {
                if let Ok(rec) = load_job_record(id) {
                    records.push(rec);
                }
            }
        }
    }
    records.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms));

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.arr("jobs", |arr| {
            for rec in &records {
                arr.obj(|jo| job_to_json(jo, rec));
            }
        });
    });
    Ok(jb.into_bytes())
}

pub fn handle_bg_status(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let job_id = sanitize_job_id(
        req.get_str("job_id")
            .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'job_id'".into()))?,
    )?;
    let rec = load_job_record(&job_id)?;
    let mut jb = JsonBuf::new();
    jb.obj(|o| job_to_json(o, &rec));
    Ok(jb.into_bytes())
}

pub fn handle_bg_logs(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let job_id = sanitize_job_id(
        req.get_str("job_id")
            .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'job_id'".into()))?,
    )?;
    let rec = load_job_record(&job_id)?;
    let running = is_pid_alive(rec.pid, rec.proc_start_ticks);

    let max_bytes = req.get_usize("max_bytes").unwrap_or(65_536).clamp(1024, 4 * 1024 * 1024);
    let tail_bytes = req.get_u64("tail_bytes");
    let offset_param = req.get_u64("offset");

    let mut f = fs::File::open(&rec.log_path)
        .map_err(|e| ("IO_ERROR".into(), format!("open job log failed: {}", e)))?;
    let total_size = f.metadata().map(|m| m.len()).unwrap_or(0);

    let start_offset = if let Some(tb) = tail_bytes {
        total_size.saturating_sub(tb.min(max_bytes as u64))
    } else {
        offset_param.unwrap_or(0).min(total_size)
    };

    let _ = f.seek(SeekFrom::Start(start_offset));
    let mut buf = vec![0u8; max_bytes];
    let n = f
        .read(&mut buf)
        .map_err(|e| ("IO_ERROR".into(), format!("read job log failed: {}", e)))?;
    buf.truncate(n);
    let next_offset = start_offset + n as u64;
    let content = String::from_utf8_lossy(&buf);

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("job_id", &rec.job_id);
        o.bool("running", running);
        o.u64("offset", start_offset);
        o.u64("next_offset", next_offset);
        o.u64("total_size", total_size);
        o.str("content", &content);
    });
    Ok(jb.into_bytes())
}

pub fn handle_bg_stop(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let job_id = sanitize_job_id(
        req.get_str("job_id")
            .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'job_id'".into()))?,
    )?;
    let force = req.get_bool("force").unwrap_or(false);
    let rec = load_job_record(&job_id)?;

    let was_running = is_pid_alive(rec.pid, rec.proc_start_ticks);
    if was_running {
        kill_bg_process(rec.pid, force);
        let deadline = std::time::Instant::now() + Duration::from_millis(1_500);
        while std::time::Instant::now() < deadline && is_pid_alive(rec.pid, rec.proc_start_ticks) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if is_pid_alive(rec.pid, rec.proc_start_ticks) {
            kill_bg_process(rec.pid, true);
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let still_running = is_pid_alive(rec.pid, rec.proc_start_ticks);

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("job_id", &rec.job_id);
        o.u64("pid", rec.pid as u64);
        o.bool("was_running", was_running);
        o.bool("running", still_running);
    });
    Ok(jb.into_bytes())
}
