//! Structured filesystem operations for `flash-sh --serve` (FSH2).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::json::{base64_decode, base64_encode, sha256_hex, JsonBuf, JsonVal};

const DEFAULT_MAX_READ_BYTES: usize = 2 * 1024 * 1024;
const HARD_MAX_READ_BYTES: usize = 32 * 1024 * 1024;

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
        if let Some(p) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        if let Some(p) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    }
}

/// Expand `~` / `~/...` and normalize POSIX paths on Windows via `crate::path::to_native`.
pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(crate::path::to_native(rest));
    }
    PathBuf::from(crate::path::to_native(trimmed))
}

pub fn mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o7777) as u64
}

#[cfg(not(unix))]
fn file_mode(meta: &fs::Metadata) -> u64 {
    if meta.permissions().readonly() {
        0o444
    } else if meta.is_dir() {
        0o755
    } else {
        0o644
    }
}

pub fn display_path(p: &Path) -> String {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }
    #[cfg(not(windows))]
    {
        p.to_string_lossy().into_owned()
    }
}

pub fn handle_stat(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let path = expand_user_path(raw);
    let mut jb = JsonBuf::new();

    match fs::symlink_metadata(&path) {
        Ok(lmeta) => {
            let is_symlink = lmeta.file_type().is_symlink();
            let meta = if is_symlink {
                fs::metadata(&path).unwrap_or(lmeta)
            } else {
                lmeta
            };
            let resolved = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            jb.obj(|o| {
                o.bool("exists", true);
                o.bool("is_dir", meta.is_dir());
                o.bool("is_file", meta.is_file());
                o.bool("is_symlink", is_symlink);
                o.u64("size", meta.len());
                o.opt_u64("mtime_ms", mtime_ms(&meta));
                o.u64("mode", file_mode(&meta));
                o.str("resolved_path", &display_path(&resolved));
            });
            Ok(jb.into_bytes())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            jb.obj(|o| {
                o.bool("exists", false);
                o.bool("is_dir", false);
                o.bool("is_file", false);
                o.bool("is_symlink", false);
                o.u64("size", 0);
                o.opt_u64("mtime_ms", None);
                o.u64("mode", 0);
                o.str("resolved_path", &display_path(&path));
            });
            Ok(jb.into_bytes())
        }
        Err(e) => Err(("IO_ERROR".into(), format!("stat failed: {}", e))),
    }
}

pub fn handle_list(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req.get_str("path").unwrap_or("~");
    let path = expand_user_path(raw);
    let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let rd = fs::read_dir(&canon)
        .map_err(|e| ("IO_ERROR".into(), format!("list dir failed: {}", e)))?;

    struct Entry {
        name: String,
        path: String,
        is_dir: bool,
        is_symlink: bool,
        size: u64,
        mtime: Option<u64>,
    }

    let mut entries = Vec::new();
    for item in rd {
        let Ok(de) = item else { continue };
        let name = de.file_name().to_string_lossy().into_owned();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let full = canon.join(&name);
        let lmeta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_symlink = lmeta.file_type().is_symlink();
        let meta = if is_symlink {
            fs::metadata(&full).unwrap_or(lmeta)
        } else {
            lmeta
        };
        entries.push(Entry {
            name,
            path: display_path(&full),
            is_dir: meta.is_dir(),
            is_symlink,
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime: mtime_ms(&meta),
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.starts_with('.').cmp(&b.name.starts_with('.')))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let current_path = display_path(&canon);
    let parent_path = canon
        .parent()
        .filter(|p| *p != canon.as_path())
        .map(display_path);

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("current_path", &current_path);
        o.opt_str("parent_path", parent_path.as_deref());
        o.arr("entries", |arr| {
            for e in &entries {
                arr.obj(|eo| {
                    eo.str("name", &e.name);
                    eo.str("path", &e.path);
                    eo.bool("is_dir", e.is_dir);
                    eo.bool("is_symlink", e.is_symlink);
                    eo.u64("size", e.size);
                    eo.opt_u64("mtime_ms", e.mtime);
                });
            }
        });
    });
    Ok(jb.into_bytes())
}

