//! Process reporting applets: `ps`, `pgrep`, `pkill`, `lsof`.
//!
//! Contract: GNU `procps-ng` argument handling and column layout; the process set is the local
//! machine's. Windows data comes from the Toolhelp snapshot (`CreateToolhelp32Snapshot` +
//! `Process32FirstW`/`Process32NextW`/`Module32FirstW`), Unix data from `/proc`.
//! Killing reuses `crate::jobs::signal_pid`, so `pkill` follows the same Windows semantics as the
//! `kill` builtin (TerminateProcess, exit code 128+sig).
use crate::shell::Io;
use std::path::Path;

// ------------------------------------------------------------------ shared data layer

#[derive(Clone)]
struct ProcInfo {
    pid: u32,
    ppid: u32,
    name: String,
    cmd: String,
}

/// Convert a null-terminated wide string (from a Win32 API) to a Rust String.
#[cfg(windows)]
fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Get the full executable path of a process via QueryFullProcessImageNameW.
#[cfg(windows)]
fn process_image(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok != 0 {
            Some(wide_to_string(&buf[..len as usize]))
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn snapshot() -> Vec<ProcInfo> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut result = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == !0usize as *mut _ {
            return result;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let name = wide_to_string(&pe.szExeFile);
                let cmd = process_image(pe.th32ProcessID).unwrap_or_else(|| name.clone());
                result.push(ProcInfo {
                    pid: pe.th32ProcessID,
                    ppid: pe.th32ParentProcessID,
                    name,
                    cmd,
                });
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    result
}

#[cfg(unix)]
fn snapshot() -> Vec<ProcInfo> {
    let mut result = Vec::new();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return result,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let pid: u32 = match name_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        // Parse /proc/<pid>/stat: pid (comm) state ppid ...
        let stat = match std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        // comm can contain spaces/parens; find the LAST ')' to locate the end of comm
        let close_paren = match stat.rfind(')') {
            Some(i) => i,
            None => continue,
        };
        let rest = &stat[close_paren + 2..]; // skip ") "
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // fields[0] = state, fields[1] = ppid, fields[4] = tty_nr, fields[19] = starttime
        let ppid: u32 = fields.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let comm_start = match stat.find('(') {
            Some(i) => i + 1,
            None => continue,
        };
        let comm = stat[comm_start..close_paren].to_string();
        let cmd = std::fs::read(format!("/proc/{}/cmdline", pid))
            .map(|bytes| {
                bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_else(|_| comm.clone());
        if cmd.is_empty() {
            // kernel threads have empty cmdline; use comm
            result.push(ProcInfo { pid, ppid, name: comm.clone(), cmd: comm });
        } else {
            result.push(ProcInfo { pid, ppid, name: comm, cmd });
        }
    }
    result
}

/// Format CPU time (seconds) as HH:MM:SS.
fn fmt_hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// Format CPU time (seconds) as M:SS or H:MM:SS (GNU ps aux TIME column).
fn fmt_short_time(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Get CPU time (user + kernel, in seconds) for a Windows process.
#[cfg(windows)]
fn process_cpu_time(pid: u32) -> u64 {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return 0;
        }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut creation, mut exit, mut kernel, mut user) = (z, z, z, z);
        let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(h);
        if ok != 0 {
            let to_u64 = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
            (to_u64(kernel) + to_u64(user)) / 10_000_000
        } else {
            0
        }
    }
}

/// Get creation time of a Windows process as Unix seconds (UTC).
#[cfg(windows)]
fn process_creation_time(pid: u32) -> Option<i64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut creation, mut exit, mut kernel, mut user) = (z, z, z, z);
        let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(h);
        if ok != 0 {
            let ft = (creation.dwHighDateTime as u64) << 32 | creation.dwLowDateTime as u64;
            if ft > 0 {
                // FILETIME: 100ns since 1601-01-01; Unix epoch is 116444736000000000 in 100ns
                Some((ft / 10_000_000) as i64 - 11644473600)
            } else {
                None
            }
        } else {
            None
        }
    }
}

/// Get working set size (bytes) of a Windows process.
#[cfg(windows)]
/// Total user+system CPU seconds of one process, for the TIME column.
fn process_cpu_secs(pid: u32) -> u64 {
    #[cfg(windows)]
    {
        process_cpu_time(pid)
    }
    #[cfg(unix)]
    {
        std::fs::read_to_string(format!("/proc/{}/stat", pid))
            .ok()
            .and_then(|s| {
                let close = s.rfind(')')?;
                let fields: Vec<&str> = s[close + 2..].split_whitespace().collect();
                let utime: u64 = fields.get(11)?.parse().ok()?;
                let stime: u64 = fields.get(12)?.parse().ok()?;
                Some((utime + stime) / 100)
            })
            .unwrap_or(0)
    }
}

