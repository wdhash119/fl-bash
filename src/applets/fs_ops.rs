//! Lean, zero-extra-dep, in-process filesystem applets:
//! `mkdir`, `rm`, `rmdir`, `cp`, `mv`, `touch`, `ls`, `ln`, `realpath`, `mktemp`, `du`.
use crate::applets::sys_ops;
use crate::path;
use crate::shell::Io;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn io_err(e: &std::io::Error) -> String {
    crate::shell::io_err_text(e)
}

#[cold]
#[inline(never)]
fn err_act(io: &Io, pfx: &str, p: &str, e: &std::io::Error) {
    io.errf(format_args!("{} '{}': {}\n", pfx, p, io_err(e)));
}

/// Prompt on stderr and read one line from fd 0; returns true iff response starts with 'y'/'Y'.
/// At EOF (non-interactive / /dev/null / tool calls), safely returns false.
#[inline(never)]
fn confirm_prompt(io: &Io, prompt: std::fmt::Arguments<'_>) -> bool {
    crate::shell::flush_out();
    io.errf(prompt);
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    if let Some(mut f) = io.fds[0].as_deref() {
        loop {
            match f.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    line.push(b[0]);
                    if b[0] == b'\n' {
                        break;
                    }
                }
            }
        }
    }
    matches!(line.first(), Some(b'y' | b'Y'))
}

#[cfg(not(unix))]
fn is_win_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.ends_with(".bat") || lower.ends_with(".cmd") || lower.ends_with(".com")
}

fn clear_readonly(p: &Path) {
    if let Ok(m) = fs::symlink_metadata(p) {
        let mut perms = m.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(p, perms);
        }
    }
}

/// Return `(dev/volume, ino/file_index, nlink)` for `p` (`follow` = follow symlinks).
fn file_id_nlink(p: &Path, follow: bool) -> Option<(u64, u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = if follow { fs::metadata(p) } else { fs::symlink_metadata(p) }.ok()?;
        Some((m.dev(), m.ino(), m.nlink()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let flags = FILE_FLAG_BACKUP_SEMANTICS | if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(h, &mut info) };
        unsafe { CloseHandle(h) };
        if ok == 0 {
            return None;
        }
        let idx = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Some((info.dwVolumeSerialNumber as u64, idx, info.nNumberOfLinks as u64))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (p, follow);
        None
    }
}

pub(crate) fn same_file_id(a: &Path, b: &Path, follow_a: bool, follow_b: bool) -> bool {
    match (file_id_nlink(a, follow_a), file_id_nlink(b, follow_b)) {
        (Some((d1, i1, _)), Some((d2, i2, _))) => d1 == d2 && i1 == i2,
        _ => false,
    }
}

fn same_dir_entry(a: &Path, b: &Path) -> bool {
    let na = path::normalize(a);
    let nb = path::normalize(b);
    let (Some(fa), Some(fb)) = (na.file_name(), nb.file_name()) else {
        return false;
    };
    let name_eq = if path::IS_WIN {
        fa.to_string_lossy().eq_ignore_ascii_case(&fb.to_string_lossy())
    } else {
        fa == fb
    };
    if !name_eq {
        return false;
    }
    let pa = na.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let pb = nb.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    same_file_id(pa, pb, true, true)
}

// ========================================================================= mkdir

fn parse_mkdir_mode(ms: &str) -> Result<u32, String> {
    if !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()) {
        if !ms.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(format!("invalid mode '{}'", ms));
        }
        return u32::from_str_radix(ms, 8)
            .ok()
            .filter(|&m| m <= 0o7777)
            .ok_or_else(|| format!("invalid mode '{}'", ms));
    }
    crate::builtins::apply_symbolic_mode(0o777, ms, crate::umask::effective(), true)
}

#[inline(never)]
pub fn mkdir(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut parents, mut verbose) = (false, false);
    let mut mode: Option<u32> = None;
    let mut dirs = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--parents" {
                parents = true;
            } else if a == "--verbose" {
                verbose = true;
            } else if a == "-m" || a == "--mode" {
                i += 1;
                let Some(ms) = args.get(i) else {
                    io.errf(format_args!("mkdir: option '{}' requires an argument\n", a));
                    return 1;
                };
                match parse_mkdir_mode(ms) {
                    Ok(m) => mode = Some(m),
                    Err(e) => { crate::applets::err_msg(io, "mkdir", &(e)); return 1; }
                }
            } else if let Some(ms) = a.strip_prefix("--mode=") {
                match parse_mkdir_mode(ms) {
                    Ok(m) => mode = Some(m),
                    Err(e) => { crate::applets::err_msg(io, "mkdir", &(e)); return 1; }
                }
            } else if !a.starts_with("--") {
                let bytes = a.as_bytes();
                let mut k = 1;
                while k < bytes.len() {
                    match bytes[k] {
                        b'p' => parents = true,
                        b'v' => verbose = true,
                        b'm' => {
                            let ms = if k + 1 < bytes.len() {
                                Some(&a[k + 1..])
                            } else {
                                i += 1;
                                args.get(i).map(|s| s.as_str())
                            };
                            let Some(ms) = ms else {
                                io.err("mkdir: option requires an argument -- 'm'\n");
                                return 1;
                            };
                            match parse_mkdir_mode(ms) {
                                Ok(m) => mode = Some(m),
                                Err(e) => { crate::applets::err_msg(io, "mkdir", &(e)); return 1; }
                            }
                            break;
                        }
                        c => {
                            crate::applets::err_invalid_opt(io, "mkdir", c as char);
                            return 1;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "mkdir", a);
                return 1;
            }
        } else {
            dirs.push(a.to_string());
        }
        i += 1;
    }
    if dirs.is_empty() {
        io.err("mkdir: missing operand\n");
        return 1;
    }
    let mut st = 0;
    for d in dirs {
        if d.is_empty() {
            err_act(io, "mkdir: cannot create directory", &d, &std::io::Error::from(std::io::ErrorKind::NotFound));
            st = 1;
            continue;
        }
        let p = path::resolve(cwd, &d);
        if parents {
            // Walk components preserving original display slices (never rewriting `\` on Unix)
            // and giving intermediate directories u+wx under restrictive umask (POSIX / GNU).
            // Decode shell raw-byte tunnel first so Windows DBCS trail byte 0x5C (`\`) is never
            // split as a path separator, and resolve each slice with `resolve_decoded` so literal
            // PUA-B characters are never double-decoded.
            let d_dec = path::decode_path(&d);
            let is_sep = |b: u8| b == b'/' || (path::IS_WIN && b == b'\\');
            let bytes = d_dec.as_bytes();
            let mut pos = 0usize;
            if path::IS_WIN && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                pos = 2;
            }
            while pos < bytes.len() && is_sep(bytes[pos]) {
                pos += 1;
            }
            let mut comps: Vec<&str> = Vec::new();
            while pos < bytes.len() {
                while pos < bytes.len() && !is_sep(bytes[pos]) {
                    pos += 1;
                }
                let end = pos;
                while pos < bytes.len() && is_sep(bytes[pos]) {
                    pos += 1;
                }
                if pos < bytes.len() {
                    comps.push(&d_dec[..end]);
                } else {
                    comps.push(&d_dec);
                }
            }
            let last_idx = comps.len().saturating_sub(1);
            for (ci, cur_disp) in comps.iter().enumerate() {
                let is_last = ci == last_idx;
                let cur_p = path::resolve_decoded(cwd, cur_disp);
                if cur_p.is_dir() {
                    continue;
                }
                if ci == 0 {
                    if let Some(par) = cur_p.parent() {
                        if !par.as_os_str().is_empty() && !par.is_dir() {
                            let _ = create_dir_all_masked(par);
                        }
                    }
                }
                match fs::create_dir(&cur_p) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let eff = crate::umask::effective();
                            if !is_last {
                                let m = (0o777 & !eff) | 0o300;
                                let _ = fs::set_permissions(&cur_p, fs::Permissions::from_mode(m));
                            } else if let Some(m) = mode {
                                let _ = fs::set_permissions(&cur_p, fs::Permissions::from_mode(m));
                            } else {
                                crate::umask::fix_new_path(&cur_p, true);
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = (mode, is_last);
                        }
                        if verbose {
                            io.outf(format_args!("mkdir: created directory '{}'\n", cur_disp));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && cur_p.is_dir() => {}
                    Err(e) => {
                        err_act(io, "mkdir: cannot create directory", cur_disp, &e);
                        st = 1;
                        break;
                    }
                }
            }
            continue;
        }
        match fs::create_dir(&p) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Some(m) = mode {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(m));
                    } else {
                        crate::umask::fix_new_path(&p, true);
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = mode;
                }
                if verbose {
                    io.outf(format_args!("mkdir: created directory '{}'\n", d));
                }
            }
            Err(e) => {
                err_act(io, "mkdir: cannot create directory", &d, &e);
                st = 1;
            }
        }
    }
    st
}

// ========================================================================= rmdir

#[inline(never)]
pub fn rmdir(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut parents, mut ignore_non_empty, mut verbose) = (false, false, false);
    let mut dirs = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            match a.as_str() {
                "-p" | "--parents" => parents = true,
                "-v" | "--verbose" => verbose = true,
                "--ignore-fail-on-non-empty" => ignore_non_empty = true,
                s if !s.starts_with("--") => {
                    for c in s[1..].chars() {
                        match c {
                            'p' => parents = true,
                            'v' => verbose = true,
                            _ => {
                                crate::applets::err_invalid_opt(io, "rmdir", c);
                                return 1;
                            }
                        }
                    }
                }
                _ => {
                    crate::applets::err_unrec_opt(io, "rmdir", a);
                    return 1;
                }
            }
        } else {
            dirs.push(a.clone());
        }
    }
    if dirs.is_empty() {
        io.err("rmdir: missing operand\n");
        return 1;
    }
    let is_sep = |c: char| c == '/' || (path::IS_WIN && c == '\\');
    let mut st = 0;
    for d in dirs {
        let mut cur_disp = path::decode_path(&d).into_owned();
        loop {
            if verbose {
                io.outf(format_args!("rmdir: removing directory, '{}'\n", cur_disp));
            }
            let trimmed = cur_disp.trim_end_matches(is_sep);
            let is_dot = trimmed == "."
                || trimmed.ends_with("/.")
                || (path::IS_WIN && trimmed.ends_with("\\."));
            let res = if is_dot {
                Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid argument"))
            } else {
                let p = path::resolve_decoded(cwd, &cur_disp);
                fs::remove_dir(&p)
            };
            match res {
                Ok(()) => {}
                Err(e) => {
                    let non_empty = e.kind() == std::io::ErrorKind::DirectoryNotEmpty || e.raw_os_error() == Some(145);
                    if !(ignore_non_empty && non_empty) {
                        err_act(io, "rmdir: failed to remove", &cur_disp, &e);
                        st = 1;
                    }
                    break;
                }
            }
            if !parents {
                break;
            }
            let next_disp = match trimmed.rfind(is_sep) {
                Some(0) => None,
                Some(idx) => {
                    let par_s = trimmed[..idx].trim_end_matches(is_sep);
                    if par_s.is_empty() { None } else { Some(par_s.to_string()) }
                }
                None => None,
            };
            match next_disp {
                Some(nd) => cur_disp = nd,
                None => break,
            }
        }
    }
    st
}

// ========================================================================= rm

#[cfg(unix)]
type RmFsDev = u64;
#[cfg(not(unix))]
type RmFsDev = Option<std::ffi::OsString>;

fn rm_fs_dev(p: &Path, meta: &fs::Metadata) -> RmFsDev {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = p;
        meta.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        canon.components().next().map(|c| c.as_os_str().to_os_string())
    }
}

fn remove_tree(p: &Path, force: bool) -> std::io::Result<()> {
    remove_tree_dev(p, None, force, false, None, None)
}

fn remove_tree_dev(p: &Path, disp: Option<&str>, force: bool, verbose: bool, root_dev: Option<&RmFsDev>, io: Option<&Io>) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        clear_readonly(p);
        #[cfg(windows)]
        let r = fs::remove_file(p).or_else(|_| fs::remove_dir(p));
        #[cfg(not(windows))]
        let r = fs::remove_file(p);
        if r.is_ok() && verbose {
            if let (Some(io), Some(d)) = (io, disp) {
                io.outf(format_args!("removed '{}'\n", d));
            }
        }
        return r;
    }
    if ft.is_dir() {
        if let Some(rdev) = root_dev {
            if rm_fs_dev(p, &meta) != *rdev {
                if let (Some(io), Some(d)) = (io, disp) {
                    io.errf(format_args!("rm: skipping '{}', since it's on a different device\n", d));
                }
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "different file system"));
            }
        }
        clear_readonly(p);
        // read the whole directory first and close it before going down: holding one open
        // directory per level ran out of descriptors ("Too many open files") on deep trees
        let names: Vec<PathBuf> = fs::read_dir(p)?
            .map(|e| e.map(|e| path::win_verbatim_if_trailing(e.path())))
            .collect::<std::io::Result<_>>()?;
        let mut first_err: Option<std::io::Error> = None;
        for child in names {
            let child_disp = disp.map(|d| join_disp(d, &child.file_name().unwrap_or_default().to_string_lossy()));
            if let Err(e) = remove_tree_dev(&child, child_disp.as_deref(), force, verbose, root_dev, io) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        let r = fs::remove_dir(p);
        if r.is_ok() && verbose {
            if let (Some(io), Some(d)) = (io, disp) {
                io.outf(format_args!("removed directory '{}'\n", d));
            }
        }
        r
    } else {
        clear_readonly(p);
        let r = fs::remove_file(p);
        if r.is_ok() && verbose {
            if let (Some(io), Some(d)) = (io, disp) {
                io.outf(format_args!("removed '{}'\n", d));
            }
        }
        r
    }
}

fn remove_tree_interactive(p: &Path, disp: &str, force: bool, verbose: bool, root_dev: Option<&RmFsDev>, io: &Io) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        if !confirm_prompt(io, format_args!("rm: remove symbolic link '{}'? ", disp)) {
            return Ok(());
        }
        clear_readonly(p);
        #[cfg(windows)]
        let r = fs::remove_file(p).or_else(|_| fs::remove_dir(p));
        #[cfg(not(windows))]
        let r = fs::remove_file(p);
        if r.is_ok() && verbose {
            io.outf(format_args!("removed '{}'\n", disp));
        }
        return r;
    }
    if ft.is_dir() {
        if let Some(rdev) = root_dev {
            if rm_fs_dev(p, &meta) != *rdev {
                io.errf(format_args!("rm: skipping '{}', since it's on a different device\n", disp));
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "different file system"));
            }
        }
        let mut ents: Vec<_> = fs::read_dir(p)?.filter_map(|e| e.ok()).collect();
        if !ents.is_empty() {
            if !confirm_prompt(io, format_args!("rm: descend into directory '{}'? ", disp)) {
                return Ok(());
            }
            crate::applets::sort_dir_entries(&mut ents);
            for ent in ents {
                let name = ent.file_name().to_string_lossy().to_string();
                let child_disp = join_disp(disp, &name);
                let child_p = path::win_verbatim_if_trailing(ent.path());
                remove_tree_interactive(&child_p, &child_disp, force, verbose, root_dev, io)?;
            }
        }
        if !confirm_prompt(io, format_args!("rm: remove directory '{}'? ", disp)) {
            return Ok(());
        }
        clear_readonly(p);
        let r = fs::remove_dir(p);
        if r.is_ok() && verbose {
            io.outf(format_args!("removed directory '{}'\n", disp));
        }
        r
    } else {
        if !confirm_prompt(io, format_args!("rm: remove regular file '{}'? ", disp)) {
            return Ok(());
        }
        clear_readonly(p);
        let r = fs::remove_file(p);
        if r.is_ok() && verbose {
            io.outf(format_args!("removed '{}'\n", disp));
        }
        r
    }
}

#[inline(never)]
pub fn rm(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut recursive, mut force, mut dir_ok, mut verbose) = (false, false, false, false);
    let mut interactive: u8 = 0; // 0=never, 1=-I (once), 2=-i (always)
    let mut no_preserve_root = false;
    let mut one_fs = false;
    let mut files = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            match a.as_str() {
                "--recursive" => recursive = true,
                "--force" => { force = true; interactive = 0; }
                "--dir" => dir_ok = true,
                "--verbose" => verbose = true,
                "--interactive" => { interactive = 2; force = false; }
                "--no-preserve-root" => no_preserve_root = true,
                "--preserve-root" => no_preserve_root = false,
                "--one-file-system" => one_fs = true,
                s if s.starts_with("--interactive=") => {
                    match &s["--interactive=".len()..] {
                        "" | "always" | "yes" => { interactive = 2; force = false; }
                        "once" => { interactive = 1; force = false; }
                        "never" | "no" | "none" => { interactive = 0; }
                        other => {
                            crate::applets::err_arg_for(io, "rm", &(other), "--interactive");
                            return 1;
                        }
                    }
                }
                s if !s.starts_with("--") => {
                    for c in s[1..].chars() {
                        match c {
                            'r' | 'R' => recursive = true,
                            'f' => { force = true; interactive = 0; }
                            'd' => dir_ok = true,
                            'v' => verbose = true,
                            'i' => { interactive = 2; force = false; }
                            'I' => { interactive = 1; force = false; }
                            _ => {
                                crate::applets::err_invalid_opt(io, "rm", c);
                                return 1;
                            }
                        }
                    }
                }
                _ => {
                    crate::applets::err_unrec_opt(io, "rm", a);
                    return 1;
                }
            }
        } else {
            files.push(a.clone());
        }
    }
    if files.is_empty() {
        if force {
            return 0;
        }
        io.err("rm: missing operand\n");
        return 1;
    }
    if interactive == 1 && (recursive || files.len() > 3) {
        if !confirm_prompt(io, format_args!("rm: remove {} argument{}? ", files.len(), if files.len() == 1 { "" } else { "s" })) {
            return 0;
        }
    }
    let mut st = 0;
    for f in files {
        // GNU rm: never `.` or `..` (also `dir/.`, `../..`), and with -r never the root
        if is_dot_or_dotdot(&f) {
            crate::applets::err_val(io, "rm", "refusing to remove '.' or '..' directory: skipping", &(f));
            st = 1;
            continue;
        }
        let p = path::resolve(cwd, &f);
        if recursive && !no_preserve_root && is_root_dir(&p) {
            if f == "/" {
                io.err("rm: it is dangerous to operate recursively on '/'\n");
            } else {
                io.errf(format_args!("rm: it is dangerous to operate recursively on '{}' (same as '/')\n", f));
            }
            io.err("rm: use --no-preserve-root to override this failsafe\n");
            st = 1;
            continue;
        }
        let meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                err_act(io, "rm: cannot remove", &f, &e);
                st = 1;
                continue;
            }
        };
        let ft = meta.file_type();
        let root_dev = if one_fs { Some(rm_fs_dev(&p, &meta)) } else { None };
        if interactive == 2 {
            if ft.is_dir() && !ft.is_symlink() {
                if recursive {
                    if let Err(e) = remove_tree_interactive(&p, &f, force, verbose, root_dev.as_ref(), io) {
                        if e.kind() != std::io::ErrorKind::Other {
                            err_act(io, "rm: cannot remove", &f, &e);
                        }
                        st = 1;
                    }
                    continue;
                } else if dir_ok {
                    if !confirm_prompt(io, format_args!("rm: remove directory '{}'? ", f)) {
                        continue;
                    }
                } else {
                    io.errf(format_args!("rm: cannot remove '{}': Is a directory\n", f));
                    st = 1;
                    continue;
                }
            } else {
                let kind = if ft.is_symlink() { "symbolic link" } else { "regular file" };
                if !confirm_prompt(io, format_args!("rm: remove {} '{}'? ", kind, f)) {
                    continue;
                }
            }
        }
        let res = if ft.is_symlink() {
            clear_readonly(&p);
            #[cfg(windows)]
            {
                fs::remove_file(&p).or_else(|_| fs::remove_dir(&p))
            }
            #[cfg(not(windows))]
            {
                fs::remove_file(&p)
            }
        } else if ft.is_dir() {
            if recursive {
                remove_tree_dev(&p, Some(&f), force, verbose, root_dev.as_ref(), Some(io))
            } else if dir_ok {
                fs::remove_dir(&p)
            } else {
                io.errf(format_args!("rm: cannot remove '{}': Is a directory\n", f));
                st = 1;
                continue;
            }
        } else {
            if force {
                clear_readonly(&p);
            }
            fs::remove_file(&p)
        };
        match res {
            Ok(()) => {
                if verbose && !(ft.is_dir() && !ft.is_symlink() && recursive) {
                    if ft.is_dir() && !ft.is_symlink() {
                        io.outf(format_args!("removed directory '{}'\n", f));
                    } else {
                        io.outf(format_args!("removed '{}'\n", f));
                    }
                }
            }
            Err(e) => {
                if !(one_fs && e.kind() == std::io::ErrorKind::Other) {
                    err_act(io, "rm: cannot remove", &f, &e);
                }
                st = 1;
            }
        }
    }
    st
}

// ========================================================================= cp

