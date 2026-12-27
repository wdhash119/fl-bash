//! Static, fail-closed AST checker for `flash-sh --check=read-only` and `--inspect`.
//!
//! IMPORTANT SECURITY BOUNDARY:
//! This module performs purely static analysis on `flash-sh`'s parsed AST without executing
//! any command, expanding any variable, or reading target files. It is an advisory classifier
//! intended for upper-layer callers (e.g. approval/guard layers) to eliminate parser drift on
//! common static read-only commands. It is **not** an OS sandbox and does not enforce
//! workspace-write isolation at runtime.

use crate::ast::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckMode {
    ReadOnly,
    Inspect,
}

#[derive(Debug, Clone)]
pub struct RedirSummary {
    pub op: &'static str,
    pub target: String,
    pub dynamic: bool,
}

#[derive(Debug, Clone)]
pub struct CheckReport {
    pub mode: &'static str,
    pub verdict: &'static str,
    pub safe: bool,
    pub reasons: Vec<String>,
    pub commands: Vec<String>,
    pub features: Vec<String>,
    pub redirs: Vec<RedirSummary>,
    pub dynamic: bool,
    pub syntax_error: Option<String>,
}

impl CheckReport {
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(256);
        s.push('{');
        s.push_str("\"mode\":");
        push_json_str(&mut s, self.mode);
        s.push_str(",\"verdict\":");
        push_json_str(&mut s, self.verdict);
        s.push_str(",\"safe\":");
        s.push_str(if self.safe { "true" } else { "false" });
        s.push_str(",\"reasons\":[");
        for (i, r) in self.reasons.iter().enumerate() {
            if i > 0 { s.push(','); }
            push_json_str(&mut s, r);
        }
        s.push_str("],\"commands\":[");
        for (i, c) in self.commands.iter().enumerate() {
            if i > 0 { s.push(','); }
            push_json_str(&mut s, c);
        }
        s.push_str("],\"features\":[");
        for (i, f) in self.features.iter().enumerate() {
            if i > 0 { s.push(','); }
            push_json_str(&mut s, f);
        }
        s.push_str("],\"redirs\":[");
        for (i, r) in self.redirs.iter().enumerate() {
            if i > 0 { s.push(','); }
            s.push_str("{\"op\":");
            push_json_str(&mut s, r.op);
            s.push_str(",\"target\":");
            push_json_str(&mut s, &r.target);
            s.push_str(",\"dynamic\":");
            s.push_str(if r.dynamic { "true" } else { "false" });
            s.push('}');
        }
        s.push_str("],\"dynamic\":");
        s.push_str(if self.dynamic { "true" } else { "false" });
        s.push_str(",\"syntax_error\":");
        match &self.syntax_error {
            Some(e) => push_json_str(&mut s, e),
            None => s.push_str("null"),
        }
        s.push('}');
        s
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn analyze(src: &str, mode: CheckMode) -> (CheckReport, i32) {
    let mode_name = match mode {
        CheckMode::ReadOnly => "read-only",
        CheckMode::Inspect => "inspect",
    };
    let prog = match crate::parser::parse_script(src) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("line {}: {}", e.line, e.msg);
            let rep = CheckReport {
                mode: mode_name,
                verdict: "syntax-error",
                safe: false,
                reasons: vec![msg.clone()],
                commands: vec![],
                features: vec![],
                redirs: vec![],
                dynamic: false,
                syntax_error: Some(msg),
            };
            return (rep, 2);
        }
    };

    let mut st = Checker::default();
    st.visit_program(&prog);
    if st.commands.is_empty() && st.reasons.is_empty() {
        st.deny("no command recognised");
    }
    let safe = st.reasons.is_empty();
    let verdict = if safe { "read-only" } else { "denied" };
    let code = match mode {
        CheckMode::ReadOnly => if safe { 0 } else { 1 },
        CheckMode::Inspect => 0,
    };
    let rep = CheckReport {
        mode: mode_name,
        verdict,
        safe,
        reasons: st.reasons,
        commands: st.commands,
        features: st.features,
        redirs: st.redirs,
        dynamic: st.dynamic,
        syntax_error: None,
    };
    (rep, code)
}

#[derive(Default)]
struct Checker {
    reasons: Vec<String>,
    commands: Vec<String>,
    features: Vec<String>,
    redirs: Vec<RedirSummary>,
    dynamic: bool,
}

#[derive(Default)]
struct WordInfo {
    text: String,
    dynamic: bool,
    has_unquoted_glob: bool,
    has_unquoted_brace: bool,
    quoted: bool,
}

impl Checker {
    fn deny(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        if !self.reasons.contains(&m) {
            self.reasons.push(m);
        }
    }

    fn add_feature(&mut self, f: &str) {
        if !self.features.iter().any(|x| x == f) {
            self.features.push(f.to_string());
        }
    }

    fn add_command(&mut self, c: &str) {
        if !self.commands.iter().any(|x| x == c) {
            self.commands.push(c.to_string());
        }
    }

    fn inspect_word(&mut self, w: &Word) -> WordInfo {
        let mut info = WordInfo::default();
        for p in &w.parts {
            self.inspect_part(p, false, &mut info);
        }
        info
    }

