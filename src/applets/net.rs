//! Network reporting and a netcat: `netstat`, `nc`.
//!
//! `netstat` reproduces the GNU net-tools column layout
//! (`Proto Recv-Q Send-Q Local Address Foreign Address State [PID/Program name]`).
//! Windows data comes from `GetExtendedTcpTable`/`GetExtendedUdpTable` (iphlpapi);
//! Unix data from `/proc/net/tcp{,6}` and `/proc/net/udp{,6}`.
//!
//! `nc` is a minimal OpenBSD-netcat subset built on `std::net`: TCP/UDP client and
//! listener, `-l -u -z -v -w -p -s -4 -6 -n -h -k -e -q -i`.

use crate::shell::Io;
use std::io::{Read, Write};
use std::path::Path;

// ------------------------------------------------------------------ address formatting

/// Format a u32 holding an IPv4 address as stored by both the Windows IP Helper API
/// (dwLocalAddr/dwRemoteAddr are DWORDs whose low-to-high bytes are the network-order
/// octets on a little-endian host) and the Linux /proc/net/tcp hex fields (same encoding).
fn fmt_ipv4(addr: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        addr & 0xFF,
        (addr >> 8) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 24) & 0xFF
    )
}

/// Compress an IPv6 address (16 network-order bytes) into GNU netstat's `::` notation.
/// Finds the longest run of all-zero 16-bit groups (length >= 2) and replaces it with `::`.
/// Only one run is compressed, matching RFC 5952 and GNU behaviour.
fn fmt_ipv6(bytes: &[u8; 16]) -> String {
    let groups: Vec<u16> = bytes
        .chunks(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    // Find the longest run of all-zero groups (must be >= 2 to be worth compressing).
    let mut best = (usize::MAX, 0usize); // (start, length)
    let mut cur = (usize::MAX, 0usize);
    for (i, &g) in groups.iter().enumerate() {
        if g == 0 {
            if cur.0 == usize::MAX {
                cur = (i, 1);
            } else {
                cur.1 += 1;
            }
            if cur.1 > best.1 {
                best = cur;
            }
        } else {
            cur = (usize::MAX, 0);
        }
    }
    if best.1 < 2 {
        best = (usize::MAX, 0);
    }
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < 8 {
        if best.1 > 0 && i == best.0 {
            parts.push(String::new());
            i += best.1;
            continue;
        }
        parts.push(format!("{:x}", groups[i]));
        i += 1;
    }
    // Join: an empty part becomes the "::" separator.
    let mut result = String::new();
    let mut first = true;
    for p in &parts {
        if p.is_empty() {
            if first {
                result.push_str("::");
                first = false;
            }
            // Consecutive empty parts don't add extra colons.
        } else {
            if !first {
                result.push(':');
            }
            result.push_str(p);
            first = false;
        }
    }
    if result.is_empty() {
        result = "::".to_string();
    }
    result
}

/// Map a Windows MIB_TCP_STATE value to the GNU netstat state string.
#[cfg(windows)]
fn tcp_state_name(state: u32) -> &'static str {
    match state {
        2 => "LISTEN",
        3 => "SYN_SENT",
        4 => "SYN_RECV",
        5 => "ESTABLISHED",
        6 => "FIN_WAIT1",
        7 => "FIN_WAIT2",
        8 => "CLOSE_WAIT",
        9 => "CLOSING",
        10 => "LAST_ACK",
        11 => "TIME_WAIT",
        // 12 = DELETE_TCB: not shown by GNU netstat; map to a placeholder.
        _ => "CLOSED",
    }
}

/// Map a Linux /proc/net/tcp state hex value to the GNU netstat state string.
#[cfg(unix)]
fn proc_state_name(state: u8) -> &'static str {
    match state {
        0x01 => "ESTABLISHED",
        0x02 => "SYN_SENT",
        0x03 => "SYN_RECV",
        0x04 => "FIN_WAIT1",
        0x05 => "FIN_WAIT2",
        0x06 => "TIME_WAIT",
        0x07 => "CLOSE",
        0x08 => "CLOSE_WAIT",
        0x09 => "LAST_ACK",
        0x0A => "LISTEN",
        0x0B => "CLOSING",
        _ => "UNKNOWN",
    }
}

// ------------------------------------------------------------------ netstat argument parsing

struct Flags {
    tcp: bool,
    udp: bool,
    raw: bool,
    listening: bool,
    all: bool,
    numeric: bool,
    programs: bool,
    extended: bool,
    interfaces: bool,
    routes: bool,
    stats: bool,
    timers: bool,
    unix_sockets: bool,
}

impl Flags {
    fn new() -> Self {
        Self {
            tcp: false,
            udp: false,
            raw: false,
            listening: false,
            all: false,
            numeric: false,
            programs: false,
            extended: false,
            interfaces: false,
            routes: false,
            stats: false,
            timers: false,
            unix_sockets: false,
        }
    }
}

