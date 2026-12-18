//! `flash-sh --serve` — FSH2 multiplexed binary-framed persistent daemon for SSH remote development.
//!
//! Wire format (both directions, little-endian):
//!   magic:       4 bytes ("FSH2")
//!   req_id:      u32 LE (0 = control/handshake; >=1 = client request)
//!   msg_type:    u8
//!   flags:       u8 (bit 0 = END, bit 1 = ERROR, bit 2 = BINARY)
//!   payload_len: u32 LE (max 64 MiB)
//!   payload:     `payload_len` bytes

pub mod bg;
pub mod exec;
pub mod fs;
pub mod json;
pub mod search;

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use exec::{kill_exec_tree, ExecRegistry};
use json::{parse_json, JsonBuf, JsonVal};

pub const MAGIC: &[u8; 4] = b"FSH2";
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

pub const FLAG_END: u8 = 0x01;
pub const FLAG_ERROR: u8 = 0x02;
pub const FLAG_BINARY: u8 = 0x04;

pub const MSG_HELLO: u8 = 0x01;
pub const MSG_PING: u8 = 0x02;
pub const MSG_PONG: u8 = 0x03;

pub const MSG_EXEC_REQ: u8 = 0x10;
pub const MSG_EXEC_STDOUT: u8 = 0x11;
pub const MSG_EXEC_STDERR: u8 = 0x12;
pub const MSG_EXEC_EXIT: u8 = 0x13;
pub const MSG_CANCEL: u8 = 0x14;

pub const MSG_BG_START: u8 = 0x20;
pub const MSG_BG_LIST: u8 = 0x21;
pub const MSG_BG_STATUS: u8 = 0x22;
pub const MSG_BG_LOGS: u8 = 0x23;
pub const MSG_BG_STOP: u8 = 0x24;

pub const MSG_FS_STAT: u8 = 0x30;
pub const MSG_FS_LIST: u8 = 0x31;
pub const MSG_FS_READ: u8 = 0x32;
pub const MSG_FS_WRITE: u8 = 0x33;
pub const MSG_FS_EDIT: u8 = 0x34;
pub const MSG_FS_MKDIR: u8 = 0x35;
pub const MSG_FS_MOVE: u8 = 0x36;
pub const MSG_FS_DELETE: u8 = 0x37;

pub const MSG_SEARCH_GREP: u8 = 0x40;
pub const MSG_SEARCH_FIND: u8 = 0x41;

pub const MSG_RESP: u8 = 0x80;

#[derive(Clone)]
pub struct FrameWriter {
    inner: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl FrameWriter {
    pub fn new(w: Box<dyn Write + Send>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(w)),
        }
    }

    pub fn send(&self, req_id: u32, msg_type: u8, flags: u8, payload: &[u8]) -> io::Result<()> {
        let mut header = [0u8; 14];
        header[0..4].copy_from_slice(MAGIC);
        header[4..8].copy_from_slice(&req_id.to_le_bytes());
        header[8] = msg_type;
        header[9] = flags;
        header[10..14].copy_from_slice(&(payload.len() as u32).to_le_bytes());

        let mut guard = self.inner.lock().unwrap();
        guard.write_all(&header)?;
        if !payload.is_empty() {
            guard.write_all(payload)?;
        }
        guard.flush()
    }

    pub fn send_ok(&self, req_id: u32, payload: &[u8]) {
        let _ = self.send(req_id, MSG_RESP, FLAG_END, payload);
    }

    pub fn send_err(&self, req_id: u32, code: &str, message: &str) {
        let mut jb = JsonBuf::new();
        jb.obj(|o| {
            o.str("code", code);
            o.str("message", message);
        });
        let _ = self.send(req_id, MSG_RESP, FLAG_END | FLAG_ERROR, &jb.into_bytes());
    }
}

struct Frame {
    req_id: u32,
    msg_type: u8,
    _flags: u8,
    payload: Vec<u8>,
}

fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; 14];
    let mut got = 0usize;
    while got < 14 {
        match r.read(&mut header[got..]) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated FSH2 header"));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if &header[0..4] != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid FSH2 magic"));
    }
    let req_id = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let msg_type = header[8];
    let flags = header[9];
    let len = u32::from_le_bytes([header[10], header[11], header[12], header[13]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "FSH2 frame too large"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Some(Frame {
        req_id,
        msg_type,
        _flags: flags,
        payload,
    }))
}

fn parse_req_json(payload: &[u8]) -> Result<JsonVal, (String, String)> {
    let s = std::str::from_utf8(payload)
        .map_err(|_| ("INVALID_JSON".into(), "payload is not valid UTF-8".into()))?;
    parse_json(s).map_err(|e| ("INVALID_JSON".into(), e))
}

fn send_hello(writer: &FrameWriter) -> io::Result<()> {
    let home = fs::display_path(&fs::home_dir());
    let mut jb = JsonBuf::new();
    jb.obj(|o| {
        o.str("protocol", "FSH2");
        o.str("version", env!("CARGO_PKG_VERSION"));
        o.str("os", std::env::consts::OS);
        o.str("arch", std::env::consts::ARCH);
        o.u64("pid", std::process::id() as u64);
        o.str("home", &home);
        o.arr("capabilities", |a| {
            a.str("exec");
            a.str("cancel");
            a.str("bg");
            a.str("fs");
            a.str("search");
            a.str("ping");
        });
    });
    writer.send(0, MSG_HELLO, FLAG_END, &jb.into_bytes())
}

