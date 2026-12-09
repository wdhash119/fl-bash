//! System information applets: `hostname`, `uptime`, `free`, `df`.

use crate::shell::Io;
use std::path::Path;

// ---------------------------------------------------------------------------
// hostname
// ---------------------------------------------------------------------------

pub fn hostname(args: &[String], io: &Io, _cwd: &Path) -> i32 {
    let mut short = false;
    let mut fqdn = false;
    let mut domain = false;
    let mut ip = false;
    let mut all_ip = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-s" | "--short" => short = true,
            "-f" | "--fqdn" | "--long" => fqdn = true,
            "-d" | "--domain" | "--nis" | "--yp" => domain = true,
            "-i" | "--ip-address" => ip = true,
            "-I" | "--all-ip-addresses" => all_ip = true,
            "-V" | "--version" => {
                io.out("hostname (flash-sh)\n");
                return 0;
            }
            "-h" | "--help" => {
                io.out("Usage: hostname [-s] [-f] [-d] [-i] [-I]\n");
                return 0;
            }
            other => {
                io.err(&format!("hostname: unrecognized option '{}'\n", other));
                // hostname(1) returns 255 when it cannot do what was asked
                return 255;
            }
        }
        i += 1;
    }

    #[cfg(windows)]
    {
        let name = get_computer_name();
        if fqdn {
            io.out(&format!("{}\n", name));
        } else if domain {
            // Extract domain part from FQDN if available
            let dns_domain = get_dns_domain();
            io.out(&format!("{}\n", dns_domain));
        } else if short {
            let short_name = name.split('.').next().unwrap_or(&name);
            io.out(&format!("{}\n", short_name));
        } else if ip || all_ip {
            // Windows: no easy way to get IP addresses without more complex APIs
            io.out(&format!("{}\n", name));
        } else {
            io.out(&format!("{}\n", name));
        }
    }
    #[cfg(unix)]
    {
        let path = if domain {
            "/proc/sys/kernel/domainname"
        } else {
            "/proc/sys/kernel/hostname"
        };
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let s = s.trim();
                if fqdn {
                    io.out(&format!("{}\n", s));
                } else if short {
                    let short_name = s.split('.').next().unwrap_or(s);
                    io.out(&format!("{}\n", short_name));
                } else {
                    io.out(&format!("{}\n", s));
                }
            }
            Err(_) => {
                io.err("hostname: cannot read hostname\n");
            }
        }
    }
    0
}

