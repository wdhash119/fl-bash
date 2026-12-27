//! Lean, zero-extra-dep system & time applets: `date`, `sleep`, `env`, `printenv`, `uname`, `whoami`.
//! Replaces `uu_date` (which pulled in `jiff` + `jiff-tzdb` + 19 `icu_*` crates + `parse_datetime`),
//! `uu_sleep`, `uu_env`, `uu_printenv`, `uu_uname`, `uu_whoami`.
use crate::path;
use crate::shell::Io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ========================================================================= civil date math

/// Howard Hinnant's algorithm: days since 1970-01-01 -> (year, month 1..12, day 1..31).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

/// (year, month 1..12, day 1..31) -> days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn day_of_year(y: i64, m: u32, d: u32) -> u32 {
    const OFF: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let mut doy = OFF[(m.saturating_sub(1) as usize).min(11)] + d;
    if m > 2 && is_leap(y) {
        doy += 1;
    }
    doy
}

/// 0 = Sunday .. 6 = Saturday
fn weekday_sun0(days: i64) -> u32 {
    let r = (days + 4).rem_euclid(7);
    r as u32
}

/// Nth weekday (1-based; e.g. 2nd Sunday = (2, 0)) of `(y, m)` as days since epoch.
fn nth_weekday_of_month(y: i64, m: u32, nth: u32, wd_sun0: u32) -> i64 {
    let first = days_from_civil(y, m, 1);
    let first_wd = weekday_sun0(first);
    let delta = (wd_sun0 + 7 - first_wd) % 7;
    first + delta as i64 + ((nth - 1) * 7) as i64
}

/// Last weekday (`wd_sun0`, 0=Sun) of `(y, m)` as days since epoch.
fn last_weekday_of_month(y: i64, m: u32, wd_sun0: u32) -> i64 {
    let next_first = if m == 12 { days_from_civil(y + 1, 1, 1) } else { days_from_civil(y, m + 1, 1) };
    let last = next_first - 1;
    let last_wd = weekday_sun0(last);
    let back = (last_wd + 7 - wd_sun0) % 7;
    last - back as i64
}

#[derive(Clone, Copy)]
enum DstRule {
    None,
    Us, // 2nd Sun Mar 02:00 local std -> 1st Sun Nov 02:00 local dst
    Eu, // last Sun Mar 01:00 UTC -> last Sun Oct 01:00 UTC
    Au, // 1st Sun Oct 02:00 local std -> 1st Sun Apr 03:00 local dst
    Nz, // last Sun Sep 02:00 local std -> 1st Sun Apr 03:00 local dst
}

fn is_dst_at(unix_secs: i64, std_off: i64, rule: DstRule) -> bool {
    let (y, _, _) = civil_from_days((unix_secs + std_off).div_euclid(86400));
    match rule {
        DstRule::None => false,
        DstRule::Us => {
            let start = nth_weekday_of_month(y, 3, 2, 0) * 86400 + 2 * 3600 - std_off;
            let end = nth_weekday_of_month(y, 11, 1, 0) * 86400 + 2 * 3600 - (std_off + 3600);
            unix_secs >= start && unix_secs < end
        }
        DstRule::Eu => {
            let start = last_weekday_of_month(y, 3, 0) * 86400 + 3600;
            let end = last_weekday_of_month(y, 10, 0) * 86400 + 3600;
            unix_secs >= start && unix_secs < end
        }
        DstRule::Au => {
            let start = nth_weekday_of_month(y, 10, 1, 0) * 86400 + 2 * 3600 - std_off;
            let end = nth_weekday_of_month(y, 4, 1, 0) * 86400 + 3 * 3600 - (std_off + 3600);
            unix_secs >= start || unix_secs < end
        }
        DstRule::Nz => {
            let start = last_weekday_of_month(y, 9, 0) * 86400 + 2 * 3600 - std_off;
            let end = nth_weekday_of_month(y, 4, 1, 0) * 86400 + 3 * 3600 - (std_off + 3600);
            unix_secs >= start || unix_secs < end
        }
    }
}

#[cfg(unix)]
fn lookup_zoneinfo(name: &str, unix_secs: i64) -> Option<(i64, String)> {
    if name.contains("..") || name.starts_with('/') {
        return None;
    }
    let bytes = std::fs::read(format!("/usr/share/zoneinfo/{}", name)).ok()?;
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return None;
    }
    let ver = bytes[4];
    let rd_u32 = |off: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
    };
    let rd_i32 = |off: usize| -> Option<i32> {
        Some(i32::from_be_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
    };
    let rd_i64 = |off: usize| -> Option<i64> {
        Some(i64::from_be_bytes(bytes.get(off..off + 8)?.try_into().ok()?))
    };
    let parse_block = |hdr: usize, v2: bool| -> Option<(i64, String)> {
        let ttisutcnt = rd_u32(hdr + 20)? as usize;
        let ttisstdcnt = rd_u32(hdr + 24)? as usize;
        let leapcnt = rd_u32(hdr + 28)? as usize;
        let timecnt = rd_u32(hdr + 32)? as usize;
        let typecnt = rd_u32(hdr + 36)? as usize;
        let charcnt = rd_u32(hdr + 40)? as usize;
        if typecnt == 0 {
            return None;
        }
        let ts_size = if v2 { 8 } else { 4 };
        let t_off = hdr + 44;
        let idx_off = t_off + timecnt * ts_size;
        let type_off = idx_off + timecnt;
        let abbr_off = type_off + typecnt * 6;
        let _end = abbr_off + charcnt + leapcnt * (ts_size + 4) + ttisstdcnt + ttisutcnt;
        if abbr_off + charcnt > bytes.len() {
            return None;
        }
        let mut chosen = 0usize;
        if timecnt > 0 {
            let mut found = None;
            for k in 0..timecnt {
                let ts = if v2 { rd_i64(t_off + k * 8)? } else { rd_i32(t_off + k * 4)? as i64 };
                if ts <= unix_secs {
                    found = Some(k);
                } else {
                    break;
                }
            }
            if let Some(k) = found {
                chosen = *bytes.get(idx_off + k)? as usize;
            }
        }
        if chosen >= typecnt {
            chosen = 0;
        }
        let gmtoff = rd_i32(type_off + chosen * 6)? as i64;
        let a_idx = *bytes.get(type_off + chosen * 6 + 5)? as usize;
        let abbr_slice = bytes.get(abbr_off + a_idx..abbr_off + charcnt)?;
        let nul = abbr_slice.iter().position(|&b| b == 0).unwrap_or(abbr_slice.len());
        let abbr = String::from_utf8_lossy(&abbr_slice[..nul]).into_owned();
        Some((gmtoff, abbr))
    };
    if ver == b'2' || ver == b'3' {
        let ttisutcnt = rd_u32(20)? as usize;
        let ttisstdcnt = rd_u32(24)? as usize;
        let leapcnt = rd_u32(28)? as usize;
        let timecnt = rd_u32(32)? as usize;
        let typecnt = rd_u32(36)? as usize;
        let charcnt = rd_u32(40)? as usize;
        let v2_hdr = 44 + timecnt * 5 + typecnt * 6 + charcnt + leapcnt * 8 + ttisstdcnt + ttisutcnt;
        if bytes.get(v2_hdr..v2_hdr + 4) == Some(b"TZif") {
            if let Some(r) = parse_block(v2_hdr, true) {
                return Some(r);
            }
        }
    }
    parse_block(0, false)
}

fn lookup_iana_builtin(name: &str, unix_secs: i64) -> Option<(i64, String)> {
    // Handle Etc/GMT[+-]N (note IANA inverted sign: Etc/GMT-8 = +08:00, Etc/GMT+5 = -05:00)
    if let Some(rest) = name.strip_prefix("Etc/GMT") {
        if rest.is_empty() || rest == "+0" || rest == "-0" || rest == "0" {
            return Some((0, "GMT".into()));
        }
        if let Some(n_s) = rest.strip_prefix('+') {
            if let Ok(h) = n_s.parse::<i64>() {
                return Some((-h * 3600, format!("-{:02}", h)));
            }
        } else if let Some(n_s) = rest.strip_prefix('-') {
            if let Ok(h) = n_s.parse::<i64>() {
                return Some((h * 3600, format!("+{:02}", h)));
            }
        }
    }
    // (names, std_off_mins, std_abbr, dst_abbr, rule)
    const ZONES: &[(&[&str], i32, &str, &str, DstRule)] = &[
        (&["UTC", "Etc/UTC", "Etc/Universal", "Etc/Zulu", "Universal", "Zulu", "Z"], 0, "UTC", "UTC", DstRule::None),
        (&["GMT", "Etc/GMT", "GMT0", "Etc/GMT0", "Greenwich"], 0, "GMT", "GMT", DstRule::None),
        (&["Asia/Tokyo", "Japan", "JST"], 540, "JST", "JST", DstRule::None),
        (&["Asia/Seoul", "ROK", "KST"], 540, "KST", "KST", DstRule::None),
        (&["Asia/Shanghai", "Asia/Chongqing", "Asia/Harbin", "Asia/Urumqi", "Asia/Macau", "PRC", "Asia/Taipei", "ROC"], 480, "CST", "CST", DstRule::None),
        (&["Asia/Hong_Kong", "Hongkong", "HKT"], 480, "HKT", "HKT", DstRule::None),
        (&["Asia/Singapore", "Singapore", "SGT"], 480, "+08", "+08", DstRule::None),
        (&["Asia/Manila", "Asia/Kuala_Lumpur", "Asia/Makassar", "Asia/Brunei", "Australia/Perth"], 480, "+08", "+08", DstRule::None),
        (&["Asia/Bangkok", "Asia/Ho_Chi_Minh", "Asia/Saigon", "Asia/Phnom_Penh", "Asia/Vientiane"], 420, "+07", "+07", DstRule::None),
        (&["Asia/Jakarta", "Asia/Pontianak", "WIB"], 420, "WIB", "WIB", DstRule::None),
        (&["Asia/Kolkata", "Asia/Calcutta", "Asia/Colombo", "IST"], 330, "IST", "IST", DstRule::None),
        (&["Asia/Kathmandu", "Asia/Katmandu"], 345, "+0545", "+0545", DstRule::None),
        (&["Asia/Yangon", "Asia/Rangoon"], 390, "+0630", "+0630", DstRule::None),
        (&["Asia/Dhaka", "Asia/Almaty", "Asia/Bishkek"], 360, "+06", "+06", DstRule::None),
        (&["Asia/Karachi", "PKT"], 300, "PKT", "PKT", DstRule::None),
        (&["Asia/Tashkent", "Asia/Yekaterinburg"], 300, "+05", "+05", DstRule::None),
        (&["Asia/Kabul"], 270, "+0430", "+0430", DstRule::None),
        (&["Asia/Dubai", "Asia/Muscat", "Asia/Baku", "Asia/Tbilisi"], 240, "+04", "+04", DstRule::None),
        (&["Asia/Tehran", "Iran"], 210, "+0330", "+0330", DstRule::None),
        (&["Europe/Moscow", "W-SU", "MSK"], 180, "MSK", "MSK", DstRule::None),
        (&["Asia/Riyadh", "Asia/Baghdad", "Asia/Qatar", "Asia/Kuwait", "Europe/Istanbul", "Turkey", "Africa/Nairobi"], 180, "+03", "+03", DstRule::None),
        (&["Africa/Johannesburg", "SAST"], 120, "SAST", "SAST", DstRule::None),
        (&["Africa/Cairo", "Asia/Jerusalem", "Asia/Tel_Aviv"], 120, "EET", "EET", DstRule::None),
        (&["Africa/Lagos", "WAT"], 60, "WAT", "WAT", DstRule::None),
        (&["America/New_York", "US/Eastern", "America/Toronto", "America/Detroit", "America/Indiana/Indianapolis"], -300, "EST", "EDT", DstRule::Us),
        (&["America/Chicago", "US/Central", "America/Winnipeg"], -360, "CST", "CDT", DstRule::Us),
        (&["America/Denver", "US/Mountain", "America/Edmonton"], -420, "MST", "MDT", DstRule::Us),
        (&["America/Los_Angeles", "US/Pacific", "America/Vancouver"], -480, "PST", "PDT", DstRule::Us),
        (&["America/Anchorage", "US/Alaska"], -540, "AKST", "AKDT", DstRule::Us),
        (&["America/Halifax", "Canada/Atlantic"], -240, "AST", "ADT", DstRule::Us),
        (&["America/St_Johns", "Canada/Newfoundland"], -210, "NST", "NDT", DstRule::Us),
        (&["America/Phoenix", "US/Arizona"], -420, "MST", "MST", DstRule::None),
        (&["Pacific/Honolulu", "US/Hawaii", "HST"], -600, "HST", "HST", DstRule::None),
        (&["America/Mexico_City"], -360, "CST", "CST", DstRule::None),
        (&["America/Bogota", "America/Lima", "America/Panama"], -300, "-05", "-05", DstRule::None),
        (&["America/Santiago"], -240, "-04", "-04", DstRule::None),
        (&["America/Sao_Paulo", "America/Argentina/Buenos_Aires", "America/Montevideo"], -180, "-03", "-03", DstRule::None),
        (&["Europe/London", "GB", "GB-Eire", "Europe/Belfast"], 0, "GMT", "BST", DstRule::Eu),
        (&["Europe/Dublin", "Eire"], 0, "GMT", "IST", DstRule::Eu),
        (&["Europe/Lisbon", "Portugal", "Atlantic/Canary", "WET"], 0, "WET", "WEST", DstRule::Eu),
        (&["Europe/Paris", "Europe/Berlin", "Europe/Rome", "Europe/Madrid", "Europe/Amsterdam", "Europe/Brussels", "Europe/Vienna", "Europe/Zurich", "Europe/Stockholm", "Europe/Oslo", "Europe/Copenhagen", "Europe/Warsaw", "Europe/Prague", "Europe/Budapest", "Europe/Belgrade", "CET"], 60, "CET", "CEST", DstRule::Eu),
        (&["Europe/Athens", "Europe/Helsinki", "Europe/Bucharest", "Europe/Sofia", "Europe/Kyiv", "Europe/Kiev", "Europe/Riga", "Europe/Tallinn", "Europe/Vilnius", "EET"], 120, "EET", "EEST", DstRule::Eu),
        (&["Australia/Sydney", "Australia/Melbourne", "Australia/Hobart", "Australia/Canberra", "Australia/NSW"], 600, "AEST", "AEDT", DstRule::Au),
        (&["Australia/Brisbane", "Australia/Queensland", "AEST"], 600, "AEST", "AEST", DstRule::None),
        (&["Australia/Adelaide", "Australia/South"], 570, "ACST", "ACDT", DstRule::Au),
        (&["Australia/Darwin", "Australia/North"], 570, "ACST", "ACST", DstRule::None),
        (&["Pacific/Auckland", "NZ"], 720, "NZST", "NZDT", DstRule::Nz),
        // Fixed US abbreviations
        (&["EST"], -300, "EST", "EST", DstRule::None),
        (&["EDT"], -240, "EDT", "EDT", DstRule::None),
        (&["CDT"], -300, "CDT", "CDT", DstRule::None),
        (&["MST"], -420, "MST", "MST", DstRule::None),
        (&["MDT"], -360, "MDT", "MDT", DstRule::None),
        (&["PST"], -480, "PST", "PST", DstRule::None),
        (&["PDT"], -420, "PDT", "PDT", DstRule::None),
        (&["CEST"], 120, "CEST", "CEST", DstRule::None),
        (&["EEST"], 180, "EEST", "EEST", DstRule::None),
        (&["BST"], 60, "BST", "BST", DstRule::None),
        (&["AEDT"], 660, "AEDT", "AEDT", DstRule::None),
    ];
    for &(names, std_min, std_abbr, dst_abbr, rule) in ZONES {
        if names.iter().any(|&z| z.eq_ignore_ascii_case(name)) {
            let std_off = (std_min as i64) * 60;
            if is_dst_at(unix_secs, std_off, rule) {
                return Some((std_off + 3600, dst_abbr.into()));
            }
            return Some((std_off, std_abbr.into()));
        }
    }
    None
}