pub fn run_serve() -> ! {
    // Ignore SIGPIPE on Unix so a sudden SSH disconnect doesn't abort without cleanup.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let writer = FrameWriter::new(Box::new(io::stdout()));
    if send_hello(&writer).is_err() {
        std::process::exit(0);
    }

    let exec_registry: ExecRegistry = Arc::new(Mutex::new(HashMap::new()));
    let search_cancels: Arc<Mutex<HashMap<u32, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut stdin = io::stdin().lock();

    loop {
        let frame = match read_frame(&mut stdin) {
            Ok(Some(f)) => f,
            Ok(None) => break, // Clean EOF (SSH tunnel closed)
            Err(_) => break,
        };

        let req_id = frame.req_id;
        match frame.msg_type {
            MSG_PING => {
                let _ = writer.send(req_id, MSG_PONG, FLAG_END, &frame.payload);
            }
            MSG_CANCEL => {
                let target_id = parse_req_json(&frame.payload)
                    .ok()
                    .and_then(|v| v.get_u32("target_req_id"))
                    .unwrap_or(req_id);
                let mut cancelled = false;
                if let Some(active) = exec_registry.lock().unwrap().get(&target_id) {
                    active.cancelled.store(true, Ordering::SeqCst);
                    let pid = active.pid;
                    cancelled = true;
                    std::thread::spawn(move || kill_exec_tree(pid));
                }
                if let Some(flag) = search_cancels.lock().unwrap().get(&target_id) {
                    flag.store(true, Ordering::SeqCst);
                    cancelled = true;
                }
                let mut jb = JsonBuf::new();
                jb.obj(|o| {
                    o.bool("ok", true);
                    o.bool("cancelled", cancelled);
                    o.u64("target_req_id", target_id as u64);
                });
                writer.send_ok(req_id, &jb.into_bytes());
            }
            MSG_EXEC_REQ => {
                let w = writer.clone();
                let reg = exec_registry.clone();
                let payload = frame.payload;
                std::thread::spawn(move || match parse_req_json(&payload) {
                    Ok(req) => {
                        if let Err((code, msg)) = exec::handle_exec(req_id, &req, &w, &reg) {
                            w.send_err(req_id, &code, &msg);
                        }
                    }
                    Err((code, msg)) => w.send_err(req_id, &code, &msg),
                });
            }
            MSG_SEARCH_GREP | MSG_SEARCH_FIND => {
                let w = writer.clone();
                let cancels = search_cancels.clone();
                let cancel_flag = Arc::new(AtomicBool::new(false));
                cancels.lock().unwrap().insert(req_id, cancel_flag.clone());
                let msg_type = frame.msg_type;
                let payload = frame.payload;
                std::thread::spawn(move || {
                    let res = parse_req_json(&payload).and_then(|req| {
                        if msg_type == MSG_SEARCH_GREP {
                            search::handle_grep(&req, &cancel_flag)
                        } else {
                            search::handle_find(&req, &cancel_flag)
                        }
                    });
                    cancels.lock().unwrap().remove(&req_id);
                    match res {
                        Ok(bytes) => w.send_ok(req_id, &bytes),
                        Err((code, msg)) => w.send_err(req_id, &code, &msg),
                    }
                });
            }
            MSG_BG_START | MSG_BG_LIST | MSG_BG_STATUS | MSG_BG_LOGS | MSG_BG_STOP
            | MSG_FS_STAT | MSG_FS_LIST | MSG_FS_READ | MSG_FS_WRITE | MSG_FS_EDIT
            | MSG_FS_MKDIR | MSG_FS_MOVE | MSG_FS_DELETE => {
                let w = writer.clone();
                let msg_type = frame.msg_type;
                let payload = frame.payload;
                std::thread::spawn(move || {
                    let res = parse_req_json(&payload).and_then(|req| match msg_type {
                        MSG_BG_START => bg::handle_bg_start(&req),
                        MSG_BG_LIST => bg::handle_bg_list(&req),
                        MSG_BG_STATUS => bg::handle_bg_status(&req),
                        MSG_BG_LOGS => bg::handle_bg_logs(&req),
                        MSG_BG_STOP => bg::handle_bg_stop(&req),
                        MSG_FS_STAT => fs::handle_stat(&req),
                        MSG_FS_LIST => fs::handle_list(&req),
                        MSG_FS_READ => fs::handle_read(&req),
                        MSG_FS_WRITE => fs::handle_write(&req),
                        MSG_FS_EDIT => fs::handle_edit(&req),
                        MSG_FS_MKDIR => fs::handle_mkdir(&req),
                        MSG_FS_MOVE => fs::handle_move(&req),
                        MSG_FS_DELETE => fs::handle_delete(&req),
                        _ => unreachable!(),
                    });
                    match res {
                        Ok(bytes) => w.send_ok(req_id, &bytes),
                        Err((code, msg)) => w.send_err(req_id, &code, &msg),
                    }
                });
            }
            other => {
                writer.send_err(
                    req_id,
                    "UNKNOWN_MSG_TYPE",
                    &format!("unsupported FSH2 message type: 0x{:02x}", other),
                );
            }
        }
    }

    // On stdin EOF, terminate all active foreground EXEC tasks (detached BG jobs stay alive).
    let pids: Vec<u32> = exec_registry
        .lock()
        .unwrap()
        .values()
        .map(|a| {
            a.cancelled.store(true, Ordering::SeqCst);
            a.pid
        })
        .collect();
    for pid in pids {
        kill_exec_tree(pid);
    }
    std::process::exit(0);
}