#[cfg(windows)]
fn get_computer_name() -> String {
    // Try GetComputerNameExW first, fall back to COMPUTERNAME env var
    unsafe {
        let mut buf = [0u16; 256];
        let mut size = 256u32;
        // ComputerNamePhysicalDnsHostname = 0x0d (13)
        if GetComputerNameExW(13, buf.as_mut_ptr(), &mut size) != 0 {
            let s = String::from_utf16_lossy(&buf[..size as usize]);
            if !s.is_empty() {
                return s;
            }
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into())
}

#[cfg(windows)]
fn get_dns_domain() -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let mut size = 256u32;
        // ComputerNamePhysicalDnsDomain = 0x0f (15)
        if GetComputerNameExW(15, buf.as_mut_ptr(), &mut size) != 0 {
            let s = String::from_utf16_lossy(&buf[..size as usize]);
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

#[cfg(windows)]
unsafe extern "system" {
    fn GetComputerNameExW(name_type: u32, buffer: *mut u16, n_size: *mut u32) -> i32;
}

// ---------------------------------------------------------------------------
// uptime
// ---------------------------------------------------------------------------

pub fn uptime(args: &[String], io: &Io, _cwd: &Path) -> i32 {
    let mut pretty = false;
    let mut since = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" | "--pretty" => pretty = true,
            "-s" | "--since" => since = true,
            "--container" | "--boot" => { /* accepted but ignored */ }
            "-V" | "--version" => {
                io.out("uptime (flash-sh)\n");
                return 0;
            }
            "-h" | "--help" => {
                io.out("Usage: uptime [options]\n");
                return 0;
            }
            other => {
                io.err(&format!("uptime: unrecognized option '{}'\n", other));
                return 1;
            }
        }
        i += 1;
    }

    let (uptime_secs, load_avg) = get_uptime_and_load();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    if since {
        let boot_secs = now - uptime_secs as i64;
        let (offset, _, _) = super::sys_ops::resolve_tz_at(None, false, boot_secs);
        let local = boot_secs + offset;
        let days = local.div_euclid(86400);
        let rem = local.rem_euclid(86400);
        let (y, m, d) = super::sys_ops::civil_from_days(days);
        let h = rem / 3600;
        let min = (rem % 3600) / 60;
        let s = rem % 60;
        io.out(&format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}\n", y, m, d, h, min, s));
        return 0;
    }

    if pretty {
        io.out(&format!("up {}\n", pretty_duration(uptime_secs)));
        return 0;
    }

    // Default format: HH:MM:SS up ..., load average: a, b, c (in local time, matching uptime -s and ps)
    let (offset, _, _) = super::sys_ops::resolve_tz_at(None, false, now);
    let local_rem = (now + offset).rem_euclid(86400);
    let now_h = local_rem / 3600;
    let now_m = (local_rem % 3600) / 60;
    let now_s = local_rem % 60;

    let up_str = format_uptime(uptime_secs);
    io.out(&format!(
        " {:02}:{:02}:{:02} up {},  1 users,  load average: {:.2}, {:.2}, {:.2}\n",
        now_h, now_m, now_s, up_str, load_avg.0, load_avg.1, load_avg.2
    ));
    0
}

fn pretty_duration(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{} day{}", days, if days == 1 { "" } else { "s" }));
    }
    if hours > 0 {
        parts.push(format!("{} hour{}", hours, if hours == 1 { "" } else { "s" }));
    }
    if minutes > 0 {
        parts.push(format!("{} minute{}", minutes, if minutes == 1 { "" } else { "s" }));
    }
    if parts.is_empty() {
        parts.push("0 minutes".into());
    }
    parts.join(", ")
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;
    if days > 0 {
        format!("{} day{},  {:02}:{:02}", days, if days == 1 { "" } else { "s" }, hours, minutes)
    } else if hours > 0 {
        format!("{:02}:{:02}", hours, minutes)
    } else {
        format!("{} min", minutes)
    }
}

fn get_uptime_and_load() -> (u64, (f64, f64, f64)) {
    #[cfg(windows)]
    {
        let tick = unsafe { GetTickCount64() };
        (tick / 1000, (0.0, 0.0, 0.0))
        // Windows has no load average or login user concept; fixed at 0.00 and 1 user.
    }
    #[cfg(unix)]
    {
        let uptime_secs = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
            .map(|v| v as u64)
            .unwrap_or(0);
        let load = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| {
                let parts: Vec<&str> = s.split_whitespace().take(3).collect();
                if parts.len() == 3 {
                    Some((
                        parts[0].parse().ok()?,
                        parts[1].parse().ok()?,
                        parts[2].parse().ok()?,
                    ))
                } else {
                    None
                }
            })
            .unwrap_or((0.0, 0.0, 0.0));
        (uptime_secs, load)
    }
}

#[cfg(windows)]
unsafe extern "system" {
    fn GetTickCount64() -> u64;
}

// ---------------------------------------------------------------------------
// free
// ---------------------------------------------------------------------------