/// Parse POSIX TZ format: STD[+/-]HH[:MM[:SS]][DST...] (POSIX sign is WEST of UTC).
fn parse_posix_tz(t: &str, unix_secs: i64) -> Option<(i64, String)> {
    let bytes = t.as_bytes();
    let (name, rest) = if bytes.first() == Some(&b'<') {
        let end = t.find('>')?;
        (&t[1..end], &t[end + 1..])
    } else {
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i == 0 || i == bytes.len() {
            return None;
        }
        (&t[..i], &t[i..])
    };
    let (sign, num_start) = if let Some(r) = rest.strip_prefix('+') {
        (-1i64, r)
    } else if let Some(r) = rest.strip_prefix('-') {
        (1i64, r)
    } else {
        (-1i64, rest)
    };
    let nb = num_start.as_bytes();
    let mut k = 0;
    while k < nb.len() && (nb[k].is_ascii_digit() || nb[k] == b':') {
        k += 1;
    }
    if k == 0 {
        return None;
    }
    let mut parts = num_start[..k].split(':');
    let h = parts.next()?.parse::<i64>().ok()?;
    let m = parts.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let s = parts.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let std_off = sign * (h * 3600 + m * 60 + s);
    let tail = &num_start[k..];
    if !tail.is_empty() && tail.as_bytes()[0].is_ascii_alphabetic() {
        let mut d_end = 0;
        while d_end < tail.len() && tail.as_bytes()[d_end].is_ascii_alphabetic() {
            d_end += 1;
        }
        let dst_name = &tail[..d_end];
        if is_dst_at(unix_secs, std_off, DstRule::Us) {
            return Some((std_off + 3600, dst_name.to_string()));
        }
    }
    Some((std_off, name.to_string()))
}

/// Resolve TZ offset in seconds east of UTC, plus zone name, at `unix_secs`.
/// Returns `(offset_secs, zone_name, unknown_tz_warning)`.
pub(crate) fn resolve_tz_at(tz: Option<&str>, utc: bool, unix_secs: i64) -> (i64, String, Option<String>) {
    if utc {
        return (0, "UTC".into(), None);
    }
    let Some(raw) = tz else {
        let (o, n) = local_tz_offset_at(unix_secs);
        return (o, n, None);
    };
    let t = raw.trim().strip_prefix(':').unwrap_or(raw.trim());
    if t.is_empty() {
        return (0, "UTC".into(), None);
    }
    #[cfg(unix)]
    if let Some((o, n)) = lookup_zoneinfo(t, unix_secs) {
        return (o, n, None);
    }
    if let Some((o, n)) = lookup_iana_builtin(t, unix_secs) {
        return (o, n, None);
    }
    if let Some((o, n)) = parse_posix_tz(t, unix_secs) {
        return (o, n, None);
    }
    (0, "UTC".into(), Some(t.to_string()))
}

#[cfg(windows)]
pub(crate) fn local_tz_offset_at(unix_secs: i64) -> (i64, String) {
    #[repr(C)]
    #[allow(dead_code)]
    struct SystemTimeW {
        year: u16, month: u16, dow: u16, day: u16,
        hour: u16, minute: u16, second: u16, ms: u16,
    }
    #[repr(C)]
    #[allow(dead_code)]
    struct TzInfo {
        bias: i32,
        std_name: [u16; 32],
        std_date: SystemTimeW,
        std_bias: i32,
        dst_name: [u16; 32],
        dst_date: SystemTimeW,
        dst_bias: i32,
    }
    extern "system" {
        fn GetTimeZoneInformation(lp: *mut TzInfo) -> u32;
        fn GetTimeZoneInformationForYear(
            w_year: u16,
            pdtzi: *const std::ffi::c_void,
            ptzi: *mut TzInfo,
        ) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            lp_tzi: *const TzInfo,
            lp_utc: *const SystemTimeW,
            lp_local: *mut SystemTimeW,
        ) -> i32;
    }
    let fmt_name = |east: i64| -> String {
        if east == 0 {
            "UTC".into()
        } else {
            let s = if east >= 0 { '+' } else { '-' };
            let a = east.unsigned_abs();
            format!("UTC{}{:02}{:02}", s, a / 3600, (a % 3600) / 60)
        }
    };
    unsafe {
        let days = unix_secs.div_euclid(86400);
        let rem = unix_secs.rem_euclid(86400);
        let (y, m, d) = civil_from_days(days);
        if (1601..=9999).contains(&y) {
            let utc_st = SystemTimeW {
                year: y as u16,
                month: m as u16,
                dow: weekday_sun0(days) as u16,
                day: d as u16,
                hour: (rem / 3600) as u16,
                minute: ((rem % 3600) / 60) as u16,
                second: (rem % 60) as u16,
                ms: 0,
            };
            let mut tzi: TzInfo = std::mem::zeroed();
            let tzi_ptr = if GetTimeZoneInformationForYear(utc_st.year, std::ptr::null(), &mut tzi) != 0 {
                &tzi as *const TzInfo
            } else {
                std::ptr::null()
            };
            let mut local_st: SystemTimeW = std::mem::zeroed();
            if SystemTimeToTzSpecificLocalTime(tzi_ptr, &utc_st, &mut local_st) != 0 {
                let local_days = days_from_civil(local_st.year as i64, local_st.month as u32, local_st.day as u32);
                let local_epoch = local_days * 86400
                    + (local_st.hour as i64) * 3600
                    + (local_st.minute as i64) * 60
                    + (local_st.second as i64);
                let east = local_epoch - unix_secs;
                return (east, fmt_name(east));
            }
        }
        // Fallback outside Win32 SYSTEMTIME year range (1601..=9999) or API error
        let mut tzi: TzInfo = std::mem::zeroed();
        let kind = GetTimeZoneInformation(&mut tzi);
        let bias_min = match kind {
            2 => tzi.bias + tzi.dst_bias,
            1 => tzi.bias + tzi.std_bias,
            _ => tzi.bias,
        };
        // Windows bias is UTC = local + bias => offset east = -bias
        let east = -(bias_min as i64) * 60;
        (east, fmt_name(east))
    }
}

/// Current local UTC offset (seconds east of UTC) and zone name.
/// Kept for archive/process applets that only need "now"; `local_tz_offset_at`
/// is the per-timestamp form used by `date`/`TZ` handling.
pub(crate) fn local_tz_offset() -> (i64, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    local_tz_offset_at(now)
}

#[cfg(not(windows))]
pub(crate) fn local_tz_offset_at(unix_secs: i64) -> (i64, String) {
    unsafe {
        if let Ok(t) = libc::time_t::try_from(unix_secs) {
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&t, &mut tm).is_null() {
                let off = tm.tm_gmtoff as i64;
                let name = if !tm.tm_zone.is_null() {
                    std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned()
                } else {
                    "UTC".into()
                };
                return (off, name);
            }
        }
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&now, &mut tm).is_null() {
            let off = tm.tm_gmtoff as i64;
            let name = if !tm.tm_zone.is_null() {
                std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned()
            } else {
                "UTC".into()
            };
            return (off, name);
        }
        (0, "UTC".into())
    }
}

fn parse_weekday_name(s: &str) -> Option<u32> {
    match s.to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tues" | "tuesday" => Some(2),
        "wed" | "weds" | "wednesday" => Some(3),
        "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    }
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) { 29 } else { 28 }
        }
        _ => 0,
    }
}

fn is_rel_unit(tok: &str) -> bool {
    let u = tok.to_ascii_lowercase();
    matches!(
        u.trim_end_matches('s'),
        "sec" | "second" | "min" | "minute" | "hour" | "day" | "week" | "fortnight" | "month" | "year"
    )
}

fn is_signed_rel_tok(toks: &[String], idx: usize) -> bool {
    (toks[idx].starts_with('+') || toks[idx].starts_with('-'))
        && idx + 1 < toks.len()
        && is_rel_unit(&toks[idx + 1])
}