pub fn handle_read(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let path = expand_user_path(raw);
    let max_bytes = req
        .get_usize("max_bytes")
        .unwrap_or(DEFAULT_MAX_READ_BYTES)
        .clamp(1024, HARD_MAX_READ_BYTES);
    let want_base64 = req.get_bool("base64").unwrap_or(false);
    let start_line = req.get_usize("start_line").unwrap_or(0);
    let max_lines = req.get_usize("max_lines").unwrap_or(0);

    let meta = fs::metadata(&path)
        .map_err(|e| ("IO_ERROR".into(), format!("read stat failed: {}", e)))?;
    if !meta.is_file() {
        return Err(("NOT_A_FILE".into(), format!("not a regular file: {}", raw)));
    }
    let total_bytes = meta.len();
    if total_bytes as usize > max_bytes && start_line == 0 {
        return Err((
            "FILE_TOO_LARGE".into(),
            format!("file exceeds max_bytes limit ({} > {})", total_bytes, max_bytes),
        ));
    }

    let bytes = fs::read(&path)
        .map_err(|e| ("IO_ERROR".into(), format!("read file failed: {}", e)))?;
    let hash = sha256_hex(&bytes);
    let probe_len = bytes.len().min(8192);
    let is_binary = bytes[..probe_len].contains(&0);

    let mut jb = JsonBuf::new();
    if want_base64 || is_binary {
        let encoded = base64_encode(&bytes);
        jb.obj(|o| {
            o.str("path", &display_path(&path));
            o.str("encoding", "base64");
            o.str("content", &encoded);
            o.bool("is_binary", is_binary);
            o.u64("total_bytes", total_bytes);
            o.u64("total_lines", 0);
            o.bool("truncated", false);
            o.str("sha256", &hash);
        });
        return Ok(jb.into_bytes());
    }

    let text = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = if bytes.is_empty() {
        Vec::new()
    } else {
        text.strip_suffix('\n').unwrap_or(&text).split('\n').collect()
    };
    let total_lines = all_lines.len() as u64;

    let (slice_text, truncated) = if start_line > 0 || max_lines > 0 {
        let s_idx = start_line.saturating_sub(1).min(all_lines.len());
        let e_idx = if max_lines > 0 {
            (s_idx + max_lines).min(all_lines.len())
        } else {
            all_lines.len()
        };
        let mut joined = all_lines[s_idx..e_idx].join("\n");
        let mut trunc = e_idx < all_lines.len();
        if joined.len() > max_bytes {
            let mut cut = max_bytes;
            while cut > 0 && !joined.is_char_boundary(cut) {
                cut -= 1;
            }
            joined.truncate(cut);
            trunc = true;
        }
        (joined, trunc)
    } else {
        (text.into_owned(), false)
    };

    jb.obj(|o| {
        o.str("path", &display_path(&path));
        o.str("encoding", "utf8");
        o.str("content", &slice_text);
        o.bool("is_binary", false);
        o.u64("total_bytes", total_bytes);
        o.u64("total_lines", total_lines);
        o.bool("truncated", truncated);
        o.str("sha256", &hash);
    });
    Ok(jb.into_bytes())
}

pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create parent dir failed: {}", e))?;
        }
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let nonce = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{}.proma-tmp-{}-{}", fname, std::process::id(), nonce));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp file failed: {}", e));
    }

    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp_path, meta.permissions());
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, data).map_err(|e2| format!("write failed ({}; fallback: {})", e, e2))?;
    }
    Ok(())
}

pub fn handle_write(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let content = req
        .get_str("content")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'content'".into()))?;
    let is_base64 = req.get_bool("base64").unwrap_or(false);
    let path = expand_user_path(raw);

    let data = if is_base64 {
        base64_decode(content).map_err(|e| ("INVALID_PARAM".into(), e))?
    } else {
        content.as_bytes().to_vec()
    };

    atomic_write_bytes(&path, &data).map_err(|e| ("IO_ERROR".into(), e))?;
    let hash = sha256_hex(&data);

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("path", &display_path(&path));
        o.u64("bytes_written", data.len() as u64);
        o.str("sha256", &hash);
    });
    Ok(jb.into_bytes())
}