fn process_working_set(pid: u32) -> Option<usize> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = K32GetProcessMemoryInfo(h, &mut counters, counters.cb);
        CloseHandle(h);
        if ok != 0 {
            Some(counters.WorkingSetSize)
        } else {
            None
        }
    }
}

/// Get total physical memory in bytes.
#[cfg(windows)]
fn total_physical_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            ms.ullTotalPhys
        } else {
            0
        }
    }
}

/// Get the current username (Windows: USERNAME env var; Unix: USER/LOGNAME env var).
fn current_user() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".into())
}

/// Format a Unix timestamp as START column: "HH:MM" if today, "MonDD" otherwise.
fn fmt_start(unix_secs: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    // ps prints local time, so shift into the local zone before splitting into days
    let (east, _) = crate::applets::sys_ops::local_tz_offset();
    let unix_secs = unix_secs + east;
    let days = unix_secs.div_euclid(86400);
    let (_y, _m, d) = crate::applets::sys_ops::civil_from_days(days);
    // 1970-01-01 was Thursday (weekday 4 in Sun=0 indexing)
    let weekday = ((days % 7) + 4).rem_euclid(7) as usize;
    let now_days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 / 86400)
        .unwrap_or(0);
    if days == now_days {
        let rem = unix_secs.rem_euclid(86400);
        format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60)
    } else {
        format!("{}{:02}", DAYS[weekday], d)
    }
}

// ------------------------------------------------------------------ ps

