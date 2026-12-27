//! Black-box regressions: output alone does not reveal an unintended write.
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Work(PathBuf);

impl Work {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "flash-compat-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.0.join(name), content).unwrap();
    }

    fn check(&self, args: &[&str], status: i32, stdout: &str) -> Output {
        self.check_env(args, &[], status, stdout)
    }

    fn check_env(
        &self,
        args: &[&str],
        envs: &[(&str, &str)],
        status: i32,
        stdout: &str,
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_flash-sh"));
        cmd.args(args)
            .env_remove("FLASH_SH_APPLET")
            .env("FLASH_SH_JQ", "builtin")
            .current_dir(&self.0);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(status), "{args:?}: {out:?}");
        assert_eq!(out.stdout, stdout.as_bytes(), "{args:?}: {out:?}");
        out
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn noexec_checks_syntax_without_expansion_or_side_effects() {
    let w = Work::new();
    let script = "printf x > marker; echo $(echo bad)";
    fs::write(w.0.join("case.sh"), script).unwrap();
    w.check(&["-n", "case.sh"], 0, "");
    w.check(&["-nc", script], 0, "");
    w.check(&["-c", "-n", script], 0, "");
    w.check(&["-n", "-c", "if then"], 2, "");
    w.check(&["-o", "no_such_option", "case.sh"], 2, "");
    w.check(&["-O", "no_such_option", "case.sh"], 2, "");
    w.check(
        &[
            "-c",
            "trap 'echo bad' EXIT; echo before; set -n && echo x > marker",
        ],
        0,
        "before\n",
    );
    assert!(!w.0.join("marker").exists());
    fs::write(
        w.0.join("-file"),
        "echo $0:$#:$1; set -- *.missing; echo $#",
    )
    .unwrap();
    w.check(
        &["-O", "nullglob", "--", "-file", "a b"],
        0,
        "-file:1:a b\n0\n",
    );
    w.check(&["-c", "--", "echo $0:$1", "name", "arg"], 0, "name:arg\n");
}

#[test]
fn clustered_login_and_interactive_flags_are_accepted() {
    let w = Work::new();
    w.check(&["-lc", "echo ok"], 0, "ok\n");
    w.check(&["-ilc", "echo ok"], 0, "ok\n");
    w.check(&["-cl", "echo ok"], 0, "ok\n");
    w.check(&["-l", "-c", "echo ok"], 0, "ok\n");
    w.check(&["--login", "-c", "echo ok"], 0, "ok\n");
    w.check(&["-lc"], 2, "");
    w.check(&["-lc", "echo $0:$1", "runner", "arg"], 0, "runner:arg\n");
}

#[test]
fn redirect_requires_exactly_one_field_before_opening() {
    let w = Work::new();
    let original = w.0.join("a b");
    fs::write(&original, "original").unwrap();
    for s in [
        "v='a b'; echo wrong > $v",
        "v='a b'; echo wrong >> $v",
        "v='a b'; read x < $v",
        "v='a b'; x=$(<$v)",
        "v=''; echo wrong > $v",
        "set -- a b; echo wrong > \"$@\"",
        "echo wrong > {a,b}",
        "shopt -s nullglob; echo wrong > *.missing",
    ] {
        let o = w.check(&["-c", s], 1, "");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("ambiguous redirect"),
            "{s}: {o:?}"
        );
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert_eq!(fs::read_dir(&w.0).unwrap().count(), 1);
    }
    w.check(
        &["-c", "v='a b'; echo yes > \"$v\"; echo $(<\"$v\")"],
        0,
        "yes\n",
    );
    w.check(
        &[
            "-c",
            ": > a.log; echo yes > *.log; : > b.log; echo no > *.log",
        ],
        1,
        "",
    );
    assert_eq!(fs::read(w.0.join("a.log")).unwrap(), b"yes\n");
    assert_eq!(fs::read(w.0.join("b.log")).unwrap(), b"");
    w.check(
        &[
            "-c",
            "i=0; echo yes > f$((++i)); echo $i; read x <<< 'a b'; echo \"$x\"",
        ],
        0,
        "1\na b\n",
    );
}

#[test]
fn errexit_and_err_apply_at_the_right_boundary() {
    let w = Work::new();
    for s in [
        "set -e; shopt -s inherit_errexit; x=$(false; echo bad > marker)",
        "set -eo posix; x=$(false; echo bad > marker)",
        "set -e; { false; echo bad > marker; } & wait $!",
        "set -e; printf bad >&-; echo bad > marker",
        "set -e; echo bad >&-; echo bad > marker",
        "set -e; { :; } > missing/file; echo bad > marker",
        "set -e; (false && echo bad); echo bad > marker",
    ] {
        w.check(&["-c", s], 1, "");
        assert!(!w.0.join("marker").exists(), "{s}");
    }
    w.check(&["-c", "set -e; x=$(false; echo ok); echo $x"], 0, "ok\n");
    w.check(
        &[
            "-c",
            "set -e; trap 'echo err' ERR; { false && :; }; echo ok",
        ],
        0,
        "ok\n",
    );
    w.check(
        &[
            "-c",
            "set -E; trap 'echo err:$?' ERR; x=$(false); echo x=$x:$?",
        ],
        0,
        "err:1\nx=err:1:1\n",
    );
    w.check(
        &[
            "-c",
            "echo $BASH_SUBSHELL; (echo $BASH_SUBSHELL:$(echo $BASH_SUBSHELL))",
        ],
        0,
        "0\n1:2\n",
    );
}

#[test]
fn read_counts_characters_and_preserves_unconsumed_input() {
    let w = Work::new();
    fs::write(w.0.join("data"), "中é🌲Z\n").unwrap();
    for flag in ["-n", "-N"] {
        let s = format!("{{ read -r {flag}3 a; echo \"$?:$a\"; cat; }} < data");
        w.check(&["-c", &s], 0, "0:中é🌲\nZ\n");
        let s = format!("printf '中文x' | {{ read -r {flag}1 a; echo \"$?:$a\"; cat; }}");
        w.check(&["-c", &s], 0, "0:中\n文x");
        let s = format!("printf ab | {{ read -r {flag}3 x; echo \"$?:$x\"; }}");
        w.check(&["-c", &s], 0, "1:ab\n");
    }
    w.check(
        &["-c", "printf 'a\\nb' | { read -n3 x; echo $?:$x; cat; }"],
        0,
        "0:a\nb",
    );
    w.check(
        &["-c", "printf 'a\\nb' | { read -N3 x; echo \"$?:$x\"; }"],
        0,
        "0:a\nb\n",
    );
    w.check(
        &["-c", "printf 'abc' | { read -N0 x; echo $?:$x; cat; }"],
        0,
        "0:\nabc",
    );
}

#[test]
fn variable_and_argument_boundaries() {
    let w = Work::new();
    for (script, expected) in [
        (
            "v=one; declare -n r=v; unset -n r; echo $v:${r-none}",
            "one:none\n",
        ),
        (
            "set -- -ab; getopts ab o; OPTIND=1; getopts ab o; echo $o; getopts ab o; echo $o",
            "a\nb\n",
        ),
        (
            "a=([3]=x); [[ -v a ]]; echo $?; [[ -v a[@] ]]; echo $?",
            "1\n0\n",
        ),
        (
            "set -- a; set -- \"${@:2}\"; echo $#; a=(x); set -- \"${a[@]:2}\"; echo $#",
            "0\n0\n",
        ),
        (
            "declare -A a=(one 1 'a b' 2 odd); echo \"${a[one]}:${a[a b]}:${a[odd]+set}\"",
            "1:2:set\n",
        ),
        (
            "declare -A a=([x]=1 [y]=2); a+=([z]=3); echo ${a[x]}:${a[z]}",
            "1:3\n",
        ),
        (
            "v=ab; shopt -u patsub_replacement; echo \"${v//b/[&]}\"",
            "a[&]\n",
        ),
        ("printf '中%n:%s' n xyz; echo :$n", "中:xyz:3\n"),
        ("v=$(printf 'a\\0b\\n'); echo $v", "ab\n"),
    ] {
        w.check(&["-c", script], 0, expected);
    }
}

#[test]
fn tracing_uses_the_callers_descriptor_and_pipeline_status_is_dense() {
    let w = Work::new();
    let o = w.check(
        &[
            "-c",
            "exec 5>trace; BASH_XTRACEFD=5; PS4='T '; set -x; echo ok 2>err; set +x",
        ],
        0,
        "ok\n",
    );
    assert!(o.stderr.is_empty());
    assert_eq!(fs::read(w.0.join("err")).unwrap(), b"");
    assert_eq!(
        fs::read(w.0.join("trace")).unwrap(),
        b"T echo ok\nT set +x\n"
    );
    w.check(&["-c", "PIPESTATUS=([3]=0); echo \"${PIPESTATUS[@]}\"; false | true; echo \"${PIPESTATUS[@]}\""], 0, "0\n1 0\n");
}

#[test]
fn grep_record_boundaries_and_shared_input() {
    let w = Work::new();
    w.check(
        &["-c", r"printf 'a\nb\na\n' >f; { grep -m1 -A1 a; cat; } <f"],
        0,
        "a\nb\nb\na\n",
    );
    w.check(
        &[
            "-c",
            r"printf 'a\nb\n' >f; { grep -cm0 a; echo $?; cat; } <f",
        ],
        0,
        "1\na\nb\n",
    );
    w.check(
        &["-c", r"printf 'ab\ncd\0x\0ab\ncd' | grep -zob 'b.c' >o"],
        0,
        "",
    );
    assert_eq!(fs::read(w.0.join("o")).unwrap(), b"1:b\nc\x009:b\nc\0");
    w.check(
        &["-c", r"printf 'a\0x\0' >f; grep -zZHn x f"],
        0,
        "f\x002:x\0",
    );
    w.check(&["-c", ": >p; echo hi | grep -f p"], 1, "");
    // The matched record and following context both straddle a 64 KiB refill.
    for sep in [0, b'\n'] {
        let mut data = vec![b'a'; 65535];
        data.extend_from_slice(&[b'X', sep]);
        let tail = data.len();
        data.extend(vec![b'b'; 65537]);
        data.extend_from_slice(&[sep, b'c', sep]);
        fs::write(w.0.join("f"), &data).unwrap();
        let z = if sep == 0 { "-z" } else { "" };
        let s = format!("{{ grep {z} -m1 -A1 X >matched; cat >rest; }} <f");
        w.check(&["-c", &s], 0, "");
        assert_eq!(
            fs::read(w.0.join("matched")).unwrap(),
            &data[..data.len() - 2]
        );
        assert_eq!(fs::read(w.0.join("rest")).unwrap(), &data[tail..]);
    }
}

#[test]
fn sed_zero_range_closes_once_per_input() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r"printf 'a\nb\nc\n' >a; printf 'b\nc\n' >b; sed -sn '0,/b/p' a b",
        ],
        0,
        "a\nb\nb\n",
    );
    w.check(
        &["-c", r"printf 'a\nb\nc\n' | sed -n '0,/a/!p'"],
        0,
        "b\nc\n",
    );
    w.check(&["-c", "sed -n '0,2p' </dev/null"], 1, "");
}

#[test]
fn version_and_compound_key_order() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r"printf '%s\n' x..a x..0 x...a x... x.. x.1 | sort -V",
        ],
        0,
        "x.1\nx..\nx...\nx...a\nx..0\nx..a\n",
    );
    w.check(
        &["-c", r"printf '%s\n' pkg10 pkg0002 pkg0000 pkg1 lib4 lib03 pkg4294967296 pkg4294967295 pkg123456789012345678901234567890 pkg.abc9 pkg.abc10 pkg.abc9~rc pkg2.tar.gz pkg2.tar.xz pkg2~beta | sort -V"],
        0,
        "lib03\nlib4\npkg.abc9~rc\npkg.abc9\npkg.abc10\npkg0000\npkg1\npkg2~beta\npkg0002\npkg2.tar.gz\npkg2.tar.xz\npkg10\npkg4294967295\npkg4294967296\npkg123456789012345678901234567890\n",
    );
    w.check(
        &[
            "-c",
            r"printf '%s\n' v1.2 v1.02 v1.10 v1.2~rc v1.1 | sort -V",
        ],
        0,
        "v1.1\nv1.2~rc\nv1.02\nv1.2\nv1.10\n",
    );
    w.check(
        &[
            "-c",
            r"printf 'b 1 Z\na 1 Z\nz 0 A\nb 1 A\n' | sort -uk2,2n -k3,3",
        ],
        0,
        "z 0 A\nb 1 A\nb 1 Z\n",
    );
    w.check(&["-c", r"printf 'b 1\na 1\n' | sort -Ck2,2n"], 1, "");
}

#[test]
fn mapfile_callback_sees_previous_writes_and_real_descriptor() {
    let w = Work::new();
    w.check(&["-c", r#"cb(){ read -r v; echo "$1:$2:$v:${a[*]}"; }; printf 'a\nb\nc\nd\n' >f; mapfile -tc1 -C cb a <f; echo "${a[*]}""#],
            0, "0:a:b:\n1:c:d:a\na c\n");
    w.check(&["-c", r#"cb(){ printf '[%s]\n' "$2"; }; printf '%s\n' "O'Brien" '$x' 'a b' | { mapfile -tn2 -c1 -C cb a; cat; }"#],
            0, "[O'Brien]\n[$x]\na b\n");
    w.check(
        &[
            "-c",
            r#"printf 'a\0\0b\0' | { mapfile -d '' a; printf '<%s>' "${a[@]}"; }"#,
        ],
        0,
        "<a><><b>",
    );
    w.check(&["-c", "mapfile -c0 a </dev/null"], 1, "");
    w.check(&["-c", "mapfile -Q </dev/null"], 2, "");
}

#[test]
fn functions_restore_flags_and_target_the_correct_binding() {
    let w = Work::new();
    w.check(&["-c", r#"g(){ local -; set +u; return 7; }; f(){ local -; set -u; local -; g; echo $?; [[ $- == *u* ]]; echo $?; shopt -s nullglob; }; f; [[ $- == *u* ]]; echo $?; shopt -q nullglob"#], 0, "7\n0\n1\n");
    w.check(
        &[
            "-c",
            r#"x=g; f(){ local x=l; declare -g x+="$x"; echo "$x"; }; f; echo "$x""#,
        ],
        0,
        "l\ngl\n",
    );
    w.check(&["-c", r#"declare -au a=(a b); a[1]+=c; a+=(d); echo "${a[*]}"; declare -l y; read -r y <<<TesT; echo "$y""#], 0, "A BC D\ntest\n");
    w.check(
        &["-c", r#"x=' hi '; printf '[%s]' ''$x $x'' $x""$x"#],
        0,
        "[][hi][hi][][hi][][hi]",
    );
}

#[test]
fn wait_consumes_a_job_once_but_remembers_its_status() {
    let w = Work::new();
    w.check(&["-c", r#"(exit 7) & p=$!; wait -np who "$p"; rc=$?; [[ $who == "$p" ]]; echo "$rc:$?"; wait "$p"; echo $?; wait -np who; echo "$?:${who-none}"; jobs; wait; wait "$p""#], 127, "7:0\n7\n127:none\n");
    w.check(
        &[
            "-c",
            r#"(exit 3) & p=$!; (wait "$p"; echo sub=$?); wait "$p"; echo main=$?"#,
        ],
        0,
        "sub=127\nmain=3\n",
    );
}

#[test]
fn job_views_do_not_transfer_wait_ownership() {
    let w = Work::new();
    w.check(&["-c", r#"(sleep 0.15; exit 6) & p=$!; [[ $(jobs -p) == "$p" ]]; echo $?; jobs -p | wc -l; (jobs -p); wait "$p"; echo $?"#], 0, "0\n1\n6\n");
    let result = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .env("FLASH_SH_NO_INPROC", "1")
        .args(["-c", r"printf 'x\nx\ny\n' | sed -n '/x/,/x/p'"])
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"x\nx\n");
}

#[test]
fn nameref_reads_and_writes_the_addressed_element() {
    let w = Work::new();
    w.check(&["-c", r##"a=(A B C); declare -n p='a[-1]'; echo "$p:${#p}"; p=new; echo "${a[*]}"; unset p; echo "${a[*]}:x$p""##], 0, "C:1\nA B new\nA B:xB\n");
    w.check(&["-c", r##"declare -n p='a[4]'; echo "${p-missing}"; : "${p:=set}"; echo "${!a[*]}:$p:${a[4]}:${!p}""##], 0, "missing\n4:set:set:a[4]\n");
    w.check(&["-c", r##"a=(a b c); i=1; declare -n p='a[i]'; echo "$p"; ((i++)); p+=D; echo "${a[*]}:$p:${!p}""##], 0, "b\na b cD:cD:a[i]\n");
    w.check(&["-c", r##"a=(a b); declare -n p='a[1]'; declare -n q=p; echo "$q:${!q}"; printf -v q '%s' hello; echo "${a[*]}"; read -r p <<<world; echo "${a[*]}"; unset q; echo "${a[*]}:${p-absent}""##], 0, "b:a[1]\na hello\na world\na:absent\n");
    w.check(
        &[
            "-c",
            r##"a=(a 8); declare -n p='a[1]'; echo $((p+1)); ((p++)); echo "${a[*]}:$p""##,
        ],
        0,
        "9\na 9:9\n",
    );
    w.check(&["-c", r##"declare -A a=([red]=A [blue]=B); key=red; declare -n p='a[$key]'; echo "$p"; key=blue; p+=Z; echo "$p"; unset p; echo "${a[blue]-removed}:${a[red]}""##], 0, "A\nBZ\nremoved:A\n");
    w.check(
        &[
            "-c",
            r##"a=(one two three); declare -n r='a[1]'; readonly -a a; r=bad; echo fail"##,
        ],
        1,
        "",
    );
    w.check(&["-c", r##"a=(u v); declare -n r='a[1]'; f(){ local a=(x y); r+=Z; echo "$r:${a[*]}"; }; f; echo "$r:${a[*]}""##], 0, "yZ:x yZ\nv:u v\n");
    w.check(
        &[
            "-c",
            r##"a=(abc def); declare -n p='a[1]'; p[0]=no; echo BAD"##,
        ],
        1,
        "",
    );
}

#[test]
fn list_references_and_unset_preserve_array_state() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"a=(X 'Y Z' ''); declare -n p='a[@]'; printf '<%s>\n' "$p"; echo "${#p}:${!p}""##,
        ],
        0,
        "<X>\n<Y Z>\n<>\n3:a[@]\n",
    );
    w.check(
        &[
            "-c",
            r##"a=(); declare -n p='a[@]'; set -- "$p"; echo "$#""##,
        ],
        0,
        "0\n",
    );
    w.check(
        &["-c", r##"f(){ echo func; }; f=x; unset f; f"##],
        0,
        "func\n",
    );
    w.check(
        &["-c", r##"g(){ echo func; }; unset -v g; g"##],
        0,
        "func\n",
    );
    w.check(
        &[
            "-c",
            r##"f(){ local a; a[3]=x; echo "${!a[*]}:${a[*]}"; }; f"##,
        ],
        0,
        "3:x\n",
    );
    w.check(&["-c", r##"set -u; declare -a a; echo "${#a[@]}""##], 1, "");
    w.check(
        &[
            "-c",
            r##"set -u; a=(a); unset 'a[@]'; declare -p a; echo "${#a[@]}""##,
        ],
        0,
        "declare -a a=()\n0\n",
    );
}

#[test]
fn applet_inputs_and_temporary_assignments_are_scoped() {
    let w = Work::new();
    w.check(
        &["-c", r"printf 'a\nb\n' > f; printf 'x\ny\n' | cat -- f - f; cat -n f"],
        0,
        "a\nb\nx\ny\na\nb\n     1\ta\n     2\tb\n",
    );
    w.check(
        &["-c", r#"v=parent; unset w; f(){ echo "$v:$w"; }; v=one w=two f; echo "$v:${w-none}""#],
        0,
        "one:two\nparent:none\n",
    );
    w.check(&["-c", "word=hello exec printenv word"], 0, "hello\n");
    w.check(&["-c", "head -c 33 /dev/zero > f; wc -c < f"], 0, "33\n");
    let out = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .env("FLASH_SH_NO_INPROC", "1")
        .args(["-c", "wc -l /dev/null; head -v -c0 /dev/null"])
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"0 /dev/null\n==> /dev/null <==\n");
}

#[test]
fn zero_counts_and_failed_opens_preserve_stream_boundaries() {
    let w = Work::new();
    w.check(&["-c", r"printf 'abc\n' > f; { tail -n0; cat; } < f; tail -c0 missing"], 0, "abc\n");
    w.check(&["-c", "head -n0 ."], 0, "");
    w.check(&["-c", "head -n0 missing"], 1, "");
    w.check(&["-c", "head -n1 missing f"], 1, "==> f <==\nabc\n");
    w.check(&["-c", "tail -n1 missing f"], 1, "==> f <==\nabc\n");
    w.check(&["-c", "wc -l ."], 1, "0 .\n");
    w.check(&["-c", "wc -l missing"], 1, "");
    w.check(&["-c", "printf hi | wc -lc -"], 0, "      0       2 -\n");
}

#[test]
fn noclobber_dynamic_fd_and_move_redirects() {
    let w = Work::new();
    w.check(&["-c", r#"printf old >keep; set -C; echo new &>keep; rc=$?; echo "$rc:$(cat keep)""#], 0, "1:old\n");
    w.check(&["-c", r#"printf old >keep; set -C; echo new >&keep; rc=$?; echo "$rc:$(cat keep)""#], 0, "1:old\n");
    w.check(&["-c", r#"printf old >keep; set -eC; echo new &>keep; echo bad >after"#], 1, "");
    assert!(!w.0.join("after").exists());
    w.check(&["-c", r#"exec {fd}>dyn; printf hello >&"$fd"; exec {fd}>&-; echo "end:$(cat dyn)""#], 0, "end:hello\n");
    w.check(&["-c", r#"printf keep >ro; readonly rfd; exec {rfd}>ro; echo "$?:$(cat ro)""#], 0, "1:\n");
    w.check(
        &["-c", r#"exec 4>log; { printf A >&5; printf B >&4; echo "status:$?"; } 5>&4-; printf C >&4; exec 4>&-; cat log"#],
        0,
        "status:1\nA",
    );
    w.check(&["-c", "n=0; cat <<A <<B\n$((++n))\nA\n$((++n))\nB\necho \"n=$n\""], 0, "2\nn=0\n");
    w.check(&["-c", "set -- 'a b' '' 'z'; IFS=:; cat <<E\n<$@>|<$*>|<${@}>|<${*}>\nE"], 0, "<a b  z>|<a b  z>|<a b  z>|<a b  z>\n");
}

#[test]
fn lastpipe_traps_source_and_getopts_control_flow() {
    let w = Work::new();
    w.check(&["-c", "shopt -s lastpipe; echo x | { read -r x; exit 7; }; echo wrong > marker"], 7, "");
    assert!(!w.0.join("marker").exists());
    w.check(&["-c", r#"shopt -s lastpipe; f(){ echo x | { read -r x; return 7; }; echo bad > marker; }; f; echo "$?:$x""#], 0, "7:x\n");
    assert!(!w.0.join("marker").exists());
    w.check(&["-c", r#"shopt -s lastpipe; for i in 1 2; do echo x | { read -r x; break; }; echo wrong; done; echo "$i:$x""#], 0, "1:x\n");
    w.check(&["-c", r#"shopt -s lastpipe; trap 'echo "exit:$?:$x"' EXIT; echo x | { read -r x; exit 9; }; echo bad"#], 9, "exit:9:x\n");
    w.check(&["-c", r#"f(){ local x=inner; trap 'echo "exit:$?:$x"' EXIT; exit 6; }; x=outer; f"#], 6, "exit:6:inner\n");
    w.check(&["-c", r#"set -o pipefail; trap 'echo "caught:$?:${PIPESTATUS[*]}"' ERR; false | true; echo "next:$?:${PIPESTATUS[*]}""#], 0, "caught:1:1 0\nnext:1:1 0\n");
    w.check(&["-c", r#"printf '%s\n' 'shift; set -- changed; return 7' > lib; set -- first second; . ./lib a b; echo "$?:$#:$1:$2""#], 0, "7:1:changed:\n");
    w.check(
        &["-c", r#"f(){ local OPTIND=1 opt; while getopts ':ab:' opt; do echo "$opt:${OPTARG--}:$OPTIND"; done; }; set -- -abfoo -- x; getopts ':ab:' opt; f -ba -a; getopts ':ab:' opt; echo "$opt:$OPTARG:$OPTIND""#],
        0,
        "b:a:2\na:-:3\nb:foo:2\n",
    );
}

#[test]
fn typed_arrays_compound_append_local_export_and_expansion() {
    let w = Work::new();
    w.check(&["-c", r#"declare -A m=([k]=A); m+=([k]+=B [next]=C); echo "${m[k]}:${m[next]-missing}:${#m[@]}""#], 0, "AB:C:2\n");
    w.check(&["-c", r#"declare -A m=([k]=A); m+=([k]+= [next]=C); echo "${m[k]}:${m[next]-missing}:${#m[@]}""#], 0, "A:C:2\n");
    w.check(&["-c", r#"declare -A m=([k]=A); m+=([k]+='two words' ['other key']='more words'); echo "${m[k]}|${m[other key]-missing}|${#m[@]}""#], 0, "Atwo words|more words|2\n");
    w.check(&["-c", r#"declare -ai n=(10); n[0]+=2; n+=(4+5); echo "${n[*]}""#], 0, "12 9\n");
    w.check(&["-c", r#"declare -Ai m; k='my key'; m[$k]=1+2; m[$k]+=4; printf -v 'm[other]' '%s' '4*3'; echo "${m[$k]}:${m[other]}""#], 0, "7:12\n");
    w.check(&["-c", r#"declare -i a=1; read -r a <<< '2+3'; echo "$?:$a"; printf -v a '%s' '4+1'; echo "$?:$a""#], 0, "0:5\n0:5\n");
    w.check(&["-c", r#"declare -Au m=([k]=abc); m+=([j]=xy); m[k]+=y; echo "${m[k]}:${m[j]}""#], 0, "ABCY:XY\n");
    w.check(&["-c", r#"a=(X Y); a+=([0]+=A [2]=Z); echo "${!a[*]}:${a[*]}""#], 0, "0 1 2:XA Y Z\n");
    w.check(&["-c", r#"declare -A m=([one]=A); key=one; [[ -v 'm[$key]' ]]; echo "$?"; test -v 'm[$key]'; echo "$?""#], 0, "0\n0\n");
    w.check(&["-c", r#"x=global; a=(A B); f(){ local -I x a; echo "$x:${a[*]}"; x=inner; a[0]=q; }; f; echo "$x:${a[*]}""#], 0, "global:A B\nglobal:A B\n");
    w.check(&["-c", r#"export val=outer; f(){ local val=inner; printenv val; export -n val; printenv val; echo "rc=$?"; }; f; printenv val"#], 0, "inner\nouter\nrc=0\nouter\n");
    w.check(&["-c", r#"set --; printf '<%s>\n' "${@+yes}" "${*+yes}"; a=(); b=("${a[@]/x/y}" "${a[@]#z}" "${a[@]^^}" "${!__no_var_@}" "${!__no_var_*}"); echo "${#b[@]}""#], 0, "<>\n1\n");
    w.check(&["-c", r#"v=ab; r='[&]'; printf '<%s>\n' "${v//?/$r}" "${v//?/"$r"}" "${v//?/\&}" "${v//?/'&'}""#], 0, "<[a][b]>\n<[&][&]>\n<&&>\n<&&>\n");
    w.check(&["-c", r#"shopt -s extglob; s='abca'; printf '<%s>\n' "${s//?(a)/X}" "${s//*(a)/X}" "${s//+(a)/X}""#], 0, "<XXbXcX>\n<XXbXcX>\n<XbcX>\n");
    w.check(&["-c", r#"s='abcdefgh'; i=0; echo "${s:i++:i+1}:$i"; echo "${s: (i==1?2:3):2}""#], 0, "ab:1\ncd\n");
}

#[test]
fn read_nul_and_applet_edge_regressions() {
    let w = Work::new();
    w.check(&["-c", r#"printf 'a\0b\nc' | { IFS= read -r -n2 x; echo "$?:<$x>"; cat; }"#], 0, "0:<ab>\n\nc");
    w.check(&["-c", r#"printf 'a\0b\0c\0d\0' | { IFS= read -r -N4 v; printf '[%s]:%s\n' "$v" "${#v}"; cat; }"#], 0, "[abcd]:4\n\0");
    w.check(&["-c", r#"printf 'a\nb\n' >one; printf 'a\nb\n' >two; grep -h -A1 a one two; grep -vc '' one; echo "rc=$?""#], 0, "a\nb\n--\na\nb\nrc=1\n");
    w.check(&["-c", r#"printf 'a\nb\0x\0' | sed -z -e 's/^a.b$/ok/' -e 's/^x$/last/'"#], 0, "ok\0last\0");
    w.check(&["-c", r#"printf 'a::b::::c::' | awk 'BEGIN{RS=":+"} {printf "[%s]<%s>\n",$0,RT}'"#], 0, "[a]<::>\n[b]<::::>\n[c]<::>\n");
    w.check(&["-c", r#"printf '%s\n' 1 +2 3 | sort -n"#], 0, "+2\n1\n3\n");
    w.check(&["-c", r#"printf 'abcdefghij\n' | cut -b 7-9,2-4,3-6 --output-delimiter=:"#], 0, "bcdef:ghi\n");
    w.check(&["-c", r#"printf a >a; printf ab >b; cmp -s a b; echo "$?"; cmp -n1 a b; echo "$?"; cmp -s a missing; echo "$?""#], 0, "1\n0\n2\n");
    w.check(&["-c", r#"printf 'YQ' | base64 -d >dec 2>/dev/null; echo "$?:$(cat dec)"; printf 'YQ?=' | base64 -d >dec 2>/dev/null; echo "$?:$(cat dec)"; printf 'YQ==\r\n' | base64 -d >dec 2>/dev/null; echo "$?:$(cat dec)""#], 0, "1:a\n1:a\n1:a\n");
}

#[test]
fn perf_fastpath_correctness_regressions() {
    let w = Work::new();
    // Value::Int & compiled arithmetic for-loops, including @A, declare -p, negative numbers
    w.check(&["-c", r#"s=0; for ((i=1; i<=100; i++)); do ((s+=i)); done; echo "$s:${#s}:${s@A}""#], 0, "5050:4:s='5050'\n");
    w.check(&["-c", r#"x=-42; y=$((x * 2)); printf '%s|%s\n' "$y" "${y@A}""#], 0, "-84|y='-84'\n");

    // sort | head fusion: normal, reverse, unique, numeric, multi-file, missing file PIPESTATUS, -z
    w.check(&["-c", r#"printf '%s\n' d b a c b | sort | head -n 3"#], 0, "a\nb\nb\n");
    w.check(&["-c", r#"printf '%s\n' d b a c b | sort -r | head -n 3"#], 0, "d\nc\nb\n");
    w.check(&["-c", r#"printf '%s\n' d b a c b | sort -u | head -n 3"#], 0, "a\nb\nc\n");
    w.check(&["-c", r#"printf 'd\nb\n' >s1; printf 'c\na' >s2; sort s1 s2 | head -n 3; sort -r s1 s2 | head -n 2"#], 0, "a\nb\nc\nd\nc\n");
    w.check(&["-c", r#"sort nonexistent_sort_file 2>/dev/null | head -n 5; echo "$?:${PIPESTATUS[*]}""#], 0, "0:2 0\n");
    w.check(&["-c", r#"printf 'b\0a\0c\0' >sz; sort -z sz | head -n 1 | wc -c"#], 0, "6\n");

    // cat | grep fusion: literal, regex, -n, missing file, directory, CRLF
    w.check(&["-c", r#"printf 'alpha\r\nERR_999\r\nomega\n' >cg; cat cg | grep -c ERR_999; cat cg | grep -n ERR_999; cat cg | grep -E -c 'ERR_[0-9]+'"#], 0, "1\n2:ERR_999\r\n1\n");
    w.check(&["-c", r#"cat missing_cg 2>/dev/null | grep -c x; echo "$?:${PIPESTATUS[*]}""#], 0, "0\n1:1 1\n");

    // grep -rn parallel multi-file (>= 20 files) deterministic ordering, line numbers, -c, -l
    let gdir = w.0.join("gtree");
    fs::create_dir_all(&gdir).unwrap();
    for i in 0..20 {
        let body = if i % 5 == 0 {
            format!("l1\nNEEDLE_{i:02}\nl3\nNEEDLE_end\n")
        } else {
            format!("plain_{i:02}\nanother\n")
        };
        fs::write(gdir.join(format!("f{i:02}.txt")), body).unwrap();
    }
    w.check(
        &["-c", "grep -rn 'NEEDLE' gtree"],
        0,
        "gtree/f00.txt:2:NEEDLE_00\ngtree/f00.txt:4:NEEDLE_end\ngtree/f05.txt:2:NEEDLE_05\ngtree/f05.txt:4:NEEDLE_end\ngtree/f10.txt:2:NEEDLE_10\ngtree/f10.txt:4:NEEDLE_end\ngtree/f15.txt:2:NEEDLE_15\ngtree/f15.txt:4:NEEDLE_end\n",
    );
    w.check(&["-c", "grep -rl 'NEEDLE' gtree"], 0, "gtree/f00.txt\ngtree/f05.txt\ngtree/f10.txt\ngtree/f15.txt\n");

    // Chunk-boundary (>256 KiB) tests for grep whole-buffer carry & sed literal global fast path
    let mut big = vec![b'a'; 262_140];
    big.extend_from_slice(b"FOOBAR\nline2 FOOBAR\n");
    big.extend_from_slice(&vec![b'b'; 262_140]);
    big.extend_from_slice(b"FOOBAR"); // no trailing newline
    fs::write(w.0.join("bigchunk.txt"), &big).unwrap();
    w.check(&["-c", "grep -c FOOBAR bigchunk.txt; grep -E -c 'FOO[A-Z]+' bigchunk.txt"], 0, "3\n3\n");
    w.check(&["-c", "sed 's/FOOBAR/XY/g' bigchunk.txt | grep -c XY; sed 's/FOOBAR/XY/g' bigchunk.txt | wc -c"], 0, "3\n524294\n");

    // sed -s and -i range reset (reset_cmds without Cmd::clone)
    w.check(&["-c", r#"printf 'a\nb\nc\n' >si1; printf 'x\nb\ny\n' >si2; sed -s '0,/b/d' si1 si2"#], 0, "c\ny\n");
    w.check(&["-c", r#"sed -i '0,/b/d' si1 si2; cat si1 si2"#], 0, "c\ny\n");

    // base64 streaming encode (-w 76, -w 0, -w 4, -w 5, empty, 57B, 58B, >200 KiB round-trip)
    w.check(&["-c", r#"printf '' | base64 | wc -c; printf 'abcdef' | base64 -w 4; printf 'abcdef' | base64 -w 5; printf 'abcdef' | base64 -w 0; echo"#], 0, "0\nYWJj\nZGVm\nYWJjZ\nGVm\nYWJjZGVm\n");
    fs::write(w.0.join("b64in.bin"), (0..200_000u32).map(|i| (i & 0xff) as u8).collect::<Vec<u8>>()).unwrap();
    w.check(&["-c", "base64 b64in.bin | base64 -d | cmp -s - b64in.bin; echo $?"], 0, "0\n");
    // Large wrapped streams: aligned small wraps and partial final lines across chunks.
    w.check(&["-c", "base64 -w 16 b64in.bin | base64 -d | cmp -s - b64in.bin; echo $?"], 0, "0\n");
    w.check(&["-c", "base64 -w 4 b64in.bin | base64 -d | cmp -s - b64in.bin; echo $?"], 0, "0\n");
    // Exact AVX2/scalar block-boundary coverage: every byte value 0..=255.
    fs::write(w.0.join("b64all.bin"), (0u8..=255).collect::<Vec<u8>>()).unwrap();
    w.check(
        &["-c", "base64 -w0 b64all.bin"],
        0,
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==",
    );
    w.check(
        &["-c", "base64 b64all.bin"],
        0,
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4\nOTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3Bx\ncnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmq\nq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj\n5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==\n",
    );
    w.check(&["-c", "base64 -w0 b64all.bin | base64 -d | cmp -s - b64all.bin; echo $?"], 0, "0\n");

    // awk fast single-byte RS / field_slice_fast / RT change / sub default $0
    w.check(&["-c", r#"printf 'a 10 2\nb 20 3\nc 30 4' | awk '{s+=$2; c+=$3; r=RT} END{printf "%d:%d:<%s>\n", s, c, r}'"#], 0, "60:9:<>\n");
    w.check(&["-c", r#"printf 'x,15,y\nz,25,w\n' | awk -F, '{s+=$2; sub(/x/,"X"); print $0} END{print s}'"#], 0, "X,15,y\nz,25,w\n40\n");

    // wc -c regular file O(1) stat vs pipe vs /dev/null
    w.check(&["-c", r#"printf 'hello\nworld\n' >wcf; wc -c wcf; cat wcf | wc -c; wc -c /dev/null; wc -l wcf"#], 0, "12 wcf\n12\n0 /dev/null\n2 wcf\n");
}

#[test]
fn deep_v105_compat_regressions() {
    let w = Work::new();

    // 1. Read-write offset coherency across writes on same, duped, dynamic, and subshell fds
    w.check(
        &["-c", r#"printf ab >data; exec 3<>data; read -r -N1 -u3 x; printf Z >&3; if read -r -N1 -u3 y; then printf '%s' "$y" >&3; fi; exec 3>&-"#],
        0,
        "",
    );
    assert_eq!(fs::read(w.0.join("data")).unwrap(), b"aZ");
    w.check(
        &["-c", r#"printf abcdef >data2; exec 3<>data2 4<&3; read -r -N2 -u3 x; printf Z >&4; read -r -N2 -u3 y; echo "$x:$y"; exec 3>&- 4>&-"#],
        0,
        "ab:de\n",
    );

    // 2. read on closed FD preserves variable/array and emits diagnostic
    let out = w.check(
        &["-c", r#"exec 3<&-; x=keep; read -r -u3 x; echo "$?:$x"; a=(old); read -r -u3 -a a; echo "$?:${#a[@]}:${a[*]}"; y=keep; read -r y <&-; echo "$?:$y""#],
        0,
        "1:keep\n1:1:old\n1:keep\n",
    );
    assert!(!out.stderr.is_empty());

    // 3. Dynamic FD dup single-evaluation, non-exec persistence, varredir_close, readonly target order
    w.check(
        &["-c", r#"exec 3>left 4>right; i=3; exec {w}>&$((i++)); printf data >&"$w"; exec {w}>&- 3>&- 4>&-; echo "$i:$(cat left):$(cat right)""#],
        0,
        "4:data:\n",
    );
    w.check(
        &["-c", r#": {w}>out; printf kept >&"$w"; echo "$?:$(cat out)"; exec {w}>&-"#],
        0,
        "0:kept\n",
    );
    w.check(
        &["-c", r#"shopt -s varredir_close; : {x}>one; printf a >&"$x" 2>/dev/null; r1=$?; shopt -u varredir_close; : {y}>two; printf b >&"$y"; r2=$?; exec {y}>&-; echo "$r1:$r2:$(cat one):$(cat two)""#],
        0,
        "1:0::b\n",
    );
    let out = w.check(
        &["-c", r#"readonly rw=old; : {rw}>$(printf x >>cnt; echo ro2); echo "$?:$rw:$(cat cnt):$(cat ro2)""#],
        0,
        "1:old:x:\n",
    );
    assert!(!out.stderr.is_empty());

    // 4. DEBUG / RETURN / ERR traps, set -T (functrace), $BASH_COMMAND, (false)|cat BASH_SUBSHELL
    w.check(
        &["-c", r#"trap 'printf "<%s>\n" "$BASH_COMMAND"' DEBUG; echo hi; false || :; trap - DEBUG"#],
        0,
        "<echo hi>\nhi\n<false>\n<:>\n<trap - DEBUG>\n",
    );
    w.check(
        &["-c", r#"f(){ :; :; }; n=0; trap '((++n))' DEBUG; f; trap - DEBUG; echo "noT=$n"; set -T; n=0; trap '((++n))' DEBUG; f; trap - DEBUG; echo "T=$n""#],
        0,
        "noT=2\nT=5\n",
    );
    w.check(
        &["-c", r#"set -T; trap 'echo debug:$BASH_SUBSHELL' DEBUG; (:); x=$(echo val); trap - DEBUG; printf '[%s]\n' "$x""#],
        0,
        "debug:1\ndebug:0\ndebug:0\n[debug:1\nval]\n",
    );
    w.check(
        &["-c", r#"f(){ trap 'echo inner' DEBUG; :; }; trap 'echo outer' DEBUG; f; :; trap - DEBUG"#],
        0,
        "outer\ninner\ninner\ninner\n",
    );
    w.check(
        &["-c", r#"trap 'echo ret' RETURN; f(){ echo body; return 4; }; f; echo "$?"; g(){ local v=in; trap 'echo "g:$v"' RETURN; return 3; }; v=out; g; echo "$?:$v"; h(){ :; }; h"#],
        0,
        "body\n4\ng:in\n3:out\n",
    );
    w.check(
        &["-c", r#"printf '%s\n' 'echo src' 'return 6' >lib; trap 'echo ret' RETURN; source ./lib; echo "rc=$?""#],
        0,
        "src\nret\nrc=6\n",
    );
    w.check(
        &["-c", r#"set -Eo pipefail; trap 'echo "err:$BASH_SUBSHELL:$?:${PIPESTATUS[*]}"' ERR; (false) | cat; echo "rc=$?""#],
        0,
        "err:1:1:1\nerr:0:1:1 0\nrc=1\n",
    );

    // 5. Arithmetic assignment RHS-before-LHS order & nameref subscript side effects
    w.check(
        &["-c", r#"a=(2 3 4); i=0; echo "$((a[i++] = a[i++])):$i:${a[*]}"; i=0; a=(1 2 3); b=(4 5 6); ((a[i++] = b[i++] = i++)); echo "$i:${a[*]}:${b[*]}""#],
        0,
        "2:2:2 2 4\n3:1 2 0:4 0 6\n",
    );
    w.check(
        &["-c", r#"a=(10 20 30); i=0; declare -n r='a[i++]'; echo "$((r++)):$i:${a[*]}"; i=0; a=(10 20 30); ((r+=2)); echo "$?:$i:${a[*]}""#],
        0,
        "10:2:10 11 30\n0:2:10 12 30\n",
    );

    // 6. @A, @K, @P, nameref @A, nocasematch replacement, and diff -wB/-bB
    w.check(
        &["-c", r#"a=([2]='two words' [5]=''); printf '<%s>\n' "${a[@]@A}" "${a[*]@A}"; declare -A m=(['a b']='one two'); printf '<%s>\n' "${m[@]@K}" "${m[@]@A}"; v='L\nR:\101'; printf '<%s>\n' "${v@P}"; x='hi there'; declare -n nr=x; printf '<%s>\n' "${nr@A}""#],
        0,
        "<declare>\n<-a>\n<a=([2]=\"two words\" [5]=\"\")>\n<declare -a a=([2]=\"two words\" [5]=\"\")>\n<\"a b\" \"one two\" >\n<declare>\n<-A>\n<m=([\"a b\"]=\"one two\" )>\n<L\nR:A>\n<x='hi there'>\n",
    );
    w.check(
        &["-c", r#"shopt -s nocasematch; s='Foo foo'; printf '%s\n' "${s/foo/X}" "${s/#foo/Y}" "${s/%FOO/Z}" "${s#f}"; a=('A' 'a' 'Ab'); printf '%s,' "${a[@]//a/x}"; echo"#],
        0,
        "X foo\nY foo\nFoo Z\nFoo foo\nx,x,xb,\n",
    );
    w.check(
        &["-c", r#"printf 'x\ny\n' >da; printf 'x\n   \ny\n' >db; printf 'x\n\t\ny\n' >dc; diff -qwB da db; echo "wB=$?"; diff -qbB da dc; echo "bB=$?"; diff -qB da db >/dev/null; echo "B=$?""#],
        0,
        "wB=0\nbB=0\nB=1\n",
    );
}

#[test]
fn downstream_feedback_regressions() {
    let w = Work::new();

    // 1. Filesystem safety: cp/ln/mv same-file protection, cp -a hardlinks, ln -T, realpath ""
    w.check(
        &["-c", r#"printf 'keep\n' >f; ln f alias; cp f f 2>/dev/null; r1=$?; cp f alias 2>/dev/null; r2=$?; ln -f f f 2>/dev/null; r3=$?; mv f alias 2>/dev/null; r4=$?; ln -T f alias extra 2>/dev/null; r5=$?; realpath '' 2>/dev/null; r6=$?; printf '%s:%s:%s:%s:%s:%s:%s\n' "$r1" "$r2" "$r3" "$r4" "$r5" "$r6" "$(cat f)""#],
        0,
        "1:1:1:1:1:1:keep\n",
    );

    // 2. Shell core, IO, parser, expand, arith, env
    w.check(
        &["-c", r#"printf 'alpha\n' >rin; x=old; read -n -1 x <rin 2>/dev/null; r1=$?; read -N -1 x <rin 2>/dev/null; r2=$?; read -n nope x <rin 2>/dev/null; r3=$?; read y <rin; printf '%s:%s:%s:%s:%s\n' "$r1" "$r2" "$r3" "$x" "$y""#],
        0,
        "1:1:1:old:alpha\n",
    );
    w.check(
        &["-c", r#"exec 3>fl 4>fr; { printf x >&3; } 3>&4-; printf y >&4; echo "after=$?:$(cat fl):$(cat fr)"; exec 3>&- 4>&-"#],
        0,
        "after=0::xy\n",
    );
    w.check(
        &["-c", r#"v=abc; printf '<%s>|' "${v:4:-1}"; printf '<%s>' {Z..a}; echo; [ -e '' ]; echo "e=$?"; s=aaa; printf '%s:' "${s##+(a)}"; shopt -s extglob; printf '%s:%s\n' "${s#+(a)}" "${s##+(a)}""#],
        0,
        "<>|<Z><[><><]><^><_><`><a>\ne=1\naaa:aa:\n",
    );
    w.check(
        &["-c", "cat <<-EOF\n\thello\\\n\tEOF\n\tEOF\n"],
        0,
        "hello\tEOF\n",
    );
    w.check(
        &["-c", r#"set -u; a=([2]=5); echo "$((a[0] + 1))"; declare -A m=([k]=1); (m['']=1) 2>/dev/null; echo "set=$?""#],
        0,
        "1\nset=1\n",
    );
    w.check(
        &["-c", r#"K=inner M=$K env | grep -E '^(K|M)=' | sort | tr '\n' ','; echo; K=p export K; echo "K=$K""#],
        0,
        "K=inner,M=inner,\nK=p\n",
    );
    w.check(&["-u", "-c", r#"echo "$UNSET_VAR""#], 127, "");
    w.check(&["-eu", "-c", r#"echo "$UNSET_VAR""#], 1, "");

    // 3. printf & jq
    w.check(
        &["-c", r#"printf '<%.*s><%#08x><%.0d><%#.0o><%b>\n' -2 abc 15 0 0 '\101\0102'"#],
        0,
        "<abc><0x00000f><><0><AB>\n",
    );
    w.check(
        &["-c", r#"jq -nc '1000000000000000001 == 1000000000000000000, (1e309 * 0), (9223372036854775807 % 2), (null | has("a")), ([1,2,3] | (.[-1], .[2]) |= empty), ([{key:"k",Value:7}] | from_entries)'"#],
        0,
        "false\nnull\n0\nfalse\n[1,2]\n{\"k\":7}\n",
    );
    w.check(
        &["-c", r#"printf '1\n' >jok; jq -c . jmissing jok 2>/dev/null; echo "rc=$?""#],
        0,
        "1\nrc=2\n",
    );

    // 4. Text tools, sed, awk, date
    w.check(
        &["-c", r#"printf 'ab\n' | tr -d a b 2>/dev/null; echo "tr=$?"; printf '中\n' | wc -m -L | tr -s ' '; printf 'ab' | od -j 3 2>/dev/null; echo "od=$?"; printf 'abx' >c1; printf 'aby' >c2; cmp -i 2 c1 c2 >/dev/null; echo "cmp=$?""#],
        0,
        "tr=1\n 2 2\nod=1\ncmp=1\n",
    );
    w.check(
        &["-c", r#"printf 'b\na\n' >cm1; printf 'a\nb\n' >cm2; comm cm1 cm2 >/dev/null 2>&1; echo "comm=$?""#],
        0,
        "comm=1\n",
    );
    w.check(
        &["-c", r#"printf a | sed G | wc -c; printf 'a\nb\n' | sed -nz 'p;D' | wc -c; printf 'é中 a\n' | sed -E 's/[[:alpha:]]/X/g'; printf 'a\nb\000' | sed -nz l | tr '\0' '!'"#],
        0,
        "3\n4\nXX X\na\\nb$!",
    );
    w.check(
        &["-c", r#"printf 'ab\n' | awk '{match($0,/(a)(b)/,m); printf "%s:%s:%s\n",m[2],m[2,"start"],m[2,"length"]}'; printf 'a::b\n' | awk '{n=split($0,a,":",sep); printf "%d:%s:%s\n",n,a[3],sep[1]}'; printf 'a::b\n' | awk 'BEGIN{FPAT="[[:alpha:]]+"}{print NF,$1,$2}'; printf 'abc\n' | awk 'BEGIN{FIELDWIDTHS="1 2"}{print NF,$1,$2}'"#],
        0,
        "b:2:1\n3:b::\n2 a b\n2 a bc\n",
    );
    w.check(
        &["-c", r#"TZ=UTC date -d '@-0.1' '+%s %N'; TZ=America/New_York date -d '2024-03-10 02:30:00' 2>/dev/null; echo "gap=$?"; TZ=America/New_York date -d '2024-03-09 12:00:00 24 hours' '+%F %T %z'; TZ=UTC date -d '2021-01-01' '+%G-%g-%V'; TZ=UTC date -d '2018-12-31' '+%U'; TZ=UTC date -d '2019-01-01' '+%W'; TZ=UTC date -d '@0.123456789' '+%3N %0e %c'; TZ=UTC date --rfc-3339=seconds -d '@0'"#],
        0,
        "-1 900000000\ngap=1\n2024-03-10 13:00:00 -0400\n2020-20-53\n52\n00\n123 01 Thu Jan  1 00:00:00 1970\n1970-01-01 00:00:00+00:00\n",
    );
}

#[test]
fn downstream_a1cdea4_regressions() {
    let w = Work::new();

    // 1. head/tail: exact pipe -c read, saturated oversized counts, obsolete count flags
    w.check(
        &["-c", r#"printf 'abcdef' | { head -c 2; cat; }; echo; printf 'abc\n' | head -q -c 1 - -; echo; printf '1\n2\n3\n' | head -n 18446744073709551616 | wc -l; printf '1\n2\n3\n' | tail -n 18446744073709551616 | wc -l; printf 'a\nb\nc\n' >ht; head -2q ht ht | tr '\n' ','; echo; printf 'abc' | head -2c; echo"#],
        0,
        "abcdef\nab\n3\n3\na,b,a,b,\nab\n",
    );

    // 2. cat / tac / fold: cross-file state & CRLF ^M$, tac overlapping & NUL sep, fold -b & control width
    w.check(
        &["-c", r#"printf 'a' >c1; printf 'b\n\n\n' >c2; printf '\nc\r' >c3; printf '\nd\re\n' >c4; cat -nsE c1 c2 c3 c4"#],
        0,
        "     1\tab$\n     2\t$\n     3\tc^M$\n     4\td\re$\n",
    );
    w.check(
        &["-c", r#"printf 'a***b' | tac -s '**'; echo; printf 'xababay' | tac -s aba; echo; printf 'a\0b\0' | tac -s '' | od -An -tx1 | tr -s ' '; tac -s 2>/dev/null; echo "rc=$?""#],
        0,
        "ba***\nyxababa\n 62 00 61 00\nrc=1\n",
    );
    w.check(
        &["-c", r#"printf 'a\rb\n' | fold -b -w 2 | od -An -tx1 | tr -s ' '; printf '\007\010\t' | fold -w 1 | od -An -tx1 | tr -s ' '"#],
        0,
        " 61 0d 0a 62 0a\n 07 08 0a 09\n",
    );

    // 3. uniq: flag combos (-du/-Du/-cD), --all-repeated/--group, UTF-8 -w/-s, -z -f, strict args
    w.check(
        &["-c", r#"printf 'a\na\na\nb\n' | uniq -du | wc -c; printf 'a\na\na\nb\n' | uniq -Du | tr '\n' ','; echo; printf 'a\n' | uniq -cD 2>/dev/null; echo "cD=$?"; printf 'a\na\nb\nb\n' | uniq --all-repeated=separate | tr '\n' '|'; echo; printf 'a\na\nb\n' | uniq --group=both | tr '\n' '|'; echo"#],
        0,
        "0\na,a,\ncD=1\na|a||b|b|\n|a|a||b||\n",
    );
    w.check(
        &["-c", r#"printf 'éx\nèx\n' | uniq -w 1 | wc -l; printf 'éx\nèx\n' | LC_ALL=C uniq -w 1 | wc -l; printf 'éx\nèx\n' | uniq -s 1 | wc -l; printf 'éx\nèx\n' | LC_ALL=C uniq -s 1 | wc -l; printf 'a\nx\0b\nx\0' | uniq -z -f 1 | tr '\0' '|'; echo; printf 'x 1\ny 1\n' | uniq --skip-fields=1 | wc -l; uniq a b c 2>/dev/null; echo "extra=$?""#],
        0,
        "2\n1\n1\n2\na\nx|\n1\nextra=1\n",
    );

    // 4. paste: escapes (\r\b\f\v), trailing backslash error, missing -d arg, -s missing file continuation
    w.check(
        &["-c", r#"printf 'a\n' >p1; printf 'b\n' >p2; paste -d '\r\b\f\v' p1 p2 p1 p2 p1 | od -An -tx1 | tr -s ' '; paste -d '\' p1 2>/dev/null; echo "bs=$?"; paste -d 2>/dev/null; echo "noarg=$?"; paste -s missing_paste_file p1 2>/dev/null; echo "s=$?""#],
        0,
        " 61 0d 62 08 61 0c 62 0b 61 0a\nbs=1\nnoarg=1\na\ns=1\n",
    );

    // 5. nl: logical page sections, -p, -h/-f/-d/-l, strict option validation
    w.check(
        &["-c", r#"printf '\\:\\:\\:\nhdr\n\\:\\:\nb1\n\n\nb2\n\\:\nft\n\\:\\:\nb3\n' | nl -b a -h a -f a -l 2 -s ':' -w 1"#],
        0,
        "\n1:hdr\n\n1:b1\n  \n2:\n3:b2\n\n1:ft\n\n1:b3\n",
    );
    w.check(
        &["-c", r#"printf 'a\n#:#:\nb\n' | nl -p -d '#' -s ':' -w 1; printf 'x\n' | nl -d '' -s ':' -w 1; nl -b bad </dev/null 2>/dev/null; echo "b=$?"; nl -n bad </dev/null 2>/dev/null; echo "n=$?""#],
        0,
        "1:a\n\n2:b\n1:x\nb=1\nn=1\n",
    );

    // 6. sed: 1,$c / $,$c vs /a/,/b/c at EOF, 2-addr q/Q error, q trailing newline, -s boundary, N skipping range
    w.check(
        &["-c", r#"printf 'only\n' | sed '1,$c X'; printf 'only\n' | sed '$,$c X'; printf 'start\nmid\n' | sed '/start/,/end/c X' | wc -c; printf 'a\nb\n' | sed '1,2q' 2>/dev/null; echo "q2=$?"; printf 'a\nb\n' | sed '1,2Q 7' 2>/dev/null; echo "Q2=$?"; printf 'noeol' | sed '1q' | wc -c"#],
        0,
        "X\nX\n0\nq2=1\nQ2=1\n6\n",
    );
    w.check(
        &["-c", r#"printf 'a' >s1; printf 'b' >s2; sed -s '' s1 s2 | od -An -tx1 | tr -s ' '; printf '1\n2\n3\n4\n' | sed -n 'N;1,2p' | tr '\n' ','; echo; printf '1\n2\n3\n4\n' | sed -n '1,2{N;p;}' | tr '\n' ','; echo"#],
        0,
        " 61 0a 62\n1,2,\n1,2,\n",
    );

    // 7. md5sum / sha256sum: --tag roundtrip, comments/blanks with --strict, invalid flag combos
    w.check(
        &["-c", r#"printf 'hi\n' >sm.txt; md5sum --tag sm.txt >sm.tag; printf '\n# comment\n' >>sm.tag; md5sum -c --strict sm.tag; echo "m=$?"; sha256sum --tag sm.txt | sha256sum -c --quiet; echo "s=$?"; md5sum --quiet sm.txt 2>/dev/null; echo "q=$?"; md5sum -c -z sm.tag 2>/dev/null; echo "cz=$?"; printf '# only comment\n' | md5sum -c 2>/dev/null; echo "empty=$?""#],
        0,
        "sm.txt: OK\nm=0\ns=0\nq=1\ncz=1\nempty=1\n",
    );

    // 8. find: signed negative age on future file, strict -size/-type, Emacs -regex + -regextype, LC_ALL=C class, %f trailing slash
    w.check(
        &["-c", r#"mkdir -p ftree; printf 'x' >ftree/a.txt; printf 'x' >ftree/b.txt; printf 'x' >ftree/é.txt; touch -d '2099-01-01 00:00:00 UTC' ftree/future.txt; find ftree/future.txt -mmin -0; find ftree/future.txt -mtime 0 | wc -l; find ftree -size 1Q 2>/dev/null; echo "sz=$?"; find ftree -type fd 2>/dev/null; echo "ty=$?"; find ftree -regex '.*\(a\|b\)\.txt' | sort | tr '\n' ','; echo; LC_ALL=C find ftree -name '[[:alpha:]]*.txt' | sort | tr '\n' ','; echo; find ftree/ -maxdepth 0 -printf '<%f>\n'"#],
        0,
        "ftree/future.txt\n0\nsz=1\nty=1\nftree/a.txt,ftree/b.txt,\nftree/a.txt,ftree/b.txt,ftree/future.txt,\n<ftree/>\n",
    );

    // 9. ls: last sort flag wins (-tS/-St), -v version sort, --group-directories-first with -r, -ul vs -lu, POSIXLY_CORRECT
    w.check(
        &["-c", r#"mkdir -p lsd/sub; printf 'small' >lsd/v1~rc1; printf 'much_bigger_payload' >lsd/v1; touch -d '2020-01-01 00:00:00 UTC' lsd/v1; touch -d '2025-01-01 00:00:00 UTC' lsd/v1~rc1; ls -v lsd | tr '\n' ','; echo; ls -tS lsd/v1 lsd/v1~rc1 | tr '\n' ','; echo; ls -St lsd/v1 lsd/v1~rc1 | tr '\n' ','; echo; ls --group-directories-first -r lsd | tr '\n' ','; echo; ls -ul lsd | awk 'NR>1{print $NF}' | tr '\n' ','; echo; ls -lu lsd | awk 'NR>1{print $NF}' | tr '\n' ','; echo"#],
        0,
        "sub,v1~rc1,v1,\nlsd/v1,lsd/v1~rc1,\nlsd/v1~rc1,lsd/v1,\nsub,v1~rc1,v1,\nsub,v1,v1~rc1,\nsub,v1,v1~rc1,\n",
    );

    // 10. realpath: default AllButLast vs -m/-e/-se, trailing slash on file, --relative-to/--relative-base validation
    w.check(
        &["-c", r#"mkdir -p rpdir; printf 'x' >rpdir/plain; realpath rpdir/new >/dev/null; echo "ok=$?"; realpath rpdir/new/sub 2>/dev/null; echo "miss=$?"; realpath rpdir/plain/ 2>/dev/null; echo "fslash=$?"; realpath -se rpdir/new 2>/dev/null; echo "se=$?"; realpath -s rpdir/new/sub >/dev/null; echo "s=$?"; realpath --relative-to=rpdir/missing/sub rpdir/plain 2>/dev/null; echo "rt=$?"; realpath --relative-to= rpdir/plain 2>/dev/null; echo "rte=$?""#],
        0,
        "ok=0\nmiss=1\nfslash=1\nse=1\ns=0\nrt=1\nrte=1\n",
    );

    #[cfg(unix)]
    {
        // Unix-only verification: filenames with backslash/newline in md5sum, symlinks in ls & realpath
        w.check(
            &["-c", r#"mkdir -p udir/real; ln -s real udir/dlink; ln -s nowhere udir/broken; ls -F udir/dlink; ls -L udir/broken 2>/dev/null; echo "lL=$?"; ls -lL udir 2>/dev/null | grep -c '^l?????????'; realpath udir/broken >/dev/null; echo "rp_dang=$?"; realpath udir/broken/child 2>/dev/null; echo "rp_nest=$?""#],
            0,
            "udir/dlink@\nlL=2\n1\nrp_dang=0\nrp_nest=1\n",
        );
        w.check(
            &["-c", r#"f=$'u\\a\nb'; printf 'data' >"$f"; md5sum "$f" | md5sum -c --quiet; echo "m=$?"; md5sum --tag "$f" | md5sum -c --quiet; echo "t=$?""#],
            0,
            "m=0\nt=0\n",
        );
    }
}

#[test]
fn v106_f938ce1_compat_regressions() {
    let w = Work::new();

    // 7e49830 regression: LC_ALL=C find -regex '.*'
    w.check(
        &["-c", r#"touch f_creg; LC_ALL=C find f_creg -regex '.*'"#],
        0,
        "f_creg\n",
    );

    // FL-01: cd/OLDPWD, pushd/popd/dirs
    w.check(
        &["-c", r#"mkdir -p d1 d2; unset PWD OLDPWD; cd d1; printf "%s|%s\n" "${PWD:+set}" "${OLDPWD+set}"; cd ..; pushd d1 >/dev/null; pushd -n +1; pushd -n missing >/dev/null; printf "n=%s\n" "$(dirs -p | wc -l)""#],
        0,
        "set|\nn=3\n",
    );

    // FL-02/03/04/06: shuf, tr, cut, mktemp
    w.check(
        &["-c", r#"shuf -r -n0 -o empty.shuf; wc -c < empty.shuf; shuf -e a -i 1-2 2>/dev/null; echo "se=$?"; printf 'ab' | tr '[=a=]' X; echo; printf ' 0' | tr '\400' XY; echo; printf 'ab' | tr '[a*]' X 2>/dev/null; echo "tr=$?"; printf 'a\0b\0c\n' | cut -d '' -f2; printf 'a:b:c\n' | cut -d: -f1,3 --output-delimiter='' | od -An -tx1 | tr -s ' '; cut -b1 -f1 </dev/null 2>/dev/null; echo "cut=$?"; mkdir -p mbox; p=$(mktemp -p mbox t.XXXXXX); case "$p" in mbox/t.*) echo "mk=ok";; esac; mktemp a.XXX b.XXX 2>/dev/null; echo "mke=$?""#],
        0,
        "0\nse=1\nXb\nXY\ntr=1\nb\n 61 00 63 0a\ncut=1\nmk=ok\nmke=1\n",
    );

    // FL-07: IFS splitting on unquoted default/alt literals and unquoted $@/$*/arrays
    w.check(
        &["-c", r#"set -f; IFS=,; unset v; set -- ${v:-a,"b,c",d}; printf "d=%s:" "$#"; printf "<%s>" "$@"; echo; set -- ${v:-a\,b,c}; printf "e=%s:" "$#"; printf "<%s>" "$@"; echo; set -- A "" B; set -- $@; printf "at=%s:" "$#"; printf "<%s>" "$@"; echo; set -- A, B; set -- $@; printf "ts=%s:" "$#"; printf "<%s>" "$@"; echo; IFS=" ,"; set -- "" " " ", b"; set -- $@; printf "sp=%s:" "$#"; printf "<%s>" "$@"; echo"#],
        0,
        "d=3:<a><b,c><d>\ne=2:<a,b><c>\nat=3:<A><><B>\nts=3:<A><><B>\nsp=1:<b>\n",
    );

    // FL-08: read trailing non-ws IFS delimiter & escaped -a array
    w.check(
        &["-c", r#"IFS=,; printf 'a,\n' | { read -r a; printf '<%s>\n' "$a"; }; printf 'a,b,\n' | { read -r a b; printf '<%s><%s>\n' "$a" "$b"; }; printf 'a\,b,c\n' | { read -a arr; printf '%s:<%s><%s>\n' "${#arr[@]}" "${arr[0]}" "${arr[1]}"; }"#],
        0,
        "<a>\n<a><b>\n2:<a,b><c>\n",
    );

    // FL-09: parameter @ transforms
    w.check(
        &["-c", r#"unset x; show(){ printf "%s:" "$#"; for a; do printf "<%s>" "$a"; done; echo; }; show "${x@Q}"; show ${x@Q}; x="a b"; show "${x@k}"; show "${x@K}"; declare -a y=([2]=focused); show "${y@A}"; show "${y[2]@k}"; set -- "a b" "" c; show "${@@k}"; LC_ALL=C; z=é; show "${z@U}"; u=$'a\u0085b'; show "${u@Q}""#],
        0,
        "1:<>\n0:\n1:<'a b'>\n1:<'a b'>\n1:<declare -a y>\n1:<'focused'>\n3:<'a b'><''><'c'>\n1:<é>\n1:<$'a\\302\\205b'>\n",
    );

    // FL-10: env & printenv
    w.check(
        &["-c", r#"env -i -- FL_A=demo; env -i0 FL_A=demo | od -An -tx1 | tr -s ' '; env -i -C . 2>/dev/null; echo "c=$?"; env -i FL_A=demo -u FL_A 2>/dev/null; echo "u=$?"; export FL_A=demo; printenv -00 FL_A | wc -c; printenv FL_A -0; echo "pe=$?""#],
        0,
        "FL_A=demo\n 46 4c 5f 41 3d 64 65 6d 6f 00\nc=125\nu=127\n5\ndemo\npe=1\n",
    );

    // FL-11: printf numeric parsing, -0.0, escape warnings, invalid option
    w.check(
        &["-c", r#"printf -- '%u\n' 18446744073709551615; printf -- '%x\n' 0xffffffffffffffff; printf -- '%d\n' -0x8000000000000000; printf -- '%.2f\n' 0x1p2; printf -- '%f\n' -0.0; out=$(printf -- '%d' 0019 2>/dev/null); echo "o=$out:$?"; out=$(printf -- '%.2f' 3.5rest 2>/dev/null); echo "f=$out:$?"; printf -Q hello 2>/dev/null; echo "q=$?""#],
        0,
        "18446744073709551615\nffffffffffffffff\n-9223372036854775808\n4.00\n-0.000000\no=1:1\nf=3.50:1\nq=2\n",
    );

    // FL-12: seq precision, i128, hex float, -f validation, -w
    w.check(
        &["-c", r#"seq 1e-2 1e-2 3e-2 | tr '\n' ','; echo; seq 0 0.1 0.29999999999 | tr '\n' ','; echo; seq 9223372036854775808 9223372036854775809 | tr '\n' ','; echo; seq 9007199254740992.0 1 9007199254740994.0 | wc -l; seq 0x1p-1 0x1p-1 0x1p0 | tr '\n' ','; echo; seq -w 8 3 10; seq -f '%+.1f' 1 1; seq -f '%d' 1 2 2>/dev/null; echo "fd=$?"; seq -w -f '%.1f' 1 2 2>/dev/null; echo "wf=$?""#],
        0,
        "0.01,0.02,0.03,\n0.0,0.1,0.2,\n9223372036854775808,9223372036854775809,\n3\n0.5,1,\n08\n+1.0\nfd=1\nwf=1\n",
    );

    // FL-13: expr BigInt, short-circuit, 00/-00, BRE longest/backref, C/UTF-8 locale
    w.check(
        &["-c", r#"expr -- 9223372036854775807 + 1; expr -- 4294967296 '*' 4294967296; expr -- 1 '|' 1 / 0; expr -- 0 '&' 1 / 0; echo "and=$?"; expr -- 00 >/dev/null; echo "z00=$?"; expr -- aaa : 'a\|aaa'; expr -- abab : '\(ab\)\1'; LC_ALL=C expr -- length 'é中'; LC_ALL=C.UTF-8 expr -- 'é' : '[[:alpha:]]'; expr -- +7 + 0 2>/dev/null; echo "p7=$?""#],
        0,
        "9223372036854775808\n18446744073709551616\n1\n0\nand=1\nz00=1\n3\nab\n5\n1\np7=2\n",
    );

    // FL-14 & FL-15: wc Unicode/NUL/--total/--files0-from & basename/dirname
    w.check(
        &["-c", r#"printf 'a\u2003b\n' | LC_ALL=C.UTF-8 wc -w; printf '\0\n' | wc -w; printf 'a\n' >w1; printf 'b\nc\n' >w2; wc -l --total=only w1 w2; printf 'w1\0w2\0' | wc -c --files0-from=- | tr '\n' '|'; echo; basename -zs.txt a.txt | tr '\0' '\n'; basename dir/a -s; basename a b c 2>/dev/null; echo "be=$?"; dirname -zz a/b c/d | tr '\0' ','; echo; POSIXLY_CORRECT=1 dirname a/b -z | tr '\n' ','; echo"#],
        0,
        "2\n1\n3\n2 w1|4 w2|6 total|\na\na\nbe=1\na,c,\na,.,\n",
    );

    // Prior f938ce1 groups: POSIX special builtins, umask/ulimit, diff/cmp, mkdir/rmdir, touch, du, base64, comm, od
    w.check(
        &["-c", r#"set -o posix; v=old; v=new :; echo "c=$v"; v=old; v=new export pinned=1; echo "e=$v/$pinned"; ( . ./no_such_file_xyz 2>/dev/null; echo bad ); echo "dot=$?""#],
        0,
        "c=new\ne=new/1\ndot=1\n",
    );
    w.check(
        &["-c", r#"umask 022; umask u=rwx,g=rx,o=; umask; ulimit -z 2>/dev/null; echo "ul=$?""#],
        0,
        "0027\nul=2\n",
    );
    w.check(
        &["-c", r#"printf '\351\n' >dL; printf '\350\n' >dR; diff -q dL dR >/dev/null; echo "dq=$?"; printf 'x\0\n' >nL; printf 'x' >nR; diff -aq nL nR >/dev/null; echo "daq=$?"; mkdir -p cD cE; cmp -s cD cE 2>/dev/null; echo "cd=$?"; printf abc | cmp - -; echo "css=$?"; mkdir --mode=bad bdir 2>/dev/null; echo "mk=$?"; mkdir -p r1/r2 && rmdir -pv r1/r2; printf 'AB==YQ==' | base64 -d 2>/dev/null | wc -c; printf 'a\nc\n' >cmL; printf 'b\nc\n' >cmR; comm --output-delimiter '|' cmL cmR | tr '\n' ','; echo; printf abcd | od -An -j0x2 -tx1 | tr -s ' '; mkdir -p duD; du -as duD 2>/dev/null; echo "du=$?""#],
        0,
        "dq=1\ndaq=1\ncd=2\ncss=0\nmk=1\nrmdir: removing directory, 'r1/r2'\nrmdir: removing directory, 'r1'\n1\na,|b,||c,\n 63 64\ndu=1\n",
    );
}

#[test]
fn v107_6234198_audit_regressions() {
    let w = Work::new();

    // F01: tee --output-error=exit / exit-nopipe / warn / warn-nopipe
    w.check(
        &["-c", r#"mkdir -p tdir; printf seed >tout; printf new | tee --output-error=exit tdir tout >/dev/null 2>/dev/null; echo "e=$?:$(cat tout)"; printf seed >tout; printf new | tee --output-error=exit-nopipe tdir tout >/dev/null 2>/dev/null; echo "en=$?:$(cat tout)"; printf seed >tout; printf new | tee --output-error=warn tdir tout >/dev/null 2>/dev/null; echo "w=$?:$(cat tout)"; printf seed >tout; printf new | tee --output-error=warn-nopipe tdir tout >/dev/null 2>/dev/null; echo "wn=$?:$(cat tout)""#],
        0,
        "e=1:seed\nen=1:seed\nw=1:new\nwn=1:new\n",
    );

    // F02: cmp overflow skips, lowercase k/kB suffixes, reject c/w/b, leading space, +0/-0, hex/octal
    w.check(
        &["-c", r#"printf x >cL; printf y >cR; cmp cL cR 18446744073709551615 18446744073709551615 2>/dev/null; echo "ov1=$?"; cmp cL cR 9223372036854775808 9223372036854775808 2>/dev/null; echo "ov2=$?"; cmp -i 9223372036854775808 cL cR 2>/dev/null; echo "ov3=$?"; printf abc >cA; printf xbc >cB; cmp -i ' +1' cA cB; echo "sp=$?"; cmp -i -0 cA cA; echo "z=$?"; cmp -n 1k cA cA; echo "k=$?"; cmp -n 1kB cA cA; echo "kb=$?"; cmp -n 1b cA cA 2>/dev/null; echo "b=$?""#],
        0,
        "ov1=2\nov2=2\nov3=2\nsp=0\nz=0\nk=0\nkb=0\nb=2\n",
    );

    // F03: base64 --wrap / -w with leading +, whitespace, -0
    w.check(
        &["-c", r#"printf abcde | base64 --wrap=+4 | tr '\n' '|'; echo; printf abcde | base64 -w +004 | tr '\n' '|'; echo; printf a | base64 -w ' 4' | tr '\n' '|'; echo; printf a | base64 -w -0; echo; printf a | base64 -w +0; echo"#],
        0,
        "YWJj|ZGU=|\nYWJj|ZGU=|\nYQ==|\nYQ==\nYQ==\n",
    );

    // POSIX redirection brace expansion
    w.check(
        &["-c", r#"printf keep >'{x,y}'; set -o posix; v="a b"; printf NEW > "$v"; printf NEW > $v; printf NEW > {x,y} 2>/dev/null; echo "r=$?:$(cat '{x,y}')"; printf NEW >> {x,y} 2>/dev/null; echo "a=$?"; printf NEW >| {x,y} 2>/dev/null; echo "c=$?""#],
        0,
        "r=1:keep\na=1\nc=1\n",
    );

    // unset clustered options, -nv/-vn, -v -f conflict, unknown opt, scalar subscripts
    w.check(
        &["-c", r#"x=old; declare -n ref=x; unset -nv ref; echo "nv=$?:${x-u}:${ref-u}"; declare -n ref=x; unset -vn ref; echo "vn=$?:${x-u}:${ref-u}"; x=sc; unset -nv x; echo "nvsc=$?:$x"; f() { :; }; unset -vf f 2>/dev/null; echo "vf=$?"; unset -z x 2>/dev/null; echo "z=$?:$x"; unset 'x[2]' 2>/dev/null; echo "s2=$?:$x"; unset 'x[-1]' 2>/dev/null; echo "sm1=$?:$x"; unset 'x[@]' 2>/dev/null; echo "sat=$?:$x"; unset 'x[0]'; echo "s0=$?:${x-u}"; readonly rx=1; unset -n rx 2>/dev/null; echo "ro=$?:$rx""#],
        0,
        "nv=0:old:u\nvn=0:old:u\nnvsc=0:sc\nvf=1\nz=2:sc\ns2=1:sc\nsm1=1:sc\nsat=1:sc\ns0=0:u\nro=1:1\n",
    );

    // mv -t/-T conflict, --update=none-fail vs -n/-f/-i, --backup, -S, --strip-trailing-slashes
    w.check(
        &["-c", r#"mkdir -p mtd; printf SRC >ms; printf DST >md; mv -t mtd -T ms 2>/dev/null; echo "c1=$?"; mv --update=none-fail -f ms md 2>/dev/null; echo "nf=$?:$(cat md)"; mv --update=none-fail -n ms md 2>/dev/null; echo "nn=$?:$(cat md)"; mv -S .bak -b ms md; echo "bk=$?:$(cat md):$(cat md.bak)"; printf A >m1; ln m1 m2; mv -n m1 m2 2>/dev/null; echo "hl=$?""#],
        0,
        "c1=1\nnf=1:DST\nnn=0:DST\nbk=0:SRC:DST\nhl=0\n",
    );

    // test / [ / [[ -ef hardlinks and empty path for -ef/-nt/-ot
    w.check(
        &["-c", r#"printf hi >tf1; ln tf1 tf2; test tf1 -ef tf2; echo "hl=$?"; [[ tf1 -ef tf2 ]]; echo "hl2=$?"; test '' -ef .; echo "e1=$?"; [[ '' -ef . ]]; echo "e2=$?"; test '' -nt tf1; echo "nt=$?"; test '' -ot tf1; echo "ot=$?""#],
        0,
        "hl=0\nhl2=0\ne1=1\ne2=1\nnt=1\not=0\n",
    );

    // paste parallel mode: missing file does not consume stdin
    w.check(
        &["-c", r#"printf 'one\ntwo\n' | { paste - no_such_paste_file 2>/dev/null; echo "rc=$?"; cat; }"#],
        0,
        "rc=1\none\ntwo\n",
    );

    // EXIT trap self-replacement & POSIX top-level invalid return
    w.check(
        &["-c", r#"(trap 'echo first; trap "echo second" EXIT' EXIT; exit 7); echo "sub=$?"; v=$(trap 'echo c1; trap "echo c2" EXIT' EXIT; exit 5); echo "cs=$?:$v""#],
        0,
        "first\nsub=7\ncs=5:c1\n",
    );
    w.check(&["-c", r#"set -o posix; trap 'return 9' EXIT; true"#], 2, "");

    // touch -r + -d combined relative base (including across DST) & leading UTC timezone
    w.check(
        &["-c", r#"touch -d '@1200000000' tref; touch -r tref -d '2 seconds' tout; date -u -r tout +%s; TZ=America/New_York touch -d 'UTC 2024-01-01' tutc; date -u -r tutc +%s; touch -d '@1300000000' tdst; TZ=America/New_York touch -r tdst -d '-1 day' tdst2; date -u -r tdst2 +%s"#],
        0,
        "1200000002\n1704067200\n1299913600\n",
    );

    // nproc OMP_NUM_THREADS/OMP_THREAD_LIMIT/--, uname --/-p/-i, sleep --/hex/ws
    w.check(
        &["-c", r#"export OMP_NUM_THREADS=' 2,3 '; nproc --; export OMP_THREAD_LIMIT=1; nproc; unset OMP_NUM_THREADS OMP_THREAD_LIMIT; uname -- >/dev/null; echo "u=$?"; uname -p; uname -i; sleep --; echo "s0=$?"; sleep ' 0.001s'; echo "s1=$?"; sleep 0x1p-10s; echo "s2=$?"; sleep -- -0; echo "s3=$?"; sleep 0 -- --help 2>/dev/null; echo "s4=$?""#],
        0,
        "2\n1\nu=0\nunknown\nunknown\ns0=0\ns1=0\ns2=0\ns3=0\ns4=1\n",
    );

    // type clustered flags, -f, -P, --, func body, command -v mixed, hash
    w.check(
        &["-c", r#"type -- read; type -P read 2>/dev/null; echo "pr=$?"; widget() { :; }; type -t -f widget 2>/dev/null; echo "tf=$?"; type widget | head -n 2; command -v read missing_xyz_99; echo "cv=$?"; hash missing_xyz_99 2>/dev/null; echo "hm=$?"; hash -p /bin/demo demo; hash -t demo; hash -d demo; hash -t demo 2>/dev/null; echo "hd=$?""#],
        0,
        "read is a shell builtin\npr=1\ntf=1\nwidget is a function\nwidget () \nread\ncv=0\nhm=1\n/bin/demo\nhd=1\n",
    );

    // wait POSIX re-wait = 127, wait -p array subscript
    w.check(
        &["-c", r#"set -o posix; (exit 7) & pid=$!; wait "$pid"; echo "w1=$?"; wait "$pid" 2>/dev/null; echo "w2=$?"; (exit 3) & pid2=$!; wait -p 'wp[1]' "$pid2"; echo "wp=$?:$([ "${wp[1]}" = "$pid2" ] && echo ok)""#],
        0,
        "w1=7\nw2=127\nwp=3:ok\n",
    );

    // printf -v NUL truncation & %Q
    w.check(
        &["-c", r#"printf -v pv -- 'A\000B'; printf '%s\n' "$pv" | wc -c; printf -v pq -- 'pre:%2.3Q' 'a b'; printf '<%s>\n' "$pq"; declare -i pi=2; printf -v pi -- 'A\000B'; echo "pi=$?:$pi""#],
        0,
        "2\n<pre:a\\ b>\npi=0:0\n",
    );

    // getopts OPTERR=0, loud missing unset OPTARG, readonly, bad-dest advance, OPTIND clamp, ::
    w.check(
        &["-c", r#"OPTERR=0; set -- -z; getopts a o 2>ge; echo "q=$?:$o:$(wc -c < ge | tr -d ' ')"; OPTIND=1; set -- -a val -b; getopts a:b: o; getopts a:b: o 2>/dev/null; echo "lm=$?:$o:${OPTARG-U}"; OPTIND=1; set -- -a -b; getopts ab 'o[1]' 2>/dev/null; r1=$?; getopts ab o; echo "bd=$r1:$?:$o:$OPTIND"; OPTIND=5; set -- -a; getopts a o; echo "cl=$?:$OPTIND"; OPTIND=1; set -- -b; getopts ::b: o; echo "dc=$?:$o:<${OPTARG-U}>""#],
        0,
        "q=0:?:0\nlm=0:?:U\nbd=1:0:b:3\ncl=1:2\ndc=0:::<>\n",
    );
    w.check(
        &["-c", r#"set -- -a; readonly ro_o=held; getopts a ro_o 2>/dev/null; echo "ro=$?:$ro_o:$OPTIND""#],
        0,
        "ro=2:held:2\n",
    );

    // mapfile whitespace numeric args & u32 wrap
    w.check(
        &["-c", r#"printf 'one\ntwo\nthree\n' | { mapfile -t -O 4294967295 a; echo "$?:${a[4294967295]}:${a[0]}:${a[1]}"; }; printf 'x\ny\n' | { mapfile -t -n ' 1 ' b; echo "$?:${#b[@]}:${b[0]}"; }"#],
        0,
        "0:one:two:three\n0:1:x\n",
    );

    // umask 0..0o7777 and umask -S with mode
    w.check(
        &["-c", r#"umask 022; umask 1077; echo "rc=$?"; umask; umask -S 027; umask -Sp 022"#],
        0,
        "rc=0\n0077\nu=rwx,g=rx,o=\nu=rwx,g=rx,o=rx\n",
    );

    // nl overflow + C.UTF-8 -bp^.$ on NUL/0xff, comm equal-only unsorted, cut -c in C locale, od --endian/float/align, tail -2q, tr octal warn
    w.check(
        &["-c", r#"printf 'a\nb\n' | nl -v9223372036854775807 2>/dev/null; echo "nlov=$?"; printf '\0\n\377\na\n' | LC_ALL=C.UTF-8 nl -bp'^.$' | tr '\0\377' 'ZX'; printf 'b\na\n' >cm1; printf 'b\na\n' >cm2; comm cm1 cm2 >/dev/null 2>cme; echo "cm=$?:$(wc -c < cme | tr -d ' ')"; printf '\303\251a\n' | LC_ALL=C cut -c1 | od -An -tx1 | tr -d ' \n'; echo; printf 'AB' | od -An --endian=big -tx2 | tr -d ' \n'; echo; printf 'a' | od -An -tf4 | tr -d ' \n'; echo; printf 'AB' | od -An -tx1 -to2 | tr '\n' '|'; echo; printf 'a\nb\n' | tail -2q 2>/dev/null; echo "t2q=$?"; printf '0' | tr '\400' AB 2>tre; grep -q 'ambiguous octal escape' tre && echo "tr=warn""#],
        0,
        "9223372036854775807\ta\nnlov=1\n       Z\n       X\n     1\ta\ncm=0:0\nc30a\n4142\n1.36e-43\n  41 42| 041101|\nt2q=1\nBtr=warn\n",
    );

    // realpath -s / -L / -se checks
    w.check(
        &["-c", r#"mkdir -p rpbase; printf x >rpplain; realpath -s rpplain/ 2>/dev/null; echo "r1=$?"; realpath -s rpplain/file 2>/dev/null; echo "r2=$?"; realpath -s rpbase/new/../x 2>/dev/null; echo "r3=$?"; realpath -L rpbase/new/../x 2>/dev/null; echo "r4=$?"; realpath -s rpbase/new/file >/dev/null; echo "r5=$?""#],
        0,
        "r1=1\nr2=1\nr3=1\nr4=1\nr5=0\n",
    );

    #[cfg(unix)]
    {
        // Linux-specific: realpath backslash filename, touch -h symlink/dangling, mv -u symlink mtime, uname real nodename
        w.check(
            &["-c", r#"mkdir -p rpx && printf a > 'rpx/x\y' && mkdir -p rpx/x && printf b > rpx/x/y && realpath --relative-to=rpx 'rpx/x\y'"#],
            0,
            "x\\y\n",
        );
        w.check(
            &["-c", r#"ln -s no_such_target dang && touch -h -d '@1234567890' dang && echo ok"#],
            0,
            "ok\n",
        );
        w.check(
            &["-c", r#"printf PAY >pay; printf SRC >msrc; ln -s pay mdst; touch -h -d '@1000000000' mdst; touch -d '@1200000000' msrc; touch -d '@1300000000' pay; mv -u msrc mdst; cat mdst"#],
            0,
            "SRC",
        );
        w.check(
            &["-c", r#"HOSTNAME=fake_host_99 uname -n | grep -vq '^fake_host_99$' && echo ok"#],
            0,
            "ok\n",
        );
    }
}

#[test]
fn perf_streaming_and_linear_diff_regressions() {
    let w = Work::new();

    // 1. diff: -q streaming & ignore flags + linear-space Myers across large & repeated inputs + -U 0
    w.check(
        &[
            "-c",
            r#"
seq 1 3000 > dA
cp dA dB
diff -q dA dB; echo "qeq=$?"
sed '1500s/1500/1500_X/' dA > dC
diff -q dA dC >/dev/null; echo "qne=$?"
printf 'hello  world\n\nfoo\r\n' > diA
printf 'HELLO world\nFOO\n' > diB
diff -q -i -b -B --strip-trailing-cr diA diB; echo "qign=$?"
diff -U 0 dA dC | grep -E '^(@@|-1500|\+1500)'
seq 1 400 | awk '{print "tok_" ($1 % 17)}' > rA
seq 1 400 | awk '{if ($1 % 29 == 0) print "EDIT_" $1; else print "tok_" (($1 + 3) % 17)}' > rB
diff -u rA rB | grep -c '^[-+]' | awk '{print ($1 > 20 ? "rep=ok" : "rep=bad")}'
"#,
        ],
        0,
        "qeq=0\nqne=1\nqign=0\n@@ -1500 +1500 @@\n-1500\n+1500_X\nrep=ok\n",
    );

    // 2. head/tail seekable (>128 KiB) vs pipe parity
    w.check(
        &[
            "-c",
            r#"
seq -w 1 15000 > big15k
cmp <(tail -n 7 big15k) <(cat big15k | tail -n 7); echo "tn=$?"
cmp <(tail -c 99 big15k) <(cat big15k | tail -c 99); echo "tc=$?"
cmp <(tail -n +14995 big15k) <(cat big15k | tail -n +14995); echo "tp=$?"
cmp <(head -n -14995 big15k) <(cat big15k | head -n -14995); echo "hn=$?"
cmp <(head -c -89950 big15k) <(cat big15k | head -c -89950); echo "hc=$?"
tail -n 3 big15k | tr '\n' ','
echo
head -n -14997 big15k | tr '\n' ','
echo
"#,
        ],
        0,
        "tn=0\ntc=0\ntp=0\nhn=0\nhc=0\n14998,14999,15000,\n00001,00002,00003,\n",
    );

    // 3. tac >64 KiB chunk boundary: single-byte and overlapping multi-byte separators (seekable vs pipe parity)
    w.check(
        &[
            "-c",
            r#"
seq -w 1 15000 > tbig
cmp <(tac tbig) <(cat tbig | tac); echo "tac1=$?"
# Build >65536 bytes with overlapping 'aa' straddling 65536 boundary
awk 'BEGIN{for(i=0;i<6553;i++) printf "0123456789"; printf "xaaab_end"}' > tov
cmp <(tac -s aa tov) <(cat tov | tac -s aa); echo "tac_ov=$?"
cmp <(tac -b -s aa tov) <(cat tov | tac -b -s aa); echo "tac_bov=$?"
"#,
        ],
        0,
        "tac1=0\ntac_ov=0\ntac_bov=0\n",
    );

    // 4. uniq, nl, fold streaming over >128 KiB
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{for(i=1;i<=10000;i++){printf "k%05d\n", int((i-1)/2)}}' > ubig
uniq -c ubig | wc -l
uniq -d ubig | wc -l
uniq -u ubig | wc -l
uniq --all-repeated=separate ubig | wc -l
nl -ba -w4 -nrz -s: ubig | tail -n 1
awk 'BEGIN{for(i=0;i<2000;i++) print "abcdefghijklmnopqrstuvwxyz 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ"}' > fbig
fold -w 20 fbig | wc -l
fold -sw 20 fbig | head -n 2 | tr '\n' '|'
echo
"#,
        ],
        0,
        "5000\n5000\n0\n14999\n10000:k04999\n8000\nabcdefghijklmnopqrst|uvwxyz 0123456789 |\n",
    );

    // 5. paste, comm, join, split streaming over >64 KiB
    w.check(
        &[
            "-c",
            r#"
seq -w 1 10000 > s1
seq -w 5001 15000 > s2
paste -d: s1 s2 | tail -n 1
printf 'a\nb\nc\n' | paste - - | tr '\n' '|'
echo
comm -12 s1 s2 | wc -l
comm --total s1 s2 | tail -n 1 | tr '\t' ','
awk 'BEGIN{for(i=1;i<=5000;i++) printf "k%05d,A%d\n", i, i}' > j1
awk 'BEGIN{for(i=1;i<=5000;i++) { printf "k%05d,B%d\n", i, i; if (i==2500) printf "k%05d,B2500_dup\n", i }}' > j2
join -t, j1 j2 | wc -l
join -t, -o auto -e NA -a 1 <(printf 'k1,a\nk2,b\n') <(printf 'k1,x,y\n') | tr '\n' '|'
echo
join -t, --header <(printf 'id,v1\nk1,a\n') <(printf 'id,v2\nk1,b\n') | tr '\n' '|'
echo
mkdir -p spdir
split -l 2500 s1 spdir/p_
ls spdir | wc -l
cat spdir/p_* | cmp - s1; echo "spl=$?"
mkdir -p spempty
: > emptyf
split -b 100 emptyf spempty/e_
ls spempty | wc -l
"#,
        ],
        0,
        "10000:15000\na\tb|c\t|\n5000\n5000,5000,5000,total\n5001\nk1,a,x,y|k2,b,NA,NA|\nid,v1,v2|k1,a,b|\n4\nspl=0\n0\n",
    );

    // 6. base64 -d & od streaming over >64 KiB
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{for(i=0;i<2000;i++) printf "0123456789abcdef0123456789ABCDEF\n"}' > rawb
base64 rawb > encb
base64 -d encb | cmp - rawb; echo "b64=$?"
printf '@@@@' >> encb
base64 -d encb >/dev/null 2>/dev/null; echo "b64err=$?"
printf 'hello\0world\0ab\0longstring\0' > sbin
od -An -S 4 sbin | tr '\n' ','
echo
od -j 65967 -N 16 -An -tx1 rawb | tr -s ' '
od -j 66000 -An -tx1 rawb; echo "odeof=$?"
printf 'AAAAAAAAAAAAAAAA' > rep16
cat rep16 rep16 rep16 > rep48
od -tx1 rep48 | grep -c '^\*$'
"#,
        ],
        0,
        "b64=0\nb64err=1\nhello,world,longstring,\n 30 31 32 33 34 35 36 37 38 39 61 62 63 64 65 66\nodeof=0\n1\n",
    );

    // 7. sort -n parallel packed sort (>32,768 lines) + edge cases (-0.0, negatives, floats, >15 digits, -u, -s, -r)
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{for(i=40000;i>=1;i--) print ((i*7919) % 40000) - 20000}' | sort -n | awk 'NR==1{a=$0} NR==40000{b=$0} {if(NR>1 && $0+0 < p+0) bad=1; p=$0} END{print a, b, bad+0}'
printf -- '-0.0\n0\n-10.5\n-2\n9999999999999999\n9999999999999991\n1.25\n1.2\n' | sort -n | tr '\n' ','
echo
printf '2 b\n2 a\n1 z\n' | sort -ns -k1,1 | tr '\n' '|'
echo
printf '2 b\n2 a\n1 z\n' | sort -nu -k1,1 | tr '\n' '|'
echo
"#,
        ],
        0,
        "-20000 19999 0\n-10.5,-2,-0.0,0,1.2,1.25,9999999999999991,9999999999999999,\n1 z|2 b|2 a|\n1 z|2 b|\n",
    );
}

#[test]
fn v109_audit_regressions() {
    let w = Work::new();

    // 1. P0 & v1.0.9 regressions: uniq in-place, od -j shared stdin / -N 0 / -S conflict, tac >300 KiB + shared stdin
    w.check(
        &[
            "-c",
            r#"
printf 'a\na\nb\nb\n' > uip
uniq uip uip
tr '\n' ',' < uip; echo
printf '0123456789' > odin
{ od -j 20 -An -tx1 2>/dev/null; echo "odrc=$?"; cat; } < odin
od -N 0 no_such_od_file 2>/dev/null; echo "odn0=$?"
od no_such_od_file >od_out 2>/dev/null; echo "odmiss=$?:$(wc -c < od_out | tr -d ' ')"
printf 'abc\0' | od -S 1 -tx1 >/dev/null 2>/dev/null; echo "odsc=$?"
printf 'a\nb\n' > tsh
{ tac - >/dev/null; cat; } < tsh; echo "tsh=done"
awk 'BEGIN{for(i=1;i<=35000;i++) printf "line%06d\n", i}' > tac300k
cmp <(tac tac300k) <(cat tac300k | tac); echo "tac300k=$?"
"#,
        ],
        0,
        "a,b,\nodrc=1\nodn0=1\nodmiss=1:0\nodsc=1\ntsh=done\ntac300k=0\n",
    );

    // 2. split: auto-extending suffix width, -a exhaustion, --numeric-suffixes=FROM, -e, -n chunks, bundled flags
    w.check(
        &[
            "-c",
            r#"
mkdir -p sp1 sp2 sp3 sp4 sp5
seq 1 92 | split -d -l 1 - sp1/d_
ls sp1/d_89 sp1/d_9000 sp1/d_9001 >/dev/null && echo "dext=ok"
seq 1 652 | split -l 1 - sp2/a_
ls sp2/a_yz sp2/a_zaaa sp2/a_zaab >/dev/null && echo "aext=ok"
seq 1 11 | split -d -a 1 -l 1 - sp3/x_ 2>/dev/null; echo "exh=$?"
printf 'a\nb\n' | split --numeric-suffixes=5 -l 1 - sp4/n_
ls sp4/n_05 sp4/n_06 >/dev/null && echo "nfrom=ok"
printf 'abcdef' | split -n 2/3 -; echo
printf 'a\nb\nc\n' | split -n l/2 - sp5/l_
printf 'a\nb\nc\n' | split -n r/1/2 - | tr '\n' ','; echo
printf '' | split -e -n 3 - sp5/e_
echo "elide=$(ls sp5/e_* 2>/dev/null | wc -l | tr -d ' ')"
"#,
        ],
        0,
        "dext=ok\naext=ok\nexh=1\nnfrom=ok\ncd\na,c,\nelide=0\n",
    );

    // 3. diff: -q binary message, -ru subdir header, Myers shift_boundaries alignment, -q stdin/-i/-w streaming
    w.check(
        &[
            "-c",
            r#"
printf 'a\0b' > db1; printf 'a\0c' > db2
diff -q db1 db2
mkdir -p dr1 dr2; printf 'x\n' > dr1/f; printf 'y\n' > dr2/f
diff -ru dr1 dr2 | head -n 1
printf 'a\nb\nc\nb\nd\n' > dm1; printf 'a\nb\nd\n' > dm2
diff -u dm1 dm2 | grep -E '^(@@|[-+][^-+])'
printf 'Hello  World\n' > dn1; printf 'hello world\n' > dn2
diff -q -i -b dn1 dn2; echo "qib=$?"
printf 'Hello  World\n' | diff -q - dn1; echo "qst=$?"
"#,
        ],
        0,
        "Files db1 and db2 differ\ndiff -ru dr1/f dr2/f\n@@ -1,5 +1,3 @@\n-c\n-b\nqib=0\nqst=0\n",
    );

    // 4. sort & join: 64-bit -n / -nu, -g NaN/inf/non-num, -t multi-char reject, -f/-k2,2/-m; join -i / order check / -z
    w.check(
        &[
            "-c",
            r#"
printf '9007199254740993\n9007199254740992\n9007199254740994\n' | sort -n | tr '\n' ','
echo
printf '9007199254740993\n9007199254740992\n' | sort -nu | wc -l | tr -d ' '
printf 'inf\n-inf\nNaN\nabc\n0\n-1\n1\n' | sort -g | tr '\n' ','
echo
printf 'a\n' | sort -t ab 2>/dev/null; echo "t2=$?"
printf 'b\nA\nc\n' | sort -f | tr '\n' ','
echo
printf '1 z\n2 a\n3 m\n' | sort -k2,2 | tr '\n' '|'
echo
printf '1\n3\n' > sm1; printf '2\n4\n' > sm2; sort -m sm1 sm2 | tr '\n' ','
echo
printf 'Ab 1\n' > ji1; printf 'ab 2\n' > ji2; join -i ji1 ji2
printf 'b 1\na 2\n' > ju1; printf 'a 3\nb 4\n' > ju2
join ju1 ju2 >/dev/null 2>/dev/null; echo "ju=$?"
join --nocheck-order ju1 ju2 >/dev/null 2>/dev/null; echo "jnc=$?"
printf 'a 1\0b 2\0' > jz1; printf 'a x\0b y\0' > jz2; join -z jz1 jz2 | tr '\0' '|'
echo
"#,
        ],
        0,
        "9007199254740992,9007199254740993,9007199254740994,\n2\nabc,NaN,-inf,-1,0,1,inf,\nt2=2\nA,b,c,\n2 a|3 m|1 z|\n1,2,3,4,\nAb 1 2\nju=1\njnc=0\na 1 x|b 2 y|\n",
    );

    // 5. sed, grep, awk, xargs, ls compatibility fixes
    w.check(
        &[
            "-c",
            r#"
printf 'foo\nbar\n' | sed '/foo/i INS' | tr '\n' ','
echo
printf 'a\nb\n' | sed 'N;s/^b/B/M' | tr '\n' ','
echo
printf 'alpha' > sn1; printf 'beta\n' > sn2; sed 's/a/A/' sn1 sn2 | tr '\n' '|'
echo
printf '(alpha)\n-v\nuser@example.com\nc++\n$5\n' | grep -w '(alpha)'
printf 'x -v y\n-vw\n' | grep -Fw -- '-v'
printf 'a\nb\nc\n' | grep -A0 --no-group-separator -e a -e c | tr '\n' ','
echo
printf 'a\nb\nc\n' | grep -A0 --group-separator=SEP -e a -e c | tr '\n' ','
echo
printf 'a\nb\na\n' | grep -c '^a$'
awk 'END{print "end"}' no_such_awk_f 2>/dev/null; echo "awkrc=$?"
awk 'BEGIN{print 10000000000000000 + 0}'
printf 'a:b c\n' | awk '{FS=":"; print $1, $2}'
printf 'Hello\n' | awk 'BEGIN{IGNORECASE=1} /hello/{print index("Hello","LO"), split("aXb",p,"[x]")}'
printf "'unclosed" | xargs echo nope 2>/dev/null; echo "xqu=$?"
printf 'a\nb\n' > xa.txt; xargs -a xa.txt --max-args=1 echo | tr '\n' ','
echo
mkdir -p lsd; printf 'x' > lsd/a.txt; printf 'y' > lsd/b.log
ls -m lsd; ls -Q lsd | tr '\n' ','; echo; ls -I '*.log' lsd
"#,
        ],
        0,
        "INS,foo,bar,\na,B,\nAlpha|betA|\n(alpha)\nx -v y\na,c,\na,SEP,c,\n2\nawkrc=2\n10000000000000000\na:b c\n4 2\nxqu=1\na,b,\na.txt, b.log\n\"a.txt\",\"b.log\",\na.txt\n",
    );

    // 6. Shell language, error recovery (SC-01..21, R-01..12, F12), and fast expansion/regex
    w.write("lib_sc.sh", "libfn() { printf '%s|%s|%s\n' \"${BASH_SOURCE[*]}\" \"${BASH_LINENO[*]}\" \"${FUNCNAME[*]}\"; caller 0; }\n");
    w.write("env_hook.sh", "ENV_HOOK_VAR=loaded\n");
    w.write(
        "script_sc.sh",
        r#"
echo before
x=$((1/0)) 2>/dev/null
echo after:$?
echo ${x!} 2>/dev/null
echo after_badsubst:$?
. ./lib_sc.sh
libfn
"#,
    );
    w.check(
        &["script_sc.sh"],
        0,
        "before\nafter:1\nafter_badsubst:1\n./lib_sc.sh script_sc.sh|8 0|libfn main\n8 main script_sc.sh\n",
    );
    w.check(
        &[
            "-c",
            r#"
x=1; declare -n r=x; [[ -R r ]] && test -R r && echo "nref=ok"
! [[ -R x ]] && ! test -R x && echo "plain=ok"
f(){ echo "exp:$1"; }; export -f f; "$BASH" -c 'f ok'
declare -f f | tr '\n' '|'
echo
g(){ local a=1; local | grep -q '^declare -x PATH=' && echo leaked || echo locals_only; }; g
shopt -o -q pipefail; echo "po0=$?"; set -o pipefail; shopt -o -q pipefail; echo "po1=$?"
set +o | grep -q '^set -o pipefail$' && echo "setpo=ok"
set +B; echo {a,b}; set -B; echo {a,b}
shopt -s xpg_echo; printf '<%s>\n' "$(echo 'a\tb')" | grep -q $'\t' && echo "xpg=ok"
shopt -q globasciiranges; echo "gar=$?"
[[ $PPID =~ ^[0-9]+$ && $SRANDOM =~ ^[0-9]+$ ]] && echo "vars=ok"
[[ :$SHELLOPTS: == *:pipefail:* ]] && [[ -n $BASH_EXECUTION_STRING ]] && echo "opts=ok"
SECONDS=100; (( SECONDS >= 100 )) && echo "sec=ok"
(for i in 1 2; do echo $i; break abc 2>/dev/null; echo no; done; echo done); echo "brk=$?"
for i in 1; do (break 2>/dev/null; echo sub_in); done
declare -A h=(["a b"]="x y"); declare -p h
times | wc -l | tr -d ' '
trap 'echo "D:$BASH_COMMAND"' DEBUG; z=1; trap - DEBUG
set -T; trap 'echo "R:$?"' RETURN; rf(){ return 4; }; rf; echo "rf=$?"; trap - RETURN; set +T
echo one two >/dev/null; y=abc; echo "u=[$_]"
command_not_found_handle(){ echo "cnf:$*"; return 127; }; no_such_cmd_xyz a b; echo "cnfrc=$?"
printf 'hi\n' | { read -r -e -i init v; echo "ri=$v"; }
trap 'echo hi' INT; trap -p INT | wc -l | tr -d ' '; trap - INT
printf '%d' '' >/dev/null 2>/dev/null; echo "pf0=$?"
s=abracadabra; echo "${s//a/X}|${s/#ab/Z}|${s/%ra/Q}|${s#*b}|${s%b*}|${s%%b*}|${s%*b}"
shopt -u nocasematch; [[ abc =~ ^ABC$ ]]; echo "re0=$?"
shopt -s nocasematch; [[ abc =~ ^ABC$ ]]; echo "re1=$?"
"#,
        ],
        0,
        concat!(
            "nref=ok\nplain=ok\nexp:ok\n",
            "f () |{ |    echo \"exp:$1\"|}|\n",
            "locals_only\npo0=1\npo1=0\nsetpo=ok\n",
            "{a,b}\na b\nxpg=ok\ngar=0\nvars=ok\nopts=ok\nsec=ok\n",
            "1\nbrk=2\nsub_in\n",
            "declare -A h=([\"a b\"]=\"x y\" )\n",
            "2\n",
            "D:z=1\nD:trap - DEBUG\n",
            "R:0\nrf=4\n",
            "u=[]\n",
            "cnf:no_such_cmd_xyz a b\ncnfrc=127\n",
            "ri=hi\n1\npf0=1\n",
            "XbrXcXdXbrX|Zracadabra|abracadabQ|racadabra|abracada|a|abracadabra\n",
            "re0=1\nre1=0\n",
        ),
    );
    w.check_env(
        &["-c", "echo \"hook=$ENV_HOOK_VAR\""],
        &[("BASH_ENV", "env_hook.sh")],
        0,
        "hook=loaded\n",
    );
}

#[test]
fn v109_post_audit_regressions() {
    let w = Work::new();

    // 1. P0 xargs batching & OS command-line limit, in-proc echo/applets, checkhash, mv --backup, cp flags
    std::fs::create_dir_all(w.0.join("ch1")).unwrap();
    std::fs::create_dir_all(w.0.join("ch2")).unwrap();
    w.write("ch1/mych", "#!/bin/sh\necho A\n");
    w.write("ch2/mych", "#!/bin/sh\necho B\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for rel in ["ch1/mych", "ch2/mych"] {
            std::fs::set_permissions(w.0.join(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    w.check(
        &[
            "-c",
            r#"
seq 100000 109999 | xargs echo | wc -c | tr -d ' '
seq 1 12000 | xargs -n 6000 echo | wc -c | tr -d ' '
PATH="$PWD/ch1:$PWD/ch2:$PATH"
shopt -s checkhash
mych >/dev/null
rm -f ch1/mych
mych
printf 'a\n' > m1; printf 'b\n' > m2; mv --backup=numbered m1 m2; ls m2* | sort | tr '\n' ','
echo
printf 'c\n' > m3; mv -b m3 m2; ls m2* | sort | tr '\n' ','
echo
printf 'd\n' > m4; mv -n --backup=simple m4 m2 2>/dev/null; echo "mvnb=$?"
printf 's\n' > c1; printf 'd\n' > c2
cp --update=none-fail c1 c2 2>/dev/null; echo "cpnf=$?"
cp -n --update=none-fail c1 c2 2>/dev/null; echo "cpnnf=$?"
cp --preserve=bogus c1 c3 2>/dev/null; echo "cppb=$?"
"#,
        ],
        0,
        "70000\n60894\nB\nm2,m2.~1~,\nm2,m2.~1~,m2.~2~,\nmvnb=1\ncpnf=1\ncpnnf=0\ncppb=1\n",
    );

    // 2. awk gawk extensions (BEGINFILE/ENDFILE, gensub, strtonum, asort/asorti, patsplit, scalar-as-array)
    //    and built-in jq duplicate --arg precedence + wide object lookup
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN {
  print strtonum("0x10"), strtonum("012"), strtonum("08"), strtonum(" 012"), strtonum("-0x1a")
  print gensub(/([a-z]+)([0-9]+)/, "\\2-\\1", 2, "abc123def456")
  print gensub(/([a-z]+)([0-9]+)/, "\\2-\\1-&", "g", "abc123 def456")
  n = patsplit("foo=12, bar=34", a, /[a-z]+=[0-9]+/, seps)
  print n, a[1], a[2], "|" seps[1] "|"
  split("10 2 b a 1", b, " ")
  m = asort(b, c); s=""; for(i=1;i<=m;i++) s=s c[i] ","; print m, s
  delete d; d["b"]=1; d["10"]=2; d["2"]=3; d["a"]=4
  m = asorti(d, e); s=""; for(i=1;i<=m;i++) s=s e[i] ","; print m, s
  m = asorti(d, e2, "@val_num_desc"); s=""; for(i=1;i<=m;i++) s=s e2[i] ","; print m, s
}'
printf 'x\ny\n' > bf1.txt
awk 'BEGINFILE{print "BF:" FILENAME ":" ERRNO; if (ERRNO != "") nextfile} {print "R:" FNR ":" $0} ENDFILE{print "EF:" FILENAME ":" FNR}' no_such_bf.txt bf1.txt | sed 's/:No such file.*/:ERR/'
awk 'BEGIN{print a; a[1]=2}' 2>/dev/null; echo "saa=$?"
FLASH_SH_JQ=builtin jq -n --arg a 1 --arg a 2 '$a'
"#,
        ],
        0,
        concat!(
            "16 10 8 12 0\n",
            "abc123456-def\n",
            "123-abc-abc123 456-def-def456\n",
            "2 foo=12 bar=34 |, |\n",
            "5 1,2,10,a,b,\n",
            "4 10,2,a,b,\n",
            "4 a,2,10,b,\n",
            "BF:no_such_bf.txt:ERR\n",
            "BF:bf1.txt:\n",
            "R:1:x\n",
            "R:2:y\n",
            "EF:bf1.txt:2\n",
            "\nsaa=2\n",
            "\"1\"\n",
        ),
    );

    // 3. Shell compatibility fixes (readonly -f, wait -n -p array, read -a, source args, localvar_inherit,
    //    IFS emit_list, lastpipe+set -m, [[ =~ ]] bad regex rc=2, param-transform, file EXIT trap,
    //    nameref arith subscript, printf %.Nq/%.NQ, here-string NUL)
    w.write("src_args.sh", "set -- inner1 inner2\n");
    w.write(
        "file_exit_trap.sh",
        "set -e\ntrap 'printf \"<cleanup:%d>\\n\" \"$?\"' EXIT\n{ false; } >captured\n",
    );
    w.check(&["file_exit_trap.sh"], 1, "");
    w.check(&["-c", "cat captured"], 0, "<cleanup:1>\n");
    w.check(
        &[
            "-c",
            r#"
f(){ echo old; }; readonly -f f
f(){ echo new; } 2>/dev/null; echo "rodef=$?"
unset -f f 2>/dev/null; echo "rouns=$?"
f
a=(keep0 keep1); wait -n -p 'a[1]' 2>/dev/null; echo "wrc=$? a1=${a[1]}"
readonly -a ra=(x); read -a ra <<< "y" 2>/dev/null; echo "rra=$?"
declare -A aa=(); read -a aa <<< "y" 2>/dev/null; echo "raa=$?"
sf(){ . ./src_args.sh extra; echo "sf=$#:$*"; }; sf one two
shopt -s localvar_inherit; lv=outer; lvf(){ local lv=inner; echo "lv1=$lv"; }; lvf; lvf2(){ local lv; echo "lv2=$lv"; }; lvf2
IFS=:; set -- a b; printf '[%s]' ${u:-$@}; echo
set -m; shopt -s lastpipe; lp=orig; printf 'chg\n' | read lp; echo "lpm=$lp"; set +m
[[ a =~ [ && 1 == 1 ]]; echo "reand=$?"
[[ ! (a =~ [) ]]; echo "renot=$?"
[[ a =~ [ || 1 == 1 ]]; echo "reor1=$?"
[[ a =~ [ || 0 == 1 ]]; echo "reor0=$?"
[[ 0 == 1 || a =~ [ ]]; echo "reor2=$?"
declare -i ui; printf '<%s>\n' "${ui[@]@a}"
(set -u; arr=(x); echo "${arr[2]@a}") 2>/dev/null; echo "at_u=$?"
a=(10 20); declare -n r='a[1]'; i=0; echo "nr=$(( r[i++] += (i+=1) ))" 2>/dev/null
printf '<%.3q>|<%s>|<%s>\n' 'a b c' "$(printf '%.2Q' 'ab cd')" "$(printf '%.3Q' 'a b cd')"
read -r hs <<< $'hi\x00there'; echo "hs=<$hs>"
"#,
        ],
        0,
        concat!(
            "rodef=1\nrouns=1\nold\n",
            "wrc=127 a1=keep1\n",
            "rra=1\nraa=1\n",
            "sf=2:one two\n",
            "lv1=inner\nlv2=outer\n",
            "[a b]\n",
            "lpm=orig\n",
            "reand=2\nrenot=0\nreor1=0\nreor0=1\nreor2=2\n",
            "<i>\n",
            "at_u=1\n",
            "nr=2\n",
            "<a\\ >|<ab>|<a\\ b>\n",
            "hs=<hi>\n",
        ),
    );

    // 4. Applet compatibility fixes (sed F/RHS backref/s-flags, mkdir/rmdir, mktemp -u, du, realpath,
    //    touch DST, cmp, paste dir, nl -d UTF-8, od -S -N, tr, cut, shuf, wc, uniq, seq)
    w.check(
        &[
            "-c",
            r#"
printf 'a\n' > sf1; sed -n 'F;p' sf1
printf 'aa\n' | sed 's/a/[\1]/' 2>/dev/null; echo "sbref=$?"
printf 'aa\n' | sed 's/a/X/0' 2>/dev/null; echo "s0=$?"
printf 'aa\n' | sed 's/a/X/gg' 2>/dev/null; echo "sgg=$?"
mkdir -pv mdir/sub/
rmdir -pv mdir/sub/
mkdir -p rdot/sub; rmdir -p rdot/./sub 2>/dev/null; echo "rdot=$?"; test -d rdot && echo "rdot_kept=1"
mkdir -p duT/sub; printf 'abc' > duT/a; printf 'abc' > duT/sub/b; printf '12345' > duT/x.tmp
du -bs duT
du -b --exclude='*.tmp' duT | tr '\n' '|'
echo
du -b -t4 duT | tr '\n' '|'
echo
du -s -d0 -b duT 2>/dev/null; echo "dusd0=$?"
printf 'abc' > cL; printf 'abX' > cR
cmp -n 08 cL cR 2>/dev/null; echo "c08=$?"
cmp -n 0b1 cL cR; echo "c0b1=$?"
printf 'abc' | cmp -i 1:0 - -; echo "css=$?"
mkdir -p mkb; printf x > mkb/nd; mktemp -u mkb/nd/pXXX 2>/dev/null; echo "mknd=$?"
printf x > rplain; realpath rplain/. 2>/dev/null; echo "rpdot=$?"
touch -d @1730563200 -m tref; touch -d @1000000000 tf
TZ=America/New_York touch -r tref -d 'UTC 1 day' tf; TZ=UTC date -r tf +%s
mkdir -p pdir; printf 'one\ntwo\n' | paste - pdir 2>/dev/null | tr '\t\n' ':|'; echo "prc=${PIPESTATUS[1]}"
printf '中中\na\n' | LC_ALL=C.UTF-8 nl -d 中 | tr '\n' '|'
echo
printf 'abcdef\0' | od -An --strings=2 -N3
printf 'aaz\n' | tr a '[:upper:]' 2>/dev/null; echo "trm=$?"
printf 'aaz\n' | tr -d '[==]' 2>/dev/null; echo "treq=$?"
printf 'aaz\n' | tr --del a
printf 'abcde\n' | cut -b '1 3' --output-delimiter='|'
printf 'abcde\n' | cut -b '+1' 2>/dev/null; echo "cutp=$?"
printf 'a\nb\nc\0' | cut -f 2 -d $'\n' -s
printf 'a\nb\nc\n' > shf; shuf --head ' 2' shf | wc -l | tr -d ' '
printf 'a\n' > wfa; printf -- '-\0wfa\0' | wc -l --files0-from=- 2>/dev/null | tr '\n' '|'; echo "wcd=${PIPESTATUS[1]}"
printf 'a\xe2\x80\xafb\n' | LC_ALL=C.UTF-8 POSIXLY_CORRECT=1 wc -w | tr -d ' '
printf 'i\nI\n' | LC_ALL=tr_TR.utf8 uniq -ic | wc -l | tr -d ' '
LC_ALL=de_DE.utf8 seq 0 0.5 1 | tr '\n' ','
echo
"#,
        ],
        0,
        concat!(
            "sf1\na\n",
            "sbref=1\ns0=1\nsgg=1\n",
            "mkdir: created directory 'mdir'\nmkdir: created directory 'mdir/sub/'\n",
            "rmdir: removing directory, 'mdir/sub/'\nrmdir: removing directory, 'mdir'\n",
            "rdot=1\nrdot_kept=1\n",
            "11\tduT\n",
            "3\tduT/sub|6\tduT|\n",
            "11\tduT|\n",
            "11\tduT\ndusd0=0\n",
            "c08=2\nc0b1=0\ncss=0\n",
            "mknd=1\nrpdot=1\n",
            "1730631600\n",
            "one:|two:|prc=1\n",
            "|     1\ta|\n",
            "abc\n",
            "trm=1\ntreq=1\nz\n",
            "a|c\ncutp=1\nb\n",
            "2\n",
            "1 wfa|1 total|wcd=1\n",
            "1\n",
            "2\n",
            "0,0,0,5,1,0,\n",
        ),
    );
}

/// 2026-12-23 audit: a malformed trap action must not corrupt the exit status or
/// abort the script (bash reports it with a trap context prefix and carries on);
/// `declare -c` capitalises the first character; attribute flags filter listings.
#[test]
fn v110_trap_and_declare_audit_regressions() {
    let w = Work::new();

    // --- trap action parse errors: status preserved, execution continues ---
    let o = w.check(&["-c", "trap 'echo \"unbalanced' EXIT; echo body"], 0, "body\n");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("exit trap: "), "{err}");
    assert!(err.contains("unexpected EOF"), "{err}");
    // the script's own exit status survives a broken EXIT trap
    w.check(&["-c", "trap 'echo \"unbalanced' EXIT; exit 4"], 4, "");
    w.check(&["-c", "trap 'if then' EXIT; echo body"], 0, "body\n");
    // ERR trap: error reported, following commands still run
    let o = w.check(&["-c", "trap 'echo \"unbalanced' ERR; false; echo after"], 0, "after\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("error trap: "));
    // DEBUG trap: same, with its own prefix
    let o = w.check(&["-c", "trap 'echo \"unbalanced' DEBUG; echo body"], 0, "body\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("debug trap: "));
    // signal trap: continues after a malformed action
    let o = w.check(&["-c", "trap 'echo \"unbalanced' USR1; kill -USR1 $$; echo after"], 0, "after\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("trap: "));
    // RETURN trap: bash is silent about parse errors in the action
    let o = w.check(&["-c", "f() { echo in; }; trap 'if then' RETURN; f; echo after"], 0, "in\nafter\n");
    assert!(o.stderr.is_empty(), "{:?}", String::from_utf8_lossy(&o.stderr));

    // --- explicit exit inside a trap still propagates; failing commands do not ---
    w.check(&["-c", "trap 'exit 5' EXIT; echo body"], 5, "body\n");
    w.check(&["-c", "trap 'exit 7' EXIT; exit 3"], 7, "");
    w.check(&["-c", "trap 'false' EXIT; exit 4"], 4, "");
    // valid nested-quote trap actions keep working
    w.check(&["-c", "trap 'echo \"a \\\"b\\\" c\"' EXIT; echo body"], 0, "body\na \"b\" c\n");
    w.check(&["-c", "trap 'echo \"$(echo \"x y\")\"' EXIT; echo body"], 0, "body\nx y\n");

    // --- declare -c: capitalise first character on assignment ---
    w.check(&["-c", "declare -c v=\"abc def\"; echo \"[$v]\"; v=\"xyz more\"; echo \"[$v]\""], 0, "[Abc def]\n[Xyz more]\n");
    w.check(&["-c", "declare -c v=abc; declare -p v"], 0, "declare -c v=\"Abc\"\n");
    w.check(&["-c", "declare -c v=\"123abc\"; echo \"[$v]\""], 0, "[123abc]\n");
    w.check(&["-c", "declare -c v=\"\"; echo \"[$v]\""], 0, "[]\n");
    w.check(&["-c", "declare -c v=\"éabc\"; echo \"[$v]\""], 0, "[Éabc]\n");
    // +c clears the attribute
    w.check(&["-c", "declare -c v=abc; declare +c v; v=qrs; echo \"[$v]\""], 0, "[qrs]\n");
    // two or more case flags in one call cancel out entirely
    w.check(&["-c", "declare -c -u a=abc; declare -u -c b=abc; declare -c -l d=ABC; declare -l -c e=ABC; echo \"$a|$b|$d|$e\""], 0, "abc|abc|ABC|ABC\n");
    // changing the attribute never re-converts the stored value
    w.check(&["-c", "declare -c v=abc; declare -u v; echo \"[$v]\"; v=def; echo \"[$v]\""], 0, "[Abc]\n[DEF]\n");
    // arrays: every element is capitalised
    w.check(&["-c", "declare -c a=(\"x y\" z); echo \"[${a[0]}] [${a[1]}]\""], 0, "[X y] [Z]\n");
    w.check(&["-c", "declare -A m; declare -c m[\"k k\"]=\"v v\"; echo \"[${m[\"k k\"]}]\""], 0, "[V v]\n");
    // local -c inside a function
    w.check(&["-c", "f() { local -c v=\"abc def\"; echo \"[$v]\"; }; f"], 0, "[Abc def]\n");

    // --- attribute flags filter the variable listing ---
    w.check(&["-c", "declare -u up=abc; declare -l lo=ABC; plain=x; declare -u"], 0, "declare -u up=\"ABC\"\n");
    w.check(&["-c", "declare -c cap=abc; plain=x; declare -c"], 0, "declare -c cap=\"Abc\"\n");
    w.check(&["-c", "declare -i nt=5; plain=x; declare -i | grep ' nt='"], 0, "declare -i nt=\"5\"\n");
    w.check(&["-c", "declare -a arr=(x y); declare -A assoc=([k]=v); plain=x; declare -a | grep ' arr='"], 0, "declare -a arr=([0]=\"x\" [1]=\"y\")\n");
    w.check(&["-c", "declare -a arr=(x y); declare -A assoc=([k]=v); plain=x; declare -A | grep ' assoc='"], 0, "declare -A assoc=([k]=\"v\" )\n");
}

/// 2026-12-23 follow-up: CRLF policy convergence (command substitution strips only the
/// trailing newline, keeping internal CRLF), `declare` integer attribute on bash's
/// special variables, and the warning for a here-document whose delimiter is missing.
#[test]
fn v110_crlf_and_minor_audit_regressions() {
    let w = Work::new();

    // --- command substitution: internal CRLF stays verbatim, trailing CRLF pair is stripped ---
    w.check(&["-c", r#"x=$(printf 'a\r\nb\r\n'); printf '%s' "$x" | wc -c"#], 0, "4\n");
    w.check(&["-c", r#"x=$(printf 'abc\r\n'); echo ${#x}; x=$(printf 'abc\r\n\r\n'); echo ${#x}"#], 0, "3\n3\n");
    w.check(&["-c", r#"x=$(printf 'a\rb\r\n'); printf '%s' "$x" | wc -c"#], 0, "3\n");
    w.check(&["-c", r#"x=$(printf 'abc\r'); echo ${#x}"#], 0, "4\n");

    // --- here-document delimiter missing before EOF: warning on stderr, content still runs ---
    let o = w.check(&["-c", "cat <<EOF\nbody"], 0, "body\n");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("line 2: warning: here-document at line 1 delimited by end-of-file (wanted `EOF')"), "{err}");
    // a properly delimited heredoc produces no warning
    let o = w.check(&["-c", "cat <<EOF\nbody\nEOF\n"], 0, "body\n");
    assert!(o.stderr.is_empty(), "{:?}", String::from_utf8_lossy(&o.stderr));
    // quoted delimiter with a different name still reports the wanted delimiter
    let o = w.check(&["-c", "cat <<'END'\n$literal\n"], 0, "$literal\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("wanted `END'"));

    // --- special variables carry bash's integer attribute ---
    w.check(&["-c", "declare -i | grep -cE '^declare -i (BASHPID|HISTCMD|RANDOM|SRANDOM)$'"], 0, "4\n");
    w.check(&["-c", "declare -p OPTIND"], 0, "declare -i OPTIND=\"1\"\n");
    w.check(&["-c", "declare -p RANDOM | grep -qE '^declare -i RANDOM=\"[0-9]+\"$' && echo ok"], 0, "ok\n");
    w.check(&["-c", "declare -p BASHPID | grep -qE '^declare -i BASHPID=\"[0-9]+\"$' && echo ok"], 0, "ok\n");
    w.check(&["-c", "echo \"[$HISTCMD]\""], 0, "[0]\n");
    // integer attribute means arithmetic assignment, like bash
    w.check(&["-c", "OPTIND=1+2; echo \"$OPTIND\""], 0, "3\n");
    // PWD-style env style commands still work with OPTIND numeric
    w.check(&["-c", "set -- -a -b; getopts ab o; echo \"$o:$OPTIND\""], 0, "a:2\n");
}

/// `sed -i` keeps the file's dominant line ending (CRLF stays CRLF on Windows).
#[cfg(windows)]
#[test]
fn windows_sed_inplace_preserves_dominant_eol() {
    let w = Work::new();
    w.write("crlf.txt", "foo\r\nbar\r\n");
    w.check(&["-c", "sed -i 's/foo/FOO/' crlf.txt"], 0, "");
    assert_eq!(fs::read(w.0.join("crlf.txt")).unwrap(), b"FOO\r\nbar\r\n");

    // LF files stay LF
    w.write("lf.txt", "foo\nbar\n");
    w.check(&["-c", "sed -i 's/foo/FOO/' lf.txt"], 0, "");
    assert_eq!(fs::read(w.0.join("lf.txt")).unwrap(), b"FOO\nbar\n");
}

/// 2026-12-23 follow-up: bash-style parse diagnostics (unterminated constructs blame the
/// line they opened on; `eval` / sourced-file prefixes) and the missing `$(` message.
#[test]
fn v110_parse_diagnostic_prefix_regressions() {
    let w = Work::new();
    // unterminated double quote: line the quote opened on
    // (scripts run incrementally: `echo ok` on line 1 executes before line 2 fails)
    let o = w.check(&["-c", "echo ok\necho \"unclosed\nmore\nlines"], 2, "ok\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 2: unexpected EOF while looking for matching `\"'\n"
    );
    // unterminated ${: bash reports missing `}' at the opening line
    let o = w.check(&["-c", "echo ok\necho ${x\nmore"], 2, "ok\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 2: unexpected EOF while looking for matching `}'\n"
    );
    // unclosed command substitution: reports the `)' at the EOF line
    let o = w.check(&["-c", "echo ok\necho \"$(echo x\nmore"], 2, "ok\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("unexpected EOF while looking for matching `)'"));
    // eval prefix reads `name: line N: eval: message`
    let o = w.check(&["-c", "eval \"if then\""], 2, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: eval: syntax error near unexpected token `then'\n"
    );
    // sourced file parse error: single prefix, sourced path, opening line
    w.write("bad.sh", "echo \"unclosed\n");
    let o = w.check(&["-c", ". ./bad.sh"], 2, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "./bad.sh: line 1: unexpected EOF while looking for matching `\"'\n"
    );
    // runtime error inside a sourced file names the sourced file
    w.write("err.sh", "echo one\nnosuchcmd_xyz\necho two\n");
    let o = w.check(&["-c", ". ./err.sh"], 0, "one\ntwo\n");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("./err.sh: line 2: nosuchcmd_xyz: command not found"),
        "{:?}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// 2026-12-23 round 2: ERR/DEBUG trap parse-error line offsets (bash reports the trigger
/// line plus the action-internal offset; EXIT/signal use the action line), the caller line
/// restored after a function returns (`$LINENO` and an ERR trap on the call site), and
/// arithmetic bad-token wording by position (operand expected vs invalid operator).
#[test]
fn v110_trap_line_and_arith_position_regressions() {
    let w = Work::new();

    // ERR trap parse error: trigger line 2 + (action line 1 - 1) = 2
    let o = w.check(&["-c", "trap 'echo \"unbalanced' ERR\nfalse\necho after"], 0, "after\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: error trap: line 2: unexpected EOF while looking for matching `\"'\n"
    );
    // multi-line action, error on action line 2, triggered from line 3 -> 4
    let o = w.check(&["-c", "trap 'echo ok\necho \"unbalanced' ERR\nfalse\necho after"], 0, "after\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: error trap: line 4: unexpected EOF while looking for matching `\"'\n"
    );
    // DEBUG trap: same trigger-relative numbering
    let o = w.check(&["-c", "trap 'echo \"unbalanced' DEBUG\necho body"], 0, "body\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: debug trap: line 2: unexpected EOF while looking for matching `\"'\n"
    );
    // EXIT trap: action-internal line, unaffected by the trigger
    let o = w.check(&["-c", "trap 'echo ok\necho \"unbalanced' EXIT\necho body"], 0, "body\n");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: exit trap: line 2: unexpected EOF while looking for matching `\"'\n"
    );
    // ERR trap fired when a function returns non-zero: the call line (5) is reported
    let o = w.check(
        &["-c", "f() {\n  false\n}\ntrap 'echo \"unbalanced' ERR\nf\necho after"],
        0,
        "after\n",
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: error trap: line 5: unexpected EOF while looking for matching `\"'\n"
    );
    // $LINENO inside the ERR trap sees the call line, not the last body line
    // (the script's final command is f, so the script itself exits with false's status)
    w.check(
        &["-c", "f() {\n  echo in\n  false\n}\ntrap 'echo \"lineno=$LINENO\"' ERR\nf"],
        1,
        "in\nlineno=6\n",
    );

    // arithmetic bad token in operand position -> operand expected
    let o = w.check(&["-c", "echo $(( '1' + 1 ))"], 1, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: '1' + 1 : arithmetic syntax error: operand expected (error token is \"'1' + 1 \")\n"
    );
    let o = w.check(&["-c", "echo $(( @ 1 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("arithmetic syntax error: operand expected (error token is \"@ 1 \")"));
    let o = w.check(&["-c", "echo $(( 1 + @ ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("arithmetic syntax error: operand expected (error token is \"@ \")"));
    // in operator position -> invalid arithmetic operator
    let o = w.check(&["-c", "echo $(( 1 @ 2 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("arithmetic syntax error: invalid arithmetic operator (error token is \"@ 2 \")"));
    // specific diagnostics survive in operand position
    let o = w.check(&["-c", "echo $(( 0b ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("value too great for base (error token is \"0b\")"));
    // backslash is a literal character in arithmetic (no shell-style escaping)
    let o = w.check(&["-c", "echo $(( 1 \\+ 2 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid arithmetic operator (error token is \"\\+ 2 \")"));
    let o = w.check(&["-c", "echo $(( \\ 1 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("operand expected (error token is \"\\ 1 \")"));
}

/// 2026-12-23 round 4: `${a[...]}` subscripts are arithmetic contexts (bash rules):
/// unquoted backslash and single quotes stay literal for indexed arrays, while
/// associative-array keys still unescape unquoted backslashes (word quote removal).
#[test]
fn v110_subscript_arith_context_regressions() {
    let w = Work::new();
    // indexed subscript: backslash is not an escape; it reaches the arithmetic evaluator
    let o = w.check(&["-c", "a=(10 20); echo \"${a[1 \\+ 0]}\""], 1, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: 1 \\+ 0: arithmetic syntax error: invalid arithmetic operator (error token is \"\\+ 0\")\n"
    );
    // single quotes are literal in the arithmetic context
    let o = w.check(&["-c", "a=(10 20); echo \"${a['0']}\""], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("arithmetic syntax error: operand expected (error token is \"'0'\")"));
    // double-quoted subscripts and expansions still work
    w.check(&["-c", "a=(10 20); echo \"${a[\"0\"]}\""], 0, "10\n");
    w.check(&["-c", "a=(10 20); i=1; echo \"${a[$i]}\""], 0, "20\n");
    // assoc array: unquoted backslash escapes the next char; quoted keeps it literal
    w.check(&["-c", "declare -A m; m[k\\+x]=v; echo \"${!m[@]}|${m[k\\+x]}\""], 0, "k+x|v\n");
    w.check(
        &["-c", "declare -A m; m[\"k\\+x\"]=v; echo \"${!m[@]}|${m[\"k\\+x\"]}|${m[k\\+x]}\""],
        0,
        "k\\+x|v|\n",
    );
}

/// 2026-12-23 round 4: a `#` that starts a word in `$(( ... ))` comments to end of line
/// during bash's expansion-time scan for the closing `)`. When the close sits on the same
/// line it is swallowed: `bad substitution: no closing ')' in $(( ... ))`, status 1.
#[test]
fn v110_arith_hash_comment_regressions() {
    let w = Work::new();
    let o = w.check(&["-c", "echo $(( 1 # c ))"], 1, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: bad substitution: no closing `)' in $(( 1 # c ))\n"
    );
    let o = w.check(&["-c", "x=$(( 1 # c ))"], 1, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: bad substitution: no closing `)' in $(( 1 # c ))\n"
    );
    // the message text stops at the closing `))`, not at the end of the line
    let o = w.check(&["-c", "echo $(( 1 # c )) foo bar"], 1, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 1: bad substitution: no closing `)' in $(( 1 # c ))\n"
    );
    // a leading comment and a comment after `,` behave the same
    let o = w.check(&["-c", "echo $(( # c ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("bad substitution: no closing `)' in $(( # c ))"));
    let o = w.check(&["-c", "echo $(( 1, 2 # c ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("bad substitution: no closing `)' in $(( 1, 2 # c ))"));
    // base numbers are not comments, and `#` after an operator is not a comment start
    w.check(&["-c", "echo $(( 16#ff ))"], 0, "255\n");
    let o = w.check(&["-c", "echo $(( 1+# c ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("arithmetic syntax error: operand expected (error token is \"# c \")"));
    // a newline ends the comment, so the close is found and the arithmetic evaluator
    // reports the `#` text (same as bash)
    let o = w.check(&["-c", "echo $(( 1 + 2 # comment\n))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid arithmetic operator (error token is \"# comment\n\")"));
    // arithmetic command `(( ))` keeps its arithmetic error (no comment scan)
    let o = w.check(&["-c", "(( 1 # c ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("((: 1 # c : arithmetic syntax error: invalid arithmetic operator (error token is \"# c \")"));
    // normal arithmetic is untouched
    w.check(&["-c", "echo $(( 1 + 2 * 3 ))"], 0, "7\n");
    w.check(&["-c", "for ((i=0; i<3; i++)); do echo -n $i; done; echo"], 0, "012\n");
}

#[test]
fn v1010_upstream_perf_and_compat_regressions() {
    let w = Work::new();

    // 1. xargs -P / --max-procs real concurrency + exit status semantics
    let t0 = std::time::Instant::now();
    w.check(
        &[
            "-c",
            "printf '0.2\\n0.2\\n0.2\\n0.2\\n0.2\\n0.2\\n0.2\\n0.2\\n' | xargs -P 8 -I {} sleep {}",
        ],
        0,
        "",
    );
    let elapsed_p8 = t0.elapsed();
    assert!(
        elapsed_p8 < std::time::Duration::from_millis(1300),
        "xargs -P 8 with 8 x sleep 0.2 must execute concurrently (took {:?})",
        elapsed_p8
    );
    w.check(
        &[
            "-c",
            r#"
seq 1 8 | xargs -P 0 -n 1 echo | sort -n | tr '\n' ','
echo
seq 1 6 | xargs --max-procs=3 -n 1 echo | sort -n | tr '\n' ','
echo
printf '0\n1\n0\n' | xargs -P 3 -I {} sh -c 'exit {}'; echo "st123=$?"
printf '255\n0\n0\n' | xargs -P 2 -I {} sh -c 'exit {}' 2>/dev/null; echo "st124=$?"
"#,
        ],
        0,
        "1,2,3,4,5,6,7,8,\n1,2,3,4,5,6,\nst123=123\nst124=124\n",
    );

    // 2. awk dynamic regex fast paths (simple + complex cyclic) + IGNORECASE + match/sub/gsub
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{
    for(i=0;i<300;i++){
        r="^item" i "$"
        if(("item" i) ~ r) exact++
        if(("xitem" i) !~ r) neg++
        rp="^item" i
        if(("item" i "_tail") ~ rp) pref++
        rs=i "$"
        if(("head_" i) ~ rs) suf++
        rc="it" i
        if(("xxit" i "yy") ~ rc) cont++
        rcx="^item(" i "|zz)[0-9]*$"
        if(("item" i) ~ rcx) cpx++
    }
    print exact, neg, pref, suf, cont, cpx
    print ("abc" ~ ""), ("" ~ "^$"), ("a" ~ "^$"), ("a\nb" ~ "^a$")
    IGNORECASE=1
    print ("AbC" ~ "^abc$"), ("abCdef" ~ "^abc"), ("xyzABC" ~ "abc$"), ("xxAbCyy" ~ "abc")
    r_lit="abc"
    print match("xxAbCyy", r_lit, m), RSTART, RLENGTH, m[0], m[0,"start"], m[0,"length"]
    s="fooBarFOO"
    n=gsub("foo", "[&]", s)
    print n, s
}'
"#,
        ],
        0,
        "300 300 300 300 300 300\n1 1 0 0\n1 1 1 1\n3 3 3 AbC 3 3\n2 [foo]Bar[FOO]\n",
    );

    // 3. Shell [[ =~ ]] dynamic regex fast paths, BASH_REMATCH, nocasematch, and >16 cyclic patterns
    w.check(
        &[
            "-c",
            r#"
n=0
for ((i=0;i<40;i++)); do
    r="^item${i}$"
    [[ item${i} =~ $r ]] && [[ "${BASH_REMATCH[0]}" == "item${i}" ]] && ((n++))
done
[[ nope =~ ^item0$ ]]; echo "n=$n rm=${#BASH_REMATCH[@]}"
shopt -s nocasematch
r="^AbC$"
[[ aBc =~ $r ]]; echo "ic=$?:${BASH_REMATCH[0]}"
r="([0-9]+)-([a-z]+)"
[[ "x 42-Foo y" =~ $r ]]; echo "cap=$?:${BASH_REMATCH[0]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}"
bad='['; [[ abc =~ $bad ]] 2>/dev/null; echo "bad=$?"
"#,
        ],
        0,
        "n=40 rm=0\nic=0:aBc\ncap=0:42-Foo|42|Foo\nbad=2\n",
    );

    // 4. awk O(1) function dispatch, pooled frames, local slots, recursion, array-ref, untyped-to-array, length
    w.check(
        &[
            "-c",
            r#"
awk '
function fib(n){ if (n < 2) return n; return fib(n-1) + fib(n-2) }
function shadow(x, y){ x = x + 10; y = 99; return x + y }
function mkarr(a){ a["k"] = "ok" }
function sumarr(a,   k, t){ for (k in a) t += a[k]; return t }
BEGIN{
    x = 5; y = 7
    print fib(10), shadow(1), x, y
    mkarr(u)
    print u["k"]
    b[1]=10; b[2]=20; print sumarr(b), length(b), length("abcdef")
}'
"#,
        ],
        0,
        "55 110 5 7\nok\n30 2 6\n",
    );

    // 5. awk in-place append for pure user functions vs impure side-effecting function + aliasing + sprintf
    w.check(
        &[
            "-c",
            r#"
awk '
function pure_a(){ return "a" }
function pure_id(v){ return v }
function impure_mut(){ s = "MUT"; return "X" }
BEGIN{
    s = ""
    for(i=0;i<5000;i++) s = s pure_a()
    a["k"] = ""
    for(i=0;i<5000;i++) a["k"] = a["k"] pure_a()
    t = "ab"
    t = t pure_id(t)
    sp = ""
    for(i=0;i<100;i++) sp = sp sprintf("%s", "z")
    s2 = "OLD"
    s = "OLD"
    s = s impure_mut()
    print length(s2), length(a["k"]), t, length(sp), s
}'
"#,
        ],
        0,
        "3 5000 abab 100 OLDX\n",
    );
}

#[test]
fn common_scenarios_fastpaths_regressions() {
    let w = Work::new();

    // 1. awk print / printf / sprintf fast paths (including side-effecting OFS, missing fields, formats)
    w.check(
        &[
            "-c",
            r#"
printf 'a,b,10\nx,y,20\n' | awk -F, '{print $1, $3; printf "%s=%s|%d|%u|%%\n", $1, $9, $3, $3}'
awk 'BEGIN{
    OFS="-"
    print "a", (OFS=":"), "b"
    printf "%s %d %i %u %.2f [%4s] [%-4d] %%\n", "hi", -7, 3.9, 42, 3.14159, "ok", 9
    print sprintf("%s:%d", "k", -0.0)
}'
printf 'hello\n\nworld\n' | awk '{print}'
"#,
        ],
        0,
        "a 10\na=|10|10|%\nx 20\nx=|20|20|%\na:::b\nhi -7 3 42 3.14 [  ok] [9   ] %\nk:0\nhello\n\nworld\n",
    );

    // 2. base64 -d block LUT + strict padding validation + -i ignore garbage
    w.check(
        &[
            "-c",
            r#"
for s in "" "a" "ab" "abc" "abcd" "hello world 0123456789"; do
    printf '%s' "$s" | base64 -w 4 | base64 -d
    printf '|'
done
printf '\n'
printf 'aGVs!@#bG8=\r\n' | base64 -di; printf '\n'
printf 'AB==' | base64 -d >/dev/null 2>&1; echo "bad1=$?"
printf 'YWJ=' | base64 -d >/dev/null 2>&1; echo "bad2=$?"
printf 'A' | base64 -d >/dev/null 2>&1; echo "bad3=$?"
"#,
        ],
        0,
        "|a|ab|abc|abcd|hello world 0123456789|\nhello\nbad1=1\nbad2=1\nbad3=1\n",
    );

    // 3. tr specialized loops (translate-only, single-byte -d, multi-byte -d, squeeze-only, combined)
    w.check(
        &[
            "-c",
            r#"
printf 'Hello, World! 123\n' | tr 'a-z' 'A-Z'
printf 'a\r\nb\r\nc\r' | tr -d '\r'; printf '\n'
printf 'abcdefghi\n' | tr -d 'aei'
printf 'banana\n' | tr -cd 'a'; printf '\n'
printf '  a   b    c  \n' | tr -s ' '
printf 'aa  bb   cc\n' | tr -ds 'a' ' '
"#,
        ],
        0,
        "HELLO, WORLD! 123\na\nb\nc\nbcdfgh\naaa\n a b c \n bb cc\n",
    );

    // 4. md5sum RFC 1321 vectors
    w.check(
        &[
            "-c",
            r#"
printf '' | md5sum | awk '{print $1}'
printf 'abc' | md5sum | awk '{print $1}'
"#,
        ],
        0,
        "d41d8cd98f00b204e9800998ecf8427e\n900150983cd24fb0d6963f7d28e17f72\n",
    );

    // 5. Shell prefix/suffix parameter expansion fast paths
    w.check(
        &[
            "-c",
            r#"
p='src/applets/awk.rs'
echo "${p##*/}|${p#*/}|${p%/*}|${p%%/*}|${p%.rs}|${p%%.*}|${p#src/}"
u='路径/目录/文件.tar.gz'
echo "${u##*/}|${u#*/}|${u%.*}|${u%%.*}|${u%.gz}"
o='abc'
echo "${o#ab*bc}|${o%ab*bc}|${o#*}|${o##*}|${o%*}|${o%%*}"
q='a*b.txt'
echo "${q#"a*"}|${q%'*b.txt'}|${q#a?b}|${q%.[a-z][a-z][a-z]}"
"#,
        ],
        0,
        "awk.rs|applets/awk.rs|src/applets|src|src/applets/awk|src/applets/awk|applets/awk.rs\n文件.tar.gz|目录/文件.tar.gz|路径/目录/文件.tar|路径/目录/文件|路径/目录/文件.tar\nabc|abc|abc||abc|\nb.txt|a|.txt|a*b\n",
    );

    // 6. sed -n range print fast path (A,Bp, Np, b<a, A,+Np, A,$p, unterminated, stdin drain, missing file)
    w.check(
        &[
            "-c",
            r#"
printf '1\n2\n3\n4\n5\n' > f.txt
sed -n '2,4p' f.txt | tr '\n' ','; echo
sed -n '3p' f.txt | tr '\n' ','; echo
sed -n '4,2p' f.txt | tr '\n' ','; echo
sed -n '2,+2p' f.txt | tr '\n' ','; echo
sed -n '4,$p' f.txt | tr '\n' ','; echo
sed -n '99,100p' f.txt | wc -l
{ sed -n '2,3p'; cat; } < f.txt | tr '\n' ','; echo
printf 'a\nb' > u1.txt
printf 'c\n' > u2.txt
printf '[%s]\n' "$(sed -n '2p' u1.txt)"
sed -n '2,3p' u1.txt u2.txt | tr '\n' ',' ; echo
sed -n '1,2p' f.txt no_such_file.txt 2>/dev/null | tr '\n' ','; echo "rc=${PIPESTATUS[0]}"
"#,
        ],
        0,
        "2,3,4,\n3,\n4,\n2,3,4,\n4,5,\n0\n2,3,\n[b]\nb,c,\n1,2,rc=2\n",
    );

    // 7. jq parser & fmt_num / put_str / dump fast paths
    w.check(
        &[
            "-c",
            r#"
printf '%s' '[{"a":1,"active":true,"score":10},{"a":2,"active":false,"score":99},{"a":3,"active":true,"score":-4}]' | jq -c '[.[] | select(.active) | .score] | add'
printf '%s' '{"k":0,"nk":-0,"big":100000000000000000000,"f":1.50,"e":1e2,"s":"hi\"\\\n\u0001\u4e2d","a":1,"a":2}' | jq -c '.'
printf '%s' '-0' | jq -c '[., -., length]'
"#,
        ],
        0,
        "6\n{\"k\":0,\"nk\":-0,\"big\":100000000000000000000,\"f\":1.50,\"e\":1E+2,\"s\":\"hi\\\"\\\\\\n\\u0001中\",\"a\":2}\n[-0,0,-0]\n",
    );
}

#[test]
fn v111_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. Bash 5.3 arithmetic syntax error wording
    w.check(
        &[
            "-c",
            r#"
{ let 'x=1+'; echo "rc=$?"; [[ 1+ -eq 1 ]]; echo "rc=$?"; (echo $((1 2))); (echo $((1 @ 2))); } 2>&1 | sed 's/^[^:]*: line [0-9]*: //'
"#,
        ],
        0,
        "let: x=1+: arithmetic syntax error: operand expected (error token is \"+\")\nrc=1\n[[: 1+: arithmetic syntax error: operand expected (error token is \"+\")\nrc=1\n1 2: arithmetic syntax error in expression (error token is \"2\")\n1 @ 2: arithmetic syntax error: invalid arithmetic operator (error token is \"@ 2\")\n",
    );

    // 2. sed r /dev/stdin, e [cmd], R, W, and regex filter fast paths (/re/d, /re/!d, -n /re/p, -n /re/!p)
    w.check(
        &[
            "-c",
            r#"
echo x > sx.txt
seq 1 4 | { read -r a; sed 'r /dev/stdin' sx.txt; read -r b; echo "r:$a:[$b]"; }
seq 1 4 | { read -r a; sed '1e read q; echo q=$q' sx.txt; read -r b; echo "e:$a:$b"; }
printf 'echo from_pat\n' | sed 'e'
printf 'L1\nL2\n' > sr.txt
printf 'A\nB\nC\n' | sed 'R sr.txt'
printf 'first\nsecond\n' | sed -n 'N;W sw.out'; cat sw.out
printf 'ok1\nERR1\nok2\nERR2' > rf.txt
sed '/ERR/d' rf.txt | tr '\n' ','; echo
sed '/ERR/!d' rf.txt | tr '\n' ','; echo
sed -n '/ERR/p' rf.txt | tr '\n' ','; echo
sed -n '/^ok/p' rf.txt | tr '\n' ','; echo
sed -n '/ERR/!p' rf.txt | tr '\n' ','; echo
"#,
        ],
        0,
        "x\n2\n3\n4\nr:1:[]\nq=2\nx\ne:1:3\nfrom_pat\nA\nL1\nB\nL2\nC\nfirst\nok1,ok2,\nERR1,ERR2\nERR1,ERR2\nok1,ok2,\nok1,ok2,\n",
    );

    // 3. awk FPAT & patsplit POSIX leftmost-longest alternation + split() fast path + a[$k] += x
    w.check(
        &[
            "-c",
            r#"
printf '1,"hello, world",3\n' | awk 'BEGIN{FPAT="([^,]+)|(\"[^\"]+\")"} {print NF, "<"$1">", "<"$2">", "<"$3">"}'
awk 'BEGIN{
  n = patsplit("1,\"a,b\",3", p, "([^,]+)|(\"[^\"]+\")", seps)
  print n, p[1], p[2], p[3], "|" seps[1] "|"
  n = split("a,,b,", x, ",")
  print n, "["x[1]"]["x[2]"]["x[3]"]["x[4]"]"
  a[1] = "p:q:r"
  n = split(a[1], a, ":")
  print n, a[1], a[2], a[3]
  n = split("  foo   bar\tbaz ", w, " ")
  print n, w[1], w[2], w[3]
  IGNORECASE = 1
  n = split("aXbXc", ci, "[x]")
  print n, ci[1], ci[2], ci[3]
}'
printf 'k1,10\nk2,5\nk1,7\n' | awk -F, '{a[$1]+=$2} END{print a["k1"], a["k2"]}'
"#,
        ],
        0,
        "3 <1> <\"hello, world\"> <3>\n3 1 \"a,b\" 3 |,|\n4 [a][][b][]\n3 p q r\n3 foo bar baz\n3 a b c\n17 5\n",
    );

    // 4. cut -c ASCII fast path & UTF-8 fallback + head reusable buffer across multiple files & stdin seek-back
    w.check(
        &[
            "-c",
            r#"
printf 'abcdefg\n中文测试123\n' | cut -c2-4
printf '1\n2\n3\n' > h1.txt
printf 'a\nb\nc\n' > h2.txt
head -q -n 2 h1.txt h2.txt | tr '\n' ','; echo
{ head -n 2; cat; } < h1.txt | tr '\n' ','; echo
"#,
        ],
        0,
        "bcd\n文测试\n1,2,a,b,\n1,2,3,\n",
    );

    // 5. jq F::Object in-place fast path, empty, Cartesian product, computed key, pretty-print
    w.check(
        &[
            "-c",
            r#"
printf '%s\n%s\n' '{"id":1,"score":10,"extra":true}' '{"id":2,"score":20,"extra":false}' | FLASH_SH_JQ=builtin jq -c '{id, score}'
printf '{"k":"foo","v":9}' | FLASH_SH_JQ=builtin jq -c '{(.k): .v}'
printf 'null' | FLASH_SH_JQ=builtin jq -c '{a: empty, b: 1}'
printf 'null' | FLASH_SH_JQ=builtin jq -c '{a: (1,2), b: (3,4)}' | tr '\n' '|' ; echo
"#,
        ],
        0,
        "{\"id\":1,\"score\":10}\n{\"id\":2,\"score\":20}\n{\"foo\":9}\n{\"a\":1,\"b\":3}|{\"a\":1,\"b\":4}|{\"a\":2,\"b\":3}|{\"a\":2,\"b\":4}|\n",
    );
}

#[test]
fn v111_deep_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. awk dynamic ARGV/ARGC mutation + split() sequential reuse & alias safety
    w.check(
        &[
            "-c",
            r#"
printf 'f1_line\n' > af1.txt
printf 'f2_line\n' > af2.txt
awk 'BEGIN{ARGV[1]=""} {print FILENAME ":" $0}' af1.txt af2.txt
awk 'BEGIN{delete ARGV[1]} {print FILENAME ":" $0}' af1.txt af2.txt
awk 'BEGIN{ARGV[1]="af2.txt"; ARGC=2} {print FILENAME ":" $0}'
printf 'from_stdin\n' | awk 'BEGIN{ARGV[1]=""} {print FILENAME ":" $0}' af1.txt
printf 'from_stdin\n' | awk '{print x ":" $0}' x=42
awk 'BEGIN{
  n1 = split("10,20,30,40", a, ",")
  saved = a[1]
  n2 = split("5,6,7,8", a, ",")
  print n1, n2, saved, a[1] + 100, a[4]
  n3 = split("99,88", a, ",")
  print n3, length(a), ("3" in a), a[1], a[2]
  a["extra"] = "z"
  n4 = split("p:q:r:s:t", a, ":")
  print n4, length(a), ("extra" in a), a[5]
  n5 = split("", a, ",")
  print n5, length(a)
}'
"#,
        ],
        0,
        concat!(
            "af2.txt:f2_line\n",
            "af2.txt:f2_line\n",
            "af2.txt:f2_line\n",
            "-:from_stdin\n",
            "42:from_stdin\n",
            "4 4 10 105 8\n",
            "2 2 0 99 88\n",
            "5 5 0 t\n",
            "0 0\n",
        ),
    );

    // 2. grep BRE/ERE backreferences with -i, -v, -o, -w, -x, -n, -c, multi -e, invalid \2
    w.check(
        &[
            "-c",
            r#"
printf 'aa\nab\nbb\naba\n' | grep '\(.\)\1' | tr '\n' ','; echo
printf 'aa\nab\nbb\naba\n' | grep -E '(.)\1' | tr '\n' ','; echo
printf 'aA\nab\nBb\n' | grep -iE '(.)\1' | tr '\n' ','; echo
printf 'aa\nab\nbb\n' | grep -vE '(.)\1'
printf '11aa22\n' | grep -oE -e '([a-z])\1' -e '([0-9])\1' | tr '\n' ','; echo
printf 'foo aa bar\naaa\n_aa_\n-aa-\n' | grep -wE '(.)\1' | tr '\n' '|'; echo
printf 'aa\naaa\nabab\naba\n' | grep -xE '(.*)\1' | tr '\n' ','; echo
printf 'ab\n' | grep -xE 'a|ab'
printf 'one\ntwo two\nthree\n' | grep -nE '([a-z]+) \1'
printf 'aa\nab\nbb\n' | grep -cE '(.)\1'
printf 'aa\n' | grep -E '(.)\2' 2>/dev/null; echo "bad=$?"
"#,
        ],
        0,
        concat!(
            "aa,bb,\n",
            "aa,bb,\n",
            "aA,Bb,\n",
            "ab\n",
            "11,aa,22,\n",
            "foo aa bar|-aa-|\n",
            "aa,abab,\n",
            "ab\n",
            "2:two two\n",
            "2\n",
            "bad=2\n",
        ),
    );

    // 3. diff -s / --report-identical-files / -qs / -rs / -sb / stdin
    w.check(
        &[
            "-c",
            r#"
printf 'hello\n' > ds1.txt
printf 'hello\n' > ds2.txt
printf 'hello   \n' > ds3.txt
diff -s ds1.txt ds2.txt
diff --report-identical-files -q ds1.txt ds2.txt
diff -sb ds1.txt ds3.txt
diff -s - - </dev/null
mkdir -p dd1 dd2
printf 'same\n' > dd1/a; printf 'same\n' > dd2/a
printf 'left\n' > dd1/b; printf 'right\n' > dd2/b
diff -rqs dd1 dd2; echo "rc=$?"
"#,
        ],
        0,
        concat!(
            "Files ds1.txt and ds2.txt are identical\n",
            "Files ds1.txt and ds2.txt are identical\n",
            "Files ds1.txt and ds3.txt are identical\n",
            "Files - and - are identical\n",
            "Files dd1/a and dd2/a are identical\n",
            "Files dd1/b and dd2/b differ\n",
            "rc=1\n",
        ),
    );

    // 4. sort -t, numeric exact/inexact ties & multi-key mixed exact/inexact PreKey::Num
    w.check(
        &[
            "-c",
            r#"
printf 'r1,b,10\nr2,a,10\nr3,b,2\nr4,a,20\n' | sort -t, -k3,3n | tr '\n' '|' ; echo
printf 'r1,b,10\nr2,a,10\nr3,b,2\nr4,a,20\n' | sort -t, -k2,2 -k3,3nr | tr '\n' '|' ; echo
printf 'k,1000000000000000\nk,1000000000000000.1\nk,999999999999999.9\n' | sort -t, -k1,1 -k2,2n | tr '\n' '|' ; echo
printf 'a,10000000000000000\nb,10000000000000001\n' | sort -u -t, -k2,2n | wc -l | tr -d ' '
printf 'a,10\nb,10\nc,2\n' | sort -u -t, -k2,2n | tr '\n' '|' ; echo
"#,
        ],
        0,
        concat!(
            "r3,b,2|r1,b,10|r2,a,10|r4,a,20|\n",
            "r4,a,20|r2,a,10|r1,b,10|r3,b,2|\n",
            "k,999999999999999.9|k,1000000000000000|k,1000000000000000.1|\n",
            "2\n",
            "c,2|a,10|\n",
        ),
    );

    // 5. sed multi-command fast paths (whole-chunk chained literal g + ping-pong regex/nth/print/capture)
    w.check(
        &[
            "-c",
            r#"
printf 'foo world\nbar\n' | sed -e 's/foo/bar/g' -e 's/bar/BAZ/g' -e 's/world/EARTH/g' | tr '\n' '|' ; echo
printf 'foo' > sm1.txt; printf 'bar' > sm2.txt
sed -e 's/foo/FOO/g' -e 's/bar/BAR/g' sm1.txt sm2.txt | tr '\n' '|' ; echo
printf 'a a a\nb b\n' | sed -e 's/a/X/2' -e 's/X/Y/g' | tr '\n' '|' ; echo
printf 'num 123\ntext\n' | sed -n -e 's/[0-9]\+/[&]/p' -e 's/\[123\]/OK/p' | tr '\n' '|' ; echo
printf 'ab\n' | sed -e 's/^/[/g' -e 's/$/]/g'
"#,
        ],
        0,
        concat!(
            "BAZ EARTH|BAZ|\n",
            "FOO|BAR\n",
            "a Y a|b b|\n",
            "num [123]|num OK|\n",
            "[ab]\n",
        ),
    );
}

#[test]
fn v111_r3_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. awk sprintf/printf zero-alloc integer/string formatting + bitwise + systime/strftime/mktime + sub backslash fix
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{
  printf "[%04d][%-5d][%+05d][%#x][%#06X][%o][%4.2s][%-4s]\n", 42, -7, 9, 255, 10, 64, "hello", "hi"
  print sprintf("%s:%04d:%#x", "grp1", 7, 31)
  print and(12, 10), and(15, 7, 3), or(1, 2, 4), xor(12, 10), compl(0), and(compl(1), 7), lshift(1, 4), rshift(32, 2)
  t = mktime("2023 11 14 22 13 20", 1)
  print t, strftime("%Y-%m-%d %H:%M:%S", t, 1), mktime("bad"), (systime() > 1700000000)
  s1 = "abc"; sub(/b/, "\\\\", s1)
  s2 = "abc"; sub(/b/, "\\&", s2)
  s3 = "abc"; sub(/b/, "\\\\&", s3)
  s4 = "abc"; sub(/b/, "\\\\\\&", s4)
  print s1, s2, s3, s4
}'
"#,
        ],
        0,
        concat!(
            "[0042][-7   ][+0009][0xff][0X000A][100][  he][hi  ]\n",
            "grp1:0007:0x1f\n",
            "8 3 7 6 9007199254740991 6 16 8\n",
            "1700000000 2023-11-14 22:13:20 -1 1\n",
            "a\\\\c a&c a\\bc a\\&c\n",
        ),
    );

    // 2. sed GNU s///e evaluation flag (with & without hit, combined with -n / p)
    w.check(
        &[
            "-c",
            r#"
printf 'hello\nnope\nworld\n' | sed -e 's/hello/echo [HI_1]/e' -e 's/world/echo [HI_2]/e'
printf 'hello\nnope\n' | sed -n 's/hello/echo EVAL_P/ep'
"#,
        ],
        0,
        "[HI_1]\nnope\n[HI_2]\nEVAL_P\n",
    );

    // 3. diff -I (--ignore-matching-lines) and -c / -C N (context diff format)
    w.check(
        &[
            "-c",
            r#"
printf 'ts: 100\nbody\n' > di1; printf 'ts: 200\nbody\n' > di2
diff -I '^ts:' di1 di2; echo "i0=$?"
diff -q -I '^ts:' di1 di2; echo "iq=$?"
diff -s -I '^ts:' di1 di2
printf 'ts: 100\nleft\n' > di3; printf 'ts: 200\nright\n' > di4
diff -I '^ts:' -u di3 di4 | grep -E '^(@@|[-+][^-+])'; echo "i1=${PIPESTATUS[0]}"
printf 'a\nb\nc\nd\n' > dc1; printf 'a\nB\nc\nd\ne\n' > dc2
diff -c dc1 dc2 | sed '1,2s/\t.*//'
printf 'a\nb\nc\n' > dd1; printf 'a\nc\n' > dd2
diff -c dd1 dd2 | sed '1,2s/\t.*//'
diff -C 1 dd2 dd1 | sed '1,2s/\t.*//'
"#,
        ],
        0,
        concat!(
            "i0=0\n",
            "iq=0\n",
            "Files di1 and di2 are identical\n",
            "@@ -1,2 +1,2 @@\n",
            "-ts: 100\n",
            "-left\n",
            "+ts: 200\n",
            "+right\n",
            "i1=1\n",
            "*** dc1\n",
            "--- dc2\n",
            "***************\n",
            "*** 1,4 ****\n",
            "  a\n",
            "! b\n",
            "  c\n",
            "  d\n",
            "--- 1,5 ----\n",
            "  a\n",
            "! B\n",
            "  c\n",
            "  d\n",
            "+ e\n",
            "*** dd1\n",
            "--- dd2\n",
            "***************\n",
            "*** 1,3 ****\n",
            "  a\n",
            "- b\n",
            "  c\n",
            "--- 1,2 ----\n",
            "*** dd2\n",
            "--- dd1\n",
            "***************\n",
            "*** 1,2 ****\n",
            "--- 1,3 ----\n",
            "  a\n",
            "+ b\n",
            "  c\n",
        ),
    );

    // 4. jq built-in array & string filters (sort/sort_by/group_by/unique/unique_by/min/max/flatten/reverse/any/all/split/join/etc.)
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '[3,1,2,1]' | jq -c '[sort, unique, reverse, min, max, first, last, nth(2)]'
printf '[{"k":"b","v":2},{"k":"a","v":3},{"k":"b","v":1}]' | jq -c '[(sort_by(.k, .v) | map(.v)), (group_by(.k) | map(length)), (unique_by(.k) | map(.k)), min_by(.v).v, max_by(.v).v]'
printf '[[1,[2,3]],[4]]' | jq -c '[flatten, flatten(1)]'
printf '[1,2,3]' | jq -c '[any(. > 2), all(. > 0), all(. > 1)]'
printf '"Hello,World"' | jq -c '[ascii_downcase, ascii_upcase, startswith("He"), endswith("ld"), ltrimstr("Hello,"), rtrimstr(",World"), (split(",") | join("-"))]'
printf '["42", 7]' | jq -c 'map(tonumber)'
printf '{"a":1,"b":[2,3]}' | jq -c '[contains({"b":[3]}), ([3] | inside([2,3])), ([9] | inside([2,3])), contains({"a":2})]'
"#,
        ],
        0,
        concat!(
            "[[1,1,2,3],[1,2,3],[1,2,1,3],1,3,3,1,2]\n",
            "[[3,1,2],[1,2],[\"a\",\"b\"],1,3]\n",
            "[[1,2,3,4],[1,[2,3],4]]\n",
            "[true,true,false]\n",
            "[\"hello,world\",\"HELLO,WORLD\",true,true,\"World\",\"Hello\",\"Hello-World\"]\n",
            "[42,7]\n",
            "[true,true,false,false]\n",
        ),
    );
}

#[test]
fn v112_perf_goal_regressions() {
    let w = Work::new();

    // 1. awk: dense integer arrays (order, holes, leading-zero string keys, split reuse),
    //    fixed-point %.2f tie-breaking, substr/index/tolower/toupper, ERE gsub, field comparisons.
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN {
  for (i = 0; i < 5; i++) a[i] = i * 10
  delete a[2]
  a[2] = 99
  s = ""; for (k in a) s = s k ":" a[k] ","
  print "dense_hole=" length(a) "|" s

  b[1] = "one"; b["01"] = "z1"
  print "lead0=" length(b) "|" b[1] "|" b["01"]

  c[5] = "e"; c[2] = "b"; c[8] = "h"
  s = ""; for (k in c) s = s k ","
  print "ooo=" s

  split("10,20,30,40", sp, ",")
  print "sp1=" length(sp) ":" sp[3]
  split("7,8", sp, ",")
  print "sp2=" length(sp) ":" sp[2] ":" (3 in sp)
  sp["x"] = 99
  print "sp3=" length(sp) ":" sp[1] ":" sp["x"]
  split("", sp, ",")
  print "sp4=" length(sp)

  printf "fp=%.2f|%.2f|%.2f|%.2f|%+07.2f|%-7.2f|\n", 0.295, 0.285, 1.255, 0.005, 3.5, 3.5
  idx = 2; st = "abcdef"
  print "sub_ord=" substr(st, idx++, idx) ":" idx
  print "utf8=" index("αβγδ", "γ") "|" tolower("ÄÖÜABC") "|" toupper("äöüabc")
}'
printf 'INFO a INFO\nWARN b\n10,20\n,nonnum\n' | awk -F, '
  { gsub(/INFO/, "OK"); print "g:" $0 }
  $1 > 5 { print "gt:" $1 }
  $2 == "nonnum" { print "eq:" $2 }
  $9 > 0 { print "bad9" }
'
"#,
        ],
        0,
        concat!(
            "dense_hole=5|0:0,1:10,3:30,4:40,2:99,\n",
            "lead0=2|one|z1\n",
            "ooo=5,2,8,\n",
            "sp1=4:30\n",
            "sp2=2:8:0\n",
            "sp3=3:7:99\n",
            "sp4=0\n",
            "fp=0.29|0.28|1.25|0.01|+003.50|3.50   |\n",
            "sub_ord=bcd:3\n",
            "utf8=3|äöüabc|ÄÖÜABC\n",
            "g:OK a OK\n",
            "gt:OK a OK\n",
            "g:WARN b\n",
            "gt:WARN b\n",
            "g:10,20\n",
            "gt:10\n",
            "g:,nonnum\n",
            "eq:nonnum\n",
        ),
    );

    // 2. sed: ASCII & Unicode y/// (dup last-wins matching GNU sed, multi-file unterminated), single-match lit,
    //    ^/$ anchors, chunk-safe regex & fixed-prefix capture, dot/POSIX newline safety, addressed s///.
    w.check(
        &[
            "-c",
            r#"
printf 'a世b界c\n' | sed 'y/abc/XYZ/'
printf 'aba\n' | sed 'y/aa/bc/'
printf 'αβ\n' | sed 'y/αβ/ΑΒ/'
printf 'ab' > yf1; printf 'cd\n' > yf2; sed 'y/abcd/ABCD/' yf1 yf2
printf 'INFO 1 INFO\nWARN 2\n' | sed 's/INFO/OK/'
printf 'a\n\nb' | sed 's/^/>/'; printf '\n'
printf 'a\n\nb' | sed 's/$/</'; printf '\n'
printf 'req=12 req=34\nnone\n' | sed -E 's/req=([0-9]+)/id=\1/'
printf 'req=12 req=34\n' | sed -E 's/req=([0-9]+)/id=\1/g'
printf 'a12b a34b\n' | sed -E 's/a([0-9]+)b/[\1]/g'
printf 'L1:err here\nL2:keep\n' | sed 's/:err.*/:OK/'
printf 'a  b\nc\td\n' | sed -E 's/[[:space:]]+/_/g'
printf 'ERROR world world\nINFO world\n' | sed '/ERROR/s/world/EARTH/g'
printf 'ERROR world\nINFO world\n' | sed '/ERROR/!s/world/MOON/g'
"#,
        ],
        0,
        concat!(
            "X世Y界Z\n",
            "cbc\n",
            "ΑΒ\n",
            "AB\nCD\n",
            "OK 1 INFO\nWARN 2\n",
            ">a\n>\n>b\n",
            "a<\n<\nb<\n",
            "id=12 req=34\nnone\n",
            "id=12 id=34\n",
            "[12] [34]\n",
            "L1:OK\nL2:keep\n",
            "a_b\nc_d\n",
            "ERROR EARTH EARTH\nINFO world\n",
            "ERROR world\nINFO MOON\n",
        ),
    );

    // 3. read multi-variable fast path (single non-ws IFS, trailing single delim, ws IFS, UTF-8, readonly).
    w.check(
        &[
            "-c",
            r#"
for line in '1,2,' '1,2,,' '1,2,3,' ',2' ',' ',,' '1' 'α,β,γ'; do
  IFS=, read -r a b <<< "$line"
  printf '[%s|%s]\n' "$a" "$b"
done
read -r x y z <<< '  p   q   r  s  '
printf '[%s|%s|%s]\n' "$x" "$y" "$z"
(readonly rv=orig; IFS=, read -r a rv <<< '1,2' 2>/dev/null; echo "ro=$?:$a:$rv")
"#,
        ],
        0,
        concat!(
            "[1|2]\n",
            "[1|2,,]\n",
            "[1|2,3,]\n",
            "[|2]\n",
            "[|]\n",
            "[|]\n",
            "[1|]\n",
            "[α|β,γ]\n",
            "[p|q|r  s]\n",
            "ro=1:1:orig\n",
        ),
    );

    // 4. command substitution fast path (echo, printf, basename, dirname, pwd) + side-effect/subshell guardrails.
    w.check(
        &[
            "-c",
            r#"
v=42
echo "$(echo "hi $v")|$(echo -n ok)|$(basename /a/b/file.txt .txt)|$(dirname /a/b/file.txt)"
echo "$(printf '%s=%04d' key 7)|$(printf '%d' -0)|$(printf '%d' 010)|$(printf '%-4s' x)"
x=1; y=$(printf '%n' x); echo "pctn=$x:$y"
echo "sub=$BASH_SUBSHELL:$(echo $BASH_SUBSHELL)"
echo prev >/dev/null; echo "last=$(echo foo bar):$_"
a=0; b=$(echo $((a=99))); echo "arith=$a:$b"
declare -n nr=v; echo "nref=$(echo $nr)"
echo() { printf 'OV:%s\n' "$*"; }; echo "fn=$(echo hi)"; unset -f echo
(set -u; u=$(echo "$UNSET_VAR_V112" 2>/dev/null); echo "nu=$?")
"#,
        ],
        0,
        concat!(
            "hi 42|ok|file|/a/b\n",
            "key=0007|0|8|x   \n",
            "pctn=1:\n",
            "sub=0:1\n",
            "last=foo bar:prev\n",
            "arith=0:99\n",
            "nref=42\n",
            "OV:fn=OV:hi\n",
            "nu=1\n",
        ),
    );

    // 5. jq fast paths ({id,score}, leaf index, map(.score+=1), group_by+add, join) + sort 2-key ties & high precision.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '{"id":1,"score":5,"x":9}\n{"id":2,"score":10,"x":8}\n' | jq -c '{id, score}'
printf '5\n' | jq -c '{a: .x?}'
printf '[{"score":1},{"x":2}]' | jq -c 'map(.score += 1)'
printf '[{"k":"b","v":2},{"k":"a","v":3},{"k":"b","v":4}]' | jq -c 'group_by(.k) | map({k: .[0].k, t: (map(.v) | add)})'
printf '[1, -0, 2.5, null, true, "hi"]' | jq -r 'join(",")'
printf 'a,g2,10\nb,g1,10000000000000000001\nc,g1,10000000000000000002\nd,g2,2\ne,g2,10.0\nonly1\n' | sort -t, -k2,2 -k3,3nr
"#,
        ],
        0,
        concat!(
            "{\"id\":1,\"score\":5}\n",
            "{\"id\":2,\"score\":10}\n",
            "[{\"score\":2},{\"x\":2,\"score\":1}]\n",
            "[{\"k\":\"a\",\"t\":3},{\"k\":\"b\",\"t\":6}]\n",
            "1,-0,2.5,,true,hi\n",
            "only1\n",
            "c,g1,10000000000000000002\n",
            "b,g1,10000000000000000001\n",
            "a,g2,10\n",
            "e,g2,10.0\n",
            "d,g2,2\n",
        ),
    );
}

#[test]
fn v112_perf_r2_and_compat_regressions() {
    let w = Work::new();

    // 1. awk: -0.0 formatting, gsub/gensub empty-match, POSIX leftmost-longest alternation,
    //    length(toupper/tolower/substr) including Unicode expansion (ß -> SS), index, and a[$1]=$2.
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{printf "%.2f|%.0f|%.2e|%.2g|%d\n", -0.0, -0.0, -0.0, -0.0, -0.0}'
awk 'BEGIN{s="ab"; n=gsub(/x*/, "-", s); print n, s; t="a"; m=gsub(/a*/, "X", t); print m, t}'
awk 'BEGIN{print gensub(/x*/, "-", "g", "ab")}'
printf 'aa\nabcd\n' | awk '{print match($0, /a|aa|ab|abcd/), RSTART, RLENGTH}'
printf 'aa\n' | awk '{s=$0; sub(/(a|aa)/, "<&>", s); print s; print gensub(/(a|aa)/, "<\\1>", "g", $0)}'
printf 'id1,grp4,10,HelloWorld\nid2,grp9,20,ß\n' | awk -F, '{print length(toupper($2)), length(tolower($4)), length(toupper($4)), length(substr($4,2,5)), index($0,"grp4")}'
printf 'k1,v1\nk2,v2\n' > j1.csv
printf 'k1,w1\nk3,w3\nk2,w2\n' > j2.csv
awk -F, 'NR==FNR{a[$1]=$2; next} $1 in a{print $1, a[$1], $2}' j1.csv j2.csv
"#,
        ],
        0,
        concat!(
            "-0.00|-0|-0.00e+00|-0|0\n",
            "3 -a-b-\n",
            "1 X\n",
            "-a-b-\n",
            "1 1 2\n",
            "1 1 4\n",
            "<aa>\n",
            "<aa>\n",
            "4 10 10 5 5\n",
            "4 1 2 0 0\n",
            "k1 v1 w1\n",
            "k2 v2 w2\n",
        ),
    );

    // 2. sed & grep: POSIX leftmost-longest alternation + grep -o whole-buf fast path.
    w.check(
        &[
            "-c",
            r#"
printf 'aa\nabcd\n' | sed -E 's/(a|aa)/<\1>/g'
printf 'aa\nabcd\n' | sed -E 's/a|aa|ab|abcd/[&]/g'
printf 'aa\nabcd\n' | sed -E '/a/s/a|aa/X/g'
printf 'aa\nabcd\n' | grep -Eo 'a|aa|ab|abcd'
printf 'abc\n' | grep -Eo 'a(b|bc)'
printf 'user=u1 user=u22\nno match\nuser=u333' | grep -oE 'user=u[0-9]+'
"#,
        ],
        0,
        concat!(
            "<aa>\n<a>bcd\n",
            "[aa]\n[abcd]\n",
            "X\nXbcd\n",
            "aa\nabcd\n",
            "abc\n",
            "user=u1\nuser=u22\nuser=u333\n",
        ),
    );

    // 3. read readonly variable semantics (status 2 for non-last, 1 for last/only/-a, no `read: ` prefix).
    w.check(
        &[
            "-c",
            r#"
(readonly a=old; b=prev; read -r a b <<< 'x y' 2>e1; rc=$?; err=$(<e1); echo "nonlast=$rc:$a:$b"; case "$err" in *"read: "*) echo BAD_PFX;; *"a: readonly variable"*) echo OK_ERR;; esac)
(readonly b=old; a=prev; read -r a b <<< 'x y' 2>e2; rc=$?; err=$(<e2); echo "last=$rc:$a:$b"; case "$err" in *"read: "*) echo BAD_PFX;; *"b: readonly variable"*) echo OK_ERR;; esac)
(readonly arr=old; read -r -a arr <<< 'x y' 2>e3; rc=$?; err=$(<e3); echo "arr=$rc"; case "$err" in *"read: "*) echo BAD_PFX;; *"arr: readonly variable"*) echo OK_ERR;; esac)
(read -r 1bad <<< 'x' 2>e4; rc=$?; err=$(<e4); echo "inv=$rc"; case "$err" in *"read: \`1bad': not a valid identifier"*) echo OK_INV;; esac)
"#,
        ],
        0,
        concat!(
            "nonlast=2:old:prev\n",
            "OK_ERR\n",
            "last=1:x:old\n",
            "OK_ERR\n",
            "arr=1\n",
            "OK_ERR\n",
            "inv=1\n",
            "OK_INV\n",
        ),
    );

    // 4. [[ =~ ]] POSIX leftmost-longest alternation + BASH_REMATCH in-place reuse & truncation.
    w.check(
        &[
            "-c",
            r#"
[[ aa =~ (a|aa) ]]; echo "${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ abcd =~ (ab|abc|abcd) ]]; echo "${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ foobar =~ foo(ba|bar)? ]]; echo "${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ a1b2 =~ (a)([0-9])(b)([0-9]) ]]; echo "len=${#BASH_REMATCH[@]}:${BASH_REMATCH[4]}"
[[ user=u42 =~ user=u([0-9]+) ]]; echo "len=${#BASH_REMATCH[@]}:${BASH_REMATCH[1]}:${BASH_REMATCH[4]}"
[[ nomatch =~ xyz ]]; echo "len=${#BASH_REMATCH[@]}"
"#,
        ],
        0,
        concat!(
            "aa:aa\n",
            "abcd:abcd\n",
            "foobar:bar\n",
            "len=5:2\n",
            "len=2:42:\n",
            "len=0\n",
        ),
    );

    // 5. Unterminated heredoc EOF warning in both -n (noexec) and normal execution.
    let o_n = w.check(&["-n", "-c", "cat <<END\nbody\n"], 0, "");
    let err_n = String::from_utf8_lossy(&o_n.stderr);
    assert!(
        err_n.contains("line 2: warning: here-document at line 1 delimited by end-of-file (wanted `END')"),
        "unexpected -n heredoc stderr: {err_n:?}"
    );
    let o_r = w.check(&["-c", "cat <<END\nbody\n"], 0, "body\n");
    let err_r = String::from_utf8_lossy(&o_r.stderr);
    assert!(
        err_r.contains("line 2: warning: here-document at line 1 delimited by end-of-file (wanted `END')"),
        "unexpected run heredoc stderr: {err_r:?}"
    );

    // 6. Live < <(cmd) process substitution streaming pipe + read -t timeout (142).
    w.check(
        &[
            "-c",
            r#"
read -r -t 0.05 x < <(sleep 0.3)
echo "timeout_rc=$? x=<$x>"
cat < <(printf 'line1\nline2\n')
"#,
        ],
        0,
        "timeout_rc=142 x=<>\nline1\nline2\n",
    );

    // 7. cut UTF-8 / field fast paths, fold chunked fast path, and tr -s single-byte squeeze.
    w.check(
        &[
            "-c",
            r#"
printf '你好世界abcdef\nshort\ncafé résumé' | cut -c1-4,7-9 --output-delimiter='|'
printf 'a,b,c,d\nno_delim\ne,f,g\n' | cut -d, -f1,3 -s
printf 'abcdefghij\n12345' | fold -w 4
printf 'hello world foo bar\n' | fold -s -w 10
printf 'a\tb\bc\rd\n' | fold -w 8
printf '   a   b    c   \n' | tr -s ' '
"#,
        ],
        0,
        concat!(
            "你好世界|cde\n",
            "shor\n",
            "café|ésu\n",
            "a,c\n",
            "e,g\n",
            "abcd\nefgh\nij\n1234\n5",
            "hello \nworld foo \nbar\n",
            "a\t\nb\x08c\rd\n",
            " a b c \n",
        ),
    );
}

#[test]
fn v113_deep_common_perf_regressions() {
    let w = Work::new();

    // 1. seq -f integer fast path & general format batching (crossing 10^6 %g boundary, signs, width, #, %%).
    w.check(
        &[
            "-c",
            r#"
seq -f 'item_%06g' 999998 1000002
seq -s ',' -f '%+06g' -2 1 2
seq -s ',' -f '%-6g' -2 1 2
seq -s ',' -f '% 6g' -2 1 2
seq -s ',' -f '%#.0f' 1 2
seq -s ',' -f '%.0f%%' 1 2
seq -s ',' -f '%.2f' 1 2
"#,
        ],
        0,
        concat!(
            "item_999998\n",
            "item_999999\n",
            "item_01e+06\n",
            "item_01e+06\n",
            "item_01e+06\n",
            "-00002,-00001,+00000,+00001,+00002\n",
            "-2    ,-1    ,0     ,1     ,2     \n",
            "    -2,    -1,     0,     1,     2\n",
            "1.,2.\n",
            "1%,2%\n",
            "1.00,2.00\n",
        ),
    );

    // 2. od byte/LUT stack formatting, chunked duplicate '*' compression, -v, -j/-N, big-endian, multi-format & -tx1z.
    w.check(
        &[
            "-c",
            r#"
printf 'hello\x00\x01\xff' | od -An -tx1
printf 'ABCD' | od -An --endian=big -tx2
printf 'ABCD' | od -An -to2
printf 'ABCD' | od -An -td1
printf 'ABCD' | od -An -tu4
printf 'A\n\t\x7f' | od -An -tc
printf 'hi\n' | od -tx1z
printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA' | od -tx1
printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA' | od -v -An -tx1
printf '0123456789' | od -j 2 -N 4 -An -tx1
"#,
        ],
        0,
        concat!(
            " 68 65 6c 6c 6f 00 01 ff\n",
            " 4142 4344\n",
            " 041101 042103\n",
            "   65   66   67   68\n",
            " 1145258561\n",
            "   A  \\n  \\t 177\n",
            "0000000 68 69 0a                                         >hi.<\n",
            "0000003\n",
            "0000000 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41\n",
            "*\n",
            "0000060\n",
            " 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41\n",
            " 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41 41\n",
            " 32 33 34 35\n",
        ),
    );

    // 3. wc LUT word counting (ASCII, UTF-8, C locale 0xa0 POSIX vs non-POSIX) & parallel multi-file ordering (>= 32 files + errors).
    let mut wc_args = Vec::new();
    for i in 0..40 {
        let name = format!("wc_{:02}.txt", i);
        if i == 17 {
            // Leave missing to verify error ordering in parallel path.
            wc_args.push(name);
            continue;
        }
        let body = "one two three\n".repeat(i % 5 + 1);
        w.write(&name, &body);
        wc_args.push(name);
    }
    fs::create_dir(w.0.join("wc_dir")).unwrap();
    wc_args.insert(30, "wc_dir".to_string());
    let wc_cmd = format!(
        r#"
printf '  hello   world\tfoo\nbar\nbaz  ' | wc -lwc
printf '你好 世界  test\n' | wc -w
printf 'a\xa0b\n' | LC_ALL=C wc -w
printf 'a\xa0b\n' | LC_ALL=C POSIXLY_CORRECT=1 wc -w
wc -l {} 2>wc_err.txt
rc=$?
echo "wc_rc=$rc"
grep -c 'wc_17.txt' wc_err.txt
grep -c 'wc_dir' wc_err.txt
"#,
        wc_args.join(" ")
    );
    let out_wc = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["-c", &wc_cmd])
        .env_remove("FLASH_SH_APPLET")
        .env("FLASH_SH_JQ", "builtin")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(out_wc.status.code(), Some(0));
    let wc_s = String::from_utf8_lossy(&out_wc.stdout);
    let mut wc_lines = wc_s.lines();
    assert_eq!(wc_lines.next().unwrap().split_whitespace().collect::<Vec<_>>(), vec!["2", "5", "29"]);
    assert_eq!(wc_lines.next().unwrap().trim(), "3");
    assert_eq!(wc_lines.next().unwrap().trim(), "2");
    assert_eq!(wc_lines.next().unwrap().trim(), "1");
    // Verify exact ordering for parallel wc -l output (40 files + 1 dir + total, skipping missing wc_17.txt).
    let mut expected_total = 0usize;
    for item in &wc_args {
        if item == "wc_17.txt" {
            continue;
        }
        let line = wc_lines.next().unwrap();
        let parts: Vec<&str> = line.split_whitespace().collect();
        if item == "wc_dir" {
            assert_eq!(parts, vec!["0", "wc_dir"]);
        } else {
            let idx: usize = item[3..5].parse().unwrap();
            let n = idx % 5 + 1;
            expected_total += n;
            assert_eq!(parts, vec![n.to_string().as_str(), item.as_str()]);
        }
    }
    assert_eq!(
        wc_lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        vec![expected_total.to_string().as_str(), "total"]
    );
    assert_eq!(wc_lines.next().unwrap(), "wc_rc=1");
    assert_eq!(wc_lines.next().unwrap(), "1");
    assert_eq!(wc_lines.next().unwrap(), "1");

    // 4. awk asort/asorti fast paths, multi-field print, tolower/toupper/substr/gensub direct output & pattern-only print.
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN {
    a["x"] = 10; a["y"] = 2; a["z"] = "100"; a["w"] = "abc"
    n = asort(a, b)
    for (i = 1; i <= n; i++) printf "%s%s", b[i], (i < n ? "," : "\n")
    printf "orig_x=%s\n", a["x"]
    m = asort(a, c, "@val_num_desc")
    for (i = 1; i <= m; i++) printf "%s%s", c[i], (i < m ? "," : "\n")
    k = asorti(a, d, "@ind_str_asc")
    for (i = 1; i <= k; i++) printf "%s%s", d[i], (i < k ? "," : "\n")
}'
printf 'a,b,c,d,e\nx,y\n\n' | awk -F, -v OFS='|' '{print $1, $4, $2}'
printf 'Hello_WORLD\nÄöÜ\n' | awk '{print tolower($0) "|" toupper($0)}'
printf 'abcdefghij\n你好世界xyz\n' | awk '{print substr($0, 2, 4) "|" substr($0, -3, 2) "|" substr($0, 2, 0)}'
printf 'req=123 req=456\naaa\n' | awk '{print gensub(/req=([0-9]+)/, "id=\\1(&)", 1) "|" gensub(/req=([0-9]+)/, "id=\\1", "g") "|" gensub(/(a|aa)/, "[\\1]", 1)}'
printf 'keep1\nskip\nkeep2\n' | awk -v ORS=';' '/keep/'
echo
"#,
        ],
        0,
        concat!(
            "2,10,100,abc\n",
            "orig_x=10\n",
            "100,10,2,abc\n",
            "w,x,y,z\n",
            "a|d|b\n",
            "x||y\n",
            "||\n",
            "hello_world|HELLO_WORLD\n",
            "äöü|ÄÖÜ\n",
            "bcde|ab|\n",
            "好世界x|你好|\n",
            "id=123(req=123) req=456|id=123 id=456|req=123 req=456\n",
            "aaa|aaa|[aa]a\n",
            "keep1;keep2;\n",
        ),
    );

    // 5. sed multi -e fixed-capture & chunked output batching (including -n + p, multi-group, unterminated EOF).
    w.write("sed1.txt", "req=100 usr=alice\nreq=200 usr=bob");
    w.write("sed2.txt", "req=300 usr=carol\n");
    w.check(
        &[
            "-c",
            r#"
sed -E -e 's/req=([0-9]+)/id=\1/' -e 's/usr=([a-z]+)/u:\1/' sed1.txt sed2.txt
printf 'ab12\nxx\ncd34' | sed -n -E -e 's/([a-z]+)([0-9]+)/\2-\1/p'
"#,
        ],
        0,
        concat!(
            "id=100 u:alice\n",
            "id=200 u:bob\n",
            "id=300 u:carol\n",
            "12-ab\n",
            "34-cd",
        ),
    );

    // 6. grep -C/-B/-A whole_ctx_skip across >300 KiB chunks (with carry!), adjacent matches, -- separators, -n, -E, and CRLF.
    let mut big = Vec::with_capacity(340 * 1024);
    big.extend_from_slice(b"line00001 HIT_START\n");
    for i in 2..=5000 {
        let line = match i {
            4200 => format!("line{:05} HIT_FAR\n", i),
            4202 => format!("line{:05} HIT_NEAR\n", i),
            4999 => format!("line{:05} HIT_TAIL\n", i),
            _ => format!("line{:05} filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n", i),
        };
        big.extend_from_slice(line.as_bytes());
    }
    fs::write(w.0.join("ctx_big.txt"), &big).unwrap();
    w.write("ctx_crlf.txt", "a1\r\na2\r\nMATCH\r\na4\r\na5\r\n");
    w.check(
        &[
            "-c",
            r#"
grep -n -C 1 HIT ctx_big.txt
echo "---"
grep -n -E -C 1 'HIT_(FAR|TAIL)' ctx_big.txt
echo "---"
grep -C 1 MATCH ctx_crlf.txt | tr -d '\r'
"#,
        ],
        0,
        concat!(
            "1:line00001 HIT_START\n",
            "2-line00002 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "--\n",
            "4199-line04199 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "4200:line04200 HIT_FAR\n",
            "4201-line04201 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "4202:line04202 HIT_NEAR\n",
            "4203-line04203 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "--\n",
            "4998-line04998 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "4999:line04999 HIT_TAIL\n",
            "5000-line05000 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "---\n",
            "4199-line04199 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "4200:line04200 HIT_FAR\n",
            "4201-line04201 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "--\n",
            "4998-line04998 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "4999:line04999 HIT_TAIL\n",
            "5000-line05000 filler_padding_text_0123456789abcdefghijklmnopqrstuvwxyz\n",
            "---\n",
            "a2\n",
            "MATCH\n",
            "a4\n",
        ),
    );

    // 7. Shell param // + case fast paths, cached [[ == glob ]] & case, and assoc write/read guardrails.
    w.check(
        &[
            "-c",
            r#"
s='a_b_c_a'
echo "${s//_/-}|${s/_/-}|${s/#a/Z}|${s/%a/Z}|${s/#/PRE_}|${s/%/_SUF}"
echo "${s//a/[&]}"
shopt -s nocasematch
echo "${s//A/X}"
shopt -u nocasematch
t='abCd'; u='äÖ'
echo "${t^^}|${t^}|${t,,}|${t,}|${t~~}|${t~}|${u^^}|${u,,}"
v='Item_42_End'
[[ $v == *_[0-9]*_End ]] && echo G1
[[ $v == *_[0-9]*_end ]] || echo G2
shopt -s nocasematch
[[ $v == *_[0-9]*_end ]] && echo G3
[[ $v == 'item_42_end' ]] && echo G4
case $v in *_[0-9]*_end) echo C1;; esac
shopt -u nocasematch
case $v in 'Item_42_End') echo C2;; esac
declare -A m; sum=0
for ((i=1; i<=5; i++)); do m[k$i]=$i; ((sum += m[k$i])); done
m[k1]+=9
echo "sum=$sum k1=${m[k1]}"
declare -Ai mi; mi[x]='2+3'; echo "mi=${mi[x]}"
(declare -r -A ro=([a]=1); ro[a]=2) 2>/dev/null
echo "ro_rc=$?"
(set -u; declare -A umap=([a]=1); echo $((umap[missing])) 2>/dev/null; echo "SHOULD_NOT_PRINT") 2>/dev/null
echo "u_nonzero=$(($? != 0))"
"#,
        ],
        0,
        concat!(
            "a-b-c-a|a-b_c_a|Z_b_c_a|a_b_c_Z|PRE_a_b_c_a|a_b_c_a_SUF\n",
            "[a]_b_c_[a]\n",
            "X_b_c_X\n",
            "ABCD|AbCd|abcd|abCd|ABcD|AbCd|ÄÖ|äö\n",
            "G1\n",
            "G2\n",
            "G3\n",
            "G4\n",
            "C1\n",
            "C2\n",
            "sum=15 k1=19\n",
            "mi=5\n",
            "ro_rc=1\n",
            "u_nonzero=1\n",
        ),
    );

    // 8. jq JSON_ESC_LUT escapes, duplicate keys, object pooling on NDJSON, select+bin fast path & error propagation.
    w.write(
        "jq_in.jsonl",
        concat!(
            "{\"a\":1,\"a\":2,\"s\":\"q\\\"b\\\\n\\nt\\tr\\r\\u0000\\u001f\\u007f\"}\n",
            "{\"id\":1,\"status\":200}\n",
            "{\"id\":2,\"status\":500}\n",
        ),
    );
    w.check(
        &[
            "-c",
            r#"
jq -c 'select(.status == 500 or .a == 2)' jq_in.jsonl
printf '{"id":1,"x":10}\n{"id":2,"x":20}\n' | jq '.'
printf '42\n' | jq -c 'select(.status == 500)' 2>jq_err.txt
echo "jq_err_rc=$?"
grep -c 'Cannot index number' jq_err.txt
"#,
        ],
        0,
        concat!(
            "{\"a\":2,\"s\":\"q\\\"b\\\\n\\nt\\tr\\r\\u0000\\u001f\\u007f\"}\n",
            "{\"id\":2,\"status\":500}\n",
            "{\n  \"id\": 1,\n  \"x\": 10\n}\n",
            "{\n  \"id\": 2,\n  \"x\": 20\n}\n",
            "jq_err_rc=5\n",
            "1\n",
        ),
    );
}

#[test]
fn v113_compat_audit_fl01_fl22_regressions() {
    let w = Work::new();
    std::fs::create_dir_all(w.0.join("dir_arg")).unwrap();
    std::fs::create_dir_all(w.0.join("tree/real/leaf")).unwrap();
    w.write("a.txt", "a\n");
    w.write("b.txt", "b\n");
    w.write("na.txt", "A\nb");
    w.write("nb.txt", "C\n");
    w.write("c.awk", "C\n");

    // FL-01 (sed dir -> exit 4, missing -> exit 2), FL-08 (paste -s dir blank record),
    // FL-09 (sed multi-file unterminated emptied line), FL-12 (cut bare '-').
    w.check(
        &[
            "-c",
            r#"
sed -n '1p' dir_arg 2>/dev/null; echo "sed_dir_1p=$?"
sed 's/a/x/' dir_arg 2>/dev/null; echo "sed_dir_s=$?"
sed -n '1p' a.txt dir_arg b.txt 2>/dev/null; echo "sed_dir_mid=$?"
sed -n '1p' no_such_sed_file 2>/dev/null; echo "sed_miss=$?"
paste -s a.txt dir_arg b.txt 2>/dev/null; echo "paste_s_rc=$?"
sed -e 's/b//g' -e 's/q/r/g' na.txt nb.txt | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
printf 'one:two\n' | cut -c - 2>/dev/null; echo "cut_c=$?"
printf 'one:two\n' | cut -d : -f - 2>/dev/null; echo "cut_f=$?"
"#,
        ],
        0,
        concat!(
            "sed_dir_1p=4\n",
            "sed_dir_s=4\n",
            "a\n",
            "sed_dir_mid=4\n",
            "sed_miss=2\n",
            "a\n\nb\n",
            "paste_s_rc=1\n",
            "41 0a 0a 43 0a\n",
            "cut_c=1\n",
            "cut_f=1\n",
        ),
    );

    // FL-02 (xargs -P 2 flushes queued batches before failing on quote/-s error),
    // FL-03 (grep -P lazy+backref & grep -E -o leftmost-longest backref).
    w.check(
        &[
            "-c",
            r#"
printf 'a\n"b\n' | xargs -P 2 -L 1 printf '<%s>\n' 2>/dev/null; echo "xargs_q=$?"
printf 'aa\nbbbbbbbbbb\n' | xargs -P 2 -s 18 -n 1 printf '<%s>\n' 2>/dev/null; echo "xargs_s=$?"
printf 'zzz\n' | grep -P '(a+?)\1'; echo "grep_p_nm=$?"
printf 'aaaa\n' | grep -P -o '(a+?)\1'
printf 'aaaa\n' | grep -E -o '(a|aa)\1'
"#,
        ],
        0,
        concat!(
            "<a>\n",
            "xargs_q=1\n",
            "<aa>\n",
            "xargs_s=1\n",
            "grep_p_nm=1\n",
            "aa\naa\n",
            "aaaa\n",
        ),
    );

    // FL-04 (diff -i must not fold -I; diff -C 3 -I keeps change markers inside emitted hunk).
    w.write("di1", "foo\n");
    w.write("di2", "FOO\n");
    w.write("di3", "foo\nbar\n");
    w.write("di4", "FOO\nbar\n");
    w.write("dc1", "x\nIGN1\ny\n");
    w.write("dc2", "x\nIGN2\nY\n");
    w.check(
        &[
            "-c",
            r#"
diff -i -I '^FOO$' di3 di4 >/dev/null; echo "di_match=$?"
diff -C 3 -I '^IGN' dc1 dc2 | grep '^! '
"#,
        ],
        0,
        concat!(
            "di_match=0\n",
            "! IGN1\n",
            "! y\n",
            "! IGN2\n",
            "! Y\n",
        ),
    );

    // FL-05 (awk implicit stdin ignores later ARGV additions; missing file is fatal, skips END).
    w.check(
        &[
            "-c",
            r#"
printf 'I\n' | awk 'BEGIN{ARGC=2} NR==1{ARGV[2]="c.awk";ARGC=3} {print}'
printf 'I\n' | awk 'NR==1{ARGV[2]="c.awk";ARGC=3} {print}' -
awk 'BEGIN{print "B"} {print} END{print "E"}' no_such_awk_file a.txt 2>/dev/null; echo "awk_miss=$?"
"#,
        ],
        0,
        concat!(
            "I\n",
            "I\nC\n",
            "B\n",
            "awk_miss=2\n",
        ),
    );

    // FL-06 (jq nth(-1), any/all short-circuit, nested contains type mismatch -> false).
    w.check(
        &[
            "-c",
            r#"
jq -n '[1,2,3] | nth(-1)'
jq -n '[0] | any((true, 1/0))'
jq -n '[0] | all((false, 1/0))'
jq -n '{"a":"1"} | contains({"a":1})'
jq -n '1 | contains("x")' 2>/dev/null; echo "jq_top=$?"
"#,
        ],
        0,
        concat!(
            "3\n",
            "true\n",
            "false\n",
            "false\n",
            "jq_top=5\n",
        ),
    );

    // FL-07 (globstar non-existent prefix), FL-10 (sort -nu locale decimal/thousands),
    // FL-14 (mapfile into declare -ai), FL-16 (date DST gap + %::z/%:::z + negative sub-ns),
    // FL-17 (printf %, %c '', %.0f >2^53).
    w.check(
        &[
            "-c",
            r#"
shopt -s globstar nullglob
set -- tree/**/missing/**
echo "glob_n=$#"
printf '1,2 A\n1,15 B\n' | LC_ALL=de_DE.utf8 sort -nu
printf '1,500\n2\n' | LC_ALL=en_US.utf8 sort -n
declare -ai ma
mapfile -t ma <<< $'2+3\n4*2'
echo "ma=${ma[0]},${ma[1]}"
TZ=America/New_York date -d '2024-03-10 02:30:00 tomorrow' '+%F %T %z' 2>/dev/null; echo "dst_gap=$?"
TZ=America/New_York date -d '2024-03-10 01:30:00 tomorrow' '+%F %T %z'
TZ=UTC0 date -d '2000-01-02' '+%:z %::z %:::z'
TZ=UTC0 date -d '@-0.0000000009' '+%s %N'
printf '%' 2>/dev/null; echo "pf_pct=$?"
printf 'A%cB' '' | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
LC_ALL=C printf '%.0f\n' 9007199254740993
"#,
        ],
        0,
        concat!(
            "glob_n=0\n",
            "1,15 B\n1,2 A\n",
            "2\n1,500\n",
            "ma=5,8\n",
            "dst_gap=1\n",
            "2024-03-11 01:30:00 -0400\n",
            "+00:00 +00:00:00 +00\n",
            "-1 999999999\n",
            "pf_pct=1\n",
            "41 00 42\n",
            "9007199254740993\n",
        ),
    );

    // FL-13 (arith comma side effect + subscript syntax error in -c & file mode),
    // FL-18 (lastpipe ERR trap & set -e EXIT PIPESTATUS),
    // FL-19 (read -a / scalar declare -i error in -c & file mode + raw non-UTF-8 bytes).
    w.check(
        &[
            "-c",
            r#"
a=9; ((a=1,2 +)) 2>/dev/null; echo "comma=$?,$a"
a=9; (((a=1,2+))) 2>/dev/null; echo "pcomma=$?,$a"
(a=(9); if ((a[+]=2)); then echo Y; else echo N; fi; echo AFTER) 2>/dev/null; echo "sub_c=$?"
shopt -s lastpipe
trap 'printf "ERR %s [%s]\n" "$?" "${PIPESTATUS[*]}"' ERR
: | false
printf 'after1 %s [%s]\n' "$?" "${PIPESTATUS[*]}"
! : | false
printf 'after2 %s [%s]\n' "$?" "${PIPESTATUS[*]}"
trap - ERR
(declare -ai ra; if read -a ra <<< '2+'; then echo OK; else echo FAIL; fi; echo CONT) 2>/dev/null; echo "read_ai_c=$?"
printf 'a b\377c\n' | { IFS= read -r x; printf '%s' "$x"; } | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
printf 'a b\377c\n' | { read -a arr; printf '%s|%s' "${arr[0]}" "${arr[1]}"; } | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
"#,
        ],
        0,
        concat!(
            "comma=1,1\n",
            "pcomma=1,1\n",
            "sub_c=1\n",
            "ERR 1 [1]\n",
            "ERR 1 [0 1]\n",
            "after1 1 [0 1]\n",
            "ERR 1 [1]\n",
            "after2 0 [0 1]\n",
            "read_ai_c=1\n",
            "61 20 62 ff 63\n",
            "61 7c 62 ff 63\n",
        ),
    );
    w.write(
        "file_modes.sh",
        concat!(
            "a=(9)\n",
            "if ((a[+]=2)); then echo Y; else echo N; fi\n",
            "echo AFTER_SUB\n",
            "declare -ai ra\n",
            "if read -a ra <<< '2+'; then echo OK; else echo FAIL; fi\n",
            "echo AFTER_READ\n",
        ),
    );
    let out = w.check(&["file_modes.sh"], 0, "AFTER_SUB\nAFTER_READ\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("((:"), "subscript error should not have ((: prefix: {stderr}");
    assert!(stderr.contains("read:"), "read int-array error should have read: prefix: {stderr}");

    // FL-20 (seq -f exact decimal, >2^53 ints including %f/%.2Lf, -w leading zeros),
    // FL-21 (split mode conflict, invalid counts, -n balanced remainder),
    // FL-22 (join -t '' whole-line & -e on empty key/field).
    w.write("j1", "a,1\n\nb,2\n");
    w.write("j2", "a,1\n\nb,2\n");
    w.write("j3", ",x\n");
    w.write("j4", ",y\n");
    w.check(
        &[
            "-c",
            r#"
seq -f '%.1f' 0 0.1 0.3
seq -f '%.0f' 9007199254740991 9007199254740995
seq -f '%.2Lf' 9007199254740992 9007199254740994
seq -f '[%f]' 18446744073709551614 18446744073709551615
seq -w 001 003
printf 'a\nb\n' | split -l 1 -b 1 - sp_ 2>/dev/null; echo "sp_conf=$?"
printf 'a\nb\n' | split -l wat - sp_ 2>/dev/null; echo "sp_bad=$?"
printf 'abcdefg' | split -n 3 - spn_ && printf '%s:%s:%s\n' "$(cat spn_aa)" "$(cat spn_ab)" "$(cat spn_ac)"
join -t '' j1 j2
join -t , -e EMPTY -o 0,1.2,2.2 j3 j4
"#,
        ],
        0,
        concat!(
            "0.0\n0.1\n0.2\n0.3\n",
            "9007199254740991\n9007199254740992\n9007199254740993\n9007199254740994\n9007199254740995\n",
            "9007199254740992.00\n9007199254740993.00\n9007199254740994.00\n",
            "[18446744073709551614.000000]\n[18446744073709551615.000000]\n",
            "001\n002\n003\n",
            "sp_conf=1\n",
            "sp_bad=1\n",
            "ab:cd:efg\n",
            "a,1\n\nb,2\n",
            "EMPTY,x,y\n",
        ),
    );

    // FL-15 (find -L -maxdepth N symlink loop detection before print; find -H/-L root -xtype l/d).
    std::fs::create_dir_all(w.0.join("ftree/a")).unwrap();
    #[cfg(unix)]
    let link_ok = std::os::unix::fs::symlink(".", w.0.join("ftree/a/self")).is_ok()
        && std::os::unix::fs::symlink("ftree", w.0.join("flink")).is_ok();
    #[cfg(windows)]
    let link_ok = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(w.0.join("ftree/a/self"))
        .arg(w.0.join("ftree/a"))
        .output()
        .is_ok_and(|o| o.status.success())
        && std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(w.0.join("flink"))
            .arg(w.0.join("ftree"))
            .output()
            .is_ok_and(|o| o.status.success());
    if link_ok {
        w.check(
            &[
                "-c",
                r#"
find -L ftree -maxdepth 2 -print 2>loop.err; echo "loop_rc=$?"
grep -c 'File system loop detected' loop.err
printf 'H-l=%s H-d=%s L-l=%s P-d=%s\n' \
  "$(find -H flink -maxdepth 0 -xtype l)" \
  "$(find -H flink -maxdepth 0 -xtype d)" \
  "$(find -L flink -maxdepth 0 -xtype l)" \
  "$(find -P flink -maxdepth 0 -xtype d)"
"#,
            ],
            0,
            concat!(
                "ftree\n",
                "ftree/a\n",
                "loop_rc=1\n",
                "1\n",
                "H-l=flink H-d= L-l=flink P-d=flink\n",
            ),
        );
        let _ = std::fs::remove_dir(w.0.join("ftree/a/self")).or_else(|_| std::fs::remove_file(w.0.join("ftree/a/self")));
        let _ = std::fs::remove_dir(w.0.join("flink")).or_else(|_| std::fs::remove_file(w.0.join("flink")));
    }
}

#[test]
fn v113_deep_compat_wave2_regressions() {
    let w = Work::new();

    // 1. date: -f batch mode (file, stdin, invalid continuation, NUL truncation, -f/-d conflict, @comma epoch).
    std::fs::write(w.0.join("dates_ok.txt"), b"@0\0ignored\nnot-a-date\n@1\n").unwrap();
    w.check(
        &[
            "-c",
            r#"
TZ=UTC0 date -f dates_ok.txt '+%s.%N' 2>/dev/null; echo "f_rc=$?"
printf '@0\n@2\n' | TZ=UTC0 date -f - '+%s'
TZ=UTC0 date -d @0 -f dates_ok.txt '+%s' 2>/dev/null; echo "conf_rc=$?"
TZ=UTC0 date -d '@12,03' '+%s|%3N'
TZ=UTC0 date -d '@-12,03' '+%s|%3N'
"#,
        ],
        0,
        concat!(
            "0.000000000\n",
            "1.000000000\n",
            "f_rc=1\n",
            "0\n2\n",
            "conf_rc=1\n",
            "12|030\n",
            "-13|970\n",
        ),
    );

    // 2. awk: redirected getline leaves NR/FNR intact; runtime ARGV/ARGC expansion after stdin fallback.
    std::fs::write(w.0.join("a.txt"), b"A1\nA2\n").unwrap();
    std::fs::write(w.0.join("c.txt"), b"C1\nC2\n").unwrap();
    w.check(
        &[
            "-c",
            r#"
awk '{if (NR==1) { getline x < "c.txt"; printf "G:%d:%d:%s\n", NR, FNR, x } printf "R:%d:%d:%s\n", NR, FNR, $0}' a.txt
printf 'I1\nI2\n' | awk '{if (NR==1) { ARGV[2]="c.txt"; if (ARGC<3) ARGC=3 } printf "%s:%d:%d:%s\n", FILENAME, FNR, NR, $0}'
printf 'I1\n' | awk 'BEGIN{ARGC=0} {if (NR==1) { ARGV[2]="c.txt"; ARGC=3 } printf "%s:%d:%s\n", FILENAME, NR, $0}' a.txt
printf 'I1\n' | awk 'BEGIN{delete ARGV[1]} {if (NR==1) { ARGV[2]="c.txt"; ARGC=3 } printf "%s:%d:%s\n", FILENAME, NR, $0}' a.txt
"#,
        ],
        0,
        concat!(
            "G:1:1:C1\n",
            "R:1:1:A1\n",
            "R:2:2:A2\n",
            "-:1:1:I1\n",
            "-:2:2:I2\n",
            "c.txt:1:3:C1\n",
            "c.txt:2:4:C2\n",
            "-:1:I1\n",
            "c.txt:2:C1\n",
            "c.txt:3:C2\n",
            "-:1:I1\n",
        ),
    );

    // 3. seq: -0.0 sign preservation (with and without -w) and inf bounds.
    w.check(
        &[
            "-c",
            r#"
seq -- -0.0 0.5 0.5
seq -w -- -0.0 0.5 1.0
seq -- inf 2; echo "inf_rc=$?"
"#,
        ],
        0,
        "-0.0\n0.5\n-0.0\n00.5\n01.0\ninf_rc=0\n",
    );

    // 4. join: multi-char -t, C vs UTF-8 multibyte -t, POSIX isblank, --header empty left,
    // --check-order abort before print, and GNU seen_unpairable disorder timing.
    std::fs::write(w.0.join("ju1"), "aé1\n".as_bytes()).unwrap();
    std::fs::write(w.0.join("ju2"), "aé2\n".as_bytes()).unwrap();
    std::fs::write(w.0.join("jws1"), b"a\x0bx 1\n").unwrap();
    std::fs::write(w.0.join("jws2"), b"a\x0bx 2\n").unwrap();
    std::fs::write(w.0.join("jempty"), b"").unwrap();
    std::fs::write(w.0.join("jhdr"), b"H2 B\na 2\n").unwrap();
    std::fs::write(w.0.join("jun1"), b"b B\na A\nc C\n").unwrap();
    std::fs::write(w.0.join("jun2"), b"b Y\nc Z\nd Q\n").unwrap();
    std::fs::write(w.0.join("jun3"), b"b B\na A\n0 0\n").unwrap();
    w.check(
        &[
            "-c",
            r#"
join -t '::' ju1 ju2 2>/dev/null; echo "mc_rc=$?"
LC_ALL=C join -t 'é' ju1 ju2 2>/dev/null; echo "c_mb_rc=$?"
LC_ALL=C.UTF-8 join -t 'é' ju1 ju2
join jws1 jws2
join --header jempty jhdr
join -t : jun1 jun2; echo "unp1_rc=$?"
join --check-order -t : jun1 jun2 2>/dev/null; echo "chk_rc=$?"
join -t : jun3 jun2 2>/dev/null; echo "unp2_rc=$?"
"#,
        ],
        0,
        concat!(
            "mc_rc=1\n",
            "c_mb_rc=1\n",
            "aé1é2\n",
            "a\x0bx 1 2\n",
            "H2 B\n",
            "unp1_rc=0\n",
            "chk_rc=1\n",
            "unp2_rc=1\n",
        ),
    );

    // 5. printf: %b width/precision before \c, %#.3g on -0, LC_ALL=C \uXXXX, de_DE comma float.
    w.check(
        &[
            "-c",
            r#"
printf '<%5.1b>X\n' 'ab\cdef'; echo "after1"
printf '<%-5.2b>X\n' 'abc\cdef'; echo "after2"
printf '%#.3g\n' -0
LC_ALL=C printf '%b\n' '\u00e9'
LC_ALL=de_DE.utf8 printf '%.2f\n' 1,25
LC_ALL=de_DE.utf8 printf '%.2f\n' 1.25 2>/dev/null; echo "dot_rc=$?"
"#,
        ],
        0,
        concat!(
            "<    aafter1\n",
            "<ab   after2\n",
            "-0.00\n",
            "\\u00E9\n",
            "1,25\n",
            "1,00\n",
            "dot_rc=1\n",
        ),
    );

    // 6. arith-flow: partial parenthesized LHS, ArithAbort vs CmdAbort under set -e / posix,
    // and IntArith (-c exits 1, file continues even under set -e / set -o posix).
    let file_script = w.0.join("arith_file.sh");
    std::fs::write(
        &file_script,
        concat!(
            "set -e\n",
            "a=9\n",
            "declare -i v=8; v='08+1-08'; echo \"should_skip1\"\n",
            "array=(z o); printf '%s\\n' \"${array[a[+]=2]}\"; echo \"should_skip2\"\n",
            "(( a[+]=2 )); echo \"should_skip3\"\n",
            "x='a[+]=2'; printf '%s\\n' \"$((x))\"; echo \"should_skip4\"\n",
            "printf '%s\\n' \"$((1+))\"; echo \"should_skip5\"\n",
            "echo \"file_ok:$a\"\n",
        ),
    )
    .unwrap();
    let posix_file = w.0.join("arith_posix.sh");
    std::fs::write(
        &posix_file,
        concat!(
            "set -o posix\n",
            "declare -i v=8; v='08+1-08'; echo \"skip\"\n",
            "echo \"after_int\"\n",
            "printf '%s\\n' \"$((1+))\"\n",
            "echo \"after_arith\"\n",
        ),
    )
    .unwrap();
    w.check(
        &[
            "-c",
            r#"
a=9; (( (a=1)+ )) 2>/dev/null; echo "lhs_a=$a"
bash -c $'set -e\nprintf "%s" "$((1+))" 2>/dev/null; echo "skip"\necho "e_arith_ok"' 2>/dev/null
bash -c $'set -e\ns=abc; printf "%s" "${s:0:-9}" 2>/dev/null; echo "skip"\necho "e_sub_ok"' 2>/dev/null
bash -c 'set -o posix; printf "%s" "$((1+))" 2>/dev/null; echo "no"' 2>/dev/null; echo "posix_c_rc=$?"
bash -c 'set -o posix; x="a[+]=2"; printf "%s" "$((x))" 2>/dev/null; echo "no"' 2>/dev/null; echo "sub_var_rc=$?"
bash -c 'set -e; readonly r=1; r=2 2>/dev/null; echo "no"' 2>/dev/null; echo "ro_e_rc=$?"
bash arith_file.sh 2>/dev/null
bash arith_posix.sh 2>/dev/null; echo "posix_f_rc=$?"
"#,
        ],
        0,
        concat!(
            "lhs_a=1\n",
            "e_arith_ok\n",
            "e_sub_ok\n",
            "posix_c_rc=127\n",
            "sub_var_rc=1\n",
            "ro_e_rc=1\n",
            "file_ok:9\n",
            "after_int\n",
            "posix_f_rc=1\n",
        ),
    );

    // 7. grep -P & -w: non-capturing, lookahead, ASCII \w/-w, alternation/lazy -w backtracking.
    w.check(
        &[
            "-c",
            r#"
printf 'aa\nab\n' | grep -P -e '(?:(a))\1'
printf 'aa\nab\n' | grep -P -e '(?=(a))\1'
printf 'a\nb\n' | grep -P -e '(?!a)b'
printf 'éé\nAA\n_aa\néaa\naaé\n' | LC_ALL=C.UTF-8 grep -P -e '(\w)\1'
printf 'éaa\naaé\n_aa\n' | LC_ALL=C.UTF-8 grep -P -w -e '(a|aa)\1'
printf 'aa aa\nab\n' | grep -P -w -e '(a|aa)'
printf 'aa aa\nab\n' | grep -P -w -e 'a+?'
printf 'aa aa\nab\n' | grep -E -w -e 'a|aa'
printf 'aa aa\nab\n' | grep -G -w -e 'a\|aa'
"#,
        ],
        0,
        concat!(
            "aa\n",
            "aa\n",
            "ab\n",
            "b\n",
            "AA\n_aa\néaa\naaé\n",
            "éaa\naaé\n",
            "aa aa\n",
            "aa aa\n",
            "aa aa\n",
            "aa aa\n",
        ),
    );
}

#[test]
fn v114_perf_and_compat_regressions() {
    use std::io::Write as _;
    use std::process::Stdio;
    let w = Work::new();

    // 1. Incremental line-by-line parsing, alias/unalias/BASH_ALIASES, and streaming -s stdin.
    let out_inc = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["-c", "echo line1\nif then"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(out_inc.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&out_inc.stdout), "line1\n");

    let out_same = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["-c", "echo line1; if then"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(out_same.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&out_same.stdout), "");

    w.check(
        &[
            "-c",
            r#"
shopt -s expand_aliases
alias greet='echo hello'
greet world
alias run='echo '
alias target='WORLD'
run target
alias echo='echo prefix'
echo hi
unalias echo
printf '%s\n' "${BASH_ALIASES[greet]}"
alias a='echo 1'
alias a
unalias a
alias a 2>/dev/null; echo "rc1=$?"
unalias -a
echo "cnt=${#BASH_ALIASES[@]}"
"#,
        ],
        0,
        concat!(
            "hello world\n",
            "WORLD\n",
            "prefix hi\n",
            "echo hello\n",
            "alias a='echo 1'\n",
            "rc1=1\n",
            "cnt=0\n",
        ),
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .arg("-s")
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"if true; then\nread -r line\necho \"got:<$line>\"\nfi\npayload line\n")
        .unwrap();
    let out_s = child.wait_with_output().unwrap();
    assert_eq!(out_s.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out_s.stdout), "got:<payload line>\n");

    let mut child2 = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .arg("-s")
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(b"IFS= read -r x; printf '<%s>\\n' \"$x\"\nsecond line data\n")
        .unwrap();
    let out_s2 = child2.wait_with_output().unwrap();
    assert_eq!(out_s2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out_s2.stdout), "<second line data>\n");

    // 2. grep -P lookbehind (fixed & variable length), SIMD prefilter, and parallel -c (>4 MiB).
    w.check(
        &[
            "-c",
            r#"
printf 'foo123\nbar456\nbaz789\nbar12 bar34\n' | grep -Po '(?<=bar)[0-9]+'
printf 'foobar\nbazbar\nbar\n' | grep -Po '(?<!foo)bar'
printf 'a1\nbc2\nd3\n' | grep -Po '(?<=a|bc)[0-9]+'
printf 'ababab\n' | grep -Po '(?<=ab)a'
"#,
        ],
        0,
        "456\n12\n34\nbar\nbar\n1\n2\na\na\n",
    );
    let mut big_p = Vec::with_capacity(4_500_000);
    for i in 0..60_000 {
        let lvl = if i % 10 == 0 { "ERROR" } else { "INFO " };
        let svc = i % 12;
        let line = format!("2026-12-23T00:00:00Z {} svc-{:02} req={:07} padding_payload_abcdefghijkl\n", lvl, svc, i);
        big_p.extend_from_slice(line.as_bytes());
    }
    fs::write(w.0.join("big_pcre.log"), &big_p).unwrap();
    w.check(
        &[
            "-c",
            "grep -Pc 'ERROR(?=.*svc-06)' big_pcre.log; grep -Po '(?<=ERROR svc-06 req=)[0-9]+' big_pcre.log | wc -l",
        ],
        0,
        "1000\n1000\n",
    );

    // 3. awk PROCINFO["sorted_in"], 3-arg match reuse/reset, FPAT gawk empty-field parity, regex FS LUT, and for-in safety.
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN{
    a["c"]=1; a["a"]=3; a["b"]=2
    PROCINFO["sorted_in"]="@ind_str_asc"
    for(k in a) printf "%s=%d ", k, a[k]; print ""
    PROCINFO["sorted_in"]="@val_num_desc"
    for(k in a) printf "%s=%d ", k, a[k]; print ""
    PROCINFO["sorted_in"]="@ind_str_desc"
    for(k in a) { if(k=="b") delete a["a"]; printf "%s ", k }; print ""
}'
printf 'req=10\nno_match\nreq=25\n' | awk '{r=match($0, /req=([0-9]+)/, m); print r, RSTART, RLENGTH, m[0], m[1], m[1,"start"], m[1,"length"]}'
printf '"a, 1","b",3,"c"\na,,b\n,a,\n,\n"",a,"b,c"d,e\n' | awk 'BEGIN{FPAT="([^,]*)|(\"[^\"]+\")"} {printf "%d:", NF; for(i=1;i<=NF;i++) printf "<%s>", $i; print ""}'
printf '1,foo_bar,3,42.5,end\n,a__b,,99,\n' | awk -F'[,_]+' '{print NF, $1, $2, $4, $5}'
"#,
        ],
        0,
        concat!(
            "a=3 b=2 c=1 \n",
            "a=3 b=2 c=1 \n",
            "c b \n",
            "1 1 6 req=10 10 5 2\n",
            "0 0 -1    \n",
            "1 1 6 req=25 25 5 2\n",
            "4:<\"a, 1\"><\"b\"><3><\"c\">\n",
            "3:<a><><b>\n",
            "3:<><a><>\n",
            "2:<><>\n",
            "5:<\"\"><a><\"b,c\"><d><e>\n",
            "6 1 foo 3 42.5\n",
            "5  a 99 \n",
        ),
    );

    // 4. Shell CoW subshell, fused globstar, IFS=, read fast path (incl. IFS target), and fast applet cmdsub.
    fs::create_dir_all(w.0.join("gt/sub1/deep")).unwrap();
    fs::create_dir_all(w.0.join("gt/.hid")).unwrap();
    w.write("gt/top.txt", "1\n");
    w.write("gt/sub1/mid.txt", "2\n");
    w.write("gt/sub1/deep/bot.txt", "3\n");
    w.write("gt/.hid/secret.txt", "4\n");
    w.write("wc_in.txt", "l1\nl2\nl3\n");
    w.check(
        &[
            "-c",
            r#"
declare -A big=([k1]=v1 [k2]=v2)
( : )
( big[k1]=changed )
echo "${big[k1]}:${big[k2]}"
shopt -s globstar
g=(gt/**/*.txt)
printf '%s\n' "${g[@]}"
IFS=','
IFS=: read -r IFS b <<< "1:2"
echo "ifs=<$IFS> b=<$b>"
printf 'a,b,c,d,e\n1,2,3,,\n' | while IFS=, read -r x1 x2 x3 x4 x5; do echo "$x1|$x2|$x3|$x4|$x5"; done
n=$(wc -l < wc_in.txt)
echo "n=$n"
m=$(wc -l < no_such_file_v114 2>/dev/null); echo "mrc=$? m=<$m>"
"#,
        ],
        0,
        concat!(
            "v1:v2\n",
            "gt/sub1/deep/bot.txt\n",
            "gt/sub1/mid.txt\n",
            "gt/top.txt\n",
            "ifs=<,> b=<2>\n",
            "a|b|c|d|e\n",
            "1|2|3||\n",
            "n=3\n",
            "mrc=1 m=<>\n",
        ),
    );

    // 5. sed UTF-8 y///, SIMD range delete, l [WIDTH]; cmp EOF quotes; diff -x/-E/-Z/-p/-e/-y/-W; xargs -I; declare -a/-A='(...)'.
    w.write("y1.txt", "测试数据");
    w.write("y2.txt", "测试\n");
    w.write("d_in.txt", "1\n2\n3\n4\n5");
    w.write("cmp_a", "abc");
    w.write("cmp_b", "abcd");
    fs::create_dir_all(w.0.join("dx1")).unwrap();
    fs::create_dir_all(w.0.join("dx2")).unwrap();
    w.write("dx1/keep.txt", "1\n");
    w.write("dx1/skip.log", "1\n");
    w.write("dx2/keep.txt", "1\n");
    w.write("dx2/skip.log", "2\n");
    w.write("de1", "a\nb\nc\n");
    w.write("de2", "a\nB\nc\nd\n");
    w.write("dy1", "a\nb\n");
    w.write("dy2", "a\nc\n");
    w.write("dz1", "hello   \n");
    w.write("dz2", "hello\n");
    w.write("dtab1", "a\tb\n");
    w.write("dtab2", "a       b\n");
    w.write("dp1", "int foo() {\n  a;\n  b;\n  c;\n  d;\n  e;\n}\n");
    w.write("dp2", "int foo() {\n  a;\n  b;\n  c;\n  d;\n  E;\n}\n");
    w.check(
        &[
            "-c",
            r#"
sed 'y/测试数据/甲乙丙丁/' y1.txt y2.txt
sed '2,3d' d_in.txt; echo
printf 'a\tb\007c\n' | sed -n 'l 10'
printf '12345678901234567890\n' | sed -n 'l 10'
LC_ALL=C cmp cmp_a cmp_b 2>&1; echo "cmprc=$?"
LC_ALL=C.UTF-8 cmp cmp_a cmp_b 2>&1; echo "cmprc2=$?"
diff -r -x '*.log' dx1 dx2; echo "dxrc=$?"
diff -e de1 de2; echo "derc=$?"
diff -y -W 20 dy1 dy2; echo "dyrc=$?"
diff -Z dz1 dz2; echo "dzrc=$?"
diff -E dtab1 dtab2; echo "dErc=$?"
diff -up dp1 dp2 | grep '^@@'
printf '  a b  \n' | xargs -I{} echo '<{}>'
declare -a ca='(1 2 3)'
declare -A cm='([x]=1 [y]="a b")'
echo "${#ca[@]}:${ca[1]}|${#cm[@]}:${cm[x]}:${cm[y]}"
"#,
        ],
        0,
        concat!(
            "甲乙丙丁\n甲乙\n",
            "1\n4\n5\n",
            "a\\tb\\ac$\n",
            "123456789\\\n012345678\\\n90$\n",
            "cmp: EOF on 'cmp_a' after byte 3, in line 1\ncmprc=1\n",
            "cmp: EOF on \u{2018}cmp_a\u{2019} after byte 3, in line 1\ncmprc2=1\n",
            "dxrc=0\n",
            "3a\nd\n.\n2c\nB\n.\nderc=1\n",
            "a\ta\nb     |\tc\ndyrc=1\n",
            "dzrc=0\n",
            "dErc=0\n",
            "@@ -3,5 +3,5 @@ int foo() {\n",
            "<a b  >\n",
            "3:2|2:1:a b\n",
        ),
    );
}

#[test]
fn v115_perf_and_compat_regressions() {
    let w = Work::new();

    // 1. awk: regex RS (per-stream cursor, IGNORECASE, getline isolation), FIELDWIDTHS (ASCII/skip/*/UTF-8),
    //    split() char-class LUT ([...] vs [...]+), multi-dim subscript, IGNORECASE comparisons,
    //    positional printf %n$, switch/case/fallthrough/regex, and indirect @fn() calls.
    w.write("rs_a.txt", "x--y--z");
    w.write("rs_b.txt", "1--2--3");
    w.write("gl.txt", "alpha,10\nbeta,20\ngamma,30\n");
    w.check(
        &[
            "-c",
            r#"
printf 'a12b345c' | awk -v RS='[0-9]+' '{printf "<%s:%s>", $0, RT}'; echo
printf 'aSEP1bsep2c' | awk -v IGNORECASE=1 -v RS='sep[0-9]' '{printf "<%s:%s>", $0, RT}'; echo
awk -v RS='--' '{getline g < "rs_b.txt"; printf "[%s|%s]", $0, g} END{print ""}' rs_a.txt
awk 'BEGIN{while((getline line < "gl.txt")>0){n++; last=line} print n, last}'
printf 'abcdef123456\n' | awk -v FIELDWIDTHS='2 4 *' '{print $1,$2,$3}'
printf 'XXabYY1234\n' | awk -v FIELDWIDTHS='2:2 2:4' '{print $1,$2}'
printf '中文测试ab12\n' | awk -v FIELDWIDTHS='2 2 *' '{print $1,$2,$3}'
printf 'a,,b_c\n' | awk '{n=split($0,a,/[,_]/); printf "%d:%s|%s|%s|%s\n", n, a[1], a[2], a[3], a[4]}'
printf 'a,,b__c\n' | awk '{n=split($0,a,/[,_]+/); printf "%d:%s|%s|%s\n", n, a[1], a[2], a[3]}'
printf 'a,,b_c\n' | awk -F'[,_]' '{print NF, $1, $2, $3, $4}'
printf 'k1,g1,5\nk1,g1,7\nk2,g2,3\n' | awk -F, '{a[$1,$2]+=$3; c[$1,$2]++} END{print a["k1","g1"], c["k1","g1"], (("k2","g2") in a); delete a["k2","g2"]; print (("k2","g2") in a)}'
awk 'BEGIN{IGNORECASE=1; print ("a"=="A"), ("b">"A"), ("A"<"b"), ("a"!="A")}'
printf 'Hello\n' | awk 'BEGIN{IGNORECASE=1} {print ($1=="hello"), ("HELLO"==$1)}'
awk 'BEGIN{printf "%2$s=%1$d|%2$*1$s|\n", 4, "x"}'
awk 'BEGIN{
  for (i=1; i<=3; i++) {
    switch(i) {
      case 1: printf "one,"; break
      case 2: printf "two,"; break
      default: printf "other,"
    }
  }
  x="ab"
  switch(x) {
    case /a/: printf "R"
    case "z": printf "F"; break
    default: printf "D"
  }
  print ""
}'
awk 'function dbl(x){return x*2} BEGIN{fn="dbl"; t["op"]="dbl"; b="toupper"; print @fn(21), @t["op"](5), @b("hi")}'
awk 'BEGIN{print strftime("%Y-%m-%d %H:%M:%S", 0, 1)}'
"#,
        ],
        0,
        concat!(
            "<a:12><b:345><c:>\n",
            "<a:SEP1><b:sep2><c:>\n",
            "[x|1][y|2][z|3]\n",
            "3 gamma,30\n",
            "ab cdef 123456\n",
            "ab 1234\n",
            "中文 测试 ab12\n",
            "4:a||b|c\n",
            "3:a|b|c\n",
            "4 a  b c\n",
            "12 2 1\n0\n",
            "1 1 1 0\n",
            "1 1\n",
            "x=4|   x|\n",
            "one,two,other,RF\n",
            "42 10 HI\n",
            "1970-01-01 00:00:00\n",
        ),
    );

    // 2. Shell indexed/positional array slicing fast path & negative length error.
    w.check(
        &[
            "-c",
            r#"
a=(a b c d e)
echo "${a[@]: -3:2}|${a[@]:1:2}|${a[@]:2:0}|${#a[@]}"
( echo "${a[@]:1:-1}" ) 2>err1.txt; echo "rc1=$?"
grep -c 'substring expression < 0' err1.txt
set -- x y z w
echo "${@:2:2}"
( echo "${@:2:-1}" ) 2>err2.txt; echo "rc2=$?"
grep -c 'substring expression < 0' err2.txt
"#,
        ],
        0,
        concat!(
            "c d|b c||5\n",
            "rc1=1\n",
            "1\n",
            "y z\n",
            "rc2=1\n",
            "1\n",
        ),
    );

    // 3. wc -L (SWAR ASCII + tabs + UTF-8), shuf (zero-copy file + sparse -i -n).
    w.write("shuf_in.txt", "one\ntwo\nthree\nfour\nfive\n");
    w.check(
        &[
            "-c",
            r#"
printf 'abcd\n\ta\n中文12\n1234567890\n' | wc -lwcLm | awk '{print $1,$2,$3,$4,$5}'
shuf shuf_in.txt | sort | tr '\n' ','
echo
shuf -i 1-1000000 -n 50 | sort -nu | wc -l
"#,
        ],
        0,
        concat!(
            "4 4 24 28 10\n",
            "five,four,one,three,two,\n",
            "50\n",
        ),
    );

    // 4. grep -P \K, \Q...\E, \xHH/\x{HHHH}, -f -, and backref greedy/lazy.
    w.write("gf.txt", "foo\nbar\nbaz\n");
    w.check(
        &[
            "-c",
            r#"
printf 'key=val123 key=abc\n' | grep -Po 'key=\K[a-z0-9]+'
printf 'a:1 b:2\n' | grep -Po '(?<=a:)\K[0-9]+'
printf 'a.bA\n' | grep -P '\Qa.b\E\x41'
printf 'helloABworld\n' | grep -Po '\x{41}\x42'
printf 'a.b=123\n' | grep -Po '\Qa.b=\E\K[0-9]+'
printf 'bar\n' | grep -f - gf.txt
printf 'ab1ab2ab\n' | grep -Po '([a-z]{2}).*\1'
printf 'ab1ab2ab\n' | grep -Po '([a-z]{2}).*?\1'
"#,
        ],
        0,
        concat!(
            "val123\nabc\n",
            "1\n",
            "a.bA\n",
            "AB\n",
            "123\n",
            "bar\n",
            "ab1ab2ab\n",
            "ab1ab\n",
        ),
    );

    // 5. find -printf %T TZ support, env -C pwd, diff --suppress-common-lines / -F, cp --parents, jq -R/--slurpfile/--rawfile.
    fs::create_dir_all(w.0.join("ec")).unwrap();
    fs::create_dir_all(w.0.join("src/x/y")).unwrap();
    fs::create_dir_all(w.0.join("dst")).unwrap();
    w.write("src/x/y/f", "hi\n");
    w.write("dy1", "a\nb\nc\n");
    w.write("dy2", "a\nB\nc\n");
    w.write("df1", "def f():\n a\n b\n c\n d\n e\n");
    w.write("df2", "def f():\n a\n b\n c\n d\n E\n");
    w.write("sf.json", "1\n2\n");
    w.write("rf.txt", "hi\n");
    w.check(
        &[
            "-c",
            r#"
touch -d '2025-01-02 03:04:05 UTC' ft.txt
TZ=UTC find ft.txt -printf '%TY-%Tm-%Td %TH:%TM\n'
TZ=UTC-8 find ft.txt -printf '%TY-%Tm-%Td %TH:%TM\n'
env -C ec pwd | xargs basename
diff -y --suppress-common-lines -W 20 dy1 dy2; echo "dyrc=$?"
diff -u -F '^def' df1 df2 | grep '^@@'
cp --parents src/x/y/f dst && cat dst/src/x/y/f
printf 'a\nb\n' | jq -Rc '.'
printf 'a\nb\n' | jq -Rsc 'split("\n")'
jq -cn --slurpfile x sf.json '$x'
jq -cn --rawfile x rf.txt '$x'
echo '{"val":5,"cat":"ok"}' | jq -c '.val += 1 | .extra = .cat'
"#,
        ],
        0,
        concat!(
            "2025-01-02 03:04\n",
            "2025-01-02 11:04\n",
            "ec\n",
            "b     |\tB\ndyrc=1\n",
            "@@ -3,4 +3,4 @@ def f():\n",
            "hi\n",
            "\"a\"\n\"b\"\n",
            "[\"a\",\"b\",\"\"]\n",
            "[1,2]\n",
            "\"hi\\n\"\n",
            "{\"val\":6,\"cat\":\"ok\",\"extra\":\"ok\"}\n",
        ),
    );

    // 6. Round 2 shell compat: type / command -v / -V with aliases (expand_aliases on & off),
    // and declare -A mixed subscript/unsubscripted error vs valid kv pairs.
    w.check(
        &[
            "-c",
            r#"
alias ll='echo hi'
alias sq="echo 'it'"
type -t ll 2>/dev/null; echo "off_t=$?"
command -v ll 2>/dev/null; echo "off_v=$?"
shopt -s expand_aliases
type ll
type -t ll
type -p ll; echo "p_rc=$?"
command -v ll
command -v sq
command -V ll
alias echo='printf %s'
type -a echo | head -n 2
unalias echo
declare -A kv=(k1 v1 k2 v2)
echo "kv=${kv[k1]}:${kv[k2]}"
declare -A okm=(a 1 [k]=2)
echo "okm=${okm[a]}:${#okm[@]}"
declare -A bad=([k]=1 x) 2>assoc_err1.txt; echo "b1=$?"
grep -c 'must use subscript when assigning associative array' assoc_err1.txt
echo "b1k=${!bad[*]}:${bad[k]}"
declare -A bad2=([k]= x) 2>assoc_err2.txt; echo "b2=$?"
grep -c 'must use subscript when assigning associative array' assoc_err2.txt
arr_b=({1..5})
echo "br1=${#arr_b[@]}:${arr_b[*]}"
arr_b2=(x{a,b}y [10]={1..2})
echo "br2=${#arr_b2[@]}:${arr_b2[0]}:${arr_b2[1]}:${arr_b2[10]}"
(set +B; arr_nb=({1..3}); echo "nbr=${#arr_nb[@]}:${arr_nb[0]}")
declare -A assoc_nb=({a,b} {1,2})
echo "anb=${#assoc_nb[@]}:${assoc_nb[{a,b}]}"
"#,
        ],
        0,
        concat!(
            "off_t=1\n",
            "off_v=1\n",
            "ll is aliased to `echo hi'\n",
            "alias\n",
            "p_rc=0\n",
            "alias ll='echo hi'\n",
            "alias sq='echo '\\''it'\\'''\n",
            "ll is aliased to `echo hi'\n",
            "echo is aliased to `printf %s'\n",
            "echo is a shell builtin\n",
            "kv=v1:v2\n",
            "okm=1:2\n",
            "b1=1\n",
            "1\n",
            "b1k=k:1\n",
            "b2=1\n",
            "1\n",
            "br1=5:1 2 3 4 5\n",
            "br2=3:xay:xby:{1..2}\n",
            "nbr=1:{1..3}\n",
            "anb=1:{1,2}\n",
        ),
    );

    // 7. Round 2 awk: patsplit (LUT/regex/seps/UTF-8/empty/aliased), 4-arg split (single-byte/LUT/regex),
    // getline ERRNO, paragraph mode RS="" (main & getline), and print $0 > literal file.
    w.write("para.txt", "\n\nalpha\nbeta\n\n\ngamma\n\ndelta");
    w.check(
        &[
            "-c",
            r#"
printf 'a,10,中,30\n,x,\n\n' | awk '{
  n = patsplit($0, a, /[^,]+/, s)
  out = n ":"
  for (i=1; i<=n; i++) out = out a[i] "|"
  out = out "S:"
  for (i=0; i<=n; i++) if (i in s) out = out i "=" s[i] ";"
  print out
}'
printf 'k1=10;k2=20\n' | awk '{
  n = patsplit($0, a, /[a-z0-9]+/)
  print n, a[1], a[2], a[3], a[4]
}'
printf 'a,b,c\n' | awk '{
  n = split($0, a, /,/, s)
  print n, a[1], a[2], a[3], length(s), s[1], s[2]
}'
printf 'a,;b;;c\n' | awk '{
  n = split($0, a, /[,;]+/, s)
  print n, a[1], a[2], a[3], s[1], s[2]
}'
awk 'BEGIN { r = (getline x < "no_such_awk_file_r2"); print r, (ERRNO != "") }'
awk 'BEGIN { RS="" } { gsub(/\n/, "/"); print NR, $0, length(RT) }' para.txt
awk 'BEGIN { RS=""; while ((getline r < "para.txt") > 0) { gsub(/\n/, "/", r); n++; print n, r, length(RT) } }'
printf 'line1\nline2\n' | awk '{ print $0 > "awk_r2.out" }'
cat awk_r2.out
"#,
        ],
        0,
        concat!(
            "4:a|10|中|30|S:0=;1=,;2=,;3=,;4=;\n",
            "1:x|S:0=,;1=,;\n",
            "0:S:\n",
            "4 k1 10 k2 20\n",
            "3 a b c 2 , ,\n",
            "3 a b c ,; ;;\n",
            "-1 1\n",
            "1 alpha/beta 3\n",
            "2 gamma 2\n",
            "3 delta 0\n",
            "1 alpha/beta 3\n",
            "2 gamma 2\n",
            "3 delta 0\n",
            "line1\nline2\n",
        ),
    );

    // 8. Round 2 grep -P \K (fixed-lit DFA, regex-prefix capture, lookbehind whole_only_mode),
    // diff --left-column & parallel diff -rq, uniq -w/-s ASCII & UTF-8, sed \U/\L/\u/\l/\E fast path.
    w.write(
        "glog.txt",
        "ts=1 latency=42 ok\nts=2 latency=7 latency=99\nno match here\nts=3 LATENCY=55\n",
    );
    w.write("lc1.txt", "same1\nold\nsame2\n");
    w.write("lc2.txt", "same1\nnew\nsame2\n");
    w.write("uq.txt", "prefix_001_a\nprefix_001_b\nprefix_002_a\nää1\nää2\n");
    fs::create_dir_all(w.0.join("dt1/sub")).unwrap();
    fs::create_dir_all(w.0.join("dt2/sub")).unwrap();
    for i in 0..24 {
        let name = format!("f{:02}.txt", i);
        let body = format!("same-{}\n", i);
        w.write(&format!("dt1/{}", name), &body);
        w.write(
            &format!("dt2/{}", name),
            if i == 5 || i == 19 { "changed\n" } else { &body },
        );
    }
    w.write("dt1/sub/z.txt", "only1\n");
    w.write("dt2/sub/z.txt", "only2\n");
    w.check(
        &[
            "-c",
            r#"
grep -Po 'latency=\K[0-9]+' glog.txt | tr '\n' ','
echo
grep -Pbo 'latency=\K[0-9]+' glog.txt | tr '\n' ','
echo
grep -Poi 'latency=\K[0-9]+' glog.txt | tr '\n' ','
echo
grep -Po '[a-z]+=\K[0-9]+' glog.txt | tr '\n' ','
echo
grep -Po '(?<=latency=)[0-9]+' glog.txt | tr '\n' ','
echo
printf 'ab\n' | grep -Po 'a\K'; echo "ek=$?"
diff -y --left-column -W 20 lc1.txt lc2.txt; echo "lcrc=$?"
diff -rq dt1 dt2 | tr '\n' '|'
echo
uniq -w 10 uq.txt | tr '\n' ','
echo
uniq -s 7 -w 3 uq.txt | tr '\n' ','
echo
printf 'cat_12 dog_34 café\n' | sed -E 's/(cat_[0-9]+)/\U\1\E/'
printf 'hello WORLD\n' | sed -E -e 's/([a-z]+)/\u\1/' -e 's/(WORLD)/\L\1\E/'
printf 'café\n' | sed -E 's/(café)/\U\1\E/'
"#,
        ],
        0,
        concat!(
            "42,7,99,\n",
            "13:42,32:7,42:99,\n",
            "42,7,99,55,\n",
            "1,42,2,7,99,3,\n",
            "42,7,99,\n",
            "ek=0\n",
            "same1 (\nold   |\tnew\nsame2 (\nlcrc=1\n",
            "Files dt1/f05.txt and dt2/f05.txt differ|Files dt1/f19.txt and dt2/f19.txt differ|Files dt1/sub/z.txt and dt2/sub/z.txt differ|\n",
            "prefix_001_a,prefix_002_a,ää1,ää2,\n",
            "prefix_001_a,prefix_002_a,ää1,\n",
            "CAT_12 dog_34 café\n",
            "Hello world\n",
            "CAFÉ\n",
        ),
    );

    // 9. Round 3: inline read <<< / << (zero-syscall + small-pipe + large-pipe >64KiB),
    // cat -n/-b/-s/-E/-A SWAR fast paths, awk typeof/gensub/gsub LUT/sorted_in,
    // sed \xHH replacement & 2-capture delim fast path, grep -r --include/--exclude.
    fs::create_dir_all(w.0.join("gr/skip")).unwrap();
    fs::create_dir_all(w.0.join("gr/keep")).unwrap();
    for i in 0..20 {
        w.write(
            &format!("gr/keep/k{:02}.txt", i),
            if i == 7 || i == 14 { "hello NEEDLE world\n" } else { "no match here\n" },
        );
    }
    w.write("gr/keep/ignored.log", "NEEDLE in log\n");
    w.write("gr/skip/s.txt", "NEEDLE in skip\n");
    w.check(
        &[
            "-c",
            r#"
IFS=: read -r a b <<< "key:42"
echo "hs1=$a|$b"
read -a arr <<< "one two three"
echo "hs2=${#arr[@]}:${arr[1]}"
read -n 3 ch <<< "abcdef"
echo "hs3=$ch"
read x <<< 'a\ b'
echo "hs4=$x"
read -r hd <<EOF
hello heredoc
second line
EOF
echo "hd=$hd"
{ read r1; read r2; } <<< $'line1\nline2'
echo "grp=$r1|$r2"
big=$(printf '%070000d' 0)
read -r bvar <<< "$big"
echo "biglen=${#bvar}"
printf 'abcdefgh12345678\t\x01\x7f\r\n\n\nend\n' | cat -A
printf 'a\n\n\nb\n' | cat -nsE
printf '42 hello\n' | awk '{a[1]=1; x=5; s="hi"; print typeof(a), typeof(x), typeof(s), typeof(u), typeof($1), typeof($2)}'
printf 'row_1,cat_05,123\n' | awk '{s=gensub(/cat_([0-9]+)/, "C\\1", "g", $0); print s}'
printf 'a1_b2 c3_d4\n' | awk '{s=gensub(/([a-z])([0-9])/, "\\2\\1", "g"); print s}'
printf 'abc123def456\n' | awk '{n=gsub(/[0-9]+/, "N"); print n, $0}'
printf 'a,中,b\n' | awk '{n=gsub(/[^,]+/, "X"); print n, $0}'
awk 'BEGIN{PROCINFO["sorted_in"]="@ind_str_desc"; a["b"]=1; a["a"]=2; a["c"]=3; for(k in a) o=o k; print o}'
awk 'BEGIN{PROCINFO["sorted_in"]="@ind_num_asc"; a["10"]=1; a["2"]=2; a["1"]=3; for(k in a) o=o k ","; print o}'
printf 'A\n' | sed 's/\x41/\x42\x43/'
printf 'row_12,cat_34,val_56\n' | sed -E 's/([a-z]+)_([0-9]+)/\2:\1/g'
printf 'row_12,cat_34\n' | sed -E 's/([a-z]+)_([0-9]+)/\U\2:\1\E/'
printf 'ab12 cd34\n' | sed -E 's/([a-z]+)([0-9]+)/\2-\1/g'
grep -r --include='*.txt' --exclude-dir=skip 'NEEDLE' gr | sort
"#,
        ],
        0,
        concat!(
            "hs1=key|42\n",
            "hs2=3:two\n",
            "hs3=abc\n",
            "hs4=a b\n",
            "hd=hello heredoc\n",
            "grp=line1|line2\n",
            "biglen=70000\n",
            "abcdefgh12345678^I^A^?^M$\n$\n$\nend$\n",
            "     1\ta$\n     2\t$\n     3\tb$\n",
            "array number string untyped strnum string\n",
            "row_1,C05,123\n",
            "1a_2b 3c_4d\n",
            "2 abcNdefN\n",
            "3 X,X,X\n",
            "cba\n",
            "1,2,10,\n",
            "BC\n",
            "12:row,34:cat,56:val\n",
            "12:ROW,cat_34\n",
            "12-ab 34-cd\n",
            "gr/keep/k07.txt:hello NEEDLE world\n",
            "gr/keep/k14.txt:hello NEEDLE world\n",
        ),
    );

    // 10. Round 4: arith fast eval & ArithFor single-body fast path, [[ =~ ]] fixed_cap1/cap_locs,
    // printf -v zero-alloc fast path, direct plain-brace expansion, awk concat/dense/asort, jq sort_by/group_by(.field).
    w.write(
        "jq_r4.jsonl",
        "{\"id\":3,\"cat\":\"b\",\"s\":\"hi\\\"x\"}\n{\"id\":1,\"cat\":\"a\",\"s\":\"ok\"}\n{\"id\":2,\"cat\":\"b\",\"s\":\"z\"}\n{\"id\":4,\"s\":\"noncat\"}\n",
    );
    w.check(
        &[
            "-c",
            r#"
s=0; for ((i=1;i<=100;i++)); do (( s += i * 3 - (i % 7) )); done; echo "af=$s"
x=10; echo "ar=$((x++))/$x/$((++x))/$((x+=5))/$((x-=2))/$((x*2))/$((x/3))/$((x%4))"
readonly ro=7
( (( ro++ )) ) 2>/dev/null; echo "rorc=$?"
( (( 1 / 0 )) ) 2>/dev/null; echo "dzrc=$?"
n=0; for ((i=0;i<5;i++)); do t="req_${i}_ok"; [[ $t =~ req_([0-9]+)_ ]] && n=$((n+${BASH_REMATCH[1]})); done; echo "rm1=$n:${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ "ab_99" =~ ([a-z]+)_([0-9]+) ]] && echo "rm2=${BASH_REMATCH[0]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}"
[[ "nope" =~ req_([0-9]+)_ ]]; echo "rm3=$?:${#BASH_REMATCH[@]}"
for ((i=0;i<3;i++)); do printf -v pv "%04d:%s" "$i" ok; done; echo "pv=$pv"
declare -i pvi=0; printf -v pvi "%d" 42; echo "pvi=$pvi"
( printf -v ro "%d" 1 ) 2>/dev/null; echo "pvro=$?"
b1=({1..5}); b2=({01..03}); b3=(p{a,b}s); b4=({5..1..2}); b5=({,x})
echo "br=${b1[*]}|${b2[*]}|${b3[*]}|${b4[*]}|${#b5[@]}:${b5[0]}"
awk 'BEGIN{for(i=1;i<=5;i++){a[i]="k"((i*3)%5); m["k"((i*3)%5)]=i}; n=asort(a); print n,a[1],a[n],m["k3"],m["k0"]}'
awk 'BEGIN{a[1]="z"; a[2]=2; a[3]=10; a[4]="a"; n=asort(a); print a[1],a[2],a[3],a[4]}'
jq -sc 'sort_by(.id) | map(.id)' jq_r4.jsonl
jq -sc 'group_by(.cat) | map(length)' jq_r4.jsonl
jq -sc 'unique_by(.cat) | map(.cat)' jq_r4.jsonl
jq -sc 'group_by(.s) | map(.[0].s)' jq_r4.jsonl
jq -sc '.[0].s' jq_r4.jsonl
"#,
        ],
        0,
        concat!(
            "af=14853\n",
            "ar=10/11/12/17/15/30/5/3\n",
            "rorc=1\n",
            "dzrc=1\n",
            "rm1=10:req_4_:4\n",
            "rm2=ab_99|ab|99\n",
            "rm3=1:0\n",
            "pv=0002:ok\n",
            "pvi=42\n",
            "pvro=1\n",
            "br=1 2 3 4 5|01 02 03|pas pbs|5 3 1|1:x\n",
            "5 k0 k4 1 5\n",
            "2 10 a z\n",
            "[1,2,3,4]\n",
            "[1,1,2]\n",
            "[null,\"a\",\"b\"]\n",
            "[\"hi\\\"x\",\"noncat\",\"ok\",\"z\"]\n",
            "\"hi\\\"x\"\n",
        ),
    );

    // 11. Round 5: awk fixed_cap2 match & pure/single-return user calls, jq -S/--sort-keys &
    // to_entries/from_entries/with_entries, arith assoc/array subscript fast eval,
    // shell function POS_POOL & FUNCNEST, zero-alloc ${x##*/}/${y%.*}, cached ${x//glob/rep}, SIMD mapfile.
    w.write("mf_r5.txt", "line1\nline2\nline3\nlast");
    w.check(
        &[
            "-c",
            r#"
printf 'cat_12,val_345\nno_match\ncat_7,val_89\n' | awk '{if(match($0, /cat_([0-9]+),val_([0-9]+)/, m)) print m[0]"|"m[1]"|"m[2]"|"m[1,"start"]"|"m[2,"length"]; else print "MISS|"length(m)}'
printf 'a_1_b\n' | awk '{if(match($0, /([a-z]+)_([0-9]+)_([a-z]+)/, m)) print m[1],m[2],m[3]}'
awk 'function f(x){return x*3-1} function g(a, b){b[1]=a+10; return b[1]} BEGIN{s=0; for(i=1;i<=5;i++) s+=f(i); r=g(5, arr); print s, r, arr[1]}'
printf '{"b":1,"a":{"z":9,"m":2},"c":[1,{"y":3,"x":4}]}\n' | jq -Sc '.'
printf '{"b":1,"a":2}\n' | jq -c 'to_entries | from_entries'
printf '{"a":1,"b":2}\n' | jq -c 'with_entries(.value += 10)'
declare -A am; am[k0]=10; am[k1]=25; s=0; for ((i=0;i<2;i++)); do (( s += am["k$i"] )); done; echo "am=$s"
ia=(3 7 11); s2=0; for ((i=0;i<3;i++)); do (( s2 += ia[i] )); done; echo "ia=$s2"
fs=0; f() { local x=$1; (( fs += x )); }; for ((i=1;i<=5;i++)); do f "$i"; done; echo "fn=$fs"
( FUNCNEST=3; rec() { rec; }; rec ) 2>/dev/null; echo "fnrc=$?"
p="a/b/c/file.tar.gz"; y=${p##*/}; z=${y%.*}; echo "st=$y|$z"
g="foo_123_bar_456_baz"; echo "gs=${g//_[0-9]*_/X}|${g/_[0-9]*_/X}"
mapfile -t mf < mf_r5.txt; echo "mf=${#mf[@]}:${mf[0]}:${mf[3]}"
mapfile -t -s 1 mf2 < mf_r5.txt; echo "mf2=${#mf2[@]}:${mf2[0]}"
"#,
        ],
        0,
        concat!(
            "cat_12,val_345|12|345|5|3\n",
            "MISS|0\n",
            "cat_7,val_89|7|89|5|2\n",
            "a 1 b\n",
            "40 15 15\n",
            "{\"a\":{\"m\":2,\"z\":9},\"b\":1,\"c\":[1,{\"x\":4,\"y\":3}]}\n",
            "{\"b\":1,\"a\":2}\n",
            "{\"a\":11,\"b\":12}\n",
            "am=35\n",
            "ia=21\n",
            "fn=15\n",
            "fnrc=1\n",
            "st=file.tar.gz|file.tar\n",
            "gs=fooXbaz|fooXbaz\n",
            "mf=4:line1:last\n",
            "mf2=3:line2\n",
        ),
    );
}

#[test]
fn v116_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. Negative zero-padded brace sequence expansion (sh_brace_neg_pad)
echo "bp=$(echo {-03..2} {02..-02})"
# 2. In-place string append (plain, readonly, declare -i, declare -u / persistent)
s=""; for ((i=0;i<200;i++)); do s+="ab"; done; echo "sa=${#s}:${s:0:4}"
declare -u su="a"; su+="bc"; echo "su=$su"
su2="old"; declare -u su2; su2+="a"; echo "su2=$su2"
declare -i si=10; si+=5; echo "si=$si"
readonly sro="x"; ( sro+="y" ) 2>/dev/null; echo "sro=$?"
# 3. Register-VM ArithFor: normal, 0-iter unset preservation, status=1 on 0 body, div-by-0 error
tot=0; for ((i=1;i<=100;i++)); do (( tot += i * 3 - (i % 7) )); done; echo "rf1=$tot:$?"
unset untouched; for ((i=10;i<5;i++)); do (( untouched += 1 )); done; echo "rf2=${untouched-UNSET}:$?"
for ((i=0;i<3;i++)); do (( i < 2 )); done; echo "rf3=$?"
( for ((i=2;i>=0;i--)); do (( x = 10 / i )); done ) 2>/dev/null; echo "rf4=$?"
# 4. Zero-alloc [ ] / test / [[ ]] integer & unary checks
c1=0; c2=0; for ((i=0;i<20;i++)); do [ "$i" -ge 10 ] && ((c1++)); [[ $i -lt 5 ]] && ((c2++)); done
echo "tc=$c1:$c2"
z=""; nz="ok"; [ -z "$z" ] && [ -n "$nz" ] && echo "tu=ok"
# 5. sed ASCII class+ LUT (positive, negated, global, non-global, UTF-8)
printf 'a123b456\nhello\nc9d\n' | sed -E 's/[0-9]+/N/g'
printf 'a123b456\n' | sed -E 's/[0-9]+/N/'
printf 'aa,bb,cc\n' | sed -E 's/[^,]+/X/g'
# 6. awk SIMD FS=" " & count_nf & in-place s=sprintf / s=gensub
printf '  a\t b   c \nno_spaces_here\n\n' | awk '{s+=NF} END{print "nf="s}'
printf '  a\t b   c \nno_spaces_here\n' | awk '{print NF ":" $1 "|" $2 "|" $3}'
printf 'cat_1,42\ncat_2,7\n' | awk -F, '{s=sprintf("%s_%04d",$1,$2+0); g=gensub(/cat_([0-9]+)/,"C\\1",1,$1); print s "|" g}'
"#,
        ],
        0,
        concat!(
            "bp=-03 -02 -01 000 001 002 002 001 000 -01 -02\n",
            "sa=400:abab\n",
            "su=ABC\n",
            "su2=OLDA\n",
            "si=15\n",
            "sro=1\n",
            "rf1=14853:0\n",
            "rf2=UNSET:0\n",
            "rf3=1\n",
            "rf4=1\n",
            "tc=10:5\n",
            "tu=ok\n",
            "aNbN\n",
            "hello\n",
            "cNd\n",
            "aNb456\n",
            "X,X,X\n",
            "nf=4\n",
            "3:a|b|c\n",
            "1:no_spaces_here||\n",
            "cat_1_0042|C1\n",
            "cat_2_0007|C2\n",
        ),
    );
}

#[test]
fn v116_r2_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. grep -w literal, grep -i / -iw ASCII literal, UTF-8 fallback, grep -F -f multi
printf 'foo\nfoo_bar\nfoo-bar\n_foo\n1foo\nFOO\n' > gw.txt
printf 'gw1=%s\n' "$(grep -wc foo gw.txt)"
printf 'gw2=%s\n' "$(grep -iwc foo gw.txt)"
printf 'gi1=%s\n' "$(grep -ic foo gw.txt)"
printf 'foo\nbar\nbaz\nqux\n' > gff.txt
printf 'bar\nqux\n' > gpats.txt
printf 'gff=%s\n' "$(grep -F -f gpats.txt -c gff.txt)"
printf 'α\nK\nk\n' > guni.txt
printf 'guni=%s\n' "$(grep -ic k guni.txt)"
# 2. awk lazy $0 rebuild (OFS timing!), in-place sub/gsub on $k & var, compound a[$1]+=$3
printf 'a b c\n' | awk 'BEGIN{OFS=","} {$1="X"; OFS=":"; print $0}'
printf 'cat_1,10,5\ncat_2,20,7\ncat_1,30,3\n' | awk -F, '{n+=gsub(/cat_/,"C",$1); a[$1]+=$2; c[$1]++} END{print n, a["C1"], a["C2"], c["C1"]}'
printf 'a b c\n' | awk '{sub(/b/,"B",$2); print $0 "|" length() "|" $2}'
printf 'hello_world\n' | awk '{x=$1; n=gsub(/_/,"-",x); print n "|" x}'
# 3. sed multi -e chained chunk pipeline (fixed-cap + literal + ASCII class+)
printf 'cat_12,val_3,TAG_99\nno_match\ncat_7,val_8,TAG_1\n' | sed -E -e 's/cat_([0-9]+)/C\1/' -e 's/TAG_([0-9]+)/T\1/'
printf 'a12b34\nc56\n' | sed -E -e 's/[0-9]+/N/' -e 's/b/B/g'
# 4. Zero-alloc ${s//pat/rep} assign (all/first/prefix/suffix/& fallback) & zero-alloc case
s="foo_bar_baz"; t=${s//_/-}; u=${s/_/-}; v=${s/#foo/F}; z=${s/%baz/Z}; amp=${s/bar/[&]}
echo "sub=$t|$u|$v|$z|$amp"
c=0; for ((i=0;i<50;i++)); do case $i in *0|*5) ((c++));; *) ;; esac; done
x="hello_world"; case $x in foo*) r=1;; *lo_wo*) r=2;; *) r=3;; esac
y="abc"; case $y in a*) y="zzz"; r2="A";;& a*) r2+="B";; z*) r2+="Z";; esac
echo "case=$c:$r:$r2"
"#,
        ],
        0,
        concat!(
            "gw1=2\n",
            "gw2=3\n",
            "gi1=6\n",
            "gff=2\n",
            "guni=2\n",
            "X,b,c\n",
            "3 40 20 2\n",
            "a B c|5|B\n",
            "1|hello-world\n",
            "C12,val_3,T99\n",
            "no_match\n",
            "C7,val_8,T1\n",
            "aNB34\n",
            "cN\n",
            "sub=foo-bar-baz|foo-bar_baz|F_bar_baz|foo_bar_Z|foo_[bar]_baz\n",
            "case=10:2:AB\n",
        ),
    );
}

#[test]
fn v116_r3_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. sed regex-free PREFIX([class]+)SUFFIX capture (single & multi -e, overlapping prefix, suffix check)
printf 'cat_cat_123,TAG_9\nid=42;id=7,\n' | sed -E 's/cat_([0-9]+)/C\1/'
printf 'cat_12,TAG_99\ncat_cat_5,TAG_0\n' | sed -E -e 's/cat_([0-9]+)/C\1/' -e 's/TAG_([0-9]+)/T\1/'
printf 'id=42;id=7,\n' | sed -E 's/id=([0-9]+),/[\1]/g'
printf 'a=foo,b=bar\n' | sed -E 's/a=([^,]+),/A:\1|/g'
# 2. jq direct projection, select(and/or/not) | {id, cat}, in-place update chain, errors & dup keys
printf '{"id":1,"cat":"c1","val":600,"ok":true}\n{"id":2,"cat":"c2","val":100,"ok":true}\n{"id":3,"cat":"c3","val":900,"ok":false}\n' > j3.jsonl
jq -r '.id' j3.jsonl | tr '\n' ','; echo
jq -c 'select(.ok and .val > 500) | {id, cat}' j3.jsonl
jq -c 'select((.ok | not) or .val < 200) | {id}' j3.jsonl | tr '\n' '|' ; echo
jq -c '.val += 1 | .cat = "x"' j3.jsonl | head -n 1
printf '{"a":1}\n' | jq -c '{x: .a, x: 9}'
printf '123\n' | jq '.id' 2>/dev/null; echo "jerr=$?"
printf '{"v":"str"}\n' | jq -c '.v += 1' 2>/dev/null; echo "juerr=$?"
# 3. sort -V multi-component VerRec edge cases & sort -t, -k1,1 -k3,3n (>70k parallel key extraction)
printf 'pkg-1.2.10\npkg-1.2.3\npkg-1.02.3\npkg-1.2.3~rc1\npkg-1.2.tar\n.dot\n..\n' | sort -V | tr '\n' '|' ; echo
printf 'b pkg-1.10.0\na pkg-1.2.0\na pkg-1.10.0\n' | sort -k2,2V | tr '\n' '|' ; echo
awk 'BEGIN{for(i=70000;i>=1;i--) printf "k%02d,x,%d\n", i%5, (i*17)%1000}' | sort -t, -k1,1 -k3,3n | awk 'NR==1{a=$0} NR==70000{b=$0} END{print a "|" b}'
# 4. awk single-pass printf + rollback on dynamic %*d
awk 'BEGIN{printf "%s:%04d|%*d\n", "ok", 7, 4, 9}'
"#,
        ],
        0,
        concat!(
            "cat_C123,TAG_9\n",
            "id=42;id=7,\n",
            "C12,T99\n",
            "cat_C5,T0\n",
            "id=42;[7]\n",
            "A:foo|b=bar\n",
            "1,2,3,\n",
            "{\"id\":1,\"cat\":\"c1\"}\n",
            "{\"id\":2}|{\"id\":3}|\n",
            "{\"id\":1,\"cat\":\"x\",\"val\":601,\"ok\":true}\n",
            "{\"x\":9}\n",
            "jerr=5\n",
            "juerr=5\n",
            "..|.dot|pkg-1.2.tar|pkg-1.2.3~rc1|pkg-1.02.3|pkg-1.2.3|pkg-1.2.10|\n",
            "a pkg-1.2.0|a pkg-1.10.0|b pkg-1.10.0|\n",
            "k00,x,0|k04,x,998\n",
            "ok:0007|   9\n",
        ),
    );
}

#[test]
fn v116_r4_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. Zero-parse param arithmetic, assoc in-place update, small-arg func call & error edges
add() { (( s += $1 )); }
s=0; for ((i=1;i<=100;i++)); do add $i; done; echo "fn=$s"
( add ) 2>/dev/null; echo "fn_empty=$?"
add "1+2" && echo "fn_expr=$s"
declare -A m
for ((i=0;i<200;i++)); do k="k$((i%7))"; m[$k]=$(( ${m[$k]:-0} + 1 )); done
echo "assoc=${m[k0]}:${m[k6]}"
declare -A m2=([a]="" [b]="10")
echo "def=$(( ${m2[a]:-5} + 1 )):$(( ${m2[b]:-5} * 2 )):$(( ${m2[missing]:-9} - 4 ))"
readonly ro_v=1; ( (( ro_v += $s )) ) 2>/dev/null; echo "ro=$?"
( x=1; (( x /= 0 )) ) 2>/dev/null; echo "div0=$?"
# 2. jq fused map(select(...) | .v) | add + non-numeric fallback + standalone map
printf '[{"v":10},{"v":60},{"v":80},{"v":20}]\n' | jq -c 'map(select(.v > 50) | .v) | add'
printf '[{"v":10},{"v":60},{"v":80}]\n' | jq -c 'map(select(.v > 50) | .v)'
printf '[{"s":"a"},{"s":"b"}]\n' | jq -c 'map(.s) | add'
printf '[]\n' | jq -c 'map(select(.v > 0) | .v) | add'
# 3. diff aligned-line intern_lines (insertions, deletions, identical middle)
printf 'a\nb\nc\nd\ne\nf\n' > da.txt
printf 'a\nX\nb\nc\nd\nY\nf\n' > db.txt
diff -u da.txt db.txt | grep -E '^(@@|[-+][^-+])' | tr '\n' '|'; echo
# 4. join batched output + default blank + -t delim + multi-match + -e empty
printf 'a 1 2\nb 3\nb 4\nc 5\n' > j1.txt
printf 'a x\nb y\nd z\n' > j2.txt
join j1.txt j2.txt | tr '\n' '|'; echo
printf 'a,1,2\nb,3,4\n' > jc1.txt
printf 'a,x\nb,y\n' > jc2.txt
join -t, jc1.txt jc2.txt | tr '\n' '|'; echo
"#,
        ],
        0,
        concat!(
            "fn=5050\n",
            "fn_empty=1\n",
            "fn_expr=5053\n",
            "assoc=29:28\n",
            "def=6:20:5\n",
            "ro=1\n",
            "div0=1\n",
            "140\n",
            "[60,80]\n",
            "\"ab\"\n",
            "null\n",
            "@@ -1,6 +1,7 @@|+X|-e|+Y|\n",
            "a 1 2 x|b 3 y|b 4 y|\n",
            "a,1,2,x|b,3,4,y|\n",
        ),
    );
}

#[test]
fn v116_r5_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. In-memory $(echo/printf | tr) & pipeline fusion + safety boundaries
x=$(echo hello | tr a-z A-Z); echo "cmdsub_tr=$x"
y=$(printf 'aaabbb123\n' | tr -s 'a-z'); echo "cmdsub_tr_s=$y"
z=$(printf 'a1b2c3\n' | tr -d '0-9'); echo "cmdsub_tr_d=$z"
leak=orig; w=$(printf -v leak hacked | tr a-z A-Z); echo "leak=$leak:$w"
bad=$(echo hi | tr -Z 2>/dev/null); echo "bad_tr=$?:$bad"
echo "hello world" | tr a-z A-Z
echo "alpha" | grep -q ph; echo "pipe_grep=$?:${PIPESTATUS[*]}"
# 2. Lazy local frames, pipestatus_zero invalidation, eval local, and single-stmt Brace func
x=top
g() { echo "g=$x"; x=mut; }
f() { local x=mid; g; echo "f=$x"; }
f; echo "top=$x"
ev() { eval "local z=99"; echo "ev=$z"; }
z=out; ev; echo "z=$z"
s=0; add() { (( s += $1 )); }
for ((i=1;i<=50;i++)); do add $i; done; echo "add=$s"
ret7() { return 7; }; ret7; echo "ret=$?:${PIPESTATUS[*]}"
false; echo "ps_fail=${PIPESTATUS[*]}"
PIPESTATUS=(9 8); echo "ps_user=${PIPESTATUS[*]}"
unset PIPESTATUS; true; echo "ps_after_unset=${PIPESTATUS[*]}"
# 3. awk AwkPrefixClassCap (gensub + sub/gsub), looks_numeric fast int, eval_num length
printf 'ID-001 x ID-099\n' | awk '{ print gensub(/ID-([0-9]+)/, "N:\\1", "g"), "|", gensub(/ID-([0-9]+)/, "N:\\1", 2) }'
printf 'aaa12 x12z x34y\n' | awk '{ print gensub(/aa([0-9]+)/, "[\\1]", "g"), "|", gensub(/x([0-9]+)y/, "<\\1>", "g") }'
printf 'id-42\n' | awk 'BEGIN{IGNORECASE=1} { print gensub(/ID-([0-9]+)/, "K:\\1", "g") }'
printf 'ID-7 ID-8\n' | awk '{ n = gsub(/ID-[0-9]+/, "[&]"); print n, $0 }'
printf 'user1,123,-45,2026-01-05,12345678901234567890\n' | awk '{ n=split($0,a,","); print n, (a[2]+0), (a[3]+0), (a[4]==2026), (a[5]==a[5]) }'
printf 'ABC\n' | awk '{ print length(tolower($0)), length(toupper($0)) }'
# 4. jq inline JObj (0, 1, 4, 5, 36 keys), duplicate keys, del, and NDJSON Rc<JObj> recycling
printf '{}\n{"a":1,"b":2,"a":3}\n{"a":1,"b":2,"c":3,"d":4}\n{"a":1,"b":2,"c":3,"d":4,"e":5}\n' | jq -c '.b |= empty' | tr '\n' '|'; echo
printf '{"id":1,"k":"a","v":10,"ok":true}\n{"id":2,"k":"b","v":20,"ok":false}\n' | jq -c '.v += 5 | .k = "x" | .z = 99' | tr '\n' '|'; echo
awk 'BEGIN{printf "{"; for(i=1;i<=36;i++){printf "%s\"k%d\":%d",(i>1?",":""),i,i}; print "}"}' | jq -c '.k1 + .k36'
"#,
        ],
        0,
        concat!(
            "cmdsub_tr=HELLO\n",
            "cmdsub_tr_s=ab123\n",
            "cmdsub_tr_d=abc\n",
            "leak=orig:\n",
            "bad_tr=1:\n",
            "HELLO WORLD\n",
            "pipe_grep=0:0 0\n",
            "g=mid\n",
            "f=mut\n",
            "top=top\n",
            "ev=99\n",
            "z=out\n",
            "add=1275\n",
            "ret=7:7\n",
            "ps_fail=1\n",
            "ps_user=0\n",
            "ps_after_unset=0\n",
            "N:001 x N:099 | ID-001 x N:099\n",
            "a[12] x12z x34y | aaa12 x12z <34>\n",
            "K:42\n",
            "2 [ID-7] [ID-8]\n",
            "5 123 -45 0 1\n",
            "3 3\n",
            "{}|{\"a\":3}|{\"a\":1,\"c\":3,\"d\":4}|{\"a\":1,\"c\":3,\"d\":4,\"e\":5}|\n",
            "{\"id\":1,\"k\":\"x\",\"v\":15,\"ok\":true,\"z\":99}|{\"id\":2,\"k\":\"x\",\"v\":25,\"ok\":false,\"z\":99}|\n",
            "37\n",
        ),
    );
}

#[test]
fn v116_r6_perf_and_compat_regressions() {
    let w = Work::new();
    w.write("c1.txt", "hello\n");
    w.write("c2.txt", "world\n");
    w.check(
        &[
            "-c",
            r#"
# 1. $(cat file...) fast path & error fallback
echo "cat1=$(cat c1.txt)"
echo "cat2=$(cat c1.txt c2.txt | tr '\n' '+')"
badc=$(cat no_such_file_r11 2>/dev/null); echo "cat_err=$?:$badc"
# 2. In-memory $(echo/printf | wc/cut/base64/sed/awk) & bounded grep
echo "wc1=$(printf 'a\nb\nc\n' | wc -l)"
echo "wc3=[$(printf 'a b\nc\n' | wc)]"
echo "cut=$(echo 'a,b,c,d' | cut -d, -f2,4)"
echo "cutc=$(echo 'abcdef' | cut -c2-4)"
b64=$(printf 'Hello!' | base64)
echo "b64=$b64:$(printf '%s' "$b64" | base64 -d)"
echo "b64w=$(printf 'abcdef' | base64 -w 4 | tr '\n' '|')"
badb=$(printf '!!!' | base64 -d 2>/dev/null); echo "b64_err=$?:$badb"
echo "sed1=$(echo 'foo-123-bar' | sed 's/[0-9][0-9]*/NUM/')"
echo "sed2=$(printf '1\n2\n3\n' | sed '1!G;h;$!d' | tr '\n' ',')"
echo "awk1=$(echo '10 20 30' | awk '{print $1+$3}')"
echo "awk2=$(echo 'a,5,b' | awk -F, -v k=7 '{print $1 ":" ($2+k)}')"
echo "awkenv=$(FOO_R11=ok awk 'BEGIN{print ENVIRON["FOO_R11"]}')"
echo "grep1=$(printf 'a\nfoo1\nb\nfoo2\n' | grep foo | tr '\n' '|')"
gnm=$(printf 'a\nb\n' | grep zzz); echo "grep_nm=$?:$gnm"
# 3. awk incremental field_spans (out-of-order, empty fields, FS change mid-record, $0 mutation) & PrintfFmt cache
printf '  alpha\t beta   42  gamma  \n' | awk '{ s = sprintf("%s:%05d:%s:%s", $3, $3, $1, $2); print s, "<"$9">" }'
printf 'a,,b,\n\n' | awk -F, '{ print NR ":" NF ":" "<"$4"><"$2"><"$1"><"$3"><"$5">" }'
printf 'x y,z\n' | awk '{ a=$2; FS=","; b=$2; $0=$0; c=$2; print a "|" b "|" c }'
printf 'a b c\n' | awk '{ x=$3; $0="p q r"; print x ":" $1 ":" $3 }'
awk 'BEGIN { print sprintf("%.2f|%%|%*d", 3.5, 4, 9) }'
# 4. Compound::For pre-compiled single-((...)) body (including status=1 on 0)
a=(10 20 30 0)
s=0
for x in "${a[@]}"; do (( s += x )); done
echo "for_sum=$s st=$? ps=${PIPESTATUS[*]}"
for x in 1 0; do (( x )); done
echo "for_zero=$? ps=${PIPESTATUS[*]}"
"#,
        ],
        0,
        concat!(
            "cat1=hello\n",
            "cat2=hello+world+\n",
            "cat_err=1:\n",
            "wc1=3\n",
            "wc3=[      2       3       6]\n",
            "cut=b,d\n",
            "cutc=bcd\n",
            "b64=SGVsbG8h:Hello!\n",
            "b64w=YWJj|ZGVm|\n",
            "b64_err=1:\n",
            "sed1=foo-NUM-bar\n",
            "sed2=3,2,1,\n",
            "awk1=40\n",
            "awk2=a:12\n",
            "awkenv=ok\n",
            "grep1=foo1|foo2|\n",
            "grep_nm=1:\n",
            "42:00042:alpha:beta <>\n",
            "1:4:<><><a><b><>\n",
            "2:0:<><><><><>\n",
            "y,z|y,z|z\n",
            "c:p:r\n",
            "3.50|%|   9\n",
            "for_sum=60 st=0 ps=0\n",
            "for_zero=1 ps=1\n",
        ),
    );
}

#[test]
fn v116_r7_perf_and_compat_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. jq in-memory + CmdCache path_first fallback + error/exit-status/ENV/arg boundaries
x=$(echo '{"a":1,"b":"hello"}' | jq -r .b); echo "jq_r=$x"
echo '{"k":10}' | jq -e '.k > 20' >/dev/null; echo "jq_e=$?"
badj=$(echo '{bad' | jq . 2>/dev/null); echo "jq_bad=$?:$badj"
echo "jq_arg=$(echo '{}' | jq -r --arg v ok '$v')"
echo "jq_env=$(FOO_R12=yes jq -rn '$ENV.FOO_R12')"
# 2. Multi-stage (3..=5 stages) in-memory chains in $(...) and top-level + PIPESTATUS
echo "c3=$(echo '  foo,bar,baz  ' | tr -d ' ' | cut -d, -f2)"
echo "c5=$(printf 'a\nfoo1\nb\nfoo2\nfoo3\n' | grep foo | sed 's/foo/F/' | tail -n 2 | head -n 1)"
printf '1\n2\n3\n' | grep zzz | wc -l; echo "ps3=${PIPESTATUS[*]}"
echo "ht=$(printf '1\n2\n3\n4\n5\n' | tail -n +2 | head -n 2 | tr '\n' ',')"
echo "hc=$(printf 'abcdef' | head -c 3):$(printf 'abcdef' | tail -c 2)"
echo "gflags=$(printf 'Cat\ndog\nCAT\n' | grep -ic cat):$(printf 'a\nb\nc\n' | grep -Ev 'a|c')"
# 3. ParamOp::Length in zero-parse arithmetic + pre/suf ${x//pat/rep} in-place assign
s='alpha-123-beta'; y=${s//-/+}_; z="pre_${s//-/+}_suf"
n=0; (( n += ${#y} )); echo "sub=$y|$z|len=$n"
u8='你好a'; m=0; (( m += ${#u8} )); echo "u8=$m"
unset un_v; k=5; (( k += ${#un_v} )); echo "unset_len=$k"
( set -u; unset un_v2; (( k += ${#un_v2} )) ) 2>/dev/null; echo "nounset_rc=$?"
"#,
        ],
        0,
        concat!(
            "jq_r=hello\n",
            "jq_e=1\n",
            "jq_bad=5:\n",
            "jq_arg=ok\n",
            "jq_env=yes\n",
            "c3=bar\n",
            "c5=F2\n",
            "0\n",
            "ps3=0 1 0\n",
            "ht=2,3,\n",
            "hc=abc:ef\n",
            "gflags=2:b\n",
            "sub=alpha+123+beta_|pre_alpha+123+beta_suf|len=15\n",
            "u8=3\n",
            "unset_len=5\n",
            "nounset_rc=1\n",
        ),
    );
}

#[test]
fn issues_13_15_16_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# Issue #15: command substitution preserves arbitrary non-UTF-8 raw bytes across all fast & pipe paths
printf '\272\317\262\242\n' > raw.bin
w1=$(printf '\272\317')
w2=$(echo -n $'\272\317')
w3=$(cat raw.bin)
w4=$(< raw.bin)
w5=$(printf '\272\317\262\242\n' | tr '\272' 'X')
v=$(printf '\345\220\210')
echo "i15_1=$(printf '%s' "$w1" | od -An -tx1 | tr -s ' ')"
echo "i15_2=$(printf '%s' "$w2" | od -An -tx1 | tr -s ' ')"
echo "i15_3=$(printf '%s' "$w3" | od -An -tx1 | tr -s ' ')"
echo "i15_4=$(printf '%s' "$w4" | od -An -tx1 | tr -s ' ')"
echo "i15_5=$(printf '%s' "$w5" | od -An -tx1 | tr -s ' ')"
echo "i15_u=$(printf '%s' "$v" | od -An -tx1 | tr -s ' ')"

# Issue #16: built-in grep raw-byte patterns match consistently across CLI, -F, -E, -P, -f file, -f -, and backrefs
printf '\272\317\n' > pat.bin
printf '\272\317\nNOPE\n' > pats2.bin
printf '\377\376a\000b\000\n' > u16.bin
echo "g_bre=$(printf '\272\317\262\242\n' | grep -c $'\272\317'):$?"
echo "g_fix=$(printf '\272\317\262\242\n' | grep -Fc $'\272\317'):$?"
echo "g_txt=$(printf '\272\317\262\242\n' | grep -ac $'\272\317'):$?"
echo "g_igb=$(printf '\272\317\262\242\n' | grep -Ic $'\272\317'):$?"
echo "g_ics=$(printf 'AbC\272\317\n' | grep -Fic $'abc\272\317'):$?"
echo "g_ere=$(printf '\272\317\262\242\n' | grep -Ec $'\272.+\242'):$?"
echo "g_cls=$(printf 'x\272\317y\n' | grep -Eo $'[\272\317]+' | od -An -tx1 | tr -s ' ')"
echo "g_pcr=$(printf '\272\317\262\242\n' | grep -Pc $'\272\317'):$?"
echo "g_bkr=$(printf '\272\272\n' | grep -Ec $'(\272)''\1'):$?"
echo "g_f1=$(printf '\272\317\262\242\n' | grep -c -f pat.bin):$?"
echo "g_f2=$(printf '\272\317\262\242\n' | grep -Fc -f pats2.bin):$?"
echo "g_ps=$(printf '\272\317\262\242\n' | grep -c -f <(printf '\272\317')):$?"
echo "g_u16=$(cat u16.bin | grep -aFc -f u16.bin):$?"
echo "g_bt=$(printf 'a\tb\natb\n' | grep '\t'):$(printf 'a\tb\natb\n' | grep -E '\t'):$(printf 'a\tb\natb\n' | grep -P '\t' | tr '\t' 'T')"
"#,
        ],
        0,
        concat!(
            "i15_1= ba cf\n",
            "i15_2= ba cf\n",
            "i15_3= ba cf b2 a2\n",
            "i15_4= ba cf b2 a2\n",
            "i15_5= 58 cf b2 a2\n",
            "i15_u= e5 90 88\n",
            "g_bre=1:0\n",
            "g_fix=1:0\n",
            "g_txt=1:0\n",
            "g_igb=1:0\n",
            "g_ics=1:0\n",
            "g_ere=1:0\n",
            "g_cls= ba cf 0a\n",
            "g_pcr=1:0\n",
            "g_bkr=1:0\n",
            "g_f1=1:0\n",
            "g_f2=1:0\n",
            "g_ps=1:0\n",
            "g_u16=1:0\n",
            "g_bt=atb:atb:aTb\n",
        ),
    );
}

#[test]
fn issue_17_regex_grep_awk_sed_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. Regex [!a] and [!] match literal '!' (never negation), while shell glob [!a] keeps negating
printf 'a\nb\n!\n' > bang.txt
echo "g_bre=$(grep '[!a]' bang.txt | tr '\n' ',')"
echo "g_ere=$(grep -E '[!a]' bang.txt | tr '\n' ',')"
echo "g_one=$(grep '[!]' bang.txt),$(grep -E '[!]' bang.txt),$(grep -P '[!]' bang.txt)"
echo "g_bkr=$(printf '!!\nbb\n' | grep -E '([!a])\1')"
echo "sed_b=$(printf 'a!b?c\n' | sed 's/[!?]//g'):$(printf 'a!b?c\n' | sed -E 's/[!?]+/X/g'):$(printf 'a!b\n' | sed 's/[!]/_/g'):$(printf 'a!b\n' | sed -E 's/[!]/_/g')"
echo "awk_b=$(awk '/[!a]/' bang.txt | tr '\n' ',')$(printf 'a!b\n' | awk '{gsub(/[!]/, "_"); print}')"
[[ b =~ ^[!a]$ ]] && r_re=match || r_re=no
[[ '!' =~ ^[!a]$ ]] && r_re2=match || r_re2=no
case b in [!a]) r_gl=neg;; *) r_gl=lit;; esac
echo "sh_b=$r_re:$r_re2:$r_gl"

# 2. grep -F multi-pattern leftmost-longest & -wF shorter-prefix word-boundary fallback
seq 100 > ids.txt
echo "gf_seq=$(grep -cwF -f ids.txt ids.txt)"
echo "gf_o1=$(printf 'select id_user\n' | grep -oF -e id -e id_user)"
echo "gf_o2=$(printf 'abcdef\n' | grep -oF -e abc -e abcde -e ab)"
echo "gf_o3=$(printf 'abc\n' | grep -oF -e ab -e bc)"
echo "gf_ow=$(printf 'a-bc\n' | grep -owF -e a-b -e a)"
echo "gf_iw=$(printf 'A-bc\n' | grep -iowF -e a-b -e a)"
echo "gf_emp=$(printf 'abc\n' | grep -oF -e '' -e abc)"

# 3. awk regex escapes inside/outside [...] (literal /.../ and dynamic string regex) + string \xHH
printf 'first cut\nfirst\t \n' | awk '{sub(/[ \t]+$/, ""); print "<" $0 ">"}'
printf "max isn't 5\n" | awk '{gsub(/[\x27]/, "_"); print}'
printf "max isn't 5\n" | awk '{gsub(/[\047]/, "_"); print}'
printf "max isn't 5\n" | awk '{gsub(/\047/, "_"); print}'
printf 'a]b\\c\n' | awk '{gsub(/[a\]b]/, "_"); print}'
printf 'a-bc\\d\n' | awk '{gsub(/[a\-c]/, "_"); print}'
printf 'a^b\\c\n' | awk '{gsub(/[\^a]/, "_"); print}'
printf 'a\tb\\tc\n' | awk '{gsub(/[\\t]/, "_"); print}'
printf 'a\ab\bc\fd\ve\n' | awk '{gsub(/[\a\b\f\v]/, "_"); print}'
printf 'first\t \n' | awk '{sub("[ \\t]+$", ""); print "<" $0 ">"}'
printf "isn't\n" | awk '{gsub("[\\x27]", "_"); print}'
printf "isn't\n" | awk '{gsub("[\\047]", "_"); print}'
awk 'BEGIN{s="\x27"; printf "str_x=%s\n", s}'
printf 'a\tb\n' | awk -F'\x09' '{print "fs=" $1 "|" $2}'

# 4. sed GNU escapes inside/outside [...], addresses, replacement, y///, and [a\] bracket parsing
printf "max isn't 5\n" | sed 's/[\x27]//g'
printf "isn''t\n" | sed -E 's/[\x27]+/_/g'
printf '%s\n' "a\\x27'" | sed 's/[\\x27]/_/g'
printf 'a\tb\\tc\n' | sed 's/[\t]/_/g'
printf 'a\tb\\tc\n' | sed 's/[\\t]/_/g'
printf 'a\rb\ac\n' | sed 's/[\r\a]/_/g'
printf 'a\fb\vc\n' | sed 's/[\f\v]/_/g'
printf "a'b\\o047\n" | sed 's/[\o047]/_/g'
printf "a'b\\d39\n" | sed 's/[\d39]/_/g'
printf 'a\001b\n' | sed 's/[\cA]/_/g'
printf "a'b\n" | sed 's/\o047/_/g'
printf "a'b\n" | sed 's/\d39/_/g'
printf "isn't\nok\n" | sed '/[\x27]/d'
printf 'a\\b\n' | sed 's/[a\]/_/g'
printf 'ab\n' | sed 's/a/\o047/; s/b/\d098/'
printf "a'b\n" | sed 'y/\x27/_/'
printf 'a\200b\n' | sed 's/[\x80]/_/g'
# Keep POSIX grep [...] backslash literal!
echo "g_brt=$(printf 'a\tb\natb\n' | grep '[\t]'):$(printf 'a\\b\n' | grep -E '[\t]')"
"#,
        ],
        0,
        concat!(
            "g_bre=a,!,\n",
            "g_ere=a,!,\n",
            "g_one=!,!,!\n",
            "g_bkr=!!\n",
            "sed_b=abc:aXbXc:a_b:a_b\n",
            "awk_b=a,!,a_b\n",
            "sh_b=no:match:neg\n",
            "gf_seq=100\n",
            "gf_o1=id_user\n",
            "gf_o2=abcde\n",
            "gf_o3=ab\n",
            "gf_ow=a\n",
            "gf_iw=A\n",
            "gf_emp=abc\n",
            "<first cut>\n",
            "<first>\n",
            "max isn_t 5\n",
            "max isn_t 5\n",
            "max isn_t 5\n",
            "___\\c\n",
            "__b_\\d\n",
            "__b\\c\n",
            "a\tb__c\n",
            "a_b_c_d_e\n",
            "<first>\n",
            "isn_t\n",
            "isn_t\n",
            "str_x='\n",
            "fs=a|b\n",
            "max isnt 5\n",
            "isn_t\n",
            "a____'\n",
            "a_b\\tc\n",
            "a\tb__c\n",
            "a_b_c\n",
            "a_b_c\n",
            "a_b\\o047\n",
            "a_b\\d39\n",
            "a_b\n",
            "a_b\n",
            "a_b\n",
            "ok\n",
            "__b\n",
            "'b\n",
            "a_b\n",
            "a_b\n",
            "g_brt=atb:a\\b\n",
        ),
    );
}

#[test]
fn handoff_cp936_path_and_reversible_raw_bytes_regressions() {
    let w = Work::new();

    // P2: Reversible raw-byte codec (U+10FF7F / U+10FF80 / U+10FFFF never collide with raw 0x80..0xFF)
    w.check(
        &[
            "-c",
            r#"
# 1. Exact round-trips for literal U+10FF80, lone 0x80, U+10FF80+0x80, U+10FF7F, U+10FFFF, GBK, UTF-8
v_pua=$(printf '\364\217\276\200')
v_raw=$(printf '\200')
v_mix=$(printf '\364\217\276\200\200')
v_esc=$(printf '\364\217\275\277')
v_max=$(printf '\364\217\277\277')
v_escmix=$(printf '\364\217\275\277\200')
v_gbk=$(printf '\272\317')
v_u8=$(printf '\345\220\210')

echo "b64_pua=$(printf '%s' "$v_pua" | base64 -w0)"
echo "b64_raw=$(printf '%s' "$v_raw" | base64 -w0)"
echo "b64_mix=$(printf '%s' "$v_mix" | base64 -w0)"
echo "b64_esc=$(printf '%s' "$v_esc" | base64 -w0)"
echo "b64_max=$(printf '%s' "$v_max" | base64 -w0)"
echo "b64_escmix=$(printf '%s' "$v_escmix" | base64 -w0)"
echo "b64_gbk=$(printf '%s' "$v_gbk" | base64 -w0)"
echo "b64_u8=$(printf '%s' "$v_u8" | base64 -w0)"

# 2. Concatenation composability, ${#v}, ${v:off:len}, read, mapfile, printf -v, $'\U0010FF80'
cat1="$v_pua$v_raw"
cat2="$v_raw$v_pua"
cat3="$v_esc$v_raw"
echo "cat=$(printf '%s' "$cat1" | base64 -w0):$(printf '%s' "$cat2" | base64 -w0):$(printf '%s' "$cat3" | base64 -w0)"
echo "len=${#v_pua}:${#v_raw}:${#cat1}:${#v_esc}"
echo "sub=$(printf '%s' "${cat1:0:1}" | base64 -w0):$(printf '%s' "${cat1:1:1}" | base64 -w0)"

IFS= read -r rv <<< "$v_mix"
mapfile -t ma <<< "$v_mix"
printf -v pv '%s' "$v_mix"
u_lit=$'\U0010FF80'
u_pf=$(printf '\U0010FF80')
echo "io=$(printf '%s' "$rv" | base64 -w0):$(printf '%s' "${ma[0]}" | base64 -w0):$(printf '%s' "$pv" | base64 -w0):$(printf '%s' "$u_lit" | base64 -w0):$(printf '%s' "$u_pf" | base64 -w0)"

# 3. Applet non-collision: awk, grep (-F / -E / [...] / backref), sed, basename, expr
echo "awk=$(printf '%s\n' "$v_pua" | awk '{print length($0)}' ):$(printf '%s\n' "$v_mix" | awk '{print}' | base64 -w0)"
echo "grep_pua=$(printf '%s\n' "$v_pua" | grep -Fc "$v_pua"):$(printf '%s\n' "$v_raw" | grep -Fc "$v_pua"):$(printf '%s\n' "$v_pua" | grep -Ec "[$v_pua]"):$(printf '%s\n' "$v_raw" | grep -Ec "[$v_pua]")"
echo "grep_raw=$(printf '%s\n' "$v_raw" | grep -Fxc "$v_raw"):$(printf '%s\n' "$v_pua" | grep -Fxc "$v_raw"):$(printf '%s\n' "$v_raw" | grep -Ec "^[$v_raw]$"):$(printf '%s\n' "$v_pua" | grep -Ec "^[$v_raw]$")"
echo "grep_bkr=$(printf '%s%s\n' "$v_pua" "$v_pua" | grep -Ec "($v_pua)\1"):$(printf '%s%s\n' "$v_raw" "$v_raw" | grep -Ec "($v_pua)\1"):$(printf '%s%s\n' "$v_raw" "$v_raw" | grep -Ec "($v_raw)\1")"
echo "sed=$(printf 'a\n' | sed "s/a/$v_pua/" | base64 -w0):$(printf '%s\n' "$v_pua" | sed "s/$v_pua/OK/"):$(printf '%s\n' "$v_raw" | sed "s/$v_pua/BAD/" | base64 -w0)"
echo "bn=$(basename "dir/$v_pua" | base64 -w0):$(printf '%s' "$(basename "dir/$v_pua")" | base64 -w0):$(expr length "$v_pua")"

# 4. Child flash-sh env inheritance (no double-escaping)
export v_pua v_raw v_mix
echo "sub_env=$(bash -c 'printf "%s" "$v_pua" | base64 -w0; printf ":"; printf "%s" "$v_raw" | base64 -w0; printf ":"; printf "%s" "$v_mix" | base64 -w0')"
"#,
        ],
        0,
        concat!(
            "b64_pua=9I++gA==\n",
            "b64_raw=gA==\n",
            "b64_mix=9I++gIA=\n",
            "b64_esc=9I+9vw==\n",
            "b64_max=9I+/vw==\n",
            "b64_escmix=9I+9v4A=\n",
            "b64_gbk=us8=\n",
            "b64_u8=5ZCI\n",
            "cat=9I++gIA=:gPSPvoA=:9I+9v4A=\n",
            "len=1:1:2:1\n",
            "sub=9I++gA==:gA==\n",
            "io=9I++gIA=:9I++gIA=:9I++gIA=:9I++gA==:9I++gA==\n",
            "awk=1:9I++gIAK\n",
            "grep_pua=1:0:1:0\n",
            "grep_raw=1:0:1:0\n",
            "grep_bkr=1:0:1\n",
            "sed=9I++gAo=:OK:gAo=\n",
            "bn=9I++gAo=:9I++gA==:1\n",
            "sub_env=9I++gA==:gA==:9I++gIA=\n",
        ),
    );

    // P1 (Windows CP936 host): raw CP936 filename bytes resolve at the Windows filesystem boundary
    // while keeping variable/pipe bytes exact, never rewriting valid UTF-8, and rejecting invalid bytes.
    #[cfg(windows)]
    {
        let acp = unsafe { windows_sys::Win32::Globalization::GetACP() };
        let oem = unsafe { windows_sys::Win32::Globalization::GetOEMCP() };
        if acp == 936 || oem == 936 {
            let w_cp = Work::new();
            w_cp.write("合并.txt", "OK\n");
            w_cp.write("合并 空格.txt", "SPACE_OK\n");
            w_cp.check(
                &[
                    "-c",
                    r#"
# Fixed CP936 bytes (ba cf b2 a2 = 合并; cf b2 is valid UTF-8 U+03F2)
f=$(printf '\272\317\262\242.txt')
echo "raw=$(printf '%s' "$f" | base64 -w0)"
test -f "$f"; echo "tf_cp936=$?"
echo "cat_cp936=$(cat "$f")"

# CP936 filename with space
fs=$(printf '\272\317\262\242 \277\325\270\361.txt')
test -f "$fs"; echo "tf_space=$?"
echo "cat_space=$(cat "$fs")"

# Built-in ls (valid UTF-8) still works and is never mis-decoded as GBK
fu=$(ls -1 | grep '^合并\.txt$')
test -f "$fu"; echo "tf_utf8=$?"
echo "cat_utf8=$(cat "$fu")"

# External cmd.exe dir /b
fc=$(cmd.exe /d /c dir /b | grep -F "$(printf '\272\317\262\242.txt')" || cmd.exe /d /c dir /b | grep '^合并\.txt$')
test -f "$fc"; echo "tf_cmd=$?"
echo "cat_cmd=$(cat "$fc")"

# Missing CP936 path & undecodable invalid bytes both fail cleanly with rc=1
fm=$(printf '\272\317\262\242_missing.txt')
test -f "$fm"; echo "tf_miss=$?"
fb=$(printf '\377\376.txt')
test -f "$fb"; echo "tf_bad=$?"
ft=$(printf '\272')
test -f "$ft"; echo "tf_trunc=$?"
"#,
                ],
                0,
                concat!(
                    "raw=us+yoi50eHQ=\n",
                    "tf_cp936=0\n",
                    "cat_cp936=OK\n",
                    "tf_space=0\n",
                    "cat_space=SPACE_OK\n",
                    "tf_utf8=0\n",
                    "cat_utf8=OK\n",
                    "tf_cmd=0\n",
                    "cat_cmd=OK\n",
                    "tf_miss=1\n",
                    "tf_bad=1\n",
                    "tf_trunc=1\n",
                ),
            );
        }
    }
}

#[test]
fn env_strips_flash_sh_applet_before_spawning_non_applets() {
    let w = Work::new();
    w.write("src", "secret-payload\n");
    let exe = env!("CARGO_BIN_EXE_flash-sh");

    // 1. is_self_shell branch: `env FLASH_SH_APPLET=1 bash -c 'echo ok'` must run as a shell, not applet mode.
    w.check_env(
        &["-c", "env FLASH_SH_APPLET=1 bash -c 'echo ok'"],
        &[("FLASH_SH_SELF_SH", "1")],
        0,
        "ok\n",
    );

    // 2. is_self_shell branch: `env FLASH_SH_APPLET=1 bash cp src dst` must NOT execute the `cp` applet;
    //    it must treat `cp` as a script path, fail with missing file (127), and leave `dst` untouched.
    let o = w.check_env(
        &["-c", "env FLASH_SH_APPLET=1 bash cp src dst"],
        &[("FLASH_SH_SELF_SH", "1")],
        127,
        "",
    );
    assert!(
        !w.0.join("dst").exists(),
        "env FLASH_SH_APPLET=1 bash cp src dst must not copy src to dst: {o:?}"
    );

    // 3. else branch (direct executable path): `env FLASH_SH_APPLET=1 "$EXE" -c 'echo ok'` works
    //    and `env FLASH_SH_APPLET=1 "$EXE" cp src dst` must NOT execute the `cp` applet.
    w.check_env(
        &["-c", r#"env FLASH_SH_APPLET=1 "$FLASH_SH_BIN" -c 'echo ok'"#],
        &[("FLASH_SH_BIN", exe)],
        0,
        "ok\n",
    );
    let o2 = w.check_env(
        &["-c", r#"env FLASH_SH_APPLET=1 "$FLASH_SH_BIN" cp src dst"#],
        &[("FLASH_SH_BIN", exe)],
        127,
        "",
    );
    assert!(
        !w.0.join("dst").exists(),
        "env FLASH_SH_APPLET=1 <exe> cp src dst must not copy src to dst: {o2:?}"
    );

    // 4. Builtin-fallback branch (on Windows where `echo` is not a standalone binary): must also strip FLASH_SH_APPLET.
    w.check_env(
        &["-c", "env FLASH_SH_APPLET=1 echo ok"],
        &[("FLASH_SH_SELF_SH", "1")],
        0,
        "ok\n",
    );
}

#[cfg(windows)]
#[test]
fn windows_cp936_audit_bypasses_and_dbcs_5c() {
    let acp = unsafe { windows_sys::Win32::Globalization::GetACP() };
    let oem = unsafe { windows_sys::Win32::Globalization::GetOEMCP() };
    if acp != 936 && oem != 936 {
        return;
    }
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. mkdir -p with DBCS 0x5C (GBK 0x81 0x5C = 乗) must NOT create a ghost dir `\x81`
d5c=$(printf '\201\134sub')
mkdir -p "mtest/$d5c"
echo "mkdir_cnt=$(ls -1 mtest | wc -l)"
test -d "mtest/乗sub"; echo "mkdir_ok=$?"

# 2. cp --parents with CP936 & DBCS 0x5C
sub=$(printf '\327\323\304\277\302\274')
fcp=$(printf '\272\317\262\242.txt')
f5c=$(printf '\201\134file.txt')
mkdir -p "$sub" "$d5c" out
printf 'CP_OK\n' > "$sub/$fcp"
printf '5C_OK\n' > "$d5c/$f5c"
cp --parents "$sub/$fcp" out
cp --parents "$d5c/$f5c" out
echo "cp1=$(cat 'out/子目录/合并.txt')"
echo "cp2=$(cat 'out/乗sub/乗file.txt')"

# 3. ln hardlink into dir and single-arg
mkdir -p lndir lndir2
ln "$sub/$fcp" lndir
ln "$d5c/$f5c" lndir
echo "ln1=$(cat 'lndir/合并.txt')"
echo "ln2=$(cat 'lndir/乗file.txt')"
(cd lndir2 && ln "../$sub/$fcp")
echo "ln3=$(cat 'lndir2/合并.txt')"

# 4. mktemp bare template, -p template with DBCS 0x5C, and CP936 --suffix
t1=$(mktemp "$(printf '\272\317\262\242_XXXXXX')")
test -f "$t1"; echo "mk1=$?"
t2=$(mktemp -p . "$(printf '\201\134_XXXXXX')")
test -f "$t2"; echo "mk2=$?"
t3=$(mktemp -p . --suffix="$(printf '_\201\134.tmp')" "pre_XXXXXX")
test -f "$t3"; echo "mk3=$?"

# 5. source via PATH with CP936 & DBCS 0x5C
mkdir -p bindir
printf 'SRC_A=ok_cp936\n' > "bindir/合并.sh"
printf 'SRC_B=ok_5c\n' > "bindir/乗.sh"
PATH="$PWD/bindir:$PATH" source "$(printf '\272\317\262\242.sh')"
PATH="$PWD/bindir:$PATH" source "$(printf '\201\134.sh')"
echo "src=$SRC_A:$SRC_B"

# 6. diff dir file & diff file dir with CP936 & DBCS 0x5C
diff lndir "$sub/$fcp"; echo "diff1=$?"
diff "$d5c/$f5c" lndir; echo "diff2=$?"

# 7. PATH command lookup with CP936 & DBCS 0x5C
printf '@echo CMD_CP936\r\n' > "bindir/合并.cmd"
printf '@echo CMD_5C\r\n' > "bindir/乗.cmd"
c1=$(PATH="$PWD/bindir:$PATH" "$(printf '\272\317\262\242.cmd')" | tr -d '\r')
c2=$(PATH="$PWD/bindir:$PATH" "$(printf '\201\134.cmd')" | tr -d '\r')
echo "cmd=$c1:$c2"

# 8. rmdir -p with DBCS 0x5C
rp=$(printf '\201\134p/\201\134c')
mkdir -p "$rp"
rmdir -p "$rp" && test ! -e '乗p'
echo "rmdir_p=$?"

# 9. find with CP936/DBCS root must not leak U+10FFxx tunnel sentinels
mkdir -p "$(printf '\201\134fdir')"
touch "$(printf '\201\134fdir/\272\317\262\242.txt')"
echo "find_out=$(find "$(printf '\201\134fdir')" -type f)"

# 10. basename & dirname preserve DBCS 0x5C (never split trail byte 0x5C, do split real `\`)
p5c=$(printf '\201\134dir/\201\134file.txt')
p5cb=$(printf '\201\134dir\\\201\134file.txt')
echo "bd1=$(basename "$p5c" | base64 -w0):$(dirname "$p5c" | base64 -w0)"
echo "bd2=$(basename "$p5cb" | base64 -w0):$(dirname "$p5cb" | base64 -w0)"

# 11. Shell glob with CP936/DBCS 0x5C prefix matches UTF-16 disk entries
mkdir -p gdir
touch "gdir/$(printf '\201\134a.txt')"
echo "glob1=$(echo gdir/$(printf '\201\134')*.txt)"
echo "glob2=$(echo "$(printf '\201\134fdir')"/*.txt)"
"#,
        ],
        0,
        concat!(
            "mkdir_cnt=1\n",
            "mkdir_ok=0\n",
            "cp1=CP_OK\n",
            "cp2=5C_OK\n",
            "ln1=CP_OK\n",
            "ln2=5C_OK\n",
            "ln3=CP_OK\n",
            "mk1=0\n",
            "mk2=0\n",
            "mk3=0\n",
            "src=ok_cp936:ok_5c\n",
            "diff1=0\n",
            "diff2=0\n",
            "cmd=CMD_CP936:CMD_5C\n",
            "rmdir_p=0\n",
            "find_out=乗fdir/合并.txt\n",
            "bd1=gVxmaWxlLnR4dAo=:gVxkaXIK\n",
            "bd2=gVxmaWxlLnR4dAo=:gVxkaXIK\n",
            "glob1=gdir/乗a.txt\n",
            "glob2=乗fdir/合并.txt\n",
        ),
    );
}

#[test]
fn r14_sed_y_plain_delimiter_no_bracket_mode() {
    let w = Work::new();
    // P0-02: `y` transliterate sets are plain strings, NEVER regex `[...]` bracket expressions.
    w.check(&["-c", r#"printf '[a]\n' | sed 'y/[/a/'"#], 0, "aa]\n");
    w.check(&["-c", r#"printf '[x]\n' | sed 'y/[/A/;y/]/B/'"#], 0, "AxB\n");
    w.check(&["-c", r#"printf '/[\\\n' | sed 'y/\/[\\/X]Y/'"#], 0, "X]Y\n");
    w.check(&["-c", r#"printf 'a\nb\n' | sed 'N;y/\n/:/'"#], 0, "a:b\n");

    // `y/[/a]/aaaa/` must NOT swallow `/` inside `[...]`: from="[" (len 1), to="a]" (len 2) -> error!
    let o = w.check(&["-c", r#"printf '[a]\n' | sed 'y/[/a]/aaaa/'"#], 1, "");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains("not the same length"),
        "sed y/[/a]/aaaa/ must fail with mismatched length, not enter bracket mode: stderr={stderr:?}"
    );
}

#[test]
fn v118_compat_audit_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. expr BRE greedy leftmost-first semantics matching GNU expr
echo "e1=$(expr 'abc123def' : '.*\([0-9][0-9]*\)')"
echo "e2=$(expr '12345' : '\([0-9]*\)[0-9]*')"
echo "e3=$(expr 'aaab' : 'a*\(a*\)b')"
echo "e4=$(expr 'abc' : '\([a-z]*\)\([a-z]*\)')"
echo "e5=$(expr 'ab' : 'a\(b\)\?b\?')"
echo "e6=$(expr 'x1y23' : '.*\([0-9]\).*')"
echo "e7=$(expr 'abbc' : '\(a\|ab\)b*c')"
echo "e8=$(expr 'ab' : '.*\(a\)\?b')"
echo "e9=$(expr 'ab' : 'a\|ab')"
echo "e10=$(expr 'abc' : '.*\(a\|ab\)')"
echo "e11=$(expr 'aa' : '\(a*\)\1')"
echo "e12=$(expr 'abcd' : 'a\(b\|bc\)\(cd\|d\)')"

# 2. sed #n first-line autoprint suppression (stream, -e, -f, in-memory cmdsub)
echo "s1=$(printf 'a\nb\n' | sed $'#n\n1p' | tr '\n' ',')"
echo "s2=$(printf 'a\nb\n' | sed -e '#n' -e '1p' | tr '\n' ',')"
echo "s3=$(printf 'a\nb\n' | sed -e '#n comment' -e '2p' | tr '\n' ',')"
echo "s4=$(printf 'a\nb\n' | sed -e ' #n' -e '1p' | tr '\n' ',')"
echo "s5=$(printf 'a\nb\n' | sed -e '1p' -e '#n' | tr '\n' ',')"
printf '#n\n2p\n' > script.sed
echo "s6=$(printf 'a\nb\n' | sed -f script.sed | tr '\n' ',')"
s7=$(printf 'a\nb\n' | sed $'#n\n2p')
echo "s7=$s7"

# 3. builtin jq grouped optional (.a.b)? and object recursive merge (*)
j1=$(printf '123\n' | jq -c '(.a.b)?' 2>/dev/null); echo "j1=$?:$j1"
j2=$(printf '123\n' | jq -c '(.a[])?' 2>/dev/null); echo "j2=$?:$j2"
printf '123\n' | jq -c '.a.b?' >/dev/null 2>&1; echo "j3=$?"
printf '123\n' | jq -c '(.a).b?' >/dev/null 2>&1; echo "j4=$?"
echo "j5=$(printf '{"a":{"b":7}}\n' | jq -c '(.a.b)?')"
echo "j6=$(printf '{"a":{"x":1,"y":2},"b":1} {"a":{"y":9,"z":3},"c":2}\n' | jq -s -c '.[0] * .[1]')"
echo "j7=$(printf '{"a":{"x":1},"b":null} {"a":null,"b":{"y":2}}\n' | jq -s -c '.[0] * .[1]')"
echo "j8=$(printf '{"a":{"x":1}} {"a":42}\n' | jq -s -c '.[0] * .[1]')"
echo "j9=$(printf '{"a":42} {"a":{"x":1}}\n' | jq -s -c '.[0] * .[1]')"
echo "j10=$(printf '{"a":[1,2]} {"a":[3]}\n' | jq -s -c '.[0] * .[1]')"
printf '{"a":1}\n' | jq -c '. * null' >/dev/null 2>&1; echo "j11=$?"

# 4. Literal PUA-B (U+10FF80) filenames must not double-decode in mkdir -p / cp --parents / diff dir file
pua=$(printf '\xf4\x8f\xbe\x80')
mkdir -p "pua_root/$pua/leaf" pua_out pua_cmp
printf 'PUA_OK\n' > "pua_root/$pua/leaf/$pua.txt"
cp --parents "pua_root/$pua/leaf/$pua.txt" pua_out
echo "pua_cp=$(cat "pua_out/pua_root/$pua/leaf/$pua.txt")"
cp "pua_root/$pua/leaf/$pua.txt" "pua_cmp/$pua.txt"
diff pua_cmp "pua_root/$pua/leaf/$pua.txt"; echo "pua_diff=$?"
"#,
        ],
        0,
        concat!(
            "e1=3\n",
            "e2=12345\n",
            "e3=\n",
            "e4=abc\n",
            "e5=b\n",
            "e6=3\n",
            "e7=a\n",
            "e8=\n",
            "e9=2\n",
            "e10=ab\n",
            "e11=a\n",
            "e12=b\n",
            "s1=a,\n",
            "s2=a,\n",
            "s3=b,\n",
            "s4=a,a,b,\n",
            "s5=a,a,b,\n",
            "s6=b,\n",
            "s7=b\n",
            "j1=0:\n",
            "j2=0:\n",
            "j3=5\n",
            "j4=5\n",
            "j5=7\n",
            "j6={\"a\":{\"x\":1,\"y\":9,\"z\":3},\"b\":1,\"c\":2}\n",
            "j7={\"a\":null,\"b\":{\"y\":2}}\n",
            "j8={\"a\":42}\n",
            "j9={\"a\":{\"x\":1}}\n",
            "j10={\"a\":[3]}\n",
            "j11=5\n",
            "pua_cp=PUA_OK\n",
            "pua_diff=0\n",
        ),
    );
}

#[test]
fn r14_awk_find_xargs_raw_byte_and_pua_env_encoding() {
    let w = Work::new();
    w.write("f.txt", "hello\n");

    let script = r#"
v_raw=$(printf '\200')
v_gbk=$(printf '\272\317')
v_pua=$(printf '\364\217\276\200')
v_esc=$(printf '\364\217\275\277')
v_mix=$(printf '\364\217\276\200\200')
export v_raw v_gbk v_pua v_esc v_mix

# 1. awk system() must preserve raw bytes & U+10FF7F..U+10FFFF without leaking f4 8f be 80
awk 'BEGIN { system("printf \"%s\" \"$v_raw\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_gbk\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_pua\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_esc\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_mix\" | base64 -w0; echo") }'

# 2. User-exported FLASH_SH_ENCODED=0 or =1 must NOT mis-toggle awk child decoding
FLASH_SH_ENCODED=0 awk 'BEGIN { system("printf \"%s\" \"$v_raw\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_pua\" | base64 -w0; echo") }'
FLASH_SH_ENCODED=1 awk 'BEGIN { system("printf \"%s\" \"$v_raw\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_pua\" | base64 -w0; echo") }'

# 3. awk command getline must also preserve raw bytes & PUA scalars
awk 'BEGIN { cmd = "printf \"%s\" \"$v_raw\" | base64 -w0; printf \":\"; printf \"%s\" \"$v_pua\" | base64 -w0"; cmd | getline r; close(cmd); print r }'

# 4. find -exec must strip FLASH_SH_APPLET and propagate FLASH_SH_ENCODED consistently
find f.txt -exec bash -c 'printf "%s" "$v_raw" | base64 -w0; printf ":"; printf "%s" "$v_gbk" | base64 -w0; printf ":"; printf "%s" "$v_pua" | base64 -w0; printf ":"; printf "%s" "$v_mix" | base64 -w0; printf ":"; printf "%s" "$1" | base64 -w0; echo' _ "$v_pua" \;

# 5. xargs must propagate FLASH_SH_ENCODED for both env vars and stdin items
printf '%s\n' "$v_pua" | xargs -I{} bash -c 'printf "%s" "$v_raw" | base64 -w0; printf ":"; printf "%s" "$v_gbk" | base64 -w0; printf ":"; printf "%s" "$v_pua" | base64 -w0; printf ":"; printf "%s" "$1" | base64 -w0; echo' _ {}
printf '%s\n' "$v_raw" | xargs -I{} bash -c 'printf "%s" "$1" | base64 -w0; echo' _ {}
"#;
    let expected = concat!(
        "gA==:us8=:9I++gA==:9I+9vw==:9I++gIA=\n",
        "gA==:9I++gA==\n",
        "gA==:9I++gA==\n",
        "gA==:9I++gA==\n",
        "gA==:us8=:9I++gA==:9I++gIA=:9I++gA==\n",
        "gA==:us8=:9I++gA==:9I++gA==\n",
        "gA==\n",
    );

    // Default (in-process fast path for awk)
    w.check_env(&["-c", script], &[("FLASH_SH_SELF_SH", "1")], 0, expected);
    // Out-of-process applet path (`FLASH_SH_NO_INPROC=1`)
    w.check_env(
        &["-c", script],
        &[("FLASH_SH_SELF_SH", "1"), ("FLASH_SH_NO_INPROC", "1")],
        0,
        expected,
    );
}

#[test]
fn v118_expanded_audit_waves5_9_regressions() {
    let w = Work::new();
    w.write("flags_check.sh", "echo \"file=$- \"\n");
    w.check(
        &[
            "-c",
            r#"
# A1. awk -f - reads AWK program from stdin
printf '10\n20\n' > nums.txt
echo "awk_fm=$(printf '{s+=$1} END{print s}\n' | awk -f - nums.txt)"

# A2. awk ARGIND tracking across BEGIN / BEGINFILE / ENDFILE / multiple files / stdin
printf 'a\n' > af1
printf 'b\n' > af2
echo "awk_ai=$(awk 'BEGIN{printf "0:%d ", ARGIND} BEGINFILE{printf "B%d:%s ", ARGIND, FILENAME} {printf "%s ", $0} ENDFILE{printf "E%d ", ARGIND}' af1 af2)"
echo "awk_ai_in=$(printf 'z\n' | awk '{print ARGIND ":" $0}')"

# A3. ANSI-C $'...' truncates at first NUL (\0, \x00, \u0000, \c@)
s1=$'ab\0cd'; s2=$'ab\x00cd'; s3=$'ab\u0000cd'; s4=$'ab\c@cd'; s5=$'\0xyz'
echo "ansic=${#s1}:$s1|${#s2}:$s2|${#s3}:$s3|${#s4}:$s4|${#s5}:$s5"

# A4. $- contains c only in -c mode, s in stdin mode, neither in script file mode
f_flags=$(bash flags_check.sh | tr -d ' ')
c_flags=$(bash -c 'echo $-')
s_flags=$(printf 'echo $-\n' | bash -s)
echo "flags=$f_flags|$c_flags|$s_flags"

# A5. enable builtin disables and re-enables builtins
enable -n true
case "$(type -t true)" in builtin) echo "en1=BAD";; *) echo "en1=disabled_ok";; esac
builtin true 2>/dev/null; echo "en2=$?"
echo "en3=$(enable -n -p)"
enable true
echo "en4=$(type -t true)"
enable no_such_builtin_xyz 2>/dev/null; echo "en5=$?"

# B-extra. dirname & glob preserve literal PUA-B (U+10FF80) without tunnel leak
pua=$(printf '\xf4\x8f\xbe\x80')
echo "dn_pua=$(dirname "$pua/leaf" | base64 -w0)"
mkdir -p "gpua"
touch "gpua/${pua}1.txt"
echo "gl_pua=$(echo gpua/${pua}*.txt | base64 -w0)"

# C1. env -S / --split-string
echo "envS1=$(env -S 'printf <%s>| a b c')"
echo "envS2=$(env -S 'FOO=bar printenv FOO')"
echo "envS3=$(X=42 env -S 'Y=${X} A="hi there" printenv Y A' | tr '\n' ',')"
echo "envS4=$(env --split-string='K=a\_b printenv K')"

# C2. split -C / --line-bytes
printf 'aa\nbb\ncc\n' | split -C 5 - sc_
echo "spC1=$(ls -1 sc_* | wc -l):$(cat sc_aa | tr '\n' ',')"
printf '1234567\nab\n' | split -C 4 - scl_
echo "spC2=$(ls -1 scl_* | wc -l):$(cat scl_aa)|$(cat scl_ab | tr '\n' ',')"
printf '12345\na\n' | split -C 4 - scl2_
echo "spC3=$(ls -1 scl2_* | wc -l):$(cat scl2_aa)|$(cat scl2_ab | tr '\n' ',')"

# C3. tac -r / --regex (normal and -b)
echo "tacr1=$(printf 'a1b22c3' | tac -r -s '[0-9]+')"
echo "tacr2=$(printf '1a22b3c' | tac -b -r -s '[0-9]+')"
echo "tacr3=$(printf 'a1b2c' | tac -r -s '[0-9]')"
"#,
        ],
        0,
        concat!(
            "awk_fm=30\n",
            "awk_ai=0:0 B1:af1 a E1 B2:af2 b E2 \n",
            "awk_ai_in=0:z\n",
            "ansic=2:ab|2:ab|2:ab|2:ab|0:\n",
            "flags=file=hB|hBc|hBs\n",
            "en1=disabled_ok\n",
            "en2=1\n",
            "en3=enable -n true\n",
            "en4=builtin\n",
            "en5=1\n",
            "dn_pua=9I++gAo=\n",
            "gl_pua=Z3B1YS/0j76AMS50eHQK\n",
            "envS1=<a>|<b>|<c>|\n",
            "envS2=bar\n",
            "envS3=42,hi there,\n",
            "envS4=a b\n",
            "spC1=3:aa,\n",
            "spC2=3:1234|567,\n",
            "spC3=2:1234|5,a,\n",
            "tacr1=c32b2a1\n",
            "tacr2=3c2b21a\n",
            "tacr3=cb2a1\n",
        ),
    );
}

#[test]
fn r14_sed_exec_inherits_shell_exported_env() {
    let w = Work::new();
    w.write("script.sed", "s/a/echo \"$MYVAR\"/e\n");
    w.write("in.txt", "a\n");

    let script = r#"
export MYVAR=hello_world
printf 'a\n' | sed 's/a/echo "$MYVAR"/e'
printf 'a\n' | sed -n '1e echo "$MYVAR"'
printf 'a\n' | sed -f script.sed
MYVAR=inline_temp sed 's/a/echo "$MYVAR"/e' in.txt
v_raw=$(printf '\200')
v_pua=$(printf '\364\217\276\200')
export v_raw v_pua
printf 'a\n' | sed 's/a/printf "%s" "$v_raw" | base64 -w0/e'
printf 'a\n' | sed 's/a/printf "%s" "$v_pua" | base64 -w0/e'
"#;
    let expected = concat!(
        "hello_world\n",
        "hello_world\n",
        "hello_world\n",
        "inline_temp\n",
        "gA==\n",
        "9I++gA==\n",
    );

    w.check(&["-c", script], 0, expected);
    w.check_env(&["-c", script], &[("FLASH_SH_NO_INPROC", "1")], 0, expected);
}

#[test]
fn r14_env_respects_effective_env_list_flags() {
    let w = Work::new();
    w.write("sample.txt", "from_applet\n");

    // Setting FLASH_SH_NO_APPLETS=1 in `env -i` must bypass builtin `cat` applet (empty PATH -> 127)
    w.check_env(
        &["-c", "env -i PATH= FLASH_SH_NO_APPLETS=1 cat sample.txt"],
        &[("PATH", "")],
        127,
        "",
    );

    // Keeping inherited FLASH_SH_NO_APPLETS=1 in `env` with empty PATH also bypasses builtin `cat` (127)
    w.check_env(
        &["-c", "env cat sample.txt"],
        &[("PATH", ""), ("FLASH_SH_NO_APPLETS", "1")],
        127,
        "",
    );

    // Unsetting FLASH_SH_NO_APPLETS via `-u` or `-i` must re-enable builtin `cat` applet even when inherited
    w.check_env(
        &["-c", "env -u FLASH_SH_NO_APPLETS cat sample.txt"],
        &[("PATH", ""), ("FLASH_SH_NO_APPLETS", "1")],
        0,
        "from_applet\n",
    );
    w.check_env(
        &["-c", "env -i PATH= cat sample.txt"],
        &[("PATH", ""), ("FLASH_SH_NO_APPLETS", "1")],
        0,
        "from_applet\n",
    );

    // Setting FLASH_SH_SELF_SH=0 in `env -i` must disable self-shell `sh` (empty PATH -> 127)
    w.check_env(
        &["-c", "env -i PATH= FLASH_SH_SELF_SH=0 sh -c 'echo ok'"],
        &[("PATH", "")],
        127,
        "",
    );

    // Setting FLASH_SH_SELF_SH=1 in `env` must enable self-shell `sh` even when inherited FLASH_SH_SELF_SH=0
    w.check_env(
        &["-c", "env -i PATH= FLASH_SH_SELF_SH=1 sh -c 'echo ok'"],
        &[("PATH", ""), ("FLASH_SH_SELF_SH", "0")],
        0,
        "ok\n",
    );
}

#[test]
fn v118_goal_r1_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
# 1. for (( ; ; )) empty/whitespace condition is TRUE (both static & dynamic)
i=0
for (( ; ; )); do
  (( ++i >= 3 )) && break
done
echo "for_empty=$i"
c="   "; j=0
for (( ; $c ; )); do
  (( ++j >= 2 )) && break
done
echo "for_dyn_empty=$j"

# 2. Double-quoted "${a:-'}'}" single-quote protection in Mode::ParamDQ
unset a
echo "dq1=<${a:-'}'}>"
echo "dq2=<${a:-'a}b'}>"
echo "dq3=<${a:-"}"}>"
bash -n -c 'echo "${a:-'\''x}"' 2>/dev/null; echo "dq4_rc=$?"

# 3. Line continuation inside multi-char operators (&&, ||, ;;, <<, >>)
echo a &\
& echo b
false |\
| echo or_ok
case x in x) echo case_ok ;\
; esac
cat <\
<EOF
hd_ok
EOF

# 4. grep PrefixClass SIMD fast path (-Eo and -E with suffix/non-match/edge)
printf 'req_01 req_999 req_ req_abc\nfoo 12 bar 345\n' > g.txt
echo "go1=$(grep -Eo 'req_[0-9]+' g.txt | tr '\n' ',')"
echo "go2=$(grep -Eo '[0-9]+' g.txt | tr '\n' ',')"
echo "go3=$(grep -Eo 'req_[0-9]+ ' g.txt | tr '\n' ',')"
echo "gc1=$(grep -Ec 'req_[0-9]+' g.txt)"

# 5. awk LazySplit correctness (read, strnum compare, mutate, delete, for-in, OOB autovivify)
echo "aw1=$(printf '010,10,30\n' | awk '{n=split($0,a,","); print n, (a[1]==a[2]), a[3]}')"
echo "aw2=$(printf 'x,y,z\n' | awk '{split($0,a,","); a[2]="Y"; delete a[1]; print length(a), (1 in a), a[2], a[3]}')"
echo "aw3=$(printf '1,2\n' | awk '{split($0,a,","); v=a[5]; print length(a), (5 in a)}')"
echo "aw4=$(printf 'a b  c\n' | awk '{n=split($0,a," "); s=""; for(i=1;i<=n;i++) s=s a[i]; print n ":" s}')"

# 6. Shell [[ =~ ]] FastCap1 + ${arr[1]} arith + flat additive $(( ... ))
n=0
for ((k=1; k<=5; k++)); do
  [[ "req_$k" =~ ^req_([0-9]+)$ ]] && ((n += ${BASH_REMATCH[1]}))
done
echo "re1=$n:${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ "req_abc" =~ ^req_([0-9]+)$ ]]; echo "re2=$?:${#BASH_REMATCH[@]}"
[[ "xx req_42 yy" =~ req_([0-9]+) ]]; echo "re3=$?:${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
a="hello"; b="world!"; tot=10
tot=$((tot + ${#a} + ${#b} - 1))
echo "add=$tot"
"#,
        ],
        0,
        concat!(
            "for_empty=3\n",
            "for_dyn_empty=2\n",
            "dq1=<'}'>\n",
            "dq2=<'a}b'>\n",
            "dq3=<}>\n",
            "dq4_rc=2\n",
            "a\n",
            "b\n",
            "or_ok\n",
            "case_ok\n",
            "hd_ok\n",
            "go1=req_01,req_999,\n",
            "go2=01,999,12,345,\n",
            "go3=req_01 ,req_999 ,\n",
            "gc1=1\n",
            "aw1=3 1 30\n",
            "aw2=2 0 Y z\n",
            "aw3=3 1\n",
            "aw4=3:abc\n",
            "re1=15:req_5:5\n",
            "re2=1:0\n",
            "re3=0:req_42:42\n",
            "add=20\n",
        ),
    );
}

#[test]
fn v118_goal_r2_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
# 1. Comment-only / empty eval & source return 0 even after failure
false; eval "# only comment"; echo "eval_c=$?"
false; eval $'  \n# comment\n'; echo "eval_nl=$?"
false; eval "false"$'\n'"# trailing"; echo "eval_f=$?"
tmpd=$(mktemp -d)
trap 'rm -rf "$tmpd"' EXIT
: > "$tmpd/empty.sh"
printf '# just a comment\n' > "$tmpd/comment.sh"
false; source "$tmpd/empty.sh"; echo "src_empty=$?"
false; source "$tmpd/comment.sh"; echo "src_comment=$?"

# 2. Tilde expansion after = and : in assignment-shaped command arguments
HOME=/home/tester
echo "t1=" x=~/foo
echo "t2=" _a=~/foo:~/bar:z
echo "t3=" 1=~/foo
echo "t4=" --flag=~/foo
echo "t5=" x='~'/foo

# 3. `for` invalid identifier is a runtime error (not parse-time) and checks before word expansion
if false; then for 123 in a b; do echo bad; done; fi
echo "for_dead=$?"
side=""
(for 123 in $(echo ran >&2; echo a); do :; done) 2>"$tmpd/ferr1"
echo "for_live=$?:$(grep -c 'not a valid identifier' "$tmpd/ferr1"):$(grep -c 'ran' "$tmpd/ferr1")"
(for 123 in; do :; done) 2>"$tmpd/ferr2"
echo "for_empty=$?:$(grep -c 'not a valid identifier' "$tmpd/ferr2")"

# 4. [[ =~ ]] fast path with merged regex literal and variable RHS
re='^req_([0-9]+)$'
s=0
for i in 1 2 3 4 5; do
    if [[ "req_$i" =~ ^req_([0-9]+)$ ]]; then
        (( s += BASH_REMATCH[1] ))
    fi
done
echo "re_lit=$s:${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
s2=0
for i in 10 20 30; do
    if [[ "req_$i" =~ $re ]]; then
        (( s2 += BASH_REMATCH[1] ))
    fi
done
echo "re_var=$s2:${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
[[ "req_xx" =~ $re ]]; echo "re_miss=$?:${#BASH_REMATCH[@]}"

# 5. sed -n 'A,Bp;Cq' / 'A,Bp;CQ' range+quit fast path & exit codes
printf 'L1\nL2\nL3\nL4\nL5\nL6\n' > "$tmpd/lines.txt"
echo "sed_q=$(sed -n '2,4p;5q' "$tmpd/lines.txt" | tr '\n' ',')"
sed -n '2,4p;4q 7' "$tmpd/lines.txt" > "$tmpd/sq1"; echo "sed_q7=$?:$(tr '\n' ',' < "$tmpd/sq1")"
sed -n '2,4p;4Q 9' "$tmpd/lines.txt" > "$tmpd/sQ9"; echo "sed_Q9=$?:$(tr '\n' ',' < "$tmpd/sQ9")"
sed -n '2,4p;3q' "$tmpd/lines.txt" > "$tmpd/sq3"; echo "sed_q3=$?:$(tr '\n' ',' < "$tmpd/sq3")"

# 6. tr -d branchless & tr -s SIMD across 128 KiB chunk boundary
printf 'a1b2c3d4e50\n' | tr -d '0-9'
awk 'BEGIN{for(i=0;i<131070;i++) printf "a"; printf "     "; for(i=0;i<10;i++) printf "b"; printf "\n"}' > "$tmpd/trbig.txt"
tr -s ' ' < "$tmpd/trbig.txt" > "$tmpd/trbig.out"
echo "tr_len=$(wc -c < "$tmpd/trbig.out")"
printf '  a   b    c  \n' | tr -s ' '

# 7. paste parallel batched output with unequal lengths & custom delimiters
printf 'a\nb\nc\n' > "$tmpd/p1.txt"
printf '1\n2\n' > "$tmpd/p2.txt"
echo "paste1=$(paste -d : "$tmpd/p1.txt" "$tmpd/p2.txt" | tr '\n' '|')"

# 8. sort single-key -t, -k3,3nr parallel extraction (>65536 lines)
awk 'BEGIN{for(i=1;i<=70000;i++) printf "r%d,k%d,%d\n", i, i%7, (i*37)%10000}' > "$tmpd/sortbig.csv"
sort -t, -k3,3nr "$tmpd/sortbig.csv" > "$tmpd/sortbig.out"
echo "sort_cnt=$(wc -l < "$tmpd/sortbig.out"):$(head -n 1 "$tmpd/sortbig.out" | cut -d, -f3):$(tail -n 1 "$tmpd/sortbig.out" | cut -d, -f3)"
"##,
        ],
        0,
        concat!(
            "eval_c=0\n",
            "eval_nl=0\n",
            "eval_f=1\n",
            "src_empty=0\n",
            "src_comment=0\n",
            "t1= x=/home/tester/foo\n",
            "t2= _a=/home/tester/foo:/home/tester/bar:z\n",
            "t3= 1=~/foo\n",
            "t4= --flag=~/foo\n",
            "t5= x=~/foo\n",
            "for_dead=0\n",
            "for_live=1:1:0\n",
            "for_empty=1:1\n",
            "re_lit=15:req_5:5\n",
            "re_var=60:req_30:30\n",
            "re_miss=1:0\n",
            "sed_q=L2,L3,L4,\n",
            "sed_q7=7:L2,L3,L4,\n",
            "sed_Q9=9:L2,L3,L4,\n",
            "sed_q3=0:L2,L3,\n",
            "abcde\n",
            "tr_len=131082\n",
            " a b c \n",
            "paste1=a:1|b:2|c:|\n",
            "sort_cnt=70000:9999:0\n",
        ),
    );
}

#[test]
fn v118_goal_r3_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check_env(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. for (( e1; e2; e3 )) rejects extra top-level semicolon at parse time (even in dead branch)
bash -c 'for ((i=0; i<3; i++; )); do echo $i; done' 2>/dev/null; echo "for_semi_live=$?"
bash -c 'if false; then for ((i=0; i<3; i++; )); do echo $i; done; fi' 2>/dev/null; echo "for_semi_dead=$?"
bash -c 'if false; then (( 1; 2 )); fi; echo "arith_dead=$?"'
for ((i=0; i<1; i+=$(printf '1;2' | cut -d';' -f1))); do echo "for_cmdsub=$i"; done

# 2. Empty array subscript a[]=1 / a[]+=1 / declare a[]=1 / ${a[]} rejected, while blank/var subscripts work
bash -c 'a[]=1; echo unreachable' 2>/dev/null; echo "arr_set_empty=$?"
bash -c 'a[]+=1; echo unreachable' 2>/dev/null; echo "arr_app_empty=$?"
bash -c 'declare a[]=1; echo "decl_empty=$?"' 2>/dev/null
bash -c 'a=(x y); echo "${a[]}"' 2>/dev/null; echo "arr_read_empty=$?"
a[   ]=42; echo "arr_blank=$?:${a[0]}:${a[ ]}"
k=''; b[$k]=99; echo "arr_var_empty=$?:${b[0]}:${b[$k]}"
bash -c 'declare -A m; m[]=1' 2>/dev/null; echo "assoc_empty=$?"

# 3. Bare time / time -p / time ! / ! time & invalid continuations
TIMEFORMAT=''
time; echo "time_bare=$?:${PIPESTATUS[*]}"
{ time -p; } 2>"$TMPD/tp.err"; echo "time_p=$?:$(grep -c '^real ' "$TMPD/tp.err")"
time !; echo "time_bang=$?:${PIPESTATUS[*]}"
! time; echo "bang_time=$?:${PIPESTATUS[*]}"
{ time; }; echo "time_brace=$?"
(time;); echo "time_sub=$?"
if time; then echo "time_if=yes"; fi
bash -c "TIMEFORMAT=''; time" 2>/dev/null; echo "time_eof=$?"
bash -c "TIMEFORMAT=''; time && echo ok" 2>/dev/null; echo "time_and=$?"
bash -c "TIMEFORMAT=''; time || echo no" 2>/dev/null; echo "time_or=$?"
bash -c "TIMEFORMAT=''; time | cat" 2>/dev/null; echo "time_pipe=$?"
bash -c "TIMEFORMAT=''; (time)" 2>/dev/null; echo "time_sub_bad=$?"

# 4. sed undefined branch targets fail at parse time with exit code 4
printf 'a\n' | sed 'b nope' 2>"$TMPD/sb.err"; echo "sed_b=$?:$(grep -c 'nope' "$TMPD/sb.err")"
printf 'a\n' | sed 't nope' 2>/dev/null; echo "sed_t=$?"
printf 'a\n' | sed 'T nope' 2>/dev/null; echo "sed_T=$?"
sed '1{b nope;}' </dev/null 2>/dev/null; echo "sed_blk_nope=$?"
printf 'a\n' | sed '1{b ok;}; :ok; s/a/OK/'
printf 'a\n' | sed '1{b ok;}; 2{:ok;};'
sed 'Z' </dev/null 2>/dev/null; echo "sed_bad_cmd=$?"

# 5. awk print concat fast path, CONVFMT vs OFMT, mid-record FS mutation, and str_to_num decimals
printf 'id1,u1,east,49.25,OK\nid2,u2,west,-0.5,ERR\nid3,u3,east,.25,OK\nid4,u4,east,12.5e1,OK\nid5,u5,east,10.25xyz,OK\n' > "$TMPD/a.csv"
echo "awk_fmt=$(awk -F, '{print $1":"$4}' "$TMPD/a.csv" | tr '\n' '|')"
echo "awk_3c=$(awk -F, '{print $1":"$3"="$9}' "$TMPD/a.csv" | head -n 1)"
echo "awk_varc=$(awk -F, 'BEGIN{p="P:"; CONVFMT="%.1f"; OFMT="%.3f"} NR==1{print p 1.26, 1.26}' "$TMPD/a.csv")"
echo "awk_mut=$(awk -F, 'NR<=2{print $1, ++x, $1":"x}' "$TMPD/a.csv" | tr '\n' '|')"
echo "awk_agg=$(awk -F, '$5=="OK"{s[$3]+=$4; c[$3]++} END{printf "%.2f:%d", s["east"], c["east"]}' "$TMPD/a.csv")"
echo "awk_fs_mid=$(printf 'a,b,c\n1:2:3\n' | awk -F, 'NR==1{$2=="b"; FS=":"; print $1,$2,$3} NR==2{print $1,$2,$3}' | tr '\n' '|')"
awk -F, 'NR==1{print $1":"$3 > "'"$TMPD/awk_out.txt"'"}' "$TMPD/a.csv"
echo "awk_redir=$(cat "$TMPD/awk_out.txt")"

# 6. xargs in-process stateless applet dispatch (-0, -n, -P, -I, -a, -r, -t, exit 123, stdin isolation)
mkdir -p "$TMPD/xdir"
printf 'hello TODO world\n' > "$TMPD/xdir/f1.txt"
printf 'nothing here\n' > "$TMPD/xdir/f2.txt"
printf 'another TODO line\n' > "$TMPD/xdir/f3.txt"
echo "xargs_grep=$(find "$TMPD/xdir" -name '*.txt' -print0 | xargs -0 grep -l TODO | sort | wc -l)"
printf '%s\0%s\0' "$TMPD/xdir/f2.txt" "$TMPD/xdir/f2.txt" | xargs -0 grep -l TODO >/dev/null; echo "xargs_123=$?"
printf 'alpha\nbeta\ngamma\n' | xargs -n 2 echo | tr '\n' '|'; echo ""
printf '1\n2\n3\n4\n' | xargs -P 2 -n 1 echo | sort | tr '\n' ','; echo ""
printf 'foo\nbar\n' | xargs -I '{}' echo '[{}]' | tr '\n' ','; echo ""
printf '' | xargs -r echo SHOULD_NOT_PRINT; echo "xargs_r=$?"
printf '' | xargs cat; echo "xargs_stdin_null=$?"
printf '-\n' > "$TMPD/args.list"
printf 'kept_stdin\n' | xargs -a "$TMPD/args.list" cat
printf 'hi\n' | xargs -t echo 2>"$TMPD/xt.err" >/dev/null; echo "xargs_t=$(cat "$TMPD/xt.err")"

# 7. grep -rl literal fast path (-l, -Z, -I binary skip, -w, empty pattern on empty file)
mkdir -p "$TMPD/gdir"
printf 'alpha TODO beta\n' > "$TMPD/gdir/a.txt"
printf 'alpha XTODOX beta\n' > "$TMPD/gdir/b.txt"
printf 'bin\0TODO\n' > "$TMPD/gdir/bin.dat"
: > "$TMPD/gdir/empty.txt"
echo "grep_rl=$(grep -rl TODO "$TMPD/gdir" | sort | wc -l)"
echo "grep_rlI=$(grep -rlI TODO "$TMPD/gdir" | sort | wc -l)"
echo "grep_rlw=$(grep -rlw TODO "$TMPD/gdir" | sort | wc -l)"
echo "grep_rlZ=$(grep -rlIZ TODO "$TMPD/gdir" | tr '\0' '|' | grep -o '|' | wc -l)"
grep -l '' "$TMPD/gdir/empty.txt"; echo "grep_empty=$?"
"##,
        ],
        &[("FLASH_SH_SELF_SH", "1")],
        0,
        concat!(
            "for_semi_live=2\n",
            "for_semi_dead=2\n",
            "arith_dead=0\n",
            "for_cmdsub=0\n",
            "arr_set_empty=1\n",
            "arr_app_empty=1\n",
            "decl_empty=1\n",
            "arr_read_empty=1\n",
            "arr_blank=0:42:42\n",
            "arr_var_empty=0:99:99\n",
            "assoc_empty=1\n",
            "time_bare=0:0\n",
            "time_p=0:1\n",
            "time_bang=1:0\n",
            "bang_time=1:0\n",
            "time_brace=0\n",
            "time_sub=0\n",
            "time_if=yes\n",
            "time_eof=0\n",
            "time_and=2\n",
            "time_or=2\n",
            "time_pipe=2\n",
            "time_sub_bad=2\n",
            "sed_b=4:1\n",
            "sed_t=4\n",
            "sed_T=4\n",
            "sed_blk_nope=4\n",
            "OK\n",
            "a\n",
            "sed_bad_cmd=1\n",
            "awk_fmt=id1:49.25|id2:-0.5|id3:.25|id4:12.5e1|id5:10.25xyz|\n",
            "awk_3c=id1:east=\n",
            "awk_varc=P:1.3 1.260\n",
            "awk_mut=id1 1 id1:1|id2 2 id2:2|\n",
            "awk_agg=184.75:4\n",
            "awk_fs_mid=a b c|1 2 3|\n",
            "awk_redir=id1:east\n",
            "xargs_grep=2\n",
            "xargs_123=123\n",
            "alpha beta|gamma|\n",
            "1,2,3,4,\n",
            "[foo],[bar],\n",
            "xargs_r=0\n",
            "xargs_stdin_null=0\n",
            "kept_stdin\n",
            "xargs_t=echo hi\n",
            "grep_rl=3\n",
            "grep_rlI=2\n",
            "grep_rlw=2\n",
            "grep_rlZ=2\n",
            "grep_empty=1\n",
        ),
    );
}

#[test]
fn v118_goal_r4_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check_env(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. break / continue out-of-range loop counts unwind enclosing loops with status 1; too many args exits 1
for i in 1 2; do break 0 2>/dev/null; echo "unreachable"; done; echo "brk0=$?"
for i in 1 2; do break -1 2>/dev/null; echo "unreachable"; done; echo "brkneg=$?"
for i in 1 2; do for j in a b; do break 0 2>/dev/null; echo "inner"; done; echo "outer"; done; echo "brknest=$?"
for i in 1 2; do continue 0 2>/dev/null; echo "unreachable"; done; echo "cnt0=$?"
for i in 1 2; do for j in a b; do continue -2 2>/dev/null; echo "inner"; done; echo "outer"; done; echo "cntnest=$?"
f_brk() { for i in 1 2; do break 0 2>/dev/null; echo "in"; done; echo "fn_after=$?"; }
f_brk; echo "fn_top=$?"
bash -c 'for i in 1 2; do break 1 2; echo nope; done; echo after' 2>/dev/null; echo "brk2=$?"

# 2. shift negative count (rc=1) and too many arguments (fatal rc=1)
set -- a b
shift -1 2>/dev/null; echo "shift_neg=$?:$#"
shift 5 2>/dev/null; echo "shift_oob=$?:$#"
bash -c 'set -- a b; shift 1 2; echo after' 2>/dev/null; echo "shift_2args=$?"

# 3. eval -- end-of-options and invalid option rejection
echo "eval_dd=$(eval -- echo hi)"
false; eval --; echo "eval_dd_empty=$?"
echo "eval_dd_dash=$(eval -- echo -n ok)"
eval -z echo hi 2>/dev/null; echo "eval_bad_opt=$?"

# 4. declare -n validation (empty, invalid target, self-ref vs local -n) & circular nameref
declare -n r_empty='' 2>/dev/null; echo "nref_empty=$?"
declare -n r_bad=123 2>/dev/null; echo "nref_bad=$?"
declare -n r_self=r_self 2>/dev/null; echo "nref_self=$?:${r_self-unset}"
declare -n r_self_arr='r_self_arr[0]' 2>/dev/null; echo "nref_self_arr=$?"
f_loc_nref() { local -n x=x 2>/dev/null; echo "nref_local_self=$?"; }
f_loc_nref
a=1; declare -n r_re=a; r_re=2; declare -n r_re=r_re 2>/dev/null; echo "nref_rebind=$?:$a"
bash -c 'declare -n ca=cb; declare -n cb=ca; echo "cyc_r=${ca:-ok}"; ca=9; echo "unreachable"' 2>"$TMPD/cyc.err"
echo "cyc_w=$?:$(grep -c 'circular name reference' "$TMPD/cyc.err")"
bash -c 'declare -n c1=c2 c2=c3 c3=c1; echo "cyc3=${c1-unset}"' 2>/dev/null

# 5. jq streaming top-level field extraction (duplicate keys, nested skips, escaped keys, invalid JSON) & fused [src[]|select|proj]|add
printf '{"a":1,"b":{"x":[1,2,3],"y":"hi"},"id":42,"id":99,"f":12.5,"z":1.0}\n{"a":2,"id":"str","f":-0.25}\n{"other":true}\n' > "$TMPD/j.ndjson"
echo "jq_id=$(jq -r '.id' "$TMPD/j.ndjson" | tr '\n' ',')"
echo "jq_f=$(jq -r '.f' "$TMPD/j.ndjson" | tr '\n' ',')"
echo "jq_z=$(jq -r '.z' "$TMPD/j.ndjson" | tr '\n' ',')"
printf '{"a\\nb":7,"x":1}\n' | jq -r '."a\nb"'
printf '{"id":1,"bad":[1,}\n' | jq -r '.id' 2>/dev/null; echo "jq_bad_skip=$?"
printf '{"items":[{"ok":true,"val":1.25},{"ok":false,"val":100},{"ok":true,"val":2.5},{"ok":true,"val":null}]}\n' > "$TMPD/arr.json"
echo "jq_sum=$(jq '[.items[] | select(.ok) | .val] | add' "$TMPD/arr.json")"
echo "jq_sum_empty=$(printf '{"items":[]}\n' | jq '[.items[] | select(.ok) | .val] | add')"
echo "jq_sum_str=$(printf '{"items":[{"ok":true,"val":"a"},{"ok":true,"val":"b"}]}\n' | jq -r '[.items[] | select(.ok) | .val] | add')"

# 6. awk printf single-pass memchr fast path & edge cases (missing fields, %% escape, redirection)
printf 'a,b,c,10.5\nx,y\n' > "$TMPD/p.csv"
echo "awk_pf=$(awk -F, '{printf "%s:%s%%\n", $1, $4}' "$TMPD/p.csv" | tr '\n' '|')"
awk -F, 'NR==1{printf "%s=%s\n", $1, $3 > "'"$TMPD/pf.out"'"}' "$TMPD/p.csv"
echo "awk_pf_redir=$(cat "$TMPD/pf.out")"
"##,
        ],
        &[("FLASH_SH_SELF_SH", "1")],
        0,
        concat!(
            "brk0=1\n",
            "brkneg=1\n",
            "brknest=1\n",
            "cnt0=1\n",
            "cntnest=1\n",
            "fn_after=1\n",
            "fn_top=0\n",
            "brk2=1\n",
            "shift_neg=1:2\n",
            "shift_oob=1:2\n",
            "shift_2args=1\n",
            "eval_dd=hi\n",
            "eval_dd_empty=0\n",
            "eval_dd_dash=ok\n",
            "eval_bad_opt=2\n",
            "nref_empty=1\n",
            "nref_bad=1\n",
            "nref_self=1:unset\n",
            "nref_self_arr=1\n",
            "nref_local_self=0\n",
            "nref_rebind=1:2\n",
            "cyc_r=ok\n",
            "cyc_w=1:2\n",
            "cyc3=unset\n",
            "jq_id=99,str,null,\n",
            "jq_f=12.5,-0.25,null,\n",
            "jq_z=1.0,null,null,\n",
            "7\n",
            "jq_bad_skip=5\n",
            "jq_sum=3.75\n",
            "jq_sum_empty=null\n",
            "jq_sum_str=ab\n",
            "awk_pf=a:10.5%|x:%|\n",
            "awk_pf_redir=a=c\n",
        ),
    );
}

#[test]
fn v118_goal_r5_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. Backslash-newline line continuations inside shell keywords & parameter names
i\
f true; th\
en echo "kw_if=ok"; f\
i
out=""
f\
or x i\
n a b; d\
o out="$out$x"; do\
ne
echo "kw_for=$out"
ca\
se z i\
n z) echo "kw_case=ok" ;; es\
ac
foo=bar
echo "p_brace=${fo\
o} p_bare=$fo\
o p_len=${#fo\
o}"
set -- 1 2 3 4 5 6 7 8 9 TEN
echo "p_pos=${1\
0}"

# 2. jq string interpolation (literals, exprs, Cartesian generators, nested strings, object keys, ."\(...)")
printf '{"a":"us","b":42,"ok":true,"k_2":"found","n":2}\n' > "$TMPD/one.json"
echo "jq_i1=$(jq -r '"\(.a):\(.b)"' "$TMPD/one.json")"
echo "jq_i2=$(jq '"\(.a)-\(.ok)"' "$TMPD/one.json")"
echo "jq_i3=$(jq -r '"\(.b + 8)"' "$TMPD/one.json")"
echo "jq_i4=$(printf 'null\n' | jq -r '"\((1,2))-\((3,4))"' | tr '\n' ',')"
echo "jq_i5=$(printf '{"x":"ok"}\n' | jq -r '"outer:\("inner:\(.x)")"')"
echo "jq_i6=$(jq -c '{ "k_\(.n)": .b }' "$TMPD/one.json")"
echo "jq_i7=$(jq -r '."k_\(.n)"' "$TMPD/one.json")"

# 3. jq multi-field streaming pruning (ObjProj, SelectField, StrInterp) with duplicate keys, nested skips, and invalid JSON detection
printf '{"skip":[1,{"z":2}],"lvl":"ERR","req":"r1","ms":12.5,"req":"r1b"}\n{"skip":99,"lvl":"OK","req":"r2","ms":3.25}\n{"lvl":"ERR","ms":7.5}\n' > "$TMPD/nd.ndjson"
echo "jq_p1=$(jq -c '{req:.req,ms:.ms}' "$TMPD/nd.ndjson" | tr '\n' '|')"
echo "jq_p2=$(jq -c 'select(.lvl=="ERR") | {req:.req,ms:.ms}' "$TMPD/nd.ndjson" | tr '\n' '|')"
echo "jq_p3=$(jq -r 'select(.lvl=="ERR") | .req' "$TMPD/nd.ndjson" | tr '\n' ',')"
echo "jq_p4=$(jq -r 'select(.lvl=="ERR") | "\(.req)=\(.ms)"' "$TMPD/nd.ndjson" | tr '\n' ',')"
printf '{"lvl":"ERR","req":"ok","broken":[1,}\n' | jq -c 'select(.lvl=="ERR") | {req:.req}' 2>/dev/null; echo "jq_p_bad=$?"
"##,
        ],
        0,
        concat!(
            "kw_if=ok\n",
            "kw_for=ab\n",
            "kw_case=ok\n",
            "p_brace=bar p_bare=bar p_len=3\n",
            "p_pos=TEN\n",
            "jq_i1=us:42\n",
            "jq_i2=\"us-true\"\n",
            "jq_i3=50\n",
            "jq_i4=1-3,1-4,2-3,2-4,\n",
            "jq_i5=outer:inner:ok\n",
            "jq_i6={\"k_2\":42}\n",
            "jq_i7=found\n",
            "jq_p1={\"req\":\"r1b\",\"ms\":12.5}|{\"req\":\"r2\",\"ms\":3.25}|{\"req\":null,\"ms\":7.5}|\n",
            "jq_p2={\"req\":\"r1b\",\"ms\":12.5}|{\"req\":null,\"ms\":7.5}|\n",
            "jq_p3=r1b,null,\n",
            "jq_p4=r1b=12.5,null=7.5,\n",
            "jq_p_bad=5\n",
        ),
    );
}

#[test]
fn v118_goal_r6_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. jq if / then / elif / else / end (including optional else and generator condition)
echo "jq_if1=$(printf -- '-3\n0\n4\n' | jq -r 'if . < 0 then "neg" elif . == 0 then "zero" else "pos" end' | tr '\n' ',')"
echo "jq_if2=$(printf '2\n8\n' | jq 'if . > 5 then . * 10 end' | tr '\n' ',')"
echo "jq_if3=$(printf 'null\n' | jq -r 'if (true, false) then "T" else "F" end' | tr '\n' ',')"
echo "jq_if4=$(printf '{"ok":true,"a":10,"b":20}\n{"ok":false,"a":10,"b":20}\n' | jq 'if .ok then .a else .b end | . + 1' | tr '\n' ',')"

# 2. jq tostring across all JSON value types
echo "jq_ts=$(printf '[1,"hi",true,null,[1,2],{"a":1}]\n' | jq -r '.[] | tostring' | tr '\n' '|')"

# 3. jq array and string slicing .[a:b], .[:b], .[a:], negative indices, UTF-8, null, and ?
echo "jq_sl1=$(printf '[10,20,30,40,50]\n' | jq -c '.[1:3], .[:2], .[3:], .[-2:], .[4:2], .[null:2], .[3:null]' | tr '\n' '|')"
echo "jq_sl2=$(printf '"a中b文c"\n' | jq -r '.[1:3], .[-2:]' | tr '\n' ',')"
echo "jq_sl3=$(printf 'null\n' | jq '.[1:3]')"
printf '42\n' | jq '.[1:2]?' ; echo "jq_sl_opt=$?"
printf '42\n' | jq '.[1:2]' 2>/dev/null; echo "jq_sl_err=$?"

# 4. jq early-reject equality streaming filter edge cases (rewind on dup key, missing key, escaped val, invalid JSON)
cat > "$TMPD/eq.ndjson" <<'EOF'
{"lvl":"OK","req":"skip1","ms":1.5}
{"lvl":"ERR","req":"hit1","ms":2.5}
{"lvl":"OK","req":"dup_flip_on","lvl":"ERR","ms":3.5}
{"lvl":"ERR","req":"dup_flip_off","lvl":"OK","ms":4.5}
{"lvl":"E\u0052R","req":"esc_hit","ms":5.5}
{"req":"missing_lvl","ms":6.5}
EOF
echo "jq_eq1=$(jq -r 'select(.lvl=="ERR") | .req' "$TMPD/eq.ndjson" | tr '\n' ',')"
echo "jq_eq2=$(jq -c 'select(.lvl=="ERR") | {req:.req,ms:.ms}' "$TMPD/eq.ndjson" | tr '\n' '|')"
echo "jq_eq3=$(jq -r 'select(.lvl==null) | .req' "$TMPD/eq.ndjson")"
echo "jq_eq4=$(jq -r 'select(.lvl=="ERR") | "\(.lvl):\(.req)"' "$TMPD/eq.ndjson" | tr '\n' ',')"
printf '{"lvl":"OK","bad":[1,}\n' | jq -r 'select(.lvl=="ERR") | .req' 2>/dev/null; echo "jq_eq_bad=$?"
"##,
        ],
        0,
        concat!(
            "jq_if1=neg,zero,pos,\n",
            "jq_if2=2,80,\n",
            "jq_if3=T,F,\n",
            "jq_if4=11,21,\n",
            "jq_ts=1|hi|true|null|[1,2]|{\"a\":1}|\n",
            "jq_sl1=[20,30]|[10,20]|[40,50]|[40,50]|[]|[10,20]|[40,50]|\n",
            "jq_sl2=中b,文c,\n",
            "jq_sl3=null\n",
            "jq_sl_opt=0\n",
            "jq_sl_err=5\n",
            "jq_eq1=hit1,dup_flip_on,esc_hit,\n",
            "jq_eq2={\"req\":\"hit1\",\"ms\":2.5}|{\"req\":\"dup_flip_on\",\"ms\":3.5}|{\"req\":\"esc_hit\",\"ms\":5.5}|\n",
            "jq_eq3=missing_lvl\n",
            "jq_eq4=ERR:hit1,ERR:dup_flip_on,ERR:esc_hit,\n",
            "jq_eq_bad=5\n",
        ),
    );
}

#[test]
fn v118_goal_r7_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. sed: t/T substitution-flag lifecycle across N, n, D, b, and non-branching T
echo "sed_t1=$(printf 'a\nb\nc\n' | sed 's/a/A/; N; t hit; s/$/_NO/; b; :hit; s/$/_YES/' | tr '\n' '|')"
echo "sed_t2=$(printf 'a\nb\n'    | sed 's/a/A/; n; t hit; s/$/_NO/; b; :hit; s/$/_YES/' | tr '\n' '|')"
echo "sed_t3=$(printf 'a\nb\n'    | sed '1{N; s/a/A/; D}; t hit; s/$/_NO/; b; :hit; s/$/_YES/' | tr '\n' '|')"
echo "sed_t4=$(printf 'a\n'       | sed 's/a/A/; b next; :next; t hit; s/$/_NO/; b; :hit; s/$/_YES/')"
echo "sed_t5=$(printf 'a\n'       | sed 's/a/A/; T nope; t hit; s/$/_NO/; b; :hit; s/$/_YES/; b; :nope; s/$/_NOPE/')"

# 2. sed: filename args extend to EOL (allowing ';' and '}') & eager open/truncate of w/W/s///w
(
  cd "$TMPD"
  printf 'hi\n' > 'f;g'
  echo "sed_fn1=$(printf '1\n' | sed '1r f;g' | tr '\n' '|')"
  echo "sed_fn2=$(printf 'a\n' | sed 's/a/A/w o;g')"
  echo "sed_fn3=$(cat 'o;g')"
  printf 'aaa\n' | sed 's/zzz/ZZZ/w eager1.txt' >/dev/null
  printf '' | sed 'w eager2.txt' >/dev/null
  test -f eager1.txt && test -f eager2.txt && echo "sed_eager=ok"
)

# 3. sed: Q suppresses pending appends; N at EOF flushes appends after pattern space
echo "sed_q1=$(printf '1\n2\n3\n' | sed '2{a\PEND
Q}' | tr '\n' '|')"
echo "sed_q2=$(printf '1\n2\n3\n' | sed '3{a\PEND
N}' | tr '\n' '|')"
echo "sed_q3=$(printf '1\n2\n3\n' | sed '2{a\PEND
q}' | tr '\n' '|')"

# 4. bash/awk/seq: printf %#.0e / %#.0E / %#.1g / %#.1G alternate-form decimal point
echo "pf_alt1=$(printf '[%#.0e][%#.0E][%#.0e][%#.1g][%#.1G][%#.1g]' 1.5 1.5 0 5 5 1e5)"
echo "pf_alt2=$(awk 'BEGIN { printf "[%#.0e][%#.0E][%#.0e][%#.1g][%#.1G][%#.1g]", 1.5, 1.5, 0, 5, 5, 1e5 }')"
echo "pf_alt3=$(seq -f '[%#.0e]' 1 2 | tr '\n' ',')"

# 5. bash: empty case clause returns 0 without clobbering $? for ;& fallthrough
false; case x in x) ;; esac; echo "case1=$?"
case x in x) (exit 7) ;& y) ;; esac; echo "case2=$?"
case x in x) (exit 7) ;;& x) ;; esac; echo "case3=$?"
false; case x in x) ;& y) echo "case4=$?" ;; esac

# 6. bash: ${r:=x} and ${r=x} on readonly variable abort with status 2
readonly ro_empty=
readonly ro_unset
(echo "${ro_empty:=x}"; echo AFTER) 2>/dev/null; echo "ro1=$?"
(echo "${ro_unset=x}"; echo AFTER) 2>/dev/null; echo "ro2=$?"
(if echo "${ro_empty:=x}"; then echo T; else echo F; fi; echo AFTER) 2>/dev/null; echo "ro3=$?"

# 7. awk: printf negative '*' prec, missing args rc=2, %c empty/uninit -> NUL, %5%, %F/%E/%G INF/NAN, IGNORECASE single-char FS/split
echo "awk_p1=$(awk 'BEGIN { printf "[%.*s][%.*f][%.*g]", -3, "abcdef", -3, 1.5, -3, 1.5 }')"
awk 'BEGIN { printf "[%s][%d]\n", "only" }' 2>/dev/null; echo "awk_m1=$?"
awk 'BEGIN { printf "%*s\n", 5 }' 2>/dev/null; echo "awk_m2=$?"
awk 'BEGIN { printf "%s %d\n", "only" }' 2>/dev/null; echo "awk_m3=$?"
awk 'BEGIN { s = sprintf("%s %d", "only"); print s }' 2>/dev/null; echo "awk_m4=$?"
echo "awk_c=$(awk 'BEGIN { printf "u=%d e=%d", length(sprintf("%c", u)), length(sprintf("%c", "")) }')"
echo "awk_pct=$(awk 'BEGIN { printf "[%5%][%%]" }')"
echo "awk_inf=$(awk 'BEGIN { inf = 1e309; printf "[%F][%E][%G][%f][%F]", inf, inf, inf, -inf, -inf }')"
echo "awk_ic1=$(printf 'aXbxc\n' | awk 'BEGIN { IGNORECASE=1; FS="x" } { print NF, $1, $2 }')"
echo "awk_ic2=$(awk 'BEGIN { IGNORECASE=1; print split("aXbxc", a, "x"), split("aXbxc", b, /x/), split("aXbxc", c, "[x]") }')"

# 8. grep: --label=LABEL / --label LABEL and -L -m 0
echo "grep_lbl1=$(printf 'hello\n' | grep -H --label=MYSTDIN 'hello')"
echo "grep_lbl2=$(printf 'hello\n' | grep -H --label MY2 'hello')"
printf 'foo\n' > "$TMPD/g1.txt"
g_out=$(cd "$TMPD" && grep -L -m 0 'foo' g1.txt); g_rc=$?
echo "grep_Lm1=${g_out}:${g_rc}"
g_out2=$(printf 'foo\n' | grep -L -m 0 --label=STDIN_L 'foo'); g_rc2=$?
echo "grep_Lm2=${g_out2}:${g_rc2}"

# 9. jq -c streaming patch_top_object edge cases (canonical raw slices, dup keys, escaped keys/vals, floats, //=, arith err)
cat > "$TMPD/patch.ndjson" <<'EOF'
{}
{"a":1,"b":2,"a":3,"c":4}
{"a\nb":1,"c":2}
{"z":-0,"f1":1.0,"f2":0.00005,"f3":0.0005,"arr":[1,"x",true,false,null,[],{}],"c":1}
{"a":null,"b":false,"c":0,"d":"ok"}
{"a":10,"b":20,"msg":"你好"}
EOF
echo "jq_p1=$(jq -c '.c += 1 | .k = "v"' "$TMPD/patch.ndjson" | tr '\n' '|')"
echo "jq_p2=$(printf '{"a":null,"b":false,"c":0}\n' | jq -c '.a //= 1 | .b //= 2 | .c //= 3 | .d //= 4')"
echo "jq_p3=$(printf '{"a":10,"b":20}\n' | jq -c '.b = .a | .a = 99')"
printf '{"a":1}\n{"a":"bad"}\n{"a":2}\n' | jq -c '.a += 1' 2>/dev/null | tr '\n' '|'; echo "err_rc=${PIPESTATUS[1]}"

# 10. join & cut R7 fast-path edge cases (1-to-1, dup groups, -i, --header, -o auto, -z, -f1/2/1,3,5)
printf 'a 1 2\nb 3\nb 4\nd 5\n' > "$TMPD/ja"
printf 'a x\nb y\nb z\nc w' > "$TMPD/jb"
echo "jn1=$(join "$TMPD/ja" "$TMPD/jb" | tr '\n' '|')"
echo "jn2=$(join -a 1 -a 2 -e EMPTY -o auto "$TMPD/ja" "$TMPD/jb" | tr '\n' '|')"
printf 'A,1,2\nb,3\nc\n' > "$TMPD/jc1"
printf 'a,x,y\nB,z\nc,w\n' > "$TMPD/jc2"
echo "jn3=$(join -t, -i "$TMPD/jc1" "$TMPD/jc2" | tr '\n' '|')"
printf 'a,b,c,d,e\nonlyone\n,x,,y,\n' > "$TMPD/cut1"
echo "ct1=$(cut -d, -f2 "$TMPD/cut1" | tr '\n' '|')"
echo "ct2=$(cut -d, -s -f1,3,5 "$TMPD/cut1" | tr '\n' '|')"
echo "ct3=$(cut -d, --output-delimiter='|' -f1,3,5 "$TMPD/cut1" | tr '\n' ';')"
"##,
        ],
        0,
        concat!(
            "sed_t1=A|b_NO|c|\n",
            "sed_t2=A|b_NO|\n",
            "sed_t3=b_YES|\n",
            "sed_t4=A_YES\n",
            "sed_t5=A_NO\n",
            "sed_fn1=1|hi|\n",
            "sed_fn2=A\n",
            "sed_fn3=A\n",
            "sed_eager=ok\n",
            "sed_q1=1|\n",
            "sed_q2=1|2|3|PEND|\n",
            "sed_q3=1|2|PEND|\n",
            "pf_alt1=[2.e+00][2.E+00][0.e+00][5.][5.][1.e+05]\n",
            "pf_alt2=[2.e+00][2.E+00][0.e+00][5.][5.][1.e+05]\n",
            "pf_alt3=[1.e+00],[2.e+00],\n",
            "case1=0\n",
            "case2=0\n",
            "case3=0\n",
            "case4=1\n",
            "ro1=2\n",
            "ro2=2\n",
            "ro3=2\n",
            "awk_p1=[abcdef][1.500000][1.5]\n",
            "awk_m1=2\n",
            "awk_m2=2\n",
            "awk_m3=2\n",
            "awk_m4=2\n",
            "awk_c=u=1 e=1\n",
            "awk_pct=[%][%]\n",
            "awk_inf=[INF][INF][INF][-inf][-INF]\n",
            "awk_ic1=2 aXb c\n",
            "awk_ic2=2 2 3\n",
            "grep_lbl1=MYSTDIN:hello\n",
            "grep_lbl2=MY2:hello\n",
            "grep_Lm1=g1.txt:1\n",
            "grep_Lm2=STDIN_L:1\n",
            "jq_p1={\"c\":1,\"k\":\"v\"}|{\"a\":3,\"b\":2,\"c\":5,\"k\":\"v\"}|{\"a\\nb\":1,\"c\":3,\"k\":\"v\"}|{\"z\":-0,\"f1\":1.0,\"f2\":5e-05,\"f3\":0.0005,\"arr\":[1,\"x\",true,false,null,[],{}],\"c\":2,\"k\":\"v\"}|{\"a\":null,\"b\":false,\"c\":1,\"d\":\"ok\",\"k\":\"v\"}|{\"a\":10,\"b\":20,\"msg\":\"你好\",\"c\":1,\"k\":\"v\"}|\n",
            "jq_p2={\"a\":1,\"b\":2,\"c\":0,\"d\":4}\n",
            "jq_p3={\"a\":99,\"b\":10}\n",
            "{\"a\":2}|{\"a\":3}|err_rc=0\n",
            "jn1=a 1 2 x|b 3 y|b 3 z|b 4 y|b 4 z|\n",
            "jn2=a 1 2 x|b 3 EMPTY y|b 3 EMPTY z|b 4 EMPTY y|b 4 EMPTY z|c EMPTY EMPTY w|d 5 EMPTY EMPTY|\n",
            "jn3=A,1,2,x,y|b,3,z|c,w|\n",
            "ct1=b|onlyone|x|\n",
            "ct2=a,c,e|,,|\n",
            "ct3=a|c|e;onlyone;||;\n",
        ),
    );
}

#[test]
fn v118_goal_r8_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT

# 1. P0: declare -p escapes \, ", $, ` in indexed and associative array values (no command injection on eval)
a=('$HOME' 'a\b' '`echo PWN`')
s=$(declare -p a)
eval "${s/ a=/ b=}"
echo "dp_arr=$(printf '[%s]' "${b[@]}")"
declare -A m=([k1]='$HOME' [k2]='`echo PWN`' [k3]='x\y')
s2=$(declare -p m)
eval "${s2/ m=/ m2=}"
echo "dp_assoc=[${m2[k1]}][${m2[k2]}][${m2[k3]}]"

# 2. xargs clustered short options & -d octal/hex escapes
echo "xa1=$(printf 'a\0b\0' | xargs -0rn1 echo | tr '\n' ',')"
echo "xa2=$(printf '' | xargs -0r echo NEVER)"
echo "xa3=$(printf 'a:b:c' | xargs -d '\072' -n1 printf '[%s]')"
echo "xa4=$(printf 'a:b:c' | xargs -d '\x3a' -n1 printf '[%s]')"

# 3. sort -k leading blanks, per-endpoint b, invalid -k1.0/-k1., -h SI unit rank, -g hex floats
echo "sk1=$(printf 'a  1\na 0\n' | sort -s -k2,2.2 | tr '\n' '|')"
echo "sk2=$(printf 'a   2\na  10\n' | sort -k2b,2.2 | tr '\n' '|')"
echo "sk3=$(printf 'a:  1\na:  0\n' | sort -t: -s -k2,2.1b | tr '\n' '|')"
printf 'a\n' | sort -k1.0 2>/dev/null; echo "sk_e1=$?"
printf 'a\n' | sort -k1. 2>/dev/null; echo "sk_e2=$?"
echo "sh1=$(printf '99999\n1K\n0K\n0\n-99999\n-1K\n-2K\n1E\n1Z\n1Y\n' | sort -h -s | tr '\n' ',')"
echo "sg1=$(printf '0x1.8p3\n10\n0x1.0p4\n-0x1p2\n' | sort -g | tr '\n' ',')"

# 4. declare -a/-A conversion rejection, declare -nr / +n, set -, test 4-arg ( ! X )
declare -a ca=(1 2); declare -A ca 2>/dev/null; echo "cv1=$?:${ca[0]}"
declare -A cm=([k]=v); declare -a cm 2>/dev/null; echo "cv2=$?:${cm[k]}"
nx=1; declare -nr nr=nx; declare -n nr=ny 2>/dev/null; echo "nr1=$?:$nr"
nx=1; declare -n nr2=nx; declare +n nr2; nr2_before=$nr2; nr2=2; echo "nr2=${nr2_before}:${nr2}:${nx}"
set -- p q r; set -; echo "setd=$#:$*"
test '(' ! -n ')'; r1=$?; test '(' ! -f ')'; r2=$?; test '(' ! -a ')'; r3=$?; echo "t4=$r1:$r2:$r3"

# 5. Builtins -- handling & exit/return extra args & printf %(...)T TZ & arith ?: precedence
gf() { local OPTIND=1 o; while getopts -- ':a:b' o; do printf '%s:%s|' "$o" "$OPTARG"; done; }; echo "go=$(gf -b -a hi)"
set -- a b c; shift -- 2; echo "shf=$#:$1"
(exit -- 7); echo "ex1=$?"
(exit 5 extra 2>/dev/null; echo AFTER); echo "ex2=$?"
rf() { return -- 7; }; rf; echo "rt1=$?"
(rf2() { return 5 extra 2>/dev/null; echo IN; }; rf2; echo OUT); echo "rt2=$?"
echo "cnt=$(for i in 1 2 3; do [ $i = 2 ] && continue -- 1; echo $i; done | tr '\n' ',')"
printf 'echo src:$1\n' > "$TMPD/s.sh"; echo "src=$(source -- "$TMPD/s.sh" ok)"
let -- lx=2+3; echo "let=$lx"
echo "tz=$(TZ=UTC-8 printf '%(%H:%M)T' 0)|$(TZ=UTC+5 printf '%(%H:%M)T' 0)"
a=0; b=0; (echo $(( 0 ? a=1 : b=2 ))) 2>/dev/null; echo "tern=$?"

# 6. split -n last-chunk remainder & fold -b -s tab break
(
  cd "$TMPD"
  printf '1234567890' > f1; split -n 3 f1 p_
  echo "sp1=$(for x in p_*; do printf '%s:%s|' "$x" "$(cat $x)"; done)"
  printf 'a\nb\nc\nd\ne\n' > f2; split -n l/3 f2 q_
  echo "sp2=$(for x in q_*; do printf '%s:%s|' "$x" "$(tr '\n' '/' < $x)"; done)"
)
echo "fld=$(printf 'ab\tcd ef\n' | fold -b -s -w 5 | tr '\t\n' 'T|')"

# 7. sed ChunkTwoClassDelimCap & MultiChunkStep::TwoClassDelimCap
printf 'a_b_c_d\nfoo_123 bar_456\n12-34-56\n' > "$TMPD/s2.txt"
echo "s2a=$(sed -E 's/([a-z]+)_([a-z]+)/\1:\2/g' "$TMPD/s2.txt" | tr '\n' '|')"
echo "s2b=$(sed -E 's/([a-z]+)_([0-9]+)/\1=\2/g; s/([0-9]+)-([0-9]+)/\1+\2/g' "$TMPD/s2.txt" | tr '\n' '|')"

# 8. jq .., type filters, as $var, reduce, @csv/@tsv/@sh/@uri/@html/@base64/@base64d & slurp field pruning
echo "jq_rec=$(jq -c '[.. | numbers], [.. | strings]' <<< '{"a":1,"b":[2,{"c":3,"d":"x"},true,null]}' | tr '\n' '|')"
echo "jq_as=$(jq -c '1 as $x | (2 as $x | $x), $x' <<< 'null' | tr '\n' ',')"
echo "jq_red=$(jq -c 'reduce .[] as $x ({}; .[$x] += 1)' <<< '["a","b","a","c","a"]')"
echo "jq_csv=$(jq -r '@csv' <<< '[1,"a\"b",null,true,"hi,there"]')"
echo "jq_sh=$(jq -r '@sh' <<< '["a b","it'\''s",42,null]')"
echo "jq_uri=$(jq -r '@uri' <<< '"a b?c=1"')"
echo "jq_b64=$(jq -r '@base64 | @base64d' <<< '"hello 世界"')"
printf '{"a":1,"b":2,"a":9,"z":99}\n{"a":3,"b":4,"z":88}\n' > "$TMPD/sl.ndjson"
echo "jq_sl1=$(jq -sc 'map(.a) | add' "$TMPD/sl.ndjson")"
echo "jq_sl2=$(jq -sc 'map(select(.a < 5))' "$TMPD/sl.ndjson")"
echo "jq_sl3=$(jq -sc 'group_by(.b) | map({b:.[0].b, n:length})' "$TMPD/sl.ndjson")"
"##,
        ],
        0,
        concat!(
            "dp_arr=[$HOME][a\\b][`echo PWN`]\n",
            "dp_assoc=[$HOME][`echo PWN`][x\\y]\n",
            "xa1=a,b,\n",
            "xa2=\n",
            "xa3=[a][b][c]\n",
            "xa4=[a][b][c]\n",
            "sk1=a  1|a 0|\n",
            "sk2=a   2|a  10|\n",
            "sk3=a:  0|a:  1|\n",
            "sk_e1=2\n",
            "sk_e2=2\n",
            "sh1=-2K,-1K,-99999,0K,0,99999,1K,1E,1Z,1Y,\n",
            "sg1=-0x1p2,10,0x1.8p3,0x1.0p4,\n",
            "cv1=1:1\n",
            "cv2=1:v\n",
            "nr1=1:1\n",
            "nr2=nx:2:1\n",
            "setd=3:p q r\n",
            "t4=1:1:1\n",
            "go=b:|a:hi|\n",
            "shf=1:c\n",
            "ex1=7\n",
            "ex2=1\n",
            "rt1=7\n",
            "rt2=1\n",
            "cnt=1,3,\n",
            "src=src:ok\n",
            "let=5\n",
            "tz=08:00|19:00\n",
            "tern=1\n",
            "sp1=p_aa:123|p_ab:456|p_ac:7890|\n",
            "sp2=q_aa:a/b/|q_ab:c/|q_ac:d/e/|\n",
            "fld=abT|cd ef|\n",
            "s2a=a:b_c:d|foo_123 bar_456|12-34-56|\n",
            "s2b=a_b_c_d|foo=123 bar=456|12+34-56|\n",
            "jq_rec=[1,2,3]|[\"x\"]|\n",
            "jq_as=2,1,\n",
            "jq_red={\"a\":3,\"b\":1,\"c\":1}\n",
            "jq_csv=1,\"a\"\"b\",,true,\"hi,there\"\n",
            "jq_sh='a b' 'it'\\''s' 42 null\n",
            "jq_uri=a%20b%3Fc%3D1\n",
            "jq_b64=hello 世界\n",
            "jq_sl1=12\n",
            "jq_sl2=[{\"a\":3,\"b\":4,\"z\":88}]\n",
            "jq_sl3=[{\"b\":2,\"n\":1},{\"b\":4,\"n\":1}]\n",
        ),
    );
}

#[test]
fn v118_goal_r9_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT
export LC_ALL=C LANG=C TZ=UTC

# 1. Wave 9 remaining 4: xargs -L/-E, xargs -I (default & -0), find -printf width/flags/prec, split -x/-t, tail +N, uniq -N/+N
echo "w9_xL=$(printf 'a \nb\nc\nEND\nd\n' | xargs -L 1 -E END echo | tr '\n' '|')"
echo "w9_xI=$(printf 'a  b\n"c d"\n' | xargs -I{} printf '[%s]' {})"
echo "w9_xI0=$(printf 'a\0\0b\0' | xargs -0 -I{} printf '[%s]' {})"
mkdir -p "$TMPD/fp" && printf 'hello' > "$TMPD/fp/f"
echo "w9_fp=$(find "$TMPD/fp" -name f -printf '|%5s|%-5s|%05s|%4d|%.2f|')"
mkdir -p "$TMPD/sp" && printf 'a:b:c:' | (cd "$TMPD/sp" && split -t: -l 1 -x - p_ && head -n 5 p_* | grep -v '^$' | tr '\n' '|')
echo
echo "w9_tp=$(printf '1\n2\n3\n4\n' | tail +3 | tr '\n' ',')"
echo "w9_uN=$(printf 'a 1\nb 1\nc 2\n' | uniq -1 | tr '\n' '|')"

# 2. Wave 10 shell grammar/expansion/traps (#1-#6, #8, #14-#16)
x=hi; x1=ONE; x2=TWO
echo "w10_01=$($x{1,2} 2>/dev/null; echo $x{1,2} ${x}{1,2})"
f_err() { trap 'return 5' ERR; false; echo AFTER; }
f_err; echo "w10_02a=$?"
out02b=""
for i in 1 2 3; do trap 'break' DEBUG; out02b+="$i,"; done; trap - DEBUG
echo "w10_02b=${out02b}done"
(trap 'true; exit' EXIT; exit 5); r03a=$?
(trap 'false; exit' EXIT; exit 7); r03b=$?
echo "w10_03=${r03a}:${r03b}"
a=([3]=foo); declare -A m=([x]=y)
echo "w10_04=<${!a[0]}><${!a[0]:-DEF}><${!m[missing]}>"
(shopt -s nullglob failglob; echo "$TMPD"/*.nope) 2>/dev/null; echo "w10_05=$?"
(HOME=/h; mkdir -p "$TMPD/td"; cd "$TMPD/td"; unset ua; s=/h/foo; echo "w10_06=$(basename ~+)" ${ua:-~} ${ua:=~/x} "${s#~}" ${s/~/_})
sE='\cA\"\?\101'
echo "w10_08=$(printf '%s' "${sE@E}" | od -An -tx1 | tr -s ' ')"
sP='\a\e\n\r\\\$'
echo "w10_14=$(printf '%s' "${sP@P}" | od -An -tx1 | tr -s ' ')"
out15=$( (shopt -s extdebug; trap 'false' DEBUG; echo SKIPPED; trap - DEBUG; echo AFTER) )
echo "w10_15=<$out15>"
declare -A empty_m=()
echo "w10_16=$(declare -p empty_m)"

# 3. Wave 10 find (#9-#12, #17)
mkdir -p "$TMPD/fd/s1" "$TMPD/fd/s2"
touch "$TMPD/fd/s1/a" "$TMPD/fd/s1/b" "$TMPD/fd/s2/c"
echo "w10_09a=$(find "$TMPD/fd" -type f -execdir sh -c 'echo "$(basename "$PWD"):$#"' _ {} + | sort | tr '\n' '|')"
find "$TMPD/fd" -type f -execdir sh -c 'exit 1' {} +; echo "w10_09b=$?"
echo "w10_10=$(cd "$TMPD/fd" && find -- s2 -type f)"
echo "w10_11=$(cd "$TMPD/fd/s1" && find . -name a -print , -name b -print | sort | tr '\n' '|')"
mkdir -p "$TMPD/fr" && touch "$TMPD/fr/aa" "$TMPD/fr/a{2}"
echo "w10_12=$(cd "$TMPD/fr" && find . -regex '.*/a\{2\}')"
find "$TMPD/fr" -type f -exec echo {} {} + 2>/dev/null; echo "w10_17=$?"

# 4. Wave 10 diff (#13, #18, #19, #24b)
mkdir -p "$TMPD/d1" "$TMPD/d2"
echo 1 > "$TMPD/d1/a.tmp"; echo 2 > "$TMPD/d2/a.tmp"
printf '1\n2\n3\n4\n5\n' > "$TMPD/d1/f"; printf '1\n2\nX\n4\n5\n' > "$TMPD/d2/f"
echo "w10_13a=$(cd "$TMPD" && diff -rqx'*.tmp' d1 d2)"
echo "w10_13b=$(cd "$TMPD" && diff -rU1 -x'*.tmp' d1 d2 | tail -n +4 | tr '\n' '|')"
printf 'a\nb' > "$TMPD/e1"; printf 'a\nc' > "$TMPD/e2"
diff -e "$TMPD/e1" "$TMPD/e2" >/dev/null 2>&1; echo "w10_18=$?"
mkdir -p "$TMPD/s1" "$TMPD/s2"
echo 1 > "$TMPD/s1/a"; echo 2 > "$TMPD/s2/a"; echo 1 > "$TMPD/s1/b"; echo 2 > "$TMPD/s2/b"
echo "w10_19=$(cd "$TMPD" && diff -rq -S b s1 s2)"
printf '1\n2\n3\n4\n5\n6\n7\n' > "$TMPD/u1"; printf '1\n2\n3\n4\n5\nX\n7\n' > "$TMPD/u2"
echo "w10_24b=$(diff -u -U 1 "$TMPD/u1" "$TMPD/u2" | sed -n '3p')"

# 5. Wave 10 date, cp, nl, ls (#20-#24a)
echo "w10_20=$(date -u -d '@0' '+%^a|%^A|%^b|%^B|%#p|%q')"
echo "w10_21=$(date -u -d 'Mon, 01 Jan 2024 12:34:56 +0000' '+%F %T')|$(date -u -d 'Jan 15 2024' '+%F')|$(date -u -d '06/15/2024' '+%F')|$(date -u -d '20240615' '+%F')"
echo old > "$TMPD/dst"; echo new > "$TMPD/src"; cp -b "$TMPD/src" "$TMPD/dst"
echo new2 > "$TMPD/src"; cp --backup=numbered "$TMPD/src" "$TMPD/dst"
echo "w10_22=$(cat "$TMPD/dst")|$(cat "$TMPD/dst~")|$(cat "$TMPD/dst.~1~")"
printf 'a\nb\n' | nl -ba -v 5 -i -2 2>/dev/null; echo "w10_23=$?"
mkdir -p "$TMPD/lb" && touch "$TMPD/lb/a b" "$TMPD/lb/c"
echo "w10_24a=$(ls -b "$TMPD/lb" | tr '\n' '|')"

# 6. Round 9 perf fast paths: jq reduce (slurp pruning + scalar/obj/select + dup keys) & awk gsub/sub chunked fast path
printf '{"svc":"a","ms":10,"lvl":"INFO","ms":20}\n{"svc":"b","ms":5,"lvl":"ERROR"}\n{"svc":"a","ms":7,"lvl":"ERROR"}\n' > "$TMPD/r9.ndjson"
echo "jq_r1=$(jq -sc 'reduce .[] as $x ({}; .[$x.svc] += 1)' "$TMPD/r9.ndjson")"
echo "jq_r2=$(jq -sc 'reduce .[] as $x (0; . + $x.ms)' "$TMPD/r9.ndjson")"
echo "jq_r3=$(jq -sc 'reduce .[] as $x ({}; .[$x.svc] += $x.ms)' "$TMPD/r9.ndjson")"
echo "jq_r4=$(jq -sc 'reduce (.[] | select(.lvl=="ERROR")) as $x (0; . + $x.ms)' "$TMPD/r9.ndjson")"
printf 'foo12bar foo34\nnohit\nfoo56' > "$TMPD/ag.txt"
echo "awk_g1=$(awk '{gsub(/foo/, "BAR"); print}' "$TMPD/ag.txt" | tr '\n' '|')"
echo "awk_g2=$(awk '{gsub(/foo/, "[&]"); print}' "$TMPD/ag.txt" | tr '\n' '|')"
echo "awk_g3=$(awk '{gsub(/[0-9]+/, "N"); print}' "$TMPD/ag.txt" | tr '\n' '|')"
echo "awk_s1=$(awk '{sub(/foo/, "BAR"); print}' "$TMPD/ag.txt" | tr '\n' '|')"
echo "awk_s2=$(awk '{sub(/[0-9]+/, "N"); print}' "$TMPD/ag.txt" | tr '\n' '|')"
"##,
        ],
        0,
        concat!(
            "w9_xL=a b|c|\n",
            "w9_xI=[a  b][c d]\n",
            "w9_xI0=[a][][b]\n",
            "w9_fp=|    5|5    |00005|   1|f|\n",
            "==> p_00 <==|a:|==> p_01 <==|b:|==> p_02 <==|c:|\n",
            "w9_tp=3,4,\n",
            "w9_uN=a 1|c 2|\n",
            "w10_01=ONE TWO hi1 hi2\n",
            "w10_02a=5\n",
            "w10_02b=1,done\n",
            "w10_03=5:7\n",
            "w10_04=<><DEF><>\n",
            "w10_05=1\n",
            "w10_06=td /h /h/x /foo _/foo\n",
            "w10_08= 01 22 3f 41\n",
            "w10_14= 07 1b 0a 0d 5c 24\n",
            "w10_15=<>\n",
            "w10_16=declare -A empty_m=()\n",
            "w10_09a=s1:2|s2:1|\n",
            "w10_09b=1\n",
            "w10_10=s2/c\n",
            "w10_11=./a|./b|\n",
            "w10_12=./a{2}\n",
            "w10_17=1\n",
            "w10_13a=Files d1/f and d2/f differ\n",
            "w10_13b=@@ -2,3 +2,3 @@| 2|-3|+X| 4|\n",
            "w10_18=2\n",
            "w10_19=Files s1/b and s2/b differ\n",
            "w10_24b=@@ -3,5 +3,5 @@\n",
            "w10_20=THU|THURSDAY|JAN|JANUARY|am|1\n",
            "w10_21=2024-01-01 12:34:56|2024-01-15|2024-06-15|2024-06-15\n",
            "w10_22=new2|old|new\n",
            "w10_23=1\n",
            "w10_24a=a\\ b|c|\n",
            "jq_r1={\"a\":2,\"b\":1}\n",
            "jq_r2=32\n",
            "jq_r3={\"a\":27,\"b\":5}\n",
            "jq_r4=12\n",
            "awk_g1=BAR12bar BAR34|nohit|BAR56|\n",
            "awk_g2=[foo]12bar [foo]34|nohit|[foo]56|\n",
            "awk_g3=fooNbar fooN|nohit|fooN|\n",
            "awk_s1=BAR12bar foo34|nohit|BAR56|\n",
            "awk_s2=fooNbar foo34|nohit|fooN|\n",
        ),
    );
}

#[test]
fn v118_goal_r10_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
set -o pipefail

# 1. Wave 10 #7: LC_ALL=C byte-level parameter length/substr/trim/replace vs UTF-8
(
  LC_ALL=C
  s=$'\xc3\xa9x'
  printf 'c_len=%s sub01=%s remp=%s rems=%s rep1=%s repall=%s\n' \
    "${#s}" \
    "$(printf '%s' "${s:0:1}" | od -An -tx1 | tr -s ' ')" \
    "$(printf '%s' "${s#?}" | od -An -tx1 | tr -s ' ')" \
    "$(printf '%s' "${s%?}" | od -An -tx1 | tr -s ' ')" \
    "$(printf '%s' "${s/?/Z}" | od -An -tx1 | tr -s ' ')" \
    "$(printf '%s' "${s//?/Z}" | od -An -tx1 | tr -s ' ')"
)
(
  LC_ALL=C.UTF-8
  s=$'\xc3\xa9x'
  printf 'u_len=%s remp=%s repall=%s\n' "${#s}" "${s#?}" "${s//?/Z}"
)

# 2. Wave 11 #1 (P0): posix_alts capture group index preservation in [[ =~ ]], sed -E, awk match()/gensub()
[[ "123" =~ ([a-z]+)|([0-9]+) ]]
echo "p0_sh1=${#BASH_REMATCH[@]}|${BASH_REMATCH[0]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}"
[[ "b-d" =~ ((a)|(b))-(c|(d)) ]]
echo "p0_sh2=${#BASH_REMATCH[@]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}|${BASH_REMATCH[3]}|${BASH_REMATCH[4]}|${BASH_REMATCH[5]}"
echo "p0_sed1=$(printf 'b a\n' | sed -E 's/(a)|(b)/[\1|\2]/g')"
echo "p0_sed2=$(printf 'b-d\n' | sed -E 's/((a)|(b))-(c|(d))/[1=\1 2=\2 3=\3 4=\4 5=\5]/')"
echo "p0_awk1=$(printf 'b\n' | awk '{m=match($0, /(a)|(b)/, a); print m, a[0], "[" a[1] "]", "[" a[2] "]", a[1,"start"], a[2,"start"]}')"
echo "p0_awk2=$(printf 'b a\n' | awk '{print gensub(/(a)|(b)/, "[\\1|\\2]", "g")}')"
echo "p0_awk3=$(printf 'b-d\n' | awk '{print gensub(/((a)|(b))-(c|(d))/, "[1=\\1 2=\\2 3=\\3 4=\\4 5=\\5]", "g")}')"

# 3. Wave 11 #2 & #18: read -- and missing option argument rc=2
read -- rx <<< "hello"; echo "r_dd1=$?:$rx"
read -r -- ry <<< 'a\nb'; echo "r_dd2=$?:$ry"
read -- <<< "hi"; echo "r_dd3=$?:$REPLY"
r_miss=""
for f in -d -a -n -N -u -p -t -i; do
  read $f </dev/null 2>/dev/null
  r_miss+="$f:$?,"
done
echo "r_miss=$r_miss"

# 4. Wave 11 #3: exec {a[0]}>file and {m[k]}>file
a=(); exec {a[0]}> fd_a; echo hi >&${a[0]}; exec {a[0]}>&-; echo "fd_a=$(cat fd_a)"
declare -A m; exec {m[k]}> fd_m; echo ok >&${m[k]}; exec {m[k]}>&-; echo "fd_m=$(cat fd_m)"

# 5. Wave 11 #4: set -u ${#arr[idx]} / ${#map[k]} vs unset/declared/scalar
echo "nu1=$( (set -u; a=(); echo ${#a[0]}) ) nu2=$( (set -u; a=(10 20); echo ${#a[5]}) ) nu3=$( (set -u; declare -A m=([a]=1); echo ${#m[miss]}) )"
(set -u; unset u; echo "${#u[0]}") 2>/dev/null; u1=$?
(set -u; declare -a da; echo "${#da[0]}") 2>/dev/null; u2=$?
(set -u; x=hi; echo "${#x[5]}") 2>/dev/null; u3=$?
echo "nu_err=$u1,$u2,$u3"

# 6. Wave 11 #5: shopt -s/-u extquote inside "${x:-$'...'}"
unset exq
shopt -s extquote
printf 'eq_on=[%s]\n' "${exq:-$'a\tb'}"
shopt -u extquote
printf 'eq_off=[%s]\n' "${exq:-$'a\tb'}"
shopt -s extquote

# 7. Wave 11 #6 & #7: printf %T "" and integer overflow rc=1
pt=$(TZ=UTC printf '%(%Y-%m-%d %H:%M:%S)T' "" 2>/dev/null); ptrc=$?
echo "pt=$pt|$ptrc"
p1=$(printf '%d' 99999999999999999999999 2>/dev/null); p1rc=$?
p2=$(printf '%u' 99999999999999999999999 2>/dev/null); p2rc=$?
echo "pov=$p1|$p1rc|$p2|$p2rc"

# 8. Wave 11 #8, #9, #21: awk BEGINFILE nextfile -> ENDFILE, unsigned %u/%x/%X/%o, string nl & ENDFILE nextfile
printf 'a\n' > af1; printf 'b\n' > af2
echo "bf1=$(awk 'BEGINFILE{printf "BF:%s|", FILENAME; if(FILENAME=="af1") nextfile} {printf "M:%s|", $0} ENDFILE{printf "EF:%s:%d|", FILENAME, FNR}' af1 af2)"
echo "bf2=$(awk 'BEGINFILE{printf "BF:%s:%s|", FILENAME, (ERRNO!=""?"E":"O"); if(ERRNO!="") nextfile} {printf "M:%s|", $0} ENDFILE{printf "EF:%s:%d|", FILENAME, FNR}' no_file_r10 af2)"
echo "au=$(awk 'BEGIN{printf "%u|%x|%o|%X|%#x", -1, -2, -2, -1, -1}')"
awk 'BEGIN{print "a
b"}' 2>/dev/null; anl=$?
awk 'ENDFILE{nextfile}' af1 2>/dev/null; aef=$?
awk 'END{nextfile}' af1 2>/dev/null; aend=$?
awk 'BEGIN{next}' af1 2>/dev/null; abeg=$?
echo "awk_err=$anl,$aef,$aend,$abeg"

# 9. Wave 11 #10, #11, #12, #20: sed \L\u / \U\l, range first~step / ~0, grep -Pw \K, sed y/// dup last-wins
echo "sc1=$(printf 'hELLO wORLD\n' | sed 's/\(.*\)/\L\u\1\E/')"
echo "sc2=$(printf 'hELLO wORLD\n' | sed 's/\(.*\)/\U\l\1\E/')"
echo "sc3=$(printf 'fOO-bAR\n' | sed -E 's/(.*)-(.*)/\L\u\1-\u\2\E/')"
echo "sc4=$(printf 'fOO=bAR\n' | sed -E 's/([a-zA-Z]+)=([a-zA-Z]+)/\L\u\1:\u\2\E/')"
echo "sr=$(printf '1\n2\n3\n4\n5\n' | sed -n '2,2~2p' | tr '\n' ',')|$(printf '1\nb\n3\n4\n5\n' | sed -n '/b/,2~2p' | tr '\n' ',')|$(printf '1\n2\n3\n4\n' | sed -n '2,~0p' | tr '\n' ',')"
echo "gpw=$(printf 'ab\nabc\nxab\n' | grep -Pw 'a\Kb')|$(printf 'ab\nabc\nxab\n' | grep -Pwo 'a\Kb')"
echo "syd=$(printf 'ab\n' | sed 'y/aba/123/')|$(printf 'αβ\n' | LC_ALL=C.UTF-8 sed 'y/αβα/123/')"

# 10. Wave 11 #19: closed stdout rc=1 on pwd, type, declare -p, dirs
cs=""
for cmd in "pwd" "type echo" "declare -p PATH" "dirs"; do
  eval "$cmd >&- 2>/dev/null"
  cs+="$cmd:$?,"
done
echo "cs=$cs"

# 11. Wave 11 #13-#17 + jq del() + streaming TopKeys/TopLen/DelFields/RowFmt/pruned_keys
echo "jq_div=$(FLASH_SH_JQ=builtin jq -nc '"ab" / ""')"
FLASH_SH_JQ=builtin jq -nc '" 42 " | tonumber' 2>/dev/null; jt1=$?
echo "jq_tn=$jt1|$(FLASH_SH_JQ=builtin jq -nc '"42" | tonumber')"
echo "jq_fe=$(FLASH_SH_JQ=builtin jq -nc '[{"Key":"A","name":"B","value":1}] | from_entries')"
echo "jq_neg=$(FLASH_SH_JQ=builtin jq -nc -- '--5')|$(FLASH_SH_JQ=builtin jq -nc '1 + - - 5')"
FLASH_SH_JQ=builtin jq -nr '"====" | @base64d' 2>/dev/null; jb1=$?
FLASH_SH_JQ=builtin jq -nr '"A===" | @base64d' 2>/dev/null; jb2=$?
FLASH_SH_JQ=builtin jq -nr '"YQ==YQ==" | @base64d' 2>/dev/null; jb3=$?
echo "jq_b64=$jb1,$jb2,$jb3|$(FLASH_SH_JQ=builtin jq -nr '"YQ==" | @base64d')"
printf '{"b":2,"a":1,"c":3,"s":"q\\"r"}\n{"a":1,"a":9,"b":0,"c":4,"s":"ok"}\n' > jdata.ndjson
echo "jq_k=$(FLASH_SH_JQ=builtin jq -c 'keys' jdata.ndjson | tr '\n' '|')"
echo "jq_ku=$(FLASH_SH_JQ=builtin jq -c 'keys_unsorted' jdata.ndjson | tr '\n' '|')"
echo "jq_len=$(FLASH_SH_JQ=builtin jq -c 'length' jdata.ndjson | tr '\n' '|')"
echo "jq_del=$(FLASH_SH_JQ=builtin jq -c 'del(.b, .c)' jdata.ndjson | tr '\n' '|')"
echo "jq_deln=$(FLASH_SH_JQ=builtin jq -nc '{"a":{"b":1,"d":2},"c":[10,20,30]} | del(.a.b, .c[1])')"
echo "jq_csv=$(FLASH_SH_JQ=builtin jq -r '[.a,.b,.s] | @csv' jdata.ndjson | tr '\n' '|')"
echo "jq_selcsv=$(FLASH_SH_JQ=builtin jq -r 'select(.c==4) | [.a,.s] | @csv' jdata.ndjson)"

# 12. Perf fast paths: awk chunk prefilter (NR/FNR/END $0/anchors/dup-suffix/no-nl/getline/FS++) + < <(cmd) owned pipe hand-off
printf 'a,1\nERROR,10\nb,2\nERROR,20\nc,3\n' > pf1
printf 'x,9\ny,8\n' > pf2
printf 'ERROR,30\nz,7' > pf3
echo "apf1=$(awk -F, '/ERROR/{s+=$2; printf "%s:%d:%d|", FILENAME, NR, FNR} END{printf "END:%d:%d:%s:%d", NR, FNR, FILENAME, s}' pf1 pf2 pf3)"
echo "apf2=$(awk -F, '/ERROR/{c++} END{print c, NR, NF, $0, length(RT)}' pf1)"
echo "apf3=$(printf 'ERROR_foo_ERROR\nERROR_only\nonly_ERROR\nERROR\n' | awk '/ERROR$/{printf "%d,", NR}')"
exec 3< <(printf 'L1\nL2\nL3\n')
read -r -u 3 first_l
rest_l=$(cat <&3 | tr '\n' ',')
exec 3<&-
echo "psub=$first_l|$rest_l"
"#,
        ],
        0,
        concat!(
            "c_len=3 sub01= c3 remp= a9 78 rems= c3 a9 rep1= 5a a9 78 repall= 5a 5a 5a\n",
            "u_len=2 remp=x repall=ZZ\n",
            "p0_sh1=3|123||123\n",
            "p0_sh2=6|b||b|d|d\n",
            "p0_sed1=[|b] [a|]\n",
            "p0_sed2=[1=b 2= 3=b 4=d 5=d]\n",
            "p0_awk1=1 b [] [b]  1\n",
            "p0_awk2=[|b] [a|]\n",
            "p0_awk3=[1=b 2= 3=b 4=d 5=d]\n",
            "r_dd1=0:hello\n",
            "r_dd2=0:a\\nb\n",
            "r_dd3=0:hi\n",
            "r_miss=-d:2,-a:2,-n:2,-N:2,-u:2,-p:2,-t:2,-i:2,\n",
            "fd_a=hi\n",
            "fd_m=ok\n",
            "nu1=0 nu2=0 nu3=0\n",
            "nu_err=1,1,1\n",
            "eq_on=[a\tb]\n",
            "eq_off=[$'a\\tb']\n",
            "pt=1970-01-01 00:00:00|1\n",
            "pov=9223372036854775807|1|18446744073709551615|1\n",
            "bf1=BF:af1|EF:af1:0|BF:af2|M:b|EF:af2:1|\n",
            "bf2=BF:no_file_r10:E|BF:af2:O|M:b|EF:af2:1|\n",
            "au=18446744073709551615|fffffffffffffffe|1777777777777777777776|FFFFFFFFFFFFFFFF|0xffffffffffffffff\n",
            "awk_err=1,1,1,1\n",
            "sc1=Hello world\n",
            "sc2=hELLO WORLD\n",
            "sc3=Foo-Bar\n",
            "sc4=Foo:Bar\n",
            "sr=2,|b,|2,\n",
            "gpw=ab|b\n",
            "syd=32|32\n",
            "cs=pwd:1,type echo:1,declare -p PATH:1,dirs:1,\n",
            "jq_div=[\"a\",\"b\"]\n",
            "jq_tn=5|42\n",
            "jq_fe={\"A\":1}\n",
            "jq_neg=5|6\n",
            "jq_b64=5,5,5|a\n",
            "jq_k=[\"a\",\"b\",\"c\",\"s\"]|[\"a\",\"b\",\"c\",\"s\"]|\n",
            "jq_ku=[\"b\",\"a\",\"c\",\"s\"]|[\"a\",\"b\",\"c\",\"s\"]|\n",
            "jq_len=4|4|\n",
            "jq_del={\"a\":1,\"s\":\"q\\\"r\"}|{\"a\":9,\"s\":\"ok\"}|\n",
            "jq_deln={\"a\":{\"d\":2},\"c\":[10,30]}\n",
            "jq_csv=1,2,\"q\"\"r\"|9,0,\"ok\"|\n",
            "jq_selcsv=9,\"ok\"\n",
            "apf1=pf1:2:2|pf1:4:4|pf3:8:1|END:9:2:pf3:60\n",
            "apf2=2 5 2 c,3 1\n",
            "apf3=1,3,4,\n",
            "psub=L1|L2,L3,\n",
        ),
    );
}

#[test]
fn v118_goal_r11_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r#"
export LC_ALL=C LANG=C TZ=UTC FLASH_SH_JQ=builtin

# B01: [[ ... ]] does not terminate words on mid-word ']]'
[[ "5" == [[:digit:]] ]] && b01a=Y || b01a=N
[[ "a" == [[:alpha:]] ]] && b01b=Y || b01b=N
[[ "]" == [!]a] ]] && b01c=Y || b01c=N
[[ "a]]" == a]] ]] && b01d=Y || b01d=N
echo "b01=$b01a$b01b$b01c$b01d"

# B02/B03/B04/B05/B14: glob extglob, globskipdots, globstar+GLOBIGNORE, C locale, GLOBIGNORE+nocaseglob
mkdir -p g02 g03 g04/.h g05 g14
(cd g02 && shopt -u extglob && touch xa xb xc && p="x@(a|b)*" && echo "b02=$(echo $p)")
(cd g03 && shopt -u globskipdots && touch a .b && echo "b03=$(echo .*)")
(cd g04 && touch .h/f a && shopt -s globstar && GLOBIGNORE=x && echo "b04=$(echo **)")
(cd g05 && touch a "α" && echo "b05=$(echo [[:alpha:]])")
(cd g14 && touch Foo.txt bar.TXT && shopt -s nocaseglob && GLOBIGNORE="*.txt" && echo "b14=$(echo *)")

# B06/B12/B13: extglob +(|a), [:ascii:], nocase preserving [:upper:]/[:lower:]
shopt -s extglob
[[ "" == +(|a) ]] && b06a=Y || b06a=N
[[ "x" == +(|a)x ]] && b06b=Y || b06b=N
case "a" in [[:ascii:]]) b12=Y;; *) b12=N;; esac
shopt -s nocasematch
case "a" in [[:upper:]]) b13a=Y;; *) b13a=N;; esac
shopt -u nocasematch
mkdir -p g13 && (cd g13 && shopt -s nocaseglob && touch Foo baz && echo "b13b=$(echo [[:upper:]]*)")
echo "b06=$b06a$b06b b12=$b12 b13a=$b13a"

# B07/B08/B15: +010/+08 octal in arith, brace i64::MIN overflow, ** u64 exponent
x="+010"; b07a=$((x))
y="+08"; (echo $((y))) 2>/dev/null; b07r=$?
b08=$(echo {1..3..-9223372036854775808})
b15="$(( (-1) ** 4294967296 ))|$(( (-1) ** 4294967297 ))"
echo "b07=$b07a:$b07r b08=$b08 b15=$b15"

# B09/B10/B11/B16: trap -p INVALID, trap -- -p EXIT, DEBUG trap on compounds, caller -1
b09=$(trap "echo hi" EXIT; trap -p BOGUS 2>/dev/null; echo "rc=$?")
b10=$(trap -- -p EXIT; trap -p EXIT; trap - EXIT)
n=0; trap 'n=$((n+1))' DEBUG; for i in 1 2 3; do :; done; trap - DEBUG; d_for=$n
n=0; trap 'n=$((n+1))' DEBUG; [[ 1 == 1 ]]; trap - DEBUG; d_br=$n
n=0; trap 'n=$((n+1))' DEBUG; (( 1 )); trap - DEBUG; d_ar=$n
n=0; trap 'n=$((n+1))' DEBUG; case a in a) :;; esac; trap - DEBUG; d_cs=$n
caller -1 2>/dev/null; b16=$?
echo "b09=$(printf '%s' "$b09" | tr '\n' '|') b10=$b10 b11=$d_for,$d_br,$d_ar,$d_cs b16=$b16"

# B17/B18/B25: split -n small file, -e elide empty suffixes, --additional-suffix SPACE
mkdir -p sp
(
  cd sp
  printf "abcd" > f; split -n 5 f b_
  out=""
  for x in b_*; do out="${out}[$x:$(cat "$x")]"; done
  printf "1\n2\n" > g; split -n l/5 g l_
  out2=""
  for x in l_*; do out2="${out2}[$x:$(tr '\n' N < "$x")]"; done
  printf "123456789\n0\n" > h; split -e -n l/4 h e_
  printf "1\n2\n" > k; split -l 1 --additional-suffix .txt k s_
  echo "b17=$out|$out2"
  echo "b18=$(echo e_*) b25=$(echo s_*)"
)

# B19/B20: join multiple -o and clustered short options
printf "1 a b\n" > j1; printf "1 x y\n" > j2
printf "a:1\nB:2\n" > j3; printf "A:x\nb:y\n" > j4
echo "b19=$(join -o 1.1 -o 1.2 -o 2.3 j1 j2) b20=$(join -it: j3 j4 | tr '\n' '|')"

# B21/B22/B23: sort --output/-o missing arg, -c multi files, --check=quiet & --files0-from
printf "b\na\n" | sort --output 2>/dev/null; s21a=$?
printf "b\na\n" | sort -o 2>/dev/null; s21b=$?
printf "a\n" > sf1; printf "b\n" > sf2
sort -c sf1 sf2 2>/dev/null; s22=$?
printf "a\nc\nb\n" | sort --check=quiet; s23a=$?
s23b=$(printf "sf2\0sf1\0" | sort --files0-from=- | tr '\n' ',')
echo "b21=$s21a,$s21b b22=$s22 b23=$s23a:$s23b"

# B24/B26/B27: od clustered -vAn, fold -5, sha256sum leading whitespace
echo "b24=$(printf 'ABCD' | od -vAn -tx1 | tr -d ' ')"
echo "b26=$(printf 'abcdefghij\n' | fold -5 | tr '\n' '|')"
printf "hi\n" > s27.txt
h27=$(sha256sum s27.txt | cut -d' ' -f1)
printf "  %s  s27.txt\n" "$h27" | sha256sum -c >/dev/null 2>&1; echo "b27=$?"

# B28/B29/B30/B31: mv trailing slash, cp -T checks, cp -b existing, ln -t
mkdir -p fs
(
  cd fs
  echo hi > mf; mv mf nodir/ 2>/dev/null; r28=$?
  [ -f mf ] && [ ! -e nodir ] && k28=ok || k28=bad
  echo 1 > c1; echo 2 > c2; echo 3 > c3
  cp -T c1 c2 c3 2>/dev/null; r29a=$?
  mkdir cd1; cp -T -t cd1 c1 2>/dev/null; r29b=$?
  echo v1 > dst; echo old1 > dst.~1~; echo v2 > src
  cp -b src dst
  mkdir ld; echo hi > lf; ln -t ld lf; r31=$?
  echo "b28=$r28:$k28 b29=$r29a,$r29b:$(cat c3) b30=$(echo dst* | tr ' ' ',') b31=$r31:$(cat ld/lf)"
)

# B32/B33/B34/B35/B36/B37/B38: date, env, du -S, rm -rfv, touch --time, timeout
d32a=$(date -u -d "@0" -- "+%Y")
d32b=$(date -ud "@0" "+%Y")
date -d 2>/dev/null; d32c=$?
date -r 2>/dev/null; d32d=$?
date -u -d "@0" "+%Y" "+%m" 2>/dev/null; d32e=$?
date -R "+%Y" 2>/dev/null; d32f=$?
env -C /nonexistent_r11_xyz true 2>/dev/null; e33=$?
env -u "A=B" true 2>/dev/null; e34a=$?
env -u "" true 2>/dev/null; e34b=$?
mkdir -p du_d/sub; printf "12345" > du_d/f1; printf "1234567890" > du_d/sub/f2
du35f=$(du -b -S du_d/f1 du_d/sub/f2 | tr '\n\t' '|,')
du_all=$(du -b du_d | awk '$2=="du_d"{print $1}')
du_sub=$(du -b du_d | awk '$2=="du_d/sub"{print $1}')
du_sep=$(du -b -S du_d | awk '$2=="du_d"{print $1}')
du_tot=$(du -b -S -c du_d | awk '$2=="total"{print $1}')
du_sum=$(du -b -S -s du_d | awk '$2=="du_d"{print $1}')
du35_ok="$((du_all - du_sep == du_sub)),$((du_tot == du_all)),$((du_sum == du_sep))"
echo 1 > rm_a; mkdir -p rm_d/sub; echo 2 > rm_d/sub/b
rm36=$(rm -rfv rm_a rm_d | wc -l | tr -d ' ')
touch -d "@1000" tf37
touch --time=mtime -d "@2000" tf37; t37a=$?
t37m=$(date -r tf37 "+%s")
touch --time=bogus tf37 2>/dev/null; t37b=$?
to38a=$(timeout -vs 9 2 echo ok1); to38r1=$?
to38b=$(timeout -s ALRM 2 echo ok2); to38r2=$?
echo "b32=$d32a,$d32b,$d32c,$d32d,$d32e,$d32f b33=$e33 b34=$e34a,$e34b"
echo "b35=$du35f/$du35_ok b36=$rm36 b37=$t37a:$t37m:$t37b b38=$to38a:$to38r1,$to38b:$to38r2"

# R11 perf fast paths: grep MultiLit (-E/-F/-w/-v/-c/(A|B)) and jq SlurpFast (add & group_by)
printf 'INFO a\nERROR b\nWARN c\nERR d\nERROR_X e\nINFO f\n' > gr.txt
g1=$(grep -Ec 'ERROR|WARN' gr.txt)
g2=$(grep -Ew 'ERROR|WARN' gr.txt | tr '\n' '|')
g3=$(grep -Ev '(ERROR|WARN)' gr.txt | wc -l | tr -d ' ')
g4=$(grep -Fw -e ERROR -e ERR gr.txt | tr '\n' '|')
echo "g_ml=$g1|$g2|$g3|$g4"

printf '{"svc":"b","ms":10}\n{"svc":"a","ms":20}\n{"svc":"b","ms":5,"svc":"a"}\n{"svc":"\\u0061","ms":7}\n{"ms":null}\n' > jqs.nd
jq1=$(jq -s 'map(.ms) | add' jqs.nd)
jq2=$(jq -s '[.[] | .ms] | add' jqs.nd)
jq3=$(printf '' | jq -se 'map(.ms) | add'; echo ":$?")
jq4=$(printf '{"s":"x"}\n{"s":"y"}\n' | jq -sr 'map(.s) | add')
jq5=$(jq -sc 'group_by(.svc) | map({s:.[0].svc, n:length})' jqs.nd)
jq6=$(jq -sc 'group_by(.svc) | map([.[0].svc, length])' jqs.nd)
printf '123\n' | jq -s 'map(.ms) | add' 2>/dev/null; jq7=$?
printf '123\n' | jq -s 'group_by(.svc) | map({n:length})' 2>/dev/null; jq8=$?
echo "jq_sf=$jq1|$jq2|$jq3|$jq4|$jq5|$jq6|$jq7,$jq8"
"#,
        ],
        0,
        concat!(
            "b01=YYNY\n",
            "b02=x@(a|b)*\n",
            "b03=. .. .b\n",
            "b04=.h .h/f a\n",
            "b05=a\n",
            "b14=*\n",
            "b13b=Foo\n",
            "b06=YY b12=Y b13a=N\n",
            "b07=8:1 b08={1..3..-9223372036854775808} b15=1|-1\n",
            "b09=rc=1|hi b10=trap -- '-p' EXIT b11=7,2,2,3 b16=2\n",
            "b17=[b_aa:a][b_ab:b][b_ac:c][b_ad:d][b_ae:]|[l_aa:1N][l_ab:][l_ac:2N][l_ad:][l_ae:]\n",
            "b18=e_aa e_ab b25=s_aa.txt s_ab.txt\n",
            "b19=1 a y b20=a:1:x|B:2:y|\n",
            "b21=2,2 b22=2 b23=1:a,b,\n",
            "b24=41424344\n",
            "b26=abcde|fghij|\n",
            "b27=0\n",
            "b28=1:ok b29=1,1:3 b30=dst,dst.~1~,dst.~2~ b31=0:hi\n",
            "b32=1970,1970,1,1,1,1 b33=125 b34=125,125\n",
            "b35=5,du_d/f1|10,du_d/sub/f2|/1,1,1 b36=4 b37=0:2000:1 b38=ok1:0,ok2:0\n",
            "g_ml=3|ERROR b|WARN c||3|ERROR b|ERR d|\n",
            "jq_sf=42|42|null\n:1|xy|[{\"s\":null,\"n\":1},{\"s\":\"a\",\"n\":3},{\"s\":\"b\",\"n\":1}]|[[null,1],[\"a\",3],[\"b\",1]]|5,5\n",
        ),
    );
}

#[test]
fn v118_goal_r12_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT
cd "$TMPD"

# 1. Shell: loop break exit status (for ((;;)) & while), declare/local +r rejection, cd '', builtin --
i=0; cfor_out=$(for (( ; ; )); do printf '%d,' "$i"; ((++i == 3)) && break; done); cfor_rc=$?
i=0; while ((i<3)); do ((++i==2)) && break; false; done; wh_rc=$?
declare -r ro1=1; declare +r ro1 2>/dev/null; dpr1=$?
f_ro() { local -r ro2=1; local +r ro2 2>/dev/null; echo $?; }; dpr2=$(f_ro)
cd '' 2>/dev/null; cd1=$?; HOME='' cd; cd2=$?
bi_out=$(builtin -- echo hi)
echo "sh1=$cfor_out:$cfor_rc,$wh_rc sh2=$dpr1,$dpr2 sh3=$cd1,$cd2 sh4=$bi_out"

# 2. sed: l width boundary, !! rejection, \n delim in s/y, v version, empty a/i/c at EOF vs newline
sl4=$(printf 'abcdef\n' | sed -n 'l 4' | tr '\n' '|')
sl5=$(printf 'abcd\n' | sed -n 'l 5' | tr '\n' '|')
printf '1\n2\n' | sed '2!!s/^/X/' 2>/dev/null; sneg=$?
printf 'a\n' | sed $'s\na\nb\n' 2>/dev/null; ssnl=$?
printf 'a\n' | sed $'y\na\nb\n' 2>/dev/null; synl=$?
sv1=$(printf 'a\n' | sed 'v 4.0; s/a/b/')
printf 'a\n' | sed 'v 99.0' 2>/dev/null; sv2=$?
sa1=$(printf '1\n' | sed '1a\' | tr '\n' '|')
sa2=$(printf '1\n' | sed $'1a\\\n' | tr '\n' '|')
si1=$(printf '1\n' | sed '1i\' | tr '\n' '|')
sc1=$(printf '1\n2\n' | sed '1c\' | tr '\n' '|')
sc2=$(printf '1\n2\n' | sed $'1c\\\n' | tr '\n' '|')
echo "sed1=$sl4#$sl5 sed2=$sneg,$ssnl,$synl sed3=$sv1,$sv2 sed4=$sa1#$sa2#$si1#$sc1#$sc2"

# 3. awk: array-in-scalar fatal rc=2, %#.0o, %a/%A, regex RS/split zero-width, getline/print empty target, sub non-lvalue
awk 'BEGIN{a[1]=2; print a}' 2>/dev/null; aw1=$?
awk 'BEGIN{a[1]=2; print a+1}' 2>/dev/null; aw2=$?
awk 'BEGIN{a[1]=2; a=5}' 2>/dev/null; aw3=$?
awk 'BEGIN{a[1]=2; a++}' 2>/dev/null; aw4=$?
awk 'BEGIN{a[1]=2; delete a; print a}' 2>/dev/null; aw5=$?
aw_oct=$(awk 'BEGIN{printf "[%.0d][%.0x][%#.0x][%#.0o][%.0o]", 0, 0, 0, 0, 0}')
aw_hex=$(awk 'BEGIN{printf "%.2a|%.2A|%012.2a", 1.5, 1.5, 1.5}')
aw_rs=$(printf 'ab\n' | awk 'BEGIN{RS="x*"}{printf "[%s]", $0}' | tr '\n' 'N')
aw_sp=$(awk 'BEGIN{n=split("abc", a, /x*/); m=split("axxb", b, /x*/); printf "%d:%s|%d:%s,%s", n, a[1], m, b[1], b[2]}')
awk 'BEGIN{r=(getline x < "")}' 2>/dev/null; aw_g1=$?
awk 'BEGIN{r=("" | getline x)}' 2>/dev/null; aw_g2=$?
awk 'BEGIN{print 1 > ""}' 2>/dev/null; aw_g3=$?
aw_sub=$(awk 'BEGIN{printf "%d,%d", sub(/a/, "b", "abc"), gsub(/a/, "b", "aba")}')
echo "awk1=$aw1,$aw2,$aw3,$aw4,$aw5 awk2=$aw_oct|$aw_hex awk3=$aw_rs|$aw_sp awk4=$aw_g1,$aw_g2,$aw_g3|$aw_sub"

# 4. find -printf: octal escapes, \c halt, all C escapes (\a \b \f \r \t \v \\)
mkdir -p fd && touch fd/a
fp1=$(find fd -name a -printf 'x\072y')
fp2=$(find fd -name a -printf 'hi\cignored')
fp3=$(find fd -name a -printf '\a\b\f\r\t\v\\' | od -An -tx1 | tr -s ' ' | sed 's/^ //; s/ $//')
echo "fp=$fp1|$fp2|$fp3"

# 5. jq: del(.[a:b]) slice deletion & R12 perf fast paths (entries fusion, split|join, startswith prune, SlurpFast unique & select+add)
jq_d1=$(jq -c 'del(.[1:3])' <<< '[10,20,30,40,50]')
jq_d2=$(jq -c 'del(.[-2:])' <<< '[10,20,30,40]')
jq_d3=$(jq -c 'del(.a[1:3])' <<< '{"a":[1,2,3,4],"b":9}')
jq_d4=$(jq -c 'del(.[1:3], .[2:4])' <<< '[0,1,2,3,4]')
printf '{"id":1,"svc":"a","lvl":"ERROR","ms":10,"path":"/x/y"}\n{"id":2,"svc":"b","lvl":"INFO","ms":20,"path":"/x/z"}\n{"id":3,"svc":"a","lvl":"ERROR","ms":5,"path":"/p/q"}\n' > r12.nd
jq_e1=$(jq -c 'to_entries | map(select(.key == "svc" or .key == "ms")) | from_entries' r12.nd | tr '\n' '|')
jq_e2=$(jq -c 'with_entries(select(.key == "svc" or .key == "ms"))' r12.nd | tr '\n' '|')
jq_e3=$(jq -c 'to_entries | map(select(.value == 10)) | from_entries' r12.nd | tr '\n' '|')
jq_sj=$(jq -r '.path | split("/") | join(":")' r12.nd | tr '\n' '|')
jq_sw=$(jq -c 'select(.path | startswith("/x/")) | .id' r12.nd | tr '\n' ',')
jq_su=$(jq -sc 'map(.svc) | unique' r12.nd)
jq_ss=$(jq -sc '[.[] | select(.lvl == "ERROR") | .ms] | add' r12.nd)
echo "jq_del=$jq_d1|$jq_d2|$jq_d3|$jq_d4"
echo "jq_p1=$jq_e1#$jq_e2#$jq_e3"
echo "jq_p2=$jq_sj#$jq_sw#$jq_su#$jq_ss"

# 6. awk perf fast paths: tolower/toupper 256KiB chunk (incl. no trailing nl + UTF-8) & prefix_class_cap match
aw_lo=$(printf 'AbC 123\nDéF' | awk '{print tolower($0)}' | tr '\n' '|')
aw_up=$(printf 'AbC 123\nDéF' | awk '{print toupper($0)}' | tr '\n' '|')
aw_mc=$(printf 'x req-0a1f y\nno match\nz req-ff00\n' | awk 'match($0, /req-[0-9a-f]+/) {printf "%d:%d,", RSTART, RLENGTH}')
echo "awk_p=$aw_lo#$aw_up#$aw_mc"
"##,
        ],
        0,
        concat!(
            "sh1=0,1,2,:0,0 sh2=1,1 sh3=1,0 sh4=hi\n",
            "sed1=abc\\|def$|#abcd$| sed2=1,1,1 sed3=b,1 sed4=1|#1||#1|#2|#|2|\n",
            "awk1=2,2,2,2,2 awk2=[][][][0][]|0x1.80p+0|0X1.80P+0|0x0001.80p+0 awk3=[abN]|1:abc|2:a,b awk4=2,2,2|1,2\n",
            "fp=x:y|hi|07 08 0c 0d 09 0b 5c\n",
            "jq_del=[10,40,50]|[10,20]|{\"a\":[1,4],\"b\":9}|[0,4]\n",
            "jq_p1={\"svc\":\"a\",\"ms\":10}|{\"svc\":\"b\",\"ms\":20}|{\"svc\":\"a\",\"ms\":5}|#{\"svc\":\"a\",\"ms\":10}|{\"svc\":\"b\",\"ms\":20}|{\"svc\":\"a\",\"ms\":5}|#{\"ms\":10}|{}|{}|\n",
            "jq_p2=:x:y|:x:z|:p:q|#1,2,#[\"a\",\"b\"]#15\n",
            "awk_p=abc 123|déf|#ABC 123|DÉF|#3:8,3:8,\n",
        ),
    );
}

#[test]
fn v118_goal_r13_syntax_and_perf_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
TMPD=$(mktemp -d)
trap 'rm -rf "$TMPD"' EXIT
cd "$TMPD"

# 1. Shell builtins: declare -c / +c, option validation for declare/local/readonly/export, shopt -s -u, cd too many args
declare -c c1=hELLO c2='123aBC' c3='  fOO'
declare -c -a ca=(hELLO wORLD); ca+=(fOO)
ca_attr="${c1@a}"
c_p=$(declare -p c1)
declare +c c1; c1=wORLD
declare -l cl=ABC; declare -c cl; cl=aBC
c_ex=hELLO; declare -c c_ex; c_ex_before=$c_ex; c_ex+=wORLD
f_lc() { local -c lv=aBC; echo "$lv"; }; lc_out=$(f_lc)
declare -z _x 2>/dev/null; d_bad=$?
declare -a -A _y 2>/dev/null; d_aA=$?
x_pp=1; pp_out=$(declare +p x_pp); pp_rc=$?
readonly -x _rx 2>/dev/null; ro_x=$?; readonly -i _ri 2>/dev/null; ro_i=$?; readonly +r _rp 2>/dev/null; ro_p=$?
export -r _er 2>/dev/null; ex_r=$?; export -i _ei 2>/dev/null; ex_i=$?; export +x _ep 2>/dev/null; ex_p=$?
shopt -s -u nullglob 2>/dev/null; sh_su=$?
mkdir -p cd1 cd2; cd cd1 cd2 2>/dev/null; cd_many=$?
echo "sh1=$c1|$c2|$c3|${ca[*]}|$ca_attr|$c_p|$cl|$c_ex_before:$c_ex|$lc_out"
echo "sh2=$d_bad,$d_aA|$pp_out:$pp_rc|ro=$ro_x,$ro_i,$ro_p|ex=$ex_r,$ex_i,$ex_p|su=$sh_su|cd=$cd_many"

# 2. grep: conflicting matchers (-E/-F/-G/-P, egrep -F, fgrep -E), duplicate same ok, -d / --directories
printf 'a\n' | grep -E -F 'a' 2>/dev/null; g1=$?
printf 'a\n' | grep -G -E 'a' 2>/dev/null; g2=$?
printf 'a\n' | grep -P -F 'a' 2>/dev/null; g3=$?
printf 'a\n' | egrep -F 'a' 2>/dev/null; g4=$?
printf 'a\n' | fgrep -E 'a' 2>/dev/null; g5=$?
g6=$(printf 'a\n' | egrep -E 'a'); g6_rc=$?
mkdir -p gd; printf 'hit\n' > gd/f
g_skip=$(grep -d skip hit gd); g_skip_rc=$?
g_rec=$(grep -d recurse hit gd); g_rec_rc=$?
g_lrec=$(grep --directories=recurse hit gd); g_lskip=$(grep --directories=skip hit gd); g_lskip_rc=$?
echo "grep=$g1,$g2,$g3,$g4,$g5|$g6:$g6_rc|$g_skip:$g_skip_rc|$g_rec:$g_rec_rc|$g_lrec|$g_lskip:$g_lskip_rc"

# 3. diff: --normal, conflicting styles, >2 labels, dir size-mismatch brief fast path
printf 'a\n' > df1; printf 'b\n' > df2
diff --normal df1 df2 > dn.out; dn_rc=$?; dn=$(tr '\n' '|' < dn.out)
diff -u -c df1 df2 2>/dev/null; dc1=$?
diff -e -u df1 df2 2>/dev/null; dc2=$?
diff -y -u df1 df2 2>/dev/null; dc3=$?
diff -u --normal df1 df2 2>/dev/null; dc4=$?
diff -u -L a -L b -L c df1 df2 2>/dev/null; dl3=$?
mkdir -p dd1 dd2; printf 'same\n' > dd1/a; printf 'same\n' > dd2/a; printf 'short\n' > dd1/b; printf 'longer_file\n' > dd2/b; : > dd1/e; : > dd2/e
drq=$(diff -rq dd1 dd2); drq_rc=$?
echo "diff=$dn:$dn_rc|$dc1,$dc2,$dc3,$dc4|$dl3|$drq:$drq_rc"

# 4. xargs: -n/-L/-I mutual exclusion (incl. GNU -I {} -n 1 keeping -I vs -n 2 clearing -I) & -d validation
x1=$(printf '1 2\n3 4\n' | xargs -L 1 -n 1 echo | tr '\n' '|')
x2=$(printf '1 2\n3 4\n' | xargs -n 1 -L 1 echo | tr '\n' '|')
x3=$(printf 'a b\nc d\n' | xargs -I {} -L 1 echo '[{}]' | tr '\n' '|')
x4=$(printf 'a b\nc d\n' | xargs -I {} -n 1 echo '[{}]' | tr '\n' '|')
x5=$(printf 'a b\nc d\n' | xargs -I {} -n 2 echo '[{}]' | tr '\n' '|')
x6=$(printf 'a b\nc d\n' | xargs -L 1 -I {} echo '[{}]' | tr '\n' '|')
printf 'a\n' | xargs -d '' echo 2>/dev/null; xd1=$?
printf 'a\n' | xargs -d ab echo 2>/dev/null; xd2=$?
x7=$(printf 'a:b:c' | xargs -d '\x3a' -n 1 printf '<%s>')
echo "xargs=$x1#$x2#$x3#$x4#$x5#$x6|$xd1,$xd2|$x7"

# 5. awk: return/break/continue outside context, -F'\\' literal backslash, print > "", streaming field-emit fast path
awk 'BEGIN { return 1 }' 2>/dev/null; aw_r=$?
awk 'BEGIN { break }' 2>/dev/null; aw_b=$?
awk 'BEGIN { continue }' 2>/dev/null; aw_c=$?
awk 'BEGIN { switch (1) { case 1: continue } }' 2>/dev/null; aw_sc=$?
aw_sw=$(awk 'BEGIN { switch (1) { case 1: print "ok"; break } }')
aw_bs=$(printf 'a\\b\\c\n' | awk -F'\\' '{print NF, $1, $2, $3}')
aw_sp=$(awk 'BEGIN { n=split("x\\y\\z", a, "\\"); print n, a[1], a[2], a[3] }')
printf 'a\n' | awk '{ print > "" }' 2>/dev/null; aw_pr=$?
printf '2026-03-01T12:00:00Z,Alice,eng,42,err\n2026-03-02T12:00:00Z,Bob,ops,-7,ok\n2026-03-03T12:00:00Z,Éva,eng,0,err' > aw.csv
aw_f1=$(awk -F, '{print substr($1,1,10), tolower($2), $4}' aw.csv | tr '\n' '|')
aw_f2=$(awk -F, '{printf "%s:%d:%s|", $2, $4, toupper($3)}' aw.csv)
aw_f3=$(awk -F, '$5=="err" {printf "%s=%d,", $2, $4}' aw.csv)
aw_f4=$(awk -F, '$4>0 {print $2, length($2)}' aw.csv | tr '\n' '|')
echo "awk1=$aw_r,$aw_b,$aw_c,$aw_sc|$aw_sw|$aw_bs|$aw_sp|$aw_pr"
echo "awk2=$aw_f1#$aw_f2#$aw_f3#$aw_f4"

# 6. jq: slice = / |=, non-array slice error, streaming FieldPath (.a.b.c) & ArrProj ([.id, (.tags | length), .score])
jq1=$(jq -c '.[1:3] = [99]' <<< '[0,1,2,3,4]')
jq2=$(jq -c '.[1:2] = [10,20,30]' <<< '[0,1,2,3,4]')
jq3=$(jq -c '.[-3:-1] = [88]' <<< '[0,1,2,3,4]')
jq4=$(jq -c '.a[1:3] = [9]' <<< '{"a":[0,1,2,3]}')
jq -c '.[0:1] = 99' <<< '[0,1,2]' 2>/dev/null; jq5=$?
jq6=$(jq -c '.[1:3] |= reverse' <<< '[0,1,2,3,4]')
jq7=$(jq -c '.[1:3] |= map(. * 10)' <<< '[0,1,2,3,4]')
jq8=$(jq -c '.[1:3] |= empty' <<< '[0,1,2,3,4]')
printf '{"id":1,"tags":["a","b","c"],"score":-15,"meta":{"region":"r1","tier":1}}\n{"id":2,"tags":[],"score":40,"meta":{"region":"r2","tier":2}}\n{"id":3,"tags":"hi","score":0,"meta":null}\n' > r13.nd
jq_fp=$(jq -r '.meta.region' r13.nd | tr '\n' '|')
jq_ap=$(jq -c '[.id, (.tags | length), .score, (.score | length)]' r13.nd | tr '\n' '|')
jq -c '[(.tags | length)]' <<< '{"tags":true}' 2>/dev/null; jq_ae=$?
echo "jq1=$jq1|$jq2|$jq3|$jq4|$jq5|$jq6|$jq7|$jq8"
echo "jq2=$jq_fp#$jq_ap#$jq_ae"
"##,
        ],
        0,
        concat!(
            "sh1=wORLD|123abc|  foo|Hello World Foo|c|declare -c c1=\"Hello\"|Abc|hELLO:Helloworld|Abc\n",
            "sh2=2,2|declare -- x_pp=\"1\":0|ro=2,2,1|ex=2,2,1|su=1|cd=2\n",
            "grep=2,2,2,2,2|a:0|:1|gd/f:hit:0|gd/f:hit|:1\n",
            "diff=1c1|< a|---|> b|:1|2,2,2,2|2|Files dd1/b and dd2/b differ:1\n",
            "xargs=1|2|3|4|#1 2|3 4|#[{}] a b|[{}] c d|#[a b]|[c d]|#[{}] a b|[{}] c d|#[a b]|[c d]||1,1|<a><b><c>\n",
            "awk1=1,1,1,1|ok|3 a b c|3 x y z|2\n",
            "awk2=2026-03-01 alice 42|2026-03-02 bob -7|2026-03-03 éva 0|#Alice:42:ENG|Bob:-7:OPS|Éva:0:ENG|#Alice=42,Éva=0,#Alice 5|\n",
            "jq1=[0,99,3,4]|[0,10,20,30,2,3,4]|[0,1,88,4]|{\"a\":[0,9,3]}|5|[0,2,1,3,4]|[0,10,20,3,4]|[0,3,4]\n",
            "jq2=r1|r2|null|#[1,3,-15,15]|[2,0,40,40]|[3,2,0,0]|#5\n",
        ),
    );
}

#[test]
fn issues_20_21_22_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
export LC_ALL=C.UTF-8 LANG=C.UTF-8 TZ=UTC FLASH_SH_JQ=builtin

# #20.1: traps run on timeout and kill
t1=$(timeout 1 bash -c 'trap "echo cleanup" EXIT; sleep 5'); rc1=$?
t2=$(bash -c 'trap "echo stopping; exit 3" TERM; sleep 2' & p=$!; sleep 0.4; kill $p; wait $p; echo "st=$?")
t3=$(timeout -k 0.3 0.3 bash -c 'trap "" TERM; echo alive; sleep 5'); rc3=$?
echo "traps=$t1:$rc1|$(printf '%s' "$t2" | tr '\n' ',')|$t3:$rc3"

# #20.2: errors in a pipe are flushed before subsequent stdout
echo hello > f_pipe
p_err=$(cat missing_pipe_file f_pipe 2>&1 | head -1)
case "$p_err" in "cat: missing_pipe_file:"*) echo "pipe_err=ok";; *) echo "pipe_err=BAD:$p_err";; esac

# #20.3: xargs preserves non-UTF-8 raw bytes
xr=$(printf 'k\351y' | xargs printf %s | od -An -tx1 | tr -d ' \n')
echo "xargs_raw=$xr"

# #20.4: ERR trap set inside a function fires inside that function
fn_err() { trap 'echo fn_failed' ERR; false; true; }
e4=$(fn_err); trap - ERR
echo "err_fn=$e4"

# #20.5: associative array compound assignment with spaces in key
declare -A m20=([a b]=1 ["c d"]+=2 ['e f']=3)
echo "assoc=${m20[a b]}|${m20[c d]}|${m20[e f]}"

# #20.6: sed \L\u& and a/i/c \xHH escapes
s6a=$(echo 'hELLO wORLD' | sed 's/.*/\L\u&/')
s6b=$(echo x | sed 'a it\x27s' | tr '\n' '|')
echo "sed=$s6a|$s6b"

# #20.7: awk \xHH UTF-8 byte sequence and PROCINFO["sorted_in"] user comparator
a7a=$(awk 'BEGIN { print length("\xc3\xa9") }')
a7b=$(awk 'function desc(i1,v1,i2,v2) { return i1 < i2 ? 1 : -1 }
     BEGIN { a["x"]; a["y"]; PROCINFO["sorted_in"] = "desc"; for (k in a) printf "%s,", k }')
echo "awk=$a7a|$a7b"

# #20.8: builtin expand
ex1=$(printf 'a\tb\n' | expand -t4)
ex2=$(printf '\ta\tb\n' | expand -i -t4)
ex3=$(printf 'a\tb\tc\n' | expand -t4,10)
echo "expand=[$ex1]|[$ex2]|[$ex3]"

# #20.9 & #22: date DST + English month names
d_dst="$(TZ=America/New_York date -d '2026-01-01T12:00:00Z' +%z)|$(TZ=America/New_York date -d '2026-07-01T12:00:00Z' +%z)"
d_mon="$(date -d 'Dec 23 2026' +%F)|$(date -d '23 Dec 2026' +%F)|$(date -d 'Wed, 23 Dec 2026 14:30:00 +0000' '+%F %T')"
date -d 'Feb 30 2026' +%F 2>/dev/null; d_bad=$?
echo "date=$d_dst|$d_mon|$d_bad"

# #22: /dev/stdin across applets
ds1=$(printf 'b\na\n' | sort /dev/stdin | tr '\n' ',')
ds2=$(printf 'cp_ok\n' | cp /dev/stdin cp_dst && cat cp_dst)
ds3=$(printf 'foo\nbar\n' | grep bar /dev/stdin)
ds4=$(printf 'hi\n' | sed 's/hi/HI/' /dev/stdin)
ds5=$(printf '1 2\n' | awk '{print $2}' /dev/stdin)
ds6=$(printf '{"x":7}\n' | jq .x /dev/stdin)
printf 'same\n' > df_ref; printf 'same\n' | diff /dev/stdin df_ref; ds7=$?
echo "devstdin=$ds1|$ds2|$ds3|$ds4|$ds5|$ds6|$ds7"

# #22: tail -f
printf 'L1\n' > tf22.log
(sleep 0.25; printf 'L2\n' >> tf22.log; sleep 0.25; printf 'L3\n' >> tf22.log) &
tf_bg=$!
tf_out=$(timeout 1.2 tail -f -s 0.05 tf22.log | tr '\n' ','); tf_rc=$?
wait $tf_bg 2>/dev/null || true
echo "tailf=$tf_out:$tf_rc"

# #22: find -perm / -readable / -newermt + ls --full-time
mkdir -p f22
touch -d '2019-06-01 00:00:00' f22/old.txt
touch -d '2024-06-01 00:00:00' f22/new.txt
fp1=$(find f22 -type f -perm -u+r | sort | tr '\n' ',')
fp2=$(find f22 -type f -readable | sort | tr '\n' ',')
fp3=$(find f22 -type f -newermt 2020-01-01 | sort | tr '\n' ',')
lsf=$(ls --full-time f22/new.txt | awk '{print $(NF-3), $(NF-2), $(NF-1), $NF}')
echo "find=$fp1|$fp2|$fp3"
echo "lsft=$lsf"

# #22: /bin/* and /usr/bin/* Unix program paths
u1=$(/bin/echo u_echo)
u2=$(/usr/bin/env echo u_env)
u3=$(/bin/sh -c 'echo u_sh')
echo "ubin=$u1|$u2|$u3"
"##,
        ],
        0,
        concat!(
            "traps=cleanup:124|stopping,st=3|alive:137\n",
            "pipe_err=ok\n",
            "xargs_raw=6be979\n",
            "err_fn=fn_failed\n",
            "assoc=1|2|3\n",
            "sed=Hello world|x|it's|\n",
            "awk=1|y,x,\n",
            "expand=[a   b]|[    a\tb]|[a   b     c]\n",
            "date=-0500|-0400|2026-12-23|2026-12-23|2026-12-23 14:30:00|1\n",
            "devstdin=a,b,|cp_ok|bar|HI|2|7|0\n",
            "tailf=L1,L2,L3,:0\n",
            "find=f22/new.txt,f22/old.txt,|f22/new.txt,f22/old.txt,|f22/new.txt,\n",
            "lsft=2024-06-01 00:00:00.000000000 +0000 f22/new.txt\n",
            "ubin=u_echo|u_env|u_sh\n",
        ),
    );
}

#[cfg(windows)]
#[test]
fn issues_21_22_windows_regressions() {
    let w = Work::new();
    w.check(
        &[
            "-c",
            r##"
# #21: FLASH_SH_KEEP_DESCENDANTS=1 works via inline prefix and shell export, default reaps
printf '@start /b cmd /c .\\later.cmd\r\n' > start.cmd
printf '@ping -n 2 127.0.0.1 >nul\r\n@echo alive>out\r\n' > later.cmd
./start.cmd >/dev/null; sleep 2; [ -f out ] && r1=$(cat out | tr -d '\r') || r1=REAPED
rm -f out
FLASH_SH_KEEP_DESCENDANTS=1 ./start.cmd >/dev/null; sleep 2; [ -f out ] && r2=$(cat out | tr -d '\r') || r2=REAPED
rm -f out
export FLASH_SH_KEEP_DESCENDANTS=1
./start.cmd >/dev/null; sleep 2; [ -f out ] && r3=$(cat out | tr -d '\r') || r3=REAPED
unset FLASH_SH_KEEP_DESCENDANTS
echo "keep=$r1|$r2|$r3"

# #22: path list conversion, env path conversion, MSYS_NO_PATHCONV=1, MSYS2_ARG_CONV_EXCL
p1=$(cmd //c echo /c/a:/d/b | tr -d '\r')
p2=$(MY_DIRS=/c/a:/d/b cmd //c 'echo %MY_DIRS%' | tr -d '\r')
p3=$(MSYS_NO_PATHCONV=1 cmd /c echo /c/a | tr -d '\r')
p4=$(MSYS_NO_PATHCONV=1 MY_DIRS=/c/a:/d/b cmd /c 'echo %MY_DIRS%' | tr -d '\r')
p5=$(MSYS2_ARG_CONV_EXCL=/c cmd //c echo /c/a | tr -d '\r')
p6=$(cmd //c echo /c/src:/app | tr -d '\r')
echo "pathconv=$p1|$p2|$p3|$p4|$p5|$p6"
"##,
        ],
        0,
        concat!(
            "keep=REAPED|alive|alive\n",
            "pathconv=C:\\a;D:\\b|C:\\a;D:\\b|/c/a|/c/a:/d/b|/c/a|/c/src:/app\n",
        ),
    );
}

#[test]
fn v119_goal_r1_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. process_subst under minimal env (no TEMP/TMP/TMPDIR/USERPROFILE -> cwd fallback).
    let out_ps = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["-c", "cat <(printf 'a\\nb\\n'); sort <(printf 'z\\na\\n')"])
        .env_clear()
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(out_ps.status.code(), Some(0), "stderr={:?}", String::from_utf8_lossy(&out_ps.stderr));
    assert_eq!(String::from_utf8_lossy(&out_ps.stdout), "a\nb\na\nz\n");

    // 2. GLOBIGNORE FNM_PATHNAME ('*' must not cross '/'), awk typeof untyped vs unassigned,
    //    gawk CSV FPAT with repeating sub-alternation, and LC_ALL=C expand byte-column counting.
    w.check(
        &[
            "-c",
            r#"
mkdir -p gi
touch gi/a.txt gi/b.log gi/c.log
GLOBIGNORE='*.log'; echo "g1=$(echo gi/*)"
GLOBIGNORE='*/*.log'; echo "g2=$(echo gi/*)"
GLOBIGNORE='gi/*.log'; echo "g3=$(echo gi/*)"
shopt -s extglob
GLOBIGNORE='gi/@(b|c).log'; echo "g4=$(echo gi/*)"
unset GLOBIGNORE

awk 'BEGIN {
  u = u; a[1] = 1
  print typeof(never_touched) "|" typeof(u) "|" typeof(a) "|" typeof(42) "|" typeof("hi")
}'

printf 'a,"b,c","d""e",f\n' | awk 'BEGIN { FPAT = "([^,]*)|(\"([^\"]|\"\")+\")" } { print NF "|" $1 "|" $2 "|" $3 "|" $4 }'
printf 'a,"b,c"\n' | grep -Eo '([^,]*)|("([^"]|"")+")' | tr '\n' '|'
printf '\n'

printf '\xc3\xa9\tx\n' | LC_ALL=C expand -t 4 | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
printf '\xc3\xa9\tx\n' | expand -t 4 | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
"#,
        ],
        0,
        concat!(
            "g1=gi/a.txt gi/b.log gi/c.log\n",
            "g2=gi/a.txt\n",
            "g3=gi/a.txt\n",
            "g4=gi/a.txt\n",
            "untyped|unassigned|array|number|string\n",
            "4|a|\"b,c\"|\"d\"\"e\"|f\n",
            "a|\"b,c\"|\n",
            "c3 a9 20 20 78 0a\n",
            "c3 a9 20 20 20 78 0a\n",
        ),
    );

    // 3. Perf fast-path parity: expand (-t 4, -t 3, -t 20, -t 3,8, -i, \b), tr -s translate+squeeze,
    //    diff -i/-w/-b with insertions/deletions & UTF-8, sort -h/-hr/-hu/-hk with ties/negatives/bigints,
    //    jq .+{...} update chain & jq -s unique_by|length / sort_by|[-K:] / [:K].
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# expand variants
printf 'a\tb\tc\n' | expand -t 4
printf 'a\tb\tc\n' | expand -t 3
printf 'a\tb\n' | expand -t 20 | wc -c | tr -d ' '
printf 'a\tb\tc\n' | expand -t 3,8
printf '\ta\tb\n' | expand -i -t 4
printf 'ab\x08\tc\n' | expand -t 4 | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'

# tr -s translate + single-byte squeeze
printf 'a\t\t\tb\t \tc\n' | tr -s '\t' ' '
printf 'aaabbbccc\n' | tr -s 'a-c' 'x'

# diff -i / -w / -b with shift (insert/delete) and UTF-8 case folding
printf 'Alpha\nBeta\nGamma\nÄpfel\nDelta\n' > di1
printf 'alpha\nINSERT\nbeta\ngamma\näpfel\ndelta\n' > di2
diff -i -u di1 di2 | tail -n +3
printf 'a   b\tc\nkeep\nx y\n' > dw1
printf 'a b c\nEXTRA\nkeep\nxy\n' > dw2
diff -w -u dw1 dw2 | tail -n +3
diff -b -u dw1 dw2 | tail -n +3

# sort -h / -hr / -hu / -hk (0K==0==-0M, negatives, ties, >15-digit fallback)
printf '2M\n-10M\n1.5K\n0K\n-2K\n500\n1K\n0\n-0M\n10000000000000000002K\n10000000000000000001K\n' | sort -h | tr '\n' ','
printf '\n'
printf 'a,2K\nb,1M\nc,2K\nd,500\n' | sort -t, -k2,2hr | tr '\n' ';'
printf '\n'
printf '1K a\n1K b\n2K c\n0K d\n0 e\n' | sort -hu | tr '\n' ';'
printf '\n'

# jq .+{...} update chain & jq -s unique_by(.k)|length / sort_by(.k)|[-K:] / [:K]
printf '{"id":1,"u":"a"}\n{"id":2,"u":"b","extra":9}\n' | jq -c '. + {extra: 1, tag: .u}'
printf '42\n' | jq -c '. + {extra: 1}' 2>/dev/null; echo "jq_add_err=$?"
printf '{"u":"b","m":20,"i":1}\n{"u":"a","m":10,"i":2}\n{"u":"b","m":10,"i":3}\n{"u":"c","m":30,"i":4}\n{"u":"a","m":20,"i":5}\n' > jq_s.jsonl
jq -s 'unique_by(.u) | length' jq_s.jsonl
jq -s 'map(.u) | unique | length' jq_s.jsonl
jq -sc 'sort_by(.m) | .[-3:]' jq_s.jsonl
jq -sc 'sort_by(.m) | .[:3]' jq_s.jsonl
jq -sc 'sort_by(.m) | .[:10]' jq_s.jsonl | jq -c 'length'
printf '' | jq -s 'unique_by(.u) | length'
printf '' | jq -sc 'sort_by(.m) | .[-3:]'
printf '{"m":null,"i":1}\n{"m":true,"i":2}\n{"m":false,"i":3}\n{"m":1,"i":4}\n{"m":"a","i":5}\n{"m":[],"i":6}\n{"m":{},"i":7}\n' | jq -sc 'sort_by(.m) | .[:7]' | jq -c 'map(.i)'
printf '42\n' | jq -s 'unique_by(.u) | length' 2>/dev/null; echo "jq_ub_err=$?"
printf '42\n' | jq -s 'sort_by(.m) | .[:2]' 2>/dev/null; echo "jq_sb_err=$?"
"#,
        ],
        0,
        concat!(
            "a   b   c\n",
            "a  b  c\n",
            "22\n",
            "a  b    c\n",
            "    a\tb\n",
            "61 62 08 20 20 20 63 0a\n",
            "a b c\n",
            "x\n",
            "@@ -1,4 +1,5 @@\n",
            " Alpha\n",
            "+INSERT\n",
            " Beta\n",
            " Gamma\n",
            " Äpfel\n",
            "@@ -1,3 +1,4 @@\n",
            " a   b\tc\n",
            "+EXTRA\n",
            " keep\n",
            " x y\n",
            "@@ -1,3 +1,4 @@\n",
            " a   b\tc\n",
            "+EXTRA\n",
            " keep\n",
            "-x y\n",
            "+xy\n",
            "-10M,-2K,-0M,0,0K,500,1K,1.5K,10000000000000000001K,10000000000000000002K,2M,\n",
            "b,1M;a,2K;c,2K;d,500;\n",
            "0K d;1K a;2K c;\n",
            "{\"id\":1,\"u\":\"a\",\"extra\":1,\"tag\":\"a\"}\n",
            "{\"id\":2,\"u\":\"b\",\"extra\":1,\"tag\":\"b\"}\n",
            "jq_add_err=5\n",
            "3\n",
            "3\n",
            "[{\"u\":\"b\",\"m\":20,\"i\":1},{\"u\":\"a\",\"m\":20,\"i\":5},{\"u\":\"c\",\"m\":30,\"i\":4}]\n",
            "[{\"u\":\"a\",\"m\":10,\"i\":2},{\"u\":\"b\",\"m\":10,\"i\":3},{\"u\":\"b\",\"m\":20,\"i\":1}]\n",
            "5\n",
            "0\n",
            "[]\n",
            "[1,3,2,4,5,6,7]\n",
            "jq_ub_err=5\n",
            "jq_sb_err=5\n",
        ),
    );
}

#[test]
fn v119_goal_r2_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. awk isarray() (array, untyped without vivification, scalar, post-delete, expr)
    w.check(
        &[
            "-c",
            r#"
awk 'BEGIN {
  a[1,2] = "v"
  print isarray(a), isarray(unseen), typeof(unseen), isarray(x = 5), isarray("hi")
  delete a
  print isarray(a), length(a)
}'
"#,
        ],
        0,
        "1 0 untyped 0 0\n1 0\n",
    );

    // 2. jq new built-ins, regex family, paths/walk, stream combinators, try/catch, --indent/--tab.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

printf '{"a":1,"b":2}' | jq --indent 4 '.'
printf '{"a":1}' | jq --tab '.'
printf '{"a":1}' | jq --indent 0 '.'
printf '1' | jq --indent 8 '.' 2>/dev/null; echo "bad_ind=$?"

printf '123' | jq -c '[try error("boom") catch ., (try error({c:7}) catch .c), (try (.a.b) catch "err"), (try error("drop"))]'
printf '{"x":[1,true,"hi"]}' | jq -c 'tojson | fromjson'
printf '"bad json trailing" 1' | jq -c 'fromjson' 2>/dev/null; echo "fj_err=$?"

printf '{"a":null}' | jq -c '[("a" | in({"a":null})), ("z" | in({"a":null})), (1 | in([10,20])), (5 | in([10,20]))]'
printf '"aaa"' | jq -c '[index("aa"), rindex("aa"), indices("aa"), index(""), indices("")]'
printf '"aé你éa"' | jq -c '[index("é"), rindex("é"), indices("é")]'
printf '[0,1,2,1,2,3]' | jq -c '[index([1,2]), rindex([1,2]), indices([1,2]), index(2)]'

printf '2.7' | jq -c '[floor, ceil, round, trunc, (-2.7 | fabs), (9 | sqrt), (1 | isfinite), (nan | isnan), (infinite | isinfinite)]'
printf '"aé你"' | jq -c '[utf8bytelength, (explode | implode)]'
printf '[[1,2],[3,4,5]]' | jq -c 'transpose'

printf '{"a":[1,{"b":2}],"c":3}' | jq -c '[[paths(scalars)], [leaf_paths], getpath(["a",1,"b"])]'
printf '{"x":1,"y":2}' | jq -c 'setpath(["a","b"]; 99) | delpaths([["x"]])'
printf '{"a":1,"b":{"c":2,"d":[{"e":3}]}}' | jq -c 'walk(if type == "object" then with_entries(.key |= ascii_upcase) else . end)'

printf 'null' | jq -c '[limit(3; range(0; 10; 2)), isempty(empty), isempty(1), first(range(5)), last(range(5)), nth(2; range(10; 20))]'
printf '1' | jq -c '[[while(. < 10; . * 2)], until(. >= 10; . + 3)]'

printf '"FOO x=42 y=99"' | jq -c '[test("foo"; "i"), capture("(?<k>[a-z]+)=(?<v>[0-9]+)"), (match("[0-9]+"; "g") | {offset, length, string})]'
printf '"a1,a2; a3"' | jq -c '[sub("(?<d>[0-9]+)"; "[\(.d)]"), gsub("a";"X"), [scan("[0-9]+")], [splits("[,;]\\s*")], split("[,;]\\s*"; "")]'
"#,
        ],
        0,
        concat!(
            "{\n    \"a\": 1,\n    \"b\": 2\n}\n",
            "{\n\t\"a\": 1\n}\n",
            "{\n\"a\": 1\n}\n",
            "bad_ind=2\n",
            "[\"boom\",7,\"err\"]\n",
            "{\"x\":[1,true,\"hi\"]}\n",
            "fj_err=5\n",
            "[true,false,true,false]\n",
            "[0,1,[0,1],null,[]]\n",
            "[1,3,[1,3]]\n",
            "[1,3,[1,3],2]\n",
            "[2,3,3,2,2.7,3,true,true,true]\n",
            "[6,\"aé你\"]\n",
            "[[1,3],[2,4],[null,5]]\n",
            "[[[\"a\",0],[\"a\",1,\"b\"],[\"c\"]],[[\"a\",0],[\"a\",1,\"b\"],[\"c\"]],2]\n",
            "{\"y\":2,\"a\":{\"b\":99}}\n",
            "{\"A\":1,\"B\":{\"C\":2,\"D\":[{\"E\":3}]}}\n",
            "[0,2,4,true,false,0,4,12]\n",
            "[[1,2,4,8],10]\n",
            "[true,{\"k\":\"x\",\"v\":\"42\"},{\"offset\":6,\"length\":2,\"string\":\"42\"},{\"offset\":11,\"length\":2,\"string\":\"99\"}]\n",
            "[\"a[1],a2; a3\",\"X1,X2; X3\",[\"1\",\"2\",\"3\"],[\"a1\",\"a2\",\"a3\"],[\"a1\",\"a2\",\"a3\"]]\n",
        ),
    );

    // 3. Round 2 perf fast-path parity: sort -f/-m/-c, cut --complement & -fN-,
    //    base64 -d AVX2+scalar+invalid, sed s///gi (ASCII+Unicode), diff -y,
    //    jq to_entries / .field|map(op) / raw @csv & @tsv + error fallbacks.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# sort -f (SWAR fold8, ties, non-ASCII untouched), sort -m (2-way, 3-way, -r, -u), sort -c
printf 'b_02\nB_01\na_03\nA_02\n\xc3\xa9\n\xc3\x89\n' | sort -f | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
printf '\n'
printf 'a\nc\ne\n' > sm1; printf 'b\nc\nf\n' > sm2; printf 'd\n' > sm3
sort -m sm1 sm2 | tr '\n' ','
printf '\n'
sort -m -u sm1 sm2 sm3 | tr '\n' ','
printf '\n'
printf 'z\nm\na\n' > smr1; printf 'y\na\n' > smr2
sort -m -r smr1 smr2 | tr '\n' ','
printf '\n'
sort -c sm1; echo "sc_ok=$?"
printf 'b\na\n' | sort -C; echo "sc_bad=$?"

# cut --complement and open-ended -fN-
printf 'a,b,c,d\nf1,f2\nonly1\n,x,y\na,b,\n' | cut -d, --complement -f2
echo "---"
printf 'a,b,c,d\nf1,f2\nonly1\n' | cut -d, -f3-
echo "---"
printf 'a,b,c,d\nf1,f2\nonly1\n' | cut -d, -s --complement -f2-3

# base64 -d (multi-line >32B AVX2 blocks, padding, invalid char inside 32B block, -i)
printf 'The quick brown fox jumps over the lazy dog 0123456789!@#$%%^&*()_+[]{}' | base64 -w 40 | base64 -d
echo
printf 'A!AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n' | base64 -d 2>/dev/null; echo "b64_bad1=$?"
printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA!AAA\n' | base64 -d >/dev/null 2>/dev/null; echo "b64_bad2=$?"
printf 'aGVsbG8=!\n' | base64 -d -i; echo

# sed s///gi & s///i (ASCII fast path + non-ASCII fallback)
printf 'Alpha beta ALPHA\nnohit\n' | sed 's/alpha/X/gi'
printf 'Alpha beta ALPHA\n' | sed 's/alpha/X/i'
printf 'café Alpha\n' | sed 's/alpha/X/gi'

# diff -y with tabs & custom width
printf 'a\tb\nsame\ndrop\n' > dy1
printf 'a\tB\nsame\n' > dy2
diff -y -W 24 dy1 dy2 | tr '\t' '_'

# jq FastProg: to_entries, .tags|map(op), raw @csv/@tsv + error fallbacks
printf '{"a":1,"a":2,"b":[3]}\n[10,20]\n' | jq -c 'to_entries'
printf '{"tags":["a","B"]}\n{"tags":[]}\n' | jq -c '.tags | map(ascii_upcase)'
printf '{"tags":["a","B"]}\n' | jq -c '.tags | map(ascii_downcase)'
printf '{"tags":[1,true,"x"]}\n' | jq -c '.tags | map(tostring)'
printf '{"tags":[1,"bad"]}\n' | jq -c '.tags | map(ascii_upcase)' 2>/dev/null; echo "fm_err=$?"
printf '%s\n%s\n' '{"id":1,"s":"a\"b","n":null,"ok":true}' '{"id":2,"s":"x\ty","n":5,"ok":false}' | jq -r '[.id, .s, .n, .ok] | @csv'
printf '%s\n%s\n' '{"id":1,"s":"a\"b","n":null,"ok":true}' '{"id":2,"s":"x\ty","n":5,"ok":false}' | jq -r '[.id, .s, .n, .ok] | @tsv'
printf '{"id":[1]}\n' | jq -r '[.id] | @csv' 2>/dev/null; echo "csv_err=$?"
"#,
        ],
        0,
        concat!(
            "41 5f 30 32 0a 61 5f 30 33 0a 42 5f 30 31 0a 62 5f 30 32 0a c3 89 0a c3 a9 0a\n",
            "a,b,c,c,e,f,\n",
            "a,b,c,d,e,f,\n",
            "z,y,m,a,a,\n",
            "sc_ok=0\n",
            "sc_bad=1\n",
            "a,c,d\n",
            "f1\n",
            "only1\n",
            ",y\n",
            "a,\n",
            "---\n",
            "c,d\n",
            "\n",
            "only1\n",
            "---\n",
            "a,d\n",
            "f1\n",
            "The quick brown fox jumps over the lazy dog 0123456789!@#$%^&*()_+[]{}\n",
            "b64_bad1=1\n",
            "b64_bad2=1\n",
            "hello\n",
            "X beta X\n",
            "nohit\n",
            "X beta ALPHA\n",
            "café X\n",
            "a_b  |_a_B\n",
            "same__same\n",
            "drop_   <\n",
            "[{\"key\":\"a\",\"value\":2},{\"key\":\"b\",\"value\":[3]}]\n",
            "[{\"key\":0,\"value\":10},{\"key\":1,\"value\":20}]\n",
            "[\"A\",\"B\"]\n",
            "[]\n",
            "[\"a\",\"b\"]\n",
            "[\"1\",\"true\",\"x\"]\n",
            "fm_err=5\n",
            "1,\"a\"\"b\",,true\n",
            "2,\"x\ty\",5,false\n",
            "1\ta\"b\t\ttrue\n",
            "2\tx\\ty\t5\tfalse\n",
            "csv_err=5\n",
        ),
    );
}

#[test]
fn v119_goal_r3_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. jq Round 3 additions: foreach (2 & 3 clauses), label/break (incl. through try),
    //    bsearch, combinations (0 & 1 arg), repeat, skip, ltrim/rtrim/trim, abs.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

printf '[1,2,3]' | jq -c '[foreach .[] as $x (0; . + $x)]'
printf '[1,2,3]' | jq -c '[foreach .[] as $x (0; . + $x; [., $x])]'
printf 'null' | jq -c '[label $out | range(10) | if . == 3 then break $out else . end]'
printf 'null' | jq -c '[label $out | range(5) | try (if . == 2 then break $out else . end) catch "caught"]'
printf '[1,2,3,5,6]' | jq -c '[bsearch(1), bsearch(3), bsearch(4), bsearch(0), bsearch(9)]'
printf '[[1,2],["a","b"]]' | jq -c '[combinations]'
printf '[[1,2],[]]' | jq -c '[combinations]'
printf '[0,1]' | jq -c '[combinations(2)]'
printf '1' | jq -c '[limit(4; repeat(. * 2))]'
printf '1' | jq -c '[repeat(if . < 8 then . * 2 else error("done") end)]'
printf 'null' | jq -c '[skip(2; range(5))]'
printf '%s\n' '"  hi\t\n "' | jq -c '[ltrim, rtrim, trim]'
printf '[-3.5, 4]' | jq -c 'map(abs)'
"#,
        ],
        0,
        concat!(
            "[1,3,6]\n",
            "[[1,1],[3,2],[6,3]]\n",
            "[0,1,2]\n",
            "[0,1]\n",
            "[0,2,-4,-1,-6]\n",
            "[[1,\"a\"],[1,\"b\"],[2,\"a\"],[2,\"b\"]]\n",
            "[]\n",
            "[[0,0],[0,1],[1,0],[1,1]]\n",
            "[2,4,8,16]\n",
            "[2,4,8]\n",
            "[2,3,4]\n",
            "[\"hi\\t\\n \",\"  hi\",\"hi\"]\n",
            "[3.5,4]\n",
        ),
    );

    // 2. Round 3 perf fast-path parity: awk pattern-only filter, !seen[$0]/[$k]++ & fallbacks,
    //    {s[$k]+=$v} / {s[$k]++} with END + NR/FNR/$0 + fallbacks, sort -f/-fr/-fu/-fs FoldRec,
    //    uniq -c/-ic/-d/-u/-z, jq raw compact to_entries + fallbacks.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# awk pattern-only filter + bare {print}
printf 'a,10\nb,95\nc,-5\nd,abc\ne,100\n' | awk -F, '$2 > 50'
printf 'a,10\nb,95\nc,100\n' | awk -F, '$2 >= 95 { print }'
printf 'a,err\nb,ok\nc,err\n' | awk -F, '$2 == "err"'

# awk !seen[$0]++ & !seen[$2]++ + BEGIN pre-populated fallback
printf 'x\ny\nx\nz\ny\n' | awk '!seen[$0]++' | tr '\n' ','
printf '\n'
printf '1,a\n2,b\n3,a\n4,c\n' | awk -F, '!seen[$2]++' | tr '\n' ';'
printf '\n'
printf 'x\ny\nz\n' | awk 'BEGIN{seen["x"]=1} !seen[$0]++' | tr '\n' ','
printf '\n'

# awk group agg {s[$2]+=$3} / {s[$2]++} / {s[$1]-=$2} + END NR/FNR/$0 + BEGIN scalar error fallback
printf '1,g2,10\n2,g1,2.5\n3,g2,-3\n4,g1,7.5\n5,g2,abc\n' > agg1.csv
printf '6,g3,4\n' > agg2.csv
awk -F, '{s[$2]+=$3} END{for(k in s) printf "%s=%g,", k, s[k]; printf "NR=%d,FNR=%d,last=%s\n", NR, FNR, $0}' agg1.csv agg2.csv
awk -F, '{c[$2]++} END{for(k in c) printf "%s:%d,", k, c[k]; print ""}' agg1.csv
printf 'a,5\na,2\n' | awk -F, 'BEGIN{s["a"]=10} {s[$1]+=$2} END{print "pre=" s["a"]}'
printf 'a,5\n' | awk -F, 'BEGIN{s=1} {s[$1]+=$2}' 2>/dev/null; echo "agg_scalar_err=$?"

# sort -f/-fr/-fu/-fs (FoldRec 16B prefix, >16B shared prefix, multi-file no trailing nl)
printf 'short_B\nshort_a\n0123456789abcdef_Z\n0123456789ABCDEF_a\n0123456789abcdef_A' > sf1
printf '0123456789abcdef_b\n' > sf2
sort -f sf1 sf2 | tr '\n' '|'
printf '\n'
sort -fu sf1 sf2 | tr '\n' '|'
printf '\n'
sort -fr sf1 sf2 | tr '\n' '|'
printf '\n'

# uniq -c/-ic/-d/-u/-z fast path
printf 'Alpha_01234567\nalpha_01234567\nBETA_01234567\nGamma_01234567\ngamma_01234567' | uniq -ic | awk '{print $1 ":" $2}' | tr '\n' ','
printf '\n'
printf 'a\na\nb\nc\nc\n' | uniq -d | tr '\n' ','
printf '\n'
printf 'a\na\nb\nc\nc\n' | uniq -u | tr '\n' ','
printf '\n'
printf 'x\0X\0y\0' | uniq -izc | tr '\0' '|' | awk '{gsub(/^ +/,""); print}'

# jq -c to_entries raw compact fast path + duplicate/escape/spaced/float fallbacks
printf '%s\n%s\n%s\n%s\n' \
  '{"id":1,"ok":true,"n":null,"tags":["t1","t2"]}' \
  '{}' \
  '{"a":1,"a":2,"s":"x\ny","arr":[1, 2],"f":1.5}' \
  '{"z":-0}' | jq -c 'to_entries'
"#,
        ],
        0,
        concat!(
            "b,95\n",
            "d,abc\n",
            "e,100\n",
            "b,95\n",
            "c,100\n",
            "a,err\n",
            "c,err\n",
            "x,y,z,\n",
            "1,a;2,b;4,c;\n",
            "y,z,\n",
            "g2=7,g1=10,g3=4,NR=6,FNR=1,last=6,g3,4\n",
            "g2:3,g1:2,\n",
            "pre=17\n",
            "agg_scalar_err=2\n",
            "0123456789ABCDEF_a|0123456789abcdef_A|0123456789abcdef_b|0123456789abcdef_Z|short_a|short_B|\n",
            "0123456789ABCDEF_a|0123456789abcdef_b|0123456789abcdef_Z|short_a|short_B|\n",
            "short_B|short_a|0123456789abcdef_Z|0123456789abcdef_b|0123456789abcdef_A|0123456789ABCDEF_a|\n",
            "2:Alpha_01234567,1:BETA_01234567,2:Gamma_01234567,\n",
            "a,c,\n",
            "b,\n",
            "2 x|      1 y|\n",
            "[{\"key\":\"id\",\"value\":1},{\"key\":\"ok\",\"value\":true},{\"key\":\"n\",\"value\":null},{\"key\":\"tags\",\"value\":[\"t1\",\"t2\"]}]\n",
            "[]\n",
            "[{\"key\":\"a\",\"value\":2},{\"key\":\"s\",\"value\":\"x\\ny\"},{\"key\":\"arr\",\"value\":[1,2]},{\"key\":\"f\",\"value\":1.5}]\n",
            "[{\"key\":\"z\",\"value\":-0}]\n",
        ),
    );
}

#[test]
fn v119_goal_r4_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. jq Round 4 additions: any/2, all/2, add/1, recurse/0..2, pick/1, destructuring `as`,
    //    date/time built-ins, halt / halt_error, --args / --jsonargs ($ARGS).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

printf 'null' | jq -c '[any(range(5); . == 3), any(range(5); . == 9), all(range(5); . < 5), all(range(5); . < 3)]'
printf 'null' | jq -c '[add(range(5)), add(empty), add("a","b")]'
printf '1' | jq -c '[recurse(. * 2; . < 10)]'
printf '{"a":{"a":{"b":1}}}' | jq -c '[recurse(.a? | values) | keys]'
printf '{"a":1,"b":2,"c":{"d":3,"e":4}}' | jq -c 'pick(.a, .c.d, .z)'
printf 'null' | jq -c '[10,20,30] as [$a, $b] | [$a, $b]'
printf '{"x":1,"y":2}' | jq -c '. as {$x, $y} | [$x, $y]'
printf '{"a":[7,8]}' | jq -c '. as {$a: [$b, $c]} | [$a, $b, $c]'
printf 'null' | jq -c 'reduce (["k1",2],["k2",3]) as [$k,$v] ({}; .[$k]=$v)'
printf 'null' | jq -c '[foreach ({"k":"a","n":1},{"k":"b","n":2}) as {$k,$n} (0; . + $n; [$k, .])]'
printf 'null' | jq -c '[(0 | todate), ("1970-01-01T00:00:00Z" | fromdate), (1700000000 | strftime("%Y-%m-%d %H:%M:%S %Z"))]'
printf 'null' | jq -c '[(0 | gmtime), ([2020,0,2,3,4,5,0,0] | mktime), ("2024-02-29 12:34:56" | strptime("%F %T") | mktime), (now | type)]'
printf 'null' | jq -c '1, halt, 2'; echo "halt_rc=$?"
printf '"boom"' | jq -c 'halt_error(7)' 2>herr.txt; echo "he_rc=$? msg=$(cat herr.txt)"
printf 'null' | jq -c --arg k val --argjson n 5 '$ARGS' --args a b
printf 'null' | jq -c '$ARGS.positional' --jsonargs 1 true '"hi"'
"#,
        ],
        0,
        concat!(
            "[true,false,true,false]\n",
            "[10,null,\"ab\"]\n",
            "[1,2,4,8]\n",
            "[[\"a\"],[\"a\"],[\"b\"]]\n",
            "{\"a\":1,\"c\":{\"d\":3},\"z\":null}\n",
            "[10,20]\n",
            "[1,2]\n",
            "[[7,8],7,8]\n",
            "{\"k1\":2,\"k2\":3}\n",
            "[[\"a\",1],[\"b\",3]]\n",
            "[\"1970-01-01T00:00:00Z\",0,\"2023-11-14 22:13:20 UTC\"]\n",
            "[[1970,0,1,0,0,0,4,0],1577934245,1709210096,\"number\"]\n",
            "1\n",
            "halt_rc=0\n",
            "he_rc=7 msg=boom\n",
            "{\"positional\":[\"a\",\"b\"],\"named\":{\"k\":\"val\",\"n\":5}}\n",
            "[1,true,\"hi\"]\n",
        ),
    );

    // 2. Round 4 perf fast-path parity: awk scalar agg + multi-array group agg,
    //    sh try_fast_param_assign (Substr/Case/Length + UTF-8/error fallbacks),
    //    paste 2-file & serial raw I/O, split -l raw I/O, jq FastRawPred / SelectField raw / regex cache.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# awk scalar agg & min/max + multi-array group agg
printf 'a,10\nb,007\nc,95\nd,-5\n' > sa1.csv
printf 'e,20\n' > sa2.csv
awk -F, 'BEGIN{s=100} {s+=$2; n++} END{printf "s=%g,n=%d,NR=%d,FNR=%d,last=%s\n", s, n, NR, FNR, $0}' sa1.csv sa2.csv
awk -F, '{if($2>mx) mx=$2; if(NR==1 || $2<mn) mn=$2} END{printf "mx=%s,mn=%s\n", mx, mn}' sa1.csv sa2.csv
printf 'a,-10\nb,-3\n' | awk -F, '{if($2>mx) mx=$2} END{printf "neg_mx=<%s>\n", mx}'
printf 'a,007\nb,2\n' | awk -F, '{if($2>mx) mx=$2} END{printf "lz_mx=<%s>\n", mx}'
printf '1,g2,10\n2,g1,4\n3,g2,20\n4,g1,6\n' | awk -F, '{s[$2]+=$3; c[$2]++} END{for(k in s) printf "%s=%g/%d,", k, s[k], c[k]; print ""}'

# sh try_fast_param_assign (Substr, Case, Length, UTF-8 & negative-len fallbacks)
s='AbCdEfGhIj_0123'
i=2; n=5
x=${s:3:4}; y=${s:i:n}; z=${s: -4}; u=${s^^}; l=${s,,}; f1=${s^}; f0=${s,}; tg=${s~~}; len=${#s}; w="p_${s,,}_q"
printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\n' "$x" "$y" "$z" "$u" "$l" "$f1" "$f0" "$tg" "$len" "$w"
u8='αβγδε'
u8s=${u8:1:3}; u8n=${#u8}
printf '%s|%s\n' "$u8s" "$u8n"
( bad=${s:3:-20} ) 2>/dev/null; echo "neg_slice_rc=$?"

# paste 2-file parallel (unequal, no trailing nl, NUL delim) & serial (cycling, empty)
printf 'a1\na2\na3' > p1.txt
printf 'b1\nb2\n' > p2.txt
paste -d: p1.txt p2.txt | tr '\n' '|'
printf '\n'
paste -d '\0' p1.txt p2.txt | tr '\n' '|'
printf '\n'
paste -s -d ',:' p1.txt
: > empty.txt
paste -s -d, empty.txt | wc -l

# split -l raw path
printf '1\n2\n3\n4\n5\n' | split -l 2 - sp_
printf '%s:' sp_aa sp_ab sp_ac; echo ""
cat sp_aa sp_ab sp_ac | tr '\n' ','
printf '\n'

# jq FastRawPred + extract_select_field_raw + SlurpFast SelectEqFieldAdd + regex cache
printf '%s\n%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"grp_1","score":60,"ok":true}' \
  '{"id":2,"grp":"grp_2","score":80,"ok":false}' \
  '{"id":3,"grp":"grp_3","score":40,"ok":true}' \
  '{"id":"hi","grp":"grp_1","score":90,"ok":true,"score":10}' \
  '{"id":5,"grp":"grp_5","score":75,"ok":true,"id":55}' \
  '{"grp":"grp_7","score":99,"ok":true}' > fq.jsonl
jq -c 'select(.score > 50 and .ok) | .id' fq.jsonl | tr '\n' ','
printf '\n'
jq -r 'select(.score > 50 and .ok) | .grp' fq.jsonl | tr '\n' ','
printf '\n'
jq -s -c '[.[] | select(.score > 50 and .ok) | .id] | add' fq.jsonl
jq -c 'select(.grp | test("^grp_[15]$")) | .id' fq.jsonl | tr '\n' ','
printf '\n'
jq -c '.grp |= gsub("grp_"; "G_") | .grp' fq.jsonl | tr '\n' ','
printf '\n'
"#,
        ],
        0,
        concat!(
            "s=227,n=5,NR=5,FNR=1,last=e,20\n",
            "mx=95,mn=-5\n",
            "neg_mx=<>\n",
            "lz_mx=<007>\n",
            "g2=30/2,g1=10/2,\n",
            "dEfG|CdEfG|0123|ABCDEFGHIJ_0123|abcdefghij_0123|AbCdEfGhIj_0123|abCdEfGhIj_0123|aBcDeFgHiJ_0123|15|p_abcdefghij_0123_q\n",
            "βγδ|5\n",
            "neg_slice_rc=1\n",
            "a1:b1|a2:b2|a3:|\n",
            "a1b1|a2b2|a3|\n",
            "a1,a2:a3\n",
            "1\n",
            "sp_aa:sp_ab:sp_ac:\n",
            "1,2,3,4,5,\n",
            "1,55,null,\n",
            "grp_1,grp_5,grp_7,\n",
            "56\n",
            "1,\"hi\",55,\n",
            "\"G_1\",\"G_2\",\"G_3\",\"G_1\",\"G_5\",\"G_7\",\n",
        ),
    );
}

#[test]
fn v119_goal_r5_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. New `readlink` applet (-f/-e/-m/-n/-z/-v and non-symlink exit 1) + jq Round 5 built-ins:
    //    map_values, IN/1..2, INDEX/1..2, JOIN/3..4, env, debug/stderr, input/inputs,
    //    tostream/fromstream, builtins, math (pow/log2/log10/exp/sin/cos/hypot/fmin/fmax).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

mkdir -p rl/sub
touch rl/sub/file.txt
readlink -f rl/sub/../sub/file.txt | sed 's|.*/rl/|rl/|'
readlink -m rl/sub/../missing/new.txt | sed 's|.*/rl/|rl/|'
readlink -e rl/no_such 2>/dev/null; echo "e_rc=$?"
readlink rl/sub/file.txt; echo "plain_rc=$?"
printf '<%s>\n' "$(readlink -fn rl/sub/file.txt | sed 's|.*/rl/|rl/|')"

printf '{"a":1,"b":2,"c":3}' | jq -c 'map_values(. + 1)'
printf '{"a":1,"b":2,"c":3}' | jq -c 'map_values(select(. > 1))'
printf '[1,2,3]' | jq -c 'map_values(. * 2)'
printf 'null' | jq -c '[(2 | IN(1,2,3)), (4 | IN(1,2,3)), IN(1,2; 2,3), IN(1,4; 2,3)]'
printf '[{"id":"a","v":1},{"id":"b","v":2}]' | jq -c 'INDEX(.id)'
printf '[{"id":"a","v":1},{"id":"b","v":2}]' | jq -c 'INDEX(.[]; .id)'
printf 'null' | jq -c '[JOIN({"a":10,"b":20}; ["a","b","c"][]; .)]'
printf 'null' | jq -c '[JOIN({"a":10,"b":20}; ["a","b"][]; .; {k:.[0], v:.[1]})]'
JQ_R5_V=ok5 jq -n -c 'env.JQ_R5_V'
printf '41' | jq -c 'debug | . + 1' 2>dbg.txt; cat dbg.txt
printf '1\n2\n3\n' | jq -n -c '[inputs]'
printf '10\n20\n30\n' | jq -n -c 'input as $h | [$h, [inputs]]'
printf '{"a":[1,2]}' | jq -c '[tostream]'
printf '{"a":[1,2]}' | jq -c 'fromstream(tostream)'
printf 'null' | jq -c '[pow(2; 10), (8 | log2), (1000 | log10), hypot(3; 4), fmin(5; 2), fmax(5; 2)]'
printf 'null' | jq -c 'builtins | index("map_values/1") | . >= 0'
"#,
        ],
        0,
        concat!(
            "rl/sub/file.txt\n",
            "rl/missing/new.txt\n",
            "e_rc=1\n",
            "plain_rc=1\n",
            "<rl/sub/file.txt>\n",
            "{\"a\":2,\"b\":3,\"c\":4}\n",
            "{\"b\":2,\"c\":3}\n",
            "[2,4,6]\n",
            "[true,false,true,false]\n",
            "{\"a\":{\"id\":\"a\",\"v\":1},\"b\":{\"id\":\"b\",\"v\":2}}\n",
            "{\"a\":{\"id\":\"a\",\"v\":1},\"b\":{\"id\":\"b\",\"v\":2}}\n",
            "[[\"a\",10],[\"b\",20],[\"c\",null]]\n",
            "[{\"k\":\"a\",\"v\":10},{\"k\":\"b\",\"v\":20}]\n",
            "\"ok5\"\n",
            "42\n",
            "[\"DEBUG:\",41]\n",
            "[1,2,3]\n",
            "[10,[20,30]]\n",
            "[[[\"a\",0],1],[[\"a\",1],2],[[\"a\",1]],[[\"a\"]]]\n",
            "{\"a\":[1,2]}\n",
            "[1024,3,3,5,2,5]\n",
            "true\n",
        ),
    );

    // 2. Round 5 perf fast-path parity: default IFS fast path for `printf -v` & `[ $a -lt $b ]`
    //    (plus custom IFS fallback), `sort -n` exact decimal floats + >14-digit ties,
    //    jq `|=` UpdateChain (`ascii_upcase`, `ltrimstr`, `gsub`, non-string error),
    //    `StrPred` (`startswith`/`endswith`/`contains` + missing-field error),
    //    `FieldLen` (`.tags | length` on array/string/null/object/escaped/duplicate),
    //    and `SlurpFast::GroupByAgg` (`group_by | map({g, n, sum, avg})`).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# default IFS fast paths + custom IFS fallback
i=0; while [ $i -lt 5 ]; do printf -v out '%s:%d' k $i; ((i++)); done; echo "$out:$i"
IFS=:; x="a:b"; printf -v out '%s|%s' $x; unset IFS; echo "$out"

# sort -n floats (<=14 digits exact fast path + >14 digits tie-break + negative zero)
printf '1.5 a\n-2.25 b\n.5 c\n-0.0 d\n0.0 e\n1.000000000000002 f\n1.000000000000001 g\n' | sort -n | tr '\n' '|'
printf '\n'

# jq |= UpdateChain + StrPred + FieldLen + GroupByAgg
printf '%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"grp_1","score":10,"tags":["a","b"]}' \
  '{"id":2,"grp":"grp_2","score":20,"tags":"héllo"}' \
  '{"id":3,"grp":"grp_1","score":30,"tags":[]}' \
  '{"id":4,"grp":"grp_2","score":40}' > r5.jsonl
jq -c '.grp |= ascii_upcase | .grp |= ltrimstr("GRP_")' r5.jsonl | tr '\n' '|'
printf '\n'
jq -c '.grp |= gsub("grp_"; "G_")' r5.jsonl | tr '\n' '|'
printf '\n'
printf '{"grp":123}' | jq -c '.grp |= ascii_upcase' 2>/dev/null; echo "up_err=$?"
jq -c 'select(.grp | startswith("grp_1")) | .id' r5.jsonl | tr '\n' ','
printf '\n'
jq -c 'select(.grp | endswith("_2")) | .id' r5.jsonl | tr '\n' ','
printf '\n'
jq -c 'select(.grp | contains("p_2")) | .id' r5.jsonl | tr '\n' ','
printf '\n'
printf '{"id":1}' | jq -c 'select(.grp | startswith("x")) | .id' 2>/dev/null; echo "sw_err=$?"
jq -c '.tags | length' r5.jsonl | tr '\n' ','
printf '\n'
printf '{"t":"a\\nb"}\n{"t":{"x":1,"y":2}}\n{"t":[1],"t":[1,2,3]}\n' | jq -c '.t | length' | tr '\n' ','
printf '\n'
jq -s -c 'group_by(.grp) | map({g:.[0].grp, n:length, sum:(map(.score)|add), avg:((map(.score)|add)/length)})' r5.jsonl
"#,
        ],
        0,
        concat!(
            "k:4:5\n",
            "a|b\n",
            "-2.25 b|-0.0 d|0.0 e|.5 c|1.000000000000001 g|1.000000000000002 f|1.5 a|\n",
            "{\"id\":1,\"grp\":\"1\",\"score\":10,\"tags\":[\"a\",\"b\"]}|{\"id\":2,\"grp\":\"2\",\"score\":20,\"tags\":\"héllo\"}|{\"id\":3,\"grp\":\"1\",\"score\":30,\"tags\":[]}|{\"id\":4,\"grp\":\"2\",\"score\":40}|\n",
            "{\"id\":1,\"grp\":\"G_1\",\"score\":10,\"tags\":[\"a\",\"b\"]}|{\"id\":2,\"grp\":\"G_2\",\"score\":20,\"tags\":\"héllo\"}|{\"id\":3,\"grp\":\"G_1\",\"score\":30,\"tags\":[]}|{\"id\":4,\"grp\":\"G_2\",\"score\":40}|\n",
            "up_err=5\n",
            "1,3,\n",
            "2,4,\n",
            "2,4,\n",
            "sw_err=5\n",
            "2,5,0,0,\n",
            "3,2,3,\n",
            "[{\"g\":\"grp_1\",\"n\":2,\"sum\":40,\"avg\":20},{\"g\":\"grp_2\",\"n\":2,\"sum\":60,\"avg\":30}]\n",
        ),
    );
}

#[test]
fn v119_goal_r6_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. awk NR/FNR fast field-emit paths (single/multi-file, NR>1, NR range, FNR>1, BEGIN{NR=5}).
    w.write("a1.csv", "h1,h2,h3\nx1,y1,z1\nx2,y2,z2\n");
    w.write("a2.csv", "h1,h2,h3\np1,q1,r1\np2,q2,r2\n");
    w.check(
        &[
            "-c",
            r#"
awk -F, '{print NR, $2}' a1.csv
awk -F, '{printf "%02d:%02d:%s\n", NR, FNR, $1}' a1.csv a2.csv
awk -F, 'NR > 1 {print $2}' a1.csv
awk -F, 'NR >= 2 && NR <= 4 {print NR ":" $0}' a1.csv a2.csv
awk -F, 'FNR > 1 {print NR, FNR, $1}' a1.csv a2.csv
awk -F, 'BEGIN{NR=5} {print NR, $1}' a1.csv
"#,
        ],
        0,
        concat!(
            "1 h2\n2 y1\n3 y2\n",
            "01:01:h1\n02:02:x1\n03:03:x2\n04:01:h1\n05:02:p1\n06:03:p2\n",
            "y1\ny2\n",
            "2:x1,y1,z1\n3:x2,y2,z2\n4:h1,h2,h3\n",
            "2 2 x1\n3 3 x2\n5 2 p1\n6 3 p2\n",
            "6 h1\n7 x1\n8 x2\n",
        ),
    );

    // 2. sed anchored delimited capture fast path (ERE/BRE, empty fields, no-match, +, &, trailing $, UTF-8).
    w.check(
        &[
            "-c",
            r#"
printf 'a,b,c\nno_delim\n,x,y\n,,\n你,好,世界\n' | sed -E 's/^([^,]*),([^,]*),.*/\2:\1/'
printf 'k1:v1\nk2:v2:extra\n:v3\n' | sed -E 's/^([^:]*):([^:]*)$/\2=\1/'
printf 'a,b,c\n,b,c\nx,,z\n' | sed -E 's/^([^,]+),([^,]+),.*/\2-\1/'
printf 'u1,g1,rest\n' | sed -E 's/^([^,]*),([^,]*),.*/[\2|\1|&]/'
printf 'a,b,c\n' | sed 's/^\([^,]*\),\([^,]*\),.*/\2:\1/'
"#,
        ],
        0,
        concat!(
            "b:a\nno_delim\nx:\n:\n好:你\n",
            "v1=k1\nk2:v2:extra\nv3=\n",
            "b-a\n,b,c\nx,,z\n",
            "[g1|u1|u1,g1,rest]\n",
            "b:a\n",
        ),
    );

    // 3. shell assoc & indexed array zero-alloc arithmetic set_key/set_var + empty-key / readonly guards.
    w.check(
        &[
            "-c",
            r#"
declare -A m
for k in a b a c a b; do ((m[$k]++)); done
((m[a]+=10))
echo "assoc=${m[a]}:${m[b]}:${m[c]}"
a=(10 20)
((a[1]++)); ((a[5]+=3))
echo "arr=${a[0]}:${a[1]}:${a[5]}"
(declare -A m2; e=""; ((m2[$e]++)) 2>/dev/null; echo "empty_rc=$?")
(readonly -A ro=([a]=1); ((ro[a]++)) 2>/dev/null; echo "ro_rc=$?")
"#,
        ],
        0,
        concat!(
            "assoc=13:2:1\n",
            "arr=10:21:3\n",
            "empty_rc=1\n",
            "ro_rc=1\n",
        ),
    );

    // 4. jq R6 fast paths & fallbacks: ObjProj raw, StrInterp raw, MapValuesNum raw+eval, SubLit memmem.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin

# ObjProj raw + edge fallbacks (missing key, escaped val/key, duplicate key, non-canon float, empty, -S, pretty)
printf '%s\n%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":42,"extra":[1,2]}' \
  '{"id":2}' \
  '{"id":3,"grp":"a\nb","score":1.0}' \
  '{"\u0069d":4,"grp":"g4","score":9}' \
  '{"id":1,"id":5,"grp":"g5","score":0}' \
  '{}' | jq -c '{id,grp,score}'
printf '{"b":2,"a":1}\n' | jq -c -S '{b,a}'

# StrInterp raw + edge fallbacks (plain, missing, array, bool/null, escaped val, dup key, non-raw)
printf '%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":42}' \
  '{"id":2,"grp":true,"score":null}' \
  '{"id":3,"grp":["x","y"],"score":false}' \
  '{"id":4,"grp":"hi\nthere","score":1.0}' \
  '{"id":1,"id":5,"grp":"g5"}' | jq -r '"\(.id):\(.grp):\(.score)"'
printf '{"id":7,"grp":"ok"}\n' | jq '"\(.id):\(.grp)"'

# MapValuesNum raw + eval (add/mul/sub/div, -0, floats, empty, arrays, dup keys, null+1, errors, -S)
printf '{"a":1,"b":-2,"c":0}\n{}\n{"a":1.5,"b":2.25}\n{"a":1,"a":10}\n{"a":null,"b":3}\n' | jq -c 'map_values(. + 1)'
printf '{"a":0,"b":3}\n' | jq -c 'map_values(. * -1)'
printf '{"a":10,"b":4}\n' | jq -c 'map_values(10 - .)'
printf '{"a":5,"b":2}\n' | jq -c 'map_values(. / 2)'
printf '[1,2,3]\n' | jq -c 'map_values(. * 2)'
printf '{"b":1,"a":2}\n' | jq -c -S 'map_values(. + 1)'
printf '{"a":"str"}\n' | jq -c 'map_values(. + 1)' 2>/dev/null; echo "mv_str_rc=$?"
printf '{"a":1}\n' | jq -c 'map_values(. / 0)' 2>/dev/null; echo "mv_div0_rc=$?"

# SubLit plain-literal memmem + regex meta fallback
printf '{"g":"grp_1_grp_2"}\n{"g":"no_match"}\n{"g":"你好_世界_你好"}\n' | jq -c '.g |= gsub("grp_"; "G_") | .g |= gsub("你好"; "HI")'
printf '{"g":"aaab"}\n' | jq -c '.g |= sub("a"; "X")'
printf '{"g":"grp_123"}\n' | jq -c '.g |= gsub("grp_[0-9]+"; "G")'
"#,
        ],
        0,
        concat!(
            "{\"id\":1,\"grp\":\"g1\",\"score\":42}\n",
            "{\"id\":2,\"grp\":null,\"score\":null}\n",
            "{\"id\":3,\"grp\":\"a\\nb\",\"score\":1.0}\n",
            "{\"id\":4,\"grp\":\"g4\",\"score\":9}\n",
            "{\"id\":5,\"grp\":\"g5\",\"score\":0}\n",
            "{\"id\":null,\"grp\":null,\"score\":null}\n",
            "{\"a\":1,\"b\":2}\n",
            "1:g1:42\n",
            "2:true:null\n",
            "3:[\"x\",\"y\"]:false\n",
            "4:hi\nthere:1.0\n",
            "5:g5:null\n",
            "\"7:ok\"\n",
            "{\"a\":2,\"b\":-1,\"c\":1}\n",
            "{}\n",
            "{\"a\":2.5,\"b\":3.25}\n",
            "{\"a\":11}\n",
            "{\"a\":1,\"b\":4}\n",
            "{\"a\":-0,\"b\":-3}\n",
            "{\"a\":0,\"b\":6}\n",
            "{\"a\":2.5,\"b\":1}\n",
            "[2,4,6]\n",
            "{\"a\":3,\"b\":2}\n",
            "mv_str_rc=5\n",
            "mv_div0_rc=5\n",
            "{\"g\":\"G_1_G_2\"}\n",
            "{\"g\":\"no_match\"}\n",
            "{\"g\":\"HI_世界_HI\"}\n",
            "{\"g\":\"Xaab\"}\n",
            "{\"g\":\"G\"}\n",
        ),
    );
}

#[test]
fn v1110_goal_r1_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. printf %()T default %X format + readlink -n multi-arg warning (incl. -q/-s).
    w.check(
        &[
            "-c",
            r#"
TZ=UTC printf '<%()T><%()T><%(%Y)T>\n' 0 1700000000 0
mkdir -p rld
touch rld/a rld/b
printf '<%s>\n' "$(readlink -fn rld/a 2>e0 | sed 's|.*/rld/|rld/|')"
test -s e0 && echo E0_BAD || echo E0_OK
readlink -fn rld/a rld/b 2>e1 | sed 's|.*/rld/|rld/|' | tr '\n' '|'
echo
grep -c 'ignoring --no-newline with multiple arguments' e1
readlink -fnq rld/a rld/b 2>e2 >/dev/null
grep -c 'ignoring --no-newline with multiple arguments' e2
readlink -fns rld/a rld/b 2>e3 >/dev/null
grep -c 'ignoring --no-newline with multiple arguments' e3
"#,
        ],
        0,
        concat!(
            "<00:00:00><22:13:20><1970>\n",
            "<rld/a>\n",
            "E0_OK\n",
            "rld/a|rld/b|\n",
            "1\n",
            "1\n",
            "1\n",
        ),
    );

    // 2. wc -m SWAR UTF-8 counting (ASCII, 2/3/4-byte UTF-8, invalid UTF-8 ignored, >4 KiB boundary).
    let mut big_u8 = "aé你🚀".repeat(1200); // 4800 chars, crosses 4 KiB buffer boundary mid-sequence
    big_u8.push('\n');
    w.write("big_u8.txt", &big_u8);
    w.check(
        &[
            "-c",
            r#"
LC_ALL=C.UTF-8 wc -m big_u8.txt | awk '{print $1}'
printf 'hi\xff世界\x80\n' | LC_ALL=C.UTF-8 wc -m | awk '{print $1}'
"#,
        ],
        0,
        "4801\n5\n",
    );

    // 3. sed ChunkThreeClassDelimCap: 3-group delimited class captures (normal, /g, UTF-8, case, non-match, diff delims).
    w.check(
        &[
            "-c",
            r#"
printf '12,grp_1,99,rest\nno_match\npfx 7,你_好,42 sfx\n' | sed -E 's/([0-9]+),([^,]+),([0-9]+)/\2=\1(\3)/'
printf '1,a,2 3,b,4\n' | sed -E 's/([0-9]+),([a-z]+),([0-9]+)/[\3:\2:\1]/g'
printf '10:foo,20\n10:a:b,30\n10:bad\n' | sed -E 's/([0-9]+):([^,]+),([0-9]+)/\U\2\E(\1+\3)/'
"#,
        ],
        0,
        concat!(
            "grp_1=12(99),rest\n",
            "no_match\n",
            "pfx 你_好=7(42) sfx\n",
            "[2:a:1] [4:b:3]\n",
            "FOO(10+20)\n",
            "A:B(10+30)\n",
            "10:bad\n",
        ),
    );

    // 4. awk field sub/gsub in try_fast_field_emit + 2-file hash join (incl. anti-join, dup key, empty file 1, single file).
    w.write("hj_map.csv", "k1,old\nk1,v1\nk3,v3\n");
    w.write("hj_data.csv", "k1,d1\nk2,d2\nk3,d3\n");
    w.write("hj_empty.csv", "");
    w.check(
        &[
            "-c",
            r#"
printf '1,grp_1_grp_2,10\n2,none,20\n' | awk -F, '{gsub(/grp_/, "G_", $2); print $1,$2,$3}'
printf '1,aaab,10\n' | awk -F, '{sub(/a/, "X", $2); print $1,$2}'
printf '1,foo,10\n' | awk -F, '{gsub(/o/, "[&]", $2); print $2}'
printf '1,aa,10\n' | awk -F, -v OFS='|' '{gsub(/a/, "X", $2); print $0}'
awk -F, 'NR==FNR{a[$1]=$2; next} $1 in a{print $0, a[$1]}' hj_map.csv hj_data.csv
awk -F, 'NR==FNR{a[$1]=$2; next} !($1 in a){print $1 ":" $2}' hj_map.csv hj_data.csv
awk -F, 'NR==FNR{a[$1]=$2; next} $1 in a{print $0, a[$1]}' hj_empty.csv hj_map.csv hj_data.csv
awk -F, 'NR==FNR{a[$1]=$2; next} $1 in a{print $0}' hj_map.csv
"#,
        ],
        0,
        concat!(
            "1 G_1_G_2 10\n",
            "2 none 20\n",
            "1 Xaab\n",
            "f[o][o]\n",
            "1|XX|10\n",
            "k1,d1 v1\n",
            "k3,d3 v3\n",
            "k2:d2\n",
            "k1,d1 v1\n",
            "k3,d3 v3\n",
        ),
    );

    // 5. jq SlurpFast::SelectCount + FastRawPred in ObjProj & StrInterp (incl. edge fallbacks).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '%s\n%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"grp_1","score":60,"ok":true}' \
  '{"id":2,"grp":"grp_2","score":40,"ok":false}' \
  '{"id":3,"grp":"grp_3","score":80,"ok":true}' \
  '{"id":4,"grp":"a\nb","score":90,"ok":true}' \
  '{"\u0069d":5,"grp":"grp_5","score":70,"ok":true}' \
  '{"id":6,"score":95,"ok":true}' > r1.jsonl
jq -s -c 'map(select(.ok)) | length' r1.jsonl
jq -s -c '[.[] | select(.score > 50 and .ok)] | length' r1.jsonl
jq -s -c 'map(select(.grp | startswith("grp_"))) | length' <(head -n 3 r1.jsonl)
jq -c 'select(.score > 50) | {id, grp, score}' r1.jsonl | tr '\n' '|'
echo
jq -c -S 'select(.score > 65 and .ok) | {score, id}' r1.jsonl | tr '\n' '|'
echo
jq -r 'select(.score > 50) | "\(.id):\(.grp):\(.score)"' r1.jsonl | tr '\n' '|'
echo
printf '{"id":1}\n[1,2]\n' | jq -s -c 'map(select(.ok)) | length' 2>/dev/null; echo "arr_err=$?"
printf '{"id":1}\n' | jq -s -c 'map(select(.grp | startswith("g"))) | length' 2>/dev/null; echo "str_err=$?"
"#,
        ],
        0,
        concat!(
            "5\n",
            "5\n",
            "3\n",
            "{\"id\":1,\"grp\":\"grp_1\",\"score\":60}|{\"id\":3,\"grp\":\"grp_3\",\"score\":80}|{\"id\":4,\"grp\":\"a\\nb\",\"score\":90}|{\"id\":5,\"grp\":\"grp_5\",\"score\":70}|{\"id\":6,\"grp\":null,\"score\":95}|\n",
            "{\"id\":3,\"score\":80}|{\"id\":4,\"score\":90}|{\"id\":5,\"score\":70}|{\"id\":6,\"score\":95}|\n",
            "1:grp_1:60|3:grp_3:80|4:a|b:90|5:grp_5:70|6:null:95|\n",
            "arr_err=5\n",
            "str_err=5\n",
        ),
    );
}

#[test]
fn v1110_goal_r2_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. jq 1.7 compat: del(.. | nulls), (.. | strings) |= ..., path(.. | numbers),
    //    if/then/else path expr, @urid, and trimstr(s).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '{"a":1,"b":null,"c":{"d":null,"e":[1,null,2,null],"f":"hi"}}\n' | jq -c 'del(.. | nulls)'
printf '{"a":"ab","b":["cd",3,{"e":"fg"}]}\n' | jq -c '(.. | strings) |= ascii_upcase'
printf '{"a":[1,{"b":2}]}\n' | jq -c '[path(.. | numbers)]'
printf '{"flag":true,"a":1,"b":2}\n{"flag":false,"a":1,"b":2}\n' | jq -c 'del(if .flag then .a else .b end)'
printf '"hello%%20world%%2B%%E4%%B8%%96"\n' | jq -c '@urid'
printf '"a+b c/d?e=1"\n' | jq -c '@uri | @urid'
printf '"%%GG"\n' | jq -c '@urid' 2>/dev/null; echo "bad_hex=$?"
printf '"%%FF"\n' | jq -c '@urid' 2>/dev/null; echo "bad_utf8=$?"
printf '123\n' | jq -c '@urid' 2>/dev/null; echo "non_str=$?"
printf '"xxhelloxx"\n"xxx"\n"hello"\n123\n' | jq -c 'trimstr("xx")'
"#,
        ],
        0,
        concat!(
            "{\"a\":1,\"c\":{\"e\":[1,2],\"f\":\"hi\"}}\n",
            "{\"a\":\"AB\",\"b\":[\"CD\",3,{\"e\":\"FG\"}]}\n",
            "[[\"a\",0],[\"a\",1,\"b\"]]\n",
            "{\"flag\":true,\"b\":2}\n",
            "{\"flag\":false,\"a\":1}\n",
            "\"hello world+世\"\n",
            "\"a+b c/d?e=1\"\n",
            "bad_hex=5\n",
            "bad_utf8=5\n",
            "non_str=5\n",
            "\"hello\"\n",
            "\"x\"\n",
            "\"hello\"\n",
            "123\n",
        ),
    );

    // 2. jq perf fast paths: SortByFieldSlice+reverse (tie-breaking parity),
    //    select(pred)|update/del (incl. overlap & duplicate-key fallback),
    //    select(pred)|@csv/@tsv, and .field[] raw array iteration.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":50,"ok":true,"tags":["a","b"]}' \
  '{"id":2,"grp":"g2","score":80,"ok":false,"tags":[]}' \
  '{"id":3,"grp":"g3","score":80,"ok":true,"tags":["c\nd","e"]}' \
  '{"id":4,"grp":"g4","score":30,"ok":true,"tags":["f"]}' \
  '{"id":5,"grp":"g5","score":90,"ok":false,"ok":true,"tags":["g"]}' > r2.jsonl
jq -s -c 'sort_by(.score) | reverse | .[:3]' r2.jsonl | jq -c 'map(.id)'
jq -s -c 'sort_by(.score) | reverse | .[-2:]' r2.jsonl | jq -c 'map(.id)'
jq -s -c '(sort_by(.score) | reverse) | .[:2]' r2.jsonl | jq -c 'map(.id)'
jq -c 'select(.ok) | .score += 10' r2.jsonl | tr '\n' '|' ; echo
jq -c 'select(.score > 50) | .score += 5' r2.jsonl | tr '\n' '|' ; echo
jq -c 'select(.ok) | del(.tags, .ok)' r2.jsonl | tr '\n' '|' ; echo
jq -c 'select(.ok) | del(.ok)' r2.jsonl | tr '\n' '|' ; echo
jq -r 'select(.score >= 50) | [.id, .grp, .score] | @csv' r2.jsonl | tr '\n' '|' ; echo
jq -r 'select(.score >= 80) | [.id, .grp, .score] | @tsv' r2.jsonl | tr '\n' '|' ; echo
jq -r '.tags[]' r2.jsonl | tr '\n' '|' ; echo
printf '{"tags":[]}\n' | jq -e -r '.tags[]'; echo "empty_e=$?"
printf '{"id":1}\n' | jq -r '.tags[]?' ; echo "opt_rc=$?"
printf '{"id":1}\n' | jq -r '.tags[]' 2>/dev/null; echo "miss_rc=$?"
printf '{"tags":["x"],"tags":["y"]}\n' | jq -r '.tags[]'
"#,
        ],
        0,
        concat!(
            "[5,3,2]\n",
            "[1,4]\n",
            "[5,3]\n",
            "{\"id\":1,\"grp\":\"g1\",\"score\":60,\"ok\":true,\"tags\":[\"a\",\"b\"]}|{\"id\":3,\"grp\":\"g3\",\"score\":90,\"ok\":true,\"tags\":[\"c\\nd\",\"e\"]}|{\"id\":4,\"grp\":\"g4\",\"score\":40,\"ok\":true,\"tags\":[\"f\"]}|{\"id\":5,\"grp\":\"g5\",\"score\":100,\"ok\":true,\"tags\":[\"g\"]}|\n",
            "{\"id\":2,\"grp\":\"g2\",\"score\":85,\"ok\":false,\"tags\":[]}|{\"id\":3,\"grp\":\"g3\",\"score\":85,\"ok\":true,\"tags\":[\"c\\nd\",\"e\"]}|{\"id\":5,\"grp\":\"g5\",\"score\":95,\"ok\":true,\"tags\":[\"g\"]}|\n",
            "{\"id\":1,\"grp\":\"g1\",\"score\":50}|{\"id\":3,\"grp\":\"g3\",\"score\":80}|{\"id\":4,\"grp\":\"g4\",\"score\":30}|{\"id\":5,\"grp\":\"g5\",\"score\":90}|\n",
            "{\"id\":1,\"grp\":\"g1\",\"score\":50,\"tags\":[\"a\",\"b\"]}|{\"id\":3,\"grp\":\"g3\",\"score\":80,\"tags\":[\"c\\nd\",\"e\"]}|{\"id\":4,\"grp\":\"g4\",\"score\":30,\"tags\":[\"f\"]}|{\"id\":5,\"grp\":\"g5\",\"score\":90,\"tags\":[\"g\"]}|\n",
            "1,\"g1\",50|2,\"g2\",80|3,\"g3\",80|5,\"g5\",90|\n",
            "2\tg2\t80|3\tg3\t80|5\tg5\t90|\n",
            "a|b|c|d|e|f|g|\n",
            "empty_e=4\n",
            "opt_rc=0\n",
            "miss_rc=5\n",
            "y\n",
        ),
    );

    // 3. awk split fast path (single-byte, multi-byte lit, ws " ", / / regex, n=split, empty field).
    w.check(
        &[
            "-c",
            r#"
printf '1,grp_42,100\n2,,200\n3,a_b_c,300\n' | awk -F, '{split($2, p, "_"); print $1, p[2], $3}'
printf '1,a::b::c,9\n2,,8\n' | awk -F, '{n=split($2, p, "::"); printf "%s:%d:%s\n", $1, n, p[2]}'
printf '1,  x   y  \n' | awk -F, '{n=split($2, p, " "); print n, p[1], p[2]}'
printf '1, a b\n' | awk -F, '{n=split($2, p, / /); print n, "<" p[1] ">", p[2]}'
"#,
        ],
        0,
        concat!(
            "1 42 100\n",
            "2  200\n",
            "3 b 300\n",
            "1:3:b\n",
            "2:0:\n",
            "2 x y\n",
            "3 <> a\n",
        ),
    );

    // 4. Shell assoc-write & array-push fast paths (incl. attributes, nounset, readonly).
    w.check(
        &[
            "-c",
            r#"
declare -A m
i=0
while ((i<20)); do k="k$((i%5))"; m[$k]="v$i"; ((i++)); done
echo "assoc:${m[k0]}:${m[k4]}:${#m[@]}"
a=()
i=0
while ((i<10)); do a+=("x$i"); ((i++)); done
echo "arr:${#a[@]}:${a[0]}:${a[9]}"
declare -u ua=(); ua+=("abc"); echo "up:${ua[0]}"
declare -i ia=(); ia+=("2+3"); echo "int:${ia[0]}"
(set -u; declare -A um; um[a]="p$UNDEF_VAR_R2") 2>/dev/null; echo "nounset_rc=$?"
(declare -rA rm=([a]=1); rm[a]="v2") 2>/dev/null; echo "ro_rc=$?"
"#,
        ],
        0,
        concat!(
            "assoc:v15:v19:5\n",
            "arr:10:x0:x9\n",
            "up:ABC\n",
            "int:5\n",
            "nounset_rc=1\n",
            "ro_rc=1\n",
        ),
    );
}

#[test]
fn v1110_goal_r3_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. jq 1.7 toboolean + SelectOnly + FieldJoin + SlurpFast (max_by/min_by/map|max/min/avg) + RawSplitObjPlan.
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf 'true\nfalse\n"true"\n"false"\n' | jq -c 'toboolean' | tr '\n' ',' ; echo
printf '"yes"\n' | jq -c 'toboolean' 2>/dev/null; echo "tb_str=$?"
printf '1\n' | jq -c 'toboolean' 2>/dev/null; echo "tb_num=$?"
printf 'null\n' | jq -c 'toboolean' 2>/dev/null; echo "tb_null=$?"

printf '%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":50,"ok":true,"tags":["a","b"]}' \
  '{"id":2,"grp":"g2","score":80,"ok":false,"tags":[]}' \
  '{ "id": 3, "grp": "g3", "score": 80, "ok": true, "tags": [1, null, true, "x\ny"] }' \
  '{"id":4,"grp":"g4","score":50,"ok":false,"ok":true,"tags":["d"]}' \
  '{}' > r3.jsonl
jq -c 'select(.ok)' r3.jsonl | tr '\n' '|' ; echo
jq -c 'select(.score > 50)' r3.jsonl | tr '\n' '|' ; echo
jq -r '.tags | join(",")' <(head -n 4 r3.jsonl) | tr '\n' '|' ; echo
jq -c '.tags | join("-")' <(head -n 2 r3.jsonl) | tr '\n' '|' ; echo
printf '{"tags":["a"],"tags":["b","c"]}\n' | jq -r '.tags | join(",")'
printf '{"id":1}\n' | jq -r '.tags | join(",")' 2>/dev/null; echo "join_miss=$?"
jq -s -c 'max_by(.score).id' <(head -n 4 r3.jsonl)
jq -s -c 'max_by(.score)' <(head -n 4 r3.jsonl) | jq -c '.id'
jq -s -c 'min_by(.score)' <(head -n 4 r3.jsonl) | jq -c '.id'
printf '' | jq -s -c 'max_by(.score)'
printf '' | jq -s -c 'min_by(.score)'
jq -s -c 'map(.score) | max' <(head -n 4 r3.jsonl)
jq -s -c 'map(.score) | min' <(head -n 4 r3.jsonl)
jq -s -c 'map(.score) | add / length' <(head -n 4 r3.jsonl)
printf '' | jq -s -c 'map(.score) | add / length' 2>/dev/null; echo "avg_empty=$?"

printf '1,grp_1,42\n2,"q",100\n\n3,grp_3,-5\r\n' | jq -R -c 'split(",") | {id: .[0], grp: .[1], last: .[-1]}' | tr '\n' '|' ; echo
printf '1,grp_1,42\n2,grp_2,bad\n' | jq -R -c 'split(",") | {id: (.[0] | tonumber), v: (.[2] | tonumber)}' 2>/dev/null; echo "tonum_rc=$?"
"#,
        ],
        0,
        concat!(
            "true,false,true,false,\n",
            "tb_str=5\n",
            "tb_num=5\n",
            "tb_null=5\n",
            "{\"id\":1,\"grp\":\"g1\",\"score\":50,\"ok\":true,\"tags\":[\"a\",\"b\"]}|{\"id\":3,\"grp\":\"g3\",\"score\":80,\"ok\":true,\"tags\":[1,null,true,\"x\\ny\"]}|{\"id\":4,\"grp\":\"g4\",\"score\":50,\"ok\":true,\"tags\":[\"d\"]}|\n",
            "{\"id\":2,\"grp\":\"g2\",\"score\":80,\"ok\":false,\"tags\":[]}|{\"id\":3,\"grp\":\"g3\",\"score\":80,\"ok\":true,\"tags\":[1,null,true,\"x\\ny\"]}|\n",
            "a,b||1,,true,x|y|d|\n",
            "\"a-b\"|\"\"|\n",
            "b,c\n",
            "join_miss=5\n",
            "3\n",
            "3\n",
            "1\n",
            "null\n",
            "null\n",
            "80\n",
            "50\n",
            "65\n",
            "avg_empty=5\n",
            "{\"id\":\"1\",\"grp\":\"grp_1\",\"last\":\"42\"}|{\"id\":\"2\",\"grp\":\"\\\"q\\\"\",\"last\":\"100\"}|{\"id\":null,\"grp\":null,\"last\":null}|{\"id\":\"3\",\"grp\":\"grp_3\",\"last\":\"-5\"}|\n",
            "{\"id\":1,\"v\":42}\ntonum_rc=5\n",
        ),
    );

    // 2. awk field rewrite + field arithmetic fast paths (incl. OFS!=FS, NF extension, OFMT, non-numeric prefix).
    w.check(
        &[
            "-c",
            r#"
printf '1,grp_1,10\n2,grp_2\n\n3\n' | awk -F, -v OFS=, '{$2="X_" $2; print}' | tr '\n' '|' ; echo
printf '1,grp_1,10\n2,grp_2\n' | awk -F, -v OFS='|' '{$2=toupper($2); print}' | tr '\n' '|' ; echo
printf '  a   b   c  \n' | awk '{$2="[" $2 "]"; print}'
printf '1,a,10\n2,b,-3\n3,c,12abc\n' | awk -F, '{print $1, $3 * 2, 100 - $3, $3 / 4}'
printf '1,a,10\n' | awk -F, -v OFMT='%.2f' '{print $3 / 4}'
"#,
        ],
        0,
        concat!(
            "1,X_grp_1,10|2,X_grp_2|,X_|3,X_|\n",
            "1|GRP_1|10|2|GRP_2|\n",
            "a [b] c\n",
            "1 20 90 2.5\n",
            "2 -6 103 -0.75\n",
            "3 24 88 3\n",
            "2.50\n",
        ),
    );

    // 3. sed anchored 2-cap + .* fast path (with/without tail_delim, non-match, case escapes, &).
    w.check(
        &[
            "-c",
            r#"
printf '123,grp_7,999,rest\nno_match_here\n45,abc,1\n' | sed -E 's/^([0-9]+),([^,]+),.*/\2:\1/'
printf '12,xy rest\n99\n' | sed -E 's/^([0-9]+),([a-z]+).*/\U\2\E=\1[&]/'
"#,
        ],
        0,
        concat!(
            "grp_7:123\n",
            "no_match_here\n",
            "abc:45\n",
            "XY=12[12,xy rest]\n",
            "99\n",
        ),
    );
}

#[test]
fn v1110_goal_r4_perf_and_edge_regressions() {
    let w = Work::new();

    // 1. jq SlurpFast::Count, SlurpFast::Index (0/-1/k/OOB/multi-file/empty),
    //    filtered SlurpFast (sort_by+slice/reverse, max_by/min_by, group_by+agg),
    //    and ToEntriesInterp (incl. empty {}, duplicate keys, escaped strings, -c).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":50,"ok":true}' \
  '{"id":2,"grp":"g2","score":99,"ok":false}' \
  '{"id":3,"grp":"g1","score":80,"ok":true}' \
  '{"id":4,"grp":"g2","score":60,"ok":false,"ok":true}' > r4a.jsonl
printf '{"id":5,"grp":"g1","score":80,"ok":true}\n' > r4b.jsonl
jq -s -c 'length' r4a.jsonl r4b.jsonl
jq -s -c '.[0].id' r4a.jsonl r4b.jsonl
jq -s -c '.[0]' r4a.jsonl r4b.jsonl | jq -c '.id'
jq -s -c '.[-1]' r4a.jsonl r4b.jsonl | jq -c '.id'
jq -s -c '.[2]' r4a.jsonl r4b.jsonl | jq -c '.id'
jq -s -c '.[99]' r4a.jsonl r4b.jsonl
printf '' | jq -s -c '[length, .[0], .[-1]]'
jq -s -c 'map(select(.ok)) | sort_by(.score) | .[:2]' r4a.jsonl r4b.jsonl | jq -c 'map(.id)'
jq -s -c 'map(select(.ok)) | sort_by(.score) | reverse | .[:2]' r4a.jsonl r4b.jsonl | jq -c 'map(.id)'
jq -s -c 'map(select(.ok)) | max_by(.score)' r4a.jsonl r4b.jsonl | jq -c '.id'
jq -s -c 'map(select(.ok)) | min_by(.score)' r4a.jsonl r4b.jsonl | jq -c '.id'
jq -s -c 'map(select(.ok)) | group_by(.grp) | map({g: .[0].grp, n: length, s: (map(.score) | add)})' r4a.jsonl r4b.jsonl
jq -s -c 'map(select(.score > 999)) | max_by(.score)' r4a.jsonl
printf '{"a":1,"b":"hi","c":[1,2]}\n{}\n{"x":"a\\nb"}\n{"k":1,"k":2}\n' | jq -r 'to_entries[] | "\(.key)=\(.value)"' | tr '\n' '|' ; echo
printf '{"a":1,"b":"hi"}\n' | jq -c 'to_entries[] | "\(.key):\(.value)"' | tr '\n' '|' ; echo
"#,
        ],
        0,
        concat!(
            "5\n",
            "1\n",
            "1\n",
            "5\n",
            "3\n",
            "null\n",
            "[0,null,null]\n",
            "[1,4]\n",
            "[5,3]\n",
            "5\n",
            "1\n",
            "[{\"g\":\"g1\",\"n\":3,\"s\":210},{\"g\":\"g2\",\"n\":1,\"s\":60}]\n",
            "null\n",
            "a=1|b=hi|c=[1,2]|x=a|b|k=2|\n",
            "\"a:1\"|\"b:hi\"|\n",
        ),
    );

    // 2. awk NF/length conds, FieldBinField ($3+$1/$3-$1/$3*$1), and group_agg MinMax (incl. neg & non-numeric).
    w.check(
        &[
            "-c",
            r#"
printf '1,a,10,x,u1\n2,b,20\n3,c,30,y,u3\n' | awk -F, 'NF >= 5 {print $1, $5}'
printf 'short\nvery_long_line_here\na世界bcdefghijk\n' | awk 'length($0) > 10'
printf '1,a,10\n2,b,-5\n' | awk -F, '{print $1, $3 + $1, $3 - $1, $3 * $1}'
printf 'a,-10\na,-3\nb,5\nb,2\nb,9\n' | awk -F, '{if(!($1 in mx) || $2>mx[$1]) mx[$1]=$2; if(!($1 in mn) || $2<mn[$1]) mn[$1]=$2} END{print mx["a"], mn["a"], mx["b"], mn["b"]}'
printf 'hdr,score\ng1,10\ng1,50\ng1,30\n' | awk -F, '{if(!($1 in mx) || $2>mx[$1]) mx[$1]=$2} END{print mx["hdr"], mx["g1"]}'
"#,
        ],
        0,
        concat!(
            "1 u1\n",
            "3 u3\n",
            "very_long_line_here\n",
            "a世界bcdefghijk\n",
            "1 11 9 10\n",
            "2 -3 -7 -10\n",
            "-3 -10 9 2\n",
            "score 50\n",
        ),
    );

    // 3. sed ChunkSingleClassCap + ChunkAnchoredThreeClassDelimRest.
    w.check(
        &[
            "-c",
            r#"
printf 'a12b345c\nno_digits\n' | sed -E 's/([0-9]+)/[\1]/g'
printf 'a12b345c\n' | sed -E 's/([0-9]+)/<\1>/'
printf 'foo bar\n' | sed -E 's/([a-z]+)/\U\1/g'
printf '12,grp_7,999,extra\nbad_line\n3,ab,45,z\n' | sed -E 's/^([0-9]+),([^,]+),([0-9]+),.*/\2,\1,\3/'
printf '12,grp_7,999 rest\n' | sed -E 's/^([0-9]+),([^,]+),([0-9]+).*/\3=\2(\1)/'
"#,
        ],
        0,
        concat!(
            "a[12]b[345]c\n",
            "no_digits\n",
            "a<12>b345c\n",
            "FOO BAR\n",
            "grp_7,12,999\n",
            "bad_line\n",
            "ab,3,45\n",
            "999=grp_7(12)\n",
        ),
    );
}

#[test]
fn v1110_goal_r5_compat_and_perf_regressions() {
    let w = Work::new();

    // 1. jq 1.7 CLI flags (-f/--from-file, -M/--monochrome-output, --unbuffered, --raw-output0, -a/--ascii-output)
    //    plus Round 5 fast paths (FieldLen/FieldArrIdx/FieldArith in UpdateChain & ObjProj, FastAtomOp::LenCmp).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '.a + .b\n' > r5.jq
printf '{"a":10,"b":32}\n' | jq -M -f r5.jq
printf '{"a":10,"b":32}\n' | jq --monochrome-output --unbuffered --from-file r5.jq
printf '{"a":1,"b":2}\n' | jq -fr5.jq
jq -nc -a '{"k":"café中😀"}'
jq -n -ra '"é", ["é"]'
printf '"a"\n"b c"\n123\n' | jq --raw-output0 '.' | tr '\0' '|' ; echo
printf '"ok\\u0000bad"\n' | jq --raw-output0 '.' 2>/dev/null; echo "nul_rc=$?"

printf '%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"g1","score":10,"ok":true,"tags":["t1","t2","t3"]}' \
  '{"id":2,"grp":"g2","score":25,"ok":false,"tags":["x"]}' \
  '{"id":3,"grp":"g3","score":0,"ok":true,"tags":[]}' \
  '{"id":4,"grp":"g4","score":5,"ok":true}' > r5.jsonl
jq -c '. + {ntags: (.tags | length), dbl: (.score * 2), t0: .tags[0], last: .tags[-1]}' r5.jsonl
jq -c '{id, t0: .tags[0], last: .tags[-1], oob: .tags[9], nt: (.tags | length), dbl: (.score * 2)}' r5.jsonl
printf '{"a":5}\n' | jq -c '. + {a: 1, b: (.a * 2)}'
jq -r 'select(.tags | length > 1) | .id' r5.jsonl
jq -c 'select((.tags | length) == 0) | {id, grp}' r5.jsonl
jq -s -c 'map(select(.tags | length >= 1)) | length' r5.jsonl
printf '{"tags":true}\n' | jq -r 'select(.tags | length > 0) | .tags' 2>/dev/null; echo "blen_rc=$?"
printf '{"tags":123}\n' | jq -c '{t0: .tags[0]}' 2>/dev/null; echo "idx_rc=$?"
"#,
        ],
        0,
        concat!(
            "42\n",
            "42\n",
            "3\n",
            "{\"k\":\"caf\\u00e9\\u4e2d\\ud83d\\ude00\"}\n",
            "é\n[\n  \"\\u00e9\"\n]\n",
            "a|b c|123|\n",
            "nul_rc=5\n",
            "{\"id\":1,\"grp\":\"g1\",\"score\":10,\"ok\":true,\"tags\":[\"t1\",\"t2\",\"t3\"],\"ntags\":3,\"dbl\":20,\"t0\":\"t1\",\"last\":\"t3\"}\n",
            "{\"id\":2,\"grp\":\"g2\",\"score\":25,\"ok\":false,\"tags\":[\"x\"],\"ntags\":1,\"dbl\":50,\"t0\":\"x\",\"last\":\"x\"}\n",
            "{\"id\":3,\"grp\":\"g3\",\"score\":0,\"ok\":true,\"tags\":[],\"ntags\":0,\"dbl\":0,\"t0\":null,\"last\":null}\n",
            "{\"id\":4,\"grp\":\"g4\",\"score\":5,\"ok\":true,\"ntags\":0,\"dbl\":10,\"t0\":null,\"last\":null}\n",
            "{\"id\":1,\"t0\":\"t1\",\"last\":\"t3\",\"oob\":null,\"nt\":3,\"dbl\":20}\n",
            "{\"id\":2,\"t0\":\"x\",\"last\":\"x\",\"oob\":null,\"nt\":1,\"dbl\":50}\n",
            "{\"id\":3,\"t0\":null,\"last\":null,\"oob\":null,\"nt\":0,\"dbl\":0}\n",
            "{\"id\":4,\"t0\":null,\"last\":null,\"oob\":null,\"nt\":0,\"dbl\":10}\n",
            "{\"a\":1,\"b\":10}\n",
            "1\n",
            "{\"id\":3,\"grp\":\"g3\"}\n{\"id\":4,\"grp\":\"g4\"}\n",
            "2\n",
            "blen_rc=5\n",
            "idx_rc=5\n",
        ),
    );

    // 2. awk FastCond::FieldRegex ($k ~ /re/, !~, /re/, !/re/) and filtered try_fast_group_agg.
    w.check(
        &[
            "-c",
            r#"
printf 'hdr,grp,val\n1,grp_3,100\n2,grp_5,60000\n3,grp_7,70000\n4,grp_3,80000\n' > r5.csv
awk -F, '$2 ~ /grp_[37]/ {print $1, $3}' r5.csv
awk -F, '$2 !~ /grp_[37]/ {print $1, $2}' r5.csv
awk -F, '$2 ~ /^grp_7$/ {print $1, $3}' r5.csv
awk -F, '/grp_7/ {print $1}' r5.csv
awk -F, '!/grp_/ {print $1}' r5.csv
awk -F, '$3 > 50000 {a[$2]++} END{for(k in a) print k, a[k]}' r5.csv | sort
awk -F, 'NR > 1 {s[$2]+=$3} END{print "nr=" NR " last=" $1; for(k in s) print k, s[k]}' r5.csv | sort
awk -F, '$2 ~ /grp_[37]/ {s[$2]+=$3} END{for(k in s) print k, s[k]}' r5.csv | sort
awk -F, 'NR > 99 {a[$2]++} END{print "empty=" length(a) " nr=" NR}' r5.csv
"#,
        ],
        0,
        concat!(
            "1 100\n",
            "3 70000\n",
            "4 80000\n",
            "hdr grp\n",
            "2 grp_5\n",
            "3 70000\n",
            "3\n",
            "hdr\n",
            "grp 1\n",
            "grp_3 1\n",
            "grp_5 1\n",
            "grp_7 1\n",
            "grp_3 80100\n",
            "grp_5 60000\n",
            "grp_7 70000\n",
            "nr=5 last=4\n",
            "grp_3 80100\n",
            "grp_7 70000\n",
            "empty=0 nr=5\n",
        ),
    );

    // 3. grep MultiLit (CommonPrefix + WuManber 2..4096 pats, leftmost-longest, -w, -o, -c) + IcaseLit + fold tabs.
    w.check(
        &[
            "-c",
            r#"
printf 'val_1\nval_10\nval_2\nval_3\nval_4\nval_5\nval_6\nval_7\nval_8\nval_9\n' > p_pfx.txt
printf 'xx val_10 yy\nxx val_1 yy\nxx val_10x yy\nxx val_99 yy\n' > g_in.txt
grep -F -o -f p_pfx.txt g_in.txt
grep -F -w -f p_pfx.txt g_in.txt
printf 'aa11\nbb22\ncc33\ndd44\nee55\nff66\ngg77\nhh88\nii99\njj00\nabcd\nab\n' > p_div.txt
printf 'x abcd y\nx ab y\nx abx y\nx jj00 y\nx nope y\n' > g_div.txt
grep -F -o -f p_div.txt g_div.txt
grep -F -w -f p_div.txt g_div.txt
grep -F -c -f p_div.txt g_div.txt
printf '1,grp_1\n2,GRP_7\n3,grp_7\n4,grp_2\n' | grep -i -n 'GRP_7'
printf '1234567\ta\n12345678\ta\n\tfoo\nab cd\tef\n\t\t\n' | fold -w 8 | tr '\n' '|' ; echo
printf 'ab cd\tef\n1234567\ta\n\tfoo\n' | fold -s -w 6 | tr '\n' '|' ; echo
printf '\tfoo\n' | fold -w 4 | tr '\n' '|' ; echo
"#,
        ],
        0,
        concat!(
            "val_10\n",
            "val_1\n",
            "val_10\n",
            "val_9\n",
            "xx val_10 yy\n",
            "xx val_1 yy\n",
            "abcd\n",
            "ab\n",
            "ab\n",
            "jj00\n",
            "x abcd y\n",
            "x ab y\n",
            "x jj00 y\n",
            "4\n",
            "2:2,GRP_7\n",
            "3:3,grp_7\n",
            "1234567\t|a|12345678|\t|a|\t|foo|ab cd\t|ef|\t|\t|\n",
            "ab |cd|\t|ef|123456|7|\t|a|\t|foo|\n",
            "\t|foo|\n",
        ),
    );
}

#[test]
fn v1110_goal_r6_perf_and_edge_regressions() {
    let w = Work::new();

    // 1. jq RawSplitPlan (@tsv/@csv + select), ArrMap update, UniqueByField, filtered MapFieldAdd/Avg/MinMax/UniqueLen,
    //    GroupByAgg MapMax/MapMin, and ArrProj with select(pred).
    w.check(
        &[
            "-c",
            r#"
export FLASH_SH_JQ=builtin
printf '1,grp_1,10\n2,grp_7,25\n3,grp_7,40\n4,"q",5\n' > r6.csv
jq -R -r 'split(",") | [.[0], .[1], .[2]] | @tsv' r6.csv | tr '\t' '|'
jq -R -r 'split(",") | [.[0], .[1], (.[2] | tonumber)] | @csv' r6.csv
jq -R -c 'split(",") | select(.[1] == "grp_7") | {id: .[0], score: (.[2] | tonumber)}' r6.csv
printf 'a,bad\n' | jq -R -r 'split(",") | [(.[1] | tonumber)] | @tsv' 2>/dev/null; echo "csv_err=$?"

printf '%s\n%s\n%s\n%s\n%s\n' \
  '{"id":1,"grp":"b","score":50,"ok":true,"tags":["a","b"]}' \
  '{"id":2,"grp":"a","score":90,"ok":false,"tags":["x"]}' \
  '{"id":3,"grp":"a","score":20,"ok":true,"tags":["c","d"]}' \
  '{"id":4,"grp":"b","score":80,"ok":true,"tags":["e"]}' \
  '{"id":5,"grp":"c","score":10,"ok":true,"tags":[]}' > r6.jsonl
jq -c '.tags |= map(ascii_upcase)' r6.jsonl | head -n 2
printf '{"tags":[1,2]}\n' | jq -c '.tags |= map(tostring)'
printf '{"tags":["10","20"]}\n' | jq -c '.tags |= map(tonumber)'
printf '{"tags":"not_arr"}\n' | jq -c '.tags |= map(ascii_upcase)' 2>/dev/null; echo "arrmap_err=$?"
jq -s -c 'unique_by(.grp) | map(.id)' r6.jsonl
jq -s -c 'map(select(.ok)) | unique_by(.grp) | map(.id)' r6.jsonl
printf '' | jq -s -c 'unique_by(.grp)'
jq -s -c 'map(select(.ok)) | map(.score) | add' r6.jsonl
jq -s -c 'map(select(.ok)) | map(.score) | add / length' r6.jsonl
jq -s -c 'map(select(.ok)) | map(.score) | max' r6.jsonl
jq -s -c 'map(select(.ok)) | map(.score) | min' r6.jsonl
jq -s -c 'map(.grp) | unique | length' r6.jsonl
jq -s -c 'map(select(.ok)) | map(.grp) | unique | length' r6.jsonl
jq -s -c 'map(select(.score > 999)) | map(.score) | add' r6.jsonl
jq -s -c 'map(select(.score > 999)) | map(.grp) | unique | length' r6.jsonl
jq -s -c 'map(select(.score > 999)) | map(.score) | add / length' r6.jsonl 2>/dev/null; echo "avg0_err=$?"
jq -s -c 'group_by(.grp) | map({g: .[0].grp, mx: (map(.score) | max), mn: (map(.score) | min)})' r6.jsonl
jq -c 'select(.ok) | [.id, .grp, (.tags | length)]' r6.jsonl
"#,
        ],
        0,
        concat!(
            "1|grp_1|10\n",
            "2|grp_7|25\n",
            "3|grp_7|40\n",
            "4|\"q\"|5\n",
            "\"1\",\"grp_1\",10\n",
            "\"2\",\"grp_7\",25\n",
            "\"3\",\"grp_7\",40\n",
            "\"4\",\"\"\"q\"\"\",5\n",
            "{\"id\":\"2\",\"score\":25}\n",
            "{\"id\":\"3\",\"score\":40}\n",
            "csv_err=5\n",
            "{\"id\":1,\"grp\":\"b\",\"score\":50,\"ok\":true,\"tags\":[\"A\",\"B\"]}\n",
            "{\"id\":2,\"grp\":\"a\",\"score\":90,\"ok\":false,\"tags\":[\"X\"]}\n",
            "{\"tags\":[\"1\",\"2\"]}\n",
            "{\"tags\":[10,20]}\n",
            "arrmap_err=5\n",
            "[2,1,5]\n",
            "[3,1,5]\n",
            "[]\n",
            "160\n",
            "40\n",
            "80\n",
            "10\n",
            "3\n",
            "3\n",
            "null\n",
            "0\n",
            "avg0_err=5\n",
            "[{\"g\":\"a\",\"mx\":90,\"mn\":20},{\"g\":\"b\",\"mx\":80,\"mn\":50},{\"g\":\"c\",\"mx\":10,\"mn\":10}]\n",
            "[1,\"b\",2]\n",
            "[3,\"a\",2]\n",
            "[4,\"b\",1]\n",
            "[5,\"c\",0]\n",
        ),
    );

    // 2. sed capturing (.*) tail + TwoCapSameLen/global + awk filtered scalar_agg & printf %d/%s.
    w.check(
        &[
            "-c",
            r#"
printf '12,grp_7,rest,tail\n99,ab,\nno_match\n' | sed -E 's/^([0-9]+),([^,]+),(.*)/\2|\1|\3/'
printf '12,grp_7,42,rest\n' | sed -E 's/^([0-9]+),([^,]+),([0-9]+),(.*)/\4:\2(\1,\3)/'
printf 'a_1 b_22 c_333\nno_delim\n' | sed -E 's/([a-z]+)_([0-9]+)/\2:\1/g'
printf 'a_1 b_22\n' | sed -E 's/([a-z]+)_([0-9]+)/\1=\2/g'

printf 'hdr,grp,val,mix\n1,grp_7,100,12.9\n2,grp_3,200,-3.9\n3,grp_7,300,15abc\n' > r6a.csv
awk -F, 'NR > 1 {s += $3} END{print NR, s, $1}' r6a.csv
awk -F, '$2 == "grp_7" {s += $3; n++} END{print n, s}' r6a.csv
awk -F, '$2 ~ /grp_[37]/ {s += $3} END{print s}' r6a.csv
awk -F, 'NR > 99 {s += $3} END{print (s == "" ? "EMPTY" : s), NR}' r6a.csv
awk -F, '{printf "%s:%d:%d\n", $2, $3, $4}' r6a.csv
"#,
        ],
        0,
        concat!(
            "grp_7|12|rest,tail\n",
            "ab|99|\n",
            "no_match\n",
            "rest:grp_7(12,42)\n",
            "1:a 22:b 333:c\n",
            "no_delim\n",
            "a=1 b=22\n",
            "4 600 3\n",
            "2 400\n",
            "600\n",
            "EMPTY 4\n",
            "grp:0:0\n",
            "grp_7:100:12\n",
            "grp_3:200:-3\n",
            "grp_7:300:15\n",
        ),
    );

    // 3. shell hot-loop fast paths: for-arr snapshot + a+=($i), while read 3col, case dispatch, printf -v.
    w.check(
        &[
            "-c",
            r#"
a=(); for ((i=0;i<50;i++)); do a+=($i); done
s=0; for x in "${a[@]}"; do ((s+=x)); done; echo "sum=$s last=$x len=${#a[@]}"
b=(10 20 30); out=""
for x in "${b[@]}"; do b+=(99); out+="$x,"; done; echo "snap=$out blen=${#b[@]}"
printf '1 2 3\n4 5 6 7\n8\n\n9 10 11' > r6r.txt
n=0; acc=""
while read -r c1 c2 c3; do ((n++)); acc+="<$c1|$c2|$c3>"; done < r6r.txt
echo "rd=$n|$acc|tail=<$c1|$c2|$c3>"
s=0; for ((i=0;i<10;i++)); do case $((i%4)) in 0) ((s+=1));; 1) ((s+=2));; 2) ((s+=3));; *) ((s+=4));; esac; done
echo "case=$s"
shopt -s nocasematch
case "HeLLo" in hello) echo "nc=yes";; *) echo "nc=no";; esac
for ((i=0;i<5;i++)); do printf -v o 'k_%d_%x' $i $i; done
echo "pv=$o"
arr=(x y z); printf -v 'arr[1]' 'v=%03d' 9; echo "pva=${arr[0]}|${arr[1]}|${arr[2]}"
"#,
        ],
        0,
        concat!(
            "sum=1225 last=49 len=50\n",
            "snap=10,20,30, blen=6\n",
            "rd=4|<1|2|3><4|5|6 7><8||><||>|tail=<9|10|11>\n",
            "case=23\n",
            "nc=yes\n",
            "pv=k_4_4\n",
            "pva=x|v=009|z\n",
        ),
    );
}

#[test]
fn issues_27_28_regressions() {
    let w = Work::new();

    // 1. P0 file-loss protection (ln -f, cp -b, mv -b, empty -S "", real dirs, no temp leftovers) & dir/.
    w.check(
        &[
            "-c",
            r#"
mkdir g1 && cd g1
echo old > dst; ln -f missing dst 2>/dev/null; echo "ln1=$? $(cat dst)"
echo old > f; echo custom > f.bak; mv -b -S .bak f.bak f 2>/dev/null; echo "mv1=$? $(cat f) $(cat f.bak)"
echo old > d; echo custom > d~; cp -b ./d~ d 2>/dev/null; echo "cp1=$? $(cat d) $(cat d~)"
mv -b ./d~ d 2>/dev/null; echo "mv2=$? $(cat d) $(cat d~)"
cp -b -S .bak f.bak f 2>/dev/null; echo "cp2=$? $(cat f) $(cat f.bak)"
echo src > s1; echo old > d1; cp -b -S "" s1 d1; echo "cpS=$? $(cat d1) $(cat d1~)"
echo a1 > a; echo b1 > b; echo b0 > b~; mv -b a b; echo "mvbak=$? $(cat b) $(cat b~)"
mkdir empty; ln -f -T missing empty 2>/dev/null; echo "lne=$? $(test -d empty && echo dir || echo gone)"
echo real > rsrc; ln -f -T rsrc empty 2>/dev/null; echo "lne2=$? $(test -d empty && echo dir || echo gone)"
mkdir folder; echo keep > folder/missing; ln -f missing folder 2>/dev/null; echo "lnf=$? $(cat folder/missing)"
echo newlnk > lsrc; echo oldlnk > ldst; ln -f lsrc ldst; echo "lnok=$? $(cat ldst)"
echo "temps=$(ls -a | grep '^\.flsh-' | wc -l)"

mkdir s t1 t2; echo 1 > s/f
cp -r s/. t1; echo "t1=$(ls t1)"
mv s/. t2 2>/dev/null; echo "mvdot=$? t2=$(ls t2) s=$(ls s)"

# Extra #27/#28 edge cases: cp -b -T file existing_dir, multi-source conflict, s/./, grep {,0}
mkdir ed && cd ed
echo f > f1; mkdir d_dir
cp -b -T f1 d_dir 2>/dev/null; echo "cp_dir=$? isdir=$(test -d d_dir && echo y || echo n)"
mkdir ms_src ms_dst; echo old > ms_dst/a; echo a_src > ms_src/a; echo bak_src > ms_dst/a~
cp -b ms_dst/a~ ms_src/a ms_dst/ 2>/dev/null; echo "cp_multi=$? dst_a=$(cat ms_dst/a) dst_bak=$(cat ms_dst/a~)"
mkdir sd t3 t4; echo 9 > sd/x
cp -r sd/./ t3; echo "t3=$(ls t3)"
mv sd/./ t4 2>/dev/null; echo "mvdot2=$? t4=$(ls t4)"
echo "g0=$(echo aaa | grep -oE 'a{,0}' | wc -l)"
"#,
        ],
        0,
        concat!(
            "ln1=1 old\n",
            "mv1=1 old custom\n",
            "cp1=1 old custom\n",
            "mv2=1 old custom\n",
            "cp2=1 old custom\n",
            "cpS=0 src old\n",
            "mvbak=0 a1 b1\n",
            "lne=1 dir\n",
            "lne2=1 dir\n",
            "lnf=1 keep\n",
            "lnok=0 newlnk\n",
            "temps=0\n",
            "t1=f\n",
            "mvdot=1 t2= s=f\n",
            "cp_dir=1 isdir=y\n",
            "cp_multi=1 dst_a=old dst_bak=bak_src\n",
            "t3=x\n",
            "mvdot2=1 t4=\n",
            "g0=0\n",
        ),
    );

    // 2. exec redirections across all scopes + opposite single-statement function temp-redir leak
    w.check(
        &[
            "-c",
            r#"
mkdir g2 && cd g2
exec 5>&1
if true; then exec > log; fi; echo hidden; exec >&5; echo "if:$(cat log)"
exec 3> lock && echo locked >&3; exec 3>&-; echo "and:$(cat lock)"
exec > x2 && echo FIRST; echo SECOND; exec >&5; echo "x2:$(tr '\n' ',' < x2)"

fn() { exec 3>x3; }
fn >outer
echo "after_fn_stdout"
echo from3 >&3
exec 3>&-
echo "outer:[$(cat outer)] x3:[$(cat x3)]"

fn2() { exec 3>x3b; echo in_fn2; }
fn2 >outer2
echo "after_fn2_stdout"
echo from3b >&3
exec 3>&-
echo "outer2:[$(cat outer2)] x3b:[$(cat x3b)]"

fn3() { exec >inner3; echo a3; }
fn3 >outer3
echo b3
exec >&5
echo "outer3:[$(cat outer3)] inner3:[$(tr '\n' ',' < inner3)]"

exec 3>xclose
fn_close() { exec 3>&-; }
fn_close
echo nope >&3 2>/dev/null; echo "closed_rc=$?"

i=0; while [ $i -lt 1 ]; do exec >wlog; i=1; done; echo w1; exec >&5; echo "w:$(cat wlog)"
i=0; until [ $i -ge 1 ]; do exec >ulog; i=1; done; echo u1; exec >&5; echo "u:$(cat ulog)"
for x in 1; do exec >flog; done; echo f1; exec >&5; echo "f:$(cat flog)"
for ((k=0;k<1;k++)); do exec >aflog; done; echo af1; exec >&5; echo "af:$(cat aflog)"
case a in a) exec >clog ;& b) echo c1 ;; esac; echo c2; exec >&5; echo "c:$(tr '\n' ',' < clog)"
{ exec >blog; }; echo b1; exec >&5; echo "b:$(cat blog)"
eval 'exec >elog'; echo e1; exec >&5; echo "e:$(cat elog)"
echo 'exec >slog' > sc.sh; source sc.sh; echo s1; exec >&5; echo "s:$(cat slog)"
mfn() { true; exec >mlog; return 0; }; mfn; echo m1; exec >&5; echo "m:$(cat mlog)"
shopt -s lastpipe; echo lp | { read v; exec >lplog; }; echo "lp:$v"; exec >&5; echo "lp:$(cat lplog)"
( exec >sublog; echo insub ); echo "sub_isolated:$(cat sublog)"
exec 5>&-
"#,
        ],
        0,
        concat!(
            "if:hidden\n",
            "and:locked\n",
            "x2:FIRST,SECOND,\n",
            "after_fn_stdout\n",
            "outer:[] x3:[from3]\n",
            "after_fn2_stdout\n",
            "outer2:[in_fn2] x3b:[from3b]\n",
            "b3\n",
            "outer3:[] inner3:[a3,]\n",
            "closed_rc=1\n",
            "w:w1\n",
            "u:u1\n",
            "f:f1\n",
            "af:af1\n",
            "c:c1,c2,\n",
            "b:b1\n",
            "e:e1\n",
            "s:s1\n",
            "m:m1\n",
            "lp:lp:lp\n",
            "sub_isolated:insub\n",
        ),
    );

    // 3. Cases 4-13 + compat items 2-4
    w.check(
        &[
            "-c",
            r#"
export LC_ALL=C.UTF-8 TZ=UTC
# 4. fd >= 3 inherited by child shell (including nested and fd 10)
bash -c 'echo side >&3' 3>&1
bash -c 'bash -c "echo deep >&3"' 3>&1
bash -c 'echo hi10 >&10' 10>&1

# 5. ERR trap when function sets ERR and fails (and outer/set -E variants)
f() { trap 'echo failed' ERR; false; }; f; trap - ERR
f_ret() { trap 'echo noreturn' ERR; return 1; }; f_ret; trap - ERR
trap 'echo outer_ok' ERR; f_out() { false; }; f_out; trap - ERR
trap 'echo keep_outer' ERR; f_clr() { trap - ERR; false; }; f_clr; trap - ERR

# 6. ${!#}
g() { echo "last:${!#}"; }; g a b

# 7. {,n} in ERE & BRE (sed & grep)
echo aaa | sed -E 's/a{,2}/X/'
echo aaa | sed 's/a\{,2\}/X/'
echo aaa | grep -oE 'a{,2}'
echo aaa | grep -o 'a\{,2\}'

# 8. sort -k1,1.3 extending past field 1 (whitespace and -t)
printf 'a b\na a\n' | sort -s -k1,1.3
printf 'a:b\na:a\n' | sort -t: -s -k1,1.3

# 9. sed '$a\' adding missing final newline without doubling existing newline
printf 'a' | sed '$a\' | od -An -tx1 | tr -s ' ' | sed 's/^ //;s/ $//'
printf 'a\n' | sed '$a\' | od -An -tx1 | tr -s ' ' | sed 's/^ //;s/ $//'
printf 'a' | sed -n '$a\' | wc -c

# 10. awk printf %'d
awk "BEGIN { printf \"%'d %s\n\", 1234567, \"x\" }"

# 11. redirection order: 2>/dev/null before < missing silences diagnostic; reverse prints it
e1=$(cat 2>/dev/null < missing_file_27 2>&1); rc1=$?
e2=$(cat 2>&- < missing_file_27 2>&1); rc2=$?
e3=$(cat < missing_file_27 2>/dev/null); rc3=$?
echo "r1=$rc1:[${e1}] r2=$rc2:[${e2}] r3=$rc3"
err_rev=$( (cat < missing_file_27 2>/dev/null) 2>&1 )
case "$err_rev" in *missing_file_27*) echo "rev_err=yes";; *) echo "rev_err=no:$err_rev";; esac

# 12. tail -f on a pipe returns immediately with status 0
echo one | timeout 2 tail -f; echo "tail_rc=$?"

# 13. wait $! for output process substitution (direct and closing fd inside if)
exec 4> >(cat; exit 7); echo first >&4; exec 4>&-; wait $!; echo "wait=$?"
exec 4> >(cat; exit 9); echo second >&4; if true; then exec 4>&-; fi; wait $!; echo "wait2=$?"

# Compat 2-4: source /dev/stdin, ls /dev/null, date -d 12h am/pm
source /dev/stdin <<< 'sx=5'; echo "src_stdin=$sx"
ls /dev/null
date -u -d '10 Jan 2024 3pm' '+%F %T'
date -u -d '10 Jan 2024 12am' '+%F %T'
date -u -d '10 Jan 2024 12pm' '+%F %T'
date -u -d '10 Jan 2024 3:15 PM' '+%F %T'
"#,
        ],
        0,
        concat!(
            "side\n",
            "deep\n",
            "hi10\n",
            "failed\n",
            "outer_ok\n",
            "keep_outer\n",
            "last:b\n",
            "Xa\n",
            "Xa\n",
            "aa\n",
            "a\n",
            "aa\n",
            "a\n",
            "a a\n",
            "a b\n",
            "a:a\n",
            "a:b\n",
            "61 0a\n",
            "61 0a\n",
            "0\n",
            "1234567 x\n",
            "r1=1:[] r2=1:[] r3=1\n",
            "rev_err=yes\n",
            "one\n",
            "tail_rc=0\n",
            "first\n",
            "wait=7\n",
            "second\n",
            "wait2=9\n",
            "src_stdin=5\n",
            "/dev/null\n",
            "2024-01-10 15:00:00\n",
            "2024-01-10 00:00:00\n",
            "2024-01-10 12:00:00\n",
            "2024-01-10 15:15:00\n",
        ),
    );
}

#[cfg(windows)]
#[test]
fn issues_27_28_windows_regressions() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = Work::new();

    // 1. Windows case-alias source/backup conflict (`./D~` vs `d~`).
    w.write("d", "old\n");
    w.write("d~", "custom\n");
    w.check(
        &[
            "-c",
            r#"
cp -b ./D~ d 2>/dev/null; echo "cpD=$? $(cat d) $(cat d~)"
mv -b ./D~ d 2>/dev/null; echo "mvD=$? $(cat d) $(cat d~)"
"#,
        ],
        0,
        "cpD=1 old custom\nmvD=1 old custom\n",
    );

    // 2. Windows locked target with existing backup must NOT delete existing `dst~`.
    let run_code = |script: &str| -> i32 {
        Command::new(env!("CARGO_BIN_EXE_flash-sh"))
            .args(["-c", script])
            .env_remove("FLASH_SH_APPLET")
            .current_dir(&w.0)
            .output()
            .unwrap()
            .status
            .code()
            .unwrap_or(-1)
    };
    w.write("src", "new");
    w.write("dst", "old");
    w.write("dst~", "keepbak");
    {
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(w.0.join("dst"))
            .unwrap();
        assert_ne!(run_code("cp -b src dst"), 0);
        assert_eq!(std::fs::read_to_string(w.0.join("dst~")).unwrap(), "keepbak");
        assert_ne!(run_code("mv -b src dst"), 0);
        assert_eq!(std::fs::read_to_string(w.0.join("dst~")).unwrap(), "keepbak");
        assert_eq!(std::fs::read_to_string(w.0.join("src")).unwrap(), "new");
    }
    assert_eq!(std::fs::read_to_string(w.0.join("dst")).unwrap(), "old");

    // 3. Windows locked source on `mv` (both FileShare::None and FileShare::Read) must return non-zero
    // and never silently report 0 while source still exists.
    for share in [0u32, 1u32] {
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(w.0.join("src"))
            .unwrap();
        assert_ne!(run_code("mv src moved_dst"), 0, "mv with locked source (share={}) must fail", share);
        assert!(w.0.join("src").exists());
        assert!(!w.0.join("moved_dst").exists());
    }

    // 4. `ln -sf` when symlink creation fails on Windows must keep existing `lndst` intact.
    w.write("lndst", "keepme");
    let rc_ln = run_code("ln -sf target lndst");
    if rc_ln != 0 {
        assert_eq!(std::fs::read_to_string(w.0.join("lndst")).unwrap(), "keepme");
    }
}

#[test]
fn issue_25_static_readonly_and_inspect_cli() {
    let w = Work::new();
    // Create a BASH_ENV script that would create a sentinel file if executed.
    w.write("env_hook.sh", "echo ran > ran_env.txt\n");
    let env_hook = w.0.join("env_hook.sh").to_string_lossy().into_owned();

    // 1. Safe read-only commands exit 0 with silent stdout/stderr, and NEVER execute BASH_ENV or commands.
    for cmd in [
        "cat file",
        "grep -n x f",
        "head -20 f",
        "find . -maxdepth 2 -name '*.md'",
        "wc -l f",
        "sed -n '1,10p' f",
        "cat a && wc -l a",
        "git status && git diff --stat",
        "awk -F, '$3 > 10 { s += $3 } END { print s }' data.csv",
    ] {
        let out = w.check_env(&["--check=read-only", "-c", cmd], &[("BASH_ENV", &env_hook)], 0, "");
        assert!(out.stderr.is_empty(), "{cmd}: {:?}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(!w.0.join("ran_env.txt").exists(), "BASH_ENV must not run in --check mode");

    // 2. JSON output for --check=read-only
    let out = w.check_env(
        &["--check=read-only", "--json", "-c", "cat a && wc -l a"],
        &[("BASH_ENV", &env_hook)],
        0,
        "{\"mode\":\"read-only\",\"verdict\":\"read-only\",\"safe\":true,\"reasons\":[],\"commands\":[\"cat\",\"wc\"],\"features\":[\"&&\"],\"redirs\":[],\"dynamic\":false,\"syntax_error\":null}\n",
    );
    assert!(out.stderr.is_empty());

    // 3. Disallowed / write / dynamic commands exit 1 and never touch disk.
    for cmd in [
        "echo x > out.txt",
        "sed -i s/a/b/ f",
        "cp a b",
        "rm f",
        "find . -delete",
        "find . -exec rm {} \\;",
        "cat $(echo hi > side.txt)",
        "(cat a)",
        "eval 'cat a'",
        "source env_hook.sh",
        "sort -o out.txt f",
        "awk '{ print > \"out.txt\" }' f",
        "git commit -m test",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
            .args(["--check=read-only", "--json", "-c", cmd])
            .env_remove("FLASH_SH_APPLET")
            .env("BASH_ENV", &env_hook)
            .current_dir(&w.0)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for `{cmd}`");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("\"verdict\":\"denied\""), "{cmd}: {stdout}");
        assert!(stdout.contains("\"safe\":false"), "{cmd}: {stdout}");
    }
    assert!(!w.0.join("out.txt").exists());
    assert!(!w.0.join("side.txt").exists());
    assert!(!w.0.join("ran_env.txt").exists());

    // 4. --inspect emits structured JSON with exit 0 on valid syntax even for write commands.
    let out = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["--inspect", "-c", "echo hi > out.txt"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("\"mode\":\"inspect\""), "{s}");
    assert!(s.contains("\"verdict\":\"denied\""), "{s}");
    assert!(s.contains("\"op\":\">\",\"target\":\"out.txt\""), "{s}");

    // 5. Syntax error -> exit 2; unsupported --check=workspace-write -> exit 2; --json alone -> exit 2.
    let bad_syn = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["--check=read-only", "--json", "-c", "if true; then echo hi"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(bad_syn.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_syn.stdout).contains("\"verdict\":\"syntax-error\""));

    let bad_ws = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["--check=workspace-write", "-c", "echo hi > a"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(bad_ws.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_ws.stderr).contains("not an OS sandbox"));

    let bad_json = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["--json", "-c", "echo hi"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    assert_eq!(bad_json.status.code(), Some(2));
}

#[test]
fn issue_29_relative_and_slash_symlinks() {
    let w = Work::new();
    fs::create_dir_all(w.0.join("sub")).unwrap();
    fs::create_dir_all(w.0.join("dir")).unwrap();
    w.write("target.txt", "HELLO_SYMLINK\n");
    w.write("target2.txt", "UPDATED_SYMLINK\n");
    w.write("dir/inner.txt", "INSIDE_DIR\n");

    let run = |script: &str| {
        Command::new(env!("CARGO_BIN_EXE_flash-sh"))
            .args(["-c", script])
            .env_remove("FLASH_SH_APPLET")
            .current_dir(&w.0)
            .output()
            .unwrap()
    };

    // Probe symlink capability (on unprivileged Windows without Developer Mode, CreateSymbolicLinkW returns 1314).
    let probe = run("ln -s ./target.txt rel_dot.txt");
    #[cfg(windows)]
    if !probe.status.success() {
        let err = String::from_utf8_lossy(&probe.stderr);
        if err.contains("privilege") || err.contains("特权") || err.contains("1314") || err.contains("os error 1314") {
            return;
        }
        panic!("ln -s ./target.txt failed unexpectedly: {err}");
    }
    assert!(probe.status.success(), "stderr: {}", String::from_utf8_lossy(&probe.stderr));

    // 1. ./target.txt, ../target.txt, ln -sr target.txt, ln -srv, dir symlinks, cp -P, ln -sf
    let out = run(r#"
set -e
cat rel_dot.txt
readlink rel_dot.txt

ln -s ../target.txt sub/rel_parent.txt
cat sub/rel_parent.txt
readlink sub/rel_parent.txt

ln -sr target.txt sub/rel_flag.txt
cat sub/rel_flag.txt
readlink sub/rel_flag.txt

ln -srv target.txt sub/rel_verbose.txt
cat sub/rel_verbose.txt

ln -s ./dir dir_dot
cat dir_dot/inner.txt
ln -s ../dir sub/dir_parent
cat sub/dir_parent/inner.txt
ln -sr dir sub/dir_rel
cat sub/dir_rel/inner.txt

cp -P sub/rel_flag.txt sub/copied_link.txt
cat sub/copied_link.txt

ln -sf ./target2.txt rel_dot.txt
cat rel_dot.txt
"#);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "HELLO_SYMLINK\n",
            "./target.txt\n",
            "HELLO_SYMLINK\n",
            "../target.txt\n",
            "HELLO_SYMLINK\n",
            "../target.txt\n",
            "'sub/rel_verbose.txt' -> '../target.txt'\n",
            "HELLO_SYMLINK\n",
            "INSIDE_DIR\n",
            "INSIDE_DIR\n",
            "INSIDE_DIR\n",
            "HELLO_SYMLINK\n",
            "UPDATED_SYMLINK\n",
        )
    );

    // Native Rust / OS reads must also succeed through every created symlink.
    assert_eq!(fs::read_to_string(w.0.join("rel_dot.txt")).unwrap(), "UPDATED_SYMLINK\n");
    assert_eq!(fs::read_to_string(w.0.join("sub/rel_parent.txt")).unwrap(), "HELLO_SYMLINK\n");
    assert_eq!(fs::read_to_string(w.0.join("sub/rel_flag.txt")).unwrap(), "HELLO_SYMLINK\n");
    assert_eq!(fs::read_to_string(w.0.join("sub/copied_link.txt")).unwrap(), "HELLO_SYMLINK\n");
    assert_eq!(fs::read_to_string(w.0.join("dir_dot/inner.txt")).unwrap(), "INSIDE_DIR\n");
    assert_eq!(fs::read_to_string(w.0.join("sub/dir_parent/inner.txt")).unwrap(), "INSIDE_DIR\n");
    assert_eq!(fs::read_to_string(w.0.join("sub/dir_rel/inner.txt")).unwrap(), "INSIDE_DIR\n");

    #[cfg(windows)]
    {
        // Verify NTFS reparse points contain '\' rather than '/' on Windows, and backslash control case still works.
        for (rel, exp) in [
            ("rel_dot.txt", r".\target2.txt"),
            ("sub/rel_parent.txt", r"..\target.txt"),
            ("sub/rel_flag.txt", r"..\target.txt"),
            ("sub/copied_link.txt", r"..\target.txt"),
            ("dir_dot", r".\dir"),
            ("sub/dir_parent", r"..\dir"),
            ("sub/dir_rel", r"..\dir"),
        ] {
            let raw = fs::read_link(w.0.join(rel)).unwrap();
            let s = raw.to_string_lossy();
            assert!(!s.contains('/'), "NTFS symlink {rel} still contains '/': {s}");
            assert_eq!(s, exp, "NTFS symlink {rel} target mismatch");
        }

        // Control case: explicit backslash relative path and forward-slash Windows drive path.
        let win_abs_slash = w.0.join("target.txt").to_string_lossy().replace('\\', "/");
        let ctrl = run(&format!(
            "set -e\nln -s '..\\target.txt' sub/rel_bs.txt\ncat sub/rel_bs.txt\nln -s '{}' abs_slash.txt\ncat abs_slash.txt\n",
            win_abs_slash
        ));
        assert!(ctrl.status.success(), "stderr: {}", String::from_utf8_lossy(&ctrl.stderr));
        assert_eq!(String::from_utf8_lossy(&ctrl.stdout), "HELLO_SYMLINK\nHELLO_SYMLINK\n");
        assert!(!fs::read_link(w.0.join("abs_slash.txt")).unwrap().to_string_lossy().contains('/'));
    }
}

#[test]
fn issue_30_regressions() {
    let w = Work::new();

    // 1. Empty path "" must never resolve to cwd across rm, rmdir, find, cp, mv, ln, ls, touch, test, redirs
    w.check(
        &[
            "-c",
            r#"
mkdir -p empty_test && cd empty_test
echo keep > keep
echo victim > victim
rm -rf "" 2>/dev/null; echo "rm_rf=$?"
rm -r "" 2>/dev/null; echo "rm_r=$?"
rm "" 2>/dev/null; echo "rm=$?"
rm -rf "" victim 2>/dev/null; echo "rm_mix=$?"
rmdir "" 2>/dev/null; echo "rmdir=$?"
find "" -delete 2>/dev/null; echo "find=$?"
cp "" dst 2>/dev/null; echo "cp=$?"
mv "" dst 2>/dev/null; echo "mv=$?"
ln "" 2>/dev/null; echo "ln=$?"
ls "" 2>/dev/null; echo "ls=$?"
touch "" 2>/dev/null; echo "touch=$?"
[ "" -ef . ]; echo "ef=$?"
[ -d "" ]; echo "isdir=$?"
[ -e "" ]; echo "exists=$?"
cat < "" 2>/dev/null; echo "redir=$?"
echo "keep=$(cat keep) victim_exists=$([ -e victim ] && echo y || echo n)"
"#,
        ],
        0,
        concat!(
            "rm_rf=0\n",
            "rm_r=1\n",
            "rm=1\n",
            "rm_mix=0\n",
            "rmdir=1\n",
            "find=1\n",
            "cp=1\n",
            "mv=1\n",
            "ln=1\n",
            "ls=2\n",
            "touch=1\n",
            "ef=1\n",
            "isdir=1\n",
            "exists=1\n",
            "redir=1\n",
            "keep=keep victim_exists=n\n",
        ),
    );

    // 2. cp -b / mv -b must never recursively delete a non-empty backup directory
    w.check(
        &[
            "-c",
            r#"
mkdir -p bak_test && cd bak_test
mkdir -p 'dst~'; echo important > 'dst~/keep'
echo orig > dst; echo new > src
cp -b src dst 2>/dev/null; echo "cp_rc=$?"
echo "cp_after:$(cat dst):$(cat 'dst~/keep'):$(cat src)"

mv -b src dst 2>/dev/null; echo "mv_rc=$?"
echo "mv_after:$(cat dst):$(cat 'dst~/keep'):$(cat src)"

mkdir -p sdir ddir 'ddir~'
echo s > sdir/f; echo d > ddir/f; echo k > 'ddir~/keep'
mv -bT sdir ddir 2>/dev/null; echo "mv_dir_rc=$?"
echo "mv_dir_after:$(cat sdir/f):$(cat ddir/f):$(cat 'ddir~/keep')"

# Regular file backup target still succeeds normally
echo old_bak > 'f~'; echo old_dst > f; echo new_src > s
cp -b s f; echo "cp_ok=$?:$(cat f):$(cat 'f~')"
"#,
        ],
        0,
        concat!(
            "cp_rc=1\n",
            "cp_after:orig:important:new\n",
            "mv_rc=1\n",
            "mv_after:orig:important:new\n",
            "mv_dir_rc=1\n",
            "mv_dir_after:s:d:k\n",
            "cp_ok=0:new_src:old_dst\n",
        ),
    );

    // 3. -S / --suffix implies backup unless --backup=none was explicitly passed
    w.check(
        &[
            "-c",
            r#"
mkdir -p suf_test && cd suf_test
echo old > d; echo new > s; cp -S .bak s d
echo "cp_S:$(cat d):$(cat d.bak)"

echo old2 > d2; echo new2 > s2; mv -S .bak s2 d2
echo "mv_S:$(cat d2):$(cat d2.bak):$([ -e s2 ] && echo y || echo n)"

echo old3 > d3; echo new3 > s3; cp --suffix=.old s3 d3
echo "cp_long:$(cat d3):$(cat d3.old)"

echo old4 > d4; echo new4 > s4; cp --backup=none -S .bak s4 d4
echo "cp_none1:$(cat d4):$([ -e d4.bak ] && echo y || echo n)"

echo old5 > d5; echo new5 > s5; cp -S .bak --backup=none s5 d5
echo "cp_none2:$(cat d5):$([ -e d5.bak ] && echo y || echo n)"

echo old6 > d6; echo new6 > s6; mv --backup=none -S .bak s6 d6
echo "mv_none:$(cat d6):$([ -e d6.bak ] && echo y || echo n)"

echo old7 > d7; echo new7 > s7; mv -S .bak -n s7 d7 2>/dev/null; echo "mv_conflict=$?"

# Sibling audit: SIMPLE_BACKUP_SUFFIX, VERSION_CONTROL, and cp --remove-destination
echo old8 > d8; echo new8 > s8
SIMPLE_BACKUP_SUFFIX=.envbak cp -b s8 d8
echo "cp_env_suf:$(cat d8):$(cat d8.envbak):$([ -e 'd8~' ] && echo y || echo n)"

echo old9 > d9; echo new9 > s9
VERSION_CONTROL=numbered cp -b s9 d9
echo "cp_vc_num:$(cat d9):$(cat 'd9.~1~')"

echo old10 > d10; echo new10 > s10
SIMPLE_BACKUP_SUFFIX=.mvbak mv -b s10 d10
echo "mv_env_suf:$(cat d10):$(cat d10.mvbak)"

mkdir -p rmd_dir && echo k > rmd_dir/k && echo f > rmd_f
cp --remove-destination rmd_f rmd_dir
echo "cp_rmdst_into=$?:$(cat rmd_dir/rmd_f):$(cat rmd_dir/k)"
cp -T --remove-destination rmd_f rmd_dir 2>/dev/null
echo "cp_T_rmdst_dir=$?:$(cat rmd_dir/k)"
"#,
        ],
        0,
        concat!(
            "cp_S:new:old\n",
            "mv_S:new2:old2:n\n",
            "cp_long:new3:old3\n",
            "cp_none1:new4:n\n",
            "cp_none2:new5:n\n",
            "mv_none:new6:n\n",
            "mv_conflict=1\n",
            "cp_env_suf:new8:old8:n\n",
            "cp_vc_num:new9:old9\n",
            "mv_env_suf:new10:old10\n",
            "cp_rmdst_into=0:f:k\n",
            "cp_T_rmdst_dir=1:k\n",
        ),
    );

    // 4. cat self-append / self-output detection (plain, formatted, stdin, multi-file, and > truncation)
    w.check(
        &[
            "-c",
            r#"
mkdir -p cat_test && cd cat_test
echo line > log
cat log >> log 2>err1; echo "rc1=$? err1=$(grep -c 'input file is output file' err1) log=$(cat log)"
cat -n log >> log 2>err2; echo "rc2=$? err2=$(grep -c 'input file is output file' err2) log=$(cat log)"
cat - < log >> log 2>err3; echo "rc3=$? err3=$(grep -c 'input file is output file' err3) log=$(cat log)"
echo alpha > a; echo beta > b
cat a b > b 2>err4; echo "rc4=$? err4=$(grep -c 'input file is output file' err4) b=$(cat b)"
echo trunc > t
cat t > t 2>err5; echo "rc5=$? tsize=$(wc -c < t)"
cat /dev/null > /dev/null; echo "rc6=$?"

# Sibling audit: grep self-append / self-output detection (file, stdin, recursive, and -q/-c/-l exemptions)
echo line > glog
grep line glog >> glog 2>gerr1; echo "g1=$? err=$(grep -c 'also the output' gerr1) lines=$(wc -l < glog | tr -d ' ')"
grep line < glog >> glog 2>gerr2; echo "g2=$? err=$(grep -c 'also the output' gerr2) lines=$(wc -l < glog | tr -d ' ')"
grep -q line glog >> glog 2>gerr3; echo "gq=$? lines=$(wc -l < glog | tr -d ' ')"
grep -c line glog >> glog 2>gerr4; echo "gc=$? lines=$(wc -l < glog | tr -d ' ')"
mkdir -p grepr && echo needle > grepr/a.txt
grep -r needle grepr > grepr/out.txt 2>gerr5; echo "gr=$? err=$(grep -c 'also the output' gerr5) hit=$(grep -c 'a.txt:needle' grepr/out.txt)"
"#,
        ],
        0,
        concat!(
            "rc1=1 err1=1 log=line\n",
            "rc2=1 err2=1 log=line\n",
            "rc3=1 err3=1 log=line\n",
            "rc4=1 err4=1 b=alpha\n",
            "rc5=0 tsize=0\n",
            "rc6=0\n",
            "g1=2 err=1 lines=1\n",
            "g2=2 err=1 lines=1\n",
            "gq=0 lines=1\n",
            "gc=0 lines=2\n",
            "gr=2 err=1 hit=1\n",
        ),
    );

    // 5. exec regressions: 5A scoped temp redirs, 5B process-sub close+wait inside function/trap, 5C command exec
    w.check(
        &[
            "-c",
            r#"
mkdir -p exec_test && cd exec_test

# 5A: exec >inner inside f >outer, brace >outer, eval >outer, and unshadowed fd 4 persisting
f() { exec > inner; echo inside; }
f > outer
echo after
echo "5a_fn:outer=[$(cat outer)] inner=[$(cat inner)]"

{ exec > b_inner; echo b_in; } > b_outer
echo b_after
echo "5a_brace:outer=[$(cat b_outer)] inner=[$(cat b_inner)]"

eval 'exec > e_inner; echo e_in' > e_outer
echo e_after
echo "5a_eval:outer=[$(cat e_outer)] inner=[$(cat e_inner)]"

f4() { exec > f4_in 4> f4_extra; echo in4; }
f4 > f4_out
echo after4
echo x4 >&4
exec 4>&-
echo "5a_fd4:out=[$(cat f4_out)] in=[$(cat f4_in)] extra=[$(cat f4_extra)]"

# 5B: closing exec > >(cat) inside a function must not deadlock on wait
(
  exec 3>&1 > >(cat)
  p=$!
  echo logged
  finish() { exec >&3 3>&-; wait $p; }
  finish
  echo end
)

# 5B variant: closing exec > >(cat) inside EXIT trap on explicit exit
(
  exec 3>&1 > >(cat)
  p=$!
  echo logged_trap
  trap 'exec >&3 3>&-; wait $p; echo trap_end' EXIT
  exit 0
)

# 5B handle-close variant: exec 4>&- inside function releases file immediately
exec 4> closable.txt
echo hi >&4
close_and_rm() { exec 4>&-; rm closable.txt; }
close_and_rm
echo "closed_rm=$([ -e closable.txt ] && echo y || echo n)"

# 5C: command exec, command -p exec, command -- exec, command command exec, function bypass, procsub, builtin exec, error rollback
command exec 4> cmd1; echo t1 >&4; exec 4>&-; echo "c1=$(cat cmd1)"
command -p exec 4> cmd2; echo t2 >&4; exec 4>&-; echo "c2=$(cat cmd2)"
command -p -- exec 4> cmd3; echo t3 >&4; exec 4>&-; echo "c3=$(cat cmd3)"
command command exec 4> cmd4; echo t4 >&4; exec 4>&-; echo "c4=$(cat cmd4)"
(
  exec() { echo func_exec; }
  exec > fn_out
  command exec 4> cmd5
  echo t5 >&4
  command exec 4>&-
  echo "fn_out=$(cat fn_out) c5=$(cat cmd5)"
)
(
  command exec 4> >(cat)
  p=$!
  echo via_cmd_exec >&4
  exec 4>&-
  wait $p
)
(
  c=exec
  $c 4> >(cat)
  p=$!
  echo via_var_exec >&4
  exec 4>&-
  wait $p
)
builtin exec 4> bcmd
echo nope >&4 2>/dev/null; echo "builtin_exec_rc=$?"
exec -z 4> badopt 2>/dev/null; r1=$?
echo nope >&4 2>/dev/null; r2=$?
echo "badopt=$r1:$r2"
exec 4> partial < nonexistent_redir_file 2>/dev/null; r3=$?
echo nope >&4 2>/dev/null; r4=$?
echo "partial=$r3:$r4"

# Sibling audit: POSIX mode special builtin assignment persistence & redir errors vs command prefix
(set -o posix; FOO=orig; FOO=temp exec 4> px1; echo "px_exec_var=$FOO"; exec 4>&-)
(set -o posix; FOO=orig; FOO=temp command exec 4> px2; echo "px_cmdexec_var=$FOO"; exec 4>&-)
(set -o posix; exec < nonexistent_posix_file 2>/dev/null; echo "BAD_EXEC")
echo "px_exec_redir_rc=$?"
(set -o posix; command exec < nonexistent_posix_file 2>/dev/null; echo "px_cmdexec_survived=$?")
(set -o posix; : < nonexistent_posix_file 2>/dev/null; echo "BAD_COLON")
echo "px_colon_redir_rc=$?"
(set -o posix; command : < nonexistent_posix_file 2>/dev/null; echo "px_cmdcolon_survived=$?")
"#,
        ],
        0,
        concat!(
            "after\n",
            "5a_fn:outer=[] inner=[inside]\n",
            "b_after\n",
            "5a_brace:outer=[] inner=[b_in]\n",
            "e_after\n",
            "5a_eval:outer=[] inner=[e_in]\n",
            "after4\n",
            "5a_fd4:out=[] in=[in4] extra=[x4]\n",
            "logged\n",
            "end\n",
            "logged_trap\n",
            "trap_end\n",
            "closed_rm=n\n",
            "c1=t1\n",
            "c2=t2\n",
            "c3=t3\n",
            "c4=t4\n",
            "fn_out=func_exec c5=t5\n",
            "via_cmd_exec\n",
            "via_var_exec\n",
            "builtin_exec_rc=1\n",
            "badopt=2:1\n",
            "partial=1:1\n",
            "px_exec_var=temp\n",
            "px_cmdexec_var=orig\n",
            "px_exec_redir_rc=1\n",
            "px_cmdexec_survived=1\n",
            "px_colon_redir_rc=1\n",
            "px_cmdcolon_survived=1\n",
        ),
    );

    // 7. tail -F on stdin (pipe & redirected file) and tail -n0/-c0 -f on stdin pipe
    w.check(
        &[
            "-c",
            r#"
mkdir -p tail_test && cd tail_test
echo one > tf
out1=$(echo one | tail -F 2>te1); rc1=$?
echo "tF_pipe:rc=$rc1 out=[$out1] err=$(grep -c 'cannot follow' te1)"

out2=$(tail -F < tf 2>te2); rc2=$?
echo "tF_file:rc=$rc2 out=[$out2] err=$(grep -c 'cannot follow' te2)"

out3=$(echo two | tail -n0 -f 2>te3); rc3=$?
echo "tn0f:rc=$rc3 out=[$out3]"

out4=$(echo two | tail -c0 -f 2>te4); rc4=$?
echo "tc0f:rc=$rc4 out=[$out4]"

# Sibling audit: tail -F with multiple files including '-' must fail upfront without printing or hanging
out5=$(tail -F tf - < tf 2>te5); rc5=$?
echo "tF_multi1:rc=$rc5 out=[$out5] err=$(grep -c 'cannot follow' te5)"
out6=$(tail -F - tf < tf 2>te6); rc6=$?
echo "tF_multi2:rc=$rc6 out=[$out6] err=$(grep -c 'cannot follow' te6)"
"#,
        ],
        0,
        concat!(
            "tF_pipe:rc=1 out=[] err=1\n",
            "tF_file:rc=1 out=[] err=1\n",
            "tn0f:rc=0 out=[]\n",
            "tc0f:rc=0 out=[]\n",
            "tF_multi1:rc=1 out=[] err=1\n",
            "tF_multi2:rc=1 out=[] err=1\n",
        ),
    );

    // 9. date -d non-ASCII UTF-8 strings must return status 1 (never panic)
    w.check(
        &[
            "-c",
            r#"
date -u -d '2024年' +%F 2>d1; echo "d1=$? msg=$(grep -c 'invalid date' d1)"
date -u -d '12:00年' +%F 2>d2; echo "d2=$? msg=$(grep -c 'invalid date' d2)"
date -u -d '年am' +%F 2>d3; echo "d3=$? msg=$(grep -c 'invalid date' d3)"
date -u -d '2024-01-01 +年' +%F 2>d4; echo "d4=$? msg=$(grep -c 'invalid date' d4)"
"#,
        ],
        0,
        concat!(
            "d1=1 msg=1\n",
            "d2=1 msg=1\n",
            "d3=1 msg=1\n",
            "d4=1 msg=1\n",
        ),
    );

    // 10. type -a and which -a list active applets and self-shell before shadowed PATH entries
    {
        let fb = w.0.join("fakebin");
        fs::create_dir_all(&fb).unwrap();
        for name in ["awk", "bash", "jq"] {
            let p = fb.join(name);
            fs::write(&p, "#!/bin/sh\necho fake\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
            }
            #[cfg(windows)]
            fs::write(fb.join(format!("{name}.cmd")), "@echo fake\r\n").unwrap();
        }
        let path_sep = if cfg!(windows) { ";" } else { ":" };
        let path_env = format!("{}{path_sep}{}", fb.to_string_lossy(), std::env::var("PATH").unwrap_or_default());
        let run_env = |script: &str, extra: &[(&str, Option<&str>)]| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_flash-sh"));
            cmd.args(["-c", script])
                .current_dir(&w.0)
                .env_remove("FLASH_SH_APPLET")
                .env_remove("FLASH_SH_NO_APPLETS")
                .env_remove("FLASH_SH_SELF_SH")
                .env_remove("FLASH_SH_JQ")
                .env("PATH", &path_env);
            for (k, v) in extra {
                match v {
                    Some(val) => { cmd.env(k, val); }
                    None => { cmd.env_remove(k); }
                }
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "script failed: {}\nstderr: {}", script, String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // Default: awk applet listed before PATH awk; jq PATH listed first (path_first)
        let s1 = run_env(
            r#"
ta_awk=$(type -a awk)
echo "awk_first=$(printf '%s\n' "$ta_awk" | head -n1)"
echo "awk_has_path=$(printf '%s\n' "$ta_awk" | grep -c fakebin/awk)"
wa_awk=$(which -a awk)
echo "wawk_first=$(printf '%s\n' "$wa_awk" | head -n1)"
echo "wawk_has_path=$(printf '%s\n' "$wa_awk" | grep -c fakebin/awk)"
ta_jq=$(type -a jq)
echo "jq_def_first_is_path=$(printf '%s\n' "$ta_jq" | head -n1 | grep -c fakebin/jq)"
"#,
            &[],
        );
        assert_eq!(
            s1,
            concat!(
                "awk_first=awk is a flash-sh applet (built-in coreutils)\n",
                "awk_has_path=1\n",
                "wawk_first=awk\n",
                "wawk_has_path=1\n",
                "jq_def_first_is_path=1\n",
            )
        );

        // FLASH_SH_SELF_SH=1: self-shell listed before PATH bash
        let s2 = run_env(
            r#"
ta_bash=$(type -a bash)
echo "bash_first_is_self=$(printf '%s\n' "$ta_bash" | head -n1 | grep -ci flash-sh)"
echo "bash_has_path=$(printf '%s\n' "$ta_bash" | grep -c fakebin/bash)"
"#,
            &[("FLASH_SH_SELF_SH", Some("1"))],
        );
        assert_eq!(s2, "bash_first_is_self=1\nbash_has_path=1\n");

        // FLASH_SH_SELF_SH=0: PATH bash listed first (no self-shell)
        let s3 = run_env(
            r#"type -a bash | head -n1 | grep -c fakebin/bash"#,
            &[("FLASH_SH_SELF_SH", Some("0"))],
        );
        assert_eq!(s3, "1\n");

        // FLASH_SH_JQ=builtin: jq applet listed before PATH jq
        let s4 = run_env(
            r#"
ta_jq=$(type -a jq)
echo "jq_bi_first=$(printf '%s\n' "$ta_jq" | head -n1)"
echo "jq_bi_has_path=$(printf '%s\n' "$ta_jq" | grep -c fakebin/jq)"
"#,
            &[("FLASH_SH_JQ", Some("builtin"))],
        );
        assert_eq!(s4, "jq_bi_first=jq is a flash-sh applet (built-in coreutils)\njq_bi_has_path=1\n");

        // FLASH_SH_NO_APPLETS=1: PATH awk listed first (no applet)
        let s5 = run_env(
            r#"type -a awk | head -n1 | grep -c fakebin/awk"#,
            &[("FLASH_SH_NO_APPLETS", Some("1"))],
        );
        assert_eq!(s5, "1\n");
    }
}

#[cfg(windows)]
#[test]
fn issue_30_windows_regressions() {
    let w = Work::new();

    // 6A. cp /dev/null, cp file /dev/null, and test / [[ on /dev/null, /dev/zero, /dev/urandom, /dev/fd/N
    w.check(
        &[
            "-c",
            r#"
mkdir -p devnull_test && cd devnull_test
cp /dev/null empty_dst; echo "cp_from_null=$? size=$(wc -c < empty_dst)"
echo hello > src
cp src /dev/null; echo "cp_to_null=$?"
cp missing_file /dev/null 2>/dev/null; echo "cp_missing_null=$?"

# Sibling audit: test / [[ unary predicates on /dev/* and /dev/fd/N on Windows
for dev in /dev/null /dev/zero /dev/urandom; do
  [ -e "$dev" ] && [ -c "$dev" ] && [ -r "$dev" ] && [ -w "$dev" ] && [ ! -f "$dev" ] && [ ! -d "$dev" ]
  echo "test_${dev##*/}=$?"
  [[ -e "$dev" && -c "$dev" && -r "$dev" && -w "$dev" && ! -f "$dev" ]]
  echo "cond_${dev##*/}=$?"
done
[ -e /dev/stdin ] && [ -r /dev/stdin ]; echo "stdin_ok=$?"
[ -e /dev/stdout ] && [ -w /dev/stdout ]; echo "stdout_ok=$?"
[ -e /dev/stderr ] && [ -w /dev/stderr ]; echo "stderr_ok=$?"
exec 3< src
[ -e /dev/fd/3 ] && [ -f /dev/fd/3 ] && [ -r /dev/fd/3 ] && [ -s /dev/fd/3 ]; echo "fd3_open=$?"
exec 3<&-
[ -e /dev/fd/3 ]; echo "fd3_closed=$?"
"#,
        ],
        0,
        concat!(
            "cp_from_null=0 size=0\n",
            "cp_to_null=0\n",
            "cp_missing_null=1\n",
            "test_null=0\n",
            "cond_null=0\n",
            "test_zero=0\n",
            "cond_zero=0\n",
            "test_urandom=0\n",
            "cond_urandom=0\n",
            "stdin_ok=0\n",
            "stdout_ok=0\n",
            "stderr_ok=0\n",
            "fd3_open=0\n",
            "fd3_closed=1\n",
        ),
    );

    // 6B. Case-only directory rename (empty and non-empty) on Windows
    w.check(
        &[
            "-c",
            r#"
mkdir -p case_test && cd case_test
mkdir readme
mv readme README; echo "mv_empty=$?"
ls -1
mkdir -p nonemp && echo hello > nonemp/f
mv nonemp NONEMP; echo "mv_nonemp=$?"
ls -1
cat NONEMP/f
"#,
        ],
        0,
        concat!(
            "mv_empty=0\n",
            "README\n",
            "mv_nonemp=0\n",
            "NONEMP\n",
            "README\n",
            "hello\n",
        ),
    );

    // 8. Windows trailing space / trailing dot filenames must never alias or clobber stripped names
    w.check(
        &[
            "-c",
            r#"
mkdir -p trail_test && cd trail_test
echo keep > a
rm 'a ' 2>/dev/null; echo "rm_sp_missing=$?"
rm a. 2>/dev/null; echo "rm_dot_missing=$?"
echo "a_after_missing=$(cat a)"

echo spaced > 'a '
echo dotted > 'a.'
echo "distinct:$(cat a):$(cat 'a '):$(cat 'a.')"
rm 'a '; echo "rm_sp_ok=$? a=$(cat a)"
rm 'a.'; echo "rm_dot_ok=$? a=$(cat a)"

mkdir -p d && echo in_d > d/f
rm -rf d. 2>/dev/null; echo "rm_rf_ddot=$? df=$(cat d/f)"

# Recursive cp -r, grep -r, and rm -rf on dirs containing trailing-space/dot files
mkdir -p srcd
echo keep_src > srcd/a
echo space_src > 'srcd/a '
cp -r srcd dstd; echo "cpr=$? da=$(cat dstd/a) dasp=$(cat 'dstd/a ')"
grep -r space_src dstd >/dev/null; echo "grepr=$?"
rm -rf srcd dstd; echo "rm_rf_dirs=$? exists=$([ -e srcd ] || [ -e dstd ] && echo y || echo n)"
"#,
        ],
        0,
        concat!(
            "rm_sp_missing=1\n",
            "rm_dot_missing=1\n",
            "a_after_missing=keep\n",
            "distinct:keep:spaced:dotted\n",
            "rm_sp_ok=0 a=keep\n",
            "rm_dot_ok=0 a=keep\n",
            "rm_rf_ddot=0 df=in_d\n",
            "cpr=0 da=keep_src dasp=space_src\n",
            "grepr=0\n",
            "rm_rf_dirs=0 exists=n\n",
        ),
    );

    // 7C. ls -l displays forward-slash symlink targets on Windows (when symlink privilege is held)
    let probe = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
        .args(["-c", "mkdir -p lsl_test/sub && echo hi > lsl_test/file && ln -s ../file lsl_test/sub/link"])
        .env_remove("FLASH_SH_APPLET")
        .current_dir(&w.0)
        .output()
        .unwrap();
    if probe.status.success() {
        let out = Command::new(env!("CARGO_BIN_EXE_flash-sh"))
            .args(["-c", "ls -l lsl_test/sub/link"])
            .env_remove("FLASH_SH_APPLET")
            .current_dir(&w.0)
            .output()
            .unwrap();
        assert!(out.status.success());
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(s.contains("-> ../file"), "expected forward-slash symlink target in ls -l, got: {s}");
        assert!(!s.contains("..\\file"), "unexpected backslash in ls -l symlink target: {s}");
    }
}