/// Parse netstat arguments. Returns `Err(())` on unknown options or --help/--version.
fn parse_netstat_args(args: &[String], io: &Io) -> Result<Flags, i32> {
    let mut f = Flags::new();
    for a in args {
        if a.starts_with("--") {
            match a.as_str() {
                "--tcp" => f.tcp = true,
                "--udp" => f.udp = true,
                "--raw" => f.raw = true,
                "--listening" => f.listening = true,
                "--all" => f.all = true,
                "--numeric" => f.numeric = true,
                "--programs" => f.programs = true,
                "--extend" => f.extended = true,
                "--interfaces" => f.interfaces = true,
                "--routes" => f.routes = true,
                "--statistics" => f.stats = true,
                "--timers" => f.timers = true,
                "--unix" => f.unix_sockets = true,
                "--help" => {
                    io.out("Usage: netstat [-tunlpaeirsxo] [-w] [-x]\n");
                    return Err(0);
                }
                "--version" => {
                    io.out("netstat (flash-sh)\n");
                    return Err(0);
                }
                // net-tools reports a bad option with exit status 3
                _ => return Err(3),
            }
        } else if a.starts_with('-') && a.len() > 1 {
            // Combined short options like -tln, -an, etc.
            for c in a[1..].chars() {
                match c {
                    't' => f.tcp = true,
                    'u' => f.udp = true,
                    'w' => f.raw = true,
                    'l' => f.listening = true,
                    'a' => f.all = true,
                    'n' => f.numeric = true,
                    'p' => f.programs = true,
                    'e' => f.extended = true,
                    'i' | 'I' => f.interfaces = true,
                    'r' => f.routes = true,
                    's' => f.stats = true,
                    'o' => f.timers = true,
                    'x' => f.unix_sockets = true,
                    _ => return Err(3),
                }
            }
        } else {
            return Err(3);
        }
    }
    Ok(f)
}

// ------------------------------------------------------------------ netstat output formatting

/// The header line for the connection table, matching GNU net-tools exactly.
fn conn_header(f: &Flags) -> String {
    let suffix = if f.listening && !f.all {
        "(only servers)"
    } else if f.all {
        "(servers and established)"
    } else {
        "(w/o servers)"
    };
    let mut s = format!("Active Internet connections {}\n", suffix);
    s += "Proto Recv-Q Send-Q Local Address           Foreign Address         State";
    if f.programs {
        s += "       PID/Program name    ";
    } else {
        s += "      ";
    }
    s += "\n";
    s
}

/// Format one connection row. `state` is empty for UDP.
fn conn_row(
    proto: &str,
    local: &str,
    foreign: &str,
    state: &str,
    pid_prog: Option<&str>,
) -> String {
    // GNU net-tools format: %-5s %6s %6s %-23s %-23s %-11s [%s]
    // Recv-Q and Send-Q are right-aligned (they are numbers); Windows cannot obtain them
    // from GetExtendedTcpTable, so they are always 0 (documented Windows difference).
    let mut s = format!(
        "{:<5} {:>6} {:>6} {:<23} {:<23} {:<11}",
        proto, 0, 0, local, foreign, state
    );
    if let Some(pp) = pid_prog {
        s += &format!(" {:<20}", pp);
    }
    s += "\n";
    s
}