/// `ps` — display process status.
///
/// Supported forms: `ps` (default), `ps -A`, `-e`, `-a`, `x`, `ax`, `aux`, `-ef`, `-l`,
/// `ps -p PID[,PID...]`, `ps PID...`, `--no-headers`, `-w`.
pub fn ps(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let _ = cwd;
    let mut show_all = false;
    let mut bsd_style = false;
    let mut full_format = false;
    let mut long_format = false;
    let mut no_headers = false;
    let mut pids: Vec<u32> = vec![];
    let mut positional_pids: Vec<u32> = vec![];
    let mut done = false;
    let mut i = 0;

    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--no-headers" || a == "--no-heading" || a == "-h" {
                no_headers = true;
            } else if a == "--help" {
                io.out("Usage: ps [options]\nDisplay information about processes.\n\n  -A, -e    select all processes\n  -a        select all with a terminal\n  x         include processes without a terminal\n  u         user-oriented format (BSD)\n  f         ASCII tree (BSD)\n  l         long format\n  -p PID    select by PID\n  -w        wide output\n      --no-headers  do not print the header line\n");
                return 0;
            } else if a == "--version" {
                io.out("ps (flash-sh)\n");
                return 0;
            } else if a.starts_with("--") {
                io.err(&format!("ps: unrecognized option '{}'\n", a));
                return 1;
            } else if a.starts_with("-p") {
                let val = if a.len() > 2 { &a[2..] } else { i += 1; match args.get(i) { Some(v) => v.as_str(), None => { io.err("ps: option requires an argument\n"); return 1; } } };
                for part in val.split(',') {
                    match part.trim().parse::<u32>() {
                        Ok(p) => pids.push(p),
                        Err(_) => { io.err(&format!("ps: invalid PID '{}'\n", part.trim())); return 1; }
                    }
                }
            } else if a == "-p" {
                i += 1;
                match args.get(i) {
                    Some(v) => {
                        for part in v.split(',') {
                            match part.trim().parse::<u32>() {
                                Ok(p) => pids.push(p),
                                Err(_) => { io.err(&format!("ps: invalid PID '{}'\n", part.trim())); return 1; }
                            }
                        }
                    }
                    None => { io.err("ps: option requires an argument\n"); return 1; }
                }
            } else if a == "-w" || a == "-H" {
                // accepted, no-op for our approximation
            } else if a.starts_with('-') {
                for c in a[1..].chars() {
                    match c {
                        'A' | 'e' => show_all = true,
                        'a' | 'x' => show_all = true, // approximation: treat as "all"
                        'u' => bsd_style = true,
                        // -f selects the SYSV full table, not the BSD user table
                        'f' => full_format = true,
                        'l' => long_format = true,
                        'w' | 'H' | 'j' | 'n' | 'q' | 's' | 'y' => {}
                        _ => { io.err(&format!("ps: unrecognized option -- '{}'\n", c)); return 1; }
                    }
                }
            }
        } else {
            // Positional: either BSD flags (a,u,x,e,f,l) or PIDs
            let is_bsd = a.chars().all(|c| "auxeflAjH".contains(c)) && !a.is_empty();
            if is_bsd {
                for c in a.chars() {
                    match c {
                        'a' | 'x' | 'e' => show_all = true,
                        'u' => bsd_style = true,
                        'f' => full_format = true,
                        'l' => long_format = true,
                        _ => {}
                    }
                }
            } else {
                match a.parse::<u32>() {
                    Ok(p) => positional_pids.push(p),
                    Err(_) => { io.err(&format!("ps: '{}': invalid value\n", a)); return 1; }
                }
            }
        }
        i += 1;
    }
    pids.extend(positional_pids);

    let all = snapshot();
    let self_pid = std::process::id();

    // Select processes
    let selected: Vec<ProcInfo> = if !pids.is_empty() {
        all.iter().filter(|p| pids.contains(&p.pid)).cloned().collect()
    } else if show_all || bsd_style || long_format {
        all.clone()
    } else {
        // Default: self + direct children (Windows) or same-terminal processes (Unix)
        #[cfg(windows)]
        {
            all.iter().filter(|p| p.pid == self_pid || p.ppid == self_pid).cloned().collect()
        }
        #[cfg(unix)]
        {
            // Approximation: processes with the same controlling terminal as us.
            // Read our own tty_nr from /proc/self/stat field 7.
            let my_tty = std::fs::read_to_string("/proc/self/stat")
                .ok()
                .and_then(|s| {
                    let close = s.rfind(')')?;
                    let rest = &s[close + 2..];
                    let fields: Vec<&str> = rest.split_whitespace().collect();
                    fields.get(4)?.parse::<i64>().ok()
                })
                .unwrap_or(0);
            if my_tty == 0 {
                // No terminal; fall back to self only
                all.iter().filter(|p| p.pid == self_pid).cloned().collect()
            } else {
                // Filter by tty_nr — we don't store it in ProcInfo, so approximate with self + children
                all.iter().filter(|p| p.pid == self_pid || p.ppid == self_pid).cloned().collect()
            }
        }
    };

    let mut out = String::new();

    if full_format && !bsd_style && !long_format {
        // `ps -f` prints user, parent, start time and command in GNU's columns
        if !no_headers {
            out.push_str("UID          PID    PPID  C STIME TTY          TIME CMD\n");
        }
        let user = current_user();
        for p in &selected {
            let start = process_creation_time(p.pid).map(fmt_start).unwrap_or_else(|| "?".into());
            out.push_str(&format!(
                "{:<8}{:>8}{:>8}{:>3} {:<6}{:<8} {:>8} {}\n",
                user,
                p.pid,
                p.ppid,
                0,
                start,
                "?",
                fmt_hms(process_cpu_secs(p.pid)),
                p.cmd
            ));
        }
    } else if bsd_style || long_format {
        // BSD/Unix extended format
        if !no_headers {
            out.push_str("USER         PID %CPU %MEM    VSZ   RSS TTY      STAT START   TIME COMMAND\n");
        }
        #[cfg(windows)]
        let total_mem = total_physical_memory();
        #[cfg(unix)]
        let total_mem = {
            std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("MemTotal:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(|kb| kb * 1024)
                })
                .unwrap_or(0)
        };
        let user = current_user();
        for p in &selected {
            let cpu = 0.0f64;
            let mem = {
                #[cfg(windows)]
                {
                    process_working_set(p.pid)
                        .map(|ws| ws as f64 / total_mem as f64 * 100.0)
                        .unwrap_or(0.0)
                }
                #[cfg(unix)]
                {
                    // Approximate: read VmRSS from /proc/<pid>/status
                    std::fs::read_to_string(format!("/proc/{}/status", p.pid))
                        .ok()
                        .and_then(|s| {
                            s.lines()
                                .find(|l| l.starts_with("VmRSS:"))
                                .and_then(|l| l.split_whitespace().nth(1))
                                .and_then(|v| v.parse::<u64>().ok())
                                .map(|kb| kb as f64 * 1024.0 / total_mem as f64 * 100.0)
                        })
                        .unwrap_or(0.0)
                }
            };
            let (vsz, rss) = {
                #[cfg(windows)]
                {
                    let ws = process_working_set(p.pid).unwrap_or(0);
                    (ws as u64 / 1024, ws as u64 / 1024)
                }
                #[cfg(unix)]
                {
                    std::fs::read_to_string(format!("/proc/{}/status", p.pid))
                        .ok()
                        .and_then(|s| {
                            let mut vm_size = 0u64;
                            let mut vm_rss = 0u64;
                            for line in s.lines() {
                                if let Some(v) = line.strip_prefix("VmSize:") {
                                    vm_size = v.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
                                }
                                if let Some(v) = line.strip_prefix("VmRSS:") {
                                    vm_rss = v.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
                                }
                            }
                            if vm_size > 0 || vm_rss > 0 { Some((vm_size * 1024, vm_rss * 1024)) } else { None }
                        })
                        .unwrap_or((0, 0))
                }
            };
            let tty = "?";
            let stat = "S";
            let start = {
                #[cfg(windows)]
                {
                    process_creation_time(p.pid)
                        .map(fmt_start)
                        .unwrap_or_else(|| "?".into())
                }
                #[cfg(unix)]
                {
                    // Approximate: use /proc/<pid>/stat starttime + boot time
                    "?".to_string()
                }
            };
            let cpu_time = {
                #[cfg(windows)]
                { process_cpu_time(p.pid) }
                #[cfg(unix)]
                {
                    // Approximate: read utime+stime from /proc/<pid>/stat
                    std::fs::read_to_string(format!("/proc/{}/stat", p.pid))
                        .ok()
                        .and_then(|s| {
                            let close = s.rfind(')')?;
                            let rest = &s[close + 2..];
                            let fields: Vec<&str> = rest.split_whitespace().collect();
                            let utime: u64 = fields.get(11)?.parse().ok()?;
                            let stime: u64 = fields.get(12)?.parse().ok()?;
                            // Convert clock ticks to seconds (HZ=100 on Linux)
                            Some((utime + stime) / 100)
                        })
                        .unwrap_or(0)
                }
            };
            out.push_str(&format!(
                "{:<8}{:>6}{:>4.1}{:>4.1}{:>7}{:>7} {:<8}{:<4} {:<5} {:>8} {}\n",
                user, p.pid, cpu, mem, vsz / 1024, rss / 1024, tty, stat, start,
                fmt_short_time(cpu_time), p.cmd
            ));
        }
    } else {
        // Default format
        if !no_headers {
            out.push_str("    PID TTY          TIME CMD\n");
        }
        for p in &selected {
            let cpu_time = {
                #[cfg(windows)]
                { process_cpu_time(p.pid) }
                #[cfg(unix)]
                {
                    std::fs::read_to_string(format!("/proc/{}/stat", p.pid))
                        .ok()
                        .and_then(|s| {
                            let close = s.rfind(')')?;
                            let rest = &s[close + 2..];
                            let fields: Vec<&str> = rest.split_whitespace().collect();
                            let utime: u64 = fields.get(11)?.parse().ok()?;
                            let stime: u64 = fields.get(12)?.parse().ok()?;
                            Some((utime + stime) / 100)
                        })
                        .unwrap_or(0)
                }
            };
            out.push_str(&format!("{:>7} {:<9}{} {}\n", p.pid, "?", fmt_hms(cpu_time), p.name));
        }
    }

    if io.out(&out) { 0 } else { 141 }
}

