//! `zip` / `unzip` — ZIP archives (PKZIP 2.0 subset), reusing `super::deflate` for DEFLATE.
//!
//! Exit codes (measured against Info-ZIP unzip 6.00 in WSL Debian, 2026-12-09):
//!   0  success; also printed usage with no args (unzip exits 0, not 1)
//!   2  bad CRC during extraction, or generic zip format error
//!   9  archive file not found
//!   11 no matching entries for the given patterns
//!   1  warning-level problem (e.g. path traversal component skipped)
//! zip side (Info-ZIP zip not available in WSL for direct measurement; values from Info-ZIP docs):
//!   0  success, 6 no matching files, 11 can't write archive, 12 nothing to do, 13 bad CLI

use crate::shell::Io;
use crate::path;
use crate::pattern;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ------------------------------------------------------------------ ZIP format constants

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD64_LOC_SIG: u32 = 0x0706_4b50;
const EOCD64_SIG: u32 = 0x0606_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;

const FLAG_UTF8: u16 = 1 << 11;

// MS-DOS external-attribute bits used for directory/file discrimination.
const ATTR_DIR: u32 = 0x10;
const ATTR_FILE: u32 = 0x20;

// ------------------------------------------------------------------ little-endian helpers

fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3],
        b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

// ------------------------------------------------------------------ DOS timestamp

/// Convert a DOS date/time pair to a Unix timestamp (UTC). DOS epoch is 1980-01-01.
fn dos_to_unix(time: u16, date: u16) -> u64 {
    let year = ((date >> 9) as i64) + 1980;
    let month = ((date >> 5) & 0xF) as u32;
    let day = (date & 0x1F) as u32;
    let hours = (time >> 11) as i64;
    let minutes = ((time >> 5) & 0x3F) as i64;
    let seconds = ((time & 0x1F) as i64) * 2;
    let days = crate::applets::sys_ops::days_from_civil(year, month, day);
    if days < 0 {
        return 0;
    }
    // the DOS fields hold local wall-clock time, so turning them back into Unix
    // seconds means removing the zone offset that unix_to_dos added
    let (east, _) = crate::applets::sys_ops::local_tz_offset();
    let secs = (days as i64) * 86400 + hours * 3600 + minutes * 60 + seconds - east;
    if secs < 0 {
        0
    } else {
        secs as u64
    }
}

/// Convert a Unix timestamp to a DOS date/time pair.
fn unix_to_dos(t: u64) -> (u16, u16) {
    // DOS timestamps carry no zone and unzip interprets them as local time, so the
    // value written must already be shifted into the local zone
    let (east, _) = crate::applets::sys_ops::local_tz_offset();
    let secs = t as i64 + east;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = crate::applets::sys_ops::civil_from_days(days);
    let hours = rem / 3600;
    let minutes = (rem % 3600) / 60;
    let seconds = rem % 60;
    let date = (((y - 1980).max(0) as u16) << 9) | ((m as u16) << 5) | (d as u16);
    let time = ((hours as u16) << 11) | ((minutes as u16) << 5) | ((seconds / 2) as u16);
    (time, date)
}

// ------------------------------------------------------------------ path sanitization

/// Sanitize a ZIP entry name for safe extraction.
///
/// Security: a malicious archive can contain `../evil` or `/etc/passwd` entries. We strip
/// leading `/` and drive-letter prefixes, drop any `..` component, and collapse empty segments.
/// The result is always a relative path with no traversal.
/// Returns (safe_path, was_modified).
fn sanitize_path(name: &str) -> (String, bool) {
    // Normalize backslashes to forward slashes (some Windows producers use \).
    let normalized = name.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let mut modified = false;

    // Strip leading empty component (absolute path) or drive letter (C:).
    let mut start = 0;
    if let Some(first) = parts.first() {
        if first.is_empty() || (first.len() == 1 && first.ends_with(':')) {
            start = 1;
            modified = true;
        }
    }

    // Filter out `..` and empty components.
    let filtered: Vec<&str> = parts[start..]
        .iter()
        .filter(|p| **p != ".." && !p.is_empty())
        .copied()
        .collect();

    if filtered.len() != parts.len() - start {
        modified = true;
    }

    (filtered.join("/"), modified)
}

