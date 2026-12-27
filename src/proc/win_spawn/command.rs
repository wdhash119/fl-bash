//! Encode the subset of std::process::Command used by flash-sh. Shell PATH,
//! PATHEXT, shebang and POSIX path conversion happen before this layer.
use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};

pub(super) struct Launch {
    pub exe: Vec<u16>,
    pub line: Vec<u16>,
    pub env: Vec<u16>,
    pub cwd: Option<Vec<u16>>,
    pub is_self: bool,
}

fn invalid(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s)
}

fn terminated(s: &OsStr) -> io::Result<Vec<u16>> {
    if s.as_encoded_bytes().contains(&0) {
        return Err(invalid("embedded NUL in path"));
    }
    Ok(s.encode_wide().chain([0]).collect())
}

fn system_dir(get: unsafe extern "system" fn(*mut u16, u32) -> u32) -> io::Result<PathBuf> {
    let mut buf = vec![0; 260];
    loop {
        let n = unsafe { get(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(OsString::from_wide(&buf[..n]).into());
        }
        buf.resize(n + 1, 0);
    }
}

// `env PROG` can still supply a bare name. Match Command's search order;
// never let the process working directory implicitly override PATH.
fn resolve(name: &OsStr, path: Option<&OsStr>) -> io::Result<PathBuf> {
    let bytes = name.as_encoded_bytes();
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes.contains(&b'"')
        || matches!(bytes.last(), Some(b'/' | b'\\'))
    {
        return Err(invalid("invalid program path"));
    }
    if bytes.iter().any(|b| matches!(b, b'/' | b'\\' | b':')) {
        let file = Path::new(name);
        if !file.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
            let mut exe = name.to_owned();
            exe.push(".exe");
            if Path::new(&exe).is_file() {
                return Ok(exe.into());
            }
        }
        return Ok(file.to_owned());
    }
    let mut file = name.to_owned();
    if !bytes.contains(&b'.') {
        file.push(".exe");
    }
    let parent = env::var_os("PATH");
    let paths = |p| env::split_paths(p).filter(|dir| !dir.as_os_str().is_empty());
    path.into_iter()
        .flat_map(paths)
        .chain(env::current_exe().ok().and_then(|p| p.parent().map(Path::to_owned)))
        .chain(system_dir(GetSystemDirectoryW).ok())
        .chain(system_dir(GetWindowsDirectoryW).ok())
        .chain(parent.as_deref().into_iter().flat_map(paths))
        .map(|dir| dir.join(&file))
        .find(|p| p.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "program not found"))
}

// cmd.exe and the Windows current-directory parameter don't understand
// verbatim prefixes. Strip one only if ordinary normalization is lossless.
fn user_path(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let plain = match rest.strip_prefix(r"UNC\") {
                Some(unc) => PathBuf::from(format!(r"\\{unc}")),
                None => PathBuf::from(rest),
            };
            if plain.is_absolute()
                && std::path::absolute(&plain).is_ok_and(|p| p.as_os_str() == plain.as_os_str())
            {
                return plain;
            }
        }
    }
    path.to_owned()
}

// Match std's regular argument rules (Rust library/std/src/sys/args/windows.rs).
// CRT and cmd.exe have different escaping rules, notably around " and %.
fn argument(line: &mut Vec<u16>, arg: &OsStr, batch: bool) -> io::Result<()> {
    let bytes = arg.as_encoded_bytes();
    if bytes.contains(&0) || (batch && bytes.iter().any(|b| matches!(b, b'\n' | b'\r'))) {
        return Err(invalid("invalid command argument"));
    }
    let quote = bytes.is_empty()
        || if batch {
            bytes.last() == Some(&b'\\')
                || arg.to_string_lossy().chars().any(|c| {
                    c.is_control()
                        || (c.is_ascii()
                            && !c.is_ascii_alphanumeric()
                            && !r"#$*+-./:?@\_".contains(c))
                })
        } else {
            bytes.contains(&b' ') || bytes.contains(&b'\t')
        };
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    line.push(b' ' as u16);
    if quote {
        line.push(QUOTE);
    }
    let mut slashes = 0;
    for unit in arg.encode_wide() {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        if unit == QUOTE {
            slashes *= 2;
        }
        line.extend(std::iter::repeat_n(SLASH, slashes));
        slashes = 0;
        if unit == QUOTE {
            line.push(if batch { QUOTE } else { SLASH });
        } else if batch && unit == b'%' as u16 {
            // Insert an empty cmd substring expansion to keep %VAR% literal.
            line.extend("%%cd:~,".encode_utf16());
        }
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(
        SLASH,
        if quote { 2 * slashes } else { slashes },
    ));
    if quote {
        line.push(QUOTE);
    }
    Ok(())
}

impl Launch {
    pub(super) fn new(cmd: &Command) -> io::Result<Self> {
        // The Windows Command map is already sorted and case-insensitive.
        let mut env = Vec::new();
        let mut path = None;
        for (key, value) in cmd.get_envs() {
            let Some(value) = value else { continue };
            if key.as_encoded_bytes().contains(&0) || value.as_encoded_bytes().contains(&0) {
                return Err(invalid("embedded NUL in environment"));
            }
            if key.eq_ignore_ascii_case("PATH") {
                path = Some(value);
            }
            env.extend(key.encode_wide());
            env.push(b'=' as u16);
            env.extend(value.encode_wide());
            env.push(0);
        }
        if env.is_empty() {
            env.push(0);
        }
        env.push(0);
        let cwd = cmd
            .get_current_dir()
            .map(|d| terminated(user_path(d).as_os_str()))
            .transpose()?;
        let program = std::path::absolute(resolve(cmd.get_program(), path)?)?;
        let batch = program
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        let mut line = Vec::new();
        let exe = if batch {
            line.extend("cmd.exe /e:ON /v:OFF /d /c \"\"".encode_utf16());
            line.extend(user_path(&program).as_os_str().encode_wide());
            system_dir(GetSystemDirectoryW)?.join("cmd.exe")
        } else {
            line.push(b'"' as u16);
            line.extend(cmd.get_program().encode_wide());
            program
        };
        line.push(b'"' as u16);
        for arg in cmd.get_args() {
            argument(&mut line, arg, batch)?;
        }
        if batch {
            line.push(b'"' as u16);
        }
        line.push(0);
        let is_self = !batch
            && env::current_exe()
                .ok()
                .and_then(|me| std::path::absolute(&me).ok().or(Some(me)))
                .is_some_and(|me| {
                    me.as_os_str().eq_ignore_ascii_case(exe.as_os_str())
                        || user_path(&me).as_os_str().eq_ignore_ascii_case(user_path(&exe).as_os_str())
                });
        Ok(Self {
            exe: terminated(exe.as_os_str())?,
            line,
            env,
            cwd,
            is_self,
        })
    }

    pub(super) fn append_env(&mut self, key: &str, value: &str) {
        // `self.env` ends with either `[0, 0]` (empty) or `... 0, 0`.
        if self.env.len() == 2 && self.env[0] == 0 && self.env[1] == 0 {
            self.env.clear();
        } else if self.env.last() == Some(&0) {
            self.env.pop();
        }
        self.env.extend(key.encode_utf16());
        self.env.push(b'=' as u16);
        self.env.extend(value.encode_utf16());
        self.env.push(0);
        self.env.push(0);
    }
}