#[derive(Clone, Copy, PartialEq, Eq)]
enum CpInter {
    Default,
    Ask,
    No,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CpUpd {
    All,
    Older,
    None,
    NoneFail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CpDeref {
    Default,
    Never,
    CmdLine,
    Always,
}

#[derive(Clone)]
struct CpOpts {
    recursive: bool,
    force: bool,
    remove_destination: bool,
    inter: CpInter,
    upd: CpUpd,
    preserve_mode: bool,
    preserve_times: bool,
    preserve_links: bool,
    verbose: bool,
    deref: CpDeref,
    backup: BackupMode,
    backup_suffix: String,
}

enum CopyErr {
    Msg(String),
    SilentFail,
}

impl From<String> for CopyErr {
    fn from(s: String) -> Self {
        CopyErr::Msg(s)
    }
}

#[inline(never)]
fn join_disp(base: &str, name: &str) -> String {
    let mut s = String::with_capacity(base.len() + name.len() + 1);
    s.push_str(base);
    if !(base.ends_with('/') || base.ends_with('\\')) {
        s.push('/');
    }
    s.push_str(name);
    s
}

/// `mkdir -p`: every directory it creates gets the shell's umask (see umask.rs).
fn create_dir_all_masked(p: &Path) -> std::io::Result<()> {
    if crate::umask::override_mask().is_none() {
        return fs::create_dir_all(p);
    }
    let mut missing = Vec::new();
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.as_os_str().is_empty() || c.is_dir() {
            break;
        }
        missing.push(c.to_path_buf());
        cur = c.parent();
    }
    fs::create_dir_all(p)?;
    for d in missing {
        crate::umask::fix_new_path(&d, true);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn same_file_msg(a: &str, b: &str) -> String {
    format!("'{}' and '{}' are the same file", a, b)
}

#[cold]
#[inline(never)]
fn copy_io_err(pfx: &str, p: &str, e: &std::io::Error) -> CopyErr {
    CopyErr::Msg(format!("{} '{}': {}", pfx, p, io_err(e)))
}

type HardlinkMap = Vec<((u64, u64), PathBuf)>;

static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unique_sibling_path(dst: &Path, tag: &str) -> PathBuf {
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tok = crate::shell::random_alnum(8);
        let cand = parent.join(format!(".flsh-{}-{}-{}-{}", tag, pid, seq, tok));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    parent.join(format!(".flsh-{}-{}-{}", tag, pid, seq))
}

fn normalize_backup_suffix(suffix: &str) -> &str {
    if suffix.is_empty() { "~" } else { suffix }
}

fn compute_backup_path(dst: &Path, mode: BackupMode, suffix: &str) -> PathBuf {
    let eff = normalize_backup_suffix(suffix);
    let mut bp_os = dst.as_os_str().to_os_string();
    match mode {
        BackupMode::Numbered => {
            let n = max_numbered_backup(dst) + 1;
            bp_os.push(format!(".~{}~", n));
        }
        BackupMode::Existing => {
            let max_n = max_numbered_backup(dst);
            if max_n > 0 {
                bp_os.push(format!(".~{}~", max_n + 1));
            } else {
                bp_os.push(eff);
            }
        }
        BackupMode::Simple => bp_os.push(eff),
        BackupMode::None => {}
    }
    PathBuf::from(bp_os)
}

fn backup_conflicts_source(src: Option<&Path>, dst: &Path, bp: &Path, follow_src: bool, extra_sources: &[PathBuf]) -> bool {
    if same_dir_entry(dst, bp) {
        return true;
    }
    if let Some(s) = src {
        if same_dir_entry(s, bp) || same_file_id(s, bp, follow_src, false) {
            return true;
        }
    }
    for es in extra_sources {
        if same_dir_entry(es, bp) || same_file_id(es, bp, follow_src, false) {
            return true;
        }
    }
    false
}

struct StagedBackup {
    dst: PathBuf,
    bp: PathBuf,
    saved_old_bp: Option<PathBuf>,
}

impl StagedBackup {
    fn stage(dst: &Path, bp: &Path, dst_disp: &str) -> Result<Self, String> {
        let dst_is_dir = fs::symlink_metadata(dst)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            .unwrap_or(false);
        let mut saved_old_bp = None;
        if let Ok(bp_meta) = fs::symlink_metadata(bp) {
            let bp_is_dir = !bp_meta.file_type().is_symlink() && bp_meta.file_type().is_dir();
            if bp_is_dir && !dst_is_dir {
                return Err(format!("cannot backup '{}': Is a directory", dst_disp));
            }
            if !bp_is_dir && dst_is_dir {
                return Err(format!("cannot backup '{}': Not a directory", dst_disp));
            }
            if bp_is_dir && dst_is_dir {
                let empty = fs::read_dir(bp).map(|mut rd| rd.next().is_none()).unwrap_or(false);
                if !empty {
                    return Err(format!("cannot backup '{}': Directory not empty", dst_disp));
                }
            }
            let tmp = unique_sibling_path(bp, "bak");
            if let Err(e) = fs::rename(bp, &tmp) {
                return Err(format!("cannot backup '{}': {}", dst_disp, io_err(&e)));
            }
            saved_old_bp = Some(tmp);
        }
        if let Err(e) = fs::rename(dst, bp) {
            if let Some(ref tmp) = saved_old_bp {
                let _ = fs::rename(tmp, bp);
            }
            return Err(format!("cannot backup '{}': {}", dst_disp, io_err(&e)));
        }
        Ok(Self {
            dst: dst.to_path_buf(),
            bp: bp.to_path_buf(),
            saved_old_bp,
        })
    }

    fn commit(self) {
        if let Some(tmp) = self.saved_old_bp {
            clear_readonly(&tmp);
            // Never recursively delete a backup path (non-empty dirs are rejected in `stage`).
            let _ = fs::remove_file(&tmp).or_else(|_| fs::remove_dir(&tmp));
        }
    }

    fn rollback(self) {
        if fs::symlink_metadata(&self.dst).is_ok() {
            clear_readonly(&self.dst);
            let _ = fs::remove_file(&self.dst).or_else(|_| remove_tree(&self.dst, true));
        }
        let _ = fs::rename(&self.bp, &self.dst);
        if let Some(tmp) = self.saved_old_bp {
            let _ = fs::rename(&tmp, &self.bp);
        }
    }
}

fn commit_replace_entry(tmp_new: &Path, dst: &Path) -> std::io::Result<()> {
    if fs::rename(tmp_new, dst).is_ok() {
        return Ok(());
    }
    if fs::symlink_metadata(dst).is_ok() {
        clear_readonly(dst);
        if fs::rename(tmp_new, dst).is_ok() {
            return Ok(());
        }
        let old_tmp = unique_sibling_path(dst, "old");
        fs::rename(dst, &old_tmp)?;
        match fs::rename(tmp_new, dst) {
            Ok(()) => {
                clear_readonly(&old_tmp);
                let _ = fs::remove_file(&old_tmp).or_else(|_| fs::remove_dir(&old_tmp));
                Ok(())
            }
            Err(e) => {
                let _ = fs::rename(&old_tmp, dst);
                Err(e)
            }
        }
    } else {
        fs::rename(tmp_new, dst)
    }
}

fn is_cross_device_err(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    if e.raw_os_error() == Some(17) {
        return true;
    }
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    false
}

fn trailing_dot_component(s: &str) -> Option<&'static str> {
    let dec = path::decode_path(s);
    let trimmed = dec.trim_end_matches(|c| c == '/' || (path::IS_WIN && c == '\\'));
    let last = trimmed.rsplit(|c| c == '/' || (path::IS_WIN && c == '\\')).next().unwrap_or("");
    match last {
        "." => Some("."),
        ".." => Some(".."),
        _ => None,
    }
}

fn stage_cp_backup(
    src: Option<&Path>,
    dst: &Path,
    src_disp: &str,
    dst_disp: &str,
    follow_src: bool,
    opts: &CpOpts,
    extra_sources: &[PathBuf],
) -> Result<Option<StagedBackup>, CopyErr> {
    if opts.backup == BackupMode::None {
        return Ok(None);
    }
    let bp = compute_backup_path(dst, opts.backup, &opts.backup_suffix);
    if backup_conflicts_source(src, dst, &bp, follow_src, extra_sources) {
        return Err(CopyErr::Msg(format!(
            "backing up '{}' might destroy source; '{}' not copied",
            dst_disp, src_disp
        )));
    }
    StagedBackup::stage(dst, &bp, dst_disp).map(Some).map_err(CopyErr::Msg)
}

fn copy_one(src: &Path, dst: &Path, src_disp: &str, dst_disp: &str, opts: &CpOpts, top_level: bool, io: &Io, hlinks: &mut Option<HardlinkMap>, extra_sources: &[PathBuf]) -> Result<(), CopyErr> {
    let deref_here = match opts.deref {
        CpDeref::Always => true,
        CpDeref::CmdLine => top_level,
        CpDeref::Never | CpDeref::Default => false,
    };
    let smeta = if deref_here {
        fs::metadata(src)
    } else {
        fs::symlink_metadata(src)
    }
    .map_err(|e| copy_io_err("cannot stat", src_disp, &e))?;

    if smeta.file_type().is_symlink() && !deref_here {
        let mut dst_exists = false;
        if let Ok(dm) = fs::symlink_metadata(dst) {
            if same_file_id(src, dst, false, false) {
                return Err(CopyErr::Msg(same_file_msg(src_disp, dst_disp)));
            }
            if opts.inter == CpInter::No || opts.upd == CpUpd::None {
                return Ok(());
            }
            if opts.upd == CpUpd::NoneFail {
                return Err(CopyErr::Msg(format!("not replacing '{}'", dst_disp)));
            }
            if opts.inter == CpInter::Ask && !confirm_prompt(io, format_args!("cp: overwrite '{}'? ", dst_disp)) {
                return Err(CopyErr::SilentFail);
            }
            if !dm.file_type().is_symlink() && dm.file_type().is_dir() {
                return Err(CopyErr::Msg(format!("cannot overwrite directory '{}' with non-directory", dst_disp)));
            }
            dst_exists = true;
        }
        let target = fs::read_link(src).map_err(|e| CopyErr::Msg(io_err(&e)))?;
        #[cfg(windows)]
        let src_is_dir_link = {
            use std::os::windows::fs::FileTypeExt;
            smeta.file_type().is_symlink_dir()
        };
        #[cfg(not(windows))]
        let src_is_dir_link = false;
        if dst_exists {
            let tmp_link = unique_sibling_path(dst, "cp");
            make_symlink_inner(&target, &tmp_link, src_is_dir_link).map_err(|e| CopyErr::Msg(io_err(&e)))?;
            let staged = match stage_cp_backup(Some(src), dst, src_disp, dst_disp, false, opts, extra_sources) {
                Ok(s) => s,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_link).or_else(|_| fs::remove_dir(&tmp_link));
                    return Err(e);
                }
            };
            if let Err(e) = commit_replace_entry(&tmp_link, dst) {
                let _ = fs::remove_file(&tmp_link).or_else(|_| fs::remove_dir(&tmp_link));
                if let Some(sb) = staged {
                    sb.rollback();
                }
                return Err(CopyErr::Msg(io_err(&e)));
            }
            if let Some(sb) = staged {
                sb.commit();
            }
        } else {
            make_symlink_inner(&target, dst, src_is_dir_link).map_err(|e| CopyErr::Msg(io_err(&e)))?;
        }
        if opts.verbose {
            io.outf(format_args!("'{}' -> '{}'\n", src_disp, dst_disp));
        }
        return Ok(());
    }

    if smeta.is_dir() {
        if !opts.recursive {
            return Err(CopyErr::Msg(format!("-r not specified; omitting directory '{}'", src_disp)));
        }
        let created = !dst.exists();
        if created {
            create_dir_all_masked(dst).map_err(|e| copy_io_err("cannot create directory", dst_disp, &e))?;
            if opts.verbose {
                io.outf(format_args!("'{}' -> '{}'\n", src_disp, dst_disp));
            }
        }
        // following symlinks (-L, and cp's default here): a link back to an ancestor would copy
        // for ever (GNU: "cannot copy cyclic symbolic link")
        let canon = fs::canonicalize(src).ok();
        if let Some(c) = &canon {
            if CP_ANCESTORS.with(|a| a.borrow().contains(c)) {
                return Err(CopyErr::Msg(format!("cannot copy cyclic symbolic link '{}'", src_disp)));
            }
        }
        // read the whole directory and close it before going down (one open directory per
        // level ran out of descriptors on deep trees)
        let names: Vec<std::ffi::OsString> = fs::read_dir(src)
            .map_err(|e| CopyErr::Msg(io_err(&e)))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<_>>()
            .map_err(|e| CopyErr::Msg(io_err(&e)))?;
        if let Some(c) = &canon {
            CP_ANCESTORS.with(|a| a.borrow_mut().push(c.clone()));
        }
        let mut r = Ok(());
        for fname in names {
            let fstr = fname.to_string_lossy();
            let sp_child = path::win_verbatim_if_trailing(src.join(&fname));
            let dp_child = path::win_verbatim_if_trailing(dst.join(&fname));
            match copy_one(&sp_child, &dp_child, &join_disp(src_disp, &fstr), &join_disp(dst_disp, &fstr), opts, false, io, hlinks, extra_sources) {
                Ok(()) => {}
                Err(CopyErr::SilentFail) => {
                    if r.is_ok() {
                        r = Err(CopyErr::SilentFail);
                    }
                }
                Err(e) => {
                    r = Err(e);
                    break;
                }
            }
        }
        if canon.is_some() {
            CP_ANCESTORS.with(|a| a.borrow_mut().pop());
        }
        return r;
    }