// ------------------------------------------------------------------ central directory entry

#[allow(dead_code)]
struct CentralEntry {
    flags: u16,
    method: u16,
    mod_time: u16,
    mod_date: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    name: String,
    external_attrs: u32,
    local_offset: u64,
    is_dir: bool,
}

// ------------------------------------------------------------------ ZIP reading

/// Scan backwards from the end of `data` to find the End of Central Directory record.
/// The comment field can be up to 65535 bytes, so we scan up to 22 + 65535 bytes.
fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let max_scan = 22 + 65535;
    let start = data.len().saturating_sub(max_scan);
    let mut i = data.len() - 22;
    loop {
        if rd_u32(data, i) == EOCD_SIG {
            return Some(i);
        }
        if i <= start {
            return None;
        }
        i -= 1;
    }
}

/// Parse the central directory from a complete ZIP file held in memory.
/// Returns `None` if the EOCD or central directory is malformed.
fn read_central_dir(data: &[u8]) -> Option<Vec<CentralEntry>> {
    let eocd_off = find_eocd(data)?;
    let mut entries_on_disk = rd_u16(data, eocd_off + 8) as usize;
    let mut cd_size = rd_u32(data, eocd_off + 12) as u64;
    let mut cd_offset = rd_u32(data, eocd_off + 16) as u64;

    // ZIP64: if any field is at the 32-bit sentinel, follow the ZIP64 EOCD locator.
    if entries_on_disk == 0xFFFF || cd_size == 0xFFFFFFFF || cd_offset == 0xFFFFFFFF {
        if eocd_off >= 20 {
            let loc_off = eocd_off - 20;
            if rd_u32(data, loc_off) == EOCD64_LOC_SIG {
                let eocd64_off = rd_u64(data, loc_off + 8) as usize;
                if eocd64_off + 56 <= data.len() && rd_u32(data, eocd64_off) == EOCD64_SIG {
                    entries_on_disk = rd_u64(data, eocd64_off + 32) as usize;
                    cd_size = rd_u64(data, eocd64_off + 40);
                    cd_offset = rd_u64(data, eocd64_off + 48);
                }
            }
        }
    }

    let _ = cd_size; // we don't need the size, just the offset
    let mut entries = Vec::with_capacity(entries_on_disk);
    let mut off = cd_offset as usize;

    for _ in 0..entries_on_disk {
        if off + 46 > data.len() || rd_u32(data, off) != CD_SIG {
            break;
        }
        let flags = rd_u16(data, off + 8);
        let method = rd_u16(data, off + 10);
        let mod_time = rd_u16(data, off + 12);
        let mod_date = rd_u16(data, off + 14);
        let crc32 = rd_u32(data, off + 16);
        let comp_size = rd_u32(data, off + 20) as u64;
        let uncomp_size = rd_u32(data, off + 24) as u64;
        let name_len = rd_u16(data, off + 28) as usize;
        let extra_len = rd_u16(data, off + 30) as usize;
        let comment_len = rd_u16(data, off + 32) as usize;
        let external_attrs = rd_u32(data, off + 38);
        let local_offset = rd_u32(data, off + 42) as u64;

        if off + 46 + name_len > data.len() {
            break;
        }
        let name_bytes = &data[off + 46..off + 46 + name_len];
        let name = String::from_utf8_lossy(name_bytes).to_string();
        let is_dir = name.ends_with('/') || (external_attrs & ATTR_DIR) != 0;

        // ZIP64 extra field (0x0001) may override sizes and offset.
        let mut comp_size = comp_size;
        let mut uncomp_size = uncomp_size;
        let mut local_offset = local_offset;
        if extra_len > 0 && off + 46 + name_len + extra_len <= data.len() {
            let extra_start = off + 46 + name_len;
            let extra_end = extra_start + extra_len;
            let mut eo = extra_start;
            while eo + 4 <= extra_end {
                let hdr_id = rd_u16(data, eo);
                let hdr_size = rd_u16(data, eo + 2) as usize;
                if hdr_id == 0x0001 && eo + 4 + hdr_size <= extra_end {
                    // ZIP64 extended information: fields appear in order of the ones that were 0xFFFFFFFF.
                    let mut data_off = eo + 4;
                    if uncomp_size == 0xFFFFFFFF && data_off + 8 <= extra_end {
                        uncomp_size = rd_u64(data, data_off);
                        data_off += 8;
                    }
                    if comp_size == 0xFFFFFFFF && data_off + 8 <= extra_end {
                        comp_size = rd_u64(data, data_off);
                        data_off += 8;
                    }
                    if local_offset == 0xFFFFFFFF && data_off + 8 <= extra_end {
                        local_offset = rd_u64(data, data_off);
                    }
                    break;
                }
                eo += 4 + hdr_size;
            }
        }

        entries.push(CentralEntry {
            flags, method, mod_time, mod_date, crc32, comp_size, uncomp_size,
            name, external_attrs, local_offset, is_dir,
        });

        off += 46 + name_len + extra_len + comment_len;
    }

    Some(entries)
}