// ------------------------------------------------------------------ pgrep / pkill

/// Shared argument parser for pgrep and pkill.
struct PgrepOpts {
    list: bool,       // -l: PID + name
    all_cmd: bool,    // -a: PID + full cmdline
    full: bool,       // -f: match against full cmdline
    count: bool,      // -c: only count
    delimiter: Option<String>, // -d STR
    newest: bool,     // -n
    oldest: bool,     // -o
    invert: bool,     // -v
    parent: Option<u32>, // -P PID
    terminal: bool,   // -t (accepted, no-op)
    session: bool,    // -s (accepted)
    list_signals: bool,
    signal: i32,      // for pkill
    test_only: bool,  // pkill -0
    pattern: Option<String>,
}

/// `--version` prints a version line and succeeds, like pgrep(1)/pkill(1).
fn pgrep_wants_version(args: &[String], io: &Io) -> bool {
    if args.iter().any(|a| a == "--version") {
        io.out("pgrep (flash-sh)\n");
        return true;
    }
    false
}

fn parse_pgrep_args(args: &[String], is_pkill: bool) -> Result<PgrepOpts, String> {
    let mut opts = PgrepOpts {
        list: false, all_cmd: false, full: false, count: false,
        delimiter: None, newest: false, oldest: false, invert: false,
        parent: None, terminal: false, session: false, list_signals: false,
        signal: 15, test_only: false, pattern: None,
    };
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "--list-signals" {
                opts.list_signals = true;
            } else if a == "--help" {
                return Err("help".into());
            } else if a.starts_with("--") {
                return Err(format!("{}: unrecognized option '{}'", if is_pkill { "pkill" } else { "pgrep" }, a));
            } else {
                for c in a[1..].chars() {
                    match c {
                        'l' => opts.list = true,
                        'a' => opts.all_cmd = true,
                        'f' => opts.full = true,
                        'c' => opts.count = true,
                        'n' => opts.newest = true,
                        'o' => opts.oldest = true,
                        'v' => opts.invert = true,
                        't' => opts.terminal = true,
                        's' => opts.session = true,
                        '0' if is_pkill => opts.test_only = true,
                        'd' => {
                            i += 1;
                            opts.delimiter = args.get(i).cloned();
                        }
                        'u' => {
                            // Accept but ignore on Windows (no uid concept)
                            i += 1;
                        }
                        'P' => {
                            i += 1;
                            match args.get(i).and_then(|v| v.parse::<u32>().ok()) {
                                Some(p) => opts.parent = Some(p),
                                None => return Err(format!("{}: -P requires a valid PID", if is_pkill { "pkill" } else { "pgrep" })),
                            }
                        }
                        c if is_pkill && c.is_ascii_digit() => {
                            // -9, -15, etc.
                            let num_str: String = a[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
                            match num_str.parse::<i32>() {
                                Ok(n) if (0..=64).contains(&n) => opts.signal = n,
                                _ => return Err("pkill: invalid signal number".into()),
                            }
                            break;
                        }
                        _ => return Err(format!("{}: unrecognized option -- '{}'", if is_pkill { "pkill" } else { "pgrep" }, c)),
                    }
                }
            }
        } else if !done {
            if opts.pattern.is_none() {
                opts.pattern = Some(a.to_string());
            }
        }
        i += 1;
    }
    // Handle -SIGNAL / -signal for pkill
    if is_pkill {
        for a in args {
            if a.starts_with('-') && !a.starts_with("--") && a.len() > 1 {
                let rest = &a[1..];
                if let Ok(n) = rest.parse::<i32>() {
                    if (0..=64).contains(&n) { opts.signal = n; }
                } else if let Some(n) = crate::jobs::sig_num(rest) {
                    opts.signal = n;
                }
            }
        }
    }
    Ok(opts)
}