    let mut staged_backup: Option<StagedBackup> = None;
    let mut dst_existed = false;
    if let Ok(dm) = fs::symlink_metadata(dst) {
        if !opts.remove_destination && dm.file_type().is_symlink() && fs::metadata(dst).is_err() {
            return Err(CopyErr::Msg(format!("not writing through dangling symlink '{}'", dst_disp)));
        }
        if dm.is_dir() || (!opts.remove_destination && dm.file_type().is_symlink() && fs::metadata(dst).is_ok_and(|m| m.is_dir())) {
            return Err(CopyErr::Msg(format!("cannot overwrite directory '{}' with non-directory", dst_disp)));
        }
        if same_file_id(src, dst, deref_here, true) {
            return Err(CopyErr::Msg(same_file_msg(src_disp, dst_disp)));
        }
        if opts.inter == CpInter::No || opts.upd == CpUpd::None {
            return Ok(());
        }
        if opts.upd == CpUpd::NoneFail {
            return Err(CopyErr::Msg(format!("not replacing '{}'", dst_disp)));
        }
        if opts.upd == CpUpd::Older {
            if let (Ok(st), Ok(dt)) = (smeta.modified(), fs::metadata(dst).and_then(|m| m.modified())) {
                if st <= dt {
                    return Ok(());
                }
            }
        }
        if opts.inter == CpInter::Ask && !confirm_prompt(io, format_args!("cp: overwrite '{}'? ", dst_disp)) {
            return Err(CopyErr::SilentFail);
        }
        if opts.force || opts.remove_destination {
            clear_readonly(dst);
        }
        staged_backup = stage_cp_backup(Some(src), dst, src_disp, dst_disp, deref_here, opts, extra_sources)?;
        if opts.remove_destination && staged_backup.is_none() {
            if let Err(e) = fs::remove_file(dst) {
                return Err(CopyErr::Msg(format!("cannot remove '{}': {}", dst_disp, io_err(&e))));
            }
            dst_existed = false;
        } else {
            dst_existed = staged_backup.is_none();
        }
    }
    let src_link_key = if let Some(map) = hlinks.as_mut() {
        if let Some((dev, ino, nlink)) = file_id_nlink(src, deref_here) {
            if nlink > 1 {
                if let Ok(idx) = map.binary_search_by_key(&(dev, ino), |&(k, _)| k) {
                    let first_dst = &map[idx].1;
                    let link_res = if dst_existed {
                        let tmp_link = unique_sibling_path(dst, "cp");
                        match fs::hard_link(first_dst, &tmp_link) {
                            Ok(()) => match commit_replace_entry(&tmp_link, dst) {
                                Ok(()) => Ok(()),
                                Err(e) => {
                                    let _ = fs::remove_file(&tmp_link);
                                    Err(e)
                                }
                            },
                            Err(e) => Err(e),
                        }
                    } else {
                        fs::hard_link(first_dst, dst)
                    };
                    if let Err(e) = link_res {
                        if let Some(sb) = staged_backup {
                            sb.rollback();
                        }
                        return Err(CopyErr::Msg(format!("cannot create hard link '{}' to '{}': {}", dst_disp, first_dst.display(), io_err(&e))));
                    }
                    if let Some(sb) = staged_backup {
                        sb.commit();
                    }
                    if opts.verbose {
                        io.outf(format_args!("'{}' => '{}'\n", src_disp, dst_disp));
                    }
                    return Ok(());
                }
                Some((dev, ino))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    // GNU cp: a new file gets the source's mode less the umask, an existing one keeps its own
    // (std's copy gives both the source's mode as is)
    #[cfg(unix)]
    let keep_mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(dst).ok().filter(|m| m.is_file()).map(|m| m.permissions().mode() & 0o7777)
    };
    let copy_res = match fs::copy(src, dst) {
        Ok(_) => Ok(()),
        Err(e) if opts.force && dst_existed && File::open(src).is_ok() => {
            let old_tmp = unique_sibling_path(dst, "old");
            if fs::rename(dst, &old_tmp).is_ok() {
                match fs::copy(src, dst) {
                    Ok(_) => {
                        clear_readonly(&old_tmp);
                        let _ = fs::remove_file(&old_tmp);
                        Ok(())
                    }
                    Err(e2) => {
                        let _ = fs::remove_file(dst);
                        let _ = fs::rename(&old_tmp, dst);
                        Err(e2)
                    }
                }
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = copy_res {
        if let Some(sb) = staged_backup {
            sb.rollback();
        }
        return Err(copy_io_err("cannot create regular file", dst_disp, &e));
    }
    if let Some(sb) = staged_backup {
        sb.commit();
    }
    if let (Some(map), Some(key)) = (hlinks.as_mut(), src_link_key) {
        if let Err(idx) = map.binary_search_by_key(&key, |&(k, _)| k) {
            map.insert(idx, (key, dst.to_path_buf()));
        }
    }
    #[cfg(unix)]
    if !opts.preserve_mode {
        use std::os::unix::fs::PermissionsExt;
        let want = keep_mode.unwrap_or((smeta.permissions().mode() & 0o777) & !crate::umask::effective());
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(want));
    }
    if opts.preserve_times {
        if let Ok(mtime) = smeta.modified() {
            if let Ok(f) = OpenOptions::new().write(true).open(dst) {
                let mut ft = fs::FileTimes::new().set_modified(mtime);
                if let Ok(atime) = smeta.accessed() {
                    ft = ft.set_accessed(atime);
                }
                let _ = f.set_times(ft);
            }
        }
    }
    if opts.verbose {
        io.outf(format_args!("'{}' -> '{}'\n", src_disp, dst_disp));
    }
    Ok(())
}

fn cp_src_dev_fd(s: &str) -> Option<usize> {
    match s {
        "/dev/stdin" => Some(0),
        _ => s
            .strip_prefix("/dev/fd/")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n == 0 || n >= 3),
    }
}

fn cp_dst_dev_fd(s: &str) -> Option<usize> {
    match s {
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => s
            .strip_prefix("/dev/fd/")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n >= 1),
    }
}

fn copy_reader_to_fd(mut rf: impl Read, dst_fd: usize, src_disp: &str, dst_disp: &str, opts: &CpOpts, io: &Io) -> Result<(), CopyErr> {
    if io.get_fd(dst_fd).is_none() {
        return Err(CopyErr::Msg(format!("cannot create regular file '{}': Bad file descriptor", dst_disp)));
    }
    let mut buf = [0u8; 64 * 1024];
    loop {
        match rf.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !io.write(dst_fd, &buf[..n]) {
                    return Err(CopyErr::Msg(format!("error writing '{}': Broken pipe", dst_disp)));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(copy_io_err("error reading", src_disp, &e)),
        }
    }
    if opts.verbose {
        io.outf(format_args!("'{}' -> '{}'\n", src_disp, dst_disp));
    }
    Ok(())
}

fn copy_fd_to_fd(src_fd: usize, dst_fd: usize, src_disp: &str, dst_disp: &str, opts: &CpOpts, io: &Io) -> Result<(), CopyErr> {
    let Some(rf) = io.get_fd(src_fd).map(|f| f.as_ref()) else {
        return Err(CopyErr::Msg(format!("cannot open '{}' for reading: Bad file descriptor", src_disp)));
    };
    copy_reader_to_fd(rf, dst_fd, src_disp, dst_disp, opts, io)
}

fn copy_file_to_fd(src: &Path, dst_fd: usize, src_disp: &str, dst_disp: &str, opts: &CpOpts, top_deref: bool, io: &Io) -> Result<(), CopyErr> {
    let smeta = if top_deref {
        fs::metadata(src)
    } else {
        fs::symlink_metadata(src)
    }
    .map_err(|e| copy_io_err("cannot stat", src_disp, &e))?;
    if smeta.is_dir() {
        if !opts.recursive {
            return Err(CopyErr::Msg(format!("-r not specified; omitting directory '{}'", src_disp)));
        }
        return Err(CopyErr::Msg(format!("cannot overwrite non-directory '{}' with directory '{}'", dst_disp, src_disp)));
    }
    let rf = File::open(src).map_err(|e| copy_io_err("cannot open", src_disp, &e))?;
    copy_reader_to_fd(rf, dst_fd, src_disp, dst_disp, opts, io)
}

fn copy_reader_to_file(mut rf: impl Read, dst: &Path, src_disp: &str, dst_disp: &str, opts: &CpOpts, io: &Io) -> Result<(), CopyErr> {
    let mut staged_backup = None;
    if let Ok(dm) = fs::symlink_metadata(dst) {
        if dm.is_dir() {
            return Err(CopyErr::Msg(format!("cannot overwrite directory '{}' with non-directory", dst_disp)));
        }
        if dm.file_type().is_symlink() && fs::metadata(dst).is_err() {
            return Err(CopyErr::Msg(format!("not writing through dangling symlink '{}'", dst_disp)));
        }
        if opts.inter == CpInter::No || opts.upd == CpUpd::None {
            return Ok(());
        }
        if opts.upd == CpUpd::NoneFail {
            return Err(CopyErr::Msg(format!("not replacing '{}'", dst_disp)));
        }
        if opts.inter == CpInter::Ask && !confirm_prompt(io, format_args!("cp: overwrite '{}'? ", dst_disp)) {
            return Err(CopyErr::SilentFail);
        }
        if opts.force {
            clear_readonly(dst);
        }
        staged_backup = stage_cp_backup(None, dst, src_disp, dst_disp, false, opts, &[])?;
    }
    let mut oo = OpenOptions::new();
    oo.write(true).create(true).truncate(true);
    let mut wf = match crate::umask::open_create(dst, &oo) {
        Ok(f) => f,
        Err(_) if opts.force && staged_backup.is_none() => {
            let old_tmp = unique_sibling_path(dst, "old");
            if fs::rename(dst, &old_tmp).is_ok() {
                match crate::umask::open_create(dst, &oo) {
                    Ok(f) => {
                        clear_readonly(&old_tmp);
                        let _ = fs::remove_file(&old_tmp);
                        f
                    }
                    Err(e2) => {
                        let _ = fs::rename(&old_tmp, dst);
                        return Err(copy_io_err("cannot create regular file", dst_disp, &e2));
                    }
                }
            } else {
                return Err(copy_io_err("cannot create regular file", dst_disp, &std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
            }
        }
        Err(e) => {
            if let Some(sb) = staged_backup {
                sb.rollback();
            }
            return Err(copy_io_err("cannot create regular file", dst_disp, &e));
        }
    };
    if let Err(e) = std::io::copy(&mut rf, &mut wf) {
        drop(wf);
        if let Some(sb) = staged_backup {
            sb.rollback();
        }
        return Err(copy_io_err("error copying", src_disp, &e));
    }
    drop(wf);
    if let Some(sb) = staged_backup {
        sb.commit();
    }
    if opts.verbose {
        io.outf(format_args!("'{}' -> '{}'\n", src_disp, dst_disp));
    }
    Ok(())
}

fn copy_fd_to_file(src_fd: usize, dst: &Path, src_disp: &str, dst_disp: &str, opts: &CpOpts, io: &Io) -> Result<(), CopyErr> {
    let Some(rf) = io.get_fd(src_fd).map(|f| f.as_ref()) else {
        return Err(CopyErr::Msg(format!("cannot open '{}' for reading: Bad file descriptor", src_disp)));
    };
    copy_reader_to_file(rf, dst, src_disp, dst_disp, opts, io)
}

fn parse_backup_env(backup_ctx: Option<&str>) -> (Option<String>, Option<String>) {
    match backup_ctx {
        Some(ctx) => {
            let (vc, suf) = ctx.split_once('\0').unwrap_or((ctx, ""));
            (
                (!vc.is_empty()).then(|| vc.to_string()),
                (!suf.is_empty()).then(|| suf.to_string()),
            )
        }
        None => (
            std::env::var("VERSION_CONTROL").ok().filter(|s| !s.is_empty()),
            std::env::var("SIMPLE_BACKUP_SUFFIX").ok().filter(|s| !s.is_empty()),
        ),
    }
}

fn resolve_default_backup_mode(cmd: &str, env_vc: Option<&str>, io: &Io) -> Option<BackupMode> {
    match env_vc {
        None | Some("") => Some(BackupMode::Existing),
        Some(v) => match parse_backup_mode(v) {
            Some(bm) => Some(bm),
            None => {
                crate::applets::err_arg_for(io, cmd, v, "$VERSION_CONTROL");
                None
            }
        },
    }
}

#[inline(never)]
pub fn cp_with_ctx(args: &[String], io: &Io, cwd: &Path, backup_ctx: Option<&str>) -> i32 {
    let (env_vc, env_suf) = parse_backup_env(backup_ctx);
    let mut opts = CpOpts {
        recursive: false, force: false, remove_destination: false, inter: CpInter::Default, upd: CpUpd::All,
        preserve_mode: false, preserve_times: false, preserve_links: false,
        verbose: false, deref: CpDeref::Default,
        backup: BackupMode::None,
        backup_suffix: normalize_backup_suffix(env_suf.as_deref().unwrap_or("~")).to_string(),
    };
    let mut target_dir: Option<String> = None;
    let mut no_target_dir = false;
    let mut parents = false;
    let mut backup_explicit: Option<Option<BackupMode>> = None;
    let mut has_suffix = false;
    let mut ops = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--recursive" { opts.recursive = true; }
            else if a == "--archive" {
                opts.recursive = true;
                opts.preserve_mode = true;
                opts.preserve_times = true;
                opts.preserve_links = true;
                opts.deref = CpDeref::Never;
            }
            else if a == "--force" { opts.force = true; }
            else if a == "--remove-destination" { opts.remove_destination = true; }
            else if a == "--no-clobber" { opts.inter = CpInter::No; }
            else if a == "--interactive" { opts.inter = CpInter::Ask; }
            else if a == "--preserve" {
                opts.preserve_mode = true;
                opts.preserve_times = true;
            } else if let Some(list) = a.strip_prefix("--preserve=") {
                for item in list.split(',') {
                    match item {
                        "mode" => opts.preserve_mode = true,
                        "timestamps" => opts.preserve_times = true,
                        "links" => opts.preserve_links = true,
                        "ownership" | "context" | "xattr" => {}
                        "all" => {
                            opts.preserve_mode = true;
                            opts.preserve_times = true;
                            opts.preserve_links = true;
                        }
                        _ => {
                            crate::applets::err_arg_for(io, "cp", item, "--preserve");
                            return 1;
                        }
                    }
                }
            }
            else if a == "--update" { opts.upd = CpUpd::Older; }
            else if let Some(u) = a.strip_prefix("--update=") {
                match u {
                    "older" => opts.upd = CpUpd::Older,
                    "none" => opts.upd = CpUpd::None,
                    "none-fail" => opts.upd = CpUpd::NoneFail,
                    "all" => opts.upd = CpUpd::All,
                    _ => {
                        crate::applets::err_arg_for(io, "cp", &(u), "--update");
                        return 1;
                    }
                }
            }
            else if a == "--verbose" { opts.verbose = true; }
            else if a == "--dereference" { opts.deref = CpDeref::Always; }
            else if a == "--no-dereference" { opts.deref = CpDeref::Never; }
            else if a == "--no-target-directory" { no_target_dir = true; }
            else if a == "--parents" { parents = true; }
            else if a == "--target-directory" {
                i += 1;
                match args.get(i) {
                    Some(d) => target_dir = Some(d.clone()),
                    None => {
                        crate::applets::err_opt_arg(io, "cp", a);
                        return 1;
                    }
                }
            } else if let Some(d) = a.strip_prefix("--target-directory=") {
                target_dir = Some(d.to_string());
            } else if a == "--backup" {
                backup_explicit = Some(None);
            } else if let Some(m) = a.strip_prefix("--backup=") {
                match parse_backup_mode(m) {
                    Some(bm) => backup_explicit = Some(Some(bm)),
                    None => {
                        crate::applets::err_arg_for(io, "cp", m, "--backup");
                        return 1;
                    }
                }
            } else if a == "--suffix" {
                i += 1;
                match args.get(i) {
                    Some(s) => {
                        opts.backup_suffix = normalize_backup_suffix(s).to_string();
                        has_suffix = true;
                    }
                    None => {
                        crate::applets::err_opt_arg(io, "cp", a);
                        return 1;
                    }
                }
            } else if let Some(s) = a.strip_prefix("--suffix=") {
                opts.backup_suffix = normalize_backup_suffix(s).to_string();
                has_suffix = true;
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'r' | b'R' => opts.recursive = true,
                        b'a' => {
                            opts.recursive = true;
                            opts.preserve_mode = true;
                            opts.preserve_times = true;
                            opts.preserve_links = true;
                            opts.deref = CpDeref::Never;
                        }
                        b'd' => { opts.deref = CpDeref::Never; opts.preserve_links = true; }
                        b'P' => { opts.deref = CpDeref::Never; }
                        b'H' => { opts.deref = CpDeref::CmdLine; }
                        b'L' => { opts.deref = CpDeref::Always; }
                        b'f' => opts.force = true,
                        b'n' => { opts.inter = CpInter::No; }
                        b'p' => { opts.preserve_mode = true; opts.preserve_times = true; }
                        b'u' => opts.upd = CpUpd::Older,
                        b'v' => opts.verbose = true,
                        b'T' => no_target_dir = true,
                        b'i' => { opts.inter = CpInter::Ask; }
                        b'b' => { backup_explicit = Some(None); }
                        b'S' => {
                            if k + 1 < bs.len() {
                                opts.backup_suffix = normalize_backup_suffix(&a[k + 1..]).to_string();
                                has_suffix = true;
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => {
                                        opts.backup_suffix = normalize_backup_suffix(s).to_string();
                                        has_suffix = true;
                                    }
                                    None => {
                                        crate::applets::err_opt_arg(io, "cp", "-S");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        b't' => {
                            if k + 1 < bs.len() {
                                target_dir = Some(a[k + 1..].to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(d) => target_dir = Some(d.clone()),
                                    None => {
                                        crate::applets::err_opt_arg(io, "cp", "-t");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        c => {
                            crate::applets::err_invalid_opt(io, "cp", c as char);
                            return 1;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "cp", a);
                return 1;
            }
        } else {
            ops.push(a.to_string());
        }
        i += 1;
    }

    opts.backup = match backup_explicit {
        Some(Some(bm)) => bm,
        Some(None) => match resolve_default_backup_mode("cp", env_vc.as_deref(), io) {
            Some(bm) => bm,
            None => return 1,
        },
        None if has_suffix => match resolve_default_backup_mode("cp", env_vc.as_deref(), io) {
            Some(bm) => bm,
            None => return 1,
        },
        None => BackupMode::None,
    };
    if opts.deref == CpDeref::Default {
        opts.deref = if opts.recursive { CpDeref::Never } else { CpDeref::Always };
    }
    if no_target_dir && target_dir.is_some() {
        io.err("cp: cannot combine --target-directory (-t) and --no-target-directory (-T)\n");
        return 1;
    }
    let (sources, dst_str, into_dir) = if let Some(td) = target_dir {
        if ops.is_empty() {
            io.err("cp: missing file operand\n");
            return 1;
        }
        (ops, td, true)
    } else {
        if ops.len() < 2 {
            io.err("cp: missing destination file operand\n");
            return 1;
        }
        if no_target_dir && ops.len() > 2 {
            crate::applets::err_extra(io, "cp", &(ops[2]));
            return 1;
        }
        let dst = ops.pop().unwrap();
        let dst_p = path::resolve(cwd, &dst);
        let into = !no_target_dir && (ops.len() > 1 || dst_p.is_dir());
        (ops, dst, into)
    };

    let dst_base = path::resolve(cwd, &dst_str);
    if parents && !dst_base.is_dir() {
        io.err("cp: with --parents, the destination must be a directory\n");
        return 1;
    }
    if into_dir && !dst_base.is_dir() {
        io.errf(format_args!("cp: target '{}' is not a directory\n", dst_str));
        return 1;
    }
    let mut st = 0;
    let mut hlinks = if opts.preserve_links { Some(HardlinkMap::default()) } else { None };
    let top_deref = matches!(opts.deref, CpDeref::Always | CpDeref::CmdLine);
    let dst_dev_fd = if into_dir { None } else { cp_dst_dev_fd(&dst_str) };
    let resolved_sources: Vec<PathBuf> = sources.iter().map(|s| path::resolve(cwd, s)).collect();
    for (src_idx, s) in sources.into_iter().enumerate() {
        let src_dev_fd = cp_src_dev_fd(&s);
        let sp = resolved_sources[src_idx].clone();
        let other_sources: Vec<PathBuf> = resolved_sources
            .iter()
            .enumerate()
            .filter(|&(idx, _)| idx != src_idx)
            .map(|(_, p)| p.clone())
            .collect();
        let rem_sources = other_sources.as_slice();
        let (dp, dst_disp) = if parents {
            let s_dec = path::decode_path(&s);
            let trimmed = s_dec.trim_end_matches(|c| c == '/' || (path::IS_WIN && c == '\\'));
            let rel = trimmed.trim_start_matches(|c| c == '/' || (path::IS_WIN && c == '\\'));
            let rel_clean = if path::IS_WIN && rel.len() >= 2 && rel.as_bytes()[1] == b':' {
                rel[2..].trim_start_matches(|c| c == '/' || c == '\\')
            } else {
                rel
            };
            let target_p = dst_base.join(rel_clean);
            // Verify source exists before creating parent directories in destination.
            let src_exists = src_dev_fd.is_some()
                || if top_deref { fs::metadata(&sp).is_ok() } else { fs::symlink_metadata(&sp).is_ok() };
            if src_exists {
                if let Some(par) = target_p.parent() {
                    if let Err(e) = fs::create_dir_all(par) {
                        crate::applets::err_io(io, "cp", &par.to_string_lossy(), &e);
                        st = 1;
                        continue;
                    }
                }
            }
            (target_p, join_disp(&dst_str, rel_clean))
        } else if into_dir {
            if src_dev_fd.is_some() {
                let name = s.rsplit('/').next().unwrap_or(&s);
                (dst_base.join(name), join_disp(&dst_str, name))
            } else if trailing_dot_component(&s) == Some(".") {
                (dst_base.clone(), dst_str.clone())
            } else {
                match sp.file_name() {
                    Some(name) => (dst_base.join(name), join_disp(&dst_str, &name.to_string_lossy())),
                    None => (dst_base.clone(), dst_str.clone()),
                }
            }
        } else {
            (dst_base.clone(), dst_str.clone())
        };
        let src_is_win_null = path::IS_WIN && (s == "/dev/null" || sp == Path::new("NUL"));
        let dst_is_win_null = path::IS_WIN && !into_dir && (dst_str == "/dev/null" || dst_base == Path::new("NUL"));
        let res = match (src_dev_fd, dst_dev_fd) {
            (Some(sfd), Some(dfd)) => copy_fd_to_fd(sfd, dfd, &s, &dst_disp, &opts, io),
            (None, Some(dfd)) if src_is_win_null => copy_reader_to_fd(std::io::empty(), dfd, &s, &dst_disp, &opts, io),
            (None, Some(dfd)) => copy_file_to_fd(&sp, dfd, &s, &dst_disp, &opts, top_deref, io),
            (Some(sfd), None) => copy_fd_to_file(sfd, &dp, &s, &dst_disp, &opts, io),
            (None, None) if src_is_win_null && dst_is_win_null => {
                if opts.verbose {
                    io.outf(format_args!("'{}' -> '{}'\n", s, dst_disp));
                }
                Ok(())
            }
            (None, None) if src_is_win_null => {
                copy_reader_to_file(std::io::empty(), &dp, &s, &dst_disp, &opts, io)
            }
            (None, None) if dst_is_win_null => {
                // Verify source is a readable non-directory, then sink to NUL.
                let smeta = if top_deref { fs::metadata(&sp) } else { fs::symlink_metadata(&sp) };
                match smeta {
                    Ok(m) if m.is_dir() => Err(CopyErr::Msg(format!("-r not specified; omitting directory '{}'", s))),
                    Ok(_) => match File::open(&sp) {
                        Ok(mut rf) => {
                            let mut sink = std::io::sink();
                            std::io::copy(&mut rf, &mut sink)
                                .map(|_| {
                                    if opts.verbose {
                                        io.outf(format_args!("'{}' -> '{}'\n", s, dst_disp));
                                    }
                                })
                                .map_err(|e| copy_io_err("error reading", &s, &e))
                        }
                        Err(e) => Err(copy_io_err("cannot open", &s, &e)),
                    },
                    Err(e) => Err(copy_io_err("cannot stat", &s, &e)),
                }
            }
            (None, None) => {
                if opts.recursive
                    && (if top_deref { fs::metadata(&sp) } else { fs::symlink_metadata(&sp) })
                        .map_or(false, |m| m.is_dir())
                    && is_inside(&dp, &sp)
                {
                    io.errf(format_args!("cp: cannot copy a directory, '{}', into itself, '{}'\n", s, dst_disp));
                    st = 1;
                    continue;
                }
                copy_one(&sp, &dp, &s, &dst_disp, &opts, true, io, &mut hlinks, rem_sources)
            }
        };
        if let Err(e) = res {
            if let CopyErr::Msg(msg) = e {
                crate::applets::err_msg(io, "cp", &(msg));
            }
            st = 1;
        }
    }
    st
}

thread_local! {
    /// canonical paths of the directories `copy_one` is inside (cycle check)
    static CP_ANCESTORS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `dst` is `src` itself or somewhere below it (both resolved through symlinks; `dst` may not
/// exist yet, so its nearest existing ancestor is resolved and the rest appended).
fn is_inside(dst: &Path, src: &Path) -> bool {
    let Ok(s) = fs::canonicalize(src) else { return false };
    let mut rest: Vec<std::ffi::OsString> = vec![];
    let mut cur = path::normalize(dst);
    loop {
        if let Ok(c) = fs::canonicalize(&cur) {
            let mut full = c;
            for r in rest.iter().rev() {
                full.push(r);
            }
            return full.starts_with(&s);
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent().map(|p| p.to_path_buf())) {
            (Some(n), Some(p)) => {
                rest.push(n);
                cur = if p.as_os_str().is_empty() { PathBuf::from(".") } else { p };
            }
            _ => return false,
        }
    }
}

/// The last component is `.` or `..` (`.`, `./`, `a/..`, `../..`), which GNU rm refuses.
fn is_dot_or_dotdot(f: &str) -> bool {
    let t = f.trim_end_matches(|c| c == '/' || (path::IS_WIN && c == '\\'));
    let last = t.rsplit(|c| c == '/' || (path::IS_WIN && c == '\\')).next().unwrap_or(t);
    !t.is_empty() && (last == "." || last == "..")
}

/// `/` (or a Windows drive / share root such as `C:\`), after resolving `..` and symlinks.
fn is_root_dir(p: &Path) -> bool {
    let c = fs::canonicalize(p).unwrap_or_else(|_| path::normalize(p));
    c.parent().is_none()
}

// ========================================================================= mv

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupMode {
    None,
    Simple,
    Existing,
    Numbered,
}

fn parse_backup_mode(s: &str) -> Option<BackupMode> {
    if s.is_empty() {
        return None;
    }
    const TABLE: &[(&str, BackupMode)] = &[
        ("none", BackupMode::None),
        ("off", BackupMode::None),
        ("numbered", BackupMode::Numbered),
        ("t", BackupMode::Numbered),
        ("existing", BackupMode::Existing),
        ("nil", BackupMode::Existing),
        ("simple", BackupMode::Simple),
        ("never", BackupMode::Simple),
    ];
    let mut hit: Option<BackupMode> = None;
    for &(name, mode) in TABLE {
        if name == s {
            return Some(mode);
        }
        if name.starts_with(s) {
            if let Some(prev) = hit {
                if prev != mode {
                    return None;
                }
            }
            hit = Some(mode);
        }
    }
    hit
}

fn max_numbered_backup(dp: &Path) -> u64 {
    let Some(fname) = dp.file_name().and_then(|n| n.to_str()) else { return 0 };
    let parent = dp.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let mut prefix = String::with_capacity(fname.len() + 2);
    prefix.push_str(fname);
    prefix.push_str(".~");
    let mut max_n = 0u64;
    if let Ok(rd) = fs::read_dir(parent) {
        for ent in rd.flatten() {
            if let Some(s) = ent.file_name().to_str() {
                if let Some(rest) = s.strip_prefix(&prefix).and_then(|r| r.strip_suffix('~')) {
                    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(n) = rest.parse::<u64>() {
                            if n > max_n {
                                max_n = n;
                            }
                        }
                    }
                }
            }
        }
    }
    max_n
}

pub fn mv_with_ctx(args: &[String], io: &Io, cwd: &Path, backup_ctx: Option<&str>) -> i32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Inter { Default, Yes, Ask, No }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Upd { All, Older, None, NoneFail }
    let (env_vc, env_suf) = parse_backup_env(backup_ctx);
    let (mut inter, mut upd) = (Inter::Default, Upd::All);
    let (mut verbose, mut no_target_dir, mut strip_slashes) = (false, false, false);
    let mut backup_explicit: Option<Option<BackupMode>> = None;
    let mut has_suffix = false;
    let mut backup_suffix = normalize_backup_suffix(env_suf.as_deref().unwrap_or("~")).to_string();
    let mut target_dir: Option<String> = None;
    let mut ops = Vec::new();
    let mut done = false;
    let mut i = 0;
    let set_td = |target_dir: &mut Option<String>, val: Option<String>, opt: &str, io: &Io| -> bool {
        let Some(v) = val else {
            crate::applets::err_opt_arg(io, "mv", opt);
            return false;
        };
        if target_dir.is_some() {
            io.err("mv: multiple target directories specified\n");
            return false;
        }
        *target_dir = Some(v);
        true
    };
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--force" { inter = Inter::Yes; }
            else if a == "--no-clobber" { inter = Inter::No; if upd == Upd::NoneFail { upd = Upd::None; } }
            else if a == "--interactive" { inter = Inter::Ask; }
            else if a == "--update" { upd = Upd::Older; }
            else if let Some(u) = a.strip_prefix("--update=") {
                match u {
                    "older" => upd = Upd::Older,
                    "none" => upd = Upd::None,
                    "none-fail" => upd = Upd::NoneFail,
                    "all" => upd = Upd::All,
                    _ => {
                        crate::applets::err_arg_for(io, "mv", &(u), "--update");
                        return 1;
                    }
                }
            }
            else if a == "--verbose" { verbose = true; }
            else if a == "--strip-trailing-slashes" { strip_slashes = true; }
            else if a == "--backup" { backup_explicit = Some(None); }
            else if let Some(b) = a.strip_prefix("--backup=") {
                match parse_backup_mode(b) {
                    Some(m) => backup_explicit = Some(Some(m)),
                    None => {
                        crate::applets::err_arg_for(io, "mv", &(b), "backup type");
                        return 1;
                    }
                }
            } else if a == "--suffix" {
                i += 1;
                match args.get(i) {
                    Some(v) => {
                        backup_suffix = normalize_backup_suffix(v).to_string();
                        has_suffix = true;
                    }
                    None => { crate::applets::err_opt_arg(io, "mv", "--suffix"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--suffix=") {
                backup_suffix = normalize_backup_suffix(v).to_string();
                has_suffix = true;
            } else if a == "--no-target-directory" { no_target_dir = true; }
            else if a == "--target-directory" {
                i += 1;
                if !set_td(&mut target_dir, args.get(i).cloned(), "--target-directory", io) { return 1; }
            } else if let Some(d) = a.strip_prefix("--target-directory=") {
                if !set_td(&mut target_dir, Some(d.to_string()), "--target-directory", io) { return 1; }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b'f' => inter = Inter::Yes,
                        b'n' => { inter = Inter::No; if upd == Upd::NoneFail { upd = Upd::None; } }
                        b'u' => upd = Upd::Older,
                        b'v' => verbose = true,
                        b'b' => backup_explicit = Some(None),
                        b'T' => no_target_dir = true,
                        b'i' => inter = Inter::Ask,
                        b'S' => {
                            let v = if k + 1 < bs.len() { Some(a[k + 1..].to_string()) } else { i += 1; args.get(i).cloned() };
                            match v {
                                Some(s) => {
                                    backup_suffix = normalize_backup_suffix(&s).to_string();
                                    has_suffix = true;
                                }
                                None => { crate::applets::err_opt_arg(io, "mv", "-S"); return 1; }
                            }
                            break;
                        }
                        b't' => {
                            let v = if k + 1 < bs.len() { Some(a[k + 1..].to_string()) } else { i += 1; args.get(i).cloned() };
                            if !set_td(&mut target_dir, v, "-t", io) { return 1; }
                            break;
                        }
                        c => {
                            crate::applets::err_invalid_opt(io, "mv", c as char);
                            return 1;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "mv", a);
                return 1;
            }
        } else {
            ops.push(a.to_string());
        }
        i += 1;
    }

    let backup = match backup_explicit {
        Some(Some(bm)) => bm,
        Some(None) => match resolve_default_backup_mode("mv", env_vc.as_deref(), io) {
            Some(bm) => bm,
            None => return 1,
        },
        None if has_suffix => match resolve_default_backup_mode("mv", env_vc.as_deref(), io) {
            Some(bm) => bm,
            None => return 1,
        },
        None => BackupMode::None,
    };
    if no_target_dir && target_dir.is_some() {
        io.err("mv: cannot combine --target-directory (-t) and --no-target-directory (-T)\n");
        return 1;
    }
    if backup != BackupMode::None && (inter == Inter::No || upd == Upd::None || upd == Upd::NoneFail) {
        io.err("mv: cannot combine --backup with --exchange, -n, or --update=none-fail\n");
        return 1;
    }
    let (sources, dst_str, into_dir) = if let Some(td) = target_dir {
        if ops.is_empty() {
            io.err("mv: missing file operand\n");
            return 1;
        }
        (ops, td, true)
    } else {
        if ops.len() < 2 {
            io.err("mv: missing destination file operand\n");
            return 1;
        }
        if no_target_dir && ops.len() > 2 {
            crate::applets::err_extra(io, "mv", &(ops[2]));
            return 1;
        }
        let dst = ops.pop().unwrap();
        let dst_p = path::resolve(cwd, &dst);
        // On case-insensitive Windows NTFS, `mv readme README` is a case-only rename of the same
        // directory entry, NOT moving `readme` into `README/readme`.
        let win_case_rename_top = path::IS_WIN && ops.len() == 1 && {
            let sp0 = path::resolve(cwd, &ops[0]);
            same_dir_entry(&sp0, &dst_p)
                && path::normalize(&sp0).file_name() != path::normalize(&dst_p).file_name()
        };
        let into = !no_target_dir && !win_case_rename_top && (ops.len() > 1 || dst_p.is_dir());
        (ops, dst, into)
    };
    let dst_base = path::resolve(cwd, &dst_str);
    if into_dir && !dst_base.is_dir() {
        io.errf(format_args!("mv: target '{}' is not a directory\n", dst_str));
        return 1;
    }
    let mut st = 0;
    let resolved_sources: Vec<PathBuf> = sources.iter().map(|s| path::resolve(cwd, s)).collect();
    for (src_idx, mut s) in sources.into_iter().enumerate() {
        if strip_slashes {
            while s.len() > 1 && (s.ends_with('/') || (path::IS_WIN && s.ends_with('\\'))) {
                s.pop();
            }
        }
        let sp = resolved_sources[src_idx].clone();
        let rem_sources = &resolved_sources[src_idx + 1..];
        let dot_comp = trailing_dot_component(&s);
        let (dp, dst_disp) = if into_dir {
            if let Some(dc) = dot_comp {
                (dst_base.join(dc), join_disp(&dst_str, dc))
            } else {
                match sp.file_name() {
                    Some(name) => (dst_base.join(name), join_disp(&dst_str, &name.to_string_lossy())),
                    None => (dst_base.clone(), dst_str.clone()),
                }
            }
        } else {
            (dst_base.clone(), dst_str.clone())
        };
        let sp_meta = match fs::symlink_metadata(&sp) {
            Ok(m) => m,
            Err(e) => {
                err_act(io, "mv: cannot stat", &s, &e);
                st = 1;
                continue;
            }
        };
        if dot_comp.is_some() {
            io.errf(format_args!("mv: cannot move '{}' to '{}': Device or resource busy\n", s, dst_disp));
            st = 1;
            continue;
        }
        if !into_dir && !sp_meta.is_dir() && (dst_str.ends_with('/') || (path::IS_WIN && dst_str.ends_with('\\'))) {
            io.errf(format_args!("mv: cannot move '{}' to '{}': Not a directory\n", s, dst_disp));
            st = 1;
            continue;
        }
        let win_case_rename = path::IS_WIN
            && !into_dir
            && same_dir_entry(&sp, &dp)
            && same_file_id(&sp, &dp, false, false)
            && path::normalize(&sp).file_name() != path::normalize(&dp).file_name();
        // GNU: a directory cannot go below itself. Without this check the rename failed and
        // the copy fallback copied the directory into itself until paths grew too long.
        if sp_meta.is_dir() && !win_case_rename && is_inside(&dp, &sp) {
            if fs::canonicalize(&dp).ok() != fs::canonicalize(&sp).ok() || !into_dir {
                io.errf(format_args!("mv: cannot move '{}' to a subdirectory of itself, '{}'\n", s, dst_disp));
                st = 1;
                continue;
            }
        }
        let mut do_backup = false;
        let mut replace_empty_dir = false;
        let mut dp_existed = false;
        if !win_case_rename {
        if let Ok(dp_meta) = fs::symlink_metadata(&dp) {
            dp_existed = true;
            if inter == Inter::No || upd == Upd::None {
                continue;
            }
            if upd == Upd::NoneFail {
                crate::applets::err_val(io, "mv", "not replacing", &(dst_disp));
                st = 1;
                continue;
            }
            let same_entry = same_dir_entry(&sp, &dp);
            let has_backup = backup != BackupMode::None;
            if same_file_id(&sp, &dp, false, false) {
                if !(has_backup && !same_entry) {
                    io.errf(format_args!("mv: '{}' and '{}' are the same file\n", s, dst_disp));
                    st = 1;
                    continue;
                }
            }
            if upd == Upd::Older {
                if let (Ok(st_m), Ok(dt_m)) = (sp_meta.modified(), dp_meta.modified()) {
                    if st_m <= dt_m {
                        continue;
                    }
                }
            }
            if inter == Inter::Ask && !confirm_prompt(io, format_args!("mv: overwrite '{}'? ", dst_disp)) {
                st = 1;
                continue;
            }
            let src_dir = sp_meta.is_dir();
            let dst_dir = dp_meta.is_dir();
            if src_dir && dst_dir {
                // R7: Never silently merge into an existing non-empty directory!
                let is_empty = fs::read_dir(&dp).map(|mut rd| rd.next().is_none()).unwrap_or(false);
                if !is_empty {
                    io.errf(format_args!("mv: cannot overwrite '{}': Directory not empty\n", dst_disp));
                    st = 1;
                    continue;
                }
                if !has_backup {
                    replace_empty_dir = true;
                }
            } else if src_dir && !dst_dir {
                io.errf(format_args!("mv: cannot overwrite non-directory '{}' with directory '{}'\n", dst_disp, s));
                st = 1;
                continue;
            } else if !src_dir && dst_dir {
                io.errf(format_args!("mv: cannot overwrite directory '{}' with non-directory\n", dst_disp));
                st = 1;
                continue;
            }
            do_backup = has_backup && !same_entry;
        }
        }
        let mut staged_backup: Option<StagedBackup> = None;
        if do_backup {
            let bp = compute_backup_path(&dp, backup, &backup_suffix);
            if backup_conflicts_source(Some(&sp), &dp, &bp, false, rem_sources) {
                io.errf(format_args!("mv: backing up '{}' might destroy source; '{}' not moved\n", dst_disp, s));
                st = 1;
                continue;
            }
            match StagedBackup::stage(&dp, &bp, &dst_disp) {
                Ok(sb) => {
                    staged_backup = Some(sb);
                    dp_existed = false;
                }
                Err(msg) => {
                    io.errf(format_args!("mv: {}\n", msg));
                    st = 1;
                    continue;
                }
            }
        }
        let mut staged_empty_dir: Option<PathBuf> = None;
        if replace_empty_dir {
            let tmp = unique_sibling_path(&dp, "old");
            if let Err(e) = fs::rename(&dp, &tmp) {
                err_act(io, "mv: cannot overwrite", &dst_disp, &e);
                st = 1;
                continue;
            }
            staged_empty_dir = Some(tmp);
            dp_existed = false;
        }
        let mut remove_src_err: Option<std::io::Error> = None;
        let r = fs::rename(&sp, &dp).or_else(|e| {
            // If overwriting a read-only target on the same device, clear read-only and retry
            // rename WITHOUT pre-deleting `dp` (on Windows `fs::rename` uses MOVEFILE_REPLACE_EXISTING).
            if dp_existed && !is_cross_device_err(&e) {
                clear_readonly(&dp);
                if fs::rename(&sp, &dp).is_ok() {
                    return Ok(());
                }
                // Replacing a Windows symlink/junction target may require staging `dp` aside first.
                if path::IS_WIN && fs::symlink_metadata(&dp).is_ok_and(|m| m.file_type().is_symlink()) {
                    let old_tmp = unique_sibling_path(&dp, "old");
                    if fs::rename(&dp, &old_tmp).is_ok() {
                        match fs::rename(&sp, &dp) {
                            Ok(()) => {
                                clear_readonly(&old_tmp);
                                let _ = fs::remove_file(&old_tmp).or_else(|_| fs::remove_dir(&old_tmp));
                                return Ok(());
                            }
                            Err(_) => {
                                let _ = fs::rename(&old_tmp, &dp);
                            }
                        }
                    }
                }
            }
            // Cross-device fallback ONLY on true EXDEV / ERROR_NOT_SAME_DEVICE errors.
            if is_cross_device_err(&e) {
                let mut old_dst_tmp: Option<PathBuf> = None;
                if dp_existed && fs::symlink_metadata(&dp).is_ok() {
                    let tmp = unique_sibling_path(&dp, "old");
                    if fs::rename(&dp, &tmp).is_err() {
                        return Err(e);
                    }
                    old_dst_tmp = Some(tmp);
                }
                let cp_opts = CpOpts {
                    recursive: true, force: true, remove_destination: false, inter: CpInter::Default, upd: CpUpd::All,
                    preserve_mode: true, preserve_times: true, preserve_links: true,
                    verbose: false, deref: CpDeref::Never,
                    backup: BackupMode::None, backup_suffix: String::new(),
                };
                let mut hlinks = Some(HardlinkMap::default());
                match copy_one(&sp, &dp, &s, &dst_disp, &cp_opts, true, io, &mut hlinks, &[]) {
                    Ok(()) => {
                        if let Some(tmp) = old_dst_tmp {
                            clear_readonly(&tmp);
                            let _ = fs::remove_file(&tmp).or_else(|_| fs::remove_dir(&tmp));
                        }
                        if let Err(re) = remove_tree(&sp, true) {
                            remove_src_err = Some(re);
                        }
                        return Ok(());
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&dp).or_else(|_| remove_tree(&dp, true));
                        if let Some(tmp) = old_dst_tmp {
                            let _ = fs::rename(&tmp, &dp);
                        }
                    }
                }
            }
            Err(e)
        });
        match r {
            Ok(()) => {
                if let Some(sb) = staged_backup {
                    sb.commit();
                }
                if let Some(tmp) = staged_empty_dir {
                    let _ = fs::remove_dir(&tmp);
                }
                if let Some(re) = remove_src_err {
                    err_act(io, "mv: cannot remove", &s, &re);
                    st = 1;
                } else if verbose {
                    io.outf(format_args!("renamed '{}' -> '{}'\n", s, dst_disp));
                }
            }
            Err(e) => {
                if let Some(tmp) = staged_empty_dir {
                    let _ = fs::rename(&tmp, &dp);
                }
                if let Some(sb) = staged_backup {
                    sb.rollback();
                }
                io.errf(format_args!("mv: cannot move '{}' to '{}': {}\n", s, dst_disp, io_err(&e)));
                st = 1;
            }
        }
    }
    st
}

// ========================================================================= touch

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

fn parse_touch_t(s: &str, tz: Option<&str>) -> Option<SystemTime> {
    let (main, sec_s) = match s.split_once('.') {
        Some((a, b)) => {
            if b.len() != 2 || !b.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (a, b)
        }
        None => (s, "0"),
    };
    if !main.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let sec: i64 = sec_s.parse().ok()?;
    let (y, m, d, h, min): (i64, u32, u32, i64, i64) = match main.len() {
        8 => {
            let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
            let off = sys_ops::resolve_tz_at(tz, false, now_secs).0;
            let (cy, _, _) = sys_ops::civil_from_days((now_secs + off).div_euclid(86400));
            (cy, main[0..2].parse().ok()?, main[2..4].parse().ok()?, main[4..6].parse().ok()?, main[6..8].parse().ok()?)
        }
        10 => {
            let yy: i64 = main[0..2].parse().ok()?;
            let y = if yy >= 69 { 1900 + yy } else { 2000 + yy };
            (y, main[2..4].parse().ok()?, main[4..6].parse().ok()?, main[6..8].parse().ok()?, main[8..10].parse().ok()?)
        }
        12 => (
            main[0..4].parse().ok()?,
            main[4..6].parse().ok()?,
            main[6..8].parse().ok()?,
            main[8..10].parse().ok()?,
            main[10..12].parse().ok()?,
        ),
        _ => return None,
    };
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) || !(0..=23).contains(&h) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    let days = sys_ops::days_from_civil(y, m, d);
    let wall = days * 86400 + h * 3600 + min * 60 + sec;
    let init_off = sys_ops::resolve_tz_at(tz, false, wall).0;
    let o_guess = sys_ops::resolve_tz_at(tz, false, wall - init_off).0;
    let o_before = sys_ops::resolve_tz_at(tz, false, wall - o_guess - 43200).0;
    let o_after = sys_ops::resolve_tz_at(tz, false, wall - o_guess + 43200).0;
    let mut epoch = None;
    for cand_off in [o_before, o_guess, o_after] {
        let t = wall - cand_off;
        if sys_ops::resolve_tz_at(tz, false, t).0 == cand_off {
            epoch = Some(t);
            break;
        }
    }
    let secs = epoch?;
    Some(epoch_to_systime(secs, 0))
}

fn epoch_to_systime(secs: i64, ns: u32) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, ns)
    } else if ns == 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs((-secs) as u64)).unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::new((-(secs + 1)) as u64, 1_000_000_000 - ns))
            .unwrap_or(UNIX_EPOCH)
    }
}

fn systime_to_epoch(st: SystemTime) -> (i64, u32) {
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let ns = d.subsec_nanos();
            if ns == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - ns)
            }
        }
    }
}