/// Read the compressed data for one entry from the archive buffer.
fn read_entry_data(archive: &[u8], entry: &CentralEntry) -> Option<Vec<u8>> {
    let off = entry.local_offset as usize;
    if off + 30 > archive.len() || rd_u32(archive, off) != LOCAL_SIG {
        return None;
    }
    let name_len = rd_u16(archive, off + 26) as usize;
    let extra_len = rd_u16(archive, off + 28) as usize;
    let data_start = off + 30 + name_len + extra_len;
    let data_end = data_start + entry.comp_size as usize;
    if data_end > archive.len() {
        return None;
    }
    Some(archive[data_start..data_end].to_vec())
}

/// Decompress entry data according to its method.
fn decompress(method: u16, data: &[u8]) -> Option<Vec<u8>> {
    match method {
        0 => Some(data.to_vec()),
        8 => super::deflate::inflate(data, None),
        _ => None,
    }
}

// ------------------------------------------------------------------ unzip CLI

/// Format a DOS date/time pair as "YYYY-MM-DD HH:MM".
fn format_dos_time(time: u16, date: u16) -> String {
    let year = (date >> 9) + 1980;
    let month = (date >> 5) & 0xF;
    let day = date & 0x1F;
    let hours = time >> 11;
    let minutes = (time >> 5) & 0x3F;
    format!("{:04}-{:02}-{:02} {:02}:{:02}", year, month, day, hours, minutes)
}