/// Build a regex from a pattern, falling back to literal matching.
fn build_matcher(pattern: &str) -> Box<dyn Fn(&str) -> bool> {
    match regex::RegexBuilder::new(pattern).build() {
        Ok(re) => {
            Box::new(move |s: &str| re.is_match(s))
        }
        Err(_) => {
            let pat = pattern.to_string();
            Box::new(move |s: &str| s.contains(&pat))
        }
    }
}

/// `pgrep` — look for processes matching a pattern.
///
/// Exit code: 0 = found, 1 = not found, 2 = syntax error.
pub fn pgrep(args: &[String], io: &Io, cwd: &Path) -> i32 {
    if pgrep_wants_version(args, io) {
        return 0;
    }
    let _ = cwd;
    let opts = match parse_pgrep_args(args, false) {
        Ok(o) => o,
        Err(e) => {
            if e == "help" { return 0; }
            io.err(&format!("{}\n", e));
            return 2;
        }
    };

    if opts.list_signals {
        let names: Vec<&str> = crate::jobs::SIGNALS.iter().map(|(_, n)| *n).collect();
        io.out(&format!("{}\n", names.join(" ")));
        return 0;
    }

    let pattern = match &opts.pattern {
        Some(p) => p.clone(),
        None => {
            io.err("pgrep: missing pattern\n");
            return 2;
        }
    };

    let matcher = build_matcher(&pattern);
    let self_pid = std::process::id();
    let all = snapshot();

    // GNU pgrep matches the parent shell (verified in WSL: `pgrep -l sh` lists the calling
    // bash). It only excludes its own PID.
    let mut matched: Vec<&ProcInfo> = all.iter()
        .filter(|p| p.pid != self_pid)
        .filter(|p| {
            if let Some(parent) = opts.parent {
                if p.ppid != parent { return false; }
            }
            let target = if opts.full { &p.cmd } else { &p.name };
            matcher(target)
        })
        .collect();

    if opts.invert {
        let matched_pids: Vec<u32> = matched.iter().map(|p| p.pid).collect();
        matched = all.iter().filter(|p| p.pid != self_pid && !matched_pids.contains(&p.pid)).collect();
    }

    if opts.newest {
        matched.sort_by_key(|p| std::cmp::Reverse(p.pid));
        matched.truncate(1);
    } else if opts.oldest {
        matched.sort_by_key(|p| p.pid);
        matched.truncate(1);
    }

    if opts.count {
        io.out(&format!("{}\n", matched.len()));
        return if matched.is_empty() { 1 } else { 0 };
    }

    if matched.is_empty() {
        return 1;
    }

    let sep = opts.delimiter.as_deref().unwrap_or("\n");
    let mut out = String::new();
    for p in &matched {
        if opts.list {
            out.push_str(&format!("{} {}\n", p.pid, p.name));
        } else if opts.all_cmd {
            out.push_str(&format!("{} {}\n", p.pid, p.cmd));
        } else {
            out.push_str(&format!("{}\n", p.pid));
        }
    }
    // Replace last newline with delimiter if specified
    if opts.delimiter.is_some() {
        if out.ends_with('\n') {
            out.truncate(out.len() - 1);
        }
        out.push_str(sep);
    }
    if io.out(&out) { 0 } else { 141 }
}