    fn inspect_part(&mut self, p: &WordPart, in_dq: bool, info: &mut WordInfo) {
        match p {
            WordPart::Lit(s) => {
                if !in_dq {
                    if has_glob_meta(s) {
                        info.has_unquoted_glob = true;
                    }
                    if has_brace_exp_meta(s) {
                        info.has_unquoted_brace = true;
                    }
                }
                info.text.push_str(s);
            }
            WordPart::SQ(s) => {
                info.quoted = true;
                info.text.push_str(s);
            }
            WordPart::DQ(parts) => {
                info.quoted = true;
                for sub in parts {
                    self.inspect_part(sub, true, info);
                }
            }
            WordPart::ExtQuote(_, decoded) => {
                info.quoted = true;
                info.text.push_str(decoded);
            }
            WordPart::Param(_) => {
                info.dynamic = true;
                self.dynamic = true;
                self.add_feature("$");
                self.deny("parameter expansion is fail-closed in read-only mode");
            }
            WordPart::CmdSub(_) => {
                info.dynamic = true;
                self.dynamic = true;
                self.add_feature("$()");
                self.deny("command substitution is fail-closed in read-only mode");
            }
            WordPart::ProcSub(_, _) => {
                info.dynamic = true;
                self.dynamic = true;
                self.add_feature("<()");
                self.deny("process substitution is fail-closed in read-only mode");
            }
            WordPart::Arith(_) => {
                info.dynamic = true;
                self.dynamic = true;
                self.add_feature("$(())");
                self.deny("arithmetic expansion is fail-closed in read-only mode");
            }
            WordPart::Tilde(_) => {
                info.dynamic = true;
                self.dynamic = true;
                self.add_feature("~");
                self.deny("tilde expansion is fail-closed in read-only mode");
            }
        }
    }

    fn visit_program(&mut self, prog: &Program) {
        for item in &prog.items {
            if item.background {
                self.add_feature("&");
                self.deny("background job '&' is not allowed in read-only mode");
            }
            self.visit_andor(&item.cmd);
        }
    }

    fn visit_andor(&mut self, ao: &AndOr) {
        self.visit_pipeline(&ao.first);
        for (op, pl) in &ao.rest {
            self.add_feature(match op {
                AndOrOp::And => "&&",
                AndOrOp::Or => "||",
            });
            self.visit_pipeline(pl);
        }
    }

    fn visit_pipeline(&mut self, pl: &Pipeline) {
        if pl.cmds.len() > 1 {
            self.add_feature("|");
        }
        for cmd in &pl.cmds {
            self.visit_command(cmd);
        }
    }

    fn visit_command(&mut self, cmd: &Command) {
        match cmd {
            Command::Simple(sc) => self.visit_simple(sc),
            Command::FuncDef(_, _, _) => {
                self.add_feature("funcdef");
                self.deny("function definition is not allowed in read-only mode");
            }
            Command::Compound(c, redirs) => {
                self.check_redirs(redirs);
                match c {
                    Compound::Brace(p) => self.visit_program(p),
                    Compound::If(arms, els) => {
                        for (cond, body) in arms {
                            self.visit_program(cond);
                            self.visit_program(body);
                        }
                        if let Some(e) = els {
                            self.visit_program(e);
                        }
                    }
                    Compound::Cond(expr, _) => {
                        self.add_command("[[");
                        self.visit_cond(expr);
                    }
                    Compound::Subshell(_) => {
                        self.add_feature("()");
                        self.deny("subshell '( ... )' is fail-closed in read-only mode");
                    }
                    Compound::For(..) | Compound::ArithFor(..) => {
                        self.add_feature("for");
                        self.deny("for loop is fail-closed in read-only mode");
                    }
                    Compound::While(_, _, until) => {
                        self.add_feature(if *until { "until" } else { "while" });
                        self.deny("while/until loop is fail-closed in read-only mode");
                    }
                    Compound::Case(..) => {
                        self.add_feature("case");
                        self.deny("case statement is fail-closed in read-only mode");
                    }
                    Compound::Arith(..) => {
                        self.add_feature("(())");
                        self.deny("arithmetic command '(( ... ))' is not allowed in read-only mode");
                    }
                }
            }
        }
    }

    fn visit_cond(&mut self, expr: &CondExpr) {
        match expr {
            CondExpr::And(a, b) | CondExpr::Or(a, b) => {
                self.visit_cond(a);
                self.visit_cond(b);
            }
            CondExpr::Not(a) => self.visit_cond(a),
            CondExpr::Unary(_, w) | CondExpr::Word(w) => {
                let _ = self.inspect_word(w);
            }
            CondExpr::Binary(_, a, b) => {
                let _ = self.inspect_word(a);
                let _ = self.inspect_word(b);
            }
        }
    }

    fn check_redirs(&mut self, redirs: &[Redir]) {
        for r in redirs {
            let op_s = redir_op_str(&r.op);
            if r.fd_var.is_some() {
                self.dynamic = true;
                self.add_feature(">");
                self.deny("dynamic file descriptor variable redirection is not allowed in read-only mode");
            }
            let tinfo = self.inspect_word(&r.target);
            let target_disp = if tinfo.dynamic {
                "<dynamic>".to_string()
            } else {
                tinfo.text.clone()
            };
            self.redirs.push(RedirSummary {
                op: op_s,
                target: target_disp.clone(),
                dynamic: tinfo.dynamic,
            });
            if tinfo.dynamic {
                self.deny(format!("redirection '{}' uses dynamic target", op_s));
                continue;
            }
            if tinfo.has_unquoted_glob || tinfo.has_unquoted_brace {
                self.deny(format!("redirection '{}' uses glob or brace expansion", op_s));
                continue;
            }
            match r.op {
                RedirOp::In | RedirOp::HereString => {}
                RedirOp::HereDoc => {
                    if let Some(body) = r.heredoc.as_ref().and_then(|c| c.get()) {
                        let _ = self.inspect_word(body);
                    }
                }
                RedirOp::DupIn => {
                    if !is_fd_dup_target(&tinfo.text) {
                        self.deny(format!("redirection '{}' has non-descriptor target '{}'", op_s, tinfo.text));
                    }
                }
                RedirOp::DupOut => {
                    if is_fd_dup_target(&tinfo.text) || (r.fd.is_none() && tinfo.text == "/dev/null") {
                        // Safe fd routing (2>&1, >&2, 2>&-) or >&/dev/null.
                    } else {
                        self.add_feature(">");
                        self.deny(format!("output redirection '{}' writes to '{}'", op_s, tinfo.text));
                    }
                }
                RedirOp::Out | RedirOp::Append | RedirOp::Clobber | RedirOp::AndOut | RedirOp::AndAppend => {
                    if tinfo.text != "/dev/null" {
                        self.add_feature(">");
                        self.deny(format!("output redirection '{}' writes to '{}'", op_s, tinfo.text));
                    }
                }
                RedirOp::InOut => {
                    self.add_feature(">");
                    self.deny(format!("read-write redirection '<>' opens '{}' for writing", tinfo.text));
                }
            }
        }
    }