// ------------------------------------------------------------------ Windows data source

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;

    /// Build a PID -> process-name map via a ToolHelp32 snapshot.
    /// Returns an empty map if the snapshot fails (e.g. insufficient permissions).
    pub fn process_names() -> HashMap<u32, String> {
        let mut map = HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return map;
            }
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let len = pe
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(260);
                    let name = String::from_utf16_lossy(&pe.szExeFile[..len]);
                    map.insert(pe.th32ProcessID, name);
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        map
    }

    /// Fetch the IPv4 TCP table. Returns Vec of (state, local_addr, local_port, remote_addr, remote_port, pid).
    pub fn tcp_table_v4(listening: bool, all: bool) -> Vec<(u32, u32, u16, u32, u16, u32)> {
        let class = if listening {
            TCP_TABLE_OWNER_PID_LISTENER
        } else if all {
            TCP_TABLE_OWNER_PID_ALL
        } else {
            TCP_TABLE_OWNER_PID_CONNECTIONS
        };
        let mut size: u32 = 0;
        unsafe {
            GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET as u32, class, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetExtendedTcpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET as u32, class, 0)
        };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| {
                (
                    r.dwState,
                    r.dwLocalAddr,
                    u16::from_be(r.dwLocalPort as u16),
                    r.dwRemoteAddr,
                    u16::from_be(r.dwRemotePort as u16),
                    r.dwOwningPid,
                )
            })
            .collect()
    }

    /// Fetch the IPv6 TCP table.
    pub fn tcp_table_v6(
        listening: bool,
        all: bool,
    ) -> Vec<([u8; 16], u16, [u8; 16], u16, u32, u32)> {
        let class = if listening {
            TCP_TABLE_OWNER_PID_LISTENER
        } else if all {
            TCP_TABLE_OWNER_PID_ALL
        } else {
            TCP_TABLE_OWNER_PID_CONNECTIONS
        };
        let mut size: u32 = 0;
        unsafe {
            GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6 as u32, class, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetExtendedTcpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET6 as u32, class, 0)
        };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| {
                (
                    r.ucLocalAddr,
                    u16::from_be(r.dwLocalPort as u16),
                    r.ucRemoteAddr,
                    u16::from_be(r.dwRemotePort as u16),
                    r.dwState,
                    r.dwOwningPid,
                )
            })
            .collect()
    }

    /// Fetch the IPv4 UDP table.
    pub fn udp_table_v4() -> Vec<(u32, u16, u32)> {
        let mut size: u32 = 0;
        unsafe {
            GetExtendedUdpTable(std::ptr::null_mut(), &mut size, 0, AF_INET as u32, UDP_TABLE_OWNER_PID, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetExtendedUdpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET as u32, UDP_TABLE_OWNER_PID, 0)
        };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_UDPTABLE_OWNER_PID) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| (r.dwLocalAddr, u16::from_be(r.dwLocalPort as u16), r.dwOwningPid))
            .collect()
    }

    /// Fetch the IPv6 UDP table.
    /// MIB_UDP6ROW_OWNER_PID is gated behind the Win32_NetworkManagement_Ndis feature in
    /// windows-sys 0.61, which is not in our allowed feature set. The layout is a plain C
    /// struct with a known, stable ABI, so we define a local mirror rather than adding a
    /// dependency or skipping IPv6 UDP entirely.
    #[repr(C)]
    #[allow(non_snake_case)]
    struct Udp6RowLocal {
        ucLocalAddr: [u8; 16],
        dwLocalScopeId: u32,
        dwLocalPort: u32,
        dwOwningPid: u32,
    }
    #[repr(C)]
    #[allow(non_snake_case)]
    struct Udp6TableLocal {
        dwNumEntries: u32,
        table: [Udp6RowLocal; 1],
    }

    pub fn udp_table_v6() -> Vec<([u8; 16], u16, u32)> {
        let mut size: u32 = 0;
        unsafe {
            GetExtendedUdpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6 as u32, UDP_TABLE_OWNER_PID, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetExtendedUdpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET6 as u32, UDP_TABLE_OWNER_PID, 0)
        };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const Udp6TableLocal) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| (r.ucLocalAddr, u16::from_be(r.dwLocalPort as u16), r.dwOwningPid))
            .collect()
    }

    /// Interface table via GetIfTable.
    pub fn if_table() -> Vec<(String, u32, u32, u32, u32, u32, u32, u32)> {
        let mut size: u32 = 0;
        unsafe {
            GetIfTable(std::ptr::null_mut(), &mut size, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe { GetIfTable(buf.as_mut_ptr() as *mut _, &mut size, 0) };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_IFTABLE) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| {
                let len = r.wszName.iter().position(|&c| c == 0).unwrap_or(256);
                let name = String::from_utf16_lossy(&r.wszName[..len]);
                (
                    name,
                    r.dwMtu,
                    r.dwInUcastPkts,
                    r.dwInErrors,
                    r.dwInDiscards,
                    r.dwOutUcastPkts,
                    r.dwOutErrors,
                    r.dwOutDiscards,
                )
            })
            .collect()
    }

    /// Routing table via GetIpForwardTable. Returns Vec of (dest, mask, next_hop, if_index).
    pub fn route_table() -> Vec<(u32, u32, u32, u32)> {
        let mut size: u32 = 0;
        unsafe {
            GetIpForwardTable(std::ptr::null_mut(), &mut size, 0);
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe { GetIpForwardTable(buf.as_mut_ptr() as *mut _, &mut size, 0) };
        if ret != 0 {
            return Vec::new();
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_IPFORWARDTABLE) };
        let n = table.dwNumEntries as usize;
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), n) };
        rows.iter()
            .map(|r| (r.dwForwardDest, r.dwForwardMask, r.dwForwardNextHop, r.dwForwardIfIndex))
            .collect()
    }

    /// TCP statistics via GetTcpStatistics.
    pub fn tcp_stats() -> Option<(u32, u32, u32, u32, u32, u32, u32, u32, u32, u32)> {
        let mut stats: MIB_TCPSTATS_LH = unsafe { std::mem::zeroed() };
        let ret = unsafe { GetTcpStatistics(&mut stats) };
        if ret != 0 {
            return None;
        }
        Some((
            stats.dwActiveOpens,
            stats.dwPassiveOpens,
            stats.dwAttemptFails,
            stats.dwEstabResets,
            stats.dwCurrEstab,
            stats.dwInSegs,
            stats.dwOutSegs,
            stats.dwRetransSegs,
            stats.dwInErrs,
            stats.dwOutRsts,
        ))
    }

    /// UDP statistics via GetUdpStatistics.
    pub fn udp_stats() -> Option<(u32, u32, u32, u32)> {
        let mut stats: MIB_UDPSTATS = unsafe { std::mem::zeroed() };
        let ret = unsafe { GetUdpStatistics(&mut stats) };
        if ret != 0 {
            return None;
        }
        Some((stats.dwInDatagrams, stats.dwNoPorts, stats.dwInErrors, stats.dwOutDatagrams))
    }

    /// ICMP statistics via GetIcmpStatistics.
    pub fn icmp_stats() -> Option<(u32, u32)> {
        let mut stats: MIB_ICMP = unsafe { std::mem::zeroed() };
        let ret = unsafe { GetIcmpStatistics(&mut stats) };
        if ret != 0 {
            return None;
        }
        Some((stats.stats.icmpInStats.dwMsgs, stats.stats.icmpOutStats.dwMsgs))
    }
}