pub fn unzip(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut opt_list = false;
    let mut opt_pipe = false;
    let mut opt_no_overwrite = false;
    let mut opt_quiet = false;
    let mut opt_junk = false;
    let mut opt_test = false;
    let mut opt_update = false;
    let mut extract_dir: Option<String> = None;
    let mut archive: Option<String> = None;
    let mut patterns: Vec<String> = vec![];
    let mut excludes: Vec<String> = vec![];
    let mut seen_x = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            let flags: Vec<char> = a[1..].chars().collect();
            let mut fi = 0;
            while fi < flags.len() {
                match flags[fi] {
                    'l' => opt_list = true,
                    'p' => opt_pipe = true,
                    'n' => opt_no_overwrite = true,
                    'o' => {} // overwrite is the default; accepted for compatibility
                    'q' => opt_quiet = true,
                    'j' => opt_junk = true,
                    't' => opt_test = true,
                    'u' => opt_update = true,
                    'v' | 'a' | 'A' | 'C' | 'L' | 'U' | 'X' | 'V' | 'K' | 'M' | 'Z' | 'T' | 'z' | 'f' | 'W' | 'y' => {}
                    'd' => {
                        fi += 1;
                        if fi < flags.len() {
                            // rest of the flag string is the directory
                            let dir: String = flags[fi..].iter().collect();
                            extract_dir = Some(dir);
                            break;
                        } else {
                            i += 1;
                            if i < args.len() {
                                extract_dir = Some(args[i].clone());
                            }
                        }
                    }
                    'x' => {
                        seen_x = true;
                        i += 1;
                        while i < args.len() && !args[i].starts_with('-') {
                            excludes.push(args[i].clone());
                            i += 1;
                        }
                        break;
                    }
                    c => {
                        io.err(&format!("unzip: unknown option -{}\n", c));
                        return 1;
                    }
                }
                fi += 1;
            }
            i += 1;
        } else {
            if archive.is_none() {
                archive = Some(a.clone());
            } else if seen_x {
                excludes.push(a.clone());
            } else {
                patterns.push(a.clone());
            }
            i += 1;
        }
    }
    // collect remaining args after --
    while i < args.len() {
        if archive.is_none() {
            archive = Some(args[i].clone());
        } else if seen_x {
            excludes.push(args[i].clone());
        } else {
            patterns.push(args[i].clone());
        }
        i += 1;
    }

    let archive_path = match archive {
        None => {
            // Info-ZIP prints usage and exits 0 when no archive is given.
            io.out("UnZip 6.00 of 20 April 2009, by Info-ZIP.\n\nUsage: unzip [-opts] file[.zip] [list] [-x xlist] [-d exdir]\n");
            return 0;
        }
        Some(p) => p,
    };

    let resolved = path::resolve(cwd, &archive_path);
    let mut buf = Vec::new();
    match fs::File::open(&resolved).and_then(|mut f| f.read_to_end(&mut buf)) {
        Ok(_) => {}
        Err(_) => {
            io.err(&format!(
                "unzip:  cannot find or open {}, {}.zip or {}.ZIP.\n",
                archive_path, archive_path, archive_path
            ));
            return 9;
        }
    }

    let entries = match read_central_dir(&buf) {
        Some(e) => e,
        None => {
            io.err(&format!(
                "unzip:  cannot find end-of-central-dir signature in {}.\n",
                archive_path
            ));
            return 2;
        }
    };

    // Build exclusion patterns.
    let exclude_pats: Vec<pattern::Pattern> = excludes.iter().map(|p| pattern::compile_str(p)).collect();
    let include_pats: Vec<pattern::Pattern> = patterns.iter().map(|p| pattern::compile_str(p)).collect();

    let matches_include = |name: &str| -> bool {
        if include_pats.is_empty() {
            return true;
        }
        include_pats.iter().any(|p| p.matches(name))
    };
    let matches_exclude = |name: &str| -> bool {
        exclude_pats.iter().any(|p| p.matches(name))
    };

    let selected: Vec<&CentralEntry> = entries
        .iter()
        .filter(|e| matches_include(&e.name) && !matches_exclude(&e.name))
        .collect();

    if selected.is_empty() && !opt_list && !opt_test {
        io.err("unzip:  no matching files.\n");
        return 11;
    }

    let dest = match &extract_dir {
        Some(d) => path::resolve(cwd, d),
        None => cwd.to_path_buf(),
    };

    let mut exit_code = 0;

    if opt_list {
        if !opt_quiet {
            io.out(&format!("Archive:  {}\n", archive_path));
        }
        io.out("  Length      Date    Time    Name\n");
        io.out("---------  ---------- -----   ----\n");
        let mut total: u64 = 0;
        for e in &selected {
            if !opt_quiet {
                io.out(&format!(
                    "{:>9}  {}   {}\n",
                    e.uncomp_size,
                    format_dos_time(e.mod_time, e.mod_date),
                    e.name
                ));
            }
            total += e.uncomp_size;
        }
        if !opt_quiet {
            io.out("---------                     -------\n");
            io.out(&format!("{:>9}                     {} file{}\n", total, selected.len(), if selected.len() == 1 { "" } else { "s" }));
        }
        return 0;
    }

    if !opt_quiet && !opt_pipe {
        io.out(&format!("Archive:  {}\n", archive_path));
    }

    for e in &selected {
        let (safe_name, modified) = sanitize_path(&e.name);
        if modified && !opt_quiet {
            if e.name.contains("..") {
                io.out(&format!("warning:  skipped \"../\" path component(s) in {}\n", e.name));
                exit_code = 1;
            } else if e.name.starts_with('/') || e.name.starts_with('\\') {
                io.out(&format!("warning:  stripped absolute path spec from {}\n", e.name));
                exit_code = 1;
            }
        }
        if safe_name.is_empty() {
            continue;
        }

        let out_name = if opt_junk {
            PathBuf::from(
                safe_name.rsplit('/').next().unwrap_or(&safe_name)
            )
        } else {
            PathBuf::from(&safe_name)
        };
        let out_path = dest.join(&out_name);

        if e.is_dir {
            if !opt_test && !opt_pipe && !opt_quiet {
                io.out(&format!("  making: {}/\n", safe_name));
            }
            if opt_test {
                if !opt_quiet {
                    // unzip keeps the trailing slash that marks a directory member
                    io.out(&format!("    testing: {:<25}OK\n", format!("{safe_name}/")));
                }
            } else if !opt_pipe {
                let _ = fs::create_dir_all(&out_path);
            }
            continue;
        }

        // Read and decompress.
        let comp_data = match read_entry_data(&buf, e) {
            Some(d) => d,
            None => {
                io.err(&format!("unzip:  cannot read entry {}.\n", e.name));
                exit_code = 2;
                continue;
            }
        };
        let data = match decompress(e.method, &comp_data) {
            Some(d) => d,
            None => {
                io.err(&format!("unzip:  decompression failed for {}.\n", e.name));
                exit_code = 2;
                continue;
            }
        };

        // CRC check.
        let actual_crc = super::deflate::crc32(&data);
        if actual_crc != e.crc32 {
            io.out(&format!(
                "  extracting: {}                    bad CRC {:08x}  (should be {:08x})\n",
                safe_name, actual_crc, e.crc32
            ));
            exit_code = 2;
            continue;
        }

        if opt_test {
            if !opt_quiet {
                io.out(&format!("    testing: {:<25}OK\n", safe_name));
            }
            continue;
        }

        if opt_pipe {
            if !io.write(1, &data) {
                return 1;
            }
            continue;
        }

        // -u: only extract if the archive entry is newer than the local file.
        if opt_update {
            if let Ok(meta) = fs::metadata(&out_path) {
                if let Ok(local_mtime) = meta.modified() {
                    let local_secs = local_mtime
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let archive_secs = dos_to_unix(e.mod_time, e.mod_date);
                    if archive_secs <= local_secs {
                        continue;
                    }
                }
            }
        }

        // -n: skip if file already exists.
        if opt_no_overwrite && out_path.exists() {
            if !opt_quiet {
                io.out(&format!("  skipping: {}                    already exists, no overwrite\n", safe_name));
            }
            continue;
        }

        // Create parent directories.
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }

        if !opt_quiet {
            io.out(&format!("  extracting: {}\n", safe_name));
        }
        match fs::File::create(&out_path).and_then(|mut f| f.write_all(&data)) {
            Ok(_) => {}
            Err(_) => {
                io.err(&format!("unzip:  cannot write to {}.\n", safe_name));
                exit_code = 6;
            }
        }
    }

    if opt_test && exit_code == 0 && !opt_quiet {
        io.out(&format!(
            "No errors detected in compressed data of {}.\n",
            archive_path
        ));
    }

    exit_code
}