    fn visit_simple(&mut self, sc: &SimpleCmd) {
        if !sc.assigns.is_empty() || !sc.decl_assigns.is_empty() {
            self.add_feature("assign");
            self.deny("variable assignment is not allowed in read-only mode");
            for a in &sc.assigns {
                if let Some(idx) = &a.index {
                    let _ = self.inspect_word(idx);
                }
                match &a.value {
                    AssignValue::Scalar(w) => { let _ = self.inspect_word(w); }
                    AssignValue::Array(ws) => {
                        for w in ws {
                            let _ = self.inspect_word(w);
                        }
                    }
                }
            }
        }
        self.check_redirs(&sc.redirs);
        if sc.words.is_empty() {
            if sc.assigns.is_empty() {
                self.deny("empty command");
            }
            return;
        }
        let head = self.inspect_word(&sc.words[0]);
        let mut args = Vec::with_capacity(sc.words.len().saturating_sub(1));
        for w in &sc.words[1..] {
            args.push(self.inspect_word(w));
        }

        if head.dynamic || head.has_unquoted_glob || head.has_unquoted_brace || head.text.is_empty() {
            self.deny("command name is dynamic or uses expansion");
            return;
        }
        self.add_command(&head.text);
        if head.text.contains('/') || head.text.contains('\\') || head.text.contains(':') {
            self.deny(format!("path-qualified command '{}' is not allowed in read-only mode", head.text));
            return;
        }

        // Guard arguments: reject brace expansion and option-injecting unquoted globs before `--`.
        let mut after_dd = false;
        for a in &args {
            if !after_dd && !a.quoted && a.text == "--" {
                after_dd = true;
                continue;
            }
            if a.has_unquoted_brace {
                self.deny(format!("brace expansion in argument '{}' is fail-closed in read-only mode", a.text));
            }
            if !after_dd && a.has_unquoted_glob && starts_with_glob_or_dash(&a.text) {
                self.deny(format!("unquoted glob '{}' may expand to an option flag", a.text));
            }
        }

        self.check_command_policy(&head.text, &args);
    }

    fn check_command_policy(&mut self, head: &str, args: &[WordInfo]) {
        match head {
            // Pure read-only shell builtins
            "true" | "false" | ":" | "pwd" | "echo" | "test" | "[" => {}
            "printf" => {
                for a in args {
                    if !a.quoted && a.text == "--" {
                        break;
                    }
                    if a.text.starts_with("-v") {
                        self.deny("printf -v assigns a shell variable");
                        break;
                    }
                    if !a.text.starts_with('-') || a.text == "-" {
                        break;
                    }
                }
            }
            // Pure inspection applets with no file-writing flags
            "cat" | "head" | "tail" | "wc" | "ls" | "stat" | "paste" | "comm" | "join" | "tac"
            | "rev" | "seq" | "basename" | "dirname" | "realpath" | "readlink" | "md5sum"
            | "sha256sum" | "du" | "nproc" | "uname" | "whoami" | "id" | "cmp" | "diff"
            | "od" | "grep" | "egrep" | "fgrep" => {}
            // Inspection applets that in some implementations accept -o / --output
            "base64" | "tr" | "fold" | "nl" | "cut" => {
                if has_output_flag(args) {
                    self.deny(format!("{} output flag (-o/--output) is not allowed in read-only mode", head));
                }
            }
            "date" => {
                for a in args {
                    if !a.quoted && a.text == "--" {
                        break;
                    }
                    if a.text == "-s" || a.text.starts_with("-s") || a.text == "--set" || a.text.starts_with("--set=") {
                        self.deny("date -s/--set modifies system time");
                        break;
                    }
                }
            }
            "sort" => {
                for a in args {
                    if !a.quoted && a.text == "--" {
                        break;
                    }
                    if is_short_flag_with(&a.text, 'o')
                        || a.text == "--output"
                        || a.text.starts_with("--output=")
                        || a.text == "--compress-program"
                        || a.text.starts_with("--compress-program=")
                    {
                        self.deny("sort -o/--output/--compress-program is not allowed in read-only mode");
                        break;
                    }
                }
            }
            "uniq" => {
                let mut pos = 0usize;
                let mut after_dd = false;
                let mut skip_next = false;
                for a in args {
                    if a.has_unquoted_glob {
                        self.deny("uniq with unquoted glob may expand to an output file operand");
                        break;
                    }
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    if !after_dd && !a.quoted && a.text == "--" {
                        after_dd = true;
                        continue;
                    }
                    if !after_dd && a.text.starts_with('-') && a.text != "-" {
                        if matches!(a.text.as_str(), "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars") {
                            skip_next = true;
                        }
                        continue;
                    }
                    pos += 1;
                    if pos >= 2 {
                        self.deny("uniq with two file arguments writes to the second file");
                        break;
                    }
                }
            }
            "find" => {
                for a in args {
                    let t = a.text.as_str();
                    if t == "-delete"
                        || t.starts_with("-exec")
                        || t.starts_with("-ok")
                        || t.starts_with("-fprint")
                        || t.starts_with("-fls")
                    {
                        self.deny(format!("find action '{}' may modify files or execute commands", t));
                    }
                }
            }
            "sed" => self.check_sed(args),
            "awk" | "gawk" | "mawk" | "nawk" => self.check_awk(args),
            "jq" => {
                for a in args {
                    if !a.quoted && a.text == "--" {
                        break;
                    }
                    let t = a.text.as_str();
                    if is_short_flag_with(t, 'f')
                        || is_short_flag_with(t, 'L')
                        || t == "--from-file"
                        || t.starts_with("--from-file=")
                        || t == "--rawfile"
                        || t.starts_with("--rawfile=")
                        || t == "--slurpfile"
                        || t.starts_with("--slurpfile=")
                        || t == "--library-path"
                        || t.starts_with("--library-path=")
                    {
                        self.deny(format!("jq option '{}' loads external script/library files", t));
                        break;
                    }
                }
            }
            "git" => self.check_git(args),
            other => {
                self.deny(format!("command '{}' is not in the read-only allowlist", other));
            }
        }
    }