// ------------------------------------------------------------------ Unix data source

#[cfg(unix)]
mod unix_net {
    use std::fs;

    /// Parse one line of /proc/net/tcp{,6} or /proc/net/udp{,6}.
    fn parse_proc_line(line: &str) -> Option<(String, String, String, String, u8)> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            return None;
        }
        let local = parts[1];
        let remote = parts[2];
        let state = u8::from_str_radix(parts[3], 16).ok()?;
        let (la, lp) = local.split_once(':')?;
        let (ra, rp) = remote.split_once(':')?;
        Some((la.to_string(), lp.to_string(), ra.to_string(), rp.to_string(), state))
    }

    /// Read /proc/net/tcp or /proc/net/tcp6 and return rows.
    pub fn read_tcp(v6: bool) -> Vec<(String, u16, String, u16, u8)> {
        let path = if v6 { "/proc/net/tcp6" } else { "/proc/net/tcp" };
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut rows = Vec::new();
        for line in content.lines().skip(1) {
            if let Some((la, lp, ra, rp, st)) = parse_proc_line(line) {
                let port = u16::from_str_radix(&lp, 16).unwrap_or(0);
                let rport = u16::from_str_radix(&rp, 16).unwrap_or(0);
                rows.push((la, port, ra, rport, st));
            }
        }
        rows
    }

    /// Read /proc/net/udp or /proc/net/udp6 and return rows.
    pub fn read_udp(v6: bool) -> Vec<(String, u16)> {
        let path = if v6 { "/proc/net/udp6" } else { "/proc/net/udp" };
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut rows = Vec::new();
        for line in content.lines().skip(1) {
            if let Some((la, lp, _, _, _)) = parse_proc_line(line) {
                let port = u16::from_str_radix(&lp, 16).unwrap_or(0);
                rows.push((la, port));
            }
        }
        rows
    }

    /// Format a /proc/net/tcp IPv4 hex address (8 hex chars, little-endian u32).
    pub fn fmt_proc_ipv4(hex: &str) -> String {
        let val = u32::from_str_radix(hex, 16).unwrap_or(0);
        fmt_ipv4(val)
    }

    /// Format a /proc/net/tcp6 hex address (32 hex chars, 16 bytes network order).
    pub fn fmt_proc_ipv6(hex: &str) -> String {
        use super::fmt_ipv6;
        let mut bytes = [0u8; 16];
        for i in 0..16 {
            bytes[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
        }
        fmt_ipv6(&bytes)
    }
}

// ------------------------------------------------------------------ netstat

pub fn netstat(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let _ = cwd;
    let f = match parse_netstat_args(args, io) {
        Ok(f) => f,
        Err(rc) => {
            if rc != 0 {
                io.err("Usage: netstat [-tunlpaeirsxo] [-w] [-x]\n");
            }
            return rc;
        }
    };

    // -i: interface table
    if f.interfaces {
        return netstat_interfaces(io);
    }
    // -r: routing table
    if f.routes {
        return netstat_routes(io);
    }
    // -s: statistics
    if f.stats {
        return netstat_stats(io);
    }
    // -x: unix sockets (not supported on Windows; empty table on both)
    if f.unix_sockets && !f.tcp && !f.udp && !f.all && !f.listening {
        io.out("Active UNIX domain sockets\n");
        io.out("Proto RefCnt Flags       Type       State         I-Node   Path\n");
        return 0;
    }

    // Connection table
    let show_tcp = f.tcp || (!f.udp && !f.raw);
    let show_udp = f.udp || (!f.tcp && !f.raw);

    io.out(&conn_header(&f));

    if show_tcp {
        print_tcp_table(io, &f);
    }
    if show_udp {
        print_udp_table(io, &f);
    }

    0
}

#[cfg(windows)]
fn print_tcp_table(io: &Io, f: &Flags) {
    let listening = f.listening;
    let all = f.all;
    let procs = if f.programs { win::process_names() } else { Default::default() };

    // IPv4
    let rows = win::tcp_table_v4(listening, all);
    for (state, la, lp, ra, rp, pid) in &rows {
        let local = format!("{}:{}", fmt_ipv4(*la), lp);
        let remote = if *rp == 0 && *ra == 0 {
            "0.0.0.0:*".to_string()
        } else {
            format!("{}:{}", fmt_ipv4(*ra), rp)
        };
        let state_name = tcp_state_name(*state);
        let pid_prog = if f.programs {
            let name = procs.get(pid).map(|s| s.as_str()).unwrap_or("-");
            Some(format!("{}/{}", pid, name))
        } else {
            None
        };
        io.out(&conn_row("tcp", &local, &remote, state_name, pid_prog.as_deref()));
    }

    // IPv6
    let rows6 = win::tcp_table_v6(listening, all);
    for (la, lp, ra, rp, state, pid) in &rows6 {
        let local = format!("[{}]:{}", fmt_ipv6(la), lp);
        let remote = if *rp == 0 {
            "[::]:*".to_string()
        } else {
            format!("[{}]:{}", fmt_ipv6(ra), rp)
        };
        let state_name = tcp_state_name(*state);
        let pid_prog = if f.programs {
            let name = procs.get(pid).map(|s| s.as_str()).unwrap_or("-");
            Some(format!("{}/{}", pid, name))
        } else {
            None
        };
        io.out(&conn_row("tcp6", &local, &remote, state_name, pid_prog.as_deref()));
    }
}