pub fn handle_edit(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let edits_arr = req
        .get("edits")
        .and_then(JsonVal::as_arr)
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'edits' array".into()))?;
    if edits_arr.is_empty() {
        return Err(("INVALID_PARAM".into(), "'edits' must not be empty".into()));
    }
    let expected_sha = req.get_str("expected_sha256");
    let path = expand_user_path(raw);

    let orig_bytes = fs::read(&path)
        .map_err(|e| ("IO_ERROR".into(), format!("read file failed: {}", e)))?;
    let orig_sha = sha256_hex(&orig_bytes);
    if let Some(exp) = expected_sha {
        if !exp.eq_ignore_ascii_case(&orig_sha) {
            return Err((
                "SHA_MISMATCH".into(),
                format!("file modified concurrently (expected {}, actual {})", exp, orig_sha),
            ));
        }
    }

    let mut text = String::from_utf8(orig_bytes)
        .map_err(|_| ("BINARY_FILE".into(), "file is not valid UTF-8".into()))?;

    let mut replacements: u64 = 0;
    for (idx, item) in edits_arr.iter().enumerate() {
        let old_text = item
            .get_str("old_text")
            .ok_or_else(|| ("INVALID_PARAM".into(), format!("edit[{}] missing 'old_text'", idx)))?;
        let new_text = item
            .get_str("new_text")
            .ok_or_else(|| ("INVALID_PARAM".into(), format!("edit[{}] missing 'new_text'", idx)))?;
        let replace_all = item.get_bool("replace_all").unwrap_or(false);
        if old_text.is_empty() {
            return Err(("INVALID_PARAM".into(), format!("edit[{}] 'old_text' is empty", idx)));
        }
        let count = text.matches(old_text).count();
        if count == 0 {
            return Err((
                "MATCH_NOT_FOUND".into(),
                format!("edit[{}]: old_text not found in {}", idx, raw),
            ));
        }
        if count > 1 && !replace_all {
            return Err((
                "MATCH_AMBIGUOUS".into(),
                format!(
                    "edit[{}]: old_text matched {} times in {} (provide more context or set replace_all=true)",
                    idx, count, raw
                ),
            ));
        }
        if replace_all {
            text = text.replace(old_text, new_text);
            replacements += count as u64;
        } else {
            text = text.replacen(old_text, new_text, 1);
            replacements += 1;
        }
    }

    let new_bytes = text.as_bytes();
    atomic_write_bytes(&path, new_bytes).map_err(|e| ("IO_ERROR".into(), e))?;
    let new_sha = sha256_hex(new_bytes);

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("path", &display_path(&path));
        o.u64("bytes_written", new_bytes.len() as u64);
        o.str("sha256", &new_sha);
        o.u64("replacements", replacements);
    });
    Ok(jb.into_bytes())
}

pub fn handle_mkdir(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let path = expand_user_path(raw);
    fs::create_dir_all(&path)
        .map_err(|e| ("IO_ERROR".into(), format!("mkdir failed: {}", e)))?;
    let resolved = fs::canonicalize(&path).unwrap_or(path);
    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("path", &display_path(&resolved));
    });
    Ok(jb.into_bytes())
}

pub fn handle_move(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let from_raw = req
        .get_str("from")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'from'".into()))?;
    let to_raw = req
        .get_str("to")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'to'".into()))?;
    let from = expand_user_path(from_raw);
    let to = expand_user_path(to_raw);
    if let Some(parent) = to.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    fs::rename(&from, &to).map_err(|e| ("IO_ERROR".into(), format!("move failed: {}", e)))?;
    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("from", &display_path(&from));
        o.str("to", &display_path(&to));
    });
    Ok(jb.into_bytes())
}

pub fn handle_delete(req: &JsonVal) -> Result<Vec<u8>, (String, String)> {
    let raw = req
        .get_str("path")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'path'".into()))?;
    let recursive = req.get_bool("recursive").unwrap_or(false);
    let path = expand_user_path(raw);

    let meta = fs::symlink_metadata(&path)
        .map_err(|e| ("IO_ERROR".into(), format!("delete stat failed: {}", e)))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        if recursive {
            fs::remove_dir_all(&path)
                .map_err(|e| ("IO_ERROR".into(), format!("remove_dir_all failed: {}", e)))?;
        } else {
            fs::remove_dir(&path)
                .map_err(|e| ("IO_ERROR".into(), format!("remove_dir failed: {}", e)))?;
        }
    } else {
        fs::remove_file(&path)
            .map_err(|e| ("IO_ERROR".into(), format!("remove_file failed: {}", e)))?;
    }

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("path", &display_path(&path));
        o.bool("deleted", true);
    });
    Ok(jb.into_bytes())
}
