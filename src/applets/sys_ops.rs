//! Lean, zero-extra-dep system & time applets: `date`, `sleep`, `env`, `printenv`, `uname`, `whoami`.
//! Replaces `uu_date` (which pulled in `jiff` + `jiff-tzdb` + 19 `icu_*` crates + `parse_datetime`),
//! `uu_sleep`, `uu_env`, `uu_printenv`, `uu_uname`, `uu_whoami`.
use crate::path;
use crate::shell::{Io, Shell};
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
        let (o, n) = local_tz_offset();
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
pub(crate) fn local_tz_offset() -> (i64, String) {
    #[repr(C)]
    struct SystemTimeW {
        year: u16, month: u16, dow: u16, day: u16,
        hour: u16, minute: u16, second: u16, ms: u16,
    }
    #[repr(C)]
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
    }
    unsafe {
        let mut tzi: TzInfo = std::mem::zeroed();
        let kind = GetTimeZoneInformation(&mut tzi);
        let bias_min = match kind {
            2 => tzi.bias + tzi.dst_bias,
            1 => tzi.bias + tzi.std_bias,
            _ => tzi.bias,
        };
        // Windows bias is UTC = local + bias => offset east = -bias
        let east = -(bias_min as i64) * 60;
        let name = if east == 0 {
            "UTC".into()
        } else {
            let s = if east >= 0 { '+' } else { '-' };
            let a = east.unsigned_abs();
            format!("UTC{}{:02}{:02}", s, a / 3600, (a % 3600) / 60)
        };
        (east, name)
    }
}

#[cfg(not(windows))]
pub(crate) fn local_tz_offset() -> (i64, String) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let off = tm.tm_gmtoff as i64;
        let name = if !tm.tm_zone.is_null() {
            std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned()
        } else {
            "UTC".into()
        };
        (off, name)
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

fn parse_iso_date_tok(tok: &str) -> Option<(i64, u32, u32)> {
    let norm = tok.replace('/', "-");
    let dparts: Vec<&str> = norm.split('-').collect();
    if dparts.len() != 3 || dparts[0].len() < 4 || !dparts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let y = dparts[0].parse::<i64>().ok()?;
    let m = dparts[1].parse::<u32>().ok()?;
    let d = dparts[2].parse::<u32>().ok()?;
    if (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m) {
        Some((y, m, d))
    } else {
        None
    }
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
    if !(0..=23).contains(&h) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    Some((h, min, sec, ns, explicit_off))
}