#[cfg(unix)]
fn print_tcp_table(io: &Io, f: &Flags) {
    // /proc/net/tcp (IPv4)
    let rows = unix_net::read_tcp(false);
    for (la, lp, ra, rp, st) in &rows {
        if f.listening && *st != 0x0A {
            continue;
        }
        if !f.listening && !f.all && *st == 0x0A {
            continue;
        }
        let local = format!("{}:{}", unix_net::fmt_proc_ipv4(la), lp);
        let remote = if *rp == 0 {
            "0.0.0.0:*".to_string()
        } else {
            format!("{}:{}", unix_net::fmt_proc_ipv4(ra), rp)
        };
        let state = proc_state_name(*st);
        // /proc/net/tcp doesn't directly expose PID; would need /proc/*/fd scanning.
        let pid_prog = if f.programs { Some("-".to_string()) } else { None };
        io.out(&conn_row("tcp", &local, &remote, state, pid_prog.as_deref()));
    }
    // /proc/net/tcp6 (IPv6)
    let rows6 = unix_net::read_tcp(true);
    for (la, lp, ra, rp, st) in &rows6 {
        if f.listening && *st != 0x0A {
            continue;
        }
        if !f.listening && !f.all && *st == 0x0A {
            continue;
        }
        let local = format!("[{}]:{}", unix_net::fmt_proc_ipv6(la), lp);
        let remote = if *rp == 0 {
            "[::]:*".to_string()
        } else {
            format!("[{}]:{}", unix_net::fmt_proc_ipv6(ra), rp)
        };
        let state = proc_state_name(*st);
        let pid_prog = if f.programs { Some("-".to_string()) } else { None };
        io.out(&conn_row("tcp6", &local, &remote, state, pid_prog.as_deref()));
    }
}

#[cfg(windows)]
fn print_udp_table(io: &Io, f: &Flags) {
    let procs = if f.programs { win::process_names() } else { Default::default() };
    let rows = win::udp_table_v4();
    for (la, lp, pid) in &rows {
        let local = format!("{}:{}", fmt_ipv4(*la), lp);
        let pid_prog = if f.programs {
            let name = procs.get(pid).map(|s| s.as_str()).unwrap_or("-");
            Some(format!("{}/{}", pid, name))
        } else {
            None
        };
        io.out(&conn_row("udp", &local, "0.0.0.0:*", "", pid_prog.as_deref()));
    }
    let rows6 = win::udp_table_v6();
    for (la, lp, pid) in &rows6 {
        let local = format!("[{}]:{}", fmt_ipv6(la), lp);
        let pid_prog = if f.programs {
            let name = procs.get(pid).map(|s| s.as_str()).unwrap_or("-");
            Some(format!("{}/{}", pid, name))
        } else {
            None
        };
        io.out(&conn_row("udp6", &local, "[::]:*", "", pid_prog.as_deref()));
    }
}

#[cfg(unix)]
fn print_udp_table(io: &Io, _f: &Flags) {
    let rows = unix_net::read_udp(false);
    for (la, lp) in &rows {
        let local = format!("{}:{}", unix_net::fmt_proc_ipv4(la), lp);
        io.out(&conn_row("udp", &local, "0.0.0.0:*", "", None));
    }
    let rows6 = unix_net::read_udp(true);
    for (la, lp) in &rows6 {
        let local = format!("[{}]:{}", unix_net::fmt_proc_ipv6(la), lp);
        io.out(&conn_row("udp6", &local, "[::]:*", "", None));
    }
}

#[cfg(windows)]
fn netstat_interfaces(io: &Io) -> i32 {
    io.out("Kernel Interface table\n");
    io.out("Iface             MTU    RX-OK RX-ERR RX-DRP RX-OVR    TX-OK TX-ERR TX-DRP TX-OVR Flg\n");
    // MIB_IFROW does not expose RX-OVR/TX-OVR or the IFF_* flags that GNU's Flg column
    // shows; those columns are printed as 0/empty. This is a documented Windows difference.
    for (name, mtu, rx_ok, rx_err, rx_dr_p, tx_ok, tx_err, tx_dr_p) in win::if_table() {
        io.out(&format!(
            "{:<16} {:>5} {:>8} {:>6} {:>6} {:>6} {:>10} {:>6} {:>6} {:>6} \n",
            name, mtu, rx_ok, rx_err, rx_dr_p, 0, tx_ok, tx_err, tx_dr_p, 0
        ));
    }
    0
}