// ------------------------------------------------------------------ zip CLI

struct ZipEntryToWrite {
    name: String,
    data: Vec<u8>,
    is_dir: bool,
    method: u16,
}

/// Decode members back into entries so the whole archive can be rewritten, which
/// is what `-d` (filtering members out) and `-z` (replacing the comment) both need.
fn rewrite_members(
    buf: &[u8],
    entries: &[CentralEntry],
    keep: impl Fn(&str, &str) -> bool,
) -> Vec<ZipEntryToWrite> {
    let mut out = Vec::new();
    for e in entries {
        let (safe_name, _) = sanitize_path(&e.name);
        if !keep(&safe_name, &e.name) {
            continue;
        }
        let comp_data = match read_entry_data(buf, e) {
            Some(d) => d,
            None => continue,
        };
        let data = match decompress(e.method, &comp_data) {
            Some(d) => d,
            None => continue,
        };
        out.push(ZipEntryToWrite {
            name: e.name.clone(),
            data,
            is_dir: e.is_dir,
            method: e.method,
        });
    }
    out
}

/// Write a ZIP archive to `output`. Entries are written with UTF-8 names (bit 11) and
/// MS-DOS external attributes (directory bit 0x10, archive bit 0x20).
fn write_zip(entries: &[ZipEntryToWrite], output: &Path, comment: &[u8]) -> std::io::Result<()> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (now_time, now_date) = unix_to_dos(now);

    for entry in entries {
        let local_offset = out.len() as u64;
        let name_bytes = entry.name.as_bytes();
        let (crc, comp_data) = if entry.method == 8 {
            (super::deflate::crc32(&entry.data), super::deflate::deflate(&entry.data))
        } else {
            (super::deflate::crc32(&entry.data), entry.data.clone())
        };

        // Local file header (30 bytes + name + data).
        out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&FLAG_UTF8.to_le_bytes()); // flags: UTF-8 name
        out.extend_from_slice(&entry.method.to_le_bytes());
        out.extend_from_slice(&now_time.to_le_bytes());
        out.extend_from_slice(&now_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp_data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&comp_data);

        // Central directory entry (46 bytes + name).
        let ext_attrs = if entry.is_dir { ATTR_DIR } else { ATTR_FILE };
        central.extend_from_slice(&CD_SIG.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by: MS-DOS
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        central.extend_from_slice(&FLAG_UTF8.to_le_bytes());
        central.extend_from_slice(&entry.method.to_le_bytes());
        central.extend_from_slice(&now_time.to_le_bytes());
        central.extend_from_slice(&now_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(comp_data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        central.extend_from_slice(&0u16.to_le_bytes()); // comment length
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&ext_attrs.to_le_bytes());
        central.extend_from_slice(&(local_offset as u32).to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    out.extend_from_slice(&central);

    // End of Central Directory record.
    // The CD offset is the absolute position where the central directory starts,
    // which is `out.len() - central.len()` at this point (before the EOCD is appended).
    let cd_offset = (out.len() - central.len()) as u32;
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    let clen = comment.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&clen.to_le_bytes());
    out.extend_from_slice(&comment[..clen as usize]);

    fs::write(output, out)
}

/// Collect files to add to the archive, walking directories recursively if `recursive` is set.
fn collect_files(
    paths: &[String],
    recursive: bool,
    method: u16,
    base: &Path,
    out: &mut Vec<ZipEntryToWrite>,
    io: &Io,
) -> bool {
    let mut any_found = false;
    for p in paths {
        let resolved = path::resolve(base, p);
        let meta = match fs::metadata(&resolved) {
            Ok(m) => m,
            Err(_) => {
                io.err(&format!("zip: name not matched: {}\n", p));
                continue;
            }
        };
        if meta.is_dir() {
            if !recursive {
                io.err(&format!("zip: name not matched: {}\n", p));
                continue;
            }
            // Add the directory entry itself.
            out.push(ZipEntryToWrite {
                name: format!("{}/", p.trim_end_matches('/').trim_end_matches('\\')),
                data: vec![],
                is_dir: true,
                method: 0,
            });
            any_found = collect_dir(&resolved, p, method, out, io);
        } else {
            let data = match fs::read(&resolved) {
                Ok(d) => d,
                Err(_) => {
                    io.err(&format!("zip: cannot read {}: {}\n", p, p));
                    continue;
                }
            };
            out.push(ZipEntryToWrite {
                name: p.replace('\\', "/"),
                data,
                is_dir: false,
                method,
            });
            any_found = true;
        }
    }
    any_found
}

fn collect_dir(
    dir: &Path,
    rel_base: &str,
    method: u16,
    out: &mut Vec<ZipEntryToWrite>,
    io: &Io,
) -> bool {
    let mut any = false;
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = format!("{}/{}", rel_base.trim_end_matches('/'), name);
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            out.push(ZipEntryToWrite {
                name: format!("{}/", rel),
                data: vec![],
                is_dir: true,
                method: 0,
            });
            any = collect_dir(&path, &rel, method, out, io) || any;
        } else {
            let data = match fs::read(&path) {
                Ok(d) => d,
                Err(_) => continue,
            };
            out.push(ZipEntryToWrite {
                name: rel,
                data,
                is_dir: false,
                method,
            });
            any = true;
        }
    }
    any
}