fn parse_tz_offset_tok(tok: &str) -> Option<i64> {
    if tok.eq_ignore_ascii_case("UTC") || tok.eq_ignore_ascii_case("GMT") || tok == "Z" {
        return Some(0);
    }
    let b = tok.as_bytes();
    if b.len() >= 3 && (b[0] == b'+' || b[0] == b'-') {
        let sign = if b[0] == b'+' { 1i64 } else { -1 };
        let z = tok[1..].replace(':', "");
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
pub fn parse_date_string(spec: &str, tz_off: i64) -> Result<(i64, u32), String> {
    let s = spec.trim();
    if s.is_empty() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let local_days = (now.as_secs() as i64 + tz_off).div_euclid(86400);
        return Ok((local_days * 86400 - tz_off, 0));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let now_s = now.as_secs() as i64;
    let now_n = now.subsec_nanos();

    if let Some(rest) = s.strip_prefix('@') {
        if let Some((sec_s, frac_s)) = rest.split_once('.') {
            let sec: i64 = sec_s.parse().map_err(|_| format!("invalid date '{}'", spec))?;
            if !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid date '{}'", spec));
            }
            let mut f = frac_s.chars().take(9).collect::<String>();
            while f.len() < 9 { f.push('0'); }
            let ns: u32 = f.parse().unwrap_or(0);
            return Ok((sec, ns));
        }
        let sec: i64 = rest.parse().map_err(|_| format!("invalid date '{}'", spec))?;
        return Ok((sec, 0));
    }

    let toks = tokenize_date_spec(s);
    if toks.is_empty() {
        return Err(format!("invalid date '{}'", spec));
    }

    // Current local civil date/time (base for relative-only specs)
    let now_local = now_s + tz_off;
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
    let mut off = tz_off;
    let mut has_base_date = false;
    let mut has_base_time = false;
    let mut idx = 0usize;

    // 1. Optional leading explicit ISO date / time / keyword
    if let Some((yy, mm, dd)) = parse_iso_date_tok(&toks[0]) {
        y = yy;
        m = mm as i64;
        d = dd as i64;
        h = 0;
        min = 0;
        sec = 0;
        ns = 0;
        has_base_date = true;
        idx = 1;
        if idx < toks.len() {
            if let Some((hh, mi, sc, nss, eoff)) = parse_time_tok(&toks[idx]) {
                h = hh;
                min = mi;
                sec = sc;
                ns = nss;
                if let Some(eo) = eoff { off = eo; }
                has_base_time = true;
                idx += 1;
            }
        }
        if idx < toks.len() && !is_signed_rel_tok(&toks, idx) {
            if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                off = eo;
                idx += 1;
            }
        }
    } else if let Some((hh, mi, sc, nss, eoff)) = parse_time_tok(&toks[0]) {
        h = hh;
        min = mi;
        sec = sc;
        ns = nss;
        if let Some(eo) = eoff { off = eo; }
        has_base_time = true;
        idx = 1;
        if idx < toks.len() && !is_signed_rel_tok(&toks, idx) {
            if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                off = eo;
                idx += 1;
            }
        }
    } else {
        match toks[0].to_ascii_lowercase().as_str() {
            "now" | "today" => { idx = 1; }
            "yesterday" => { d -= 1; idx = 1; }
            "tomorrow" => { d += 1; idx = 1; }
            _ => {}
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
            if let Some((hh, mi, sc, nss, eoff)) = parse_time_tok(&toks[idx]) {
                h = hh; min = mi; sec = sc; ns = nss;
                if let Some(eo) = eoff { off = eo; }
                has_base_time = true;
                idx += 1;
                continue;
            }
        }
        if !is_signed_rel_tok(&toks, idx) {
            if let Some(eo) = parse_tz_offset_tok(&toks[idx]) {
                off = eo;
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
            return Err(format!("invalid date '{}'", spec));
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
        return Err(format!("invalid date '{}'", spec));
    }

    // Apply calendar years & months first (GNU mktime semantics: day overflows into following month)
    let total_months = (y + add_years) * 12 + (m - 1) + add_months;
    let final_y = total_months.div_euclid(12);
    let final_m = (total_months.rem_euclid(12) + 1) as u32;
    let mut days = days_from_civil(final_y, final_m, 1) + (d - 1) + add_days;

    if let Some((dir, wd)) = target_wd {
        let cur_wd = weekday_sun0(days);
        let delta = if dir < 0 {
            let back = ((cur_wd as i64) - (wd as i64)).rem_euclid(7);
            if back == 0 { -7 } else { -back }
        } else {
            // GNU date: `next monday` on a Monday stays on that Monday when anchored to date;
            // on standalone `next monday` when today IS Monday, advance 7 days; otherwise next occurrence
            let fwd = ((wd as i64) - (cur_wd as i64)).rem_euclid(7);
            if dir > 0 && !has_base_date && fwd == 0 { 7 } else { fwd }
        };
        days += delta;
    }

    let epoch = days * 86400 + h * 3600 + min * 60 + sec - off + add_secs;
    Ok((epoch, ns))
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

    let mut out = String::with_capacity(fmt.len() + 16);
    let cs: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '%' || i + 1 >= cs.len() {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        i += 1;
        let mut pad = '0';
        if matches!(cs[i], '-' | '_' | '0') {
            pad = cs[i];
            i += 1;
            if i >= cs.len() {
                break;
            }
        }
        let fmt_num = |val: i64, width: usize, default_pad: char| -> String {
            let p = if pad == '-' { None } else if pad == '_' { Some(' ') } else { Some(default_pad) };
            match p {
                None => format!("{}", val),
                Some('0') => format!("{:0width$}", val, width = width),
                Some(_) => format!("{:width$}", val, width = width),
            }
        };
        match cs[i] {
            '%' => out.push('%'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'Y' => out.push_str(&format!("{:04}", y)),
            'y' => out.push_str(&fmt_num(y.rem_euclid(100), 2, '0')),
            'C' => out.push_str(&fmt_num(y.div_euclid(100), 2, '0')),
            'm' => out.push_str(&fmt_num(m as i64, 2, '0')),
            'd' => out.push_str(&fmt_num(d as i64, 2, '0')),
            'e' => out.push_str(&fmt_num(d as i64, 2, ' ')),
            'H' => out.push_str(&fmt_num(hour as i64, 2, '0')),
            'k' => out.push_str(&fmt_num(hour as i64, 2, ' ')),
            'I' => {
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                out.push_str(&fmt_num(h12 as i64, 2, '0'));
            }
            'l' => {
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                out.push_str(&fmt_num(h12 as i64, 2, ' '));
            }
            'M' => out.push_str(&fmt_num(min as i64, 2, '0')),
            'S' => out.push_str(&fmt_num(sec as i64, 2, '0')),
            'N' => out.push_str(&format!("{:09}", nanos)),
            's' => out.push_str(&format!("{}", unix_secs)),
            'p' => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            'P' => out.push_str(if hour < 12 { "am" } else { "pm" }),
            'a' => out.push_str(DAYS_SHORT[wday as usize]),
            'A' => out.push_str(DAYS_LONG[wday as usize]),
            'b' | 'h' => out.push_str(MON_SHORT[(m - 1) as usize]),
            'B' => out.push_str(MON_LONG[(m - 1) as usize]),
            'w' => out.push_str(&format!("{}", wday)),
            'u' => out.push_str(&format!("{}", if wday == 0 { 7 } else { wday })),
            'j' => out.push_str(&fmt_num(doy as i64, 3, '0')),
            'F' => out.push_str(&format!("{:04}-{:02}-{:02}", y, m, d)),
            'T' => out.push_str(&format!("{:02}:{:02}:{:02}", hour, min, sec)),
            'R' => out.push_str(&format!("{:02}:{:02}", hour, min)),
            'D' => out.push_str(&format!("{:02}/{:02}/{:02}", m, d, y.rem_euclid(100))),
            'r' => {
                let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
                out.push_str(&format!("{:02}:{:02}:{:02} {}", h12, min, sec, if hour < 12 { "AM" } else { "PM" }));
            }
            ':' if i + 1 < cs.len() && cs[i + 1] == 'z' => {
                let sign = if off >= 0 { '+' } else { '-' };
                let a = off.unsigned_abs();
                out.push_str(&format!("{}{:02}:{:02}", sign, a / 3600, (a % 3600) / 60));
                i += 1;
            }
            'z' => {
                let sign = if off >= 0 { '+' } else { '-' };
                let a = off.unsigned_abs();
                out.push_str(&format!("{}{:02}{:02}", sign, a / 3600, (a % 3600) / 60));
            }
            'Z' => out.push_str(tz_name),
            'c' => {
                out.push_str(&format!(
                    "{} {} {:2} {:02}:{:02}:{:02} {} {:04}",
                    DAYS_SHORT[wday as usize], MON_SHORT[(m - 1) as usize], d, hour, min, sec, tz_name, y
                ));
            }
            'x' => out.push_str(&format!("{:02}/{:02}/{:02}", m, d, y.rem_euclid(100))),
            'X' => out.push_str(&format!("{:02}:{:02}:{:02}", hour, min, sec)),
            'U' => {
                let wk = (doy + 7 - wday) / 7;
                out.push_str(&fmt_num(wk as i64, 2, '0'));
            }
            'W' => {
                let mon0 = if wday == 0 { 6 } else { wday - 1 };
                let wk = (doy + 7 - mon0) / 7;
                out.push_str(&fmt_num(wk as i64, 2, '0'));
            }
            'V' => {
                let mon0 = if wday == 0 { 6 } else { wday - 1 };
                let wk = ((doy as i32 - mon0 as i32 + 10) / 7).clamp(1, 53);
                out.push_str(&fmt_num(wk as i64, 2, '0'));
            }
            other => {
                out.push('%');
                out.push(other);
            }
        }
        i += 1;
    }
    out
}

pub fn date(args: &[String], io: &Io, cwd: &std::path::Path, tz_env: Option<&str>) -> i32 {
    let mut utc = false;
    let mut dspec: Option<String> = None;
    let mut rfile: Option<String> = None;
    let mut fmt: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(f) = a.strip_prefix('+') {
            fmt = Some(f.to_string());
        } else if a == "-u" || a == "--utc" || a == "--universal" {
            utc = true;
        } else if a == "-d" || a == "--date" {
            i += 1;
            dspec = args.get(i).cloned();
        } else if let Some(v) = a.strip_prefix("--date=").or_else(|| a.strip_prefix("-d")) {
            dspec = Some(v.to_string());
        } else if a == "-r" || a == "--reference" {
            i += 1;
            rfile = args.get(i).cloned();
        } else if let Some(v) = a.strip_prefix("--reference=") {
            rfile = Some(v.to_string());
        } else if a == "-R" || a == "--rfc-email" || a == "--rfc-2822" {
            fmt = Some("%a, %d %b %Y %H:%M:%S %z".into());
        } else if a == "-I" || a == "--iso-8601" {
            fmt = Some("%Y-%m-%d".into());
        } else if let Some(v) = a.strip_prefix("--iso-8601=").or_else(|| a.strip_prefix("-I")) {
            fmt = Some(match v {
                "date" => "%Y-%m-%d",
                "hours" => "%Y-%m-%dT%H%:z",
                "minutes" => "%Y-%m-%dT%H:%M%:z",
                "seconds" => "%Y-%m-%dT%H:%M:%S%:z",
                "ns" => "%Y-%m-%dT%H:%M:%S,%N%:z",
                _ => {
                    io.err(&format!("date: invalid argument '{}' for '--iso-8601'\n", v));
                    return 1;
                }
            }.into());
        } else if a == "--help" {
            io.out("Usage: date [-u] [-d STRING] [-r FILE] [+FORMAT]\n");
            return 0;
        } else if a == "--version" {
            io.out("date (flash-sh)\n");
            return 0;
        } else {
            io.err(&format!("date: unrecognized option '{}'\n", a));
            return 1;
        }
        i += 1;
    }

    let now_s = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (init_off, _, tz_warn) = resolve_tz_at(tz_env, utc, now_s);
    if let Some(ref bad_tz) = tz_warn {
        io.err(&format!("date: warning: unknown timezone '{}', falling back to UTC\n", bad_tz));
    }
    let (secs, nanos) = if let Some(ref rf) = rfile {
        let p = path::resolve(cwd, rf);
        match std::fs::metadata(&p).and_then(|m| m.modified()) {
            Ok(t) => match t.duration_since(UNIX_EPOCH) {
                Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
                Err(e) => (-(e.duration().as_secs() as i64), 0),
            },
            Err(e) => {
                io.err(&format!("date: {}: {}\n", rf, crate::shell::io_err_text(&e)));
                return 1;
            }
        }
    } else if let Some(ref sp) = dspec {
        match parse_date_string(sp, init_off) {
            Ok((s1, n1)) => {
                // Re-resolve TZ at target instant in case DST differs from `now`
                let (target_off, _, _) = resolve_tz_at(tz_env, utc, s1);
                if target_off != init_off && !sp.trim().starts_with('@') {
                    parse_date_string(sp, target_off).unwrap_or((s1, n1))
                } else {
                    (s1, n1)
                }
            }
            Err(e) => {
                io.err(&format!("date: {}\n", e));
                return 1;
            }
        }
    } else {
        let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (d.as_secs() as i64, d.subsec_nanos())
    };
    let (off, tz_name, _) = resolve_tz_at(tz_env, utc, secs);

    let format_str = fmt.as_deref().unwrap_or("%a %b %e %H:%M:%S %Z %Y");
    let mut s = format_date(format_str, secs, nanos, off, &tz_name);
    s.push('\n');
    if io.out(&s) { 0 } else { 141 }
}

// ========================================================================= sleep

pub fn sleep_cmd(args: &[String], io: &Io) -> i32 {
    if args.is_empty() {
        io.err("sleep: missing operand\n");
        return 1;
    }
    let mut total = 0.0f64;
    for a in args {
        if a == "--help" {
            io.out("Usage: sleep NUMBER[SUFFIX]...\n");
            return 0;
        }
        if a == "--" {
            continue;
        }
        let (num_s, mult) = if let Some(r) = a.strip_suffix('s') {
            (r, 1.0)
        } else if let Some(r) = a.strip_suffix('m') {
            (r, 60.0)
        } else if let Some(r) = a.strip_suffix('h') {
            (r, 3600.0)
        } else if let Some(r) = a.strip_suffix('d') {
            (r, 86400.0)
        } else {
            (a.as_str(), 1.0)
        };
        match num_s.parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => total += v * mult,
            _ => {
                io.err(&format!("sleep: invalid time interval '{}'\n", a));
                return 1;
            }
        }
    }
    if total > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(total));
    }
    0
}