fn parse_month_name(tok: &str) -> Option<u32> {
    let lo = tok.trim_end_matches(',').trim_end_matches('.').to_ascii_lowercase();
    match lo.as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn is_weekday_prefix(tok: &str) -> bool {
    parse_weekday_name(tok.trim_end_matches(',').trim_end_matches('.')).is_some()
}

fn parse_iso_date_tok(tok: &str) -> Option<(i64, u32, u32)> {
    // Compact 8-digit YYYYMMDD
    if tok.len() == 8 && tok.bytes().all(|b| b.is_ascii_digit()) {
        let y = tok[0..4].parse::<i64>().ok()?;
        let m = tok[4..6].parse::<u32>().ok()?;
        let d = tok[6..8].parse::<u32>().ok()?;
        if (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m) {
            return Some((y, m, d));
        }
        return None;
    }
    // MM/DD/YYYY (slash-separated US form)
    if tok.contains('/') && !tok.contains('-') {
        let sp: Vec<&str> = tok.split('/').collect();
        if sp.len() == 3
            && sp[0].len() <= 2
            && sp[1].len() <= 2
            && sp[2].len() == 4
            && sp.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            let m = sp[0].parse::<u32>().ok()?;
            let d = sp[1].parse::<u32>().ok()?;
            let y = sp[2].parse::<i64>().ok()?;
            if (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m) {
                return Some((y, m, d));
            }
            return None;
        }
    }
    let norm = tok.replace('/', "-");
    let dparts: Vec<&str> = norm.split('-').collect();
    if dparts.len() != 3 || dparts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    // Numeric YYYY-MM-DD / YYYY/MM/DD
    if dparts[0].len() >= 4 && dparts.iter().all(|p| all_digits(p)) {
        let y = dparts[0].parse::<i64>().ok()?;
        let m = dparts[1].parse::<u32>().ok()?;
        let d = dparts[2].parse::<u32>().ok()?;
        if (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m) {
            return Some((y, m, d));
        }
        return None;
    }
    // Hyphenated named month forms: DD-Mon-YYYY, YYYY-Mon-DD, Mon-DD-YYYY
    if let Some(m) = parse_month_name(dparts[1]) {
        if all_digits(dparts[0]) && dparts[0].len() <= 2 && all_digits(dparts[2]) && dparts[2].len() >= 4 {
            let d = dparts[0].parse::<u32>().ok()?;
            let y = dparts[2].parse::<i64>().ok()?;
            if d >= 1 && d <= days_in_month(y, m) {
                return Some((y, m, d));
            }
            return None;
        }
        if all_digits(dparts[0]) && dparts[0].len() >= 4 && all_digits(dparts[2]) && dparts[2].len() <= 2 {
            let y = dparts[0].parse::<i64>().ok()?;
            let d = dparts[2].parse::<u32>().ok()?;
            if d >= 1 && d <= days_in_month(y, m) {
                return Some((y, m, d));
            }
            return None;
        }
    } else if let Some(m) = parse_month_name(dparts[0]) {
        if all_digits(dparts[1]) && dparts[1].len() <= 2 && all_digits(dparts[2]) && dparts[2].len() >= 4 {
            let d = dparts[1].parse::<u32>().ok()?;
            let y = dparts[2].parse::<i64>().ok()?;
            if d >= 1 && d <= days_in_month(y, m) {
                return Some((y, m, d));
            }
            return None;
        }
    }
    None
}

struct ParsedNamedDate {
    y: i64,
    m: u32,
    d: u32,
    time: Option<(i64, i64, i64, u32)>,
    explicit_off: Option<i64>,
    next_idx: usize,
}

fn parse_year_tok(toks: &[String], k: usize) -> Option<i64> {
    let s = toks.get(k)?.trim_end_matches(',');
    if s.len() < 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if toks.get(k + 1).is_some_and(|nxt| is_rel_unit(nxt)) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// Parse English named-month date forms (with optional weekday prefix, time, TZ, and year):
/// - `Dec 23 2026`, `Dec 23, 2026`, `December 23 2026`, `Dec 23,2026`
/// - `23 Dec 2026`, `Wed, 23 Dec 2026 14:30:00 +0000`
/// - `Dec 23 14:30:00 2026`, `Wed Dec 23 14:30:00 2026`, `Wed Dec 23 14:30:00 UTC 2026`
/// - `Dec 23`, `23 Dec` (uses `default_year`, 00:00:00)
/// - `Wed, 23-Dec-2026`
/// Returns `Err(())` when a month+day form was recognized but has an invalid calendar day.
fn parse_named_date_toks(toks: &[String], start: usize, default_year: i64) -> Result<Option<ParsedNamedDate>, ()> {
    let mut i = start;
    if i < toks.len() && is_weekday_prefix(&toks[i]) {
        i += 1;
        if i < toks.len() {
            if let Some((y, m, d)) = parse_iso_date_tok(toks[i].trim_end_matches(',')) {
                return Ok(Some(ParsedNamedDate { y, m, d, time: None, explicit_off: None, next_idx: i + 1 }));
            }
        }
    }
    if i + 2 > toks.len() {
        return Ok(None);
    }
    let t0_raw = toks[i].as_str();
    let t1_raw = toks[i + 1].as_str();
    let t0 = t0_raw.trim_end_matches(',');
    let t1 = t1_raw.trim_end_matches(',');

    let (m, d, inline_year, mut k): (u32, u32, Option<i64>, usize) = if let Some(mo) = parse_month_name(t0) {
        if let Some((ds, ys)) = t1_raw.split_once(',') {
            if !ds.is_empty()
                && ds.bytes().all(|b| b.is_ascii_digit())
                && ys.len() >= 4
                && ys.bytes().all(|b| b.is_ascii_digit())
            {
                let d = ds.parse::<u32>().map_err(|_| ())?;
                let y = ys.parse::<i64>().map_err(|_| ())?;
                (mo, d, Some(y), i + 2)
            } else if !t1.is_empty() && t1.bytes().all(|b| b.is_ascii_digit()) {
                let d = t1.parse::<u32>().map_err(|_| ())?;
                (mo, d, None, i + 2)
            } else {
                return Ok(None);
            }
        } else if !t1.is_empty() && t1.bytes().all(|b| b.is_ascii_digit()) {
            let d = t1.parse::<u32>().map_err(|_| ())?;
            (mo, d, None, i + 2)
        } else {
            return Ok(None);
        }
    } else if let Some(mo) = parse_month_name(t1) {
        if !t0.is_empty() && t0.bytes().all(|b| b.is_ascii_digit()) {
            let d = t0.parse::<u32>().map_err(|_| ())?;
            (mo, d, None, i + 2)
        } else {
            return Ok(None);
        }
    } else {
        return Ok(None);
    };

    let mut y_opt = inline_year;
    let mut time_opt: Option<(i64, i64, i64, u32)> = None;
    let mut explicit_off: Option<i64> = None;

    if y_opt.is_none() {
        if let Some(yy) = parse_year_tok(toks, k) {
            y_opt = Some(yy);
            k += 1;
        } else if k < toks.len() {
            if let Some((hh, mi, sc, nss, eoff, used)) = parse_time_toks(toks, k) {
                time_opt = Some((hh, mi, sc, nss));
                explicit_off = eoff;
                k += used;
                if explicit_off.is_none() && k < toks.len() && !is_signed_rel_tok(toks, k) {
                    if let Some(eo) = parse_tz_offset_tok(&toks[k]) {
                        explicit_off = Some(eo);
                        k += 1;
                    }
                }
                if let Some(yy) = parse_year_tok(toks, k) {
                    y_opt = Some(yy);
                    k += 1;
                }
            }
        }
    }

    let y = y_opt.unwrap_or(default_year);
    if d < 1 || d > days_in_month(y, m) {
        return Err(());
    }
    Ok(Some(ParsedNamedDate { y, m, d, time: time_opt, explicit_off, next_idx: k }))
}

/// Parse `HH[:MM[:SS][.frac]][am|pm]` or `HH[:MM[:SS][.frac]] AM|PM` or 24-hour `HH:MM[:SS][.frac][Z|±HH[:]MM]`.
/// Returns `(h, min, sec, ns, explicit_tz_off, consumed_tokens)`.
fn parse_time_toks(toks: &[String], idx: usize) -> Option<(i64, i64, i64, u32, Option<i64>, usize)> {
    let tok = toks.get(idx)?.as_str();
    let parse_ampm_word = |s: &str| -> Option<bool> {
        if s.eq_ignore_ascii_case("am") || s.eq_ignore_ascii_case("a.m.") {
            Some(false)
        } else if s.eq_ignore_ascii_case("pm") || s.eq_ignore_ascii_case("p.m.") {
            Some(true)
        } else {
            None
        }
    };
    let adjust_12h = |h: i64, is_pm: bool| -> Option<i64> {
        if !(1..=12).contains(&h) {
            return None;
        }
        Some(match (h, is_pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, true) => h + 12,
            (h, false) => h,
        })
    };
    // Case 1: attached suffix `3pm`, `12am`, `3:15pm`, `3:15:30pm`
    // Check raw bytes first so multi-byte UTF-8 tokens (e.g. `2024年`) never panic on char boundary.
    let tb = tok.as_bytes();
    let attached_ampm = if tb.len() > 2 && tb[tb.len() - 2..].eq_ignore_ascii_case(b"am") {
        Some((&tok[..tok.len() - 2], false))
    } else if tb.len() > 2 && tb[tb.len() - 2..].eq_ignore_ascii_case(b"pm") {
        Some((&tok[..tok.len() - 2], true))
    } else {
        None
    };
    if let Some((base, is_pm)) = attached_ampm {
        if base.contains(':') {
            let (h, min, sec, ns, eoff) = parse_time_tok(base)?;
            if eoff.is_some() {
                return None;
            }
            return Some((adjust_12h(h, is_pm)?, min, sec, ns, None, 1));
        } else if !base.is_empty() && base.bytes().all(|b| b.is_ascii_digit()) {
            let h: i64 = base.parse().ok()?;
            return Some((adjust_12h(h, is_pm)?, 0, 0, 0, None, 1));
        }
    }
    // Case 2: separate `AM`/`PM` token (`3 pm`, `3:15 PM`, `3:15:30 PM`)
    if let Some(is_pm) = toks.get(idx + 1).and_then(|n| parse_ampm_word(n)) {
        if tok.contains(':') {
            let (h, min, sec, ns, eoff) = parse_time_tok(tok)?;
            if eoff.is_none() {
                return Some((adjust_12h(h, is_pm)?, min, sec, ns, None, 2));
            }
        } else if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) {
            let h: i64 = tok.parse().ok()?;
            return Some((adjust_12h(h, is_pm)?, 0, 0, 0, None, 2));
        }
    }
    // Case 3: standard 24-hour `HH:MM[:SS][.frac][Z|±HH[:]MM]`
    parse_time_tok(tok).map(|(h, m, s, ns, eo)| (h, m, s, ns, eo, 1))
}

/// Parse HH:MM[:SS][.frac][Z|±HH[:]MM] -> (h, min, sec, ns, explicit_tz_off)
fn parse_time_tok(tok: &str) -> Option<(i64, i64, i64, u32, Option<i64>)> {
    if !tok.contains(':') {
        return None;
    }
    let mut t = tok;
    let mut explicit_off: Option<i64> = None;
    if let Some(r) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        explicit_off = Some(0);
        t = r;
    } else if let Some(idx) = t.rfind(['+', '-']) {
        if idx >= 4 {
            let tz_s = &t[idx..];
            let sign = if tz_s.starts_with('+') { 1i64 } else { -1 };
            let z = tz_s[1..].replace(':', "");
            if z.len() >= 2 && z.bytes().all(|b| b.is_ascii_digit()) {
                let zh = z[..2].parse::<i64>().ok()?;
                let zm = if z.len() >= 4 { z[2..4].parse::<i64>().ok()? } else { 0 };
                explicit_off = Some(sign * (zh * 3600 + zm * 60));
                t = &t[..idx];
            }
        }
    }
    let tparts: Vec<&str> = t.split(':').collect();
    if !(tparts.len() == 2 || tparts.len() == 3) {
        return None;
    }
    let h: i64 = tparts[0].parse().ok()?;
    let min: i64 = tparts[1].parse().ok()?;
    let mut sec: i64 = 0;
    let mut ns: u32 = 0;
    if tparts.len() == 3 {
        if let Some((ss, fs)) = tparts[2].split_once('.') {
            sec = ss.parse().ok()?;
            if !fs.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut f = fs.chars().take(9).collect::<String>();
            while f.len() < 9 { f.push('0'); }
            ns = f.parse().ok()?;
        } else {
            sec = tparts[2].parse().ok()?;
        }
    }
    if !(0..=23).contains(&h) || !(0..=59).contains(&min) || !(0..=59).contains(&sec) {
        return None;
    }
    Some((h, min, sec, ns, explicit_off))
}

