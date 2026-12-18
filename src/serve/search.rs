//! Fast in-process `SEARCH_GREP` and `SEARCH_FIND` for `flash-sh --serve` (FSH2).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use regex::bytes::RegexBuilder;

use super::fs::{display_path, expand_user_path, mtime_ms};
use super::json::{JsonBuf, JsonVal};

const DEFAULT_MAX_MATCHES: usize = 200;
const HARD_MAX_MATCHES: usize = 5000;
const MAX_GREP_FILE_BYTES: u64 = 4 * 1024 * 1024;
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".hg", ".svn", "__pycache__"];

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn should_skip_dir(name: &str, include_hidden: bool) -> bool {
    if SKIP_DIRS.contains(&name) {
        return true;
    }
    if !include_hidden && name.starts_with('.') {
        return true;
    }
    false
}

pub fn handle_grep(req: &JsonVal, cancel: &Arc<AtomicBool>) -> Result<Vec<u8>, (String, String)> {
    let root_raw = req.get_str("root").unwrap_or(".");
    let pattern = req
        .get_str("pattern")
        .ok_or_else(|| ("INVALID_PARAM".into(), "missing 'pattern'".into()))?;
    if pattern.is_empty() {
        return Err(("INVALID_PARAM".into(), "'pattern' must not be empty".into()));
    }
    let use_regex = req.get_bool("regex").unwrap_or(true);
    let ignore_case = req.get_bool("ignore_case").unwrap_or(false);
    let include_hidden = req.get_bool("include_hidden").unwrap_or(false);
    let glob_filter = req.get_str("glob").filter(|s| !s.is_empty());
    let max_matches = req
        .get_usize("max_matches")
        .unwrap_or(DEFAULT_MAX_MATCHES)
        .clamp(1, HARD_MAX_MATCHES);

    let re_pattern = if use_regex {
        pattern.to_string()
    } else {
        regex::escape(pattern)
    };
    let re = RegexBuilder::new(&re_pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| ("INVALID_REGEX".into(), format!("invalid pattern: {}", e)))?;

    let root = expand_user_path(root_raw);
    let root = fs::canonicalize(&root).unwrap_or(root);

    struct MatchRow {
        path: String,
        line: u64,
        column: u64,
        text: String,
    }

    let mut matches: Vec<MatchRow> = Vec::new();
    let mut files_searched: u64 = 0;
    let mut truncated = false;
    let mut stack: Vec<PathBuf> = vec![root];

    while let Some(curr) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(("CANCELLED".into(), "search cancelled".into()));
        }
        let Ok(meta) = fs::symlink_metadata(&curr) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let Ok(rd) = fs::read_dir(&curr) else {
                continue;
            };
            let mut children: Vec<PathBuf> = Vec::new();
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                if name == "." || name == ".." {
                    continue;
                }
                let p = item.path();
                let Ok(m) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if m.is_dir() {
                    if !should_skip_dir(&name, include_hidden) {
                        children.push(p);
                    }
                } else if m.is_file() {
                    if !include_hidden && name.starts_with('.') {
                        continue;
                    }
                    if let Some(g) = glob_filter {
                        if !glob_match(g, &name) {
                            continue;
                        }
                    }
                    children.push(p);
                }
            }
            children.sort();
            for p in children.into_iter().rev() {
                stack.push(p);
            }
            continue;
        }

        if !meta.is_file() || meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&curr) else {
            continue;
        };
        let probe = bytes.len().min(8192);
        if bytes[..probe].contains(&0) {
            continue;
        }
        files_searched += 1;
        let path_str = display_path(&curr);

        for (idx, line_bytes) in bytes.split(|&b| b == b'\n').enumerate() {
            let clean = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
            if let Some(m) = re.find(clean) {
                let mut line_str = String::from_utf8_lossy(clean).into_owned();
                if line_str.len() > 512 {
                    let mut cut = 512;
                    while cut > 0 && !line_str.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    line_str.truncate(cut);
                }
                matches.push(MatchRow {
                    path: path_str.clone(),
                    line: (idx + 1) as u64,
                    column: (m.start() + 1) as u64,
                    text: line_str,
                });
                if matches.len() >= max_matches {
                    truncated = true;
                    break;
                }
            }
        }
        if truncated {
            break;
        }
    }

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.u64("files_searched", files_searched);
        o.bool("truncated", truncated);
        o.arr("matches", |arr| {
            for row in &matches {
                arr.obj(|mo| {
                    mo.str("path", &row.path);
                    mo.u64("line", row.line);
                    mo.u64("column", row.column);
                    mo.str("text", &row.text);
                });
            }
        });
    });
    Ok(jb.into_bytes())
}

pub fn handle_find(req: &JsonVal, cancel: &Arc<AtomicBool>) -> Result<Vec<u8>, (String, String)> {
    let root_raw = req.get_str("root").unwrap_or(".");
    let pattern = req.get_str("pattern").unwrap_or("*");
    let kind = req.get_str("kind").unwrap_or("all");
    let include_hidden = req.get_bool("include_hidden").unwrap_or(false);
    let max_results = req
        .get_usize("max_results")
        .unwrap_or(DEFAULT_MAX_MATCHES)
        .clamp(1, HARD_MAX_MATCHES);

    let has_wild = pattern.contains('*') || pattern.contains('?');
    let lower_pat = pattern.to_lowercase();

    let root = expand_user_path(root_raw);
    let root = fs::canonicalize(&root).unwrap_or(root);

    struct FindRow {
        path: String,
        name: String,
        is_dir: bool,
        size: u64,
        mtime: Option<u64>,
    }

    let mut entries: Vec<FindRow> = Vec::new();
    let mut truncated = false;
    let mut stack: Vec<PathBuf> = vec![root.clone()];

    while let Some(curr) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(("CANCELLED".into(), "find cancelled".into()));
        }
        let Ok(rd) = fs::read_dir(&curr) else {
            continue;
        };
        let mut children: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if name == "." || name == ".." {
                continue;
            }
            let p = item.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() && should_skip_dir(&name, include_hidden) {
                continue;
            }
            if !m.is_dir() && !include_hidden && name.starts_with('.') {
                continue;
            }
            children.push((name, p, m));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, p, m) in children.into_iter().rev() {
            let is_dir = m.is_dir();
            if is_dir {
                stack.push(p.clone());
            }
            let kind_ok = match kind {
                "file" => m.is_file(),
                "dir" => is_dir,
                _ => true,
            };
            if !kind_ok {
                continue;
            }
            let matched = if has_wild {
                glob_match(&lower_pat, &name.to_lowercase())
            } else {
                name.to_lowercase().contains(&lower_pat)
            };
            if matched {
                entries.push(FindRow {
                    path: display_path(&p),
                    name,
                    is_dir,
                    size: if is_dir { 0 } else { m.len() },
                    mtime: mtime_ms(&m),
                });
                if entries.len() >= max_results {
                    truncated = true;
                    break;
                }
            }
        }
        if truncated {
            break;
        }
    }

    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.bool("truncated", truncated);
        o.arr("entries", |arr| {
            for e in &entries {
                arr.obj(|eo| {
                    eo.str("path", &e.path);
                    eo.str("name", &e.name);
                    eo.bool("is_dir", e.is_dir);
                    eo.u64("size", e.size);
                    eo.opt_u64("mtime_ms", e.mtime);
                });
            }
        });
    });
    Ok(jb.into_bytes())
}