// ========================================================================= printenv / env

pub fn printenv_inproc(sh: &Shell, args: &[String], io: &Io) -> i32 {
    let mut nul = false;
    let mut names = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && (a == "-0" || a == "--null") {
            nul = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            io.err(&format!("printenv: invalid option '{}'\n", a));
            return 2;
        } else {
            names.push(a.as_str());
        }
    }
    let sep = if nul { "\0" } else { "\n" };
    let env = sh.export_env();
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

pub fn printenv_main(args: &[String], io: &Io) -> i32 {
    let mut nul = false;
    let mut names = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && (a == "-0" || a == "--null") {
            nul = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            io.err(&format!("printenv: invalid option '{}'\n", a));
            return 2;
        } else {
            names.push(a.as_str());
        }
    }
    let sep = if nul { "\0" } else { "\n" };
    if names.is_empty() {
        let mut out = String::new();
        for (k, v) in std::env::vars() {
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
        match std::env::var(n) {
            Ok(v) => {
                out.push_str(&v);
                out.push_str(sep);
            }
            Err(_) => st = 1,
        }
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

pub fn env_inproc(sh: &Shell, args: &[String], io: &Io) -> Option<i32> {
    // Only handle no-command env printing in-process; if a command is specified, spawn as applet
    // (or let env_main run it with modified environment and proper PATH/applet resolution).
    let mut ignore = false;
    let mut nul = false;
    let mut unsets: Vec<String> = Vec::new();
    let mut sets: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-" || a == "-i" || a == "--ignore-environment" {
            ignore = true;
        } else if a == "-0" || a == "--null" {
            nul = true;
        } else if a == "-u" || a == "--unset" {
            i += 1;
            if let Some(u) = args.get(i) {
                unsets.push(u.clone());
            } else {
                io.err("env: option requires an argument -- 'u'\n");
                return Some(125);
            }
        } else if let Some(u) = a.strip_prefix("--unset=").or_else(|| a.strip_prefix("-u")) {
            unsets.push(u.to_string());
        } else if a == "--" {
            i += 1;
            break;
        } else if a.starts_with('-') {
            return None;
        } else if let Some((k, v)) = a.split_once('=') {
            sets.push((k.to_string(), v.to_string()));
        } else {
            return None; // has a command to execute
        }
        i += 1;
    }
    if i < args.len() {
        return None;
    }
    let mut map: Vec<(String, String)> = if ignore { Vec::new() } else { sh.export_env() };
    for u in &unsets {
        map.retain(|(k, _)| if path::IS_WIN { !k.eq_ignore_ascii_case(u) } else { k != u });
    }
    for (k, v) in sets {
        if let Some(e) = map.iter_mut().find(|(ek, _)| if path::IS_WIN { ek.eq_ignore_ascii_case(&k) } else { ek == &k }) {
            e.1 = v;
        } else {
            map.push((k, v));
        }
    }
    let sep = if nul { "\0" } else { "\n" };
    let mut out = String::new();
    for (k, v) in map {
        out.push_str(&k);
        out.push('=');
        out.push_str(&v);
        out.push_str(sep);
    }
    Some(if io.out(&out) { 0 } else { 141 })
}