#[cfg(unix)]
fn netstat_interfaces(io: &Io) -> i32 {
    io.out("Kernel Interface table\n");
    io.out("Iface             MTU    RX-OK RX-ERR RX-DRP RX-OVR    TX-OK TX-ERR TX-DRP TX-OVR Flg\n");
    // Parsing /proc/net/dev would be needed for a full implementation; not in scope.
    0
}

#[cfg(windows)]
fn netstat_routes(io: &Io) -> i32 {
    io.out("Kernel IP routing table\n");
    io.out("Destination     Gateway         Genmask         Flags   MSS Window  irtt Iface\n");
    let ifaces = win::if_table();
    for (dest, mask, next_hop, if_index) in win::route_table() {
        let dst = if dest == 0 { "default".to_string() } else { fmt_ipv4(dest) };
        let gw = if next_hop == 0 { "*".to_string() } else { fmt_ipv4(next_hop) };
        let gm = fmt_ipv4(mask);
        let flags = if next_hop != 0 { "UG" } else { "U" };
        // Map if_index to interface name. GetIfTable doesn't directly expose the index in
        // our simplified if_table(); we use a best-effort lookup by position.
        let iface = ifaces
            .get(if_index as usize - 1)
            .map(|(n, _, _, _, _, _, _, _)| n.as_str())
            .unwrap_or("-");
        io.out(&format!(
            "{:<16} {:<16} {:<16} {:<6} {:>4} {:>6} {:>5} {}\n",
            dst, gw, gm, flags, 0, 0, 0, iface
        ));
    }
    0
}

#[cfg(unix)]
fn netstat_routes(io: &Io) -> i32 {
    io.out("Kernel IP routing table\n");
    io.out("Destination     Gateway         Genmask         Flags   MSS Window  irtt Iface\n");
    // Parsing /proc/net/route would be needed; not in scope.
    0
}

#[cfg(windows)]
fn netstat_stats(io: &Io) -> i32 {
    // Simplified statistics: GNU netstat -s prints Ip/Icmp/Tcp/Udp sections with many
    // counters. We print the Tcp, Udp, and Icmp sections with the counters available
    // from GetTcpStatistics/GetUdpStatistics/GetIcmpStatistics.
    if let Some((active, passive, fails, resets, estab, in_segs, out_segs, retrans, in_errs, out_rsts)) = win::tcp_stats() {
        io.out("Tcp:\n");
        io.out(&format!("    {} active connection openings\n", active));
        io.out(&format!("    {} passive connection openings\n", passive));
        io.out(&format!("    {} failed connection attempts\n", fails));
        io.out(&format!("    {} connection resets received\n", resets));
        io.out(&format!("    {} established connections\n", estab));
        io.out(&format!("    {} segments received\n", in_segs));
        io.out(&format!("    {} segments sent out\n", out_segs));
        io.out(&format!("    {} segments retransmitted\n", retrans));
        io.out(&format!("    {} bad segments received\n", in_errs));
        io.out(&format!("    {} resets sent\n", out_rsts));
    }
    if let Some((in_dg, no_ports, in_errs, out_dg)) = win::udp_stats() {
        io.out("Udp:\n");
        io.out(&format!("    {} packets received\n", in_dg));
        io.out(&format!("    {} packets to unknown port received\n", no_ports));
        io.out(&format!("    {} packet receive errors\n", in_errs));
        io.out(&format!("    {} packets sent\n", out_dg));
    }
    if let Some((in_msgs, out_msgs)) = win::icmp_stats() {
        io.out("Icmp:\n");
        io.out(&format!("    {} ICMP messages received\n", in_msgs));
        io.out(&format!("    {} ICMP messages sent\n", out_msgs));
    }
    0
}

#[cfg(unix)]
fn netstat_stats(io: &Io) -> i32 {
    io.out("Tcp:\n");
    io.out("Udp:\n");
    io.out("Icmp:\n");
    0
}

// ------------------------------------------------------------------ nc

