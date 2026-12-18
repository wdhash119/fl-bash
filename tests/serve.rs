//! End-to-end black-box integration tests for `flash-sh --serve` (FSH2 protocol).

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 4] = b"FSH2";

const FLAG_END: u8 = 0x01;
const FLAG_ERROR: u8 = 0x02;

const MSG_HELLO: u8 = 0x01;
const MSG_PING: u8 = 0x02;
const MSG_PONG: u8 = 0x03;

const MSG_EXEC_REQ: u8 = 0x10;
const MSG_EXEC_STDOUT: u8 = 0x11;
const MSG_EXEC_STDERR: u8 = 0x12;
const MSG_EXEC_EXIT: u8 = 0x13;
const MSG_CANCEL: u8 = 0x14;

const MSG_BG_START: u8 = 0x20;
const MSG_BG_LIST: u8 = 0x21;
const MSG_BG_STATUS: u8 = 0x22;
const MSG_BG_LOGS: u8 = 0x23;
const MSG_BG_STOP: u8 = 0x24;

const MSG_FS_STAT: u8 = 0x30;
const MSG_FS_LIST: u8 = 0x31;
const MSG_FS_READ: u8 = 0x32;
const MSG_FS_WRITE: u8 = 0x33;
const MSG_FS_EDIT: u8 = 0x34;
const MSG_FS_MKDIR: u8 = 0x35;
const MSG_FS_MOVE: u8 = 0x36;
const MSG_FS_DELETE: u8 = 0x37;

const MSG_SEARCH_GREP: u8 = 0x40;
const MSG_SEARCH_FIND: u8 = 0x41;

const MSG_RESP: u8 = 0x80;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flash-sh-serve-test-{}-{}-{}",
            prefix,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[derive(Debug)]
struct Frame {
    req_id: u32,
    msg_type: u8,
    flags: u8,
    payload: Vec<u8>,
}

impl Frame {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.payload).into_owned()
    }
}

struct ServeClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    hello: Frame,
}

impl ServeClient {
    fn spawn(home: &Path) -> Self {
        let bin = env!("CARGO_BIN_EXE_flash-sh");
        let mut cmd = Command::new(bin);
        cmd.arg("--serve")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn flash-sh --serve");
        let stdin = child.stdin.take().expect("stdin");
        let mut stdout = child.stdout.take().expect("stdout");
        let hello = read_frame(&mut stdout);
        assert_eq!(hello.req_id, 0);
        assert_eq!(hello.msg_type, MSG_HELLO);
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            hello,
        }
    }

    fn send(&mut self, req_id: u32, msg_type: u8, payload: &[u8]) {
        let mut header = [0u8; 14];
        header[0..4].copy_from_slice(MAGIC);
        header[4..8].copy_from_slice(&req_id.to_le_bytes());
        header[8] = msg_type;
        header[9] = FLAG_END;
        header[10..14].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&header).expect("write header");
        if !payload.is_empty() {
            stdin.write_all(payload).expect("write payload");
        }
        stdin.flush().expect("flush");
    }

    fn recv(&mut self) -> Frame {
        read_frame(&mut self.stdout)
    }

    fn request(&mut self, req_id: u32, msg_type: u8, json_body: &str) -> Frame {
        self.send(req_id, msg_type, json_body.as_bytes());
        let f = self.recv();
        assert_eq!(f.req_id, req_id);
        f
    }

    fn close(mut self) {
        self.stdin.take();
        let _ = self.child.wait();
    }
}