fn set_path_times(p: &Path, atime: Option<SystemTime>, mtime: Option<SystemTime>, no_deref: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        fn to_ts(t: Option<SystemTime>) -> libc::timespec {
            let Some(st) = t else {
                return libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT };
            };
            let (secs, ns) = systime_to_epoch(st);
            libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: ns as _ }
        }
        let c_path = CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
        let times = [to_ts(atime), to_ts(mtime)];
        let flags = if no_deref { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let flags = FILE_FLAG_BACKUP_SEMANTICS | if no_deref { FILE_FLAG_OPEN_REPARSE_POINT } else { 0 };
        let file = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(flags)
            .open(p)?;
        let mut ft = fs::FileTimes::new();
        if let Some(a) = atime { ft = ft.set_accessed(a); }
        if let Some(m) = mtime { ft = ft.set_modified(m); }
        file.set_times(ft)
    }
}

#[inline(never)]
pub fn touch_with_tz(args: &[String], io: &Io, cwd: &Path, tz: Option<&str>) -> i32 {
    let (mut no_create, mut no_deref, mut only_a, mut only_m) = (false, false, false, false);
    let mut ref_file: Option<String> = None;
    let mut date_spec: Option<String> = None;
    let mut t_spec: Option<String> = None;
    let mut files = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--no-create" { no_create = true; }
            else if a == "--no-dereference" { no_deref = true; }
            else if a == "--date" {
                i += 1;
                let Some(sp) = args.get(i) else {
                    crate::applets::err_opt_arg(io, "touch", "--date");
                    return 1;
                };
                date_spec = Some(sp.clone());
            } else if let Some(sp) = a.strip_prefix("--date=") {
                date_spec = Some(sp.to_string());
            } else if a == "--reference" {
                i += 1;
                let Some(rf) = args.get(i) else {
                    crate::applets::err_opt_arg(io, "touch", "--reference");
                    return 1;
                };
                ref_file = Some(rf.clone());
            } else if let Some(rf) = a.strip_prefix("--reference=") {
                ref_file = Some(rf.to_string());
            } else if a == "--time" || a.starts_with("--time=") {
                let w = if let Some(w) = a.strip_prefix("--time=") {
                    w
                } else {
                    i += 1;
                    match args.get(i) {
                        Some(s) => s.as_str(),
                        None => {
                            crate::applets::err_opt_arg(io, "touch", "--time");
                            return 1;
                        }
                    }
                };
                match w {
                    "atime" | "access" | "use" => only_a = true,
                    "mtime" | "modify" => only_m = true,
                    _ => {
                        crate::applets::err_arg_for(io, "touch", w, "--time");
                        return 1;
                    }
                }
            } else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        'c' => no_create = true,
                        'a' => only_a = true,
                        'm' => only_m = true,
                        'f' => {}
                        'h' => no_deref = true,
                        'd' => {
                            let sp = if !chars.as_str().is_empty() {
                                chars.as_str()
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => s.as_str(),
                                    None => { io.err("touch: option requires an argument -- 'd'\n"); return 1; }
                                }
                            };
                            date_spec = Some(sp.to_string());
                            break;
                        }
                        'r' => {
                            let rf = if !chars.as_str().is_empty() {
                                chars.as_str()
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => s.as_str(),
                                    None => { io.err("touch: option requires an argument -- 'r'\n"); return 1; }
                                }
                            };
                            ref_file = Some(rf.to_string());
                            break;
                        }
                        't' => {
                            let sp = if !chars.as_str().is_empty() {
                                chars.as_str()
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => s.as_str(),
                                    None => { io.err("touch: option requires an argument -- 't'\n"); return 1; }
                                }
                            };
                            t_spec = Some(sp.to_string());
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt(io, "touch", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "touch", a);
                return 1;
            }
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() {
        io.err("touch: missing file operand\n");
        return 1;
    }
    if t_spec.is_some() && (ref_file.is_some() || date_spec.is_some()) {
        io.err("touch: cannot specify times from more than one source\n");
        return 1;
    }
    let ref_times = if let Some(ref rf) = ref_file {
        let rp = path::resolve(cwd, rf);
        let md = if no_deref { fs::symlink_metadata(&rp) } else { fs::metadata(&rp) };
        match md.and_then(|m| Ok((m.accessed()?, m.modified()?))) {
            Ok(pair) => Some(pair),
            Err(e) => { err_act(io, "touch: failed to get attributes of", rf, &e); return 1; }
        }
    } else {
        None
    };
    let (target_a, target_m) = if let Some(ref sp) = date_spec {
        if let Some((ra, rm)) = ref_times {
            let ta = match sys_ops::parse_date_with_base(sp, None, tz, false, Some(systime_to_epoch(ra))) {
                Ok((s, n)) => epoch_to_systime(s, n),
                Err(e) => { crate::applets::err_msg(io, "touch", &(e)); return 1; }
            };
            let tm = match sys_ops::parse_date_with_base(sp, None, tz, false, Some(systime_to_epoch(rm))) {
                Ok((s, n)) => epoch_to_systime(s, n),
                Err(e) => { crate::applets::err_msg(io, "touch", &(e)); return 1; }
            };
            (ta, tm)
        } else {
            match sys_ops::parse_date_with_tz(sp, None, tz, false) {
                Ok((secs, ns)) => { let t = epoch_to_systime(secs, ns); (t, t) }
                Err(e) => { crate::applets::err_msg(io, "touch", &(e)); return 1; }
            }
        }
    } else if let Some(ref sp) = t_spec {
        match parse_touch_t(sp, tz) {
            Some(t) => (t, t),
            None => { crate::applets::err_val(io, "touch", "invalid date format", &(sp)); return 1; }
        }
    } else if let Some(pair) = ref_times {
        pair
    } else {
        let now = SystemTime::now();
        (now, now)
    };
    let set_a = only_a || !only_m;
    let set_m = only_m || !only_a;
    let mut st = 0;
    for f in files {
        let p = path::resolve(cwd, &f);
        if no_deref {
            if no_create && fs::symlink_metadata(&p).is_err() {
                continue;
            }
        } else if !p.exists() {
            if no_create {
                continue;
            }
            if let Err(e) = crate::umask::open_create(&p, OpenOptions::new().create(true).write(true)) {
                err_act(io, "touch: cannot touch", &f, &e);
                st = 1;
                continue;
            }
        }
        if let Err(e) = set_path_times(&p, set_a.then_some(target_a), set_m.then_some(target_m), no_deref) {
            err_act(io, "touch: setting times of", &f, &e);
            st = 1;
        }
    }
    st
}

// ========================================================================= ln

#[cfg(windows)]
fn normalize_win_symlink_target(target: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let mut wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    for u in &mut wide {
        if *u == b'/' as u16 {
            *u = b'\\' as u16;
        }
    }
    PathBuf::from(OsString::from_wide(&wide))
}

fn make_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    make_symlink_inner(target, link, false)
}

fn make_symlink_inner(target: &Path, link: &Path, hint_dir: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        // NTFS does not normalize '/' inside symlink reparse points; convert '/' -> '\' losslessly in UTF-16.
        let norm = normalize_win_symlink_target(target);
        let is_dir = {
            let resolved = if norm.is_absolute() {
                norm.clone()
            } else {
                let base = match link.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p,
                    _ => Path::new("."),
                };
                base.join(&norm)
            };
            match fs::metadata(&resolved) {
                Ok(m) => m.is_dir(),
                Err(_) => {
                    hint_dir
                        || norm
                            .as_os_str()
                            .encode_wide()
                            .last()
                            .is_some_and(|u| u == b'\\' as u16)
                }
            }
        };
        if is_dir {
            std::os::windows::fs::symlink_dir(&norm, link)
        } else {
            std::os::windows::fs::symlink_file(&norm, link)
        }
    }
    #[cfg(unix)]
    {
        let _ = hint_dir;
        std::os::unix::fs::symlink(target, link)
    }
}

/// Compute `(shown_target, fs_target)` for `ln -s` / `ln -sr`.
/// `shown_target` preserves POSIX `/` display for `-v`; on Windows `fs_target` uses `\`
/// so NTFS reparse points resolve cleanly in both `flash-sh` and native Windows programs.
fn ln_symlink_target_w(t: &str, cwd: &Path, lp: &Path, relative: bool, win: bool) -> (String, String) {
    if relative {
        let abs_t = lexical_abs(&path::resolve(cwd, t));
        let abs_l_dir = lp
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(lexical_abs)
            .unwrap_or_else(|| lexical_abs(cwd));
        if let Some(r) = rel_path(&abs_l_dir, &abs_t) {
            let rel_raw = r.to_string_lossy();
            let shown = if path::IS_WIN { rel_raw.replace('\\', "/") } else { rel_raw.into_owned() };
            let fs_target = if win {
                shown.replace('/', "\\")
            } else {
                shown.clone()
            };
            return (shown, fs_target);
        }
        // Cross-drive fallback (e.g. C:\ vs D:\ on Windows): resolve to native absolute path.
        let abs_str = abs_t.to_string_lossy().into_owned();
        let shown = path::native_to_posix_w(&abs_str, win);
        let fs_target = if win { abs_str.replace('/', "\\") } else { abs_str };
        return (shown, fs_target);
    }
    let raw = if t == "/tmp"
        || t.starts_with("/tmp/")
        || (t.len() >= 2
            && t.starts_with('/')
            && t.as_bytes()[1].is_ascii_alphabetic()
            && (t.len() == 2 || t.as_bytes()[2] == b'/'))
    {
        if win { path::to_native(t) } else { t.to_string() }
    } else {
        path::decode_path(t).into_owned()
    };
    let fs_target = if win { raw.replace('/', "\\") } else { raw };
    (t.to_string(), fs_target)
}