pub fn free(args: &[String], io: &Io, _cwd: &Path) -> i32 {
    let mut unit_kib = true; // default: KiB (1K blocks)
    let mut human = false;
    let mut total_row = false;
    let mut lohi = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-V" | "--version" => {
                io.out("free (flash-sh)\n");
                return 0;
            }
            "--help" => {
                io.out("Usage: free [-b|-k|-m|-g|-h] [-t] [-l] [-s N] [-c N]\n");
                return 0;
            }
            "-b" | "--bytes" => { unit_kib = false; }
            "-k" | "--kibi" => { unit_kib = true; }
            "-m" | "--mebi" => { unit_kib = false; }
            "-g" | "--gibi" => { unit_kib = false; }
            "-h" | "--human" => { human = true; }
            "-t" | "--total" => { total_row = true; }
            "-l" | "--lohi" => { lohi = true; }
            "-s" | "--seconds" | "-c" | "--count" | "-v" | "--committed" | "-w" | "--wide" => {
                // accepted but not fully implemented
            }
            other => {
                io.err(&format!("free: unrecognized option '{}'\n", other));
                return 1;
            }
        }
        i += 1;
    }

    let (mem_total, mem_free, mem_available, buffers, cached, swap_total, swap_free) = get_meminfo();

    // GNU free: used = total - free - buff/cache
    let buff_cache = buffers + cached;
    let used = mem_total.saturating_sub(mem_free).saturating_sub(buff_cache);
    let shared = 0u64; // Windows has no shared memory concept in /proc/meminfo

    if human {
        print_free_human(io, mem_total, used, mem_free, shared, buff_cache, mem_available, swap_total, swap_free, total_row, lohi);
    } else {
        let _divisor = if unit_kib { 1024 } else { 1 };
        // For -b: bytes; for -k: KiB; for -m: MiB; for -g: GiB
        // We only distinguish KiB vs bytes for simplicity; -m/-g would need different divisors
        let div = match args.iter().find(|a| a.as_str() == "-m" || a.as_str() == "--mebi") {
            Some(_) => 1024 * 1024,
            None => match args.iter().find(|a| a.as_str() == "-g" || a.as_str() == "--gibi") {
                Some(_) => 1024 * 1024 * 1024,
                None => if unit_kib { 1024 } else { 1 },
            },
        };
        print_free_normal(io, mem_total / div, used / div, mem_free / div, shared / div, buff_cache / div, mem_available / div, swap_total / div, swap_free / div, total_row, lohi);
    }
    0
}

fn print_free_normal(
    io: &Io,
    total: u64, used: u64, free_mem: u64, shared: u64, buff_cache: u64, available: u64,
    swap_total: u64, swap_free: u64, total_row: bool, lohi: bool,
) {
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n",
        "", "total", "used", "free", "shared", "buff/cache", "available"
    ));
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n",
        "Mem:", total, used, free_mem, shared, buff_cache, available
    ));
    if lohi {
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "Low:", total, used, free_mem
        ));
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "High:", 0u64, 0u64, 0u64
        ));
    }
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}\n",
        "Swap:", swap_total, swap_total.saturating_sub(swap_free), swap_free
    ));
    if total_row {
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "Total:", total + swap_total, used + swap_total.saturating_sub(swap_free), free_mem + swap_free
        ));
    }
}

fn print_free_human(
    io: &Io,
    total: u64, used: u64, free_mem: u64, shared: u64, buff_cache: u64, available: u64,
    swap_total: u64, swap_free: u64, total_row: bool, lohi: bool,
) {
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n",
        "", "total", "used", "free", "shared", "buff/cache", "available"
    ));
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n",
        "Mem:", human_size(total), human_size(used), human_size(free_mem),
        human_size(shared), human_size(buff_cache), human_size(available)
    ));
    if lohi {
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "Low:", human_size(total), human_size(used), human_size(free_mem)
        ));
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "High:", human_size(0), human_size(0), human_size(0)
        ));
    }
    io.out(&format!(
        "{:<8}{:>12}{:>12}{:>12}\n",
        "Swap:", human_size(swap_total), human_size(swap_total.saturating_sub(swap_free)), human_size(swap_free)
    ));
    if total_row {
        io.out(&format!(
            "{:<8}{:>12}{:>12}{:>12}\n",
            "Total:", human_size(total + swap_total),
            human_size(used + swap_total.saturating_sub(swap_free)),
            human_size(free_mem + swap_free)
        ));
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "Ki", "Mi", "Gi", "Ti"];
    if bytes == 0 {
        return "0B".into();
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 10.0 {
        format!("{:.0}{}", val, UNITS[idx])
    } else {
        format!("{:.1}{}", val, UNITS[idx])
    }
}