/// `pkill` — send a signal to processes matching a pattern.
///
/// Exit code: 0 = at least one process signalled successfully, 1 = no match or all failed.
pub fn pkill(args: &[String], io: &Io, cwd: &Path) -> i32 {
    if pgrep_wants_version(args, io) {
        return 0;
    }
    let _ = cwd;
    let opts = match parse_pgrep_args(args, true) {
        Ok(o) => o,
        Err(e) => {
            if e == "help" { return 0; }
            io.err(&format!("{}\n", e));
            return 2;
        }
    };

    let pattern = match &opts.pattern {
        Some(p) => p.clone(),
        None => {
            io.err("pkill: missing pattern\n");
            return 2;
        }
    };

    let matcher = build_matcher(&pattern);
    let self_pid = std::process::id();
    let all = snapshot();

    let matched: Vec<&ProcInfo> = all.iter()
        .filter(|p| p.pid != self_pid)
        .filter(|p| {
            if let Some(parent) = opts.parent {
                if p.ppid != parent { return false; }
            }
            let target = if opts.full { &p.cmd } else { &p.name };
            matcher(target)
        })
        .collect();

    if opts.invert {
        let mut inverted: Vec<&ProcInfo> = Vec::new();
        for p in all.iter().filter(|p| p.pid != self_pid) {
            let target = if opts.full { &p.cmd } else { &p.name };
            if !matcher(target) {
                inverted.push(p);
            }
        }
        return pkill_send(matched.is_empty(), &inverted, opts.signal, opts.test_only, io);
    }

    pkill_send(matched.is_empty(), &matched, opts.signal, opts.test_only, io)
}

fn pkill_send(
    no_match: bool,
    procs: &[&ProcInfo],
    signal: i32,
    test_only: bool,
    _io: &Io,
) -> i32 {
    if no_match || procs.is_empty() {
        return 1;
    }
    let mut any_success = false;
    for p in procs {
        if test_only {
            // -0: just check if the process exists (signal_pid with sig=0)
            if crate::jobs::signal_pid(p.pid, 0) {
                any_success = true;
            }
        } else {
            if crate::jobs::signal_pid(p.pid, signal) {
                any_success = true;
            }
        }
    }
    if any_success { 0 } else { 1 }
}

// ------------------------------------------------------------------ lsof

/// Parsed `-i [4|6][tcp|udp][:port]` filter for `lsof -i`.
#[derive(Default)]
struct InetFilter {
    ipv4_only: bool,
    ipv6_only: bool,
    proto: Option<&'static str>, // "TCP" or "UDP"
    port: Option<u16>,
}

fn parse_inet_spec(spec: &str) -> InetFilter {
    let mut f = InetFilter::default();
    let mut rest = spec.trim();
    if let Some(r) = rest.strip_prefix('4') {
        f.ipv4_only = true;
        rest = r;
    } else if let Some(r) = rest.strip_prefix('6') {
        f.ipv6_only = true;
        rest = r;
    }
    let lower = rest.to_ascii_lowercase();
    let port_part = if let Some(r) = lower.strip_prefix("tcp") {
        f.proto = Some("TCP");
        r
    } else if let Some(r) = lower.strip_prefix("udp") {
        f.proto = Some("UDP");
        r
    } else {
        lower.as_str()
    };
    if let Some(p) = port_part.strip_prefix(':') {
        if let Ok(num) = p.parse::<u16>() {
            f.port = Some(num);
        }
    }
    f
}