fn parse_tz_offset_tok(tok: &str) -> Option<i64> {
    let up = tok.to_ascii_uppercase();
    match up.as_str() {
        "UTC" | "GMT" | "Z" => return Some(0),
        "EST" => return Some(-5 * 3600),
        "EDT" => return Some(-4 * 3600),
        "CST" => return Some(-6 * 3600),
        "CDT" => return Some(-5 * 3600),
        "MST" => return Some(-7 * 3600),
        "MDT" => return Some(-6 * 3600),
        "PST" => return Some(-8 * 3600),
        "PDT" => return Some(-7 * 3600),
        "AKST" => return Some(-9 * 3600),
        "AKDT" => return Some(-8 * 3600),
        "HST" => return Some(-10 * 3600),
        "CET" | "BST" | "WEST" | "WAT" => return Some(3600),
        "CEST" | "EET" | "SAST" => return Some(2 * 3600),
        "EEST" | "MSK" => return Some(3 * 3600),
        "IST" => return Some(5 * 3600 + 1800),
        "HKT" | "SGT" => return Some(8 * 3600),
        "JST" | "KST" => return Some(9 * 3600),
        "AEST" => return Some(10 * 3600),
        "AEDT" => return Some(11 * 3600),
        "NZST" => return Some(12 * 3600),
        "NZDT" => return Some(13 * 3600),
        _ => {}
    }
    let off_tok = up
        .strip_prefix("UTC")
        .or_else(|| up.strip_prefix("GMT"))
        .filter(|r| r.starts_with('+') || r.starts_with('-'))
        .unwrap_or(tok);
    let b = off_tok.as_bytes();
    if b.len() >= 3 && (b[0] == b'+' || b[0] == b'-') {
        let sign = if b[0] == b'+' { 1i64 } else { -1 };
        let z = off_tok[1..].replace(':', "");
        if (z.len() == 2 || z.len() == 4) && z.bytes().all(|c| c.is_ascii_digit()) {
            let zh = z[..2].parse::<i64>().ok()?;
            let zm = if z.len() == 4 { z[2..4].parse::<i64>().ok()? } else { 0 };
            if zh <= 23 && zm <= 59 {
                return Some(sign * (zh * 3600 + zm * 60));
            }
        }
    }
    None
}

/// Tokenize date spec by whitespace, splitting ONLY a leading ISO `YYYY-MM-DD[Tt]HH:...` at `T`/`t`.
fn tokenize_date_spec(spec: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (idx, raw) in spec.split_whitespace().enumerate() {
        if idx == 0 {
            if let Some(tpos) = raw.find(['T', 't']) {
                let left = &raw[..tpos];
                let right = &raw[tpos + 1..];
                if parse_iso_date_tok(left).is_some() && !right.is_empty() && right.as_bytes()[0].is_ascii_digit() {
                    out.push(left.to_string());
                    out.push(right.to_string());
                    continue;
                }
            }
        }
        out.push(raw.to_string());
    }
    out
}

/// Parse common `date -d` / `touch -d` specifications -> (unix_secs, nanos).
/// Uses calendar-accurate month/year arithmetic (overflowing day like GNU `mktime`) and rejects
/// unrecognized trailing words instead of silently ignoring them.
#[inline(never)]
pub(crate) fn parse_date_with_tz(spec: &str, tz_fixed: Option<i64>, tz_env: Option<&str>, utc: bool) -> Result<(i64, u32), String> {
    parse_date_with_base(spec, tz_fixed, tz_env, utc, None)
}

#[inline(never)]
pub(crate) fn parse_date_with_base(spec: &str, tz_fixed: Option<i64>, tz_env: Option<&str>, utc: bool, base: Option<(i64, u32)>) -> Result<(i64, u32), String> {
    let resolve_off = |t: i64| -> i64 {
        match tz_fixed {
            Some(off) => off,
            None => resolve_tz_at(tz_env, utc, t).0,
        }
    };
    let (now_s, now_n) = match base {
        Some(pair) => pair,
        None => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            (now.as_secs() as i64, now.subsec_nanos())
        }
    };
    let init_off = resolve_off(now_s);

    let s = spec.trim();
    if s.is_empty() {
        let local_days = (now_s + init_off).div_euclid(86400);
        let wall = local_days * 86400;
        let off1 = resolve_off(wall - init_off);
        let off = resolve_off(wall - off1);
        return Ok((wall - off, 0));
    }

    let bad_date = || format!("invalid date '{}'", spec);
    if let Some(rest) = s.strip_prefix('@') {
        if let Some((sec_s, frac_s)) = rest.split_once('.').or_else(|| rest.split_once(',')) {
            let is_neg = sec_s.starts_with('-');
            let sec: i64 = if sec_s == "-" && !frac_s.is_empty() {
                0
            } else {
                sec_s.parse().map_err(|_| bad_date())?
            };
            if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad_date());
            }
            let mut f = frac_s.chars().take(9).collect::<String>();
            while f.len() < 9 { f.push('0'); }
            let ns: u32 = f.parse().unwrap_or(0);
            let extra_nz = frac_s.len() > 9 && frac_s.as_bytes()[9..].iter().any(|&b| b != b'0');
            if is_neg && (ns > 0 || extra_nz) {
                let adj_ns = ns + u32::from(extra_nz);
                return Ok((sec - 1, 1_000_000_000 - adj_ns));
            }
            return Ok((sec, ns));
        }
        let sec: i64 = rest.parse().map_err(|_| bad_date())?;
        return Ok((sec, 0));
    }

    let toks = tokenize_date_spec(s);
    if toks.is_empty() {
        return Err(bad_date());
    }

    // Current local civil date/time (base for relative-only specs)
    let now_local = now_s + init_off;
    let now_days = now_local.div_euclid(86400);
    let now_rem = now_local.rem_euclid(86400);
    let (now_y, now_m, now_d) = civil_from_days(now_days);
    let now_h = now_rem / 3600;
    let now_min = (now_rem % 3600) / 60;
    let now_sec = now_rem % 60;

    let mut y = now_y;
    let mut m = now_m as i64;
    let mut d = now_d as i64;
    let mut h = now_h;
    let mut min = now_min;
    let mut sec = now_sec;
    let mut ns = now_n;
    let mut explicit_off: Option<i64> = None;
    let mut has_base_date = false;
    let mut has_base_time = false;
    let mut idx = 0usize;

    // 0. Optional leading timezone token (e.g. `UTC 2024-01-01`, `GMT 12:00:00`)
    if toks.len() >= 2
        && parse_iso_date_tok(&toks[0]).is_none()
        && parse_time_toks(&toks, 0).is_none()
        && !is_signed_rel_tok(&toks, 0)
    {
        if let Some(eo) = parse_tz_offset_tok(&toks[0]) {
            explicit_off = Some(eo);
            idx = 1;
        }
    }

    // 1. Optional leading explicit ISO / named / RFC-2822 date / time / keyword
    if idx < toks.len() {
        let parsed_base = if let Some((yy, mm, dd)) = parse_iso_date_tok(&toks[idx]) {
            Some(ParsedNamedDate { y: yy, m: mm, d: dd, time: None, explicit_off: None, next_idx: idx + 1 })
        } else {
            parse_named_date_toks(&toks, idx, now_y).map_err(|_| bad_date())?
        };
        if let Some(pb) = parsed_base {
            y = pb.y;
            m = pb.m as i64;
            d = pb.d as i64;
            if let Some((hh, mi, sc, nss)) = pb.time {
                h = hh;
                min = mi;
                sec = sc;
                ns = nss;
                has_base_time = true;
            } else {
                h = 0;
                min = 0;
                sec = 0;
                ns = 0;
            }
            if let Some(eo) = pb.explicit_off {
                explicit_off = Some(eo);
            }
            has_base_date = true;
            idx = pb.next_idx;
            if !has_base_time && idx < toks.len() {
                if let Some((hh, mi, sc, nss, eoff, used)) = parse_time_toks(&toks, idx) {
                    h = hh;
                    min = mi;
                    sec = sc;
                    ns = nss;
                    if let Some(eo) = eoff { explicit_off = Some(eo); }
                    has_base_time = true;
                    idx += used;
                }
            }
            if explicit_off.is_none() && idx < toks.len() && !is_signed_rel_tok(&toks, idx) {
                if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                    explicit_off = Some(eo);
                    idx += 1;
                }
            }
        } else if let Some((hh, mi, sc, nss, eoff, used)) = parse_time_toks(&toks, idx) {
            h = hh;
            min = mi;
            sec = sc;
            ns = nss;
            if let Some(eo) = eoff { explicit_off = Some(eo); }
            has_base_time = true;
            idx += used;
            if idx < toks.len() && !is_signed_rel_tok(&toks, idx) {
                if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                    explicit_off = Some(eo);
                    idx += 1;
                }
            }
        } else {
            match toks[idx].to_ascii_lowercase().as_str() {
                "now" | "today" => { idx += 1; }
                "yesterday" => { d -= 1; idx += 1; }
                "tomorrow" => { d += 1; idx += 1; }
                _ => {}
            }
        }
    }

    // Calendar adjustments accumulated from remaining tokens
    let mut add_years: i64 = 0;
    let mut add_months: i64 = 0;
    let mut add_days: i64 = 0;
    let mut add_secs: i64 = 0;
    let mut target_wd: Option<(i32, u32)> = None; // (dir: +1 next, -1 last, 0 this; weekday)

    let apply_unit = |n: i64, unit_raw: &str, add_y: &mut i64, add_m: &mut i64, add_d: &mut i64, add_s: &mut i64| -> bool {
        let u = unit_raw.to_ascii_lowercase();
        let u = u.trim_end_matches('s');
        match u {
            "sec" | "second" => *add_s += n,
            "min" | "minute" => *add_s += n * 60,
            "hour" => *add_s += n * 3600,
            "day" => *add_d += n,
            "week" => *add_d += n * 7,
            "fortnight" => *add_d += n * 14,
            "month" => *add_m += n,
            "year" => *add_y += n,
            _ => return false,
        }
        true
    };

    while idx < toks.len() {
        let low = toks[idx].to_ascii_lowercase();
        // Time or TZ token appearing after a base keyword
        if !has_base_time {
            if let Some((hh, mi, sc, nss, eoff, used)) = parse_time_toks(&toks, idx) {
                h = hh; min = mi; sec = sc; ns = nss;
                if let Some(eo) = eoff { explicit_off = Some(eo); }
                has_base_time = true;
                idx += used;
                continue;
            }
        }
        if !is_signed_rel_tok(&toks, idx) {
            if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                explicit_off = Some(eo);
                idx += 1;
                continue;
            }
        }
        if matches!(low.as_str(), "yesterday" | "tomorrow" | "today" | "now") {
            match low.as_str() {
                "yesterday" => add_days -= 1,
                "tomorrow" => add_days += 1,
                _ => {}
            }
            idx += 1;
            continue;
        }
        // `next|last|this <unit|weekday>`
        if matches!(low.as_str(), "next" | "last" | "this") && idx + 1 < toks.len() {
            let dir = match low.as_str() {
                "next" => 1i64,
                "last" => -1i64,
                _ => 0i64,
            };
            let nxt = toks[idx + 1].to_ascii_lowercase();
            if let Some(wd) = parse_weekday_name(&nxt) {
                target_wd = Some((dir as i32, wd));
                if !has_base_time && !has_base_date {
                    h = 0; min = 0; sec = 0; ns = 0;
                }
                idx += 2;
                continue;
            }
            if apply_unit(dir, &nxt, &mut add_years, &mut add_months, &mut add_days, &mut add_secs) {
                idx += 2;
                continue;
            }
            return Err(bad_date());
        }
        // Standalone weekday name (e.g. "monday")
        if let Some(wd) = parse_weekday_name(&low) {
            target_wd = Some((0, wd));
            if !has_base_time && !has_base_date {
                h = 0; min = 0; sec = 0; ns = 0;
            }
            idx += 1;
            continue;
        }
        // `[+|-] N unit [ago]` (supports space between sign and N, e.g. `+ 1 week`)
        let (sign, num_idx) = if low == "+" && idx + 1 < toks.len() {
            (1i64, idx + 1)
        } else if low == "-" && idx + 1 < toks.len() {
            (-1i64, idx + 1)
        } else {
            (1i64, idx)
        };
        if let Ok(raw_n) = toks[num_idx].parse::<i64>() {
            if num_idx + 1 < toks.len() {
                let mut n = sign * raw_n;
                let unit_tok = &toks[num_idx + 1];
                let mut consumed = num_idx + 2;
                if consumed < toks.len() && toks[consumed].eq_ignore_ascii_case("ago") {
                    n = -n;
                    consumed += 1;
                }
                if apply_unit(n, unit_tok, &mut add_years, &mut add_months, &mut add_days, &mut add_secs) {
                    idx = consumed;
                    continue;
                }
            }
        }
        // Anything unrecognized is an error (never silently discard!)
        return Err(bad_date());
    }

    let resolve_wall = |wall: i64| -> Option<i64> {
        let o_guess = resolve_off(wall - init_off);
        let o_before = resolve_off(wall - o_guess - 43200);
        let o_after = resolve_off(wall - o_guess + 43200);
        for cand_off in [o_before, o_guess, o_after] {
            let t = wall - cand_off;
            if resolve_off(t) == cand_off {
                return Some(t);
            }
        }
        None
    };

    // GNU parse-datetime validates an explicit local base date/time before applying relative shifts
    // (e.g., `TZ=America/New_York 2024-03-10 02:30:00 tomorrow` must still reject the DST gap).
    if has_base_date && explicit_off.is_none() && (add_years != 0 || add_months != 0 || add_days != 0) {
        let orig_wall = days_from_civil(y, m as u32, d as u32) * 86400 + h * 3600 + min * 60 + sec;
        resolve_wall(orig_wall).ok_or_else(bad_date)?;
    }

    // Apply calendar years & months first (GNU mktime semantics: day overflows into following month)
    let total_months = (y + add_years) * 12 + (m - 1) + add_months;
    let final_y = total_months.div_euclid(12);
    let final_m = (total_months.rem_euclid(12) + 1) as u32;
    let mut days = days_from_civil(final_y, final_m, 1) + (d - 1) + add_days;

    // GNU parse-datetime only applies a weekday adjustment when no explicit calendar date was given.
    if !has_base_date {
        if let Some((dir, wd)) = target_wd {
            let cur_wd = weekday_sun0(days);
            let delta = if dir < 0 {
                let back = ((cur_wd as i64) - (wd as i64)).rem_euclid(7);
                if back == 0 { -7 } else { -back }
            } else {
                let fwd = ((wd as i64) - (cur_wd as i64)).rem_euclid(7);
                if dir > 0 && fwd == 0 { 7 } else { fwd }
            };
            days += delta;
        }
    }

    let base_wall = days * 86400 + h * 3600 + min * 60 + sec;
    let base_epoch = if let Some(eo) = explicit_off {
        if !has_base_date && !has_base_time && target_wd.is_none() && add_years == 0 && add_months == 0 {
            let target_s = now_s + add_days * 86400;
            let target_off = resolve_off(target_s);
            target_s + target_off - eo
        } else {
            base_wall - eo
        }
    } else if !has_base_date && !has_base_time && target_wd.is_none() {
        base_wall - init_off
    } else {
        resolve_wall(base_wall).ok_or_else(bad_date)?
    };
    Ok((base_epoch + add_secs, ns))
}