impl Drop for ServeClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_frame(stdout: &mut ChildStdout) -> Frame {
    let mut header = [0u8; 14];
    stdout.read_exact(&mut header).expect("read FSH2 header");
    assert_eq!(&header[0..4], MAGIC, "invalid magic");
    let req_id = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let msg_type = header[8];
    let flags = header[9];
    let len = u32::from_le_bytes(header[10..14].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    if len > 0 {
        stdout.read_exact(&mut payload).expect("read FSH2 payload");
    }
    Frame {
        req_id,
        msg_type,
        flags,
        payload,
    }
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\":\"", key);
    let idx = json.find(&needle)? + needle.len();
    let rest = &json[idx..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            return Some(out);
        }
        if c == '\\' {
            if let Some(esc) = chars.next() {
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
            }
        } else {
            out.push(c);
        }
    }
    None
}

#[test]
fn test_hello_and_ping_pong() {
    let tmp = TempDir::new("hello");
    let mut cli = ServeClient::spawn(tmp.path());
    let hello_txt = cli.hello.text();
    assert!(hello_txt.contains("\"protocol\":\"FSH2\""), "hello: {}", hello_txt);
    assert!(hello_txt.contains("\"capabilities\":["), "hello: {}", hello_txt);
    assert!(hello_txt.contains("\"bg\""), "hello: {}", hello_txt);
    assert!(hello_txt.contains("\"fs\""), "hello: {}", hello_txt);
    assert!(hello_txt.contains("\"search\""), "hello: {}", hello_txt);

    let pong = cli.request(1, MSG_PING, r#"{"ts":12345}"#);
    assert_eq!(pong.msg_type, MSG_PONG);
    assert_eq!(pong.flags & FLAG_ERROR, 0);
    assert!(pong.text().contains("12345"));
    cli.close();
}

#[test]
fn test_exec_streaming_env_cwd_and_exit_code() {
    let tmp = TempDir::new("exec");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).unwrap();
    let mut cli = ServeClient::spawn(tmp.path());

    let req = format!(
        r#"{{"cmd":"echo out:$MY_VAR; echo err:warn >&2; pwd; exit 7","cwd":{},"env":{{"MY_VAR":"hello_fsh2"}}}}"#,
        json_escape(&workdir.to_string_lossy())
    );
    cli.send(2, MSG_EXEC_REQ, req.as_bytes());

    let mut out = Vec::new();
    let mut err = Vec::new();
    let exit_frame = loop {
        let f = cli.recv();
        assert_eq!(f.req_id, 2);
        match f.msg_type {
            MSG_EXEC_STDOUT => out.extend_from_slice(&f.payload),
            MSG_EXEC_STDERR => err.extend_from_slice(&f.payload),
            MSG_EXEC_EXIT => break f,
            other => panic!("unexpected msg_type: 0x{:02x}", other),
        }
    };

    let out_s = String::from_utf8_lossy(&out);
    let err_s = String::from_utf8_lossy(&err);
    let exit_s = exit_frame.text();
    assert!(out_s.contains("out:hello_fsh2"), "stdout: {}", out_s);
    assert!(err_s.contains("err:warn"), "stderr: {}", err_s);
    assert!(exit_s.contains("\"exit_code\":7"), "exit: {}", exit_s);
    assert!(exit_s.contains("\"timed_out\":false"), "exit: {}", exit_s);
    assert!(exit_s.contains("\"cancelled\":false"), "exit: {}", exit_s);
    cli.close();
}

