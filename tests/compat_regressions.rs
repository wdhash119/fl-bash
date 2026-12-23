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
printf 'Hello\n' | awk 'BEGIN{IGNORECASE=1} /hello/{print index("Hello","LO"), split("aXb",p,"x")}'
printf "'unclosed" | xargs echo nope 2>/dev/null; echo "xqu=$?"
printf 'a\nb\n' > xa.txt; xargs -a xa.txt --max-args=1 echo | tr '\n' ','
echo
mkdir -p lsd; printf 'x' > lsd/a.txt; printf 'y' > lsd/b.log
ls -m lsd; ls -Q lsd | tr '\n' ','; echo; ls -I '*.log' lsd
"#,
        ],
        0,
        "INS,foo,bar,\na,B,\nAlpha|betA|\n(alpha)\nx -v y\na,c,\na,SEP,c,\n2\nend\nawkrc=2\n10000000000000000\na:b c\n4 2\nxqu=1\na,b,\na.txt, b.log\n\"a.txt\",\"b.log\",\na.txt\n",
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

    // -b / --binary keeps CR as data; no double CR is introduced on write-back
    w.write("bin.txt", "foo\r\nbar\r\n");
    w.check(&["-c", "sed -b -i 's/bar/BAZ/' bin.txt"], 0, "");
    assert_eq!(fs::read(w.0.join("bin.txt")).unwrap(), b"foo\r\nBAZ\r\n");
}

/// 2026-12-23 follow-up: bash-style parse diagnostics (unterminated constructs blame the
/// line they opened on; `eval` / sourced-file prefixes) and the missing `$(` message.
#[test]
fn v110_parse_diagnostic_prefix_regressions() {
    let w = Work::new();
    // unterminated double quote: line the quote opened on
    let o = w.check(&["-c", "echo ok\necho \"unclosed\nmore\nlines"], 2, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 2: unexpected EOF while looking for matching `\"'\n"
    );
    // unterminated ${: bash reports missing `}' at the opening line
    let o = w.check(&["-c", "echo ok\necho ${x\nmore"], 2, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: line 2: unexpected EOF while looking for matching `}'\n"
    );
    // unclosed command substitution: reports the `)' at the EOF line
    let o = w.check(&["-c", "echo ok\necho \"$(echo x\nmore"], 2, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("unexpected EOF while looking for matching `)'"));
    // eval prefix reads `name: eval: line N: message`
    let o = w.check(&["-c", "eval \"if then\""], 2, "");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "flash-sh: eval: line 1: syntax error near unexpected token `then'\n"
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
        "flash-sh: line 1: '1' + 1 : syntax error: operand expected (error token is \"'1' + 1 \")\n"
    );
    let o = w.check(&["-c", "echo $(( @ 1 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("syntax error: operand expected (error token is \"@ 1 \")"));
    let o = w.check(&["-c", "echo $(( 1 + @ ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("syntax error: operand expected (error token is \"@ \")"));
    // in operator position -> invalid arithmetic operator
    let o = w.check(&["-c", "echo $(( 1 @ 2 ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("syntax error: invalid arithmetic operator (error token is \"@ 2 \")"));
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
        "flash-sh: line 1: 1 \\+ 0: syntax error: invalid arithmetic operator (error token is \"\\+ 0\")\n"
    );
    // single quotes are literal in the arithmetic context
    let o = w.check(&["-c", "a=(10 20); echo \"${a['0']}\""], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("syntax error: operand expected (error token is \"'0'\")"));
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
    assert!(String::from_utf8_lossy(&o.stderr).contains("operand expected (error token is \"# c \")"));
    // a newline ends the comment, so the close is found and the arithmetic evaluator
    // reports the `#` text (same as bash)
    let o = w.check(&["-c", "echo $(( 1 + 2 # comment\n))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid arithmetic operator (error token is \"# comment\n\")"));
    // arithmetic command `(( ))` keeps its arithmetic error (no comment scan)
    let o = w.check(&["-c", "(( 1 # c ))"], 1, "");
    assert!(String::from_utf8_lossy(&o.stderr).contains("((: 1 # c : syntax error: invalid arithmetic operator (error token is \"# c \")"));
    // normal arithmetic is untouched
    w.check(&["-c", "echo $(( 1 + 2 * 3 ))"], 0, "7\n");
    w.check(&["-c", "for ((i=0; i<3; i++)); do echo -n $i; done; echo"], 0, "012\n");
}