pub fn env_main(args: &[String], io: &Io) -> i32 {
    let mut ignore = false;
    let mut nul = false;
    let mut chdir: Option<String> = None;
    let mut unsets: Vec<String> = Vec::new();
    let mut sets: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-" || a == "-i" || a == "--ignore-environment" {
            ignore = true;
        } else if a == "-0" || a == "--null" {
            nul = true;
        } else if a == "-u" || a == "--unset" {
            i += 1;
            match args.get(i) {
                Some(u) => unsets.push(u.clone()),
                None => {
                    io.err("env: option requires an argument -- 'u'\n");
                    return 125;
                }
            }
        } else if let Some(u) = a.strip_prefix("--unset=").or_else(|| a.strip_prefix("-u")) {
            unsets.push(u.to_string());
        } else if a == "-C" || a == "--chdir" {
            i += 1;
            chdir = args.get(i).cloned();
        } else if let Some(d) = a.strip_prefix("--chdir=").or_else(|| a.strip_prefix("-C")) {
            chdir = Some(d.to_string());
        } else if a == "--" {
            i += 1;
            break;
        } else if a.starts_with('-') {
            io.err(&format!("env: unrecognized option '{}'\n", a));
            return 125;
        } else if let Some((k, v)) = a.split_once('=') {
            sets.push((k.to_string(), v.to_string()));
        } else {
            break;
        }
        i += 1;
    }

    let mut env_list: Vec<(String, String)> = if ignore {
        Vec::new()
    } else {
        std::env::vars().collect()
    };
    for u in &unsets {
        env_list.retain(|(k, _)| if path::IS_WIN { !k.eq_ignore_ascii_case(u) } else { k != u });
    }
    for (k, v) in sets {
        if let Some(e) = env_list.iter_mut().find(|(ek, _)| if path::IS_WIN { ek.eq_ignore_ascii_case(&k) } else { ek == &k }) {
            e.1 = v;
        } else {
            env_list.push((k, v));
        }
    }

    if i >= args.len() {
        let sep = if nul { "\0" } else { "\n" };
        let mut out = String::new();
        for (k, v) in env_list {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
            out.push_str(sep);
        }
        return if io.out(&out) { 0 } else { 141 };
    }

    let prog = &args[i];
    let rest = &args[i + 1..];
    let cwd = if let Some(ref d) = chdir {
        path::resolve(&std::env::current_dir().unwrap_or_default(), d)
    } else {
        std::env::current_dir().unwrap_or_default()
    };

    // Apply env changes to a Command; resolve flash-sh applets and sh/bash self-shell too!
    let mut cmd = if crate::applets::has(prog) && !crate::applets::path_first(prog) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flash-sh"));
        let mut c = std::process::Command::new(exe);
        c.arg(prog).args(rest).env("FLASH_SH_APPLET", "1");
        c
    } else if crate::shell::self_shell(prog) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flash-sh"));
        let mut c = std::process::Command::new(exe);
        c.args(rest);
        c
    } else {
        let mut c = std::process::Command::new(path::to_native(prog));
        for a in rest {
            c.arg(path::convert_arg(a));
        }
        c
    };
    cmd.current_dir(&cwd);
    crate::umask::apply_to_command(&mut cmd);
    cmd.env_clear();
    for (k, v) in &env_list {
        cmd.env(k, v);
    }
    if crate::applets::has(prog) && !crate::applets::path_first(prog) {
        cmd.env("FLASH_SH_APPLET", "1");
    } else if path::IS_WIN
        && crate::shell::self_shell(prog)
        && !env_list.iter().any(|(k, _)| k.eq_ignore_ascii_case("HOME"))
    {
        cmd.env("FLASH_SH_NO_HOME", "1");
    }
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            io.err(&format!("env: '{}': {}\n", prog, crate::shell::io_err_text(&e)));
            if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
        }
    }
}