    fn check_sed(&mut self, args: &[WordInfo]) {
        let mut scripts: Vec<&str> = Vec::new();
        let mut saw_e = false;
        let mut i = 0;
        let mut after_dd = false;
        while i < args.len() {
            let a = &args[i];
            let t = a.text.as_str();
            if !after_dd && !a.quoted && t == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if !after_dd && t.starts_with('-') && t != "-" {
                if t == "--in-place" || t.starts_with("--in-place=") {
                    self.deny("sed -i/--in-place modifies files in place");
                    return;
                }
                if t == "--file" || t.starts_with("--file=") {
                    self.deny("sed -f/--file cannot be statically audited");
                    return;
                }
                if t == "--expression" {
                    saw_e = true;
                    i += 1;
                    match args.get(i) {
                        Some(s) => scripts.push(&s.text),
                        None => {
                            self.deny("sed --expression missing script argument");
                            return;
                        }
                    }
                    i += 1;
                    continue;
                }
                if let Some(rest) = t.strip_prefix("--expression=") {
                    saw_e = true;
                    scripts.push(rest);
                    i += 1;
                    continue;
                }
                if !t.starts_with("--") {
                    let bytes = t.as_bytes();
                    let mut k = 1;
                    while k < bytes.len() {
                        match bytes[k] {
                            b'i' => {
                                self.deny("sed -i/--in-place modifies files in place");
                                return;
                            }
                            b'f' => {
                                self.deny("sed -f/--file cannot be statically audited");
                                return;
                            }
                            b'e' => {
                                saw_e = true;
                                let after = &t[k + 1..];
                                if !after.is_empty() {
                                    scripts.push(after);
                                } else {
                                    i += 1;
                                    match args.get(i) {
                                        Some(s) => scripts.push(&s.text),
                                        None => {
                                            self.deny("sed -e missing script argument");
                                            return;
                                        }
                                    }
                                }
                                break;
                            }
                            b'n' | b'E' | b'r' | b'z' | b'u' | b's' => {}
                            c => {
                                self.deny(format!("sed option '-{}' is fail-closed in read-only mode", c as char));
                                return;
                            }
                        }
                        k += 1;
                    }
                    i += 1;
                    continue;
                }
                if !matches!(
                    t,
                    "--quiet" | "--silent" | "--regexp-extended" | "--null-data"
                        | "--unbuffered" | "--separate" | "--posix"
                ) {
                    self.deny(format!("sed option '{}' is fail-closed in read-only mode", t));
                    return;
                }
                i += 1;
                continue;
            }
            if !saw_e && scripts.is_empty() {
                scripts.push(t);
            }
            i += 1;
        }
        if scripts.is_empty() {
            self.deny("sed missing script argument");
            return;
        }
        for s in scripts {
            if sed_script_is_dangerous(s) {
                self.deny("sed script contains write/exec/read command (e/w/W/r/R) or unparseable syntax");
                return;
            }
        }
    }

    fn check_awk(&mut self, args: &[WordInfo]) {
        let mut scripts: Vec<&str> = Vec::new();
        let mut saw_e = false;
        let mut i = 0;
        let mut after_dd = false;
        while i < args.len() {
            let a = &args[i];
            let t = a.text.as_str();
            if !after_dd && !a.quoted && t == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if !after_dd && t.starts_with('-') && t != "-" {
                if t.starts_with("--") {
                    if matches!(
                        t,
                        "--file" | "--exec" | "--include" | "--load" | "--profile" | "--pretty-print"
                            | "--dump-variables" | "--source-file" | "--compat" | "--sandbox"
                    ) || t.starts_with("--file=")
                        || t.starts_with("--exec=")
                        || t.starts_with("--include=")
                        || t.starts_with("--load=")
                        || t.starts_with("--profile=")
                        || t.starts_with("--pretty-print=")
                        || t.starts_with("--dump-variables=")
                    {
                        self.deny(format!("awk option '{}' is not allowed in read-only mode", t));
                        return;
                    }
                    if t == "--source" {
                        saw_e = true;
                        i += 1;
                        match args.get(i) {
                            Some(s) => scripts.push(&s.text),
                            None => {
                                self.deny("awk --source missing program argument");
                                return;
                            }
                        }
                        i += 1;
                        continue;
                    }
                    if let Some(rest) = t.strip_prefix("--source=") {
                        saw_e = true;
                        scripts.push(rest);
                        i += 1;
                        continue;
                    }
                    if matches!(t, "--field-separator" | "--assign") {
                        i += 2;
                        continue;
                    }
                    if t.starts_with("--field-separator=") || t.starts_with("--assign=") || matches!(t, "--posix" | "--traditional" | "--characters-as-bytes" | "--re-interval") {
                        i += 1;
                        continue;
                    }
                    self.deny(format!("unrecognized awk option '{}' is fail-closed in read-only mode", t));
                    return;
                }
                let bytes = t.as_bytes();
                let mut k = 1;
                while k < bytes.len() {
                    match bytes[k] {
                        b'F' | b'v' => {
                            if k + 1 >= bytes.len() {
                                i += 1;
                            }
                            break;
                        }
                        b'e' => {
                            saw_e = true;
                            let after = &t[k + 1..];
                            if !after.is_empty() {
                                scripts.push(after);
                            } else {
                                i += 1;
                                match args.get(i) {
                                    Some(s) => scripts.push(&s.text),
                                    None => {
                                        self.deny("awk -e missing program argument");
                                        return;
                                    }
                                }
                            }
                            break;
                        }
                        b'b' | b'c' | b'r' | b'P' | b'S' | b't' => {}
                        c => {
                            self.deny(format!("awk option '-{}' is not allowed in read-only mode", c as char));
                            return;
                        }
                    }
                    k += 1;
                }
                i += 1;
                continue;
            }
            if !saw_e && scripts.is_empty() {
                scripts.push(t);
            }
            i += 1;
        }
        if scripts.is_empty() {
            self.deny("awk missing program argument");
            return;
        }
        for s in scripts {
            if let Some(why) = awk_script_danger(s) {
                self.deny(why);
                return;
            }
        }
    }