fn get_meminfo() -> (u64, u64, u64, u64, u64, u64, u64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        unsafe {
            let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
            ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut ms) != 0 {
                let total = ms.ullTotalPhys;
                let free_phys = ms.ullAvailPhys;
                // Windows semantics approximation:
                // - No page cache: buff/cache = 0, shared = 0
                // - available = free physical memory
                // - swap_total = ullTotalPageFile - ullTotalPhys (pagefile minus physical RAM)
                // - swap_free = ullAvailPageFile
                let swap_total = ms.ullTotalPageFile.saturating_sub(total);
                let swap_free = ms.ullAvailPageFile;
                (total, free_phys, free_phys, 0, 0, swap_total, swap_free)
            } else {
                (0, 0, 0, 0, 0, 0, 0)
            }
        }
    }
    #[cfg(unix)]
    {
        let content = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let mut mem_total = 0u64;
        let mut mem_free = 0u64;
        let mut mem_available = 0u64;
        let mut buffers = 0u64;
        let mut cached = 0u64;
        let mut swap_total = 0u64;
        let mut swap_free = 0u64;
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 { continue; }
            let val: u64 = parts[1].parse().unwrap_or(0);
            match parts[0] {
                "MemTotal:" => mem_total = val,
                "MemFree:" => mem_free = val,
                "MemAvailable:" => mem_available = val,
                "Buffers:" => buffers = val,
                "Cached:" => cached = val,
                "SReclaimable:" => cached += val,
                "SwapTotal:" => swap_total = val,
                "SwapFree:" => swap_free = val,
                _ => {}
            }
        }
        (mem_total, mem_free, mem_available, buffers, cached, swap_total, swap_free)
    }
}

// ---------------------------------------------------------------------------
// df
// ---------------------------------------------------------------------------

pub fn df(args: &[String], io: &Io, _cwd: &Path) -> i32 {
    let mut human = false;
    let mut inode = false;
    let mut posix = false;
    let mut show_type = false;
    let mut all = false;
    let mut _total_row = false;
    let mut _no_total = false;
    let mut unit_mib = false;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                io.out("df (flash-sh)\n");
                return 0;
            }
            "--help" => {
                io.out("Usage: df [-h|--human-readable] [-T] [-P] [-i] [-a] [-x TYPE] [-t TYPE]\n");
                return 0;
            }
            "-h" | "--human-readable" => human = true,
            "-H" => human = true, // --si not fully distinguished
            "-i" | "--inode" => inode = true,
            "-P" | "--posix" => posix = true,
            "-T" | "--type" => show_type = true,
            "-a" | "--all" => all = true,
            "-k" | "--kilobytes" => {}
            "-m" | "--megabytes" => unit_mib = true,
            "--total" => { _total_row = true; }
            "--no-total" => { _no_total = true; }
            "-x" | "--exclude" | "-t" | "--fstype" => { i += 1; /* skip arg */ }
            other => {
                if other.starts_with('-') {
                    io.err(&format!("df: unrecognized option '{}'\n", other));
                    return 1;
                }
                paths.push(other.to_string());
            }
        }
        i += 1;
    }

    let entries = get_mounts(&paths, all);
    if entries.is_empty() {
        // Still print header
        print_df_header(io, human, inode, posix, show_type, unit_mib);
        return 0;
    }

    print_df_header(io, human, inode, posix, show_type, unit_mib);
    for entry in &entries {
        print_df_entry(io, entry, human, inode, posix, show_type, unit_mib);
    }
    0
}

struct DfEntry {
    device: String,
    fstype: String,
    total: u64,   // in 1K blocks (or bytes for -b, but we always use 1K internally)
    used: u64,
    avail: u64,
    inodes_total: u64,
    inodes_used: u64,
    inodes_free: u64,
    mount_point: String,
}