#[inline(never)]
fn push_date_num(out: &mut String, val: i64, def_width: usize, explicit_width: Option<usize>, pad: Option<char>, default_pad: char) {
    use std::fmt::Write;
    let width = explicit_width.unwrap_or(def_width);
    let p = match pad {
        Some('-') => None,
        Some('_') => Some(' '),
        Some('0') => Some('0'),
        _ => Some(default_pad),
    };
    let _ = match p {
        None => write!(out, "{}", val),
        Some('0') => write!(out, "{:0width$}", val, width = width),
        Some(_) => write!(out, "{:width$}", val, width = width),
    };
}

pub(crate) fn format_date(fmt: &str, unix_secs: i64, nanos: u32, off: i64, tz_name: &str) -> String {
    const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const DAYS_LONG: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MON_SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const MON_LONG: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

    let local = unix_secs + off;
    let days = local.div_euclid(86400);
    let rem = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let hour = (rem / 3600) as u32;
    let min = ((rem % 3600) / 60) as u32;
    let sec = (rem % 60) as u32;
    let wday = weekday_sun0(days);
    let doy = day_of_year(y, m, d);
    let mon0 = (wday + 6) % 7;
    let thu_days = days + (3 - mon0 as i64);
    let (iso_y, iso_m, iso_d) = civil_from_days(thu_days);
    let iso_week = (day_of_year(iso_y, iso_m, iso_d) - 1) / 7 + 1;

    let mut out = String::with_capacity(fmt.len() + 16);
    let cs: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '%' || i + 1 >= cs.len() {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        let spec_start = i;
        i += 1;
        let mut pad: Option<char> = None;
        let mut upper = false;
        let mut swap_case = false;
        while i < cs.len() && matches!(cs[i], '-' | '_' | '0' | '^' | '#') {
            match cs[i] {
                '^' => upper = true,
                '#' => swap_case = true,
                c => pad = Some(c),
            }
            i += 1;
        }
        let push_case = |out: &mut String, s: &str, up: bool, sw: bool| {
            if up {
                out.push_str(&s.to_ascii_uppercase());
            } else if sw {
                for ch in s.chars() {
                    if ch.is_ascii_uppercase() {
                        out.push(ch.to_ascii_lowercase());
                    } else if ch.is_ascii_lowercase() {
                        out.push(ch.to_ascii_uppercase());
                    } else {
                        out.push(ch);
                    }
                }
            } else {
                out.push_str(s);
            }
        };
        let mut explicit_width: Option<usize> = None;
        if i < cs.len() && cs[i].is_ascii_digit() {
            let mut w = 0usize;
            while i < cs.len() && cs[i].is_ascii_digit() {
                w = w.saturating_mul(10).saturating_add((cs[i] as u8 - b'0') as usize);
                i += 1;
            }
            explicit_width = Some(w.min(1024));
        }
        if i >= cs.len() {
            for &ch in &cs[spec_start..] {
                out.push(ch);
            }
            break;
        }
        match cs[i] {
            '%' => out.push('%'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'Y' => push_date_num(&mut out, y, 4, explicit_width, pad, '0'),
            'y' => push_date_num(&mut out, y.rem_euclid(100), 2, explicit_width, pad, '0'),
            'G' => push_date_num(&mut out, iso_y, 4, explicit_width, pad, '0'),
            'g' => push_date_num(&mut out, iso_y.rem_euclid(100), 2, explicit_width, pad, '0'),
            'C' => push_date_num(&mut out, y.div_euclid(100), 2, explicit_width, pad, '0'),
            'm' => push_date_num(&mut out, m as i64, 2, explicit_width, pad, '0'),
            'd' => push_date_num(&mut out, d as i64, 2, explicit_width, pad, '0'),
            'e' => push_date_num(&mut out, d as i64, 2, explicit_width, pad, ' '),
            'H' => push_date_num(&mut out, hour as i64, 2, explicit_width, pad, '0'),
            'k' => push_date_num(&mut out, hour as i64, 2, explicit_width, pad, ' '),
            'I' => {
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                push_date_num(&mut out, h12 as i64, 2, explicit_width, pad, '0');
            }
            'l' => {
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                push_date_num(&mut out, h12 as i64, 2, explicit_width, pad, ' ');
            }
            'M' => push_date_num(&mut out, min as i64, 2, explicit_width, pad, '0'),
            'S' => push_date_num(&mut out, sec as i64, 2, explicit_width, pad, '0'),
            'N' => {
                let mut full = String::with_capacity(9);
                push_date_num(&mut full, nanos as i64, 9, None, None, '0');
                match explicit_width {
                    Some(w) if w > 0 && w < 9 => out.push_str(&full[..w]),
                    Some(w) if w > 9 => {
                        out.push_str(&full);
                        for _ in 9..w { out.push('0'); }
                    }
                    _ => out.push_str(&full),
                }
            }
            's' => push_date_num(&mut out, unix_secs, 1, explicit_width, pad, if explicit_width.is_some() || pad.is_some() { '0' } else { '-' }),
            'p' => push_case(&mut out, if hour < 12 { "AM" } else { "PM" }, upper, swap_case),
            'P' => push_case(&mut out, if hour < 12 { "am" } else { "pm" }, upper, swap_case),
            'a' => push_case(&mut out, DAYS_SHORT[wday as usize], upper, swap_case),
            'A' => push_case(&mut out, DAYS_LONG[wday as usize], upper, swap_case),
            'b' | 'h' => push_case(&mut out, MON_SHORT[(m - 1) as usize], upper, swap_case),
            'B' => push_case(&mut out, MON_LONG[(m - 1) as usize], upper, swap_case),
            'q' => push_date_num(&mut out, ((m - 1) / 3 + 1) as i64, 1, explicit_width, pad, '0'),
            'w' => push_date_num(&mut out, wday as i64, 1, None, Some('-'), '0'),
            'u' => push_date_num(&mut out, (if wday == 0 { 7 } else { wday }) as i64, 1, None, Some('-'), '0'),
            'j' => push_date_num(&mut out, doy as i64, 3, explicit_width, pad, '0'),
            'F' => { use std::fmt::Write; let _ = write!(out, "{:04}-{:02}-{:02}", y, m, d); }
            'T' => { use std::fmt::Write; let _ = write!(out, "{:02}:{:02}:{:02}", hour, min, sec); }
            'R' => { use std::fmt::Write; let _ = write!(out, "{:02}:{:02}", hour, min); }
            'D' => { use std::fmt::Write; let _ = write!(out, "{:02}/{:02}/{:02}", m, d, y.rem_euclid(100)); }
            'r' => {
                use std::fmt::Write;
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                let _ = write!(out, "{:02}:{:02}:{:02} {}", h12, min, sec, if hour < 12 { "AM" } else { "PM" });
            }
            ':' => {
                use std::fmt::Write;
                let mut colons = 1usize;
                while i + colons < cs.len() && cs[i + colons] == ':' && colons < 3 {
                    colons += 1;
                }
                if i + colons < cs.len() && cs[i + colons] == 'z' {
                    let sign = if off >= 0 { '+' } else { '-' };
                    let a = off.unsigned_abs();
                    let hh = a / 3600;
                    let mm = (a % 3600) / 60;
                    let ss = a % 60;
                    match colons {
                        1 => { let _ = write!(out, "{}{:02}:{:02}", sign, hh, mm); }
                        2 => { let _ = write!(out, "{}{:02}:{:02}:{:02}", sign, hh, mm, ss); }
                        _ => {
                            if ss != 0 {
                                let _ = write!(out, "{}{:02}:{:02}:{:02}", sign, hh, mm, ss);
                            } else if mm != 0 {
                                let _ = write!(out, "{}{:02}:{:02}", sign, hh, mm);
                            } else {
                                let _ = write!(out, "{}{:02}", sign, hh);
                            }
                        }
                    }
                    i += colons;
                } else {
                    for &ch in &cs[spec_start..=i] {
                        out.push(ch);
                    }
                }
            }
            'z' => {
                use std::fmt::Write;
                let sign = if off >= 0 { '+' } else { '-' };
                let a = off.unsigned_abs();
                let _ = write!(out, "{}{:02}{:02}", sign, a / 3600, (a % 3600) / 60);
            }
            'Z' => push_case(&mut out, tz_name, upper, swap_case),
            'c' => {
                use std::fmt::Write;
                let _ = write!(
                    out,
                    "{} {} {:2} {:02}:{:02}:{:02} {:04}",
                    DAYS_SHORT[wday as usize], MON_SHORT[(m - 1) as usize], d, hour, min, sec, y
                );
            }
            'x' => { use std::fmt::Write; let _ = write!(out, "{:02}/{:02}/{:02}", m, d, y.rem_euclid(100)); }
            'X' => { use std::fmt::Write; let _ = write!(out, "{:02}:{:02}:{:02}", hour, min, sec); }
            'U' => {
                let wk = (doy - 1 + 7 - wday) / 7;
                push_date_num(&mut out, wk as i64, 2, explicit_width, pad, '0');
            }
            'W' => {
                let wk = (doy - 1 + 7 - mon0) / 7;
                push_date_num(&mut out, wk as i64, 2, explicit_width, pad, '0');
            }
            'V' => push_date_num(&mut out, iso_week as i64, 2, explicit_width, pad, '0'),
            _ => {
                for &ch in &cs[spec_start..=i] {
                    out.push(ch);
                }
            }
        }
        i += 1;
    }
    out
}

#[inline(never)]
pub fn date(args: &[String], io: &Io, cwd: &std::path::Path, tz_env: Option<&str>) -> i32 {
    let mut utc = false;
    let mut dspec: Option<String> = None;
    let mut rfile: Option<String> = None;
    let mut ffile: Option<String> = None;
    let mut fmt: Option<String> = None;
    let mut saw_pos_fmt = false;
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
            i += 1;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--utc" || a == "--universal" {
                utc = true;
            } else if a == "--date" {
                i += 1;
                match args.get(i) {
                    Some(s) => dspec = Some(s.clone()),
                    None => {
                        crate::applets::err_opt_arg(io, "date", a);
                        return 1;
                    }
                }
            } else if let Some(v) = a.strip_prefix("--date=") {
                dspec = Some(v.to_string());
            } else if a == "--file" {
                i += 1;
                match args.get(i) {
                    Some(s) => ffile = Some(s.clone()),
                    None => {
                        crate::applets::err_opt_arg(io, "date", a);
                        return 1;
                    }
                }
            } else if let Some(v) = a.strip_prefix("--file=") {
                ffile = Some(v.to_string());
            } else if a == "--reference" {
                i += 1;
                match args.get(i) {
                    Some(s) => rfile = Some(s.clone()),
                    None => {
                        crate::applets::err_opt_arg(io, "date", a);
                        return 1;
                    }
                }
            } else if let Some(v) = a.strip_prefix("--reference=") {
                rfile = Some(v.to_string());
            } else if a == "--rfc-email" || a == "--rfc-2822" {
                if fmt.is_some() {
                    io.err("date: multiple output formats specified\n");
                    return 1;
                }
                fmt = Some("%a, %d %b %Y %H:%M:%S %z".into());
            } else if a == "--rfc-3339" || a.starts_with("--rfc-3339=") {
                let v = if let Some(v) = a.strip_prefix("--rfc-3339=") {
                    v
                } else {
                    i += 1;
                    match args.get(i) {
                        Some(s) => s.as_str(),
                        None => {
                            crate::applets::err_opt_arg(io, "date", "--rfc-3339");
                            return 1;
                        }
                    }
                };
                if fmt.is_some() {
                    io.err("date: multiple output formats specified\n");
                    return 1;
                }
                fmt = Some(match v {
                    "date" => "%Y-%m-%d",
                    "seconds" => "%Y-%m-%d %H:%M:%S%:z",
                    "ns" => "%Y-%m-%d %H:%M:%S.%N%:z",
                    _ => {
                        crate::applets::err_arg_for(io, "date", &(v), "--rfc-3339");
                        return 1;
                    }
                }.into());
            } else if a == "--iso-8601" || a.starts_with("--iso-8601=") {
                if fmt.is_some() {
                    io.err("date: multiple output formats specified\n");
                    return 1;
                }
                let v = a.strip_prefix("--iso-8601=").unwrap_or("date");
                fmt = Some(match v {
                    "date" => "%Y-%m-%d",
                    "hours" => "%Y-%m-%dT%H%:z",
                    "minutes" => "%Y-%m-%dT%H:%M%:z",
                    "seconds" => "%Y-%m-%dT%H:%M:%S%:z",
                    "ns" => "%Y-%m-%dT%H:%M:%S,%N%:z",
                    _ => {
                        crate::applets::err_arg_for(io, "date", &(v), "--iso-8601");
                        return 1;
                    }
                }.into());
            } else if a == "--help" {
                io.out("Usage: date [-u] [-d STRING] [-f FILE] [-r FILE] [+FORMAT]\n");
                return 0;
            } else if a == "--version" {
                io.out("date (flash-sh)\n");
                return 0;
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'u' => utc = true,
                        'd' => {
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                dspec = Some(rest.to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => dspec = Some(s.clone()),
                                    None => {
                                        crate::applets::err_opt_arg(io, "date", "-d");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        'f' => {
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                ffile = Some(rest.to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => ffile = Some(s.clone()),
                                    None => {
                                        crate::applets::err_opt_arg(io, "date", "-f");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        'r' => {
                            let rest = chars.as_str();
                            if !rest.is_empty() {
                                rfile = Some(rest.to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => rfile = Some(s.clone()),
                                    None => {
                                        crate::applets::err_opt_arg(io, "date", "-r");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        'R' => {
                            if fmt.is_some() {
                                io.err("date: multiple output formats specified\n");
                                return 1;
                            }
                            fmt = Some("%a, %d %b %Y %H:%M:%S %z".into());
                        }
                        'I' => {
                            if fmt.is_some() {
                                io.err("date: multiple output formats specified\n");
                                return 1;
                            }
                            let rest = chars.as_str();
                            let v = if rest.is_empty() { "date" } else { rest };
                            fmt = Some(match v {
                                "date" => "%Y-%m-%d",
                                "hours" => "%Y-%m-%dT%H%:z",
                                "minutes" => "%Y-%m-%dT%H:%M%:z",
                                "seconds" => "%Y-%m-%dT%H:%M:%S%:z",
                                "ns" => "%Y-%m-%dT%H:%M:%S,%N%:z",
                                _ => {
                                    crate::applets::err_arg_for(io, "date", &(v), "--iso-8601");
                                    return 1;
                                }
                            }.into());
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt(io, "date", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "date", a);
                return 1;
            }
        } else if let Some(f) = a.strip_prefix('+') {
            if saw_pos_fmt {
                crate::applets::err_extra(io, "date", a);
                return 1;
            }
            if fmt.is_some() {
                io.err("date: multiple output formats specified\n");
                return 1;
            }
            saw_pos_fmt = true;
            fmt = Some(f.to_string());
        } else {
            io.errf(format_args!("date: invalid date '{}'\n", a));
            return 1;
        }
        i += 1;
    }

    if (dspec.is_some() as u8) + (rfile.is_some() as u8) + (ffile.is_some() as u8) > 1 {
        io.err("date: the options to specify dates for printing are mutually exclusive\n");
        return 1;
    }

    let now_dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let now_s = now_dur.as_secs() as i64;
    let now_ns = now_dur.subsec_nanos();
    let (_, _, tz_warn) = resolve_tz_at(tz_env, utc, now_s);
    if let Some(ref bad_tz) = tz_warn {
        io.errf(format_args!("date: warning: unknown timezone '{}', falling back to UTC\n", bad_tz));
    }
    let format_str = fmt.as_deref().unwrap_or("%a %b %e %H:%M:%S %Z %Y");
    if let Some(ref ff) = ffile {
        use std::io::{BufRead, Write};
        let owned_f;
        let in_f: &std::fs::File = if ff == "-" {
            match io.fds[0].as_deref() {
                Some(f) => f,
                None => return 1,
            }
        } else {
            match std::fs::File::open(path::resolve(cwd, ff)) {
                Ok(f) => {
                    owned_f = f;
                    &owned_f
                }
                Err(e) => {
                    crate::applets::err_io(io, "date", ff, &e);
                    return 1;
                }
            }
        };
        let Some(out_f) = io.fds[1].as_deref() else { return 1 };
        let mut rd = std::io::BufReader::new(in_f);
        let mut out = std::io::BufWriter::new(out_f);
        let mut line = Vec::new();
        let mut st = 0i32;
        loop {
            line.clear();
            match rd.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(line.last(), Some(b'\n' | b'\r')) {
                        line.pop();
                    }
                    let raw = match line.iter().position(|&b| b == 0) {
                        Some(z) => &line[..z],
                        None => &line[..],
                    };
                    let spec = String::from_utf8_lossy(raw);
                    match parse_date_with_base(&spec, None, tz_env, utc, Some((now_s, now_ns))) {
                        Ok((secs, nanos)) => {
                            let (off, tz_name, _) = resolve_tz_at(tz_env, utc, secs);
                            let mut s = format_date(format_str, secs, nanos, off, &tz_name);
                            s.push('\n');
                            if let Err(e) = out.write_all(s.as_bytes()) {
                                return if e.kind() == std::io::ErrorKind::BrokenPipe { 141 } else { 1 };
                            }
                        }
                        Err(e) => {
                            let _ = out.flush();
                            crate::applets::err_msg(io, "date", &e);
                            st = 1;
                        }
                    }
                }
                Err(e) => {
                    let _ = out.flush();
                    crate::applets::err_io(io, "date", ff, &e);
                    return 1;
                }
            }
        }
        return match out.flush() {
            Ok(()) => st,
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 141,
            Err(_) => 1,
        };
    }
    let (secs, nanos) = if let Some(ref rf) = rfile {
        let p = path::resolve(cwd, rf);
        match std::fs::metadata(&p).and_then(|m| m.modified()) {
            Ok(t) => match t.duration_since(UNIX_EPOCH) {
                Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
                Err(e) => {
                    let d = e.duration();
                    let s = d.as_secs() as i64;
                    let sub = d.subsec_nanos();
                    if sub > 0 {
                        (-s - 1, 1_000_000_000 - sub)
                    } else {
                        (-s, 0)
                    }
                }
            },
            Err(e) => {
                crate::applets::err_io(io, "date", &(rf), &e);
                return 1;
            }
        }
    } else if let Some(ref sp) = dspec {
        match parse_date_with_tz(sp, None, tz_env, utc) {
            Ok(pair) => pair,
            Err(e) => {
                crate::applets::err_msg(io, "date", &(e));
                return 1;
            }
        }
    } else {
        (now_s, now_ns)
    };
    let (off, tz_name, _) = resolve_tz_at(tz_env, utc, secs);

    let mut s = format_date(format_str, secs, nanos, off, &tz_name);
    s.push('\n');
    if io.out(&s) { 0 } else { 141 }
}

// ========================================================================= sleep

fn parse_sleep_arg(a: &str) -> Option<f64> {
    let t = a.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if t.is_empty() {
        return None;
    }
    let unit_mult = |u: &str| -> Option<f64> {
        match u {
            "" | "s" => Some(1.0),
            "m" => Some(60.0),
            "h" => Some(3600.0),
            "d" => Some(86400.0),
            _ => None,
        }
    };
    let (v, mult) = if let Some((hv, used)) = crate::builtins::parse_hex_float_prefix(t) {
        (hv, unit_mult(&t[used..])?)
    } else {
        let (num_s, mult) = match t.as_bytes().last().copied() {
            Some(b's') if !t.eq_ignore_ascii_case("inf") => (&t[..t.len() - 1], 1.0),
            Some(b'm') => (&t[..t.len() - 1], 60.0),
            Some(b'h') => (&t[..t.len() - 1], 3600.0),
            Some(b'd') => (&t[..t.len() - 1], 86400.0),
            _ => (t, 1.0),
        };
        if num_s.is_empty() || num_s.as_bytes().last().is_some_and(|b| b.is_ascii_whitespace()) {
            return None;
        }
        (num_s.parse::<f64>().ok()?, mult)
    };
    if v.is_nan() || v < 0.0 {
        return None;
    }
    Some(v * mult)
}

#[inline(never)]
pub fn sleep_cmd(args: &[String], io: &Io) -> i32 {
    if args.is_empty() {
        io.err("sleep: missing operand\n");
        return 1;
    }
    let mut end_opts = false;
    let mut operands = Vec::new();
    for a in args {
        if !end_opts && a == "--" {
            end_opts = true;
        } else if !end_opts && a.starts_with('-') && a.len() > 1 {
            if a == "--help" {
                io.out("Usage: sleep NUMBER[SUFFIX]...\n");
                return 0;
            }
            if a == "--version" {
                io.out(concat!("sleep (flash-sh) ", env!("CARGO_PKG_VERSION"), "\n"));
                return 0;
            }
            if a.starts_with("--") {
                crate::applets::err_unrec_opt(io, "sleep", a);
            } else {
                crate::applets::err_invalid_opt(io, "sleep", a[1..].chars().next().unwrap_or('-'));
            }
            return 1;
        } else {
            operands.push(a.as_str());
        }
    }
    let mut total = 0.0f64;
    let mut ok = true;
    for a in operands {
        match parse_sleep_arg(a) {
            Some(secs) => total += secs,
            None => {
                crate::applets::err_val(io, "sleep", "invalid time interval", &(a));
                ok = false;
            }
        }
    }
    if !ok {
        return 1;
    }
    if !total.is_finite() {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    if total > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(total));
    }
    0
}

// ========================================================================= printenv / env

fn printenv_common(args: &[String], io: &Io, env: Vec<(String, String)>) -> i32 {
    let mut nul = false;
    let mut names = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && a == "--null" {
            nul = true;
        } else if !done && a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            for c in a[1..].chars() {
                if c == '0' {
                    nul = true;
                } else {
                    crate::applets::err_invalid_opt(io, "printenv", c);
                    return 2;
                }
            }
        } else if !done && a.starts_with("--") {
            crate::applets::err_unrec_opt(io, "printenv", a);
            return 2;
        } else {
            // GNU printenv uses "+0" (never permutes options after first operand).
            done = true;
            names.push(a.as_str());
        }
    }
    let sep = if nul { "\0" } else { "\n" };
    if names.is_empty() {
        let mut out = String::new();
        for (k, v) in env {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
            out.push_str(sep);
        }
        return if io.out(&out) { 0 } else { 141 };
    }
    let mut st = 0;
    let mut out = String::new();
    for n in names {
        let hit = env.iter().find(|(k, _)| if path::IS_WIN { k.eq_ignore_ascii_case(n) } else { k == n });
        if let Some((_, v)) = hit {
            out.push_str(v);
            out.push_str(sep);
        } else {
            st = 1;
        }
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

pub fn printenv_inproc(args: &[String], io: &Io, env: Vec<(String, String)>) -> i32 {
    printenv_common(args, io, env)
}

pub fn printenv_main(args: &[String], io: &Io) -> i32 {
    printenv_common(args, io, std::env::vars().collect())
}

struct EnvSpec {
    ignore: bool,
    nul: bool,
    chdir: Option<String>,
    unsets: Vec<String>,
    sets: Vec<(String, String)>,
    cmd_args: Vec<String>,
}

/// Split a GNU `env -S` / `--split-string` argument into separate arguments.
fn split_env_string(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut sq = false;
    let mut dq = false;
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < cs.len() {
        let ch = cs[i];
        if sq {
            if ch == '\'' {
                sq = false;
                i += 1;
            } else if ch == '\\' && i + 1 < cs.len() && matches!(cs[i + 1], '\'' | '\\') {
                cur.push(cs[i + 1]);
                i += 2;
            } else {
                cur.push(ch);
                i += 1;
            }
            continue;
        }
        if !dq && ch.is_ascii_whitespace() {
            if in_word {
                out.push(std::mem::take(&mut cur));
                in_word = false;
            }
            i += 1;
            continue;
        }
        if !dq && !in_word && ch == '#' {
            break;
        }
        if !dq && ch == '\'' {
            sq = true;
            in_word = true;
            i += 1;
            continue;
        }
        if ch == '"' {
            dq = !dq;
            in_word = true;
            i += 1;
            continue;
        }
        if ch == '\\' {
            i += 1;
            let Some(&nx) = cs.get(i) else {
                return Err("invalid backslash at end of string in -S".into());
            };
            i += 1;
            match nx {
                'c' => break,
                '_' => {
                    cur.push(' ');
                    in_word = true;
                }
                'n' => { cur.push('\n'); in_word = true; }
                'r' => { cur.push('\r'); in_word = true; }
                't' => { cur.push('\t'); in_word = true; }
                'f' => { cur.push('\x0c'); in_word = true; }
                'v' => { cur.push('\x0b'); in_word = true; }
                '\\' | '\'' | '"' | '$' | '#' => {
                    cur.push(nx);
                    in_word = true;
                }
                _ => return Err(format!("invalid sequence '\\{}' in -S", nx)),
            }
            continue;
        }
        if ch == '$' {
            if cs.get(i + 1) == Some(&'{') {
                let start = i + 2;
                let mut end = start;
                while end < cs.len() && cs[end] != '}' {
                    end += 1;
                }
                if end >= cs.len() {
                    return Err("unterminated ${VARNAME} in -S".into());
                }
                let var: String = cs[start..end].iter().collect();
                let valid = !var.is_empty()
                    && (var.as_bytes()[0].is_ascii_alphabetic() || var.as_bytes()[0] == b'_')
                    && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !valid {
                    return Err(format!("only ${{VARNAME}} expansion is supported, error at: ${{{}}}", var));
                }
                if let Some(val) = lookup(&var) {
                    cur.push_str(&val);
                }
                in_word = true;
                i = end + 1;
                continue;
            }
            return Err("only ${VARNAME} expansion is supported".into());
        }
        cur.push(ch);
        in_word = true;
        i += 1;
    }
    if sq || dq {
        return Err("no terminating quote in -S string".into());
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

fn parse_env_args(args: &[String], io: &Io, lookup: &dyn Fn(&str) -> Option<String>) -> Result<EnvSpec, i32> {
    let mut spec = EnvSpec {
        ignore: false, nul: false, chdir: None,
        unsets: Vec::new(), sets: Vec::new(), cmd_args: Vec::new(),
    };
    let mut eff: Vec<String> = args.to_vec();
    let mut i = 0;
    let mut opts_done = false;
    while i < eff.len() {
        let a = eff[i].clone();
        if !opts_done && a == "--" {
            opts_done = true;
            i += 1;
            continue;
        }
        if !opts_done && a == "-" {
            spec.ignore = true;
            i += 1;
            continue;
        }
        if !opts_done && a.starts_with("--") {
            if a == "--ignore-environment" {
                spec.ignore = true;
            } else if a == "--null" {
                spec.nul = true;
            } else if a == "--unset" {
                i += 1;
                match eff.get(i) {
                    Some(u) => {
                        if u.is_empty() || u.contains('=') {
                            io.errf(format_args!("env: cannot unset '{}': Invalid argument\n", u));
                            return Err(125);
                        }
                        spec.unsets.push(u.clone());
                    }
                    None => {
                        io.err("env: option '--unset' requires an argument\n");
                        return Err(125);
                    }
                }
            } else if let Some(u) = a.strip_prefix("--unset=") {
                if u.is_empty() || u.contains('=') {
                    io.errf(format_args!("env: cannot unset '{}': Invalid argument\n", u));
                    return Err(125);
                }
                spec.unsets.push(u.to_string());
            } else if a == "--chdir" {
                i += 1;
                match eff.get(i) {
                    Some(d) => spec.chdir = Some(d.clone()),
                    None => {
                        io.err("env: option '--chdir' requires an argument\n");
                        return Err(125);
                    }
                }
            } else if let Some(d) = a.strip_prefix("--chdir=") {
                spec.chdir = Some(d.to_string());
            } else if a == "--split-string" {
                i += 1;
                let Some(s) = eff.get(i).cloned() else {
                    io.err("env: option '--split-string' requires an argument\n");
                    return Err(125);
                };
                match split_env_string(&s, lookup) {
                    Ok(toks) => { eff.splice(i + 1..i + 1, toks); }
                    Err(e) => { io.errf(format_args!("env: {}\n", e)); return Err(125); }
                }
            } else if let Some(s) = a.strip_prefix("--split-string=") {
                match split_env_string(s, lookup) {
                    Ok(toks) => { eff.splice(i + 1..i + 1, toks); }
                    Err(e) => { io.errf(format_args!("env: {}\n", e)); return Err(125); }
                }
            } else {
                crate::applets::err_unrec_opt(io, "env", &a);
                return Err(125);
            }
            i += 1;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            let mut chars = a[1..].chars();
            while let Some(c) = chars.next() {
                match c {
                    'i' => spec.ignore = true,
                    '0' => spec.nul = true,
                    'u' => {
                        let rest = chars.as_str();
                        let u = if !rest.is_empty() {
                            rest.to_string()
                        } else {
                            i += 1;
                            match eff.get(i) {
                                Some(u) => u.clone(),
                                None => {
                                    io.err("env: option requires an argument -- 'u'\n");
                                    return Err(125);
                                }
                            }
                        };
                        if u.is_empty() || u.contains('=') {
                            io.errf(format_args!("env: cannot unset '{}': Invalid argument\n", u));
                            return Err(125);
                        }
                        spec.unsets.push(u);
                        break;
                    }
                    'C' => {
                        let rest = chars.as_str();
                        if !rest.is_empty() {
                            spec.chdir = Some(rest.to_string());
                        } else {
                            i += 1;
                            match eff.get(i) {
                                Some(d) => spec.chdir = Some(d.clone()),
                                None => {
                                    io.err("env: option requires an argument -- 'C'\n");
                                    return Err(125);
                                }
                            }
                        }
                        break;
                    }
                    'S' => {
                        let rest = chars.as_str();
                        let s = if !rest.is_empty() {
                            rest.to_string()
                        } else {
                            i += 1;
                            match eff.get(i).cloned() {
                                Some(v) => v,
                                None => {
                                    io.err("env: option requires an argument -- 'S'\n");
                                    return Err(125);
                                }
                            }
                        };
                        match split_env_string(&s, lookup) {
                            Ok(toks) => { eff.splice(i + 1..i + 1, toks); }
                            Err(e) => { io.errf(format_args!("env: {}\n", e)); return Err(125); }
                        }
                        break;
                    }
                    _ => {
                        crate::applets::err_invalid_opt(io, "env", c);
                        return Err(125);
                    }
                }
            }
            i += 1;
            continue;
        }
        // Once an assignment is seen (or after `--`), no more options are parsed;
        // consecutive NAME=VAL entries still apply before the command.
        if let Some((k, v)) = a.split_once('=') {
            opts_done = true;
            spec.sets.push((k.to_string(), v.to_string()));
            i += 1;
            continue;
        }
        spec.cmd_args = eff[i..].to_vec();
        break;
    }
    if spec.nul && !spec.cmd_args.is_empty() {
        io.err("env: cannot specify --null (-0) with command\n");
        return Err(125);
    }
    if spec.chdir.is_some() && spec.cmd_args.is_empty() {
        io.err("env: must specify command with --chdir (-C)\n");
        return Err(125);
    }
    Ok(spec)
}

fn build_env_list(base: Vec<(String, String)>, unsets: &[String], sets: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut map = base;
    for u in unsets {
        map.retain(|(k, _)| if path::IS_WIN { !k.eq_ignore_ascii_case(u) } else { k != u });
    }
    for (k, v) in sets {
        if let Some(e) = map.iter_mut().find(|(ek, _)| if path::IS_WIN { ek.eq_ignore_ascii_case(&k) } else { ek == &k }) {
            e.1 = v;
        } else {
            map.push((k, v));
        }
    }
    map
}

fn emit_env_list(map: Vec<(String, String)>, nul: bool, io: &Io) -> i32 {
    let sep = if nul { "\0" } else { "\n" };
    let mut out = String::new();
    for (k, v) in map {
        out.push_str(&k);
        out.push('=');
        out.push_str(&v);
        out.push_str(sep);
    }
    if io.out(&out) { 0 } else { 141 }
}

pub fn env_inproc(args: &[String], io: &Io, env: Vec<(String, String)>) -> Option<i32> {
    let lookup = |k: &str| {
        env.iter()
            .find(|(ek, _)| if path::IS_WIN { ek.eq_ignore_ascii_case(k) } else { ek == k })
            .map(|(_, v)| v.clone())
    };
    let spec = match parse_env_args(args, io, &lookup) {
        Ok(s) => s,
        Err(c) => return Some(c),
    };
    if !spec.cmd_args.is_empty() {
        return None;
    }
    let base = if spec.ignore { Vec::new() } else { env };
    let map = build_env_list(base, &spec.unsets, spec.sets);
    Some(emit_env_list(map, spec.nul, io))
}

fn env_list_get<'a>(env_list: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env_list
        .iter()
        .rev()
        .find(|(k, _)| if path::IS_WIN { k.eq_ignore_ascii_case(key) } else { k == key })
        .map(|(_, v)| v.as_str())
}

fn env_allows_applet(prog: &str, env_list: &[(String, String)]) -> bool {
    if env_list_get(env_list, "FLASH_SH_NO_APPLETS").is_some() {
        return false;
    }
    if !crate::applets::has(prog) {
        return false;
    }
    if prog == "jq" {
        return env_list_get(env_list, "FLASH_SH_JQ") == Some("builtin");
    }
    !crate::applets::path_first(prog)
}

fn env_is_self_shell(prog: &str, env_list: &[(String, String)]) -> bool {
    if prog != "sh" && prog != "bash" {
        return false;
    }
    match env_list_get(env_list, "FLASH_SH_SELF_SH") {
        Some("0") => false,
        Some("1") => true,
        _ => path::IS_WIN,
    }
}

pub fn env_main(args: &[String], io: &Io) -> i32 {
    let lookup = |k: &str| std::env::var(k).ok();
    let spec = match parse_env_args(args, io, &lookup) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let base = if spec.ignore { Vec::new() } else { std::env::vars().collect() };
    let env_list = build_env_list(base, &spec.unsets, spec.sets);
    if spec.cmd_args.is_empty() {
        return emit_env_list(env_list, spec.nul, io);
    }
    let prog = &spec.cmd_args[0];
    let rest = &spec.cmd_args[1..];
    let cwd = if let Some(ref d) = spec.chdir {
        let p = path::resolve(&std::env::current_dir().unwrap_or_default(), d);
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => p,
            Ok(_) => {
                io.errf(format_args!("env: cannot change directory to '{}': Not a directory\n", d));
                return 125;
            }
            Err(e) => {
                io.errf(format_args!("env: cannot change directory to '{}': {}\n", d, crate::shell::io_err_text(&e)));
                return 125;
            }
        }
    } else {
        std::env::current_dir().unwrap_or_default()
    };

    // Apply env changes to a Command; resolve flash-sh applets, sh/bash self-shell, and Windows /bin/* fallbacks
    // using the effective child environment (`env_list`), not only inherited std::env.
    let eff_prog = crate::shell::win_unix_bin_cmd(prog)
        .filter(|_| !path::resolve(&cwd, prog).exists())
        .unwrap_or(prog.as_str());
    let no_pathconv = path::IS_WIN && path::is_no_pathconv(env_list_get(&env_list, "MSYS_NO_PATHCONV"));
    let arg_conv_excl = if path::IS_WIN { env_list_get(&env_list, "MSYS2_ARG_CONV_EXCL") } else { None };
    let is_applet = env_allows_applet(eff_prog, &env_list);
    let is_self_shell = !is_applet && env_is_self_shell(eff_prog, &env_list);
    let mut cmd = if is_applet {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flash-sh"));
        let mut c = std::process::Command::new(exe);
        c.arg(eff_prog).args(rest).env("FLASH_SH_APPLET", "1");
        c
    } else if is_self_shell {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flash-sh"));
        let mut c = std::process::Command::new(exe);
        c.args(rest);
        c
    } else {
        let mut c = std::process::Command::new(path::to_native(eff_prog));
        for a in rest {
            c.arg(path::convert_arg_with_env(a, no_pathconv, arg_conv_excl));
        }
        c
    };
    cmd.current_dir(&cwd);
    crate::umask::apply_to_command(&mut cmd);
    cmd.env_clear();
    let pass_encoded_env = is_applet || is_self_shell;
    for (k, v) in &env_list {
        if pass_encoded_env {
            cmd.env(k, v);
        } else if !crate::shell::has_raw_tunnel(v) {
            let val = path::convert_env_val_with_env(k, v, no_pathconv, arg_conv_excl);
            cmd.env(k, val);
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let dec = crate::shell::decode_raw_bytes(v);
                cmd.env(k, std::ffi::OsStr::from_bytes(&dec));
            }
            #[cfg(not(unix))]
            {
                let dec = crate::shell::decode_raw_bytes(v);
                if let Ok(s) = std::str::from_utf8(&dec) {
                    cmd.env(k, s);
                } else {
                    cmd.env(k, v);
                }
            }
        }
    }
    if is_applet {
        cmd.env("FLASH_SH_APPLET", "1");
        cmd.env_remove("FLASH_SH_ENCODED");
    } else if is_self_shell {
        cmd.env_remove("FLASH_SH_APPLET");
        cmd.env("FLASH_SH_ENCODED", "1");
        if path::IS_WIN && !env_list.iter().any(|(k, _)| k.eq_ignore_ascii_case("HOME")) {
            cmd.env("FLASH_SH_NO_HOME", "1");
        }
    } else {
        cmd.env_remove("FLASH_SH_APPLET");
        cmd.env_remove("FLASH_SH_ENCODED");
    }
    match crate::proc::status(&mut cmd) {
        Ok(s) => s.code().unwrap_or(1),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && !crate::applets::has(eff_prog)
                && !is_self_shell
                && matches!(eff_prog, "pwd" | "echo" | "printf" | "true" | "false" | "test" | "[") =>
        {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flash-sh"));
            let mut fb = std::process::Command::new(exe);
            fb.arg("-c").arg(format!("{} \"$@\"", eff_prog)).arg("_").args(rest);
            fb.current_dir(&cwd);
            crate::umask::apply_to_command(&mut fb);
            fb.env_clear();
            for (k, v) in &env_list {
                fb.env(k, v);
            }
            fb.env_remove("FLASH_SH_APPLET");
            fb.env("FLASH_SH_ENCODED", "1");
            if path::IS_WIN && !env_list.iter().any(|(k, _)| k.eq_ignore_ascii_case("HOME")) {
                fb.env("FLASH_SH_NO_HOME", "1");
            }
            match crate::proc::status(&mut fb) {
                Ok(s) => s.code().unwrap_or(1),
                Err(e2) => {
                    io.errf(format_args!("env: '{}': {}\n", prog, crate::shell::io_err_text(&e2)));
                    if e2.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
                }
            }
        }
        Err(e) => {
            io.errf(format_args!("env: '{}': {}\n", prog, crate::shell::io_err_text(&e)));
            if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
        }
    }
}

// ========================================================================= uname / whoami

#[inline(never)]
pub fn uname(args: &[String], io: &Io) -> i32 {
    let (mut s, mut n, mut r, mut v, mut m, mut p, mut hw, mut o) = (false, false, false, false, false, false, false, false);
    let mut any = false;
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
            continue;
        }
        if !done && a.starts_with('-') && a.len() > 1 {
            match a.as_str() {
                "--help" => {
                    io.out("Usage: uname [OPTION]...\nPrint certain system information.  With no OPTION, same as -s.\n");
                    return 0;
                }
                "--version" => {
                    io.out(concat!("uname (flash-sh) ", env!("CARGO_PKG_VERSION"), "\n"));
                    return 0;
                }
                "-a" | "--all" => { s = true; n = true; r = true; v = true; m = true; o = true; any = true; }
                "-s" | "--kernel-name" => { s = true; any = true; }
                "-n" | "--nodename" => { n = true; any = true; }
                "-r" | "--kernel-release" => { r = true; any = true; }
                "-v" | "--kernel-version" => { v = true; any = true; }
                "-m" | "--machine" => { m = true; any = true; }
                "-p" | "--processor" => { p = true; any = true; }
                "-i" | "--hardware-platform" => { hw = true; any = true; }
                "-o" | "--operating-system" => { o = true; any = true; }
                x if !x.starts_with("--") => {
                    for c in x[1..].chars() {
                        any = true;
                        match c {
                            'a' => { s = true; n = true; r = true; v = true; m = true; o = true; }
                            's' => s = true,
                            'n' => n = true,
                            'r' => r = true,
                            'v' => v = true,
                            'm' => m = true,
                            'p' => p = true,
                            'i' => hw = true,
                            'o' => o = true,
                            _ => {
                                crate::applets::err_invalid_opt(io, "uname", c);
                                return 1;
                            }
                        }
                    }
                }
                _ => {
                    crate::applets::err_unrec_opt(io, "uname", a);
                    return 1;
                }
            }
        } else {
            crate::applets::err_extra(io, "uname", &(a));
            return 1;
        }
    }
    if !any {
        s = true;
    }
    #[cfg(unix)]
    let (sysname, nodename, release, version, machine) = {
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut uts) } == 0 {
            let cs = |arr: &[libc::c_char]| -> String {
                unsafe { std::ffi::CStr::from_ptr(arr.as_ptr()) }.to_string_lossy().into_owned()
            };
            (cs(&uts.sysname), cs(&uts.nodename), cs(&uts.release), cs(&uts.version), cs(&uts.machine))
        } else {
            ("Linux".into(), "localhost".into(), "0.0".into(), "flash-sh".into(), std::env::consts::ARCH.into())
        }
    };
    #[cfg(not(unix))]
    let (sysname, nodename, release, version, machine) = (
        match std::env::consts::OS {
            "windows" => "Windows_NT",
            "linux" => "Linux",
            "macos" => "Darwin",
            "freebsd" => "FreeBSD",
            "openbsd" => "OpenBSD",
            "netbsd" => "NetBSD",
            other => other,
        }.to_string(),
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into()),
        if path::IS_WIN { "10.0" } else { "0.0" }.to_string(),
        if path::IS_WIN { "Windows" } else { "flash-sh" }.to_string(),
        std::env::consts::ARCH.to_string(),
    );
    let os = if path::IS_WIN { "Msys" } else if cfg!(target_os = "linux") { "GNU/Linux" } else { sysname.as_str() };
    let mut parts: Vec<&str> = Vec::new();
    if s { parts.push(&sysname); }
    if n { parts.push(&nodename); }
    if r { parts.push(&release); }
    if v { parts.push(&version); }
    if m { parts.push(&machine); }
    if p { parts.push("unknown"); }
    if hw { parts.push("unknown"); }
    if o { parts.push(os); }
    let out = format!("{}\n", parts.join(" "));
    if io.out(&out) { 0 } else { 141 }
}

