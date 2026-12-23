//! In-process unit tests (parser + executor with builtins only; applets need the real binary).
use crate::parser::parse_script;
use crate::shell::{make_pipe, Flow, Io, Shell};
use std::io::Read;
use std::sync::Arc;

fn run(src: &str) -> (String, i32) {
    let (r, w) = make_pipe().unwrap();
    let (er, ew) = make_pipe().unwrap();
    let reader = std::thread::spawn(move || {
        let mut r = r;
        let mut s = String::new();
        let _ = r.read_to_string(&mut s);
        s
    });
    let ereader = std::thread::spawn(move || {
        let mut r = er;
        let mut s = String::new();
        let _ = r.read_to_string(&mut s);
        s
    });
    let mut io = Io::default();
    io.fds[1] = Some(Arc::new(w));
    io.fds[2] = Some(Arc::new(ew));
    let mut sh = Shell::new("flash-sh", vec![]);
    sh.cwd = std::env::temp_dir();
    let code = match sh.run_source(src, &io) {
        Ok(s) => s,
        Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
        Err(_) => 0,
    };
    sh.status = code;
    sh.run_exit_trap(&io);
    crate::shell::flush_out(); // r4 output buffer holds a clone of the pipe until flushed
    drop(io);
    drop(sh);
    let _ = ereader.join();
    (reader.join().unwrap(), code)
}

fn out(src: &str) -> String {
    run(src).0
}

#[test]
fn parse_ok() {
    for s in [
        "echo a | b && c || d; e &",
        "if a; then b; elif c; then d; else e; fi",
        "for i in 1 2; do echo $i; done",
        "for ((i=0;i<3;i++)); do :; done",
        "while true; do break; done",
        "case $x in a|b) echo;; *) ;; esac",
        "f() { echo; }",
        "function g { :; }",
        "x=$(echo $(echo hi)) y=`echo b`",
        "[[ $a == b* && -n $c ]]",
        "cat <<EOF\nhi $x\nEOF\n",
        "a=(1 2 [5]=x)",
        "echo ${x:-${y:-z}} ${#a[@]} ${a[1]} ${s//a/b}",
        "(( x = 1 + 2 ))",
        "diff <(sort a) <(sort b)",
        "echo \"a 'b' $c\" 'd \"e\"' $'f\\n'",
    ] {
        assert!(parse_script(s).is_ok(), "should parse: {}", s);
    }
}

#[test]
fn parse_errors() {
    for s in ["if then", "echo (", "for do", "case x in", "echo \"unterminated", "f() {", "a && ", "| b"] {
        assert!(parse_script(s).is_err(), "should fail: {}", s);
    }
}

#[test]
fn echo_and_quotes() {
    assert_eq!(out("echo hello   world"), "hello world\n");
    assert_eq!(out("echo 'a  b' \"c  d\""), "a  b c  d\n");
    assert_eq!(out("x=1; echo \"$x\" '$x' \\$x"), "1 $x $x\n");
    assert_eq!(out("echo -n a; echo -e 'b\\tc'"), "ab\tc\n");
    assert_eq!(out("echo $'x\\ty'"), "x\ty\n");
}

#[test]
fn params() {
    assert_eq!(out("unset x; echo ${x:-d} ${x-e}"), "d e\n");
    assert_eq!(out("x=abcdef; echo ${#x} ${x:1:3} ${x: -2}"), "6 bcd ef\n");
    assert_eq!(out("p=a/b/c.txt; echo ${p##*/} ${p%.*} ${p#*/} ${p%%/*}"), "c.txt a/b/c b/c.txt a\n");
    assert_eq!(out("s=aXbXc; echo ${s/X/-} ${s//X/-}"), "a-bXc a-b-c\n");
    assert_eq!(out("s=hi; echo ${s^^} ${s^}"), "HI Hi\n");
    assert_eq!(out("a=b; b=c; echo ${!a}"), "c\n");
}

#[test]
fn arithmetic() {
    assert_eq!(out("echo $((2+3*4)) $((2**5)) $((7%3)) $((-7/2))"), "14 32 1 -3\n");
    assert_eq!(out("i=0; ((i++)); ((i+=5)); echo $i"), "6\n");
    assert_eq!(run("((0))").1, 1);
    assert_eq!(run("((3))").1, 0);
}

#[test]
fn control_flow() {
    assert_eq!(out("for i in 1 2 3; do [ $i = 2 ] && continue; echo $i; done"), "1\n3\n");
    assert_eq!(out("i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i"), "3\n");
    assert_eq!(out("case foo in f*) echo yes;; *) echo no;; esac"), "yes\n");
    assert_eq!(out("if false; then echo a; elif true; then echo b; fi"), "b\n");
    assert_eq!(out("for ((i=0;i<3;i++)); do printf $i; done"), "012");
}

#[test]
fn functions_and_locals() {
    assert_eq!(out("f() { local x=in; echo $x $1; }; x=out; f arg; echo $x"), "in arg\nout\n");
    assert_eq!(run("f() { return 7; }; f").1, 7);
    assert_eq!(out("f() { echo $#; }; f a 'b c' \"\""), "3\n");
}

#[test]
fn errexit_nounset_pipefail_builtins() {
    assert_eq!(run("set -e; false; echo no"), (String::new(), 1));
    assert_eq!(out("set -e; if false; then :; fi; false || true; echo ok"), "ok\n");
    assert_eq!(run("set -u; echo $nope").1, 127);
    assert_eq!(out("set -o pipefail; false | true; echo $?"), "1\n");
    assert_eq!(out("false | true; echo $?"), "0\n");
}