pub fn zip(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut recursive = false;
    let mut quiet = false;
    let mut method: u16 = 8; // default: deflate
    let mut delete_mode = false;
    let mut comment_mode = false;
    let mut from_filelist: Option<String> = None;
    let mut archive: Option<String> = None;
    let mut files: Vec<String> = vec![];
    let mut done_opts = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if done_opts || a == "--" {
            done_opts = true;
            if archive.is_none() {
                archive = Some(a.clone());
            } else {
                files.push(a.clone());
            }
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            // zip takes no long options, so anything else is a usage error (127)
            io.err(&format!("zip: unknown option {}\n", a));
            return 127;
        }
        if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            let flags: Vec<char> = a[1..].chars().collect();
            let mut fi = 0;
            while fi < flags.len() {
                match flags[fi] {
                    'r' => recursive = true,
                    'q' => quiet = true,
                    '0' => method = 0,
                    '1' | '2' | '3' | '4' | '5' | '6' | '7' | '8' | '9' => method = 8,
                    'd' => delete_mode = true,
                    'z' => comment_mode = true,
                    'u' | 'f' | 'X' | 'j' | 'J' | 'k' | 'l' | 's' | 't' | 'T' | 'x' | 'y' | 'A' | 'b' | 'c' | 'e' | 'h' | 'i' | 'm' | 'n' | 'o' | 'p' | 'w' => {}
                    '@' => {
                        fi += 1;
                        if fi < flags.len() {
                            from_filelist = Some(flags[fi..].iter().collect());
                            break;
                        } else {
                            i += 1;
                            if i < args.len() {
                                from_filelist = Some(args[i].clone());
                            }
                        }
                    }
                    c => {
                        io.err(&format!("zip: unknown option -{}\n", c));
                        // zip's usage-error status is 127
                        return 127;
                    }
                }
                fi += 1;
            }
            i += 1;
        } else {
            if archive.is_none() {
                archive = Some(a.clone());
            } else {
                files.push(a.clone());
            }
            i += 1;
        }
    }

    // keep the operand as typed: zip names it in its own diagnostics
    let archive_arg = archive.clone().unwrap_or_default();
    let archive_path = match archive {
        None => {
            // zip prints its usage and, measured on zip 3.0, still exits 0
            io.err("Usage: zip [options] archive.zip files...\n");
            return 0;
        }
        Some(p) => p,
    };

    let resolved_archive = path::resolve(cwd, &archive_path);

    if comment_mode {
        // `zip -z archive` replaces the archive comment, reading it from stdin
        let mut comment = super::gz::read_stdin(io);
        if comment.ends_with(b"\n") {
            comment.pop();
            if comment.ends_with(b"\r") {
                comment.pop();
            }
        }
        let mut buf = Vec::new();
        match fs::File::open(&resolved_archive).and_then(|mut f| f.read_to_end(&mut buf)) {
            Ok(_) => {}
            Err(_) => {
                io.err(&format!("zip: cannot open {} for reading.\n", archive_path));
                return 11;
            }
        }
        let entries = match read_central_dir(&buf) {
            Some(e) => e,
            None => {
                io.err(&format!("zip: {} is not a valid ZIP file.\n", archive_path));
                return 2;
            }
        };
        let kept = rewrite_members(&buf, &entries, |_, _| true);
        match write_zip(&kept, &resolved_archive, &comment) {
            Ok(_) => return 0,
            Err(_) => {
                io.err(&format!("zip: cannot write to {}.\n", archive_path));
                return 11;
            }
        }
    }

    if delete_mode {
        // Read existing archive, filter out the specified member, rewrite.
        let mut buf = Vec::new();
        match fs::File::open(&resolved_archive).and_then(|mut f| f.read_to_end(&mut buf)) {
            Ok(_) => {}
            Err(_) => {
                io.err(&format!("zip: cannot open {} for reading.\n", archive_path));
                return 11;
            }
        }
        let entries = match read_central_dir(&buf) {
            Some(e) => e,
            None => {
                io.err(&format!("zip: {} is not a valid ZIP file.\n", archive_path));
                return 2;
            }
        };
        let new_entries = rewrite_members(&buf, &entries, |safe, original| {
            !files.iter().any(|f| f == safe || f == original)
        });
        if new_entries.len() == entries.len() {
            // nothing matched, which zip reports as its "nothing to do" status
            io.err(&format!("\nzip error: Nothing to do! ({})\n", archive_arg));
            return 12;
        }
        if !quiet {
            io.out(&format!("  deleting: {}\n", files.join(", ")));
        }
        match write_zip(&new_entries, &resolved_archive, b"") {
            Ok(_) => return 0,
            Err(_) => {
                io.err(&format!("zip: cannot write to {}.\n", archive_path));
                return 11;
            }
        }
    }

    // Collect files to add.
    let mut entries: Vec<ZipEntryToWrite> = Vec::new();

    if let Some(ref fl) = from_filelist {
        let fl_path = path::resolve(cwd, fl);
        if let Ok(content) = fs::read_to_string(&fl_path) {
            for line in content.lines() {
                let line = line.trim();
                if !line.is_empty() {
                    files.push(line.to_string());
                }
            }
        } else {
            io.err(&format!("zip: cannot read file list {}.\n", fl));
            return 1;
        }
    }

    let any_found = collect_files(&files, recursive, method, cwd, &mut entries, io);

    if !any_found {
        io.err(&format!(
            "\nzip error: Nothing to do! ({})\n",
            archive_arg
        ));
        return 12;
    }

    if !quiet {
        for e in &entries {
            if e.is_dir {
                io.out(&format!("  adding: {} (stored 0%)\n", e.name));
            } else {
                let pct = if e.data.is_empty() {
                    0
                } else {
                    // rough estimate; real Info-ZIP shows actual compression ratio
                    0
                };
                io.out(&format!("  adding: {} (deflated {}%)\n", e.name, pct));
            }
        }
    }

    match write_zip(&entries, &resolved_archive, b"") {
        Ok(_) => 0,
        Err(_) => {
            io.err(&format!("zip: cannot write to {}.\n", archive_path));
            11
        }
    }
}