#[inline(never)]
pub fn ln(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut sym, mut force, mut interactive, mut verbose, mut no_target_dir, mut no_deref, mut relative) = (false, false, false, false, false, false, false);
    let mut target_dir: Option<String> = None;
    let mut ops = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--symbolic" { sym = true; }
            else if a == "--force" { force = true; interactive = false; }
            else if a == "--interactive" { interactive = true; force = false; }
            else if a == "--verbose" { verbose = true; }
            else if a == "--no-target-directory" { no_target_dir = true; }
            else if a == "--no-dereference" { no_deref = true; }
            else if a == "--relative" { relative = true; }
            else if a == "--target-directory" {
                i += 1;
                match args.get(i) {
                    Some(d) => target_dir = Some(d.clone()),
                    None => {
                        crate::applets::err_opt_arg(io, "ln", a);
                        return 1;
                    }
                }
            }
            else if let Some(d) = a.strip_prefix("--target-directory=") { target_dir = Some(d.to_string()); }
            else if !a.starts_with("--") {
                let mut chars = a[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        's' => sym = true,
                        'f' => { force = true; interactive = false; }
                        'i' => { interactive = true; force = false; }
                        'v' => verbose = true,
                        'T' => no_target_dir = true,
                        'n' => no_deref = true,
                        'r' => relative = true,
                        't' => {
                            if !chars.as_str().is_empty() {
                                target_dir = Some(chars.as_str().to_string());
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(d) => target_dir = Some(d.clone()),
                                    None => {
                                        crate::applets::err_opt_arg(io, "ln", "-t");
                                        return 1;
                                    }
                                }
                            }
                            break;
                        }
                        _ => {
                            crate::applets::err_invalid_opt(io, "ln", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "ln", a);
                return 1;
            }
        } else {
            ops.push(a.to_string());
        }
        i += 1;
    }
    if ops.is_empty() {
        io.err("ln: missing file operand\n");
        return 1;
    }
    if relative && !sym {
        io.err("ln: cannot do --relative without --symbolic\n");
        return 1;
    }
    if no_target_dir {
        if target_dir.is_some() {
            io.err("ln: cannot combine --target-directory (-t) and --no-target-directory (-T)\n");
            return 1;
        }
        if ops.len() > 2 {
            crate::applets::err_extra(io, "ln", &(ops[2]));
            return 1;
        }
    }
    let (targets, link_base, link_disp_base, into_dir) = if let Some(td) = target_dir {
        let p = path::resolve(cwd, &td);
        (ops, p, td, true)
    } else if ops.len() == 1 {
        let t = ops.pop().unwrap();
        let tp = path::resolve(cwd, &t);
        let name = tp
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path::decode_path(&t).into_owned());
        let lp = path::resolve(cwd, &name);
        (vec![t], lp, name, false)
    } else {
        let dst = ops.pop().unwrap();
        let dp = path::resolve(cwd, &dst);
        let dst_is_dir = if no_deref {
            fs::symlink_metadata(&dp).map(|m| m.file_type().is_dir()).unwrap_or(false)
        } else {
            dp.is_dir()
        };
        let into = !no_target_dir && (ops.len() > 1 || dst_is_dir);
        (ops, dp, dst, into)
    };
    if into_dir {
        let ok_dir = if no_deref {
            fs::symlink_metadata(&link_base).map(|m| m.file_type().is_dir()).unwrap_or(false)
        } else {
            link_base.is_dir()
        };
        if !ok_dir {
            io.errf(format_args!("ln: target '{}': Not a directory\n", link_disp_base));
            return 1;
        }
    }
    let mut st = 0;
    for t in targets {
        let tp_resolved = if into_dir || !sym { Some(path::resolve(cwd, &t)) } else { None };
        let (lp, lp_disp) = if into_dir {
            let name = tp_resolved
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path::decode_path(&t).into_owned());
            (link_base.join(&name), join_disp(&link_disp_base, &name))
        } else {
            (link_base.clone(), link_disp_base.clone())
        };
        let tp_opt = if !sym { tp_resolved } else { None };
        let mut replace_existing = false;
        if let Some(ref tp) = tp_opt {
            if let Err(e) = fs::symlink_metadata(tp) {
                err_act(io, "ln: failed to access", &t, &e);
                st = 1;
                continue;
            }
        }
        if let Ok(lp_meta) = fs::symlink_metadata(&lp) {
            if let Some(ref tp) = tp_opt {
                if same_file_id(tp, &lp, false, false) && same_dir_entry(tp, &lp) {
                    io.errf(format_args!("ln: '{}' and '{}' are the same file\n", t, lp_disp));
                    st = 1;
                    continue;
                }
            } else if !lp_meta.file_type().is_symlink() && same_dir_entry(&path::resolve(cwd, &t), &lp) {
                io.errf(format_args!("ln: '{}' and '{}' are the same file\n", t, lp_disp));
                st = 1;
                continue;
            }
            // Refuse overwriting an existing real directory (even with -f / -T / -i).
            if !lp_meta.file_type().is_symlink() && lp_meta.file_type().is_dir() {
                io.errf(format_args!("ln: '{}': cannot overwrite directory\n", lp_disp));
                st = 1;
                continue;
            }
            if interactive {
                if !confirm_prompt(io, format_args!("ln: replace '{}'? ", lp_disp)) {
                    st = 1;
                    continue;
                }
                replace_existing = true;
            } else if force {
                replace_existing = true;
            } else {
                let kind = if sym { "symbolic" } else { "hard" };
                io.errf(format_args!("ln: failed to create {} link '{}': File exists\n", kind, lp_disp));
                st = 1;
                continue;
            }
        }
        let mut shown_target = t.clone();
        let make_at = |dest: &Path, shown: &mut String| -> std::io::Result<()> {
            if sym {
                let (disp, targ_str) = ln_symlink_target_w(&t, cwd, &lp, relative, path::IS_WIN);
                *shown = disp;
                make_symlink(Path::new(&targ_str), dest)
            } else {
                fs::hard_link(tp_opt.as_ref().unwrap(), dest)
            }
        };
        let res = if replace_existing {
            // Create the new link at an exclusive sibling temp path first so any failure
            // (missing target, insufficient Windows symlink privilege, etc.) never deletes `lp`.
            let tmp_lp = unique_sibling_path(&lp, "ln");
            match make_at(&tmp_lp, &mut shown_target) {
                Ok(()) => match commit_replace_entry(&tmp_lp, &lp) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_lp).or_else(|_| fs::remove_dir(&tmp_lp));
                        Err(e)
                    }
                },
                Err(e) => Err(e),
            }
        } else {
            make_at(&lp, &mut shown_target)
        };
        match res {
            Ok(()) => {
                if verbose {
                    let arrow = if sym { "->" } else { "=>" };
                    io.outf(format_args!("'{}' {} '{}'\n", lp_disp, arrow, shown_target));
                }
            }
            Err(e) => {
                err_act(io, "ln: failed to create link", &lp_disp, &e);
                st = 1;
            }
        }
    }
    st
}

// ========================================================================= ls

#[derive(Clone, Copy, PartialEq, Eq)]
enum LsSort {
    Default,
    Name,
    Time,
    Size,
    Version,
    Ext,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LsTimeStyle {
    Locale,
    FullIso,
    LongIso,
    Iso,
}

fn parse_ls_time_style(val: &str) -> Option<(LsTimeStyle, Option<String>)> {
    if let Some(fmt) = val.strip_prefix('+') {
        return Some((LsTimeStyle::Locale, Some(fmt.to_string())));
    }
    let s = val.strip_prefix("posix-").unwrap_or(val);
    match s {
        "full-iso" => Some((LsTimeStyle::FullIso, None)),
        "long-iso" => Some((LsTimeStyle::LongIso, None)),
        "iso" => Some((LsTimeStyle::Iso, None)),
        "locale" => Some((LsTimeStyle::Locale, None)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct LsOpts {
    all: bool,
    almost_all: bool,
    long: bool,
    comma: bool,
    quote: bool,
    escape: bool,
    omit_owner: bool,
    omit_group: bool,
    numeric_ids: bool,
    deref: bool,
    recursive: bool,
    reverse: bool,
    sort_by: LsSort,
    time_kind: char, // 'm', 'u' (atime), 'c' (ctime)
    time_style: LsTimeStyle,
    human: bool,
    dir_only: bool,
    classify: bool,
    slash_dir: bool,
    group_dirs_first: bool,
    posix_blocks: bool,
}

fn push_ls_name(out: &mut String, name: &str, quote: bool, escape: bool) {
    if !quote && !escape {
        out.push_str(name);
        return;
    }
    if quote {
        out.push('"');
    }
    for ch in name.chars() {
        match ch {
            '"' if quote => out.push_str("\\\""),
            ' ' if escape => out.push_str("\\ "),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x07' if escape => out.push_str("\\a"),
            '\x08' if escape => out.push_str("\\b"),
            '\x0c' if escape => out.push_str("\\f"),
            '\x0b' if escape => out.push_str("\\v"),
            c if escape && ((c as u32) < 0x20 || (c as u32) == 0x7f) => {
                let _ = write!(out, "\\{:03o}", c as u32);
            }
            c => out.push(c),
        }
    }
    if quote {
        out.push('"');
    }
}

fn ls_time_of(m: &fs::Metadata, kind: char) -> SystemTime {
    match kind {
        'u' => m.accessed().or_else(|_| m.modified()).unwrap_or(UNIX_EPOCH),
        'c' => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                epoch_to_systime(m.ctime(), m.ctime_nsec().clamp(0, 999_999_999) as u32)
            }
            #[cfg(not(unix))]
            {
                m.created().or_else(|_| m.modified()).unwrap_or(UNIX_EPOCH)
            }
        }
        _ => m.modified().unwrap_or(UNIX_EPOCH),
    }
}

fn ext_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(pos) if pos > 0 => &name[pos + 1..],
        _ => "",
    }
}

#[inline(never)]
fn human_size_base(n: u64, base: u128, units: &[char; 6]) -> String {
    if (n as u128) < base {
        return format!("{}", n);
    }
    let mut unit_sz: u128 = base;
    let nv = n as u128;
    for &u in units {
        let tenths = (nv * 10 + unit_sz - 1) / unit_sz;
        if tenths < 100 {
            return format!("{}.{}{}", tenths / 10, tenths % 10, u);
        }
        let whole = (nv + unit_sz - 1) / unit_sz;
        if whole < base || u == 'E' {
            return format!("{}{}", whole, u);
        }
        unit_sz *= base;
    }
    format!("{}E", nv / unit_sz.max(1))
}

/// GNU `ls -lh` / `du -h` ceiling rounding (e.g. 1024 -> 1.0K, 1025 -> 1.1K, 577786 -> 565K).
#[inline(never)]
fn human_size(n: u64) -> String {
    human_size_base(n, 1024, &['K', 'M', 'G', 'T', 'P', 'E'])
}

#[inline(never)]
fn human_size_si(n: u64) -> String {
    human_size_base(n, 1000, &['k', 'M', 'G', 'T', 'P', 'E'])
}

#[cfg(unix)]
fn format_unix_perms(mode: u32) -> String {
    let mut s = [b'-'; 9];
    if mode & 0o400 != 0 { s[0] = b'r'; }
    if mode & 0o200 != 0 { s[1] = b'w'; }
    s[2] = match (mode & 0o100 != 0, mode & 0o4000 != 0) {
        (true, true) => b's',
        (false, true) => b'S',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    if mode & 0o040 != 0 { s[3] = b'r'; }
    if mode & 0o020 != 0 { s[4] = b'w'; }
    s[5] = match (mode & 0o010 != 0, mode & 0o2000 != 0) {
        (true, true) => b's',
        (false, true) => b'S',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    if mode & 0o004 != 0 { s[6] = b'r'; }
    if mode & 0o002 != 0 { s[7] = b'w'; }
    s[8] = match (mode & 0o001 != 0, mode & 0o1000 != 0) {
        (true, true) => b't',
        (false, true) => b'T',
        (true, false) => b'x',
        (false, false) => b'-',
    };
    String::from_utf8(s.to_vec()).unwrap()
}

#[derive(Default)]
struct LsIdCache {
    #[cfg(unix)]
    users: Vec<(u32, String)>,
    #[cfg(unix)]
    groups: Vec<(u32, String)>,
}

#[cfg(unix)]
static UNIX_ID_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
impl LsIdCache {
    fn user(&mut self, uid: u32) -> String {
        if let Some((_, s)) = self.users.iter().find(|(k, _)| *k == uid) {
            return s.clone();
        }
        let name = {
            let _guard = UNIX_ID_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let pw = libc::getpwuid(uid as libc::uid_t);
                if !pw.is_null() && !(*pw).pw_name.is_null() {
                    std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
                } else {
                    uid.to_string()
                }
            }
        };
        self.users.push((uid, name.clone()));
        name
    }
    fn group(&mut self, gid: u32) -> String {
        if let Some((_, s)) = self.groups.iter().find(|(k, _)| *k == gid) {
            return s.clone();
        }
        let name = {
            let _guard = UNIX_ID_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let gr = libc::getgrgid(gid as libc::gid_t);
                if !gr.is_null() && !(*gr).gr_name.is_null() {
                    std::ffi::CStr::from_ptr((*gr).gr_name).to_string_lossy().into_owned()
                } else {
                    gid.to_string()
                }
            }
        };
        self.groups.push((gid, name.clone()));
        name
    }
}

struct LsEntry {
    name: String,
    path: PathBuf,
    ft: Option<fs::FileType>,
    meta: Option<fs::Metadata>,
    is_dir: bool,
    size: u64,
    mtime: SystemTime,
}

#[inline]
fn ls_needs_full_meta(opts: LsOpts) -> bool {
    if opts.long || matches!(opts.sort_by, LsSort::Time | LsSort::Size) {
        return true;
    }
    #[cfg(unix)]
    if opts.classify {
        return true;
    }
    false
}

#[inline]
fn ls_needs_ft(opts: LsOpts) -> bool {
    opts.recursive || opts.classify || opts.slash_dir || opts.group_dirs_first || opts.deref || ls_needs_full_meta(opts)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fmt_ls_entry(
    out: &mut String,
    name: &str,
    p: &Path,
    cached_ft: Option<fs::FileType>,
    cached_meta: Option<&fs::Metadata>,
    opts: LsOpts,
    time_fmt: Option<&str>,
    tz_env: Option<&str>,
    now_secs: i64,
    ids: &mut LsIdCache,
) {
    let mut fetched_meta: Option<fs::Metadata> = None;
    let suffix = if opts.classify {
        let ft = cached_meta.map(|m| m.file_type()).or(cached_ft).or_else(|| {
            fetched_meta = if opts.deref { fs::metadata(p).ok() } else { fs::symlink_metadata(p).ok() };
            fetched_meta.as_ref().map(|m| m.file_type())
        });
        match ft {
            Some(t) if t.is_symlink() => "@",
            Some(t) if t.is_dir() => "/",
            Some(_) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if cached_meta.is_none() && fetched_meta.is_none() {
                        fetched_meta = if opts.deref { fs::metadata(p).ok() } else { fs::symlink_metadata(p).ok() };
                    }
                    let m = cached_meta.or(fetched_meta.as_ref());
                    if m.is_some_and(|x| x.permissions().mode() & 0o111 != 0) { "*" } else { "" }
                }
                #[cfg(not(unix))]
                {
                    if is_win_exe(name) { "*" } else { "" }
                }
            }
            None => "",
        }
    } else if opts.slash_dir {
        let is_d = cached_meta
            .map(|m| m.is_dir())
            .or_else(|| cached_ft.map(|t| t.is_dir()))
            .unwrap_or_else(|| {
                fetched_meta = if opts.deref { fs::metadata(p).ok() } else { fs::symlink_metadata(p).ok() };
                fetched_meta.as_ref().is_some_and(|m| m.is_dir())
            });
        if is_d { "/" } else { "" }
    } else {
        ""
    };
    if !opts.long {
        push_ls_name(out, name, opts.quote, opts.escape);
        out.push_str(suffix);
        if !opts.comma {
            out.push('\n');
        }
        return;
    }
    let _ = &ids;
    let m_ref = match cached_meta.or(fetched_meta.as_ref()) {
        Some(m) => Some(m),
        None => {
            // Only fall back to stat if caller did not already attempt it (when deref failed, cached_ft marks broken link).
            if cached_ft.is_none() {
                fetched_meta = if opts.deref { fs::metadata(p).ok() } else { fs::symlink_metadata(p).ok() };
            }
            fetched_meta.as_ref()
        }
    };
    let Some(m) = m_ref else {
        #[cfg(windows)]
        if name == "/dev/null" || p.as_os_str().eq_ignore_ascii_case("NUL") {
            let id = if opts.numeric_ids { "0" } else { "root" };
            out.push_str("crw-rw-rw- 1");
            if !opts.omit_owner { out.push(' '); out.push_str(id); }
            if !opts.omit_group { out.push(' '); out.push_str(id); }
            let _ = write!(out, " {:>8} {:>12} ", "1, 3", "Jan  1  1970");
            push_ls_name(out, name, opts.quote, opts.escape);
            out.push('\n');
            return;
        }
        let tc = if cached_ft.is_some_and(|t| t.is_symlink())
            || fs::symlink_metadata(p).is_ok_and(|lm| lm.file_type().is_symlink())
        {
            'l'
        } else {
            '?'
        };
        let _ = write!(out, "{}????????? ?", tc);
        if !opts.omit_owner { out.push_str(" ?"); }
        if !opts.omit_group { out.push_str(" ?"); }
        let mut nm = String::new();
        push_ls_name(&mut nm, name, opts.quote, opts.escape);
        let _ = writeln!(out, " {:>8} {:>12} {}", "?", "?", nm);
        return;
    };
    let ft = m.file_type();
    let ftype = if ft.is_symlink() { 'l' } else if ft.is_dir() { 'd' } else { '-' };
    #[cfg(unix)]
    let (perms, nlink, owner_s, group_s) = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let ow = if opts.numeric_ids { m.uid().to_string() } else { ids.user(m.uid()) };
        let gr = if opts.numeric_ids { m.gid().to_string() } else { ids.group(m.gid()) };
        (format_unix_perms(m.permissions().mode()), m.nlink(), ow, gr)
    };
    #[cfg(not(unix))]
    let (perms, nlink, owner_s, group_s) = {
        let ro = m.permissions().readonly();
        let exe = is_win_exe(name);
        let s = if ft.is_dir() || exe {
            if ro { "r-xr-xr-x" } else { "rwxr-xr-x" }
        } else if ro {
            "r--r--r--"
        } else {
            "rw-r--r--"
        };
        let id = if opts.numeric_ids { "0" } else { "user" };
        (s, 1u64, id, id)
    };
    let sz = m.len();
    let (mtime, mtime_ns) = systime_to_epoch(ls_time_of(&m, opts.time_kind));
    let (tz_off, tz_name, _) = sys_ops::resolve_tz_at(tz_env, false, mtime);
    let recent = (now_secs - mtime).abs() <= 180 * 86400;
    let _ = write!(out, "{}{} {}", ftype, perms, nlink);
    if !opts.omit_owner { out.push(' '); out.push_str(&owner_s); }
    if !opts.omit_group { out.push(' '); out.push_str(&group_s); }
    if opts.human {
        let _ = write!(out, " {:>5}", human_size(sz));
    } else {
        let _ = write!(out, " {:>8}", sz);
    }
    if let Some(fmt) = time_fmt {
        let chosen = match fmt.split_once('\n') {
            Some((old_f, rec_f)) => if recent { rec_f } else { old_f },
            None => fmt,
        };
        out.push(' ');
        out.push_str(&sys_ops::format_date(chosen, mtime, mtime_ns, tz_off, &tz_name));
        out.push(' ');
    } else {
        match opts.time_style {
            LsTimeStyle::FullIso => {
                out.push(' ');
                out.push_str(&sys_ops::format_date("%Y-%m-%d %H:%M:%S.%N %z", mtime, mtime_ns, tz_off, &tz_name));
                out.push(' ');
            }
            LsTimeStyle::LongIso => {
                out.push(' ');
                out.push_str(&sys_ops::format_date("%Y-%m-%d %H:%M", mtime, mtime_ns, tz_off, &tz_name));
                out.push(' ');
            }
            LsTimeStyle::Iso => {
                out.push(' ');
                let f = if recent { "%m-%d %H:%M" } else { "%Y-%m-%d " };
                out.push_str(&sys_ops::format_date(f, mtime, mtime_ns, tz_off, &tz_name));
                out.push(' ');
            }
            LsTimeStyle::Locale => {
                let local = mtime + tz_off;
                let days = local.div_euclid(86400);
                let rem = local.rem_euclid(86400);
                let (yr, mo, d) = sys_ops::civil_from_days(days);
                let h = rem / 3600;
                let mi = (rem % 3600) / 60;
                const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                if !recent {
                    let _ = write!(out, " {} {:2} {:>5} ", MON[(mo - 1) as usize], d, yr);
                } else {
                    let _ = write!(out, " {} {:2} {:02}:{:02} ", MON[(mo - 1) as usize], d, h, mi);
                }
            }
        }
    }
    push_ls_name(out, name, opts.quote, opts.escape);
    out.push_str(suffix);
    if ftype == 'l' && !opts.deref {
        if let Ok(t) = fs::read_link(p) {
            out.push_str(" -> ");
            let disp = if path::IS_WIN {
                t.to_string_lossy().replace('\\', "/")
            } else {
                t.to_string_lossy().into_owned()
            };
            push_ls_name(out, &disp, opts.quote, opts.escape);
        }
    }
    out.push('\n');
}