    fn check_git(&mut self, args: &[WordInfo]) {
        // Parse global git flags up to subcommand.
        let mut i = 0;
        while i < args.len() {
            let t = args[i].text.as_str();
            if !t.starts_with('-') {
                break;
            }
            if t == "-c"
                || t.starts_with("-c")
                || t == "--config-env"
                || t.starts_with("--config-env=")
                || t == "--exec-path"
                || t.starts_with("--exec-path=")
                || t == "--upload-pack"
                || t.starts_with("--upload-pack=")
                || t == "--receive-pack"
                || t.starts_with("--receive-pack=")
            {
                self.deny(format!("git global option '{}' can inject executable config/helpers", t));
                return;
            }
            if matches!(t, "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix") {
                i += 2;
                continue;
            }
            if matches!(
                t,
                "--no-pager" | "-P" | "--literal-pathspecs"
                    | "--glob-pathspecs" | "--noglob-pathspecs" | "--icase-pathspecs"
                    | "--no-optional-locks" | "--no-replace-objects" | "--bare"
                    | "--version" | "-v" | "--help" | "-h"
            ) || t.starts_with("-C")
                || t.starts_with("--git-dir=")
                || t.starts_with("--work-tree=")
                || t.starts_with("--namespace=")
            {
                i += 1;
                continue;
            }
            self.deny(format!("git global option '{}' is fail-closed in read-only mode", t));
            return;
        }
        let Some(sub) = args.get(i).map(|w| w.text.as_str()) else {
            // `git --version` / bare `git`
            return;
        };
        let sub_args = &args[i + 1..];
        for a in sub_args {
            if !a.quoted && a.text == "--" {
                break;
            }
            if a.text == "--output"
                || a.text.starts_with("--output=")
                || a.text == "--ext-diff"
                || a.text == "--open-files-in-pager"
                || a.text.starts_with("--open-files-in-pager=")
                || (sub == "grep" && (a.text == "-O" || is_short_flag_with(&a.text, 'O')))
            {
                self.deny(format!("git {} option '{}' may write files or run external helpers", sub, a.text));
                return;
            }
        }
        if !git_subcommand_is_readonly(sub, sub_args) {
            self.deny(format!("git subcommand '{}' is not read-only", sub));
        }
    }
}

fn redir_op_str(op: &RedirOp) -> &'static str {
    match op {
        RedirOp::Out => ">",
        RedirOp::Append => ">>",
        RedirOp::In => "<",
        RedirOp::InOut => "<>",
        RedirOp::DupOut => ">&",
        RedirOp::DupIn => "<&",
        RedirOp::AndOut => "&>",
        RedirOp::AndAppend => "&>>",
        RedirOp::Clobber => ">|",
        RedirOp::HereDoc => "<<",
        RedirOp::HereString => "<<<",
    }
}