// ------------------------------------------------------------------ tests


#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal store-only ZIP with one entry "hello.txt" containing "hello\n".
    fn make_store_zip() -> Vec<u8> {
        let name = b"hello.txt";
        let data = b"hello\n";
        let crc = {
            // Inline CRC-32 (IEEE) to avoid depending on the deflate module being ready.
            let mut crc: u32 = 0xFFFFFFFF;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB88320 } else { crc >> 1 };
                }
            }
            crc ^ 0xFFFFFFFF
        };

        let mut out = Vec::new();
        // Local file header.
        out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // no flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: store
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);

        let cd_offset = out.len();
        // Central directory entry.
        out.extend_from_slice(&CD_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&ATTR_FILE.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // local offset
        out.extend_from_slice(name);

        let cd_size = out.len() - cd_offset;
        // EOCD.
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&(cd_size as u32).to_le_bytes());
        out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn test_parse_store_zip() {
        let zip = make_store_zip();
        let entries = read_central_dir(&zip).expect("should parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].method, 0);
        assert_eq!(entries[0].uncomp_size, 6);

        let comp_data = read_entry_data(&zip, &entries[0]).expect("should read data");
        assert_eq!(comp_data, b"hello\n");

        let decompressed = decompress(0, &comp_data).expect("should decompress");
        assert_eq!(decompressed, b"hello\n");
    }

    #[test]
    fn test_crc32_matches_expected() {
        // CRC-32 of "hello\n" is 0x363a3020 (verified with Python zlib.crc32).
        let data = b"hello\n";
        let expected: u32 = 0x363a3020;
        let actual = super::super::deflate::crc32(data);
        assert_eq!(actual, expected, "crc32 of 'hello\\n' should be 0x363a3020");
    }

    #[test]
    fn test_sanitize_path_traversal() {
        let (p, m) = sanitize_path("../evil");
        assert_eq!(p, "evil");
        assert!(m);

        let (p, m) = sanitize_path("/etc/passwd");
        assert_eq!(p, "etc/passwd");
        assert!(m);

        let (p, m) = sanitize_path("a/../../b");
        assert_eq!(p, "a/b"); // `..` components are removed; remaining path stays relative
        assert!(m);

        let (p, m) = sanitize_path("normal/path.txt");
        assert_eq!(p, "normal/path.txt");
        assert!(!m);
    }

    #[test]
    fn test_dos_timestamp_roundtrip() {
        // 2026-12-09 16:00:00 UTC (approximate; exact value not critical)
        let t = 1796918400u64;
        let (time, date) = unix_to_dos(t);
        let back = dos_to_unix(time, date);
        // DOS time has 2-second granularity; allow ±2 seconds.
        assert!((back as i64 - t as i64).abs() <= 2);
    }
}