#[inline(never)]
fn sort_ls_entries(entries: &mut [LsEntry], opts: LsOpts) {
    if opts.sort_by == LsSort::None {
        return;
    }
    crate::applets::sort_cold(entries, |a, b| {
        if opts.group_dirs_first && a.is_dir != b.is_dir {
            return b.is_dir.cmp(&a.is_dir);
        }
        let ord = match opts.sort_by {
            LsSort::Time => b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)),
            LsSort::Size => b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)),
            LsSort::Version => crate::applets::text::cmp_file_version(a.name.as_bytes(), b.name.as_bytes()),
            LsSort::Ext => ext_of(&a.name).cmp(ext_of(&b.name)).then_with(|| a.name.cmp(&b.name)),
            LsSort::Default | LsSort::Name | LsSort::None => a.name.cmp(&b.name),
        };
        if opts.reverse { ord.reverse() } else { ord }
    });
}

#[inline(never)]
fn sort_ls_names(names: &mut [String], opts: LsOpts) {
    match opts.sort_by {
        LsSort::None => return,
        LsSort::Default | LsSort::Name => {
            crate::applets::sort_strs(names);
            if opts.reverse {
                names.reverse();
            }
            return;
        }
        _ => {}
    }
    crate::applets::sort_cold(names, |a, b| {
        let ord = match opts.sort_by {
            LsSort::Version => crate::applets::text::cmp_file_version(a.as_bytes(), b.as_bytes()),
            LsSort::Ext => ext_of(a).cmp(ext_of(b)).then_with(|| a.cmp(b)),
            _ => a.cmp(b),
        };
        if opts.reverse { ord.reverse() } else { ord }
    });
}

#[allow(clippy::too_many_arguments)]
fn list_dir(disp: &str, p: &Path, opts: LsOpts, time_fmt: Option<&str>, tz_env: Option<&str>, ignores: &[crate::pattern::Pattern], show_hdr: bool, first: &mut bool, out: &mut String, io: &Io, now_secs: i64, ids: &mut LsIdCache) -> i32 {
    let rd = match fs::read_dir(p) {
        Ok(r) => r,
        Err(e) => {
            err_act(io, "ls: cannot open directory", disp, &e);
            return 2;
        }
    };
    let is_ignored = |name: &str| ignores.iter().any(|pat| pat.matches(name));
    // Fast path: plain name-only listing needs zero per-entry metadata syscalls and zero PathBuf allocations.
    if !ls_needs_ft(opts) {
        let mut names: Vec<String> = Vec::new();
        if opts.all {
            names.push(".".into());
            names.push("..".into());
        }
        for ent in rd.flatten() {
            let name = ent.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
            if !opts.all && !opts.almost_all && name.starts_with('.') {
                continue;
            }
            if is_ignored(&name) {
                continue;
            }
            names.push(name);
        }
        sort_ls_names(&mut names, opts);
        if show_hdr {
            if !*first {
                out.push('\n');
            }
            out.push_str(disp);
            out.push_str(":\n");
        }
        *first = false;
        let est: usize = names.iter().map(|s| s.len() + 2).sum();
        out.reserve(est);
        if opts.comma {
            for (idx, n) in names.iter().enumerate() {
                if idx > 0 { out.push_str(", "); }
                push_ls_name(out, n, opts.quote, opts.escape);
            }
            if !names.is_empty() { out.push('\n'); }
        } else {
            for n in &names {
                push_ls_name(out, n, opts.quote, opts.escape);
                out.push('\n');
            }
        }
        return 0;
    }

    let need_meta = ls_needs_full_meta(opts);
    let mut st = 0;
    let mut entries: Vec<LsEntry> = Vec::new();
    if opts.all {
        let dot_m = fs::metadata(p).ok();
        let dot_ft = dot_m.as_ref().map(|x| x.file_type());
        let dot_mt = dot_m.as_ref().map(|x| ls_time_of(x, opts.time_kind)).unwrap_or(UNIX_EPOCH);
        let dot_sz = dot_m.as_ref().map(|x| x.len()).unwrap_or(0);
        entries.push(LsEntry { name: ".".into(), path: p.to_path_buf(), ft: dot_ft, meta: dot_m, is_dir: true, size: dot_sz, mtime: dot_mt });
        let pp = p.join("..");
        let pdot_m = fs::metadata(&pp).ok();
        let pdot_ft = pdot_m.as_ref().map(|x| x.file_type());
        let pdot_mt = pdot_m.as_ref().map(|x| ls_time_of(x, opts.time_kind)).unwrap_or(UNIX_EPOCH);
        let pdot_sz = pdot_m.as_ref().map(|x| x.len()).unwrap_or(0);
        entries.push(LsEntry { name: "..".into(), path: pp, ft: pdot_ft, meta: pdot_m, is_dir: true, size: pdot_sz, mtime: pdot_mt });
    }
    for ent in rd.flatten() {
        let name = ent.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
        if !opts.all && !opts.almost_all && name.starts_with('.') {
            continue;
        }
        if is_ignored(&name) {
            continue;
        }
        // DirEntry::file_type() reads FindNextFileW attributes on Windows and d_type on Unix (zero extra syscalls).
        let raw_ft = ent.file_type().ok();
        let is_sym = raw_ft.is_some_and(|t| t.is_symlink());
        let need_path = opts.recursive || opts.deref || need_meta || raw_ft.is_none() || is_sym;
        let ep = if need_path { path::win_verbatim_if_trailing(ent.path()) } else { PathBuf::new() };
        let (ft, meta) = if opts.deref {
            if is_sym || raw_ft.is_none() || (cfg!(not(windows)) && need_meta) {
                match fs::metadata(&ep) {
                    Ok(m) => (Some(m.file_type()), Some(m)),
                    Err(e) => {
                        let full = join_disp(disp, &name);
                        err_act(io, "ls: cannot access", &full, &e);
                        st = st.max(1);
                        (raw_ft, None)
                    }
                }
            } else if need_meta {
                // Windows non-symlink: DirEntry::metadata() reads cached WIN32_FIND_DATAW (zero extra syscalls).
                let m = ent.metadata().ok();
                (m.as_ref().map(|x| x.file_type()).or(raw_ft), m)
            } else {
                (raw_ft, None)
            }
        } else if need_meta {
            #[cfg(windows)]
            let m = if raw_ft.is_some_and(|t| !t.is_symlink()) {
                ent.metadata().ok()
            } else {
                fs::symlink_metadata(&ep).ok()
            };
            #[cfg(not(windows))]
            let m = fs::symlink_metadata(&ep).ok();
            (m.as_ref().map(|x| x.file_type()).or(raw_ft), m)
        } else {
            (raw_ft, None)
        };
        let is_dir = ft.is_some_and(|t| t.is_dir());
        let size = meta.as_ref().map(|x| x.len()).unwrap_or(0);
        let mtime = if opts.sort_by == LsSort::Time {
            meta.as_ref().map(|x| ls_time_of(x, opts.time_kind)).unwrap_or(UNIX_EPOCH)
        } else {
            UNIX_EPOCH
        };
        entries.push(LsEntry { name, path: ep, ft, meta, is_dir, size, mtime });
    }
    sort_ls_entries(&mut entries, opts);
    if show_hdr || opts.recursive {
        if !*first {
            out.push('\n');
        }
        *first = false;
        out.push_str(disp);
        out.push_str(":\n");
    } else {
        *first = false;
    }
    if opts.long {
        #[cfg(unix)]
        let total_blocks: u64 = {
            use std::os::unix::fs::MetadataExt;
            entries
                .iter()
                .map(|e| {
                    e.meta
                        .as_ref()
                        .map(|x| if opts.posix_blocks { x.blocks() } else { (x.blocks() + 1) / 2 })
                        .unwrap_or(0)
                })
                .sum()
        };
        #[cfg(not(unix))]
        let total_blocks: u64 = entries
            .iter()
            .map(|e| if opts.posix_blocks { (e.size + 511) / 512 } else { (e.size + 1023) / 1024 })
            .sum();
        if opts.human {
            let block_sz: u64 = if opts.posix_blocks { 512 } else { 1024 };
            let _ = writeln!(out, "total {}", human_size(total_blocks.saturating_mul(block_sz)));
        } else {
            let _ = writeln!(out, "total {}", total_blocks);
        }
    }
    if opts.comma && !opts.long {
        for (idx, e) in entries.iter().enumerate() {
            if idx > 0 { out.push_str(", "); }
            fmt_ls_entry(out, &e.name, &e.path, e.ft, e.meta.as_ref(), opts, time_fmt, tz_env, now_secs, ids);
        }
        if !entries.is_empty() { out.push('\n'); }
    } else {
        for e in &entries {
            fmt_ls_entry(out, &e.name, &e.path, e.ft, e.meta.as_ref(), opts, time_fmt, tz_env, now_secs, ids);
        }
    }
    if opts.recursive {
        for e in &entries {
            if e.is_dir && e.name != "." && e.name != ".." {
                let sub_disp = join_disp(disp, &e.name);
                let r = list_dir(&sub_disp, &e.path, opts, time_fmt, tz_env, ignores, true, first, out, io, now_secs, ids);
                if r > st { st = r; }
            }
        }
    }
    st
}

#[inline(never)]
pub fn ls_with_ctx(args: &[String], io: &Io, cwd: &Path, ctx: Option<&str>) -> i32 {
    let (posix_blocks, tz_ctx) = match ctx {
        Some(s) => match s.split_once('\0') {
            Some((p, tz)) => (p == "P", (!tz.is_empty()).then_some(tz)),
            None => (s == "P", None),
        },
        None => (false, None),
    };
    let mut opts = LsOpts {
        all: false, almost_all: false, long: false, comma: false, quote: false, escape: false,
        omit_owner: false, omit_group: false,
        numeric_ids: false, deref: false, recursive: false, reverse: false,
        sort_by: LsSort::Default, time_kind: 'm', time_style: LsTimeStyle::Locale,
        human: false, dir_only: false,
        classify: false, slash_dir: false, group_dirs_first: false, posix_blocks,
    };
    let mut time_fmt: Option<String> = None;
    let mut ignore_pats: Vec<String> = Vec::new();
    let mut hide_pats: Vec<String> = Vec::new();
    let mut targets = Vec::new();
    let mut done = false;
    let mut idx = 0;
    while idx < args.len() {
        let a = &args[idx];
        if !done && a == "--" {
            done = true;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            match a.as_str() {
                "--all" => opts.all = true,
                "--almost-all" => opts.almost_all = true,
                "--recursive" => opts.recursive = true,
                "--reverse" => opts.reverse = true,
                "--human-readable" => opts.human = true,
                "--directory" => opts.dir_only = true,
                "--classify" => opts.classify = true,
                "--dereference" => opts.deref = true,
                "--quote-name" => { opts.quote = true; opts.escape = false; }
                "--escape" => { opts.escape = true; opts.quote = false; }
                "--numeric-uid-gid" => { opts.long = true; opts.numeric_ids = true; }
                "--group-directories-first" => opts.group_dirs_first = true,
                "--ignore" => {
                    idx += 1;
                    let Some(v) = args.get(idx) else { crate::applets::err_opt_arg(io, "ls", "--ignore"); return 2; };
                    ignore_pats.push(v.clone());
                }
                s if s.starts_with("--ignore=") => ignore_pats.push(s[9..].to_string()),
                "--hide" => {
                    idx += 1;
                    let Some(v) = args.get(idx) else { crate::applets::err_opt_arg(io, "ls", "--hide"); return 2; };
                    hide_pats.push(v.clone());
                }
                s if s.starts_with("--hide=") => hide_pats.push(s[7..].to_string()),
                "--color=never" | "--color=auto" => {}
                "--color" | "--color=always" => {
                    crate::applets::err_val(io, "ls", "unsupported option", &(a));
                    return 2;
                }
                s if s.starts_with("--color=") => {
                    crate::applets::err_arg_for(io, "ls", &(&s[8..]), "--color");
                    return 2;
                }
                "--full-time" => {
                    opts.long = true;
                    opts.comma = false;
                    opts.time_style = LsTimeStyle::FullIso;
                    time_fmt = None;
                }
                "--time-style" => {
                    idx += 1;
                    let Some(v) = args.get(idx) else { crate::applets::err_opt_arg(io, "ls", "--time-style"); return 2; };
                    match parse_ls_time_style(v) {
                        Some((ts, tf)) => { opts.time_style = ts; time_fmt = tf; }
                        None => { crate::applets::err_arg_for(io, "ls", v, "--time-style"); return 2; }
                    }
                }
                s if s.starts_with("--time-style=") => {
                    let v = &s["--time-style=".len()..];
                    match parse_ls_time_style(v) {
                        Some((ts, tf)) => { opts.time_style = ts; time_fmt = tf; }
                        None => { crate::applets::err_arg_for(io, "ls", v, "--time-style"); return 2; }
                    }
                }
                s if s.starts_with("--quoting-style") => {
                    crate::applets::err_val(io, "ls", "unsupported option", &(s));
                    return 2;
                }
                s if !s.starts_with("--") => {
                    let cs: Vec<char> = s[1..].chars().collect();
                    let mut ci = 0;
                    while ci < cs.len() {
                        let c = cs[ci];
                        match c {
                            'a' => opts.all = true,
                            'A' => opts.almost_all = true,
                            'l' => { opts.long = true; opts.comma = false; }
                            'm' => { opts.comma = true; opts.long = false; }
                            'Q' => { opts.quote = true; opts.escape = false; }
                            'b' => { opts.escape = true; opts.quote = false; }
                            'g' => { opts.long = true; opts.comma = false; opts.omit_owner = true; }
                            'o' => { opts.long = true; opts.comma = false; opts.omit_group = true; }
                            'n' => { opts.long = true; opts.comma = false; opts.numeric_ids = true; }
                            'G' => opts.omit_group = true,
                            'L' => opts.deref = true,
                            '1' => { opts.long = false; opts.comma = false; }
                            'v' => opts.sort_by = LsSort::Version,
                            'X' => opts.sort_by = LsSort::Ext,
                            'u' => opts.time_kind = 'u',
                            'c' => opts.time_kind = 'c',
                            'R' => opts.recursive = true,
                            'r' => opts.reverse = true,
                            't' => opts.sort_by = LsSort::Time,
                            'S' => opts.sort_by = LsSort::Size,
                            'U' | 'f' => { opts.sort_by = LsSort::None; if c == 'f' { opts.all = true; } }
                            'h' => opts.human = true,
                            'd' => opts.dir_only = true,
                            'F' => opts.classify = true,
                            'p' => opts.slash_dir = true,
                            'I' => {
                                let v: String = if ci + 1 < cs.len() {
                                    cs[ci + 1..].iter().collect()
                                } else {
                                    idx += 1;
                                    match args.get(idx) {
                                        Some(x) => x.clone(),
                                        None => { crate::applets::err_opt_arg(io, "ls", "-I"); return 2; }
                                    }
                                };
                                ignore_pats.push(v);
                                break;
                            }
                            'C' | 'x' | 'q' | 'i' | 's' | 'H' | 'k' => {
                                io.errf(format_args!("ls: unsupported option '-{}'\n", c));
                                return 2;
                            }
                            _ => {
                                crate::applets::err_invalid_opt(io, "ls", c);
                                return 2;
                            }
                        }
                        ci += 1;
                    }
                }
                _ => {
                    crate::applets::err_unrec_opt(io, "ls", a);
                    return 2;
                }
            }
        } else {
            targets.push(a.clone());
        }
        idx += 1;
    }
    let mut compiled_ignores: Vec<crate::pattern::Pattern> = ignore_pats.iter().map(|p| crate::pattern::compile_str(p)).collect();
    if !opts.all && !opts.almost_all {
        compiled_ignores.extend(hide_pats.iter().map(|p| crate::pattern::compile_str(p)));
    }
    if opts.sort_by == LsSort::Default {
        opts.sort_by = if !opts.long && matches!(opts.time_kind, 'u' | 'c') {
            LsSort::Time
        } else {
            LsSort::Name
        };
    }
    if targets.is_empty() {
        targets.push(".".into());
    }
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64).unwrap_or(0);
    let multi = targets.len() > 1;
    let mut out = String::new();
    let mut st = 0;
    let mut files: Vec<LsEntry> = Vec::new();
    let mut dirs: Vec<LsEntry> = Vec::new();
    for t in &targets {
        let p = path::resolve(cwd, t);
        #[cfg(windows)]
        if t == "/dev/null" || p.as_os_str().eq_ignore_ascii_case("NUL") {
            files.push(LsEntry {
                name: t.clone(),
                path: p,
                ft: None,
                meta: None,
                is_dir: false,
                size: 0,
                mtime: UNIX_EPOCH,
            });
            continue;
        }
        let trailing_slash = t.ends_with('/') || (cfg!(windows) && t.ends_with('\\'));
        let mres = if opts.deref || trailing_slash {
            fs::metadata(&p)
        } else {
            fs::symlink_metadata(&p)
        };
        match mres {
            Err(e) => {
                err_act(io, "ls: cannot access", t, &e);
                st = 2;
            }
            Ok(m) => {
                let follow_dir = opts.deref || trailing_slash || !(opts.long || opts.classify || opts.dir_only);
                let is_dir = if m.file_type().is_symlink() {
                    follow_dir && fs::metadata(&p).map(|x| x.is_dir()).unwrap_or(false)
                } else {
                    m.is_dir()
                };
                let ft = Some(m.file_type());
                let size = m.len();
                let mtime = ls_time_of(&m, opts.time_kind);
                let ent = LsEntry { name: t.clone(), path: p, ft, meta: Some(m), is_dir, size, mtime };
                if is_dir && !opts.dir_only {
                    dirs.push(ent);
                } else {
                    files.push(ent);
                }
            }
        }
    }
    sort_ls_entries(&mut files, opts);
    sort_ls_entries(&mut dirs, opts);
    let tz_owned = if tz_ctx.is_none() { std::env::var("TZ").ok() } else { None };
    let tz_env = tz_ctx.or(tz_owned.as_deref());
    let mut first = true;
    let mut ids = LsIdCache::default();
    if opts.comma && !opts.long && !files.is_empty() {
        for (idx, e) in files.iter().enumerate() {
            if idx > 0 { out.push_str(", "); }
            fmt_ls_entry(&mut out, &e.name, &e.path, e.ft, e.meta.as_ref(), opts, time_fmt.as_deref(), tz_env, now_secs, &mut ids);
        }
        out.push('\n');
        first = false;
    } else {
        for e in &files {
            fmt_ls_entry(&mut out, &e.name, &e.path, e.ft, e.meta.as_ref(), opts, time_fmt.as_deref(), tz_env, now_secs, &mut ids);
            first = false;
        }
    }
    for e in &dirs {
        let r = list_dir(&e.name, &e.path, opts, time_fmt.as_deref(), tz_env, &compiled_ignores, multi || !files.is_empty(), &mut first, &mut out, io, now_secs, &mut ids);
        if r > st { st = r; }
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

// ========================================================================= realpath

#[inline(never)]
fn lexical_abs(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(pr) => out.push(pr.as_os_str()),
            Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

#[inline(never)]
fn rel_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let f: Vec<Component> = from.components().collect();
    let t: Vec<Component> = to.components().collect();
    if f.first() != t.first() {
        return None;
    }
    let mut common = 0;
    while common < f.len() && common < t.len() && f[common] == t[common] {
        common += 1;
    }
    let mut res = PathBuf::new();
    for _ in common..f.len() {
        res.push("..");
    }
    for c in &t[common..] {
        res.push(c.as_os_str());
    }
    if res.as_os_str().is_empty() {
        res.push(".");
    }
    Some(res)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CanonMode {
    AllButLast,
    Existing,
    Missing,
}

fn push_path_comps(p: &Path, resolved: &mut PathBuf, stack: &mut Vec<std::ffi::OsString>, reset_root: bool) {
    let base = stack.len();
    if reset_root {
        resolved.clear();
    }
    for c in p.components() {
        match c {
            Component::Prefix(pr) if reset_root => resolved.push(pr.as_os_str()),
            Component::RootDir if reset_root => resolved.push(c.as_os_str()),
            Component::ParentDir => stack.push("..".into()),
            Component::Normal(n) => stack.push(n.to_os_string()),
            _ => {}
        }
    }
    stack[base..].reverse();
}

fn ends_with_dot_comp(s: &str) -> bool {
    let t = s.trim_end_matches(|c| c == '/' || (cfg!(windows) && c == '\\'));
    t == "." || t.ends_with("/.") || (cfg!(windows) && t.ends_with("\\."))
}

#[inline(never)]
fn logical_abs_checked(abs: &Path, trailing_slash: bool, trailing_dot: bool, mode: CanonMode, no_symlinks: bool) -> Result<PathBuf, std::io::Error> {
    let mut cur = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::Prefix(p) => cur.push(p.as_os_str()),
            std::path::Component::RootDir => cur.push(c.as_os_str()),
            std::path::Component::CurDir => {
                if no_symlinks && mode != CanonMode::Missing {
                    if let Ok(m) = fs::metadata(&cur) {
                        if !m.is_dir() {
                            return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                        }
                    }
                }
            }
            std::path::Component::ParentDir => {
                if mode != CanonMode::Missing {
                    let m = fs::metadata(&cur)?;
                    if !m.is_dir() {
                        return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                    }
                }
                cur.pop();
            }
            std::path::Component::Normal(n) => {
                if no_symlinks && mode != CanonMode::Missing {
                    if let Ok(m) = fs::metadata(&cur) {
                        if !m.is_dir() {
                            return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                        }
                    }
                }
                cur.push(n);
            }
        }
    }
    if no_symlinks && mode != CanonMode::Missing {
        match fs::metadata(&cur) {
            Ok(m) => {
                if (trailing_slash || trailing_dot) && !m.is_dir() {
                    return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                }
            }
            Err(e) => {
                if mode == CanonMode::Existing || trailing_dot || e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e);
                }
            }
        }
    }
    Ok(cur)
}