#[test]
fn test_exec_concurrent_multiplexing() {
    let tmp = TempDir::new("mux");
    let mut cli = ServeClient::spawn(tmp.path());

    // Launch slow job (req 10) first, then fast job (req 11).
    cli.send(10, MSG_EXEC_REQ, br#"{"cmd":"sleep 0.6; echo slow_done"}"#);
    cli.send(11, MSG_EXEC_REQ, br#"{"cmd":"echo fast_done"}"#);

    let mut exit_order = Vec::new();
    let mut outputs: HashMap<u32, String> = HashMap::new();
    while exit_order.len() < 2 {
        let f = cli.recv();
        match f.msg_type {
            MSG_EXEC_STDOUT => {
                outputs.entry(f.req_id).or_default().push_str(&f.text());
            }
            MSG_EXEC_STDERR => {}
            MSG_EXEC_EXIT => exit_order.push(f.req_id),
            other => panic!("unexpected frame 0x{:02x}", other),
        }
    }

    assert_eq!(exit_order, vec![11, 10], "fast request should complete before slow request");
    assert!(outputs.get(&11).unwrap().contains("fast_done"));
    assert!(outputs.get(&10).unwrap().contains("slow_done"));
    cli.close();
}

#[test]
fn test_exec_timeout_and_cancel() {
    let tmp = TempDir::new("timeout_cancel");
    let mut cli = ServeClient::spawn(tmp.path());

    // 1. Timeout
    let t0 = Instant::now();
    cli.send(20, MSG_EXEC_REQ, br#"{"cmd":"sleep 10","timeout_ms":350}"#);
    let exit_to = loop {
        let f = cli.recv();
        if f.req_id == 20 && f.msg_type == MSG_EXEC_EXIT {
            break f;
        }
    };
    assert!(t0.elapsed() < Duration::from_secs(6), "timeout took too long: {:?}", t0.elapsed());
    assert!(
        exit_to.text().contains("\"timed_out\":true"),
        "expected timed_out=true, got {}",
        exit_to.text()
    );

    // 2. Cancel
    let t1 = Instant::now();
    cli.send(21, MSG_EXEC_REQ, br#"{"cmd":"sleep 10"}"#);
    std::thread::sleep(Duration::from_millis(200));
    cli.send(22, MSG_CANCEL, br#"{"target_req_id":21}"#);

    let mut got_cancel_resp = false;
    let mut exit_cancel: Option<Frame> = None;
    while !got_cancel_resp || exit_cancel.is_none() {
        let f = cli.recv();
        if f.req_id == 22 && f.msg_type == MSG_RESP {
            assert!(f.text().contains("\"cancelled\":true"), "cancel resp: {}", f.text());
            got_cancel_resp = true;
        } else if f.req_id == 21 && f.msg_type == MSG_EXEC_EXIT {
            exit_cancel = Some(f);
        }
    }
    assert!(t1.elapsed() < Duration::from_secs(6), "cancel took too long: {:?}", t1.elapsed());
    let exit_txt = exit_cancel.unwrap().text();
    assert!(
        exit_txt.contains("\"cancelled\":true"),
        "expected cancelled=true, got {}",
        exit_txt
    );
    cli.close();
}

#[test]
fn test_fs_full_lifecycle() {
    let tmp = TempDir::new("fs");
    let mut cli = ServeClient::spawn(tmp.path());

    let sub = tmp.path().join("alpha").join("beta");
    let sub_s = json_escape(&sub.to_string_lossy());

    // MKDIR
    let r = cli.request(1, MSG_FS_MKDIR, &format!(r#"{{"path":{},"recursive":true}}"#, sub_s));
    assert_eq!(r.flags & FLAG_ERROR, 0, "mkdir failed: {}", r.text());

    // STAT dir
    let r = cli.request(2, MSG_FS_STAT, &format!(r#"{{"path":{}}}"#, sub_s));
    assert!(r.text().contains("\"exists\":true"));
    assert!(r.text().contains("\"is_dir\":true"));

    // WRITE text file
    let file_p = sub.join("notes.txt");
    let file_s = json_escape(&file_p.to_string_lossy());
    let r = cli.request(
        3,
        MSG_FS_WRITE,
        &format!(r#"{{"path":{},"content":"line1\nfoo bar\nline3\nfoo bar\n"}}"#, file_s),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "write failed: {}", r.text());
    let sha1 = extract_json_str(&r.text(), "sha256").expect("sha256 in write resp");

    // READ line range
    let r = cli.request(
        4,
        MSG_FS_READ,
        &format!(r#"{{"path":{},"start_line":2,"max_lines":2}}"#, file_s),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "read failed: {}", r.text());
    assert!(r.text().contains("\"content\":\"foo bar\\nline3\""), "read: {}", r.text());
    assert!(r.text().contains("\"total_lines\":4"), "read: {}", r.text());
    assert!(r.text().contains("\"truncated\":true"), "read: {}", r.text());

    // EDIT with wrong sha256 -> SHA_MISMATCH
    let r = cli.request(
        5,
        MSG_FS_EDIT,
        &format!(
            r#"{{"path":{},"edits":[{{"old_text":"line1","new_text":"LINE1"}}],"expected_sha256":"0000"}}"#,
            file_s
        ),
    );
    assert_ne!(r.flags & FLAG_ERROR, 0);
    assert!(r.text().contains("SHA_MISMATCH"), "err: {}", r.text());

    // EDIT ambiguous match without replace_all -> MATCH_AMBIGUOUS
    let r = cli.request(
        6,
        MSG_FS_EDIT,
        &format!(
            r#"{{"path":{},"edits":[{{"old_text":"foo bar","new_text":"baz"}}],"expected_sha256":{}}}"#,
            file_s,
            json_escape(&sha1)
        ),
    );
    assert_ne!(r.flags & FLAG_ERROR, 0);
    assert!(r.text().contains("MATCH_AMBIGUOUS"), "err: {}", r.text());

    // EDIT replace_all -> ok
    let r = cli.request(
        7,
        MSG_FS_EDIT,
        &format!(
            r#"{{"path":{},"edits":[{{"old_text":"foo bar","new_text":"baz","replace_all":true}}],"expected_sha256":{}}}"#,
            file_s,
            json_escape(&sha1)
        ),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "edit failed: {}", r.text());
    assert!(r.text().contains("\"replacements\":2"), "edit: {}", r.text());

    // WRITE binary via base64 + READ back
    let bin_p = sub.join("raw.bin");
    let bin_s = json_escape(&bin_p.to_string_lossy());
    // base64 of [0x00, 0x01, 0x02, 0xFF] is "AAEC/w=="
    let r = cli.request(
        8,
        MSG_FS_WRITE,
        &format!(r#"{{"path":{},"content":"AAEC/w==","base64":true}}"#, bin_s),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "bin write failed: {}", r.text());
    let r = cli.request(9, MSG_FS_READ, &format!(r#"{{"path":{}}}"#, bin_s));
    assert!(r.text().contains("\"encoding\":\"base64\""), "bin read: {}", r.text());
    assert!(r.text().contains("\"content\":\"AAEC/w==\""), "bin read: {}", r.text());

    // LIST
    let r = cli.request(10, MSG_FS_LIST, &format!(r#"{{"path":{}}}"#, sub_s));
    assert!(r.text().contains("\"name\":\"notes.txt\""), "list: {}", r.text());
    assert!(r.text().contains("\"name\":\"raw.bin\""), "list: {}", r.text());

    // MOVE
    let moved_p = sub.join("notes_renamed.txt");
    let moved_s = json_escape(&moved_p.to_string_lossy());
    let r = cli.request(11, MSG_FS_MOVE, &format!(r#"{{"from":{},"to":{}}}"#, file_s, moved_s));
    assert_eq!(r.flags & FLAG_ERROR, 0, "move failed: {}", r.text());

    // DELETE recursive
    let alpha_s = json_escape(&tmp.path().join("alpha").to_string_lossy());
    let r = cli.request(12, MSG_FS_DELETE, &format!(r#"{{"path":{},"recursive":true}}"#, alpha_s));
    assert_eq!(r.flags & FLAG_ERROR, 0, "delete failed: {}", r.text());
    let r = cli.request(13, MSG_FS_STAT, &format!(r#"{{"path":{}}}"#, alpha_s));
    assert!(r.text().contains("\"exists\":false"));

    cli.close();
}

#[test]
fn test_search_grep_and_find() {
    let tmp = TempDir::new("search");
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("src").join("main.rs"), "fn main() {\n    println!(\"Needle_Alpha\");\n}\n").unwrap();
    fs::write(root.join("src").join("readme.md"), "needle_alpha in docs\n").unwrap();
    fs::write(root.join(".git").join("config"), "Needle_Alpha ignored\n").unwrap();

    let mut cli = ServeClient::spawn(tmp.path());
    let root_s = json_escape(&root.to_string_lossy());

    // GREP with glob=*.rs and ignore_case=true
    let r = cli.request(
        1,
        MSG_SEARCH_GREP,
        &format!(
            r#"{{"root":{},"pattern":"needle_alpha","ignore_case":true,"glob":"*.rs"}}"#,
            root_s
        ),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "grep failed: {}", r.text());
    let txt = r.text();
    assert!(txt.contains("main.rs"), "grep: {}", txt);
    assert!(!txt.contains("readme.md"), "grep should respect glob: {}", txt);
    assert!(!txt.contains(".git"), "grep should skip .git: {}", txt);

    // FIND with pattern=*.md
    let r = cli.request(
        2,
        MSG_SEARCH_FIND,
        &format!(r#"{{"root":{},"pattern":"*.md","type":"file"}}"#, root_s),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "find failed: {}", r.text());
    let txt = r.text();
    assert!(txt.contains("readme.md"), "find: {}", txt);
    assert!(!txt.contains("main.rs"), "find: {}", txt);

    cli.close();
}

#[test]
fn test_bg_job_lifecycle_and_reconnect_persistence() {
    let tmp = TempDir::new("bg");
    let mut cli1 = ServeClient::spawn(tmp.path());

    // Start a detached background job that writes two lines then sleeps.
    let r = cli1.request(
        1,
        MSG_BG_START,
        &format!(
            r#"{{"job_id":"job_persist_1","cmd":"echo boot_line_1; echo boot_line_2; sleep 15","cwd":{}}}"#,
            json_escape(&tmp.path().to_string_lossy())
        ),
    );
    assert_eq!(r.flags & FLAG_ERROR, 0, "bg_start failed: {}", r.text());
    assert!(r.text().contains("\"job_id\":\"job_persist_1\""), "bg_start: {}", r.text());

    // Give it a brief moment to write stdout to log file.
    std::thread::sleep(Duration::from_millis(350));

    // Check BG_LIST and BG_LOGS on first server instance.
    let r = cli1.request(2, MSG_BG_LIST, "{}");
    assert!(r.text().contains("\"job_id\":\"job_persist_1\""), "bg_list: {}", r.text());

    let r = cli1.request(3, MSG_BG_LOGS, r#"{"job_id":"job_persist_1","tail_lines":10}"#);
    assert_eq!(r.flags & FLAG_ERROR, 0, "bg_logs failed: {}", r.text());
    assert!(r.text().contains("boot_line_1"), "bg_logs: {}", r.text());
    assert!(r.text().contains("boot_line_2"), "bg_logs: {}", r.text());

    // Close first `--serve` completely (simulating SSH disconnect).
    cli1.close();

    // Spawn a brand-new `--serve` instance pointing at the same HOME.
    let mut cli2 = ServeClient::spawn(tmp.path());
    let r = cli2.request(10, MSG_BG_STATUS, r#"{"job_id":"job_persist_1"}"#);
    assert_eq!(r.flags & FLAG_ERROR, 0, "bg_status after reconnect failed: {}", r.text());
    assert!(
        r.text().contains("\"running\":true"),
        "expected job still running after --serve reconnect: {}",
        r.text()
    );

    // Stop the background job forcefully.
    let r = cli2.request(11, MSG_BG_STOP, r#"{"job_id":"job_persist_1","force":true}"#);
    assert_eq!(r.flags & FLAG_ERROR, 0, "bg_stop failed: {}", r.text());
    assert!(r.text().contains("\"running\":false"), "bg_stop: {}", r.text());

    cli2.close();
}