// ========================================================================= uname / whoami

pub fn uname(args: &[String], io: &Io) -> i32 {
    let (mut s, mut n, mut r, mut v, mut m, mut o) = (false, false, false, false, false, false);
    let mut any = false;
    for a in args {
        match a.as_str() {
            "-a" | "--all" => { s = true; n = true; r = true; v = true; m = true; o = true; any = true; }
            "-s" | "--kernel-name" => { s = true; any = true; }
            "-n" | "--nodename" => { n = true; any = true; }
            "-r" | "--kernel-release" => { r = true; any = true; }
            "-v" | "--kernel-version" => { v = true; any = true; }
            "-m" | "--machine" | "-p" | "--processor" | "-i" | "--hardware-platform" => { m = true; any = true; }
            "-o" | "--operating-system" => { o = true; any = true; }
            x if x.starts_with('-') && !x.starts_with("--") => {
                for c in x[1..].chars() {
                    any = true;
                    match c {
                        'a' => { s = true; n = true; r = true; v = true; m = true; o = true; }
                        's' => s = true,
                        'n' => n = true,
                        'r' => r = true,
                        'v' => v = true,
                        'm' | 'p' | 'i' => m = true,
                        'o' => o = true,
                        _ => {
                            io.err(&format!("uname: invalid option -- '{}'\n", c));
                            return 1;
                        }
                    }
                }
            }
            _ => {
                io.err(&format!("uname: extra operand '{}'\n", a));
                return 1;
            }
        }
    }
    if !any {
        s = true;
    }
    let sysname = match std::env::consts::OS {
        "windows" => "Windows_NT",
        "linux" => "Linux",
        "macos" => "Darwin",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        "netbsd" => "NetBSD",
        other => other,
    };
    let nodename = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".into());
    let release = if path::IS_WIN { "10.0" } else { "0.0" };
    let version = if path::IS_WIN { "Windows" } else { "flash-sh" };
    let machine = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => other,
    };
    let os = if path::IS_WIN { "Msys" } else { "GNU/Linux" };
    let mut parts = Vec::new();
    if s { parts.push(sysname.to_string()); }
    if n { parts.push(nodename); }
    if r { parts.push(release.to_string()); }
    if v { parts.push(version.to_string()); }
    if m { parts.push(machine.to_string()); }
    if o { parts.push(os.to_string()); }
    let out = format!("{}\n", parts.join(" "));
    if io.out(&out) { 0 } else { 141 }
}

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
        io.err(&format!("whoami: extra operand '{}'\n", a));
        return 1;
    }
    let u = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".into());
    if io.out(&format!("{}\n", u)) { 0 } else { 141 }
}