pub fn nc(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let _ = cwd;
    let mut listen = false;
    let mut udp = false;
    let mut zero_io = false;
    let mut verbose = false;
    let mut timeout: Option<u64> = None;
    let mut local_port: Option<u16> = None;
    let mut source_addr: Option<String> = None;
    let mut force_v4 = false;
    let mut force_v6 = false;
    let mut keep_open = false;
    let mut exec_prog: Option<String> = None;
    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-l" => listen = true,
            "-u" => udp = true,
            "-z" => zero_io = true,
            "-v" => verbose = true,
            "-k" => keep_open = true,
            "-n" => { /* always numeric on Windows; no-op */ }
            "-4" => force_v4 = true,
            "-6" => force_v6 = true,
            "-w" => {
                i += 1;
                if i >= args.len() {
                    io.err("nc: -w requires an argument\n");
                    return 1;
                }
                timeout = args[i].parse().ok();
            }
            "-p" => {
                i += 1;
                if i >= args.len() {
                    io.err("nc: -p requires an argument\n");
                    return 1;
                }
                local_port = args[i].parse().ok();
            }
            "-s" => {
                i += 1;
                if i >= args.len() {
                    io.err("nc: -s requires an argument\n");
                    return 1;
                }
                source_addr = Some(args[i].clone());
            }
            "-q" | "-i" => {
                i += 1; // accept and ignore
            }
            "-e" => {
                i += 1;
                if i >= args.len() {
                    io.err("nc: -e requires an argument\n");
                    return 1;
                }
                exec_prog = Some(args[i].clone());
            }
            "-h" | "--help" => {
                io.out("usage: nc [-46DdhklnrtUuvz] [-i interval] [-p source_port]\n");
                io.out("       [-s source_addr] [-w timeout] [-q seconds] HOST PORT\n");
                io.out("       nc [-46DdhklnrtUuvz] [-i interval] [-p source_port]\n");
                io.out("       [-s source_addr] [-w timeout] [-q seconds] -l PORT\n");
                return 0;
            }
            _ => {
                if a.starts_with('-') && a != "-" {
                    io.err(&format!("nc: unrecognized option '{}'\n", a));
                    return 1;
                }
                if host.is_none() {
                    host = Some(a.clone());
                } else if port.is_none() {
                    port = a.parse().ok();
                }
            }
        }
        i += 1;
    }

    let port = match port {
        Some(p) => p,
        None => {
            io.err("nc: missing port\n");
            return 1;
        }
    };

    if listen {
        return nc_listen(io, udp, port, host.as_deref(), keep_open, timeout, local_port, &force_v4, &force_v6, zero_io);
    }

    let host = match host {
        Some(h) => h,
        None => {
            io.err("nc: missing host\n");
            return 1;
        }
    };

    if udp {
        nc_udp_client(io, &host, port, timeout, zero_io, verbose)
    } else {
        nc_tcp_client(io, &host, port, timeout, zero_io, verbose, exec_prog.as_deref(), local_port, source_addr.as_deref(), &force_v4, &force_v6)
    }
}

fn nc_listen(
    io: &Io,
    udp: bool,
    port: u16,
    host: Option<&str>,
    keep_open: bool,
    timeout: Option<u64>,
    local_port: Option<u16>,
    force_v4: &bool,
    force_v6: &bool,
    zero_io: bool,
) -> i32 {
    use std::net::{TcpListener, UdpSocket};
    let _ = (local_port, force_v4, force_v6);
    if udp {
        let addr = match host {
            Some(h) => format!("{}:{}", h, port),
            None => format!("0.0.0.0:{}", port),
        };
        let sock = match UdpSocket::bind(&addr) {
            Ok(s) => s,
            Err(e) => {
                io.err(&format!("nc: bind {} failed: {}\n", addr, e));
                return 1;
            }
        };
        let mut buf = [0u8; 65536];
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                io.write(1, &buf[..n]);
                0
            }
            Err(e) => {
                io.err(&format!("nc: recv failed: {}\n", e));
                return 1;
            }
        }
    } else {
        let addr = match host {
            Some(h) => format!("{}:{}", h, port),
            None => format!("0.0.0.0:{}", port),
        };
        let listener = match TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                io.err(&format!("nc: bind {} failed: {}\n", addr, e));
                return 1;
            }
        };
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if zero_io {
                        return 0;
                    }
                    relay(io, stream, timeout);
                    if !keep_open {
                        return 0;
                    }
                }
                Err(e) => {
                    io.err(&format!("nc: accept failed: {}\n", e));
                    return 1;
                }
            }
        }
    }
}

