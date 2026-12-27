//! flash-sh: a small Bash-compatible shell for non-interactive use (AI tool calls), Windows first.
mod applets;
mod arith;
mod ast;
mod builtins;
mod check;
mod expand;
mod fast;
mod jobs;
mod parser;
mod path;
mod pattern;
mod proc;
mod serve;
mod shell;
mod timeout;
mod umask;

#[cfg(test)]
mod tests;

use shell::{Flow, Io, Shell};

const HELP: &str = "flash-sh - Bash-compatible shell (non-interactive)

usage:
  flash-sh [options] -c 'script' [name [args...]]
  flash-sh [options] script.sh [args...]
  flash-sh [options] < script.sh        (script read from stdin)

options:
  -c SCRIPT          run SCRIPT
  -s                 read the script from stdin
  -n                 check syntax without executing
  -e -u -x           set -e / set -u / set -x
  -O OPTION          shopt -s OPTION
  -o OPTION          set -o OPTION (e.g. pipefail)
  --timeout SECS     kill the whole process tree after SECS seconds, exit 124
  --serve            start FSH2 multiplexed binary-framed server on stdin/stdout
  --check=read-only  statically verify script is read-only without executing (0=safe, 1=denied, 2=error)
  --inspect          statically inspect script AST and print JSON summary without executing
  --json             emit JSON output for --check=read-only
  --applets          list built-in commands (coreutils/grep/sed/find/xargs)
  --version          print version
";