fn print_df_header(io: &Io, human: bool, inode: bool, posix: bool, show_type: bool, unit_mib: bool) {
    if inode {
        io.out(&format!(
            "{:<15}{:>8}{:>7}{:>9}{:>6} {}\n",
            "Filesystem", "Inodes", "IUsed", "IFree", "IUse%", "Mounted on"
        ));
    } else if posix {
        io.out(&format!(
            "{:<15}{:>11}{:>9}{:>10}{:>9} {}\n",
            "Filesystem", "1024-blocks", "Used", "Available", "Capacity", "Mounted on"
        ));
    } else if show_type {
        io.out(&format!(
            "{:<15}{:>4}{:>11}{:>9}{:>10}{:>5} {}\n",
            "Filesystem", "Type", "1K-blocks", "Used", "Available", "Use%", "Mounted on"
        ));
    } else if human {
        io.out(&format!(
            "{:<15}{:>5}{:>6}{:>6}{:>5} {}\n",
            "Filesystem", "Size", "Used", "Avail", "Use%", "Mounted on"
        ));
    } else if unit_mib {
        io.out(&format!(
            "{:<15}{:>9}{:>6}{:>10}{:>5} {}\n",
            "Filesystem", "1M-blocks", "Used", "Available", "Use%", "Mounted on"
        ));
    } else {
        io.out(&format!(
            "{:<15}{:>10}{:>11}{:>10}{:>5} {}\n",
            "Filesystem", "1K-blocks", "Used", "Available", "Use%", "Mounted on"
        ));
    }
}

fn print_df_entry(io: &Io, e: &DfEntry, human: bool, inode: bool, posix: bool, show_type: bool, unit_mib: bool) {
    // GNU rounds up: ceil(used / (used + avail) * 100)
    let used_pct = if e.used + e.avail > 0 {
        let num = e.used * 100;
        let den = e.used + e.avail;
        (num + den - 1) / den
    } else {
        0
    };

    if inode {
        let iused = e.inodes_used;
        let ifree = e.inodes_free;
        let iuse_pct = if e.inodes_total > 0 {
            let num = iused * 100;
            let den = e.inodes_total;
            (num + den - 1) / den
        } else {
            0
        };
        io.out(&format!(
            "{:<15}{:>8}{:>7}{:>9}{:>6} {}\n",
            e.device, e.inodes_total, iused, ifree, format!("{}%", iuse_pct), e.mount_point
        ));
        return;
    }

    let (total_s, used_s, avail_s) = if human {
        (human_size(e.total * 1024), human_size(e.used * 1024), human_size(e.avail * 1024))
    } else if unit_mib {
        (format!("{}", e.total / 1024), format!("{}", e.used / 1024), format!("{}", e.avail / 1024))
    } else {
        (format!("{}", e.total), format!("{}", e.used), format!("{}", e.avail))
    };

    let pct_str = format!("{}%", used_pct);

    if posix {
        io.out(&format!(
            "{:<15}{:>11}{:>9}{:>10}{:>9} {}\n",
            e.device, total_s, used_s, avail_s, pct_str, e.mount_point
        ));
    } else if show_type {
        io.out(&format!(
            "{:<15}{:>4}{:>11}{:>9}{:>10}{:>5} {}\n",
            e.device, e.fstype, total_s, used_s, avail_s, pct_str, e.mount_point
        ));
    } else if human {
        io.out(&format!(
            "{:<15}{:>5}{:>6}{:>6}{:>5} {}\n",
            e.device, total_s, used_s, avail_s, pct_str, e.mount_point
        ));
    } else {
        io.out(&format!(
            "{:<15}{:>10}{:>11}{:>10}{:>5} {}\n",
            e.device, total_s, used_s, avail_s, pct_str, e.mount_point
        ));
    }
}

#[allow(unused_variables)]
fn get_mounts(paths: &[String], all: bool) -> Vec<DfEntry> {
    #[cfg(windows)]
    {
        get_windows_mounts(paths)
    }
    #[cfg(unix)]
    {
        get_unix_mounts(paths, all)
    }
}