fn is_fd_dup_target(s: &str) -> bool {
    if s == "-" {
        return true;
    }
    let digits = s.strip_suffix('-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn has_glob_meta(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
        || s.contains("@(")
        || s.contains("!(")
        || s.contains("+(")
}

fn has_brace_exp_meta(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut j = i + 1;
            let mut depth = 1usize;
            let mut saw_sep = false;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    b',' if depth == 1 => saw_sep = true,
                    b'.' if depth == 1 && j + 1 < bytes.len() && bytes[j + 1] == b'.' => saw_sep = true,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 && saw_sep {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn starts_with_glob_or_dash(s: &str) -> bool {
    matches!(s.as_bytes().first(), Some(b'*' | b'?' | b'[' | b'-'))
        || s.starts_with("@(")
        || s.starts_with("!(")
        || s.starts_with("+(")
}

fn is_short_flag_with(tok: &str, flag: char) -> bool {
    tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 && tok[1..].contains(flag)
}

fn has_output_flag(args: &[WordInfo]) -> bool {
    for a in args {
        if !a.quoted && a.text == "--" {
            break;
        }
        let t = a.text.as_str();
        if t == "-o" || t == "--output" || t.starts_with("--output=") || is_short_flag_with(t, 'o') {
            return true;
        }
    }
    false
}

/// Strictly inspect a `sed` script for commands/flags that write files, read external files,
/// or execute shell commands (`e`, `w`, `W`, `r`, `R`, `s///e`, `s///w`, `s///W`). Fail-closed.
fn sed_script_is_dangerous(prog: &str) -> bool {
    let chars: Vec<char> = prog.chars().collect();
    let n = chars.len();
    let mut i = 0usize;

    let skip_delim = |i: &mut usize, delim: char, allow_bracket: bool| -> bool {
        let mut in_br = false;
        while *i < n {
            let ch = chars[*i];
            if !in_br && ch == delim {
                *i += 1;
                return true;
            }
            if ch == '\\' && *i + 1 < n {
                *i += 2;
                continue;
            }
            if allow_bracket && !in_br && ch == '[' {
                in_br = true;
                *i += 1;
                if *i < n && matches!(chars[*i], '^' | '!') {
                    *i += 1;
                }
                if *i < n && chars[*i] == ']' {
                    *i += 1;
                }
                continue;
            }
            if in_br {
                if ch == '[' && *i + 1 < n && matches!(chars[*i + 1], ':' | '.' | '=') {
                    let kind = chars[*i + 1];
                    *i += 2;
                    while *i < n {
                        let cc = chars[*i];
                        *i += 1;
                        if cc == kind && *i < n && chars[*i] == ']' {
                            *i += 1;
                            break;
                        }
                    }
                    continue;
                }
                if ch == ']' {
                    in_br = false;
                }
            }
            *i += 1;
        }
        false
    };

    while i < n {
        while i < n && matches!(chars[i], ' ' | '\t' | ';' | '\n' | '\r' | '{' | '}') {
            i += 1;
        }
        if i >= n {
            break;
        }
        if chars[i] == '#' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Skip addresses (`1`, `$`, `/re/`, `\c re c`, `,`, `~`, `+`, `!`)
        while i < n {
            while i < n && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            if i >= n {
                break;
            }
            let ch = chars[i];
            if ch.is_ascii_digit() || matches!(ch, '$' | ',' | '~' | '+' | '!') {
                i += 1;
                continue;
            }
            if ch == '/' {
                i += 1;
                if !skip_delim(&mut i, '/', true) {
                    return true;
                }
                while i < n && matches!(chars[i], 'I' | 'i') {
                    i += 1;
                }
                continue;
            }
            if ch == '\\' && i + 1 < n {
                let d = chars[i + 1];
                i += 2;
                if !skip_delim(&mut i, d, true) {
                    return true;
                }
                while i < n && matches!(chars[i], 'I' | 'i') {
                    i += 1;
                }
                continue;
            }
            break;
        }
        if i >= n {
            break;
        }
        let cmd = chars[i];
        i += 1;
        if matches!(cmd, '{' | '}' | ';' | '\n' | '\r') {
            continue;
        }
        if matches!(cmd, 'e' | 'w' | 'W' | 'r' | 'R') {
            return true;
        }
        if cmd == 's' || cmd == 'y' {
            if i >= n {
                return true;
            }
            let delim = chars[i];
            i += 1;
            if !skip_delim(&mut i, delim, cmd == 's') {
                return true;
            }
            if !skip_delim(&mut i, delim, false) {
                return true;
            }
            if cmd == 's' {
                while i < n && !matches!(chars[i], ';' | '\n' | '\r' | '}') {
                    if matches!(chars[i], 'e' | 'w' | 'W') {
                        return true;
                    }
                    i += 1;
                }
            }
            continue;
        }
        if matches!(cmd, 'a' | 'i' | 'c') {
            while i < n {
                if chars[i] == '\\' && i + 1 < n && chars[i + 1] == '\n' {
                    i += 2;
                    continue;
                }
                if chars[i] == '\n' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        while i < n && !matches!(chars[i], ';' | '\n' | '\r' | '}') {
            i += 1;
        }
    }
    false
}

/// Strictly inspect an `awk` script for shell execution (`system`, `|`, `|&`, `getline`)
/// or file output redirection (`>>`, or unparenthesized `>` inside `print`/`printf`). Fail-closed.
fn awk_script_danger(src: &str) -> Option<&'static str> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut stripped = String::with_capacity(n);
    let mut i = 0usize;
    let mut operand = false;

    while i < n {
        let ch = bytes[i];
        if ch == b'\\' && i + 1 < n && bytes[i + 1] == b'\n' {
            i += 2;
            continue;
        }
        if ch == b'\\' && i + 2 < n && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
            i += 3;
            continue;
        }
        if matches!(ch, b' ' | b'\t' | b'\r') {
            stripped.push(' ');
            i += 1;
            continue;
        }
        if ch == b'#' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'\n' {
            stripped.push('\n');
            i += 1;
            operand = false;
            continue;
        }
        if ch == b'"' {
            i += 1;
            while i < n && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i >= n {
                return Some("awk script has unclosed string literal");
            }
            i += 1;
            stripped.push_str("\"\"");
            operand = true;
            continue;
        }
        if ch == b'/' && !operand {
            i += 1;
            let mut in_br = false;
            while i < n && (bytes[i] != b'/' || in_br) {
                let c = bytes[i];
                if c == b'\n' {
                    return Some("awk script has unclosed regex literal");
                }
                if c == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if c == b'[' && !in_br {
                    in_br = true;
                    i += 1;
                    if i < n && bytes[i] == b'^' { i += 1; }
                    if i < n && bytes[i] == b']' { i += 1; }
                    continue;
                }
                if c == b'[' && in_br && i + 1 < n && bytes[i + 1] == b':' {
                    i += 2;
                    while i < n && !(bytes[i] == b']' && bytes[i - 1] == b':') {
                        i += 1;
                    }
                    if i < n { i += 1; }
                    continue;
                }
                if c == b']' && in_br {
                    in_br = false;
                }
                i += 1;
            }
            if i >= n {
                return Some("awk script has unclosed regex literal");
            }
            i += 1;
            stripped.push_str("//");
            operand = true;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            if word == "system" {
                return Some("awk system() executes shell commands");
            }
            if word == "getline" {
                return Some("awk getline is fail-closed in read-only mode");
            }
            stripped.push_str(word);
            operand = !matches!(
                word,
                "return" | "print" | "printf" | "if" | "else" | "while" | "for" | "do"
                    | "in" | "delete" | "exit" | "next" | "nextfile" | "switch" | "case"
            );
            continue;
        }
        if ch.is_ascii_digit() || (ch == b'.' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                stripped.push(bytes[i] as char);
                i += 1;
            }
            operand = true;
            continue;
        }
        if i + 1 < n && ((ch == b'+' && bytes[i + 1] == b'+') || (ch == b'-' && bytes[i + 1] == b'-')) {
            stripped.push(ch as char);
            stripped.push(ch as char);
            i += 2;
            operand = true;
            continue;
        }
        // Safe to push ASCII or UTF-8 char
        if ch == b'@' {
            return Some("awk '@' directive (@load/@include) is fail-closed in read-only mode");
        }
        let c = src[i..].chars().next().unwrap();
        stripped.push(c);
        i += c.len_utf8();
        operand = matches!(c, ')' | ']' | '$');
    }

    // Scan stripped tokens for `>>`, single `|` / `|&`, and `print`/`printf` unparenthesized `>`.
    let sb = stripped.as_bytes();
    let sn = sb.len();
    let mut k = 0usize;
    let mut in_print = false;
    let mut print_paren_depth = 0usize;
    while k < sn {
        let c = sb[k];
        if c.is_ascii_alphabetic() || c == b'_' {
            let st = k;
            while k < sn && (sb[k].is_ascii_alphanumeric() || sb[k] == b'_') {
                k += 1;
            }
            let w = &stripped[st..k];
            if w == "print" || w == "printf" {
                in_print = true;
                print_paren_depth = 0;
            }
            continue;
        }
        match c {
            b';' | b'}' | b'\n' => {
                in_print = false;
                print_paren_depth = 0;
                k += 1;
            }
            b'(' => {
                if in_print {
                    print_paren_depth += 1;
                }
                k += 1;
            }
            b')' => {
                if in_print && print_paren_depth > 0 {
                    print_paren_depth -= 1;
                }
                k += 1;
            }
            b'|' => {
                if k + 1 < sn && sb[k + 1] == b'|' {
                    k += 2; // logical OR `||`
                } else {
                    return Some("awk pipe/coprocess '|' executes external commands");
                }
            }
            b'>' => {
                if k + 1 < sn && sb[k + 1] == b'>' {
                    return Some("awk append redirection '>>' writes to a file");
                }
                if k + 1 < sn && sb[k + 1] == b'=' {
                    k += 2; // `>=` comparison
                    continue;
                }
                if in_print && print_paren_depth == 0 {
                    return Some("awk output redirection '>' writes to a file");
                }
                k += 1;
            }
            _ => {
                k += 1;
            }
        }
    }
    None
}

fn git_subcommand_is_readonly(sub: &str, args: &[WordInfo]) -> bool {
    const GIT_RO_SUBS: &[&str] = &[
        "status", "log", "diff", "show", "blame", "annotate", "ls-files", "ls-tree",
        "rev-parse", "rev-list", "cat-file", "describe", "shortlog", "whatchanged",
        "show-branch", "show-ref", "for-each-ref", "name-rev", "merge-base",
        "count-objects", "diff-files", "diff-index", "diff-tree", "range-diff",
        "cherry", "check-ignore", "check-attr", "check-mailmap", "check-ref-format",
        "var", "version", "grep", "verify-commit", "verify-tag", "verify-pack",
        "get-tar-commit-id", "column", "stripspace", "show-index", "patch-id",
        "fsck", "fsck-objects",
    ];
    if GIT_RO_SUBS.contains(&sub) {
        if matches!(sub, "fsck" | "fsck-objects") {
            return !args.iter().any(|a| a.text == "--lost-found");
        }
        return true;
    }
    let first = args.first().map(|w| w.text.as_str()).unwrap_or("");
    match sub {
        "stash" => matches!(first, "list" | "show"),
        "worktree" => first == "list",
        "remote" => args.iter().all(|a| matches!(a.text.as_str(), "-v" | "--verbose")) || first == "get-url",
        "reflog" => args.is_empty() || matches!(first, "show" | "exists") || args.iter().all(|a| a.text.starts_with('-')),
        "replace" => matches!(first, "-l" | "--list"),
        "notes" => args.is_empty() || matches!(first, "list" | "show"),
        "hash-object" => !args.iter().any(|a| is_short_flag_with(&a.text, 'w')),
        "interpret-trailers" => !args.iter().any(|a| a.text == "--in-place"),
        "config" => {
            if args.iter().any(|a| a.text == "-e" || a.text == "--edit" || is_short_flag_with(&a.text, 'e')) {
                return false;
            }
            matches!(first, "get" | "list")
                || args.iter().any(|a| {
                    matches!(
                        a.text.as_str(),
                        "--get" | "--get-all" | "--get-regexp" | "--list" | "-l"
                            | "--get-urlmatch" | "--get-color" | "--get-colorbool"
                    )
                })
        }
        "submodule" => {
            let mut pos = Vec::new();
            for a in args {
                if !a.quoted && a.text == "--" {
                    break;
                }
                if !a.text.starts_with('-') {
                    pos.push(a.text.as_str());
                } else if !matches!(a.text.as_str(), "-q" | "--quiet" | "--cached" | "--recursive") {
                    return false;
                }
            }
            pos.first().copied().map_or(true, |p| matches!(p, "status" | "summary"))
        }
        "symbolic-ref" => {
            let mut pos = 0usize;
            for a in args {
                if !a.quoted && a.text == "--" {
                    break;
                }
                if a.text.starts_with('-') {
                    if matches!(a.text.as_str(), "-d" | "--delete" | "-m") || a.text.starts_with("-m") {
                        return false;
                    }
                } else {
                    pos += 1;
                }
            }
            pos <= 1
        }
        "branch" | "tag" => {
            let mut has_list = false;
            let mut pos = 0usize;
            let mut i = 0;
            while i < args.len() {
                let t = args[i].text.as_str();
                if t == "--" {
                    pos += args.len() - i - 1;
                    break;
                }
                if t.starts_with('-') && t != "-" {
                    if t == "-l" || t == "--list" {
                        has_list = true;
                        i += 1;
                        continue;
                    }
                    let val_opt = matches!(
                        t,
                        "--contains" | "--no-contains" | "--merged" | "--no-merged"
                            | "--points-at" | "--sort" | "--format" | "--column" | "--color"
                    );
                    if val_opt {
                        i += 2;
                        continue;
                    }
                    let ok_flag = if sub == "branch" {
                        matches!(
                            t,
                            "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose"
                                | "-q" | "--quiet" | "--show-current" | "--no-color"
                                | "--no-column" | "--no-abbrev" | "-i" | "--ignore-case"
                                | "--omit-empty"
                        ) || t.starts_with("--abbrev=")
                            || t.starts_with("--contains=")
                            || t.starts_with("--no-contains=")
                            || t.starts_with("--merged=")
                            || t.starts_with("--no-merged=")
                            || t.starts_with("--points-at=")
                            || t.starts_with("--sort=")
                            || t.starts_with("--format=")
                            || t.starts_with("--column=")
                            || t.starts_with("--color=")
                    } else {
                        matches!(
                            t,
                            "-i" | "--ignore-case" | "--no-color" | "--no-column" | "--omit-empty"
                        ) || (t.starts_with("-n") && t[2..].bytes().all(|b| b.is_ascii_digit()))
                            || t.starts_with("--contains=")
                            || t.starts_with("--no-contains=")
                            || t.starts_with("--merged=")
                            || t.starts_with("--no-merged=")
                            || t.starts_with("--points-at=")
                            || t.starts_with("--sort=")
                            || t.starts_with("--format=")
                            || t.starts_with("--column=")
                            || t.starts_with("--color=")
                    };
                    if !ok_flag {
                        return false;
                    }
                    i += 1;
                    continue;
                }
                pos += 1;
                i += 1;
            }
            pos == 0 || has_list
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ro_ok(src: &str) {
        let (rep, code) = analyze(src, CheckMode::ReadOnly);
        assert_eq!(code, 0, "expected read-only for `{src}`, got reasons: {:?}", rep.reasons);
        assert!(rep.safe);
        assert_eq!(rep.verdict, "read-only");
    }

    fn ro_deny(src: &str) {
        let (rep, code) = analyze(src, CheckMode::ReadOnly);
        assert_eq!(code, 1, "expected denied for `{src}`, got safe=true");
        assert!(!rep.safe);
        assert_eq!(rep.verdict, "denied");
        assert!(!rep.reasons.is_empty());
    }

    #[test]
    fn issue_25_acceptance_and_bypasses() {
        // Issue #25 positive read-only examples
        for cmd in [
            "cat file",
            "grep -n x f",
            "head -20 f",
            "find . -maxdepth 2 -name '*.md'",
            "wc -l f",
            "sed -n '1,10p' f",
            "sed -es/a/i/ f",
            "cat a && wc -l a",
            "cat a | grep -n foo | sort | uniq -c | head -20",
            "ls -la src 2>/dev/null",
            "stat Cargo.toml",
            "awk -F, '$3 > 100 || $1 == \"a\" { s += $3 } END { print s }' data.csv",
            "awk -vfoo=1 -e'{ print foo }' data.csv",
            "git status && git diff --stat && git log -n 5 --oneline",
            "git branch -a",
            "git tag -l 'v1.*'",
            "jq -r '.items[] | .name' data.json",
            "if grep -q foo a; then head -5 a; fi",
            "{ cat a; wc -l a; }",
            "grep -n foo src/*.rs",
        ] {
            ro_ok(cmd);
        }

        // Issue #25 negative examples & security bypasses (fail-closed)
        for cmd in [
            "echo x > out.txt",
            "echo x >> out.txt",
            "echo x &> out.txt",
            "cat <> out.txt",
            "sed -i s/a/b/ f",
            "sed --in-place=.bak s/a/b/ f",
            "sed 'w out.txt' f",
            "sed 's/a/b/e' f",
            "sed 's/a/b/w out.txt' f",
            "sed -f script.sed f",
            "cp a b",
            "rm f",
            "mv a b",
            "mkdir d",
            "touch f",
            "tee out.txt",
            "find . -delete",
            "find . -exec rm {} \\;",
            "find . -ok cat {} \\;",
            "find . -fprint out.txt",
            "sort -o out.txt in.txt",
            "sort --compress-program=sh in.txt",
            "uniq in.txt out.txt",
            "uniq *",
            "awk '{ print $1 > \"out.txt\" }' f",
            "awk '{ print $1 >> \"out.txt\" }' f",
            "awk '{ print $1 | \"sh\" }' f",
            "awk 'BEGIN { system(\"rm x\") }'",
            "awk 'BEGIN { \"id\" | getline x }'",
            "awk -f prog.awk f",
            "awk '@load \"rwarray\" { print }' f",
            "awk '@include \"evil.awk\" { print }' f",
            "git commit -m x",
            "git push origin main",
            "git diff --output=out.patch",
            "git -c core.pager=sh log",
            "git -p log",
            "git grep -O sh foo",
            "git config --list --edit",
            "'rm' f",
            "\\sed ''-i s/a/b/ f",
            "git branch new-branch",
            "git branch -d old",
            "git tag v9.9.9",
            "git config user.name foo",
            "cat $(rm x)",
            "cat `rm x`",
            "(cat file)",
            "eval 'cat file'",
            "source script.sh",
            ". script.sh",
            "unknown_cmd arg",
            "x=1 cat file",
            "PATH=/tmp cat file",
            "printf -v x hi",
            "cat $file",
            "sed \"$flag\" f",
            "find . *",
            "cat a &",
            "f() { cat a; }",
            "for f in a b; do cat a; done",
            "while true; do cat a; done",
            "(( 1 + 1 ))",
            "cat ~/secret",
            "/bin/cat file",
            "   # comment only",
        ] {
            ro_deny(cmd);
        }

        // Syntax error -> exit 2
        let (rep, code) = analyze("if true; then echo hi", CheckMode::ReadOnly);
        assert_eq!(code, 2);
        assert_eq!(rep.verdict, "syntax-error");
        assert!(rep.syntax_error.is_some());

        // Inspect mode returns exit 0 on valid syntax even for write commands
        let (rep, code) = analyze("echo hi > out.txt", CheckMode::Inspect);
        assert_eq!(code, 0);
        assert_eq!(rep.verdict, "denied");
        assert!(!rep.safe);
        assert!(rep.to_json().contains("\"verdict\":\"denied\""));
    }
}