#[inline(never)]
fn realpath_resolve(s: &str, cwd: &Path, mode: CanonMode, no_symlinks: bool, logical: bool) -> Result<PathBuf, std::io::Error> {
    if s.is_empty() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    let trailing_slash = s.ends_with('/') || (cfg!(windows) && s.ends_with('\\'));
    let trailing_dot = ends_with_dot_comp(s);
    let abs = path::resolve(cwd, s);
    if no_symlinks {
        return logical_abs_checked(&abs, trailing_slash, trailing_dot, mode, true);
    }
    let target = if logical { logical_abs_checked(&abs, trailing_slash, trailing_dot, mode, false)? } else { abs };
    if (mode == CanonMode::Existing || (mode == CanonMode::AllButLast && (!cfg!(windows) || !s.contains(".."))))
        && !trailing_dot
    {
        if let Ok(c) = fs::canonicalize(&target) {
            let cs = c.to_string_lossy();
            let clean = PathBuf::from(cs.strip_prefix(r"\\?\").unwrap_or(&cs));
            if trailing_slash && !clean.is_dir() {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
            }
            return Ok(clean);
        }
    }
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    let mut resolved = PathBuf::new();
    push_path_comps(&target, &mut resolved, &mut stack, true);
    let mut visited: rustc_hash::FxHashSet<PathBuf> = rustc_hash::FxHashSet::default();
    let mut hops = 0u32;
    let mut need_dir_at_end = trailing_slash || trailing_dot;
    let mut require_existing_dir_at_end = trailing_dot;
    let mut loop_origin: Option<(PathBuf, usize)> = None;
    while let Some(part) = stack.pop() {
        if part == "." {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(&part);
        let is_last = stack.is_empty();
        match fs::symlink_metadata(&resolved) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                let is_cycle = !visited.insert(resolved.clone()) || hops > 1000;
                if is_cycle {
                    if mode == CanonMode::Missing {
                        if let Some((orig_path, orig_rem)) = loop_origin.take() {
                            resolved = orig_path;
                            stack.truncate(orig_rem);
                        }
                        visited.clear();
                        continue;
                    }
                    return Err(std::io::Error::new(std::io::ErrorKind::Other, "Too many levels of symbolic links"));
                }
                if loop_origin.is_none() {
                    loop_origin = Some((resolved.clone(), stack.len()));
                }
                let link_target = fs::read_link(&resolved)?;
                let lt_str = link_target.to_string_lossy();
                if is_last {
                    if lt_str.ends_with('/') || (cfg!(windows) && lt_str.ends_with('\\')) {
                        need_dir_at_end = true;
                    }
                    if ends_with_dot_comp(&lt_str) {
                        need_dir_at_end = true;
                        require_existing_dir_at_end = true;
                    }
                }
                let is_abs = link_target.is_absolute();
                if !is_abs {
                    resolved.pop();
                }
                push_path_comps(&link_target, &mut resolved, &mut stack, is_abs);
            }
            Ok(m) => {
                if loop_origin.as_ref().is_some_and(|(_, rem)| stack.len() <= *rem) {
                    loop_origin = None;
                    visited.clear();
                }
                if mode != CanonMode::Missing && (!is_last || need_dir_at_end) && !m.is_dir() {
                    return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                }
            }
            Err(e) => {
                if loop_origin.as_ref().is_some_and(|(_, rem)| stack.len() <= *rem) {
                    loop_origin = None;
                    visited.clear();
                }
                if mode == CanonMode::Existing
                    || (mode == CanonMode::AllButLast && (!is_last || require_existing_dir_at_end))
                {
                    return Err(e);
                }
            }
        }
    }
    if mode != CanonMode::Missing && (need_dir_at_end || mode == CanonMode::Existing) {
        match fs::metadata(&resolved) {
            Ok(m) => {
                if need_dir_at_end && !m.is_dir() {
                    return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
                }
            }
            Err(e) => {
                if mode == CanonMode::Existing || require_existing_dir_at_end {
                    return Err(e);
                }
            }
        }
    }
    if let Ok(c) = fs::canonicalize(&resolved) {
        let cs = c.to_string_lossy();
        let clean = PathBuf::from(cs.strip_prefix(r"\\?\").unwrap_or(&cs));
        if mode != CanonMode::Missing && need_dir_at_end && !clean.is_dir() {
            return Err(std::io::Error::new(std::io::ErrorKind::Other, "Not a directory"));
        }
        return Ok(clean);
    }
    Ok(resolved)
}

#[inline(never)]
pub fn realpath(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut mode, mut no_symlinks, mut logical, mut quiet, mut zero) =
        (CanonMode::AllButLast, false, false, false, false);
    let mut rel_to: Option<String> = None;
    let mut rel_base_arg: Option<String> = None;
    let mut paths = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "-e" || a == "--canonicalize-existing" { mode = CanonMode::Existing; }
            else if a == "-m" || a == "--canonicalize-missing" { mode = CanonMode::Missing; }
            else if a == "-s" || a == "--no-symlinks" || a == "--strip" { no_symlinks = true; logical = false; }
            else if a == "-q" || a == "--quiet" { quiet = true; }
            else if a == "-z" || a == "--zero" { zero = true; }
            else if let Some(v) = a.strip_prefix("--relative-to=") { rel_to = Some(v.to_string()); }
            else if a == "--relative-to" {
                i += 1;
                match args.get(i) {
                    Some(v) => rel_to = Some(v.clone()),
                    None => { crate::applets::err_opt_arg(io, "realpath", "--relative-to"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--relative-base=") { rel_base_arg = Some(v.to_string()); }
            else if a == "--relative-base" {
                i += 1;
                match args.get(i) {
                    Some(v) => rel_base_arg = Some(v.clone()),
                    None => { crate::applets::err_opt_arg(io, "realpath", "--relative-base"); return 1; }
                }
            }
            else if a == "-P" || a == "--physical" { logical = false; no_symlinks = false; }
            else if a == "-L" || a == "--logical" { logical = true; no_symlinks = false; }
            else if !a.starts_with("--") {
                for c in a[1..].chars() {
                    match c {
                        'e' => mode = CanonMode::Existing,
                        'm' => mode = CanonMode::Missing,
                        's' => { no_symlinks = true; logical = false; }
                        'q' => quiet = true,
                        'z' => zero = true,
                        'P' => { logical = false; no_symlinks = false; }
                        'L' => { logical = true; no_symlinks = false; }
                        _ => {
                            crate::applets::err_invalid_opt(io, "realpath", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "realpath", a);
                return 1;
            }
        } else {
            paths.push(a.to_string());
        }
        i += 1;
    }
    if paths.is_empty() {
        io.err("realpath: missing operand\n");
        return 1;
    }
    let sep = if zero { '\0' } else { '\n' };
    let rel_to_dir = match rel_to {
        Some(ref r) => match realpath_resolve(r, cwd, mode, no_symlinks, logical) {
            Ok(p) => Some(p),
            Err(e) => {
                if !quiet {
                    crate::applets::err_io(io, "realpath", r, &e);
                }
                return 1;
            }
        },
        None => None,
    };
    let rel_base_dir = match rel_base_arg {
        Some(ref r) => match realpath_resolve(r, cwd, mode, no_symlinks, logical) {
            Ok(p) => Some(p),
            Err(e) => {
                if !quiet {
                    crate::applets::err_io(io, "realpath", r, &e);
                }
                return 1;
            }
        },
        None => None,
    };
    let effective_rel_to = rel_to_dir.as_ref().or(rel_base_dir.as_ref());
    let mut out = String::new();
    let mut st = 0;
    for p in paths {
        match realpath_resolve(&p, cwd, mode, no_symlinks, logical) {
            Ok(res) => {
                let under_base = match rel_base_dir {
                    Some(ref rb) => res.starts_with(rb),
                    None => true,
                };
                let s = if under_base {
                    if let Some(base) = effective_rel_to {
                        if let Some(rp) = rel_path(base, &res) {
                            if path::IS_WIN { rp.to_string_lossy().replace('\\', "/") } else { rp.to_string_lossy().into_owned() }
                        } else {
                            path::to_posix(&res)
                        }
                    } else {
                        path::to_posix(&res)
                    }
                } else {
                    path::to_posix(&res)
                };
                out.push_str(&s);
                out.push(sep);
            }
            Err(e) => {
                if !quiet {
                    crate::applets::err_io(io, "realpath", &p, &e);
                }
                st = 1;
            }
        }
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

// ========================================================================= readlink

#[inline(never)]
pub fn readlink(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut canon: Option<CanonMode> = None;
    let (mut no_newline, mut verbose, mut zero) = (false, false, false);
    let mut paths = Vec::new();
    let mut done = false;
    for a in args {
        let s = a.as_str();
        if !done && s == "--" {
            done = true;
        } else if !done && s.starts_with('-') && s.len() > 1 {
            if s == "-f" || s == "--canonicalize" {
                canon = Some(CanonMode::AllButLast);
            } else if s == "-e" || s == "--canonicalize-existing" {
                canon = Some(CanonMode::Existing);
            } else if s == "-m" || s == "--canonicalize-missing" {
                canon = Some(CanonMode::Missing);
            } else if s == "-n" || s == "--no-newline" {
                no_newline = true;
            } else if s == "-q" || s == "--quiet" || s == "-s" || s == "--silent" {
                verbose = false;
            } else if s == "-v" || s == "--verbose" {
                verbose = true;
            } else if s == "-z" || s == "--zero" {
                zero = true;
            } else if !s.starts_with("--") {
                for c in s[1..].chars() {
                    match c {
                        'f' => canon = Some(CanonMode::AllButLast),
                        'e' => canon = Some(CanonMode::Existing),
                        'm' => canon = Some(CanonMode::Missing),
                        'n' => no_newline = true,
                        'q' | 's' => verbose = false,
                        'v' => verbose = true,
                        'z' => zero = true,
                        _ => {
                            crate::applets::err_invalid_opt(io, "readlink", c);
                            return 1;
                        }
                    }
                }
            } else {
                crate::applets::err_unrec_opt(io, "readlink", s);
                return 1;
            }
        } else {
            paths.push(a.clone());
        }
    }
    if paths.is_empty() {
        io.err("readlink: missing operand\n");
        return 1;
    }
    let sep = if zero { '\0' } else { '\n' };
    if no_newline && paths.len() > 1 {
        io.err("readlink: ignoring --no-newline with multiple arguments\n");
    }
    let suppress_nl = no_newline && paths.len() == 1;
    let mut out = String::new();
    let mut st = 0;
    for p in &paths {
        let res: std::io::Result<String> = match canon {
            Some(mode) => realpath_resolve(p, cwd, mode, false, false).map(|pb| path::to_posix(&pb)),
            None => {
                let full = path::resolve(cwd, p);
                std::fs::read_link(&full).map(|t| {
                    let s = t.to_string_lossy();
                    if path::IS_WIN { s.replace('\\', "/") } else { s.into_owned() }
                })
            }
        };
        match res {
            Ok(s) => {
                out.push_str(&s);
                if !suppress_nl {
                    out.push(sep);
                }
            }
            Err(e) => {
                if verbose {
                    crate::applets::err_io(io, "readlink", p, &e);
                }
                st = 1;
            }
        }
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

// ========================================================================= mktemp

#[inline(never)]
pub fn mktemp(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let (mut is_dir, mut dry_run, mut quiet, mut deprecated_t) = (false, false, false, false);
    let mut tmpdir: Option<String> = None;
    let mut suffix: Option<String> = None;
    let mut tmpl: Option<String> = None;
    let mut i = 0;
    let mut done = false;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" {
            done = true;
        } else if !done && (a == "-d" || a == "--directory") {
            is_dir = true;
        } else if !done && (a == "-u" || a == "--dry-run") {
            dry_run = true;
        } else if !done && (a == "-q" || a == "--quiet") {
            quiet = true;
        } else if !done && a == "-t" {
            deprecated_t = true;
            if tmpdir.is_none() {
                tmpdir = Some(String::new());
            }
        } else if !done && a == "--tmpdir" {
            // GNU: --tmpdir takes an OPTIONAL argument only via --tmpdir=DIR; bare --tmpdir does NOT consume next arg.
            tmpdir = Some(String::new());
        } else if !done && a.starts_with("--tmpdir=") {
            tmpdir = Some(a["--tmpdir=".len()..].to_string());
        } else if !done && a == "-p" {
            if i + 1 >= args.len() {
                io.err("mktemp: option requires an argument -- 'p'\n");
                return 1;
            }
            i += 1;
            tmpdir = Some(args[i].clone());
        } else if !done && a.starts_with("--suffix=") {
            suffix = Some(a["--suffix=".len()..].to_string());
        } else if !done && a == "--suffix" {
            if i + 1 >= args.len() {
                io.err("mktemp: option '--suffix' requires an argument\n");
                return 1;
            }
            i += 1;
            suffix = Some(args[i].clone());
        } else if !done && a.starts_with("--") {
            crate::applets::err_unrec_opt(io, "mktemp", a);
            return 1;
        } else if !done && a.starts_with('-') && a.len() > 1 {
            let bs = a.as_bytes();
            let mut k = 1;
            while k < bs.len() {
                match bs[k] {
                    b'd' => is_dir = true,
                    b'u' => dry_run = true,
                    b'q' => quiet = true,
                    b't' => {
                        deprecated_t = true;
                        if tmpdir.is_none() {
                            tmpdir = Some(String::new());
                        }
                    }
                    b'p' => {
                        if k + 1 < bs.len() {
                            tmpdir = Some(a[k + 1..].to_string());
                        } else if i + 1 < args.len() {
                            i += 1;
                            tmpdir = Some(args[i].clone());
                        } else {
                            io.err("mktemp: option requires an argument -- 'p'\n");
                            return 1;
                        }
                        break;
                    }
                    c => {
                        crate::applets::err_invalid_opt(io, "mktemp", c as char);
                        return 1;
                    }
                }
                k += 1;
            }
        } else {
            if tmpl.is_some() {
                io.err("mktemp: too many templates\n");
                return 1;
            }
            tmpl = Some(a.to_string());
        }
        i += 1;
    }

    let is_abs_str = |s: &str| -> bool {
        s.starts_with('/')
            || (path::IS_WIN && (s.starts_with('\\') || (s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':')))
    };

    // Resolve default temp directory while preserving relative TMPDIR display prefix (matches GNU).
    let norm_disp = |s: &str| -> String {
        if path::IS_WIN { s.replace('\\', "/") } else { s.to_string() }
    };
    let default_tmp_with_disp = || -> (PathBuf, Option<String>) {
        if let Some(v) = std::env::var_os("TMPDIR").filter(|v| !v.is_empty()) {
            let vs = v.to_string_lossy().to_string();
            let dir = path::resolve(cwd, &vs);
            let pfx = if is_abs_str(&vs) {
                None
            } else {
                let norm = norm_disp(&vs);
                Some(if norm.ends_with('/') { norm } else { format!("{}/", norm) })
            };
            (dir, pfx)
        } else {
            (std::env::temp_dir(), None)
        }
    };

    let suffix = suffix.map(|s| path::decode_path(&s).into_owned());
    if let Some(ref suf) = suffix {
        if suf.contains('/') || (path::IS_WIN && suf.contains('\\')) {
            io.errf(format_args!("mktemp: invalid suffix '{}', contains directory separator\n", suf));
            return 1;
        }
    }

    let explicit_suffix = suffix.as_deref().unwrap_or("");
    let has_explicit_suffix = suffix.is_some();

    let (base_dir, template, rel_disp_prefix): (PathBuf, String, Option<String>) = match (tmpl, tmpdir) {
        (None, None) => {
            let (dir, pfx) = default_tmp_with_disp();
            (dir, "tmp.XXXXXXXXXX".to_string(), pfx)
        }
        (None, Some(d)) => {
            if d.is_empty() {
                let (dir, pfx) = default_tmp_with_disp();
                (dir, "tmp.XXXXXXXXXX".to_string(), pfx)
            } else {
                let d_dec = path::decode_path(&d);
                let pfx = if is_abs_str(&d_dec) {
                    None
                } else {
                    let norm = norm_disp(&d_dec);
                    Some(if norm.ends_with('/') { norm } else { format!("{}/", norm) })
                };
                (path::resolve(cwd, &d), "tmp.XXXXXXXXXX".to_string(), pfx)
            }
        }
        (Some(t), None) => {
            let t_dec = path::decode_path(&t);
            if t_dec.contains('/') || (path::IS_WIN && t_dec.contains('\\')) {
                let rel_pfx = if !is_abs_str(&t_dec) {
                    let norm = norm_disp(&t_dec);
                    norm.rsplit_once('/').map(|(d, _)| format!("{}/", d))
                } else {
                    None
                };
                let p = path::resolve(cwd, &t);
                let dir = p.parent().map(|x| x.to_path_buf()).unwrap_or_else(|| cwd.to_path_buf());
                let name = p
                    .file_name()
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_else(|| t_dec.into_owned());
                (dir, name, rel_pfx)
            } else {
                (cwd.to_path_buf(), t_dec.into_owned(), Some(String::new()))
            }
        }
        (Some(t), Some(d)) => {
            let t_dec = path::decode_path(&t);
            let has_sep = t_dec.contains('/') || (path::IS_WIN && t_dec.contains('\\'));
            if deprecated_t && has_sep {
                io.errf(format_args!("mktemp: invalid template, '{}', contains directory separator\n", t));
                return 1;
            }
            if is_abs_str(&t_dec) {
                io.errf(format_args!("mktemp: invalid template, '{}'; with --tmpdir, it may not be absolute\n", t));
                return 1;
            }
            let (base_d, base_pfx) = if d.is_empty() {
                default_tmp_with_disp()
            } else {
                let d_dec = path::decode_path(&d);
                let pfx = if is_abs_str(&d_dec) {
                    None
                } else {
                    let norm = norm_disp(&d_dec);
                    Some(if norm.ends_with('/') { norm } else { format!("{}/", norm) })
                };
                (path::resolve(cwd, &d), pfx)
            };
            if has_sep {
                let norm_t = norm_disp(&t_dec);
                let (sub, name) = norm_t.rsplit_once('/').unwrap();
                let dir = base_d.join(sub);
                let pfx = base_pfx.map(|bp| format!("{}{}/", bp, sub));
                (dir, name.to_string(), pfx)
            } else {
                (base_d, t_dec.into_owned(), base_pfx)
            }
        }
    };

    if has_explicit_suffix && !template.ends_with('X') {
        io.errf(format_args!("mktemp: with --suffix, template '{}' must end in X\n", template));
        return 1;
    }

    // Find rightmost run of >= 3 'X'
    let bytes = template.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] != b'X' {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && bytes[start - 1] == b'X' {
        start -= 1;
    }
    if end - start < 3 {
        if !quiet {
            crate::applets::err_val(io, "mktemp", "too few X's in template", &(template));
        }
        return 1;
    }
    let prefix = &template[..start];
    let tail = format!("{}{}", &template[end..], explicit_suffix);
    let xlen = end - start;

    if dry_run {
        // GNU `mktemp -u`: allow non-existent parent dir, but reject an existing non-directory parent.
        let parent_not_dir = match fs::metadata(&base_dir) {
            Ok(m) => !m.is_dir(),
            Err(e) => {
                #[cfg(unix)]
                let notdir = e.raw_os_error() == Some(libc::ENOTDIR);
                #[cfg(not(unix))]
                let notdir = e.kind() == std::io::ErrorKind::NotADirectory;
                notdir
            }
        };
        if parent_not_dir {
            if !quiet {
                let kind = if is_dir { "directory" } else { "file" };
                let full_tmpl = match rel_disp_prefix {
                    Some(ref pfx) => format!("{}{}{}", pfx, template, explicit_suffix),
                    None => path::to_posix(&base_dir.join(format!("{}{}", template, explicit_suffix))),
                };
                io.errf(format_args!("mktemp: failed to create {} via template '{}': Not a directory\n", kind, full_tmpl));
            }
            return 1;
        }
    }

    for _ in 0..256 {
        let rand_part = crate::shell::random_alnum(xlen);
        let fname = format!("{}{}{}", prefix, rand_part, tail);
        let candidate = base_dir.join(&fname);
        let disp_out = || match rel_disp_prefix {
            Some(ref pfx) => format!("{}{}", pfx, fname),
            None => path::to_posix(&candidate),
        };
        if dry_run {
            if !candidate.exists() {
                io.outf(format_args!("{}\n", disp_out()));
                return 0;
            }
            continue;
        }
        let res = if is_dir {
            crate::shell::create_private_temp_dir(&candidate)
        } else {
            crate::shell::open_private_temp_file(&candidate).map(|_| ())
        };
        match res {
            Ok(()) => {
                io.outf(format_args!("{}\n", disp_out()));
                return 0;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                if !quiet {
                    let kind = if is_dir { "directory" } else { "file" };
                    let full_tmpl = match rel_disp_prefix {
                        Some(ref pfx) => format!("{}{}{}", pfx, template, explicit_suffix),
                        None => path::to_posix(&base_dir.join(format!("{}{}", template, explicit_suffix))),
                    };
                    io.errf(format_args!("mktemp: failed to create {} via template '{}': {}\n", kind, full_tmpl, io_err(&e)));
                }
                return 1;
            }
        }
    }
    if !quiet {
        io.err("mktemp: too many templates existed\n");
    }
    1
}

// ========================================================================= du

fn parse_block_size(s: &str) -> Option<u64> {
    parse_size_allow_zero(s, false)
}

fn parse_size_allow_zero(s: &str, allow_zero: bool) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() { return None; }
    let (num, mult) = if let Some(r) = s.strip_suffix("KB").or_else(|| s.strip_suffix("kB")) { (r, 1000u64) }
        else if let Some(r) = s.strip_suffix("MB") { (r, 1_000_000) }
        else if let Some(r) = s.strip_suffix("GB") { (r, 1_000_000_000) }
        else if let Some(r) = s.strip_suffix("TB") { (r, 1_000_000_000_000) }
        else if let Some(r) = s.strip_suffix("KiB").or_else(|| s.strip_suffix("kiB")) { (r, 1024) }
        else if let Some(r) = s.strip_suffix("MiB") { (r, 1024 * 1024) }
        else if let Some(r) = s.strip_suffix("GiB") { (r, 1024u64.pow(3)) }
        else if let Some(r) = s.strip_suffix("TiB") { (r, 1024u64.pow(4)) }
        else if let Some(r) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) { (r, 1024) }
        else if let Some(r) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) { (r, 1024 * 1024) }
        else if let Some(r) = s.strip_suffix('G').or_else(|| s.strip_suffix('g')) { (r, 1024 * 1024 * 1024) }
        else if let Some(r) = s.strip_suffix('T').or_else(|| s.strip_suffix('t')) { (r, 1024u64.pow(4)) }
        else if let Some(r) = s.strip_suffix('B').or_else(|| s.strip_suffix('b')) { (r, 1) }
        else { (s, 1) };
    let n = if num.is_empty() { 1 } else { num.parse::<u64>().ok()? };
    n.checked_mul(mult).filter(|&v| allow_zero || v > 0)
}

fn parse_du_threshold(s: &str) -> Option<(bool, u64)> {
    let t = s.trim();
    if t.is_empty() { return None; }
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    let val = parse_size_allow_zero(rest, true)?;
    if neg && val == 0 {
        return None;
    }
    Some((neg, val))
}

#[inline]
fn du_units(meta: &fs::Metadata, inodes: bool, apparent: bool) -> u64 {
    if inodes {
        1
    } else if apparent {
        if meta.is_dir() { 0 } else { meta.len() }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            meta.blocks().saturating_mul(512)
        }
        #[cfg(not(unix))]
        {
            if meta.is_dir() {
                0
            } else {
                ((meta.len() + 4095) / 4096) * 4096
            }
        }
    }
}

#[cfg(unix)]
type DuSeen = rustc_hash::FxHashSet<(u64, u64)>;
#[cfg(not(unix))]
type DuSeen = rustc_hash::FxHashSet<PathBuf>;

#[derive(Clone, Copy)]
enum DuHuman {
    None,
    Binary,
    Si,
}

struct DuCfg<'a> {
    max_depth: Option<usize>,
    all: bool,
    apparent: bool,
    inodes: bool,
    deref: bool,
    deref_args: bool,
    count_links: bool,
    separate_dirs: bool,
    block_size: u64,
    human: DuHuman,
    sep: char,
    threshold: Option<(bool, u64)>,
    excludes: &'a [crate::pattern::Pattern],
}

fn du_is_excluded(disp: &str, name: &str, excludes: &[crate::pattern::Pattern]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    excludes.iter().any(|pat| pat.matches(name) || pat.matches(disp))
}

#[allow(clippy::too_many_arguments)]
fn du_walk(
    disp: &str,
    p: &Path,
    cached_meta: Option<fs::Metadata>,
    depth: usize,
    cfg: &DuCfg<'_>,
    ancestors: &mut Vec<PathBuf>,
    seen: &mut DuSeen,
    out: &mut String,
    io: &Io,
    st: &mut i32,
) -> (u64, u64) {
    if depth >= 256 {
        crate::applets::err_val(io, "du", "maximum directory nesting exceeded at", &(disp));
        *st = 1;
        return (0, 0);
    }
    let base_name = p.file_name().map(|x| x.to_string_lossy()).unwrap_or_else(|| std::borrow::Cow::Borrowed(disp));
    if du_is_excluded(disp, &base_name, cfg.excludes) {
        return (0, 0);
    }
    let follow = cfg.deref || (cfg.deref_args && depth == 0);
    let meta = match cached_meta {
        Some(m) => m,
        None => {
            let res = if follow { fs::metadata(p) } else { fs::symlink_metadata(p) };
            match res {
                Ok(m) => m,
                Err(e) => {
                    err_act(io, "du: cannot access", disp, &e);
                    *st = 1;
                    return (0, 0);
                }
            }
        }
    };
    let is_dir = meta.is_dir() && (!meta.file_type().is_symlink() || follow);
    if !cfg.count_links {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (!is_dir || depth == 0) && !seen.insert((meta.dev(), meta.ino())) {
                return (0, 0);
            }
        }
        #[cfg(not(unix))]
        {
            if depth == 0 {
                if let Ok(c) = fs::canonicalize(p) {
                    if !seen.insert(c) {
                        return (0, 0);
                    }
                }
            }
        }
    }
    let own_units = du_units(&meta, cfg.inodes, cfg.apparent);
    let mut total = own_units;
    let mut sub_total = own_units;
    if is_dir {
        let canon = if follow { fs::canonicalize(p).ok() } else { None };
        if let Some(ref c) = canon {
            if ancestors.contains(c) {
                crate::applets::err_val(io, "du", "warning: circular directory structure at", &(disp));
                *st = 1;
                return (0, 0);
            }
            ancestors.push(c.clone());
        }
        match fs::read_dir(p) {
            Ok(rd) => {
                let children_hidden = cfg.max_depth.is_some_and(|md| depth >= md);
                if children_hidden && cfg.excludes.is_empty() {
                    // Nothing inside this subtree will be printed individually: skip sorting and leaf string allocs.
                    for ent in rd.flatten() {
                        let ft = ent.file_type().ok();
                        let is_sym = ft.is_some_and(|t| t.is_symlink());
                        #[cfg(windows)]
                        if cfg.inodes && ft.is_some_and(|t| !t.is_dir() && !t.is_symlink()) {
                            total += 1;
                            sub_total += 1;
                            continue;
                        }
                        #[cfg(windows)]
                        let cm = if !is_sym { ent.metadata().ok() } else { None };
                        #[cfg(not(windows))]
                        let cm: Option<fs::Metadata> = None;
                        if let Some(m) = cm {
                            if !m.is_dir() && (!is_sym || !cfg.deref) {
                                let u = du_units(&m, cfg.inodes, cfg.apparent);
                                total += u;
                                sub_total += u;
                                continue;
                            }
                            let name = ent.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
                            let child_disp = join_disp(disp, &name);
                            let child_p = path::win_verbatim_if_trailing(ent.path());
                            let (cp, cf) = du_walk(&child_disp, &child_p, Some(m), depth + 1, cfg, ancestors, seen, out, io, st);
                            total += cp;
                            sub_total += cf;
                            continue;
                        }
                        let name = ent.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
                        let child_disp = join_disp(disp, &name);
                        let child_p = path::win_verbatim_if_trailing(ent.path());
                        let (cp, cf) = du_walk(&child_disp, &child_p, None, depth + 1, cfg, ancestors, seen, out, io, st);
                        total += cp;
                        sub_total += cf;
                    }
                } else {
                    let mut ents: Vec<_> = rd.flatten().collect();
                    crate::applets::sort_dir_entries(&mut ents);
                    for ent in ents {
                        let name = ent.file_name().into_string().unwrap_or_else(|os| os.to_string_lossy().into_owned());
                        let child_disp = join_disp(disp, &name);
                        #[cfg(windows)]
                        let cm = if ent.file_type().is_ok_and(|t| !t.is_symlink()) { ent.metadata().ok() } else { None };
                        #[cfg(not(windows))]
                        let cm: Option<fs::Metadata> = None;
                        let child_p = path::win_verbatim_if_trailing(ent.path());
                        let (cp, cf) = du_walk(&child_disp, &child_p, cm, depth + 1, cfg, ancestors, seen, out, io, st);
                        total += cp;
                        sub_total += cf;
                    }
                }
            }
            Err(e) => {
                err_act(io, "du: cannot read directory", disp, &e);
                *st = 1;
            }
        }
        if canon.is_some() {
            ancestors.pop();
        }
    }
    let show = (is_dir || cfg.all || depth == 0) && cfg.max_depth.map_or(true, |md| depth <= md);
    let pass_thresh = match cfg.threshold {
        None => true,
        Some((false, t)) => total >= t,
        Some((true, t)) => total <= t,
    };
    if show && pass_thresh {
        write_du_line(out, total, disp, cfg.inodes, cfg.human, cfg.block_size, cfg.sep);
    }
    let parent_contrib = if is_dir && cfg.separate_dirs { 0 } else { total };
    (parent_contrib, sub_total)
}

fn write_du_line(out: &mut String, total: u64, disp: &str, inodes: bool, human: DuHuman, block_size: u64, sep: char) {
    match human {
        DuHuman::Binary => out.push_str(&human_size(total)),
        DuHuman::Si => out.push_str(&human_size_si(total)),
        DuHuman::None => {
            let units = if inodes || total == 0 { total } else { (total + block_size - 1) / block_size };
            let _ = write!(out, "{}", units);
        }
    }
    let _ = write!(out, "\t{}{}", disp, sep);
}

#[inline(never)]
pub fn du_with_block_env(args: &[String], io: &Io, cwd: &Path, env_bs: Option<&str>) -> i32 {
    let (mut all, mut apparent, mut inodes, mut total_flag, mut deref, mut deref_args, mut zero, mut count_links, mut separate_dirs) =
        (false, false, false, false, false, false, false, false, false);
    let mut human = DuHuman::None;
    let mut max_depth: Option<usize> = None;
    let mut saw_summarize = false;
    let mut saw_max_depth = false;
    let mut block_size: u64 = env_bs.and_then(parse_block_size).unwrap_or(1024);
    let mut threshold: Option<(bool, u64)> = None;
    let mut exclude_pats: Vec<String> = Vec::new();
    let mut files0_from: Option<String> = None;
    let mut paths = Vec::new();
    let mut done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !done && a == "--" { done = true; }
        else if !done && a.starts_with('-') && a.len() > 1 {
            if a == "--summarize" { max_depth = Some(0); saw_summarize = true; }
            else if a == "--all" { all = true; }
            else if a == "--apparent-size" { apparent = true; }
            else if a == "--inodes" { inodes = true; }
            else if a == "--human-readable" { human = DuHuman::Binary; }
            else if a == "--si" { human = DuHuman::Si; }
            else if a == "--total" { total_flag = true; }
            else if a == "--dereference" { deref = true; deref_args = false; }
            else if a == "--dereference-args" { deref_args = true; deref = false; }
            else if a == "--no-dereference" { deref = false; deref_args = false; }
            else if a == "--count-links" { count_links = true; }
            else if a == "--separate-dirs" { separate_dirs = true; }
            else if a == "--null" { zero = true; }
            else if a == "--bytes" { apparent = true; block_size = 1; human = DuHuman::None; }
            else if let Some(v) = a.strip_prefix("--exclude=") {
                exclude_pats.push(v.to_string());
            } else if a == "--exclude" {
                i += 1;
                match args.get(i) {
                    Some(v) => exclude_pats.push(v.clone()),
                    None => { crate::applets::err_opt_arg(io, "du", "--exclude"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--exclude-from=") {
                if let Err(e) = read_du_exclude_file(v, cwd, io, &mut exclude_pats) {
                    io.errf(format_args!("du: cannot open '{}' for reading: {}\n", v, e));
                    return 1;
                }
            } else if a == "--exclude-from" {
                i += 1;
                let Some(v) = args.get(i) else { crate::applets::err_opt_arg(io, "du", "--exclude-from"); return 1; };
                if let Err(e) = read_du_exclude_file(v, cwd, io, &mut exclude_pats) {
                    io.errf(format_args!("du: cannot open '{}' for reading: {}\n", v, e));
                    return 1;
                }
            } else if let Some(v) = a.strip_prefix("--files0-from=") {
                files0_from = Some(v.to_string());
            } else if a == "--files0-from" {
                i += 1;
                match args.get(i) {
                    Some(v) => files0_from = Some(v.clone()),
                    None => { crate::applets::err_opt_arg(io, "du", "--files0-from"); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--threshold=") {
                match parse_du_threshold(v) {
                    Some(t) => threshold = Some(t),
                    None => { crate::applets::err_val(io, "du", "invalid --threshold argument", v); return 1; }
                }
            } else if a == "--threshold" {
                i += 1;
                let v = args.get(i).map(|s| s.as_str()).unwrap_or("");
                match parse_du_threshold(v) {
                    Some(t) => threshold = Some(t),
                    None => { crate::applets::err_val(io, "du", "invalid --threshold argument", v); return 1; }
                }
            } else if let Some(v) = a.strip_prefix("--max-depth=") {
                match v.parse::<usize>() {
                    Ok(n) => { max_depth = Some(n); saw_max_depth = true; }
                    Err(_) => {
                        crate::applets::err_val(io, "du", "invalid maximum depth", &(v));
                        return 1;
                    }
                }
            }
            else if a == "--max-depth" {
                i += 1;
                let v = args.get(i).map(|s| s.as_str()).unwrap_or("");
                match v.parse::<usize>() {
                    Ok(n) => { max_depth = Some(n); saw_max_depth = true; }
                    Err(_) => {
                        crate::applets::err_val(io, "du", "invalid maximum depth", &(v));
                        return 1;
                    }
                }
            }
            else if let Some(v) = a.strip_prefix("--block-size=") {
                match parse_block_size(v) {
                    Some(bs) => { block_size = bs; human = DuHuman::None; }
                    None => {
                        crate::applets::err_val(io, "du", "invalid --block-size argument", &(v));
                        return 1;
                    }
                }
            } else if a == "--block-size" {
                i += 1;
                let v = args.get(i).map(|s| s.as_str()).unwrap_or("");
                match parse_block_size(v) {
                    Some(bs) => { block_size = bs; human = DuHuman::None; }
                    None => {
                        crate::applets::err_val(io, "du", "invalid --block-size argument", &(v));
                        return 1;
                    }
                }
            } else if !a.starts_with("--") {
                let bs = a.as_bytes();
                let mut k = 1;
                while k < bs.len() {
                    match bs[k] {
                        b's' => { max_depth = Some(0); saw_summarize = true; }
                        b'a' => all = true,
                        b'h' => human = DuHuman::Binary,
                        b'k' => { block_size = 1024; human = DuHuman::None; }
                        b'm' => { block_size = 1024 * 1024; human = DuHuman::None; }
                        b'b' => { apparent = true; block_size = 1; human = DuHuman::None; }
                        b'c' => total_flag = true,
                        b'L' => { deref = true; deref_args = false; }
                        b'H' => { deref_args = true; deref = false; }
                        b'P' => { deref = false; deref_args = false; }
                        b'l' => count_links = true,
                        b'S' => separate_dirs = true,
                        b'0' => zero = true,
                        b't' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            match parse_du_threshold(v) {
                                Some(t) => threshold = Some(t),
                                None => { crate::applets::err_val(io, "du", "invalid --threshold argument", v); return 1; }
                            }
                            break;
                        }
                        b'X' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            if let Err(e) = read_du_exclude_file(v, cwd, io, &mut exclude_pats) {
                                io.errf(format_args!("du: cannot open '{}' for reading: {}\n", v, e));
                                return 1;
                            }
                            break;
                        }
                        b'd' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            match v.parse::<usize>() {
                                Ok(n) => { max_depth = Some(n); saw_max_depth = true; }
                                Err(_) => {
                                    crate::applets::err_val(io, "du", "invalid maximum depth", &(v));
                                    return 1;
                                }
                            }
                            break;
                        }
                        b'B' => {
                            let v = if k + 1 < bs.len() { &a[k + 1..] } else { i += 1; args.get(i).map(|s| s.as_str()).unwrap_or("") };
                            match parse_block_size(v) {
                                Some(b) => { block_size = b; human = DuHuman::None; }
                                None => {
                                    crate::applets::err_val(io, "du", "invalid -B argument", &(v));
                                    return 1;
                                }
                            }
                            break;
                        }
                        c => {
                            crate::applets::err_invalid_opt(io, "du", c as char);
                            return 1;
                        }
                    }
                    k += 1;
                }
            } else {
                crate::applets::err_unrec_opt(io, "du", a);
                return 1;
            }
        } else {
            paths.push(a.to_string());
        }
        i += 1;
    }
    if saw_summarize && all {
        io.err("du: cannot both summarize and show all entries\n");
        return 1;
    }
    if saw_summarize && saw_max_depth {
        if max_depth == Some(0) {
            io.err("du: warning: summarizing is the same as using --max-depth=0\n");
        } else {
            io.err("du: warning: summarizing conflicts with --max-depth\n");
            return 1;
        }
    }
    let mut st = 0;
    if let Some(ref f0) = files0_from {
        if !paths.is_empty() {
            io.errf(format_args!("du: extra operand '{}'\nfile operands cannot be combined with --files0-from\n", paths[0]));
            return 1;
        }
        let data = if f0 == "-" {
            let mut b = Vec::new();
            if let Some(mut f) = io.fds[0].as_deref() {
                if let Err(e) = f.read_to_end(&mut b) {
                    io.errf(format_args!("du: cannot read '-': {}\n", io_err(&e)));
                    return 1;
                }
            }
            b
        } else {
            match fs::read(path::resolve(cwd, f0)) {
                Ok(b) => b,
                Err(e) => {
                    io.errf(format_args!("du: cannot open '{}' for reading: {}\n", f0, io_err(&e)));
                    return 1;
                }
            }
        };
        if !data.is_empty() {
            let slice = if data.last() == Some(&0) { &data[..data.len() - 1] } else { &data[..] };
            for (idx, part) in slice.split(|&b| b == 0).enumerate() {
                if part.is_empty() {
                    io.errf(format_args!("du: {}:{}: invalid zero-length file name\n", f0, idx + 1));
                    st = 1;
                } else {
                    paths.push(crate::shell::encode_raw_bytes(part));
                }
            }
        }
    } else if paths.is_empty() {
        paths.push(".".into());
    }
    let compiled_excludes: Vec<crate::pattern::Pattern> = exclude_pats.iter().map(|p| crate::pattern::compile_str(p)).collect();
    let cfg = DuCfg {
        max_depth,
        all,
        apparent,
        inodes,
        deref,
        deref_args,
        count_links,
        separate_dirs,
        block_size,
        human,
        sep: if zero { '\0' } else { '\n' },
        threshold,
        excludes: &compiled_excludes,
    };
    let mut out = String::new();
    let mut grand = 0u64;
    let mut ancestors = Vec::new();
    let mut seen = DuSeen::default();
    for p in paths {
        let rp = path::resolve(cwd, &p);
        let (_, sub) = du_walk(&p, &rp, None, 0, &cfg, &mut ancestors, &mut seen, &mut out, io, &mut st);
        grand += sub;
    }
    if total_flag {
        write_du_line(&mut out, grand, "total", cfg.inodes, cfg.human, cfg.block_size, cfg.sep);
    }
    if !out.is_empty() && !io.out(&out) {
        return 141;
    }
    st
}

fn read_du_exclude_file(f: &str, cwd: &Path, io: &Io, out: &mut Vec<String>) -> Result<(), String> {
    let text = if f == "-" {
        let mut s = String::new();
        if let Some(mut fd) = io.fds[0].as_deref() {
            fd.read_to_string(&mut s).map_err(|e| io_err(&e))?;
        }
        s
    } else {
        fs::read_to_string(path::resolve(cwd, f)).map_err(|e| io_err(&e))?
    };
    for line in text.lines() {
        let l = line.strip_suffix('\r').unwrap_or(line);
        if !l.is_empty() {
            out.push(l.to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn dot_and_dotdot_are_refused() {
        for f in [".", "./", "..", "../", "a/.", "a/..", "../..", "a/./", "/tmp/.."] {
            assert!(is_dot_or_dotdot(f), "{}", f);
        }
        for f in ["a", ".a", "..a", "a.", "a/b", "./a", "../a", "..."] {
            assert!(!is_dot_or_dotdot(f), "{}", f);
        }
    }

    #[test]
    fn root_is_detected() {
        assert!(is_root_dir(Path::new("/")));
        assert!(is_root_dir(Path::new("/tmp/..")));
        assert!(!is_root_dir(&std::env::temp_dir()));
    }

    #[test]
    fn inside_check() {
        let base = std::env::temp_dir().join(format!("fsh-inside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/b")).unwrap();
        assert!(is_inside(&base.join("a/b/z"), &base.join("a")));
        assert!(is_inside(&base.join("a/new/deeper"), &base.join("a")));
        assert!(is_inside(&base.join("a"), &base.join("a")));
        assert!(!is_inside(&base.join("ab"), &base.join("a")));
        assert!(!is_inside(&base.join("x/a"), &base.join("a")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn issue_29_ln_symlink_target_normalization() {
        let cwd = std::env::temp_dir().join("fsh-ln-norm-test");
        let lp_root = cwd.join("rel_dot.txt");
        let lp_sub = cwd.join("sub").join("rel_parent.txt");

        // Relative paths on Windows convert '/' -> '\' for NTFS reparse point, while keeping shown display intact.
        let (shown, target) = ln_symlink_target_w("./target.txt", &cwd, &lp_root, false, true);
        assert_eq!(shown, "./target.txt");
        assert_eq!(target, r".\target.txt");

        let (shown, target) = ln_symlink_target_w("../target.txt", &cwd, &lp_sub, false, true);
        assert_eq!(shown, "../target.txt");
        assert_eq!(target, r"..\target.txt");

        let (shown, target) = ln_symlink_target_w("a/b/c.txt", &cwd, &lp_root, false, true);
        assert_eq!(shown, "a/b/c.txt");
        assert_eq!(target, r"a\b\c.txt");

        let (shown, target) = ln_symlink_target_w(r"..\target.txt", &cwd, &lp_sub, false, true);
        assert_eq!(shown, r"..\target.txt");
        assert_eq!(target, r"..\target.txt");

        let (shown, target) = ln_symlink_target_w("C:/foo/bar.txt", &cwd, &lp_root, false, true);
        assert_eq!(shown, "C:/foo/bar.txt");
        assert_eq!(target, r"C:\foo\bar.txt");

        // ln -sr (--relative): shown keeps POSIX '/', Windows fs_target uses '\'.
        let (shown, target) = ln_symlink_target_w("target.txt", &cwd, &lp_sub, true, true);
        assert_eq!(shown, "../target.txt");
        assert_eq!(target, r"..\target.txt");

        let (shown, target) = ln_symlink_target_w("dir/sub/file.txt", &cwd, &lp_sub, true, true);
        assert_eq!(shown, "../dir/sub/file.txt");
        assert_eq!(target, r"..\dir\sub\file.txt");

        // Unix mode leaves '/' untouched.
        let (shown, target) = ln_symlink_target_w("./target.txt", &cwd, &lp_root, false, false);
        assert_eq!(shown, "./target.txt");
        assert_eq!(target, "./target.txt");
        let (shown, target) = ln_symlink_target_w("target.txt", &cwd, &lp_sub, true, false);
        assert_eq!(shown, "../target.txt");
        assert_eq!(target, "../target.txt");

        #[cfg(windows)]
        {
            assert_eq!(normalize_win_symlink_target(Path::new("./target.txt")), PathBuf::from(r".\target.txt"));
            assert_eq!(normalize_win_symlink_target(Path::new("../dir/sub/")), PathBuf::from(r"..\dir\sub\"));
            assert_eq!(normalize_win_symlink_target(Path::new("//srv/share/a")), PathBuf::from(r"\\srv\share\a"));
            // POSIX drive path & cross-drive ln -sr fallback on Windows
            let (shown, target) = ln_symlink_target_w("/d/repo/file.txt", Path::new(r"C:\work"), Path::new(r"C:\work\link.txt"), false, true);
            assert_eq!(shown, "/d/repo/file.txt");
            assert_eq!(target, r"D:\repo\file.txt");
            let (shown, target) = ln_symlink_target_w("/d/repo/file.txt", Path::new(r"C:\work"), Path::new(r"C:\work\link.txt"), true, true);
            assert_eq!(shown, "/d/repo/file.txt");
            assert_eq!(target, r"D:\repo\file.txt");
            // /tmpfoo should NOT be hijacked as /tmp
            let (_, target) = ln_symlink_target_w("/tmp/a/b", &cwd, &lp_root, false, true);
            assert!(!target.contains('/'), "expected backslashes in /tmp symlink target: {}", target);
        }
    }
}