#[cfg(windows)]
fn get_windows_mounts(paths: &[String]) -> Vec<DfEntry> {
    use windows_sys::Win32::Storage::FileSystem::{GetLogicalDrives, GetDiskFreeSpaceExW, GetVolumeInformationW};
    unsafe {
        let mask = GetLogicalDrives();
        let mut entries = Vec::new();
        for i in 0..26 {
            if mask & (1 << i) == 0 { continue; }
            let drive = (b'A' + i as u8) as char;
            let root = format!("{}:\\", drive);
            let mut free_bytes_available: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut total_free_bytes: u64 = 0;
            let root_w: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
            if GetDiskFreeSpaceExW(
                root_w.as_ptr(),
                &mut free_bytes_available,
                &mut total_bytes,
                &mut total_free_bytes,
            ) == 0 { continue; }

            let mut fs_name = [0u16; 256];
            GetVolumeInformationW(
                root_w.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_name.as_mut_ptr(),
                256,
            );
            let fs_len = fs_name.iter().position(|&c| c == 0).unwrap_or(256);
            let fstype = String::from_utf16_lossy(&fs_name[..fs_len]);

            let total_1k = total_bytes / 1024;
            let free_1k = free_bytes_available / 1024;
            let used_1k = total_1k.saturating_sub(free_1k);

            let mount_point = format!("/{}", drive.to_lowercase());

            // Filter by paths if specified
            if !paths.is_empty() {
                if !paths.iter().any(|p| {
                    let rp = crate::path::to_native(p);
                    rp.to_lowercase() == root.to_lowercase()
                }) { continue; }
            }

            entries.push(DfEntry {
                device: format!("{}:", drive),
                fstype,
                total: total_1k,
                used: used_1k,
                avail: free_1k,
                inodes_total: 0,
                inodes_used: 0,
                inodes_free: 0,
                mount_point,
            });
        }
        entries
    }
}

#[cfg(unix)]
fn get_unix_mounts(paths: &[String], all: bool) -> Vec<DfEntry> {
    use std::os::unix::ffi::OsStrExt;
    let content = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let mut entries = Vec::new();
    // Pseudo filesystems to skip unless -a
    const SKIP: &[&str] = &[
        "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "cgroup", "cgroup2",
        "pstore", "bpf", "tracefs", "debugfs", "securityfs", "mqueue",
        "hugetlbfs", "fusectl", "configfs", "ramfs", "autofs", "binfmt_misc",
        "none",
    ];

    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 { continue; }
        let device = parts[0];
        let mount_point = parts[1];
        let fstype = parts[2];

        if !all && SKIP.contains(&fstype) { continue; }
        if !all && SKIP.contains(&device) { continue; }

        // Filter by requested paths
        if !paths.is_empty() {
            let mp_posix = mount_point;
            if !paths.iter().any(|p| {
                let resolved = crate::path::resolve(Path::new("/"), p);
                resolved.to_string_lossy() == mp_posix
            }) { continue; }
        }

        let stat = unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(mount_point.as_ptr() as *const i8, &mut st) != 0 { continue; }
            st
        };

        let block_size = stat.f_frsize as u64;
        let total_1k = (stat.f_blocks as u64 * block_size) / 1024;
        let free_1k = (stat.f_bfree as u64 * block_size) / 1024;
        let avail_1k = (stat.f_bavail as u64 * block_size) / 1024;
        let used_1k = total_1k.saturating_sub(free_1k);

        entries.push(DfEntry {
            device: device.to_string(),
            fstype: fstype.to_string(),
            total: total_1k,
            used: used_1k,
            avail: avail_1k,
            inodes_total: stat.f_files as u64,
            inodes_used: (stat.f_files as u64).saturating_sub(stat.f_ffree as u64),
            inodes_free: stat.f_ffree as u64,
            mount_point: mount_point.to_string(),
        });
    }
    entries
}