fn main() {
    proc::hide_own_console_if_noninteractive();
    let applet = std::env::var_os("FLASH_SH_APPLET").is_some();
    let inherited_encoded = applet || std::env::var_os("FLASH_SH_ENCODED").is_some();
    let inherited_extra_fds = std::env::var("FLASH_SH_EXTRA_FDS").ok();
    std::env::remove_var("FLASH_SH_ENCODED");
    std::env::remove_var("FLASH_SH_EXTRA_FDS");
    let mut args = std::env::args_os().map(|os| shell::encode_os_str(&os, inherited_encoded));
    let argv0 = args.next().unwrap_or_default();
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or("").trim_end_matches(".exe");
    // Multi-call mode: FLASH_SH_APPLET passes the name as the first argument.
    if applet || (base != "flash-sh" && applets::has(base)) {
        std::env::remove_var("FLASH_SH_APPLET");
        shell::INHERITED_ENCODED.store(inherited_encoded, std::sync::atomic::Ordering::Relaxed);
        proc::applet_init();
        let mut argv: Vec<_> = args.collect();
        if !applet {
            argv.insert(0, base.to_owned());
        } else if argv.is_empty() {
            eprintln!("flash-sh: applet name missing");
            std::process::exit(2);
        }
        let code = applets::run(argv);
        shell::flush_out();
        std::process::exit(code);
    }

    let mut arg = args.next();
    if arg.as_deref() == Some("--standby") && args.len() == 0 {
        run_standby();
    }
    if arg.as_deref() == Some("--serve") && args.len() == 0 {
        serve::run_serve();
    }
    shell::INHERITED_ENCODED.store(inherited_encoded, std::sync::atomic::Ordering::Relaxed);
    proc::init();
    let mut io = Io::from_std();
    io.adopt_inherited_extra_fds(inherited_extra_fds.as_deref());
    let mut sh = Shell::new("flash-sh", vec![]);
    let mut from_stdin = false;
    let mut command = false;
    let mut timeout = None;
    let mut check_mode: Option<check::CheckMode> = None;
    let mut json_out = false;
    while let Some(a) = &arg {
        match a.as_str() {
            "--timeout" => {
                let Some(t) = args.next().and_then(|s| s.trim_end_matches('s').parse::<f64>().ok())
                    .filter(|&v| v.is_finite() && v >= 0.0) else {
                    eprintln!("flash-sh: --timeout needs a non-negative finite number of seconds");
                    std::process::exit(2);
                };
                timeout = Some(t);
            }
            "--check" => {
                let Some(m) = args.next() else {
                    eprintln!("flash-sh: --check requires a mode (supported: read-only)");
                    std::process::exit(2);
                };
                match m.as_str() {
                    "read-only" => check_mode = Some(check::CheckMode::ReadOnly),
                    "workspace-write" => {
                        eprintln!("flash-sh: --check=workspace-write is not supported; flash-sh is not an OS sandbox (enforce workspace-write via OS confinement)");
                        std::process::exit(2);
                    }
                    other => {
                        eprintln!("flash-sh: --check: unsupported mode '{}' (supported: read-only)", other);
                        std::process::exit(2);
                    }
                }
            }
            s if s.starts_with("--check=") => {
                let m = &s["--check=".len()..];
                match m {
                    "read-only" => check_mode = Some(check::CheckMode::ReadOnly),
                    "workspace-write" => {
                        eprintln!("flash-sh: --check=workspace-write is not supported; flash-sh is not an OS sandbox (enforce workspace-write via OS confinement)");
                        std::process::exit(2);
                    }
                    other => {
                        eprintln!("flash-sh: --check: unsupported mode '{}' (supported: read-only)", other);
                        std::process::exit(2);
                    }
                }
            }
            "--inspect" => {
                check_mode = Some(check::CheckMode::Inspect);
                json_out = true;
            }
            "--json" => {
                json_out = true;
            }
            "--version" => {
                println!("flash-sh {} (bash-compatible subset)", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                print!("{}", HELP);
                return;
            }
            "--applets" => {
                println!("{}", applets::names());
                return;
            }
            "--" | "-" => {
                arg = args.next();
                break;
            }
            "--norc" | "--noprofile" | "-l" | "--login" | "-i" => {}
            "--posix" => { builtins::set_opt(&mut sh, "posix", true); }
            s if s.starts_with(['-', '+']) && s.len() > 1 => {
                let on = s.starts_with('-');
                for c in s[1..].chars() {
                    match c {
                        'c' => command = true,
                        's' => from_stdin = true,
                        // Invocation-only flags that Bash accepts in clusters (`-lc`, `-ic`).
                        // flash-sh is non-interactive and ignores login/interactive semantics.
                        'l' | 'i' => {}
                        'o' | 'O' => {
                            let Some(name) = args.next() else {
                                eprintln!("flash-sh: -{}: option requires an argument", c);
                                std::process::exit(2);
                            };
                            if c == 'O' && !name.starts_with('-') {
                                let flag = if on { "-s" } else { "-u" };
                                if builtins::shopt(&mut sh, &[flag.into(), name], &io) != 0 {
                                    shell::flush_out();
                                    std::process::exit(2);
                                }
                            } else if c == 'O' || !builtins::set_opt(&mut sh, &name, on) {
                                eprintln!("flash-sh: {}: invalid option name", name);
                                std::process::exit(2);
                            }
                        }
                        _ if !builtins::set_opt(&mut sh, c.encode_utf8(&mut [0; 4]), on) => {
                            eprintln!("flash-sh: {}: invalid option", a);
                            std::process::exit(2);
                        }
                        _ => {}
                    }
                }
            }
            _ => break,
        }
        arg = args.next();
    }
    if let Some(t) = timeout { proc::start_timeout(t); }
    if json_out && check_mode.is_none() {
        eprintln!("flash-sh: --json requires --check or --inspect");
        std::process::exit(2);
    }
    if let Some(cmode) = check_mode {
        let src = if command {
            let Some(src) = arg else {
                eprintln!("flash-sh: -c: option requires an argument");
                std::process::exit(2);
            };
            src
        } else if from_stdin || arg.is_none() {
            use std::io::Read;
            let mut buf = Vec::new();
            if let Err(e) = std::io::stdin().read_to_end(&mut buf) {
                eprintln!("flash-sh: stdin: {}", shell::io_err_text(&e));
                std::process::exit(2);
            }
            shell::encode_raw_vec(buf)
        } else {
            let script_arg = arg.unwrap();
            match std::fs::read(path::resolve(&sh.cwd, &script_arg)) {
                Ok(b) => shell::encode_raw_vec(b),
                Err(e) => {
                    eprintln!("flash-sh: {}: {}", script_arg, shell::io_err_text(&e));
                    std::process::exit(2);
                }
            }
        };
        let src = src.strip_prefix('\u{feff}').unwrap_or(&src);
        let (rep, code) = check::analyze(src, cmode);
        if json_out {
            println!("{}", rep.to_json());
        } else if !rep.safe {
            for r in &rep.reasons {
                eprintln!("flash-sh: check({}): {}", rep.mode, r);
            }
        }
        std::process::exit(code);
    }
    let mut file_top = false;
    let src = if command {
        let Some(src) = arg else {
            eprintln!("flash-sh: -c: option requires an argument");
            std::process::exit(2);
        };
        if let Some(name) = args.next() { sh.arg0 = name; }
        sh.rare.get_or_insert_with(Default::default).exec_string = Some(src.clone());
        src
    } else if from_stdin || arg.is_none() {
        shell::SCRIPT_FILE.store(true, std::sync::atomic::Ordering::Relaxed);
        sh.rare.get_or_insert_with(Default::default).from_stdin = true;
        sh.pos.extend(arg);
        sh.pos.extend(args);
        execute_stdin(sh, &mut io);
    } else {
        shell::SCRIPT_FILE.store(true, std::sync::atomic::Ordering::Relaxed);
        file_top = true;
        sh.arg0 = arg.unwrap();
        sh.call_frames.push(shell::CallFrame::Script {
            func: "main",
            source: std::sync::Arc::from(sh.arg0.as_str()),
            call_line: 0,
        });
        match std::fs::read(path::resolve(&sh.cwd, &sh.arg0)) {
            Ok(b) => shell::encode_raw_vec(b),
            Err(e) => {
                eprintln!("flash-sh: {}: {}", sh.arg0, shell::io_err_text(&e));
                std::process::exit(127);
            }
        }
    };
    sh.pos.extend(args);
    execute(sh, &src, &mut io, file_top);
}

fn run_bash_env(sh: &mut Shell, io: &mut Io) {
    if !sh.opts.posix && !sh.opts.noexec {
        if let Some(env_path) = sh.get_str("BASH_ENV").filter(|s| !s.is_empty()) {
            let p = path::resolve(&sh.cwd, &env_path);
            if let Ok(b) = std::fs::read(&p) {
                let env_src = shell::encode_raw_vec(b);
                let env_src = env_src.strip_prefix('\u{feff}').unwrap_or(&env_src);
                if let Err(Flow::Exit(s)) = sh.run_source_mode(env_src, io, true) {
                    finish_execute(sh, io, s);
                }
            }
        }
    }
}

fn finish_execute(sh: &mut Shell, io: &mut Io, code: i32) -> ! {
    sh.status = code;
    let code = sh.run_exit_trap(io).unwrap_or(code);
    shell::flush_out();
    sh.finish_procsub_jobs(io);
    shell::flush_procsubs();
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

fn execute_stdin(mut sh: Shell, io: &mut Io) -> ! {
    run_bash_env(&mut sh, io);
    let code = match sh.run_stdin_stream(io) {
        Ok(s) => s,
        Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
        Err(_) => sh.status,
    };
    finish_execute(&mut sh, io, code);
}

fn execute(mut sh: Shell, src: &str, io: &mut Io, file_top: bool) -> ! {
    run_bash_env(&mut sh, io);
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let code = match sh.run_source_mode(src, io, file_top) {
        Ok(s) => s,
        Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::ArithAbort(s)) | Err(Flow::IntArith(s)) => s,
        Err(_) => sh.status,
    };
    finish_execute(&mut sh, io, code);
}

/// One-shot pre-warmed standby worker (`flash-sh --standby`):
/// Eliminates Windows CreateProcess + Defender PE scan latency (~30 ms) across consecutive tool
/// calls while preserving full per-command OS process isolation, Job Object tree killing, and
/// direct stdout/stderr streaming.
///
/// Protocol:
///   1) Worker initializes process/Job state and writes 4-byte readiness magic "FSHR" to stdout
///      (flushed immediately) before reading stdin. The plugin waits for "FSHR" before considering
///      the standby worker ready, guaranteeing backward compatibility with older binaries.
///   2) Parent writes one frame on stdin, then closes stdin (EOF):
///        magic:      4 bytes "FSH1"
///        timeout_ms: u64 LE (0 = no timeout)
///        cwd:        u32 LE len + UTF-8 bytes
///        command:    u32 LE len + UTF-8 bytes
///        env_count:  u32 LE, then env_count pairs of (key: u32 len + bytes, val: u32 len + bytes)
///   3) Worker redirects command stdin (fd 0) to NUL / /dev/null before running the command.
///      Plugin tool calls are always non-interactive and never pass stdin to commands (matching
///      `stdio: ["ignore", "pipe", "pipe"]` in normal `-c` mode).
/// If stdin closes before magic arrives (idle eviction / shutdown), exits 0 silently.
fn run_standby() -> ! {
    use std::io::{Read, Write};
    proc::init();
    proc::ensure_job();

    // Emit explicit readiness handshake so parent only dispatches to verified >= 0.1.9 workers.
    {
        let mut out = std::io::stdout().lock();
        if out.write_all(b"FSHR").is_err() || out.flush().is_err() {
            std::process::exit(0);
        }
    }

    let mut stdin = std::io::stdin().lock();
    let mut magic = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        match stdin.read(&mut magic[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => std::process::exit(2),
        }
    }
    if got == 0 {
        std::process::exit(0);
    }
    if got < 4 || &magic != b"FSH1" {
        std::process::exit(2);
    }

    const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
    const MAX_ENV_BYTES: usize = 4 * 1024 * 1024;
    let mut frame_rem: usize = MAX_FRAME_BYTES;
    let mut env_rem: usize = MAX_ENV_BYTES;

    let read_u32 = |r: &mut std::io::StdinLock| -> Option<u32> {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).ok()?;
        Some(u32::from_le_bytes(b))
    };
    let read_u64 = |r: &mut std::io::StdinLock| -> Option<u64> {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        Some(u64::from_le_bytes(b))
    };
    let read_bytes = |r: &mut std::io::StdinLock, max_len: usize, budget: &mut usize, extra_budget: Option<&mut usize>| -> Option<Vec<u8>> {
        let n = read_u32(r)? as usize;
        if n > max_len || n > *budget {
            return None;
        }
        if let Some(eb) = extra_budget {
            if n > *eb {
                return None;
            }
            *eb -= n;
        }
        *budget -= n;
        // Read incrementally so a lying length prefix cannot force an upfront OOM allocation.
        let mut buf = Vec::with_capacity(n.min(64 * 1024));
        let mut taken = r.take(n as u64);
        taken.read_to_end(&mut buf).ok()?;
        if buf.len() != n {
            return None;
        }
        Some(buf)
    };
    let read_str = |r: &mut std::io::StdinLock, max_len: usize, budget: &mut usize, extra_budget: Option<&mut usize>| -> Option<String> {
        let buf = read_bytes(r, max_len, budget, extra_budget)?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    };

    let Some(timeout_ms) = read_u64(&mut stdin) else { std::process::exit(2); };
    let Some(cwd) = read_str(&mut stdin, 64 * 1024, &mut frame_rem, None) else { std::process::exit(2); };
    let Some(cmd_buf) = read_bytes(&mut stdin, 64 * 1024 * 1024, &mut frame_rem, None) else { std::process::exit(2); };
    let cmd = shell::encode_raw_vec(cmd_buf);
    let Some(env_count) = read_u32(&mut stdin) else { std::process::exit(2); };
    if env_count > 65536 {
        std::process::exit(2);
    }
    let mut env_pairs: Vec<(String, String)> = Vec::with_capacity((env_count as usize).min(256));
    for _ in 0..env_count {
        let Some(k) = read_str(&mut stdin, 64 * 1024, &mut frame_rem, Some(&mut env_rem)) else { std::process::exit(2); };
        let Some(v) = read_str(&mut stdin, 1024 * 1024, &mut frame_rem, Some(&mut env_rem)) else { std::process::exit(2); };
        let is_internal_var = if path::IS_WIN {
            k.eq_ignore_ascii_case("FLASH_SH_APPLET") || k.eq_ignore_ascii_case("FLASH_SH_ENCODED")
        } else {
            k == "FLASH_SH_APPLET" || k == "FLASH_SH_ENCODED"
        };
        if !is_internal_var {
            env_pairs.push((k, v));
        }
    }
    drop(stdin);

    // Reconcile OS process env with parent's sanitized env (diff-only to avoid redundant syscalls).
    let cur: Vec<(String, String)> = std::env::vars().collect();
    for (ck, _) in &cur {
        if ck.is_empty() || ck.contains('=') || ck.contains('\0') {
            continue;
        }
        let keep = env_pairs.iter().any(|(nk, _)| {
            if path::IS_WIN { nk.eq_ignore_ascii_case(ck) } else { nk == ck }
        });
        if !keep {
            std::env::remove_var(ck);
        }
    }
    for (nk, nv) in &env_pairs {
        if nk.is_empty() || nk.contains('=') || nk.contains('\0') || nv.contains('\0') {
            continue;
        }
        let same = cur.iter().any(|(ck, cv)| {
            (if path::IS_WIN { ck.eq_ignore_ascii_case(nk) } else { ck == nk }) && cv == nv
        });
        if !same {
            std::env::set_var(nk, nv);
        }
    }
    std::env::remove_var("FLASH_SH_APPLET");
    std::env::remove_var("FLASH_SH_ENCODED");
    std::env::remove_var("FLASH_SH_EXTRA_FDS");
    shell::INHERITED_ENCODED.store(false, std::sync::atomic::Ordering::Relaxed);

    if !cwd.is_empty() {
        let native_cwd = path::to_native(&cwd);
        if let Err(e) = std::env::set_current_dir(&native_cwd) {
            eprintln!("flash-sh: {}: {}", cwd, shell::io_err_text(&e));
            std::process::exit(1);
        }
    }

    if timeout_ms > 0 {
        proc::start_timeout(timeout_ms as f64 / 1000.0);
    }

    // Redirect command stdin (fd 0) to NUL / /dev/null so the script never reads the protocol pipe.
    let mut io = Io::from_std();
    let null_path = if path::IS_WIN { "NUL" } else { "/dev/null" };
    io.fds[0] = std::fs::File::open(null_path).ok().map(std::sync::Arc::new);

    let mut sh = Shell::new("flash-sh", vec![]);
    sh.rare.get_or_insert_with(Default::default).exec_string = Some(cmd.clone());
    execute(sh, &cmd, &mut io, false);
}