fn relay(io: &Io, stream: std::net::TcpStream, timeout: Option<u64>) {
    use std::net::Shutdown;
    let stream = stream;
    if let Some(t) = timeout {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(t)));
    }
    // Clone the stream so each thread gets its own handle to the same socket.
    let stream_tx = stream.try_clone();
    let stream_rx = stream.try_clone();

    let mut stdin_clone = io.fds[0].as_ref().and_then(|f| f.try_clone().ok());
    let stdout_clone = io.fds[1].as_ref().and_then(|f| f.try_clone().ok());

    let tx = std::thread::spawn(move || {
        let mut stream = stream_tx;
        if let Some(ref mut stdin) = stdin_clone {
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        // stdin EOF: graceful shutdown of the write side.
                        if let Ok(ref mut s) = stream {
                            let _ = s.shutdown(Shutdown::Write);
                        }
                        break;
                    }
                    Ok(n) => {
                        if let Ok(ref mut s) = stream {
                            if s.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        } else {
            // No stdin: immediately shut down the write side.
            if let Ok(ref mut s) = stream {
                let _ = s.shutdown(Shutdown::Write);
            }
        }
    });

    let rx = std::thread::spawn(move || {
        let mut stream = stream_rx;
        let mut stdout = stdout_clone;
        let mut buf = [0u8; 8192];
        loop {
            let result = if let Ok(ref mut s) = stream {
                s.read(&mut buf)
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "no stream"))
            };
            match result {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(ref mut out) = stdout {
                        if out.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    let _ = tx.join();
    let _ = rx.join();
}

fn nc_tcp_client(
    io: &Io,
    host: &str,
    port: u16,
    timeout: Option<u64>,
    zero_io: bool,
    verbose: bool,
    exec_prog: Option<&str>,
    local_port: Option<u16>,
    source_addr: Option<&str>,
    force_v4: &bool,
    force_v6: &bool,
) -> i32 {
    use std::net::TcpStream;
    let addr = format!("{}:{}", host, port);
    if verbose {
        io.err(&format!("nc: connecting to {} ...\n", addr));
    }
    let stream = match TcpStream::connect(&addr) {
        Ok(s) => s,
        Err(e) => {
            if verbose {
                io.err(&format!("nc: connect to {} failed: {}\n", addr, e));
            }
            return 1;
        }
    };
    if verbose {
        io.err(&format!("nc: connect to {} port {} (succeeded)\n", host, port));
    }
    if zero_io {
        return 0;
    }
    if let Some(prog) = exec_prog {
        // -e: execute a program connected to the socket.
        // On Windows this requires duplicating the socket handle into the child's
        // stdin/stdout, which is not straightforward with std::process alone.
        io.err(&format!("nc: -e not supported on this platform (wanted: {})\n", prog));
        return 1;
    }
    let _ = (local_port, source_addr, force_v4, force_v6);
    relay(io, stream, timeout);
    0
}

fn nc_udp_client(
    io: &Io,
    host: &str,
    port: u16,
    timeout: Option<u64>,
    _zero_io: bool,
    verbose: bool,
) -> i32 {
    use std::net::UdpSocket;
    let addr = format!("{}:{}", host, port);
    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            io.err(&format!("nc: bind failed: {}\n", e));
            return 1;
        }
    };
    if let Some(t) = timeout {
        let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(t)));
    }
    // Read all of stdin and send as one datagram.
    let mut data = Vec::new();
    if let Some(stdin) = &io.fds[0] {
        let mut f: &std::fs::File = stdin;
        let _ = f.read_to_end(&mut data);
    }
    if sock.send_to(&data, &addr).is_err() {
        io.err("nc: send failed\n");
        return 1;
    }
    if verbose {
        io.err(&format!("nc: sent {} bytes to {}\n", data.len(), addr));
    }
    // Wait for a reply.
    let mut buf = [0u8; 65536];
    match sock.recv_from(&mut buf) {
        Ok((n, _)) => {
            io.write(1, &buf[..n]);
            0
        }
        Err(_) => {
            // Timeout or no reply: not an error for UDP.
            0
        }
    }
}

// ------------------------------------------------------------------ shared socket listing for lsof -i

/// Snapshot entry of an open TCP/UDP socket, shared by `lsof -i`.
pub(crate) struct InetSocket {
    pub pid: u32,
    pub proto: &'static str, // "TCP" or "UDP"
    pub ipv6: bool,
    pub local_addr: String,
    pub local_port: u16,
    pub remote_addr: Option<String>,
    pub remote_port: u16,
    pub state: &'static str,
}

#[cfg(windows)]
pub(crate) fn list_inet_sockets() -> Vec<InetSocket> {
    let mut out = Vec::new();
    for (state, la, lp, ra, rp, pid) in win::tcp_table_v4(false, true) {
        let local_addr = if la == 0 { "*".to_string() } else { fmt_ipv4(la) };
        let remote_addr = if rp == 0 && ra == 0 { None } else { Some(fmt_ipv4(ra)) };
        out.push(InetSocket {
            pid,
            proto: "TCP",
            ipv6: false,
            local_addr,
            local_port: lp,
            remote_addr,
            remote_port: rp,
            state: tcp_state_name(state),
        });
    }
    for (la, lp, ra, rp, state, pid) in win::tcp_table_v6(false, true) {
        let la_s = fmt_ipv6(&la);
        let local_addr = if la_s == "::" { "*".to_string() } else { format!("[{}]", la_s) };
        let remote_addr = if rp == 0 { None } else { Some(format!("[{}]", fmt_ipv6(&ra))) };
        out.push(InetSocket {
            pid,
            proto: "TCP",
            ipv6: true,
            local_addr,
            local_port: lp,
            remote_addr,
            remote_port: rp,
            state: tcp_state_name(state),
        });
    }
    for (la, lp, pid) in win::udp_table_v4() {
        let local_addr = if la == 0 { "*".to_string() } else { fmt_ipv4(la) };
        out.push(InetSocket {
            pid,
            proto: "UDP",
            ipv6: false,
            local_addr,
            local_port: lp,
            remote_addr: None,
            remote_port: 0,
            state: "",
        });
    }
    for (la, lp, pid) in win::udp_table_v6() {
        let la_s = fmt_ipv6(&la);
        let local_addr = if la_s == "::" { "*".to_string() } else { format!("[{}]", la_s) };
        out.push(InetSocket {
            pid,
            proto: "UDP",
            ipv6: true,
            local_addr,
            local_port: lp,
            remote_addr: None,
            remote_port: 0,
            state: "",
        });
    }
    out
}

#[cfg(unix)]
pub(crate) fn list_inet_sockets() -> Vec<InetSocket> {
    Vec::new()
}