/// `lsof` — list open files (and Internet sockets via `-i`).
pub fn lsof(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let _ = cwd;
    let mut filter_pid: Option<u32> = None;
    let mut filter_name: Option<String> = None;
    let mut pid_only = false;
    let mut show_internet = false;
    let mut inet_filter = InetFilter::default();
    let mut done = false;
    let mut i = 0;

    while i < args.len() {
        let a = args[i].as_str();
        if !done && a.starts_with('-') && a != "-" {
            if a == "--" {
                done = true;
            } else if a == "-h" || a == "--help" {
                io.out("Usage: lsof [options]\nList information about files and Internet sockets opened by processes.\n\n  -p PID            select by PID\n  -c NAME           select by command name (substring match)\n  -i [4|6][tcp|udp][:PORT]  list Internet connections (optionally filtered by proto/port)\n  -t                terse: PID only\n  -P, -n, -l        accepted (no-op)\n");
                return 0;
            } else if a == "-t" {
                pid_only = true;
            } else if a == "-i" {
                show_internet = true;
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') && (next.starts_with(':') || next.eq_ignore_ascii_case("tcp") || next.eq_ignore_ascii_case("udp") || next.to_ascii_lowercase().starts_with("tcp:") || next.to_ascii_lowercase().starts_with("udp:") || next.starts_with('4') || next.starts_with('6')) {
                        inet_filter = parse_inet_spec(next);
                        i += 1;
                    }
                }
            } else if let Some(spec) = a.strip_prefix("-i") {
                show_internet = true;
                inet_filter = parse_inet_spec(spec);
            } else if a == "-p" {
                i += 1;
                filter_pid = args.get(i).and_then(|v| v.parse().ok());
            } else if a.starts_with("-p") && a.len() > 2 {
                filter_pid = a[2..].parse().ok();
            } else if a == "-c" {
                i += 1;
                filter_name = args.get(i).cloned();
            } else if a.starts_with("-c") && a.len() > 2 {
                filter_name = Some(a[2..].to_string());
            } else if a.starts_with("--") {
                io.err(&format!("lsof: unrecognized option '{}'\n", a));
                return 1;
            } else {
                // Combined short flags such as -nP, -tP, -iP, etc.
                let chars: Vec<char> = a[1..].chars().collect();
                let mut ci = 0;
                while ci < chars.len() {
                    match chars[ci] {
                        't' => pid_only = true,
                        'i' => {
                            show_internet = true;
                            let rest: String = chars[ci + 1..].iter().collect();
                            if !rest.is_empty() {
                                inet_filter = parse_inet_spec(&rest);
                                break;
                            } else if let Some(next) = args.get(i + 1) {
                                if !next.starts_with('-') && (next.starts_with(':') || next.to_ascii_lowercase().starts_with("tcp") || next.to_ascii_lowercase().starts_with("udp") || next.starts_with('4') || next.starts_with('6')) {
                                    inet_filter = parse_inet_spec(next);
                                    i += 1;
                                }
                            }
                        }
                        'P' | 'n' | 'l' | 'b' | 'D' | 'F' | 'U' => {}
                        'h' => {
                            io.out("Usage: lsof [options]\n");
                            return 0;
                        }
                        _ => {
                            io.err(&format!("lsof: illegal option -- {}\n", chars[ci]));
                            return 1;
                        }
                    }
                    ci += 1;
                }
            }
        } else if !done {
            if let Ok(p) = a.parse::<u32>() {
                filter_pid = Some(p);
            } else {
                filter_name = Some(a.to_string());
            }
        }
        i += 1;
    }

    let all = snapshot();

    if show_internet {
        let proc_map: std::collections::HashMap<u32, &ProcInfo> =
            all.iter().map(|p| (p.pid, p)).collect();
        let sockets = super::net::list_inet_sockets();
        let user = current_user();
        let mut matched_pids: Vec<u32> = Vec::new();
        let mut rows = String::new();
        for s in sockets {
            if let Some(pid) = filter_pid {
                if s.pid != pid {
                    continue;
                }
            }
            if inet_filter.ipv4_only && s.ipv6 {
                continue;
            }
            if inet_filter.ipv6_only && !s.ipv6 {
                continue;
            }
            if let Some(proto) = inet_filter.proto {
                if s.proto != proto {
                    continue;
                }
            }
            if let Some(port) = inet_filter.port {
                if s.local_port != port && s.remote_port != port {
                    continue;
                }
            }
            let cmd = proc_map.get(&s.pid).map(|p| p.name.as_str()).unwrap_or("-");
            if let Some(ref name) = filter_name {
                if !cmd.to_lowercase().contains(&name.to_lowercase()) {
                    continue;
                }
            }
            if pid_only {
                if !matched_pids.contains(&s.pid) {
                    matched_pids.push(s.pid);
                }
                continue;
            }
            let ip_type = if s.ipv6 { "IPv6" } else { "IPv4" };
            let endpoint = match &s.remote_addr {
                Some(ra) => format!("{}:{}->{}:{}", s.local_addr, s.local_port, ra, s.remote_port),
                None => format!("{}:{}", s.local_addr, s.local_port),
            };
            let name_col = if s.state.is_empty() {
                endpoint
            } else {
                format!("{} ({})", endpoint, s.state)
            };
            rows.push_str(&format!(
                "{:<10}{:>6} {:<8}{:<5}{:<6}{:<8}{:<9}{:<5}{}\n",
                cmd, s.pid, user, "sock", ip_type, "-", "0t0", s.proto, name_col
            ));
        }
        if pid_only {
            let mut out = String::new();
            for pid in &matched_pids {
                out.push_str(&format!("{}\n", pid));
            }
            if matched_pids.is_empty() {
                return 1;
            }
            return if io.out(&out) { 0 } else { 141 };
        }
        if rows.is_empty() {
            return 1;
        }
        let mut out = String::from("COMMAND      PID USER    FD   TYPE  DEVICE  SIZE/OFF NODE NAME\n");
        out.push_str(&rows);
        return if io.out(&out) { 0 } else { 141 };
    }

    let mut selected: Vec<&ProcInfo> = all.iter().collect();

    if let Some(pid) = filter_pid {
        selected.retain(|p| p.pid == pid);
    }
    if let Some(ref name) = filter_name {
        selected.retain(|p| p.name.to_lowercase().contains(&name.to_lowercase()));
    }

    if pid_only {
        let mut out = String::new();
        for p in &selected {
            out.push_str(&format!("{}\n", p.pid));
        }
        return if io.out(&out) { 0 } else { 141 };
    }

    let mut out = String::new();
    out.push_str("COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n");
    let user = current_user();

    for p in &selected {
        #[cfg(windows)]
        {
            // txt: enumerate modules via Module32FirstW/NextW
            let modules = list_modules(p.pid);
            for m in &modules {
                out.push_str(&format!("{:<8}{:>5} {:<8}{:<4}{:<6}{:<8}{:<9}{:<7}{}\n",
                    p.name, p.pid, user, "txt", "REG", "nodata", "nodata", "nodata", m));
            }
            // cwd: executable's parent directory (approximation)
            if !p.cmd.is_empty() {
                let dir = Path::new(&p.cmd).parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".".into());
                out.push_str(&format!("{:<8}{:>5} {:<8}{:<4}{:<6}{:<8}{:<9}{:<7}{}\n",
                    p.name, p.pid, user, "cwd", "DIR", "nodata", "nodata", "nodata", dir));
            }
        }
        #[cfg(unix)]
        {
            // exe → txt
            let exe = std::fs::read_link(format!("/proc/{}/exe", p.pid))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| p.cmd.clone());
            out.push_str(&format!("{:<8}{:>5} {:<8}{:<4}{:<6}{:<8}{:<9}{:<7}{}\n",
                p.name, p.pid, user, "txt", "REG", "nodata", "nodata", "nodata", exe));
            // cwd
            let cwd_link = std::fs::read_link(format!("/proc/{}/cwd", p.pid))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into());
            out.push_str(&format!("{:<8}{:>5} {:<8}{:<4}{:<6}{:<8}{:<9}{:<7}{}\n",
                p.name, p.pid, user, "cwd", "DIR", "nodata", "nodata", "nodata", cwd_link));
            // fd entries
            if let Ok(entries) = std::fs::read_dir(format!("/proc/{}/fd", p.pid)) {
                for entry in entries.flatten() {
                    let fd_name = entry.file_name().to_string_lossy().into_owned();
                    let target = std::fs::read_link(entry.path())
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| "nodata".into());
                    let ftype = if target.starts_with('/') {
                        let meta = std::fs::symlink_metadata(&target);
                        match meta {
                            Ok(m) if m.is_dir() => "DIR",
                            Ok(m) if m.file_type().is_symlink() => "LNK",
                            Ok(_) => "REG",
                            Err(_) => "nodata",
                        }
                    } else {
                        "nodata"
                    };
                    out.push_str(&format!("{:<8}{:>5} {:<8}{:<4}{:<6}{:<8}{:<9}{:<7}{}\n",
                        p.name, p.pid, user, fd_name, ftype, "nodata", "nodata", "nodata", target));
                }
            }
        }
    }

    if io.out(&out) { 0 } else { 141 }
}

/// Enumerate loaded modules of a Windows process via Module32FirstW/NextW.
#[cfg(windows)]
fn list_modules(pid: u32) -> Vec<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
    };
    let mut result = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap.is_null() || snap == !0usize as *mut _ {
            return result;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let path = wide_to_string(&me.szExePath);
                if !path.is_empty() {
                    result.push(path);
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    result
}