#[test]
fn redirections_and_heredoc() {
    let d = std::env::temp_dir().join(format!("fsh-ut-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("o.txt");
    let ps = p.to_string_lossy().replace('\\', "/");
    assert_eq!(out(&format!("echo a > '{0}'; echo b >> '{0}'; while read l; do echo r$l; done < '{0}'", ps)), "ra\nrb\n");
    assert_eq!(out("read a b <<< 'x y z'; echo $b"), "y z\n");
    assert_eq!(out("x=1\nwhile read l; do echo \"$l\"; done <<EOF\nv=$x\nEOF\n"), "v=1\n");
    assert_eq!(out("while read l; do echo \"$l\"; done <<'EOF'\nv=$x\nEOF\n"), "v=$x\n");
    assert_eq!(out("{ echo o; echo e >&2; } 2>&1"), "o\ne\n");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn command_substitution_and_pipes() {
    assert_eq!(out("x=$(echo hi; echo there); echo \"$x\""), "hi\nthere\n");
    assert_eq!(out("echo `echo back`"), "back\n");
    assert_eq!(out("echo a b | { read x y; echo $y$x; }"), "ba\n");
    assert_eq!(out("printf '1\\n2\\n' | while read n; do echo n$n; done"), "n1\nn2\n");
}

#[test]
fn arrays() {
    assert_eq!(out("a=(x 'y z' w); echo ${#a[@]} ${a[1]} ${a[-1]}"), "3 y z w\n");
    assert_eq!(out("a=(1 2); a+=(3); for i in \"${a[@]}\"; do printf $i; done"), "123");
    assert_eq!(out("declare -A m; m[k]=v; echo ${m[k]} ${!m[@]}"), "v k\n");
}

#[test]
fn test_builtin() {
    assert_eq!(out("[ 1 -lt 2 ] && echo y; [ a = b ] || echo n; [ -z '' ] && echo z"), "y\nn\nz\n");
    assert_eq!(out("[[ abc == a* ]] && echo g; [[ abc =~ ^a(b)c$ ]] && echo ${BASH_REMATCH[1]}"), "g\nb\n");
}

#[test]
fn printf_builtin() {
    assert_eq!(out("printf '%s-%d|%5.2f|%-3s|%03d\\n' a 7 3.14159 x 5"), "a-7| 3.14|x  |005\n");
    assert_eq!(out("printf '%s\\n' a b"), "a\nb\n");
    assert_eq!(out("printf '%x %o %e\\n' 255 8 1234.5"), "ff 10 1.234500e+03\n");
}

#[test]
fn word_splitting_and_brace() {
    assert_eq!(out("x='a  b'; set -- $x; echo $#; set -- \"$x\"; echo $#"), "2\n1\n");
    assert_eq!(out("echo {a,b}{1..2}"), "a1 a2 b1 b2\n");
    assert_eq!(out("IFS=:; x=a:b::c; set -- $x; echo $#"), "4\n");
}

#[test]
fn eval_trap_getopts() {
    assert_eq!(out("eval 'x=5; echo $x'"), "5\n");
    assert_eq!(out("trap 'echo bye' EXIT; echo hi"), "hi\nbye\n");
    assert_eq!(out("set -- -a -b v x; while getopts ab: o; do echo $o${OPTARG:-}; done; shift $((OPTIND-1)); echo $1"), "a\nbv\nx\n");
}

#[test]
fn exit_codes() {
    assert_eq!(run("exit 3").1, 3);
    assert_eq!(run("(exit 4); echo $?").0, "4\n");
    assert_eq!(run("if then").1, 2);
}

#[test]
fn time_format_and_dev_names() {
    use crate::shell::format_times;
    assert_eq!(format_times("\nreal\t%3lR\nuser\t%3lU\nsys\t%3lS", 61.2345, 0.5, 0.0), "\nreal\t1m1.234s\nuser\t0m0.500s\nsys\t0m0.000s");
    assert_eq!(format_times("real %2R\nuser %2U\nsys %2S", 0.129, 0.01, 0.0), "real 0.12\nuser 0.01\nsys 0.00");
    assert_eq!(format_times("%%|%0R|%1R", 2.75, 0.0, 0.0), "%|2|2.7");
    assert_eq!(crate::shell::dev_kind("/dev/zero"), Some(false));
    assert_eq!(crate::shell::dev_kind("/dev/urandom"), Some(true));
    assert_eq!(crate::shell::dev_kind("/dev/null"), None);
    assert!(crate::shell::self_shell("sh") == cfg!(windows) || std::env::var_os("FLASH_SH_SELF_SH").is_some());
    assert!(!crate::shell::self_shell("zsh"));
}

#[test]
fn bugfix_regressions() {
    // Empty compound lists must be syntax errors (rc=2), never succeed or infinite-loop
    for bad in [
        "if then fi",
        "if true; then fi",
        "if true; then :; else fi",
        "if true; then :; elif then :; fi",
        "while do done",
        "while true; do done",
        "until do done",
        "for x in a; do done",
        "( )",
        "{ }",
    ] {
        assert!(parse_script(bad).is_err(), "empty compound must fail parse: {}", bad);
    }
    // Empty case arms / empty case still valid
    assert!(parse_script("case x in esac").is_ok());
    assert!(parse_script("case x in a) ;; esac").is_ok());

    // trap EXIT preserves exit code in subshell and $(...)
    assert_eq!(out("(trap 'echo BYE:$?' EXIT; exit 5)"), "BYE:5\n");
    assert_eq!(out("x=$(trap 'echo CS:$?' EXIT; exit 7); echo \"$x\""), "CS:7\n");

    // FUNCNAME[0] and FUNCNAME[@] (matches Bash -c: no "main" frame; nested functions stack properly)
    assert_eq!(out("f() { echo \"${FUNCNAME[0]}:${FUNCNAME[1]}:${#FUNCNAME[@]}\"; }; f"), "f::1\n");
    assert_eq!(out("f() { g; }; g() { echo \"${FUNCNAME[0]}:${FUNCNAME[1]}:${#FUNCNAME[@]}\"; }; f"), "g:f:2\n");

    // SHLVL is set and numeric >= 1
    let (shlvl_out, rc) = run("echo $SHLVL");
    assert_eq!(rc, 0);
    assert!(shlvl_out.trim().parse::<i64>().unwrap_or(0) >= 1);

    // Parameter replacement slash escaping (including double-quoted, /#/ /%/ anchors, and Windows backslash)
    assert_eq!(out(r#"s='a/b/c'; echo "${s////_}" "${s///_}" "${s///}" "${s/a/\/}""#), "a_b_c a/b/c abc //b/c\n");
    assert_eq!(out(r#"p='C:\Windows\System32'; echo "${p//\\//}""#), "C:/Windows/System32\n");
    assert_eq!(out(r#"inc=(src lib); echo "${inc[@]/#/-I}|${inc[@]/%/.h}""#), "-Isrc -Ilib|src.h lib.h\n");

    // Sparse array slicing
    assert_eq!(out("a=([2]=two [5]=five [9]=nine); echo \"${a[@]:2:2}|${a[@]:3:2}|${a[@]: -5:2}|${a[@]: -20:2}\""), "two five|five nine|five nine|\n");

    // awk FS=""
    assert_eq!(out("echo abc | awk -F '' '{print NF, $1, $2, $3}'"), "3 a b c\n");

    // sed in-process + error handling (no panic on unknown command)
    assert_eq!(out("printf 'a/b\\nc/d\\n' | sed -E 's#([a-z])/([a-z])#\\2:\\1#g'"), "b:a\nd:c\n");
    assert_ne!(run("echo x | sed 'v'").1, 0);

    // Coreutils in-process smoke tests
    assert_eq!(out("printf 'b\\na\\nb\\n' | sort | uniq -c | tr -s ' '"), " 1 a\n 2 b\n");
    assert_eq!(out("printf 'hello world' | base64 | base64 -d"), "hello world");
    assert_eq!(out("seq -s, 1 4"), "1,2,3,4\n");
    assert_eq!(out("seq 1 0.5 2"), "1.0\n1.5\n2.0\n");
    assert_eq!(out("expr 3 + 4 \\* 2"), "11\n");
    assert_eq!(out("TZ=UTC date -d @0 +%Y-%m-%dT%H:%M:%S"), "1970-01-01T00:00:00\n");

    // Windows PATH splitting with mixed ; and :
    if cfg!(windows) {
        assert_eq!(
            crate::shell::split_path_list(r"C:\Windows;/d/bin:C:\Tools:/c/usr/bin"),
            vec![r"C:\Windows", "/d/bin", r"C:\Tools", "/c/usr/bin"]
        );
    }

    // Tier-1 fixes: FUNCNEST / recursion cap, negative substr length, awk gsub \& vs \\&, POSIX regex classes
    let (_, rc_nest) = run("FUNCNEST=5; f() { f; }; f");
    assert_eq!(rc_nest, 1);
    let (_, rc_deep) = run("f() { f; }; f");
    assert_eq!(rc_deep, 1);
    assert_eq!(out("s=abc; echo \"${s:1:-2}\""), "\n");
    assert_eq!(run("s=abc; echo \"${s:1:-100}\"").1, 1);
    assert_eq!(
        out(r#"echo foo | awk '{a=$0; gsub(/o/, "\&", a); b=$0; gsub(/o/, "\\&", b); print a "|" b}'"#),
        "foo|f&&\n"
    );
    // Verify trimmed regex feature set supports all POSIX classes & Unicode case-folding
    for (pat, input, expect) in [
        ("[[:alpha:]]+", "123abc456", "abc\n"),
        ("[[:digit:]]+", "abc123def", "123\n"),
        ("[[:alnum:]]+", "---a1_b---", "a1\nb\n"),
        ("[[:upper:]]+", "abCD12", "CD\n"),
        ("[[:lower:]]+", "ABcd12", "cd\n"),
        ("[[:xdigit:]]+", "zz09aFzz", "09aF\n"),
        ("[[:punct:]]+", "a!@#b", "!@#\n"),
        ("[[:space:]]+", "a \tb", " \t\n"),
        ("[[:blank:]]+", "a \tb", " \t\n"),
        ("[[:word:]]+", "!a_1!", "a_1\n"),
    ] {
        assert_eq!(
            out(&format!("printf -- '{}' | grep -Eo '{}'", input, pat)),
            expect,
            "POSIX class failed: {}",
            pat
        );
    }
    assert_eq!(out("printf 'Café\\n' | grep -i 'café'"), "Café\n");

    // Self-audit fixes: pipeline user func overrides applet, sed empty-match-after-nonempty, date -d relative offset
    assert_eq!(out("sort() { echo MY_SORT; }; printf 'b\\na\\n' | sort"), "MY_SORT\n");
    assert_eq!(out("printf 'ab\\n' | sed 's/a*/X/g'"), "XbX\n");
    assert_eq!(out("date -u -d '2026-01-10 +2 days' +%Y-%m-%d"), "2026-01-12\n");
    assert_eq!(out("date -u -d '2026-01-10 3 days ago' +%Y-%m-%d"), "2026-01-07\n");

    // Round-2 syntax audit fixes: nested parens inside (( ... )) and for (( ...; ...; (expr) ))
    assert_eq!(
        out("(( (1 + 2) * 3 > 5 )) && (( (8 >> 1) == 4 )) && (( (1 + (2 * 3)) == 7 )) && (( (1 + 2) )) && echo ok"),
        "ok\n"
    );
    assert_eq!(out("((echo a); (echo b))"), "a\nb\n");
    assert_eq!(out("for ((i=(0+0); (i)<3; i=(i+1))); do printf '%d' $i; done"), "012");
}

fn run_with_err(src: &str, cwd: &std::path::Path) -> (Vec<u8>, String, i32) {
    let (r, w) = make_pipe().unwrap();
    let (er, ew) = make_pipe().unwrap();
    let reader = std::thread::spawn(move || {
        let mut r = r;
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        v
    });
    let ereader = std::thread::spawn(move || {
        let mut r = er;
        let mut s = String::new();
        let _ = r.read_to_string(&mut s);
        s
    });
    let mut io = Io::default();
    io.fds[1] = Some(Arc::new(w));
    io.fds[2] = Some(Arc::new(ew));
    let mut sh = Shell::new("flash-sh", vec![]);
    sh.cwd = cwd.to_path_buf();
    let code = match sh.run_source(src, &io) {
        Ok(s) => s,
        Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
        Err(_) => 0,
    };
    sh.status = code;
    sh.run_exit_trap(&io);
    crate::shell::flush_out();
    drop(io);
    drop(sh);
    (reader.join().unwrap(), ereader.join().unwrap(), code)
}

#[test]
fn audit_018_regressions() {
    let td = std::env::temp_dir().join(format!("fsh-018-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();

    // N0: sed and cut must preserve non-UTF-8 (GBK) bytes without U+FFFD corruption
    let gbk_in: Vec<u8> = vec![0xc4, 0xe3, 0xba, 0xc3, b' ', b'a', b'\n', 0xd6, 0xd0, b'\n'];
    let gbk_exp: Vec<u8> = vec![0xc4, 0xe3, 0xba, 0xc3, b' ', b'b', b'\n', 0xd6, 0xd0, b'\n'];
    let gbk_path = td.join("gbk.txt");
    std::fs::write(&gbk_path, &gbk_in).unwrap();
    let (_, _, rc) = run_with_err("sed -i 's/a/b/' gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read(&gbk_path).unwrap(), gbk_exp, "N0 sed -i GBK bytes");
    std::fs::write(&gbk_path, &gbk_in).unwrap();
    let (b_np, _, rc) = run_with_err("sed -n p gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(b_np, gbk_in, "N0 sed -n p GBK bytes");
    let (b_y, _, _) = run_with_err("sed 'y/a/b/' gbk.txt", &td);
    assert_eq!(b_y, gbk_exp, "N0 sed y/// GBK bytes");
    let (b_cut, _, _) = run_with_err("cut -c1-100 gbk.txt", &td);
    assert_eq!(b_cut, gbk_in, "N0 cut -c GBK bytes");

    // R2: sed $a / $i / $c / $r on lines without trailing newline
    let (o, _, _) = run_with_err("printf 'x' | sed '$a added'", &td);
    assert_eq!(o, b"x\nadded\n");
    let (o, _, _) = run_with_err("printf 'a\\nb' | sed '$a z'", &td);
    assert_eq!(o, b"a\nb\nz\n");
    let (o, _, _) = run_with_err("printf 'x' | sed -n '$a added'", &td);
    assert_eq!(o, b"added\n");
    let (o, _, _) = run_with_err("printf 'x' | sed '$i pre'", &td);
    assert_eq!(o, b"pre\nx");
    let (o, _, _) = run_with_err("printf 'x' | sed '$c rep'", &td);
    assert_eq!(o, b"rep\n");

    // N1: sed s///N and s///Ng with empty-matching regex
    assert_eq!(out("echo aaa | sed 's/a*/X/2'"), "aaa\n");
    assert_eq!(out("echo abc | sed 's/b*/X/3'"), "abcX\n");
    assert_eq!(out("echo abcbd | sed 's/b*/X/3g'"), "abcXdX\n");

    // R4: sed regex backreferences \1..\9
    assert_eq!(out("printf 'abab\\nabcd\\n' | sed -n '/\\(ab\\)\\1/p'"), "abab\n");
    assert_eq!(out("printf 'aabbcc\\n' | sed 's/\\(.\\)\\1/\\1/g'"), "abc\n");

    // R8: sed -s separate files; empty prior regex rc=1; sed -i missing file continues rc=2
    std::fs::write(td.join("s1.txt"), "a1\na2\n").unwrap();
    std::fs::write(td.join("s2.txt"), "b1\nb2\n").unwrap();
    let (o, _, rc) = run_with_err("sed -s -n 1p s1.txt s2.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, b"a1\nb1\n");
    let (_, _, rc_empty) = run_with_err("printf 'a\\n' | sed 's//X/'", &td);
    assert_eq!(rc_empty, 1);
    let (_, _, rc_miss) = run_with_err("sed -i 's/a1/A1/' nosuch_99.txt s1.txt", &td);
    assert_eq!(rc_miss, 2);
    assert_eq!(std::fs::read_to_string(td.join("s1.txt")).unwrap(), "A1\na2\n");

    // R1: ls file operands sorting (name, -t, -S, -r, -U)
    let ls_dir = td.join("ls_test");
    std::fs::create_dir_all(&ls_dir).unwrap();
    std::fs::write(ls_dir.join("o1.log"), "1").unwrap();
    std::fs::write(ls_dir.join("o2.log"), "12345").unwrap();
    std::fs::write(ls_dir.join("o3.log"), "12").unwrap();
    let (_, _, _) = run_with_err("touch -d 2000-01-01 o1.log; touch -d 2010-01-01 o2.log; touch o3.log", &ls_dir);
    let (o, _, _) = run_with_err("ls -t o1.log o2.log o3.log", &ls_dir);
    assert_eq!(String::from_utf8_lossy(&o), "o3.log\no2.log\no1.log\n");
    let (o, _, _) = run_with_err("ls -S o1.log o2.log o3.log", &ls_dir);
    assert_eq!(String::from_utf8_lossy(&o), "o2.log\no3.log\no1.log\n");
    let (o, _, _) = run_with_err("ls -r o1.log o3.log o2.log", &ls_dir);
    assert_eq!(String::from_utf8_lossy(&o), "o3.log\no2.log\no1.log\n");
    let (o, _, _) = run_with_err("ls o3.log o1.log o2.log", &ls_dir);
    assert_eq!(String::from_utf8_lossy(&o), "o1.log\no2.log\no3.log\n");

    // R13: ls -lh ceiling rounding (577786 -> 565K)
    std::fs::write(ls_dir.join("big.bin"), vec![0u8; 577_786]).unwrap();
    let (o, _, _) = run_with_err("ls -lh big.bin", &ls_dir);
    assert!(String::from_utf8_lossy(&o).contains("565K"), "R13 ls -lh got: {}", String::from_utf8_lossy(&o));

    // R14 & R15: mktemp relative template & cp -v original args
    let (o, _, rc) = run_with_err("mktemp tmpXXXXXX", &ls_dir);
    assert_eq!(rc, 0);
    let mk_s = String::from_utf8_lossy(&o).trim().to_string();
    assert!(mk_s.starts_with("tmp") && !mk_s.contains('/'), "R14 mktemp relative got: {}", mk_s);
    let (o, _, rc) = run_with_err("cp -v o1.log o1_copy.log", &ls_dir);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "'o1.log' -> 'o1_copy.log'\n");

    // R7: mv onto existing non-empty directory must fail with rc=1 and preserve source
    let mv_dir = td.join("mv_test");
    let (_, _, rc) = run_with_err("mkdir -p s1 t1/s1; echo new > s1/f; echo old > t1/s1/g; mv s1 t1/", &mv_dir);
    assert_eq!(rc, 1, "R7 mv non-empty dir must fail");
    assert!(mv_dir.join("s1/f").exists(), "R7 source must remain intact");
    assert!(!mv_dir.join("t1/s1/f").exists(), "R7 target must not be merged");

    // N2: date -d calendar arithmetic, T-split fix, space after sign, invalid tail rejection, bonus R3b
    assert_eq!(out("date -u -d '2024-01-31 +1 month' +%F"), "2024-03-02\n");
    assert_eq!(out("date -u -d '2024-01-15 +1 month' +%F"), "2024-02-15\n");
    assert_eq!(out("date -u -d '2024-05-15 2 months ago' +%F"), "2024-03-15\n");
    assert_eq!(out("date -u -d '2024-01-10 +1 minute' +%T"), "00:01:00\n");
    assert_eq!(out("date -u -d '2024-01-01 + 1 week' +%F"), "2024-01-08\n");
    assert_eq!(out("date -u -d '2024-01-01 +1 year' +%F"), "2025-01-01\n");
    assert_eq!(out("date -u -d '2024-02-29 +1 year' +%F"), "2025-03-01\n");
    assert_eq!(out("date -u -d '2024-01-01 +1 fortnight' +%F"), "2024-01-15\n");
    assert_eq!(out("date -u -d '2024-01-01 last month' +%F"), "2023-12-01\n");
    assert_eq!(out("date -u -d '2024-01-01 next monday' +%F"), "2024-01-01\n");
    assert_eq!(run("date -u -d '2024-01-01 foo' +%F").1, 1);

    // N5: TZ IANA names + DST + unknown warning
    assert_eq!(out("TZ=Asia/Tokyo date -d @0 '+%H %Z'"), "09 JST\n");
    assert_eq!(out("TZ=America/New_York date -d @0 '+%H %Z'"), "19 EST\n");
    assert_eq!(out("TZ=America/New_York date -d '2024-07-01 12:00:00 UTC' '+%H %Z'"), "08 EDT\n");
    let (_, err_tz, _) = run_with_err("TZ=Mars/Olympus date -d @0 +%H", &td);
    assert!(err_tz.contains("unknown timezone"), "N5 unknown TZ should warn: {}", err_tz);

    // R5 / R5c: sort -M and sort -R + Schwartzian -k
    assert_eq!(out("printf 'Mar\\nJan\\nDec\\nFeb\\n' | sort -M"), "Jan\nFeb\nMar\nDec\n");
    let (o_r, _, rc_r) = run_with_err("printf 'a\\nb\\na\\nc\\n' | sort -R", &td);
    assert_eq!(rc_r, 0);
    let rlines: Vec<&str> = std::str::from_utf8(&o_r).unwrap().lines().collect();
    assert_eq!(rlines.len(), 4);
    // Identical keys must be grouped adjacent in GNU sort -R
    let a_pos: Vec<usize> = rlines.iter().enumerate().filter(|(_, &x)| x == "a").map(|(i, _)| i).collect();
    assert_eq!(a_pos.len(), 2);
    assert_eq!(a_pos[1] - a_pos[0], 1, "sort -R must keep equal keys adjacent");
    assert_eq!(out("printf 'x 1 20\\ny 2 3\\nz 3 100\\n' | sort -t' ' -k3,3n"), "y 2 3\nx 1 20\nz 3 100\n");

    // R6: join -a1 / -v2 attached forms
    std::fs::write(td.join("j1.txt"), "1 a\n2 b\n").unwrap();
    std::fs::write(td.join("j2.txt"), "2 B\n3 C\n").unwrap();
    let (o, _, rc) = run_with_err("join -a1 j1.txt j2.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "1 a\n2 b B\n");
    let (o, _, rc) = run_with_err("join -v2 j1.txt j2.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "3 C\n");

    // R12: wc -l nosuch a.txt prints total row
    std::fs::write(td.join("w.txt"), "a\nb\n").unwrap();
    let (o, _, rc) = run_with_err("wc -l nosuch_wc.txt w.txt", &td);
    assert_eq!(rc, 1);
    assert_eq!(String::from_utf8_lossy(&o), "2 w.txt\n2 total\n");

    // N3: shopt -s failglob in pipeline prints error only once
    let (_, err_fg, rc_fg) = run_with_err("shopt -s failglob; echo x | ls *.definitely_no_match_999", &td);
    assert_ne!(rc_fg, 0);
    assert_eq!(err_fg.lines().count(), 1, "N3 failglob should print once, got: {:?}", err_fg);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn audit_019_regressions() {
    let td = std::env::temp_dir().join(format!("flash_sh_019_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();

    // #2 (D1): date two-digit relative offsets (+10..-23, +05) must not be swallowed as TZ offsets
    assert_eq!(out("date -u -d '2024-01-10 +10 days' +%F"), "2024-01-20\n");
    assert_eq!(out("date -u -d '2024-01-10 12:00:00 -15 minutes' '+%F %T'"), "2024-01-10 11:45:00\n");
    assert_eq!(out("date -u -d '2024-01-10 +12 hours' '+%F %T'"), "2024-01-10 12:00:00\n");
    assert_eq!(out("date -u -d '2024-01-10 +10 seconds' '+%F %T'"), "2024-01-10 00:00:10\n");
    assert_eq!(out("date -u -d '2024-01-10 +05 days' +%F"), "2024-01-15\n");
    assert_eq!(out("date -u -d '2024-01-10 -23 hours' '+%F %T'"), "2024-01-09 01:00:00\n");
    assert_eq!(out("date -u -d '2024-01-10 12:00:00 +0800' '+%F %T'"), "2024-01-10 04:00:00\n");

    // #7 (D2): invalid calendar dates must fail with rc=1
    assert_eq!(run("date -u -d '2024-02-30' +%F").1, 1);
    assert_eq!(run("date -u -d '2023-02-29' +%F").1, 1);
    assert_eq!(run("date -u -d '2024-04-31' +%F").1, 1);
    assert_eq!(out("date -u -d '2024-02-29' +%F"), "2024-02-29\n");

    // #5 (B1/B2): sed iterative BackrefRegex VM (no stack overflow on 5000-char line + error on limit)
    let mut long_match = vec![b'a'; 5000];
    long_match.push(b'y');
    long_match.push(b'\n');
    std::fs::write(td.join("br_ok.txt"), &long_match).unwrap();
    let (o, e, rc) = run_with_err(r"sed -n '/\(.*\)\1y/p' br_ok.txt", &td);
    assert_eq!(rc, 0, "B1 matching 5000-char backref should succeed, err={}", e);
    assert_eq!(o, long_match);

    let mut long_nomatch = vec![b'a'; 5000];
    long_nomatch.push(b'\n');
    std::fs::write(td.join("br_boom.txt"), &long_nomatch).unwrap();
    let (_, e, rc) = run_with_err(r"sed -n '/\(.*\)\1y/p' br_boom.txt", &td);
    assert_ne!(rc, 0, "B2 exceeding backref step limit must exit non-zero");
    assert!(e.contains("backtracking limit"), "B2 stderr should report limit, got: {}", e);

    // Normal backref still works
    assert_eq!(out(r"echo 'abab xyxy' | sed 's/\([a-z][a-z]\)\1/[\1]/g'"), "[ab] [xy]\n");

    // #6 (A1): awk preserves non-UTF-8 / GBK bytes verbatim through stdout, field split, gsub, printf, and file redirection
    let gbk_bytes: Vec<u8> = vec![
        0xC4, 0xE3, 0xBA, 0xC3, b' ', b'a', b'\n', // "你好 a\n" in GBK
        0xD6, 0xD0, b' ', 0xFF, 0xFE, 0x80, 0xC6, 0xA5, b'\n', // GBK + arbitrary high bytes + valid-2byte-looking pair
    ];
    std::fs::write(td.join("gbk.txt"), &gbk_bytes).unwrap();
    let (o, _, rc) = run_with_err("awk '{print}' gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, gbk_bytes, "awk print must preserve raw GBK bytes");
    let (o, _, rc) = run_with_err("awk '{printf \"%s\\n\", $0}' gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, gbk_bytes, "awk printf must preserve raw GBK bytes");
    let (_, _, rc) = run_with_err("awk '{print > \"gbk_out.txt\"}' gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read(td.join("gbk_out.txt")).unwrap(), gbk_bytes, "awk > file must preserve raw GBK bytes");
    let (o, _, rc) = run_with_err("awk '{print $1}' gbk.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, vec![0xC4, 0xE3, 0xBA, 0xC3, b'\n', 0xD6, 0xD0, b'\n']);
    let (o, _, rc) = run_with_err("awk '{gsub(/a/, \"b\"); print}' gbk.txt", &td);
    assert_eq!(rc, 0);
    let mut expected_gsub = gbk_bytes.clone();
    expected_gsub[5] = b'b';
    assert_eq!(o, expected_gsub);

    // #8: sed missing file without -i reports error, continues processing subsequent files, exits 2
    std::fs::write(td.join("good.txt"), "a\n").unwrap();
    let (o, e, rc) = run_with_err("sed 's/a/A/' missing_019.txt good.txt", &td);
    assert_eq!(rc, 2, "sed fast path missing file rc=2");
    assert_eq!(String::from_utf8_lossy(&o), "A\n", "sed fast path must still process good.txt");
    assert!(e.contains("missing_019.txt"), "sed stderr must report missing file: {}", e);

    let (o, e, rc) = run_with_err("sed '/a/s/a/A/' missing_019.txt good.txt", &td);
    assert_eq!(rc, 2, "sed general path missing file rc=2");
    assert_eq!(String::from_utf8_lossy(&o), "A\n", "sed general path must still process good.txt");
    assert!(e.contains("missing_019.txt"), "sed general stderr must report missing file: {}", e);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn audit7_regressions() {
    // F-P0-1: signal_pid / signal_pgid bounds checks (never kill(-1) or kill(0) or overflow i32::MAX)
    assert!(!crate::jobs::signal_pid(0, 15));
    assert!(!crate::jobs::signal_pid(u32::MAX, 15));
    assert!(!crate::jobs::signal_pid((i32::MAX as u32) + 1, 15));
    assert!(!crate::jobs::signal_pid(12345, -1));
    assert!(!crate::jobs::signal_pid(12345, 99));
    assert!(!crate::jobs::signal_pgid(0, 15));
    assert!(!crate::jobs::signal_pgid(1, 15));
    assert!(!crate::jobs::signal_pgid(u32::MAX, 15));

    // F-P1-4: safe_duration rejects NaN/inf/negative and clamps huge values without panicking
    assert!(crate::proc::safe_duration(f64::NAN).is_none());
    assert!(crate::proc::safe_duration(f64::INFINITY).is_none());
    assert!(crate::proc::safe_duration(-0.1).is_none());
    assert!(crate::proc::safe_duration(1e300).is_some());
    assert!(crate::proc::safe_duration(0.0).is_some());

    // F-P1-4: printf inf/nan must not panic in c_exp / c_general
    assert_eq!(out("printf '%e %g %E %G %f' inf inf nan nan inf"), "inf inf NAN NAN inf");
    assert_eq!(out("printf '%05f' inf"), "  inf");
    // F-P1-4: printf width capped safely (no OOM/hang)
    assert_eq!(out("printf '%999999999999s' a | wc -c").trim(), "1048576");
    // F-P1-4: read -t huge finite duration must not panic
    assert_eq!(out("printf 'hi\\n' | { read -t 1e300 x; echo \"$x\"; }"), "hi\n");

    // F-P1-4: awk NF / field / recursion caps
    let (_, _, rc) = run_with_err("awk 'BEGIN{NF=1e20}'", &std::env::temp_dir());
    assert_ne!(rc, 0, "awk NF=1e20 must error cleanly");
    let (_, _, rc) = run_with_err("awk 'BEGIN{$1000000000=1}'", &std::env::temp_dir());
    assert_ne!(rc, 0, "awk $1000000000 must error cleanly");
    let (_, _, rc) = run_with_err("awk 'function f(){return f()} BEGIN{f()}'", &std::env::temp_dir());
    assert_ne!(rc, 0, "awk infinite recursion must error cleanly");

    // F-P1-4: jq string mul & huge array setpath limits (clear PATH so built-in jq is always tested)
    let (_, _, rc) = run_with_err(r#"PATH=''; jq -n '"a" * 1e20'"#, &std::env::temp_dir());
    assert_ne!(rc, 0, "jq huge string repeat must error cleanly");
    let (_, _, rc) = run_with_err(r#"PATH=''; jq -n '.[1000000000] = 1'"#, &std::env::temp_dir());
    assert_ne!(rc, 0, "jq huge array index must error cleanly");

    // F-P2-1: jq $ENV and awk ENVIRON see shell-exported vars both standalone and in pipelines
    assert_eq!(out(r#"PATH=''; export AUDIT7_ENV=hello_jq; jq -n -r '$ENV.AUDIT7_ENV'"#), "hello_jq\n");
    assert_eq!(out(r#"PATH=''; export AUDIT7_ENV=pipe_jq; echo '{}' | jq -r '$ENV.AUDIT7_ENV'"#), "pipe_jq\n");
    assert_eq!(out(r#"export AUDIT7_ENV=hello_awk; awk 'BEGIN{print ENVIRON["AUDIT7_ENV"]}'"#), "hello_awk\n");
    assert_eq!(out(r#"export AUDIT7_ENV=pipe_awk; echo x | awk '{print ENVIRON["AUDIT7_ENV"]}'"#), "pipe_awk\n");

    // F-P1-4: deep shell parser nesting returns clean parse error instead of stack overflow
    let deep_parens = format!("{}echo ok{}", "( ".repeat(300), " )".repeat(300));
    assert!(crate::parser::parse_script(&deep_parens).is_err(), "deep subshell nesting must fail cleanly");
    let deep_cmdsub = format!("echo {}ok{}", "$(".repeat(300), ")".repeat(300));
    assert!(crate::parser::parse_script(&deep_cmdsub).is_err(), "deep cmdsub nesting must fail cleanly");
    let deep_brace = format!("{}echo ok;{}", "{ ".repeat(300), " }".repeat(300));
    assert!(crate::parser::parse_script(&deep_brace).is_err(), "deep brace nesting must fail cleanly");

    // F-P2-2: cygpath honors --
    assert_eq!(out("cygpath -u -- -weird"), "-weird\n");

    // F-P2-3: sed -i atomic write & overflow/depth guards
    let td = std::env::temp_dir().join(format!("flash-sh-audit7-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    std::fs::write(td.join("f.txt"), "hello world\n").unwrap();
    let (_, e, rc) = run_with_err("sed -i 's/world/rust/' f.txt", &td);
    assert_eq!(rc, 0, "sed -i failed: {}", e);
    assert_eq!(std::fs::read_to_string(td.join("f.txt")).unwrap(), "hello rust\n");
    let leftovers: Vec<_> = std::fs::read_dir(&td)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".sed-"))
        .collect();
    assert!(leftovers.is_empty(), "sed -i left temp files behind");
    let (o, _, rc) = run_with_err("printf 'aaa\\n' | sed 's/a/b/999999999999999999999'", &td);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "aaa\n");
    let deep_sed = format!("{}p{}", "{".repeat(200), "}".repeat(200));
    let (_, _, rc) = run_with_err(&format!("printf 'x\\n' | sed '{}'", deep_sed), &td);
    assert_ne!(rc, 0, "deep sed block nesting must error cleanly");

    // F-P0-3: process substitution & mktemp work with private CSPRNG temp paths
    assert_eq!(out("cat <(echo procsub_ok)"), "procsub_ok\n");
    let (o, _, rc) = run_with_err("f=$(mktemp -p . tmp.XXXXXX); test -f \"$f\" && echo ok && rm -f \"$f\"", &td);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "ok\n");

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn indirect_expansion_never_runs_code() {
    // `${!x}`: the value of x must name a parameter; it is never parsed or run as shell code.
    // bash 5.2 answers each of these with "invalid variable name" and runs nothing.
    let td = std::env::temp_dir().join(format!("flash-sh-indirect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    let marker = td.join("PWNED");
    let m = marker.to_string_lossy().replace('\\', "/");
    let payloads = [
        format!("a}}$(: > '{m}')${{b"),
        format!("$(: > '{m}')"),
        format!("`: > '{m}'`"),
        format!("foo:-$(: > '{m}')"),
        format!("foo/a/$(: > '{m}')"),
        format!("foo:=$(: > '{m}')"),
        format!("arr[$(: > '{m}')0]"),
        format!("arr[`: > '{m}'`0]"),
        format!("arr[${{z:-$(: > '{m}')}}]"),
        format!("arr[<(: > '{m}')]"),
    ];
    for p in payloads.iter() {
        let src = format!("arr=(a b); foo=bar; x='{}'; echo \"[${{!x}}]\"; echo after", p.replace('\'', "'\\''"));
        let (o, e, rc) = run_with_err(&src, &td);
        assert!(!marker.exists(), "indirect expansion ran code for payload {:?}", p);
        assert_ne!(rc, 0, "payload {:?} must fail", p);
        // `<(...)` is not process substitution inside a subscript: it fails as arithmetic
        if !p.contains("<(") {
            assert!(e.contains("invalid variable name"), "payload {:?}: stderr {:?}", p, e);
        }
        assert!(!String::from_utf8_lossy(&o).contains("after"), "payload {:?} must stop the shell", p);
    }
    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn indirect_expansion_valid_targets() {
    assert_eq!(out("foo=bar; x=foo; echo \"[${!x}]\""), "[bar]\n");
    assert_eq!(out("a=b; b=c; y=a; echo ${!a} ${!y}"), "c b\n");
    assert_eq!(out("arr=(a b c); x='arr[1]'; echo ${!x}"), "b\n");
    assert_eq!(out("arr=(a b c); i=0; x='arr[i+1]'; echo ${!x}"), "b\n");
    assert_eq!(out("arr=(a b c); i=2; x='arr[$i]'; echo ${!x}; x='arr[${i}]'; echo ${!x}"), "c\nc\n");
    assert_eq!(out("arr=(a b c); x='arr[-1]'; echo ${!x}; x='arr[$((0))]'; echo ${!x}"), "c\na\n");
    assert_eq!(out("arr=(a b c); x='arr[@]'; printf '<%s>' \"${!x}\"; echo"), "<a><b><c>\n");
    assert_eq!(out("arr=(a b c); x='arr[*]'; printf '<%s>' \"${!x}\"; echo"), "<a b c>\n");
    assert_eq!(out("declare -A m; m[k]=v; m['a b']=w; k=k; x='m[k]'; echo ${!x}; x='m[a b]'; echo ${!x}; x='m[$k]'; echo ${!x}"), "v\nw\nv\n");
    assert_eq!(out("set -- p1 p2; x=2; echo ${!x}; x='#'; echo ${!x}; x=02; echo ${!x}"), "p2\n2\np2\n");
    assert_eq!(out("set -- p1 p2; x='@'; printf '<%s>' \"${!x}\"; echo"), "<p1><p2>\n");
    assert_eq!(out("x='?'; echo ${!x}"), "0\n");
    assert_eq!(out("echo \"[${!1}]\""), "[]\n");
    assert_eq!(out("set -- foo; foo=bar; echo ${!@}"), "bar\n");
    // the other `${!...}` forms keep their meaning
    assert_eq!(out("foo=1; fob=2; echo ${!fo*}; echo ${!fo@}"), "fob foo\nfob foo\n");
    assert_eq!(out("arr=(a b c); echo ${!arr[@]} ${!arr[*]}"), "0 1 2 0 1 2\n");
    // bash 5.2 errors
    for (src, msg) in [
        ("unset x; echo ${!x}", "x: invalid indirect expansion"),
        ("x=; echo ${!x}", ": invalid variable name"),
        ("x='a b'; echo ${!x}", "a b: invalid variable name"),
        ("x=9abc; echo ${!x}", "9abc: invalid variable name"),
        ("x=foo-bar; echo ${!x}", "foo-bar: invalid variable name"),
        ("x='#foo'; echo ${!x}", "#foo: invalid variable name"),
        ("x='arr[1]x'; echo ${!x}", "arr[1]x: invalid variable name"),
        ("x='arr['; echo ${!x}", "arr[: invalid variable name"),
        ("x='arr[]'; echo ${!x}", "arr[]: invalid variable name"),
    ] {
        let (o, e, rc) = run_with_err(&format!("{}; echo after", src), &std::env::temp_dir());
        assert_eq!(rc, 1, "{}", src);
        assert!(e.contains(msg), "{}: stderr {:?}", src, e);
        assert!(!String::from_utf8_lossy(&o).contains("after"), "{}", src);
    }
}

#[test]
fn indirect_expansion_with_operators() {
    // bash 5.2: `${!x OP}` resolves the indirection first, then applies OP to the parameter it
    // names. Values checked against bash 5.2.37.
    assert_eq!(out("y=hello; x=y; e=; xe=e; xu=zz; echo \"${!x:-d}\" \"${!xe:-d}\" \"[${!xe-d}]\" \"${!xu:-d}\" \"${!xu-d}\""), "hello d [] d d\n");
    assert_eq!(out("y=hello; x=y; xu=zz; echo \"${!x:+alt}\" \"[${!xu:+alt}]\" \"${!x:?no}\""), "alt [] hello\n");
    assert_eq!(out("xu=zz; echo ${!xu:=new}; echo $zz; e=; xe=e; echo ${!xe:=v2}; echo $e; xu=z3; echo ${!xu=v3} $z3"), "new\nnew\nv2\nv2\nv3 v3\n");
    assert_eq!(out("y=hello; x=y; echo ${!x#h} ${!x##*l} ${!x%o} ${!x%%l*}"), "ello o hell he\n");
    assert_eq!(out("y=hello; x=y; echo ${!x/l/L} ${!x//l/L} ${!x/#h/H} ${!x/%o/O} ${!x/l}"), "heLlo heLLo Hello hellO helo\n");
    assert_eq!(out("y=hello; x=y; echo ${!x^} ${!x^^} ${!x~}; y=HELLO; echo ${!x,} ${!x,,}"), "Hello HELLO Hello\nhELLO hello\n");
    assert_eq!(out("y=hello; x=y; echo ${!x@Q} ${!x@U} ${!x@u} ${!x@L} ${!x@A}"), "'hello' HELLO Hello hello y='hello'\n");
    assert_eq!(out("y=hello; x=y; echo ${!x:1} ${!x:1:2} ${!x: -2}"), "ello el lo\n");
    assert_eq!(out("arr=(a1 b2 c3); xa='arr[1]'; xs='arr[@]'; echo ${!xa:-d} ${!xa^} ${!xs/1/X} ${!xs:1}; printf '<%s>' \"${!xs:-d}\"; echo"), "b2 B2 aX b2 c3 b2 c3\n<a1><b2><c3>\n");
    assert_eq!(out("declare -A m=([k]=v); x='m[k]'; echo ${!x^} ${!x:-d}; x='m[q]'; echo ${!x:-dq}"), "V v\ndq\n");
    assert_eq!(out("set -- y; y=hello; echo ${!1:-d} ${!1^^}; set --; echo ${!1:-d} \"[${!1:+d}]\""), "hello HELLO\nd []\n");
    assert_eq!(out("set -- a b; x=@; echo ${!x^}; x='#'; echo ${!x:-d}"), "A B\n2\n");
    // OP's own words are expanded normally (not read-only) and only when needed
    assert_eq!(out("xu=zz; n=0; echo ${!xu:-$((n++))}; echo n=$n; y=1; x=y; echo ${!x:-$((n++))}; echo n=$n"), "0\nn=1\n1\nn=1\n");
    assert_eq!(out("y=hello; x=y; echo \"${!x:+\"q w\"}\"; u=zz; echo ${!u:-$(echo dflt)}"), "q w\ndflt\n");
    // a nameref: OP applies to the name it points at
    assert_eq!(out("declare -n r=y; y=hello; echo ${!r^^} ${!r:+a} ${!r@Q} ${!r:-d}"), "Y a 'y' y\n");
    // set -u: the default family is exempt; the rest report the indirect expansion itself
    assert_eq!(out("set -u; xu=zz; echo ${!xu:-ok} \"[${!xu:+a}]\""), "ok []\n");
    for (src, msg) in [
        ("set -u; x=zz; echo ${!x^}", "!x: unbound variable"),
        ("set -u; x=zz; echo ${!x@Q}", "!x: unbound variable"),
        ("set -u; x=zz; echo ${!x#a}", "!x: unbound variable"),
        ("set -u; x=zz; echo ${!x:1}", "!x: unbound variable"),
        ("xu=zz; echo ${!xu:?msg}", "!xu: msg"),
        ("x=zz; zz=; echo ${!x:?}", "!x: parameter null or not set"),
        ("unset q; echo ${!q:-d}", "q: invalid indirect expansion"),
        ("p=; echo ${!p:-d}", ": invalid variable name"),
        ("arr=(a b); xa='arr[5]'; echo ${!xa:=v}", "arr[5]: invalid variable name"),
        ("arr=(a b); echo ${!arr[@]:-d}", "a b: invalid variable name"),
    ] {
        let (o, e, rc) = run_with_err(&format!("{}; echo after", src), &std::env::temp_dir());
        assert_ne!(rc, 0, "{}", src);
        assert!(e.contains(msg), "{}: stderr {:?}", src, e);
        assert!(!String::from_utf8_lossy(&o).contains("after"), "{}", src);
    }
    // still a bad substitution, as in bash
    let (_, e, rc) = run_with_err("y=1; x=y; echo ${#!x}", &std::env::temp_dir());
    assert_ne!(rc, 0);
    assert!(e.contains("bad substitution"), "{:?}", e);
}

#[test]
fn indirect_expansion_with_operators_never_runs_code() {
    // the name check of `${!x}` applies before any operator; a bad target is an error for every
    // operator and nothing in it runs; the target's subscript stays read-only
    let td = std::env::temp_dir().join(format!("flash-sh-indirect-op-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    let marker = td.join("PWNED");
    let m = marker.to_string_lossy().replace('\\', "/");
    let payloads = [
        format!("a}}$(: > '{m}')${{b"),
        format!("$(: > '{m}')"),
        format!("`: > '{m}'`"),
        format!("foo:-$(: > '{m}')"),
        format!("arr[$(: > '{m}')0]"),
        format!("arr[${{z:-$(: > '{m}')}}]"),
    ];
    let ops = [":-d", "-d", ":=d", "=d", ":+d", "+d", ":?m", "?m", "#a", "##a", "%a", "%%a", "/a/b", "//a/b", "^", "^^", ",", ",,", "~", "@Q", "@U", "@A", "@P", "@E", ":1", ":0:1"];
    for p in payloads.iter() {
        for op in ops.iter() {
            let src = format!("arr=(a b); foo=bar; x='{}'; echo \"[${{!x{}}}]\"; echo after", p.replace('\'', "'\\''"), op);
            let (o, _e, rc) = run_with_err(&src, &td);
            assert!(!marker.exists(), "indirect expansion ran code for payload {:?} op {:?}", p, op);
            assert_ne!(rc, 0, "payload {:?} op {:?} must fail", p, op);
            assert!(!String::from_utf8_lossy(&o).contains("after"), "payload {:?} op {:?} must stop the shell", p, op);
        }
    }
    for (setup, var) in [("n=0; x='a[n++]'", "n"), ("x='a[PATH=0]'", "PATH"), ("i='q=1'; x='a[i]'", "q")] {
        for op in [":-d", "^", "#x", "@Q", ":0"] {
            let src = format!("a=(1 2); {}; : \"${{!x{}}}\"; echo \"after ${}\"", setup, op, var);
            let (o, _e, rc) = run_with_err(&src, &td);
            assert_ne!(rc, 0, "{} {}", setup, op);
            assert!(!String::from_utf8_lossy(&o).contains("after"), "{} {}", setup, op);
        }
    }
    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn indirect_expansion_on_nameref_gives_target_name() {
    // bash 5.2: `${!ref}` on a nameref is the name it points at (end of a chain), not a value
    assert_eq!(out("v=hello; declare -n r=v; echo \"${!r}\""), "v\n");
    assert_eq!(out("f(){ local -n r=$1; echo \"${!r}\"; }; v=1; f v"), "v\n");
    assert_eq!(out("v=1; declare -n r=v; declare -n s=r; echo \"${!s}\""), "v\n");
    assert_eq!(out("declare -n r=nosuch; echo \"[${!r}]\""), "[nosuch]\n");
    assert_eq!(out("declare -n r='a[1]'; a=(x y); echo \"${!r}\""), "a[1]\n");
    // the name is printed, never resolved further or run
    let td = std::env::temp_dir().join(format!("flsh-nref-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&td);
    let (o, _, rc) = run_with_err("x='a[$(: > PW)]'; declare -n r=x; echo \"${!r}\"", &td);
    assert_eq!((String::from_utf8_lossy(&o).to_string(), rc), ("x\n".to_string(), 0));
    assert!(!td.join("PW").exists());
    let _ = std::fs::remove_dir_all(&td);
    // a nameref without a target stays bash's error
    let (_, e, rc) = run_with_err("declare -n r; echo \"${!r}\"", &std::env::temp_dir());
    assert_eq!(rc, 1);
    assert!(e.contains("r: invalid indirect expansion"), "{:?}", e);
}

#[test]
fn indirect_expansion_nounset() {
    // bash: an unset indirect target under `set -u` is "!NAME: unbound variable", fatal
    for (src, msg) in [
        ("set -u; echo \"[${!1}]\"", "!1: unbound variable"),
        ("set -u; echo \"[${!@}]\"", "!@: unbound variable"),
        ("set -u; echo \"[${!*}]\"", "!*: unbound variable"),
        ("set -u; x=nosuch; echo \"[${!x}]\"", "!x: unbound variable"),
        ("set -u; x=3; echo \"[${!x}]\"", "!x: unbound variable"),
        ("set -u; a=(1); x='a[5]'; echo \"[${!x}]\"", "!x: unbound variable"),
    ] {
        let (o, e, rc) = run_with_err(&format!("{}; echo after", src), &std::env::temp_dir());
        assert_ne!(rc, 0, "{}", src);
        assert!(e.contains(msg), "{}: stderr {:?}", src, e);
        assert!(!String::from_utf8_lossy(&o).contains("after"), "{}", src);
    }
    // set, or not under -u: unchanged
    assert_eq!(out("set -u; set -- v; v=ok; echo \"${!1} ${!@}\""), "ok ok\n");
    assert_eq!(out("set -u; x='a[@]'; echo \"[${!x}]\"; x=y; y=; echo \"[${!x}]\""), "[]\n[]\n");
    assert_eq!(out("echo \"[${!1}][${!@}]\""), "[][]\n");
}

#[test]
fn indirect_subscript_is_read_only() {
    // stricter than bash: a `${!x}` target's subscript may not assign anything, also through
    // a variable's value; the expansion fails and nothing is written
    for (setup, var) in [
        ("x='a[PATH=0]'", "PATH"),
        ("n=0; x='a[n++]'", "n"),
        ("n=0; x='a[++n]'", "n"),
        ("n=1; x='a[n--]'", "n"),
        ("n=1; x='a[n+=1]'", "n"),
        ("n=1; x='a[n<<=1]'", "n"),
        ("i='PATH=7'; x='a[i]'", "PATH"),
        ("i=k; k='q=1'; x='a[i]'", "q"),
        ("i='a[q=1]'; x='a[i]'", "q"),
        ("x='a[$((q=1))]'", "q"),
        ("x='a[${a[q=1]}]'", "q"),
        ("declare -A h; x='h[$((q=1))]'", "q"),
    ] {
        let src = format!("a=(1 2); {}; : \"${{!x}}\"; echo after", setup);
        let (o, e, rc) = run_with_err(&src, &std::env::temp_dir());
        assert_eq!(rc, 1, "{}", setup);
        assert!(e.contains(crate::arith::RO_MSG), "{}: stderr {:?}", setup, e);
        assert!(!String::from_utf8_lossy(&o).contains("after"), "{}", setup);
        // the EXIT trap still runs after the fatal error: the variable must be unchanged
        let check = format!(
            "a=(1 2); {s}; before=\"${{{v}-unset}}\"; trap '[ \"${{{v}-unset}}\" = \"$before\" ] && echo same' EXIT; : \"${{!x}}\"",
            s = setup,
            v = var
        );
        assert_eq!(out(&check), "same\n", "{} changed {}", setup, var);
    }
    // reading is unaffected, comparisons included
    assert_eq!(out("a=(1 2); i=1; x='a[i==1]'; echo ${!x}; x='a[i<=1]'; echo ${!x}; x='a[i!=1]'; echo ${!x}"), "2\n2\n1\n");
    assert_eq!(out("a=(1 2); i=k; k=1; x='a[i]'; echo ${!x}"), "2\n");
    // a subscript written in the script itself may still assign (bash semantics)
    assert_eq!(out("a=(1 2); n=0; x=a; echo \"${!x[n++]}\" n=$n; echo \"${a[n++]}\" n=$n"), "1 n=1\n2 n=2\n");
}

#[test]
fn bad_subscript_never_falls_back_to_default_index() {
    let tmp = std::env::temp_dir();
    // arithmetic errors end the script like bash (status 1) and change nothing
    for src in [
        "a=(1 2 3); unset 'a[1+]'",
        "a=(1 2 3); printf -v 'a[1+]' x",
        "a=(1 2 3); read 'a[1+]' <<< x",
        "a=(1 2 3); [[ -v 'a[1+]' ]]",
        "a=(1 2 3); test -v 'a[1+]'",
        "a=(1 2 3); [ -v 'a[)]' ]",
    ] {
        let (o, e, rc) = run_with_err(&format!("{}; echo after", src), &tmp);
        assert_eq!(rc, 1, "{}", src);
        assert!(e.contains("syntax error"), "{}: {:?}", src, e);
        assert!(!String::from_utf8_lossy(&o).contains("after"), "{}", src);
    }
    // a subscript that would run a command is refused: status 1, nothing written or removed
    for src in ["unset 'a[$(echo 1)]'", "printf -v 'a[$(echo 1)]' x", "read 'a[$(echo 1)]' <<< x", "printf -v 'a[`echo 1`]' x"] {
        let (o, e, _) = run_with_err(&format!("a=(1 2 3); {}; echo \"rc=$? ${{a[*]}}\"", src), &tmp);
        assert_eq!(String::from_utf8_lossy(&o), "rc=1 1 2 3\n", "{}", src);
        assert!(e.contains("bad array subscript"), "{}: {:?}", src, e);
    }
    // bash 5.2 results
    for (src, want) in [
        ("a=(1 2 3); unset 'a[-9]'; echo \"rc=$? ${a[*]}\"", "rc=1 1 2 3\n"),
        ("a=(1 2 3); unset 'a[]'; echo \"rc=$? ${a[*]}\"", "rc=0 1 2 3\n"),
        ("a=(1 2 3); unset 'a[@]'; echo \"${#a[@]}\"", "0\n"),
        ("a=(1 2 3); i=2; unset 'a[$i]'; echo \"${a[*]}\"", "1 2\n"),
        ("a=(1 2 3); unset 'a[-1]'; echo \"${a[*]}\"", "1 2\n"),
        ("s=x; unset 's[0]'; echo \"[${s-unset}]\"", "[unset]\n"),
        ("unset 'nosuch[1+]'; echo rc=$?", "rc=0\n"),
        ("declare -A h=([k]=1 [j]=2); unset 'h[k]'; echo ${!h[@]}", "j\n"),
        ("a=(1 2 3); printf -v 'a[-9]' x; echo \"rc=$? ${a[*]}\"", "rc=1 1 2 3\n"),
        ("a=(1 2 3); printf -v 'a[@]' x; echo \"rc=$? ${a[*]}\"", "rc=1 1 2 3\n"),
        ("a=(1 2 3); printf -v 'a[]' x; echo \"rc=$? ${a[*]}\"", "rc=2 1 2 3\n"),
        ("printf -v 1x v; echo rc=$?", "rc=2\n"),
        ("a=(1 2 3); i=2; printf -v 'a[$i]' v; printf -v 'a[i=0]' w; echo \"${a[*]} i=$i\"", "w 2 v i=0\n"),
        ("declare -A h; k=z; printf -v 'h[$k]' v; echo ${!h[@]}=${h[z]}", "z=v\n"),
        ("a=(1 2 3); read 'a[1]' 'a[-1]' <<< 'x y'; echo \"rc=$? ${a[*]}\"", "rc=0 1 x y\n"),
        ("a=(1 2 3); read 'a[-9]' <<< x; echo \"rc=$? ${a[*]}\"", "rc=1 1 2 3\n"),
        ("a=(1 2 3); read 'a[@]' <<< x; echo \"rc=$? ${a[*]}\"", "rc=1 1 2 3\n"),
        ("read 'a[]' <<< x; echo rc=$?", "rc=1\n"),
        ("read 1x <<< x; echo rc=$?", "rc=1\n"),
        ("read -a 'a[1]' <<< x; echo rc=$?", "rc=1\n"),
        ("mapfile -t 'a[1]' <<< x; echo rc=$?", "rc=1\n"),
        ("getopts a 'a[1]' -a; echo rc=$?", "rc=1\n"),
        ("declare -A h; read 'h[a b]' <<< v; echo \"${h[a b]}\"", "v\n"),
        ("a=(1 2 3); [[ -v 'a[1+1]' ]]; echo $?; [[ -v 'a[-1]' ]]; echo $?; [[ -v 'a[5]' ]]; echo $?", "0\n0\n1\n"),
        ("a=(1 2 3); [[ -v 'a[-9]' ]]; echo $?", "1\n"),
        ("a=(1 2 3); [[ -v 'a[@]' ]]; echo $?; b=(); [[ -v 'b[@]' ]]; echo $?", "0\n1\n"),
        ("a=(1 2 3); test -v 'a[-1]' -a -v 'a[0]'; echo $?; [ -v 'a[5]' ]; echo $?", "0\n1\n"),
        ("s=x; [[ -v 's[0]' ]]; echo $?; [[ -v 's[-1]' ]]; echo $?", "0\n1\n"),
        ("a=(1); declare 'a[-9]=x'; echo \"rc=$? ${a[*]}\"", "rc=1 1\n"),
        ("a=(1 2); a+=([-1]=x [5]=y z); echo \"${a[*]} ${!a[*]}\"", "1 x y z 0 1 5 6\n"),
        ("a=([-1]=x b); echo \"rc=$? ${a[*]}\"", "rc=0 b\n"),
    ] {
        assert_eq!(out(src), want, "{}", src);
    }
    // `a[-9]=x` is fatal like bash
    let (o, e, rc) = run_with_err("a=(1); a[-9]=x; echo after", &tmp);
    assert_eq!(rc, 1);
    assert!(e.contains("a[-9]: bad array subscript"), "{:?}", e);
    assert!(!String::from_utf8_lossy(&o).contains("after"));
}

#[test]
fn upstream_and_downstream_compat_regressions() {
    let td = std::env::temp_dir().join(format!("flash-sh-compat-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();

    // FB-01: CRLF scripts, line continuations, conditionals, heredocs
    assert_eq!(out("if true\r\nthen\r\necho ok\r\nfi\r\n"), "ok\n");
    assert_eq!(out("x=1\r\ny=2\r\necho \"$x:$y\"\r\n"), "1:2\n");
    assert_eq!(out("echo a \\\r\nb\r\n"), "a b\n");
    assert_eq!(out("[[ a == a ]] && echo yes\r\n"), "yes\n");
    assert_eq!(out("cat <<EOF\r\nhello\r\nworld\r\nEOF\r\n"), "hello\nworld\n");
    // LF heredoc preserves intentional \r on body lines
    let (o, _, rc) = run_with_err("cat <<EOF\nhello\r\nEOF\n", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, b"hello\r\n");

    // FB-02 & FB-16: raw byte escapes (\xHH, \NNN, $'...', %b, \c, %c, \uXXXX)
    let (o, _, rc) = run_with_err(r"printf '\xff\x00\xfe'", &td);
    assert_eq!((rc, o), (0, vec![0xff, 0x00, 0xfe]));
    let (o, _, rc) = run_with_err(r"printf '\377'", &td);
    assert_eq!((rc, o), (0, vec![0xff]));
    let (o, _, rc) = run_with_err(r"echo -en '\xff\xfe'", &td);
    assert_eq!((rc, o), (0, vec![0xff, 0xfe]));
    let (o, _, rc) = run_with_err(r"printf '%s' $'\xff\xfe'", &td);
    assert_eq!((rc, o), (0, vec![0xff, 0xfe]));
    let (o, _, rc) = run_with_err(r"printf '\u4e2d'", &td);
    assert_eq!((rc, o), (0, "中".as_bytes().to_vec()));
    assert_eq!(out(r"printf 'a\cb'"), "a\\cb");
    assert_eq!(out(r"printf '%b' 'a\cb'"), "a");

    // FB-10: printf %q quotes control chars with $'...'
    let q = out(r"printf '%q' $'a\tb'");
    assert!(q.contains("$'"), "expected $'...' quoting, got {:?}", q);
    assert_eq!(out(&format!("eval \"v={}\"; printf '%s' \"$v\"", q)), "a\tb");

    // FB-08: umask & ulimit (including subshell isolation)
    assert_eq!(out("umask 077; umask; umask -S; umask -p"), "0077\nu=rwx,g=,o=\numask 0077\n");
    assert_eq!(out("umask 022; ( umask 077; umask ); umask"), "0077\n0022\n");
    #[cfg(unix)]
    {
        let u = out("ulimit -n");
        let ut = u.trim();
        assert!(
            ut == "unlimited" || ut.parse::<u64>().is_ok(),
            "unexpected ulimit -n output: {:?}",
            u
        );
        let (_, _, rc) = run_with_err("ulimit -z", &td);
        assert_eq!(rc, 2);
        let (_, _, rc) = run_with_err("ulimit -n bad", &td);
        assert_ne!(rc, 0);
    }
    #[cfg(not(unix))]
    {
        assert_eq!(out("ulimit -n"), "unlimited\n");
        let (_, _, rc) = run_with_err("ulimit -n 1024", &td);
        assert_ne!(rc, 0);
    }

    // FB-11: export -f stays silent on success and errors on missing function
    let (o, _, rc) = run_with_err("myfn() { echo hi; }; export -f myfn", &td);
    assert_eq!((rc, o), (0, Vec::new()));
    let (_, _, rc) = run_with_err("export -f no_such_fn", &td);
    assert_ne!(rc, 0);

    // FB-14: set -o, shopt -p, set -E (errtrace)
    let so = out("set -o");
    assert!(so.contains("errtrace") && so.contains("pipefail") && so.contains("errexit"), "{}", so);
    let sp = out("shopt -p");
    assert!(sp.contains("shopt -u globstar") && sp.contains("shopt -u nullglob"), "{}", sp);
    assert_eq!(out("trap 'echo ERR' ERR; f() { false; echo inside; }; f"), "inside\n");
    assert_eq!(out("set -E; trap 'echo ERR' ERR; f() { false; echo inside; }; f"), "ERR\ninside\n");

    // FB-18: globstar **/ does not emit "/"
    std::fs::create_dir_all(td.join("gs/sub")).unwrap();
    let (o, _, rc) = run_with_err("shopt -s globstar; printf '%s\\n' **/", &td);
    assert_eq!(rc, 0);
    let gs_lines: Vec<&str> = std::str::from_utf8(&o).unwrap().lines().collect();
    assert!(!gs_lines.contains(&"/"), "globstar **/ must not emit '/': {:?}", gs_lines);
    assert!(gs_lines.contains(&"gs/") && gs_lines.contains(&"gs/sub/"), "{:?}", gs_lines);

    // P2: select parse error & exec <builtin>
    let (_, e, rc) = run_with_err("select x in a b; do echo $x; done", &td);
    assert_ne!(rc, 0);
    assert!(e.contains("select"), "{:?}", e);
    assert_eq!(out("exec echo from_exec; echo never"), "from_exec\n");

    // FB-04: grep non-UTF-8 fallback + Unicode preservation
    assert_eq!(out("printf 'Café\\n' | grep -i 'café'"), "Café\n");
    let (o, _, rc) = run_with_err(r"printf '\xfffoo\n\xfe\n' | grep '.*foo'", &td);
    assert_eq!((rc, o), (0, b"\xfffoo\n".to_vec()));

    // FB-19: wc -m honors LC_ALL=C and compact width on wc < file
    assert_eq!(out("printf 'héllo' | LC_ALL=C wc -m"), "6\n");
    assert_eq!(out("printf 'héllo' | LC_ALL=C.UTF-8 wc -m"), "5\n");
    assert_eq!(out("export LC_ALL=C; printf '中' | wc -m"), "3\n");
    std::fs::write(td.join("wc_in.txt"), "a b\nc\n").unwrap();
    let (o, _, rc) = run_with_err("wc < wc_in.txt", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, "2 3 6\n".to_string()));

    // FB-03 & downstream find: unsupported predicates must fail (never True), -ok respects stdin EOF, -printf validates
    std::fs::create_dir_all(td.join("fdir/sub")).unwrap();
    std::fs::write(td.join("fdir/keep.txt"), "hi").unwrap();
    std::fs::write(td.join("fdir/sub/inner.txt"), "yo").unwrap();
    for pred in [
        "-perm 644", "-user root", "-group root", "-uid 0", "-gid 0",
        "-links 1", "-inum 1", "-fstype ext4", "-readable", "-writable",
        "-executable", "-ls", "-fprint out.txt",
    ] {
        let (_, _, rc) = run_with_err(&format!("find fdir {} -delete", pred), &td);
        assert_ne!(rc, 0, "find {} must fail instead of acting as True", pred);
        assert!(td.join("fdir/keep.txt").exists(), "find {} -delete must not delete files!", pred);
    }
    // find -xdev / -mount works cleanly on single filesystem
    let (o, _, rc) = run_with_err("find fdir -xdev -type f", &td);
    assert_eq!(rc, 0);
    let xdev_out = String::from_utf8_lossy(&o);
    assert!(xdev_out.contains("fdir/keep.txt") && xdev_out.contains("fdir/sub/inner.txt"), "{}", xdev_out);
    // Test find -ok with EOF stdin directly via run_inproc (in cargo test current_exe is the test harness,
    // so subprocess-spawning applets like find -exec/-ok and xargs are verified against flash-sh.exe).
    {
        let devnull = std::fs::File::open(if cfg!(windows) { "NUL" } else { "/dev/null" }).unwrap();
        let out_path = td.join("find_ok_out.txt");
        let err_path = td.join("find_ok_err.txt");
        let out_f = std::fs::File::create(&out_path).unwrap();
        let err_f = std::fs::File::create(&err_path).unwrap();
        let mut io = crate::shell::Io::default();
        io.fds[0] = Some(std::sync::Arc::new(devnull));
        io.fds[1] = Some(std::sync::Arc::new(out_f));
        io.fds[2] = Some(std::sync::Arc::new(err_f));
        let rc = crate::applets::find::run_inproc_with_locale(
            vec!["fdir".into(), "-name".into(), "keep.txt".into(), "-ok".into(), "echo".into(), "RAN".into(), "{}".into(), ";".into()],
            &io,
            td.clone(),
            false,
        );
        drop(io);
        assert_eq!(rc, 0);
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "");
    }
    let (_, _, rc) = run_with_err("find fdir -printf '%m\\n'", &td);
    assert_ne!(rc, 0, "unsupported find -printf %m must fail");
    std::fs::write(td.join("fdir/fivek.bin"), vec![b'x'; 5000]).unwrap();
    let (o, _, rc) = run_with_err("find fdir -name fivek.bin -printf '%k|%f\\n'", &td);
    assert_eq!(rc, 0);
    let fivek_s = String::from_utf8_lossy(&o);
    let kb_val: u64 = fivek_s.split('|').next().unwrap_or("0").parse().unwrap_or(0);
    assert!(kb_val >= 8 && fivek_s.ends_with("|fivek.bin\n"), "expected >= 8 allocated KiB for 5000B file, got {:?}", fivek_s);

    // Downstream unknown-option rejection for all 10 applets + printenv
    for cmd in [
        "od -Y < /dev/null", "od --zzz-bogus < /dev/null",
        "mktemp -Y", "mktemp --zzz-bogus",
        "cygpath -Y foo", "cygpath --zzz-bogus foo",
        "yes -Y", "yes --zzz-bogus",
        "comm --zzz-bogus wc_in.txt wc_in.txt",
        "nl --zzz-bogus wc_in.txt",
        "fold --zzz-bogus wc_in.txt",
        "basename --zzz-bogus a/b",
        "realpath --zzz-bogus wc_in.txt",
        "du --zzz-bogus fdir",
        "du --max-depth=bad fdir",
    ] {
        let (_, _, rc) = run_with_err(cmd, &td);
        assert_ne!(rc, 0, "{} must fail on invalid option", cmd);
    }
    // realpath -L and --relative-base work cleanly
    let (o, _, rc) = run_with_err("realpath -L wc_in.txt", &td);
    assert_eq!(rc, 0);
    assert!(String::from_utf8_lossy(&o).trim().ends_with("/wc_in.txt"));
    let (o, _, rc) = run_with_err("realpath --relative-base=. wc_in.txt", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, "wc_in.txt\n".to_string()));
    // du --inodes counts files + directories (fdir, sub, keep.txt, inner.txt, fivek.bin = 5)
    let (o, _, rc) = run_with_err("du -s --inodes fdir", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, "5\tfdir\n".to_string()));
    let (_, _, rc) = run_with_err("printenv -Y", &td);
    assert_eq!(rc, 2);
    let (_, _, rc) = run_with_err("printenv --zzz-bogus", &td);
    assert_eq!(rc, 2);

    // Downstream rm/cp/mv interactive (POSIX/GNU 9.7 rc=1 on declined cp/mv/ln -i) & --update=none/none-fail,
    // rm --one-file-system, touch -h, mkdir -pv, ln -v, ls strict
    std::fs::write(td.join("rm_me.txt"), "stay").unwrap();
    let (_, _, rc) = run_with_err("rm -i rm_me.txt < /dev/null", &td);
    assert_eq!(rc, 0);
    assert!(td.join("rm_me.txt").exists(), "rm -i with EOF stdin must keep file");
    let (_, _, rc) = run_with_err("rm -i rm_me.txt <<< y", &td);
    assert_eq!(rc, 0);
    assert!(!td.join("rm_me.txt").exists(), "rm -i with y must delete file");
    std::fs::create_dir_all(td.join("onefs/a")).unwrap();
    std::fs::write(td.join("onefs/a/f"), "x").unwrap();
    let (_, _, rc) = run_with_err("rm -r --one-file-system onefs", &td);
    assert_eq!(rc, 0);
    assert!(!td.join("onefs").exists());
    std::fs::write(td.join("old.txt"), "OLD").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(td.join("new.txt"), "NEW").unwrap();
    let (_, _, rc) = run_with_err("cp --update=none new.txt old.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("cp --update=none-fail new.txt old.txt", &td);
    assert_eq!(rc, 1);
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("cp -i new.txt old.txt < /dev/null", &td);
    assert_eq!(rc, 1, "cp -i declined must exit 1 per POSIX / GNU coreutils 9.7");
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("mv --update=none new.txt old.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("mv --update=none-fail new.txt old.txt", &td);
    assert_eq!(rc, 1);
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("mv -i new.txt old.txt < /dev/null", &td);
    assert_eq!(rc, 1, "mv -i declined must exit 1 per POSIX / GNU coreutils 9.7");
    assert_eq!(std::fs::read_to_string(td.join("old.txt")).unwrap(), "OLD");
    let (_, _, rc) = run_with_err("ln -i new.txt old.txt < /dev/null", &td);
    assert_eq!(rc, 1, "ln -i declined must exit 1 per GNU coreutils 9.7");
    let (_, _, rc) = run_with_err("touch -h old.txt", &td);
    assert_eq!(rc, 0);
    let (_, _, rc) = run_with_err("touch -h no_such_touch_h.txt", &td);
    assert_ne!(rc, 0);
    assert!(!td.join("no_such_touch_h.txt").exists());
    let (o, _, rc) = run_with_err("mkdir -pv mpv/a/b", &td);
    assert_eq!(rc, 0);
    assert_eq!(
        String::from_utf8_lossy(&o),
        "mkdir: created directory 'mpv'\nmkdir: created directory 'mpv/a'\nmkdir: created directory 'mpv/a/b'\n"
    );
    let (o, _, rc) = run_with_err("ln -v old.txt old_hard.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(String::from_utf8_lossy(&o), "'old_hard.txt' => 'old.txt'\n");
    let (_, _, rc) = run_with_err("ls --time-style=iso fdir", &td);
    assert_eq!(rc, 2);
    let (_, _, rc) = run_with_err("ls -i fdir", &td);
    assert_eq!(rc, 2);

    // v1.0.2 (87cf3e6) protections must remain intact alongside compat fixes
    std::fs::create_dir_all(td.join("keepdir/sub")).unwrap();
    std::fs::write(td.join("keepdir/sub/x"), "safe").unwrap();
    let (_, _, rc) = run_with_err("cd keepdir && rm -rf .", &td);
    assert_ne!(rc, 0);
    assert!(td.join("keepdir/sub/x").exists(), "rm -rf . must refuse and preserve files");
    std::fs::create_dir_all(td.join("selfcp")).unwrap();
    let (_, e, rc) = run_with_err("cp -r selfcp selfcp/sub", &td);
    assert_ne!(rc, 0);
    assert!(e.contains("into itself"), "{:?}", e);
    assert_eq!(out("x=$(echo hi > >(cat)); echo \"[$x]\""), "[hi]\n");
    assert_eq!(out("x=$(echo y >/dev/stdout); echo \"[$x]\""), "[y]\n");

    // Downstream grep (-I, -b, -u, -U, --color=always, numeric validation), diff (--strip-trailing-cr, -N, -B, binary)
    std::fs::write(td.join("bin1.dat"), b"abc\x00\x01binary\n").unwrap();
    std::fs::write(td.join("bin2.dat"), b"abd\x00\x01binary\n").unwrap();
    let (_, _, rc) = run_with_err("grep -I binary bin1.dat", &td);
    assert_eq!(rc, 1);
    let (_, _, rc) = run_with_err("grep --binary-files=without-match binary bin1.dat", &td);
    assert_eq!(rc, 1);
    let (o, _, rc) = run_with_err("printf 'a\\n' | grep -u a", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, "a\n".to_string()));
    let (_, _, rc) = run_with_err("printf 'a\\r\\n' | grep -U '^a$'", &td);
    assert_eq!(rc, 1, "grep -U must not strip trailing CR");
    let (_, _, rc) = run_with_err("grep -A bad a wc_in.txt", &td);
    assert_eq!(rc, 2);
    let (_, _, rc) = run_with_err("grep -m bad a wc_in.txt", &td);
    assert_eq!(rc, 2);
    assert_eq!(out("printf 'aa\\nbb\\n' | grep -b bb"), "3:bb\n");
    let (o, _, rc) = run_with_err("printf 'hello\\n' | grep --color=always ell", &td);
    assert_eq!(rc, 0);
    assert!(String::from_utf8_lossy(&o).contains("\x1b[01;31m"));

    std::fs::write(td.join("crlf.txt"), b"a\r\nb\r\n").unwrap();
    std::fs::write(td.join("lf.txt"), b"a\nb\n").unwrap();
    let (_, _, rc) = run_with_err("diff --strip-trailing-cr crlf.txt lf.txt", &td);
    assert_eq!(rc, 0);
    let (o, _, rc) = run_with_err("diff -uN lf.txt missing_file.txt", &td);
    assert_eq!(rc, 1);
    assert!(String::from_utf8_lossy(&o).contains("-a\n-b\n"));
    std::fs::write(td.join("b1.txt"), b"a\nb\n").unwrap();
    std::fs::write(td.join("b2.txt"), b"a\n\n\nb\n").unwrap();
    let (o, _, rc) = run_with_err("diff -B b1.txt b2.txt", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, String::new()));
    let (o, _, rc) = run_with_err("diff bin1.dat bin2.dat", &td);
    assert_eq!(rc, 1);
    assert_eq!(String::from_utf8_lossy(&o), "Binary files bin1.dat and bin2.dat differ\n");
    let (_, _, rc) = run_with_err("diff -U bad lf.txt crlf.txt", &td);
    assert_eq!(rc, 2);

    // Downstream sort (-i, -m, -g hex), xargs (-E, -n bad), sums (--strict, --ignore-missing, -w),
    // date (-Iseconds, -Ibad), comm (--check-order), join (-o auto, -o bad, -1 bad), fold/nl/od numeric validation
    assert_eq!(out("printf -- '-1\\n0x10\\n2.5\\n1e3\\n' | sort -g"), "-1\n2.5\n0x10\n1e3\n");
    let (o, _, rc) = run_with_err("printf 'a\\n\\001z\\n' | sort -i", &td);
    assert_eq!((rc, o), (0, b"a\n\x01z\n".to_vec()));
    assert_eq!(out("printf '3\\n1\\n2\\n' | sort -m"), "3\n1\n2\n");
    assert_eq!(out("date -u -d @0 -Iseconds"), "1970-01-01T00:00:00+00:00\n");
    let (_, _, rc) = run_with_err("date -Ibogus", &td);
    assert_ne!(rc, 0);

    std::fs::write(td.join("s1.txt"), "hello\n").unwrap();
    let (h, _, rc) = run_with_err("sha256sum s1.txt", &td);
    assert_eq!(rc, 0);
    let h_str = String::from_utf8_lossy(&h).to_string();
    std::fs::write(td.join("chk.sha"), format!("{}bad line here\n", h_str)).unwrap();
    let (_, e, rc) = run_with_err("sha256sum -c --strict -w chk.sha", &td);
    assert_eq!(rc, 1);
    assert!(e.contains("chk.sha: 2: improperly formatted"), "{:?}", e);
    std::fs::write(td.join("chk2.sha"), format!("{}{}  absent.txt\n", h_str, "0".repeat(64))).unwrap();
    let (_, _, rc) = run_with_err("sha256sum -c --ignore-missing chk2.sha", &td);
    assert_eq!(rc, 0);

    std::fs::write(td.join("u1.txt"), "b\na\n").unwrap();
    std::fs::write(td.join("u2.txt"), "a\nb\n").unwrap();
    let (_, e, rc) = run_with_err("comm --check-order u1.txt u2.txt", &td);
    assert_eq!(rc, 1);
    assert!(e.contains("not in sorted order"), "{:?}", e);

    std::fs::write(td.join("j1.txt"), "1,x\n2,y\n3,z\n").unwrap();
    std::fs::write(td.join("j2.txt"), "1,X\n3,Z\n").unwrap();
    let (o, _, rc) = run_with_err("join -t, -a1 -e NA -o auto j1.txt j2.txt", &td);
    assert_eq!((rc, String::from_utf8_lossy(&o).to_string()), (0, "1,x,X\n2,y,NA\n3,z,Z\n".to_string()));
    let (_, _, rc) = run_with_err("join -o bogus j1.txt j2.txt", &td);
    assert_ne!(rc, 0);
    let (_, _, rc) = run_with_err("join -1 bad j1.txt j2.txt", &td);
    assert_ne!(rc, 0);
    let (_, _, rc) = run_with_err("fold -w bad wc_in.txt", &td);
    assert_ne!(rc, 0);
    let (_, _, rc) = run_with_err("nl -w bad wc_in.txt", &td);
    assert_ne!(rc, 0);
    let (_, _, rc) = run_with_err("od -N bad wc_in.txt", &td);
    assert_ne!(rc, 0);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn output_process_substitution_runs_when_its_writer_is_done() {
    // 1.0.2 ran every `>(cmd)` only when flash-sh exited, still holding the Io it was expanded
    // in: a command substitution or a pipeline reading that output waited for ever
    for (src, want) in [
        ("x=$(echo hi > >(cat)); echo \"[$x]\"", "[hi]\n"),
        ("echo x | { echo y > >(cat); } | { read a; echo \"got $a\"; }", "got y\n"),
        ("f() { echo abc > >(while read l; do echo \"in:$l\"; done); }; f; echo after", "in:abc\nafter\n"),
        ("x=$(exec > >(while read l; do echo \"<$l>\"; done); echo inner); echo \"[$x]\"", "[<inner>]\n"),
        ("x=$( (exec > >(while read l; do echo \"<$l>\"; done); echo sub) ); echo \"[$x]\"", "[<sub>]\n"),
    ] {
        assert_eq!(out(src), want, "{}", src);
    }
}

#[test]
fn dev_std_redirections_follow_current_descriptors() {
    for (src, want) in [
        ("x=$(echo cap >/dev/stdout); echo \"[$x]\"", "[cap]\n"),
        ("f() { echo e >/dev/stderr; }; x=$(f 2>&1); echo \"[$x]\"", "[e]\n"),
        ("x=$(echo gone >/dev/stderr 2>/dev/null); echo \"[$x]\"", "[]\n"),
        ("x=$(echo both >&/dev/stdout); echo \"[$x]\"", "[both]\n"),
        ("x=$(echo in | { read l < /dev/stdin; echo \"got $l\"; }); echo \"$x\"", "got in\n"),
        ("x=$(exec 3>&1; echo three >/dev/fd/3); echo \"[$x]\"", "[three]\n"),
        ("echo x >/dev/fd/7; echo rc=$?", "rc=1\n"),
    ] {
        assert_eq!(out(src), want, "{}", src);
    }
}

#[test]
fn cmdsub_preserves_non_utf8_bytes() {
    // GBK bytes from native Windows programs inside $(...) must round-trip unchanged
    // (previously from_utf8_lossy replaced each invalid byte with U+FFFD).
    let td = std::env::temp_dir();
    let (o, _, rc) = run_with_err("x=$(printf '\\326\\320'); printf '%s' \"$x\"", &td);
    assert_eq!(rc, 0);
    assert_eq!(o, vec![0xd6, 0xd0], "GBK bytes through command substitution must survive");
}

#[test]
fn ls_escape_quoting() {
    let td = std::env::temp_dir().join(format!("fsh-lsb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    std::fs::File::create(td.join("a b")).unwrap();
    std::fs::File::create(td.join("utf8-中文")).unwrap();
    let (o, _, rc) = run_with_err("ls -b", &td);
    assert_eq!(rc, 0);
    let s = String::from_utf8_lossy(&o);
    assert!(s.contains("a\\ b"), "ls -b should escape spaces, got {:?}", s);
    assert!(s.contains("utf8-中文"), "ls -b keeps printable UTF-8, got {:?}", s);
    let (o, _, _) = run_with_err("ls -b -Q", &td);
    assert!(String::from_utf8_lossy(&o).contains("\"a b\""), "-Q after -b wins: {:?}", String::from_utf8_lossy(&o));
    let (o, _, _) = run_with_err("ls -Q -b", &td);
    assert!(String::from_utf8_lossy(&o).contains("a\\ b"), "-b after -Q wins: {:?}", String::from_utf8_lossy(&o));
    let (o, _, _) = run_with_err("ls --quoting-style=escape", &td);
    assert!(String::from_utf8_lossy(&o).contains("a\\ b"));
    let _ = std::fs::remove_dir_all(&td);
}

#[cfg(windows)]
#[test]
fn path_conversion_opt_out_is_wired_to_child_argv() {
    let mut sh = Shell::new("flash-sh", vec![]);
    sh.cwd = std::env::temp_dir();
    let exe = std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
    let argv = vec![exe, "/tmp/x".to_string()];
    let args_of = |c: &std::process::Command| -> String {
        c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join("|")
    };
    let default_arg = args_of(&sh.build_command(&argv, &[]).unwrap());
    assert!(default_arg.contains("Temp") || default_arg.contains(":\\"), "default converts /tmp: {}", default_arg);
    let tmp_off = sh.build_command(&argv, &[("MSYS_NO_PATHCONV".to_string(), "1".to_string())]).unwrap();
    assert_eq!(args_of(&tmp_off), "/tmp/x");
    let io = Io::default();
    let _ = sh.run_source("export MSYS_NO_PATHCONV=1", &io);
    assert_eq!(args_of(&sh.build_command(&argv, &[]).unwrap()), "/tmp/x");
    let _ = sh.run_source("unset MSYS_NO_PATHCONV", &io);
    let _ = sh.run_source("export MSYS2_ARG_CONV_EXCL=*", &io);
    assert_eq!(args_of(&sh.build_command(&argv, &[]).unwrap()), "/tmp/x");
}

#[cfg(windows)]
#[test]
fn windows_crlf_handling() {
    // Command substitution keeps internal CRLF verbatim (byte-exact capture) and only
    // strips a trailing newline, plus the CR of a trailing CRLF pair (Git Bash semantics)
    assert_eq!(
        out("for x in $(printf 'a\\r\\nb\\r\\nc\\r\\n'); do printf '[%s]' \"$x\"; done"),
        "[a\r][b\r][c]"
    );
    assert_eq!(
        out("x=$(printf 'a\\rb\\r\\n'); printf '%s' \"$x\""),
        "a\rb"
    );
    assert_eq!(out("x=$(printf 'a\\r\\nb\\r\\n'); printf '%s' \"$x\""), "a\r\nb");
    assert_eq!(out("x=$(printf 'hello\\r\\n'); echo ${#x}"), "5\n");
    assert_eq!(out("x=$(printf 'abc\\r\\r\\n'); echo ${#x}"), "4\n");

    // mapfile -t / readarray -t strip CR before LF on Windows
    assert_eq!(
        out("mapfile -t arr < <(printf 'a\\r\\nb\\r\\n'); for x in \"${arr[@]}\"; do printf '[%s]' \"$x\"; done"),
        "[a][b]"
    );

    // sed strips trailing CR on text lines by default; -b / --binary preserves CR
    assert_eq!(out("printf 'foo\\r\\n' | sed 's/foo$/bar/'"), "bar\n");
    assert_eq!(out("printf 'foo\\r\\n' | sed -n '/^foo$/p'"), "foo\n");
    assert_eq!(out("printf 'a\\r\\nb\\r\\n' | sed 's/a/A/g'"), "A\nb\n");
    assert_eq!(out("printf 'foo\\r\\n' | sed -b 's/foo$/bar/'"), "foo\r\n");

    // awk strips trailing CR when RS is newline or paragraph mode
    assert_eq!(out("printf 'a,b\\r\\n' | awk -F, '{printf \"[%s]\", $2}'"), "[b]");
    assert_eq!(out("printf 'foo\\r\\n' | awk '/^foo$/{print \"ok\"}'"), "ok\n");
    assert_eq!(out("printf 'a\\r\\nb\\r\\n\\r\\nc\\r\\n' | awk -v RS= '{printf \"[%s]\", $0}'"), "[a\nb][c]");

    // text applets: cut, uniq, sort, paste, comm, join
    assert_eq!(out("printf 'a,b\\r\\n' | cut -d, -f2"), "b\n");
    assert_eq!(out("printf 'a\\r\\na\\n' | uniq"), "a\n");
    assert_eq!(out("printf 'b\\r\\na\\r\\na\\n' | sort -u"), "a\nb\n");
    assert_eq!(out("printf 'a\\r\\nb\\r\\n' | paste -sd,"), "a,b\n");
    assert_eq!(out("comm -12 <(printf 'a\\r\\nb\\r\\n') <(printf 'a\\nb\\n')"), "a\nb\n");
    assert_eq!(out("join <(printf '1 a\\r\\n') <(printf '1 b\\r\\n')"), "1 a b\n");

    // sed -i keeps the file's dominant line ending: CRLF stays CRLF, LF stays LF,
    // and --binary data never gets a doubled CR on write-back
    let td = std::env::temp_dir().join(format!("flash-sh-sed-i-crlf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    std::fs::write(td.join("c.txt"), b"foo\r\nbar\r\n").unwrap();
    let (_, e, rc) = run_with_err("sed -i 's/foo/FOO/' c.txt", &td);
    assert_eq!(rc, 0, "{}", e);
    assert_eq!(std::fs::read(td.join("c.txt")).unwrap(), b"FOO\r\nbar\r\n");
    std::fs::write(td.join("l.txt"), b"foo\nbar\n").unwrap();
    let (_, _, rc) = run_with_err("sed -i 's/foo/FOO/' l.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read(td.join("l.txt")).unwrap(), b"FOO\nbar\n");
    std::fs::write(td.join("b.txt"), b"foo\r\nbar\r\n").unwrap();
    let (_, _, rc) = run_with_err("sed -b -i 's/bar/BAZ/' b.txt", &td);
    assert_eq!(rc, 0);
    assert_eq!(std::fs::read(td.join("b.txt")).unwrap(), b"foo\r\nBAZ\r\n");
    let _ = std::fs::remove_dir_all(&td);
}