#[inline(never)]
pub fn whoami(args: &[String], io: &Io) -> i32 {
    if let Some(a) = args.first() {
        if a == "--help" {
            io.out("Usage: whoami\n");
            return 0;
        }
        if a == "--version" {
            io.out("whoami (flash-sh)\n");
            return 0;
        }
        crate::applets::err_extra(io, "whoami", &(a));
        return 1;
    }
    let u = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".into());
    if io.outf(format_args!("{}\n", u)) { 0 } else { 141 }
}

#[cfg(test)]
mod env_flag_tests {
    use super::*;

    #[test]
    fn env_resolution_respects_effective_env_list() {
        // Setting FLASH_SH_NO_APPLETS in env_list disables applet dispatch
        let base = vec![("PATH".to_string(), "/usr/bin".to_string())];
        let with_no_app = build_env_list(base.clone(), &[], vec![("FLASH_SH_NO_APPLETS".into(), "1".into())]);
        assert!(env_allows_applet("cat", &base));
        assert!(!env_allows_applet("cat", &with_no_app));

        // Unsetting FLASH_SH_NO_APPLETS (via -u or -i) re-enables applet dispatch
        let unset_no_app = build_env_list(with_no_app, &["FLASH_SH_NO_APPLETS".into()], vec![]);
        assert!(env_allows_applet("cat", &unset_no_app));
        let cleared = build_env_list(vec![], &[], vec![]);
        assert!(env_allows_applet("cat", &cleared));

        // Setting / unsetting FLASH_SH_SELF_SH in env_list overrides inherited/default behavior
        let self_off = build_env_list(base.clone(), &[], vec![("FLASH_SH_SELF_SH".into(), "0".into())]);
        assert!(!env_is_self_shell("sh", &self_off));
        assert!(!env_is_self_shell("bash", &self_off));
        let self_on = build_env_list(self_off.clone(), &[], vec![("FLASH_SH_SELF_SH".into(), "1".into())]);
        assert!(env_is_self_shell("sh", &self_on));
        assert!(env_is_self_shell("bash", &self_on));
        let self_unset = build_env_list(self_off, &["FLASH_SH_SELF_SH".into()], vec![]);
        assert_eq!(env_is_self_shell("sh", &self_unset), path::IS_WIN);
        assert!(!env_is_self_shell("cat", &self_on));

        // jq respects FLASH_SH_JQ in env_list
        assert!(!env_allows_applet("jq", &base));
        let jq_builtin = build_env_list(base, &[], vec![("FLASH_SH_JQ".into(), "builtin".into())]);
        assert!(env_allows_applet("jq", &jq_builtin));
    }
}
