//! Word expansion: brace -> tilde/parameter/command/arithmetic -> field splitting -> globbing.
use crate::ast::*;
use crate::pattern::{self, Pattern};
use crate::shell::{Flow, Io, Shell, Value, R};
use crate::path;

static PROCSUB_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// One character of an expanded word, tagged with how it may be processed further.
#[derive(Clone, Copy, Debug)]
pub struct XC {
    pub c: char,
    /// came from quotes: no globbing, no splitting
    pub q: bool,
    /// came from an unquoted expansion: subject to field splitting
    pub s: bool,
    /// An empty quote immediately before this character starts a field.
    empty_before: bool,
    /// Came from an unquoted list expansion ($@ / $* / ${a[@]} / ${a[*]}).
    from_list: bool,
}

#[derive(Default)]
struct Acc {
    fields: Vec<(Vec<XC>, bool)>,
    cur: Vec<XC>,
    /// A pending empty quote at the current position, including end of word.
    cur_q: bool,
    /// Fast mode: the caller needs no splitting / globbing information, so text is appended to
    /// one plain String instead of one tagged `XC` per character (field breaks become ' ',
    /// exactly what `expand_nosplit` does with them).
    fast: Option<String>,
    /// Inside an unquoted here-document: `$*` joins with `' '` (or `""` if `IFS=""`), not `IFS[0]`.
    heredoc: bool,
    /// Inside an unquoted parameter default/alternate word (`${v:-a,b}`): unquoted literal
    /// characters are subject to IFS field splitting.
    split_lit: bool,
}

impl Acc {
    fn fast() -> Acc {
        Acc { fast: Some(String::new()), ..Default::default() }
    }
    fn heredoc() -> Acc {
        Acc { fast: Some(String::new()), heredoc: true, ..Default::default() }
    }
    fn push_str(&mut self, s: &str, q: bool, split: bool) {
        self.push_str_flags(s, q, split, false);
    }
    fn push_str_list(&mut self, s: &str) {
        self.push_str_flags(s, false, true, true);
    }
    fn push_str_flags(&mut self, s: &str, q: bool, split: bool, from_list: bool) {
        if let Some(f) = &mut self.fast {
            f.push_str(s);
            return;
        }
        let mut empty_before = self.cur_q;
        for c in s.chars() {
            self.cur.push(XC { c, q, s: split, empty_before, from_list });
            empty_before = false;
        }
        self.cur_q = empty_before || (q && s.is_empty());
    }
    fn end_field(&mut self) {
        if let Some(f) = &mut self.fast {
            f.push(' ');
            return;
        }
        let f = std::mem::take(&mut self.cur);
        let q = std::mem::replace(&mut self.cur_q, false);
        self.fields.push((f, q));
    }
    fn finish(mut self) -> Vec<(Vec<XC>, bool)> {
        self.end_field();
        self.fields
    }
}

/// Could unquoted text be a glob pattern? `*`, `?`, `[`, or (once `shopt -s extglob` ran) an
/// extglob group opener `@(` `!(` `+(` (`*(` and `?(` are already caught by `*` / `?`).
fn may_glob(t: &str) -> bool {
    t.contains(['*', '?', '['])
        || (crate::parser::EXTGLOB.load(std::sync::atomic::Ordering::Relaxed)
            && (t.contains("@(") || t.contains("!(") || t.contains("+(")))
}

/// Can this word be expanded in fast mode by `expand_word`? True when nothing in it needs field
/// splitting, globbing or "$@"-style field breaks. Decided before evaluating anything, so side
/// effects (`$(cmd)`, `${x:=v}`) still happen exactly once.
fn fast_ok(sh: &Shell, parts: &[WordPart], dq: bool) -> bool {
    parts.iter().all(|p| match p {
        WordPart::Lit(t) => dq || !may_glob(t),
        WordPart::SQ(_) => true,
        WordPart::DQ(inner) => fast_ok(sh, inner, true),
        WordPart::CmdSub(_) | WordPart::Arith(_) => dq,
        WordPart::Param(pe) => {
            dq && sh.list_ref(pe).is_none() && pe.name != "@"
                && pe.name != "*"
                && matches!(pe.sub, Subscript::None | Subscript::Index(_))
                && match &pe.op {
                    ParamOp::Keys | ParamOp::Indirect | ParamOp::IndirectOp(_) | ParamOp::PrefixNames(_) => false,
                    ParamOp::Transform(t) if matches!(t, 'A' | 'a' | 'K' | 'k') => false,
                    ParamOp::Default(_, w) | ParamOp::Alt(_, w) | ParamOp::Assign(_, w) | ParamOp::Error(_, w) => fast_ok(sh, &w.parts, true),
                    _ => true,
                }
        }
        WordPart::Tilde(_) | WordPart::ProcSub(..) => false,
    })
}

/// Unquoted literal text that cannot contain a glob pattern: has a `[` but no `]` after it,
/// and none of `*`, `?`, `(` (extglob) or `\\`.
fn lit_never_glob(t: &str) -> bool {
    match t.find('[') {
        Some(i) => !t.contains(['*', '?', '(', '\\']) && !t[i..].contains(']'),
        None => false,
    }
}

/// Would pathname expansion treat these characters as a pattern? (Some `/`-separated part has
/// an unquoted `*`, `?`, a complete `[...]` or an extglob group.)
fn glob_has_magic(pat: &[(char, bool)]) -> bool {
    if pat.iter().any(|x| !x.1 && matches!(x.0, '*' | '?')) {
        return true;
    }
    pat.split(|x| x.0 == '/').any(|comp| !comp.is_empty() && crate::pattern::compile(comp).has_magic())
}

enum PVal {
    Unset,
    Str(String),
    /// 0 = `@` (fields), 1 = array `[*]` (joins with IFS[0]), 2 = positional `$*`
    List(Vec<String>, u8),
}

impl Shell {
    /// Expand words into argv (with splitting and globbing).
    pub fn expand_words(&mut self, ws: &[Word], io: &Io) -> R<Vec<String>> {
        let mut out = Vec::with_capacity(ws.len());
        for w in ws {
            // most words have no `{`: expand them in place instead of cloning the AST
            if self.opts.nobraceexpand || !w.parts.iter().any(|p| matches!(p, WordPart::Lit(t) if t.contains('{'))) {
                self.expand_word_into(w, io, &mut out)?;
                continue;
            }
            for bw in brace_expand(w) {
                self.expand_word_into(&bw, io, &mut out)?;
            }
        }
        Ok(out)
    }

    pub fn expand_word(&mut self, w: &Word, io: &Io) -> R<Vec<String>> {
        let mut out = Vec::new();
        self.expand_word_into(w, io, &mut out)?;
        Ok(out)
    }

    /// expand_word, appending the fields to `out` (no Vec per word).
    fn expand_word_into(&mut self, w: &Word, io: &Io, out: &mut Vec<String>) -> R<()> {
        // perf: plain text (`-lt`, `100000`, `'quoted'`) is the field itself
        match w.parts.as_slice() {
            [WordPart::Lit(t)] if !may_glob(t) => {
                if !t.is_empty() {
                    out.push(t.clone());
                }
                return Ok(());
            }
            [WordPart::SQ(t)] => {
                out.push(t.clone());
                return Ok(());
            }
            _ => {}
        }
        // perf: a bare `[` / `[[` / `a[b` word (no closing `]`, no `*?(`) can never be a glob
        // pattern, so it is the word itself - no pattern compile, no file-system probe.
        if let [WordPart::Lit(t)] = w.parts.as_slice() {
            if lit_never_glob(t) {
                if !t.is_empty() {
                    out.push(t.clone());
                }
                return Ok(());
            }
        }
        // perf: a lone unquoted `$x` / `$1` whose value has no IFS and no glob characters is
        // exactly one field (or none when empty) - skip the per-character field machinery.
        if let [WordPart::Param(pe)] = w.parts.as_slice() {
            if matches!(pe.op, ParamOp::Plain) && matches!(pe.sub, Subscript::None) && pe.name != "@" && pe.name != "*" && self.list_ref(pe).is_none() {
                let mut acc = Acc::fast();
                self.expand_param(pe, false, &mut acc, io)?;
                let s = acc.fast.take().unwrap_or_default();
                if s.is_empty() {
                    return Ok(());
                }
                let ifs_hit = match self.lookup("IFS") {
                    Some(v) if !v.unset => match &v.val {
                        Value::Str(i) => s.contains(|c: char| i.contains(c)),
                        _ => true,
                    },
                    Some(_) => s.contains([' ', '\t', '\n']),
                    None => s.contains([' ', '\t', '\n']),
                };
                if !ifs_hit && (self.opts.noglob || !may_glob(&s)) {
                    out.push(s);
                    return Ok(());
                }
                // value needs splitting / globbing: same treatment as the general path below
                let field: Vec<XC> = s.chars().map(|c| XC { c, q: false, s: true, empty_before: false, from_list: false }).collect();
                out.extend(self.split_and_glob(vec![(field, false)], io)?);
                return Ok(());
            }
        }
        if fast_ok(self, &w.parts, false) {
            // no unquoted expansion, no glob characters: the word is exactly one field
            let mut acc = Acc::fast();
            self.expand_parts(&w.parts, false, &mut acc, io)?;
            let s = acc.fast.take().unwrap_or_default();
            let quoted = w.parts.iter().any(|p| matches!(p, WordPart::SQ(_) | WordPart::DQ(_)));
            if !s.is_empty() || quoted {
                out.push(s);
            }
            return Ok(());
        }
        let mut acc = Acc::default();
        self.expand_parts(&w.parts, false, &mut acc, io)?;
        let fields = acc.finish();
        out.extend(self.split_and_glob(fields, io)?);
        Ok(())
    }

    /// Field splitting and pathname expansion of expanded fields.
    fn split_and_glob(&mut self, fields: Vec<(Vec<XC>, bool)>, io: &Io) -> R<Vec<String>> {
        let ifs = self.ifs_str();
        let mut out = vec![];
        for (f, q) in fields {
            for field in split_field(&f, q, ifs) {
                let globbable = !self.opts.noglob
                    && (field.iter().any(|x| !x.q && matches!(x.c, '*' | '?' | '['))
                        || (crate::parser::EXTGLOB.load(std::sync::atomic::Ordering::Relaxed)
                            && field.windows(2).any(|w| {
                                !w[0].q && !w[1].q && matches!(w[0].c, '@' | '!' | '+') && w[1].c == '('
                            })));
                if globbable {
                    let pat_chars: Vec<(char, bool)> = field.iter().map(|x| (x.c, x.q)).collect();
                    // Like bash: a word whose `[` never closes a bracket expression (and has no
                    // unquoted `*` / `?`) is not a pattern at all. It stays as it is, without
                    // touching the file system (`[ $i -lt 10 ]` used to stat `./[` every time)
                    // and regardless of nullglob / failglob.
                    if !glob_has_magic(&pat_chars) {
                        out.push(field.iter().map(|x| x.c).collect());
                        continue;
                    }
                    let matches = self.glob(&pat_chars);
                    if !matches.is_empty() {
                        out.extend(matches);
                        continue;
                    }
                    if self.opts.nullglob {
                        continue;
                    }
                    if self.opts.failglob {
                        let pat: String = field.iter().map(|x| x.c).collect();
                        self.errf(io, format_args!("no match: {}", pat));
                        return Err(Flow::CmdAbort(1));
                    }
                }
                out.push(field.iter().map(|x| x.c).collect());
            }
        }
        Ok(out)
    }

    /// Ordinary redirects require exactly one field. Avoid allocating an argv for
    /// literals and scalar quoted paths; never expand a side-effecting word twice.
    pub fn expand_redirect<'a>(&mut self, w: &'a Word, io: &Io) -> Result<std::borrow::Cow<'a, str>, crate::shell::RedirErr> {
        use crate::shell::RedirErr;
        use std::borrow::Cow;
        match w.parts.as_slice() {
            [WordPart::SQ(s)] => return Ok(Cow::Borrowed(s)),
            [WordPart::Lit(s)] if (self.opts.nobraceexpand || !s.contains('{')) && !may_glob(s) => return Ok(Cow::Borrowed(s)),
            _ => {}
        }
        if self.opts.posix {
            let mut bws = if self.opts.nobraceexpand { vec![w.clone()] } else { brace_expand(w) };
            if bws.len() != 1 {
                return Err(RedirErr::Msg(format!("{}: ambiguous redirect", crate::jobs::word_src(w))));
            }
            return self.expand_nosplit(&bws.pop().unwrap(), io).map(Cow::Owned).map_err(RedirErr::Flow);
        }
        if fast_ok(self, &w.parts, false)
            && (self.opts.nobraceexpand || !w.parts.iter().any(|p| matches!(p, WordPart::Lit(t) if t.contains('{'))))
        {
            return self.expand_nosplit(w, io).map(Cow::Owned).map_err(RedirErr::Flow);
        }
        let mut fields = self.expand_words(std::slice::from_ref(w), io).map_err(RedirErr::Flow)?;
        if fields.len() != 1 {
            return Err(RedirErr::Msg(format!("{}: ambiguous redirect", crate::jobs::word_src(w))));
        }
        Ok(Cow::Owned(fields.pop().unwrap()))
    }

    /// Expand without field splitting or globbing (assignments, case words, here-strings).
    pub fn expand_nosplit(&mut self, w: &Word, io: &Io) -> R<String> {
        self.expand_fast(w, false, io)
    }

    /// Expand an unquoted here-document body.
    pub fn expand_heredoc(&mut self, w: &Word, io: &Io) -> R<String> {
        self.expand_fast(w, true, io)
    }

    /// Expand an associative-array subscript as bash does: unquoted literal text goes
    /// through backslash quote removal (`m[k\+x]` looks up `k+x`), while the subscript
    /// was parsed in arithmetic mode (where backslashes stay literal so indexed arrays
    /// can evaluate them, e.g. `${a[1 \+ 0]}` is an arithmetic error). Double-quoted
    /// parts keep their text as parsed.
    fn expand_assoc_key(&mut self, w: &Word, io: &Io) -> R<String> {
        if !w.parts.iter().any(|p| matches!(p, WordPart::Lit(t) if t.contains('\\'))) {
            return self.expand_nosplit(w, io);
        }
        let mut parts = Vec::with_capacity(w.parts.len());
        for p in &w.parts {
            if let WordPart::Lit(t) = p {
                if t.contains('\\') {
                    let mut out = String::with_capacity(t.len());
                    let mut it = t.chars();
                    while let Some(c) = it.next() {
                        if c == '\\' {
                            if let Some(n) = it.next() {
                                out.push(n);
                            }
                        } else {
                            out.push(c);
                        }
                    }
                    parts.push(WordPart::Lit(out));
                    continue;
                }
            }
            parts.push(p.clone());
        }
        let w2 = Word { parts };
        self.expand_nosplit(&w2, io)
    }

    fn expand_fast(&mut self, w: &Word, heredoc: bool, io: &Io) -> R<String> {
        if let [WordPart::Lit(t)] | [WordPart::SQ(t)] = w.parts.as_slice() {
            return Ok(t.clone());
        }
        let mut acc = if heredoc { Acc::heredoc() } else { Acc::fast() };
        self.expand_parts(&w.parts, false, &mut acc, io)?;
        Ok(acc.fast.take().unwrap_or_default())
    }

    fn expand_tagged(&mut self, w: &Word, join_space: bool, io: &Io) -> R<Vec<(char, bool)>> {
        let mut acc = Acc::default();
        self.expand_parts(&w.parts, false, &mut acc, io)?;
        let fields = acc.finish();
        let mut chars = vec![];
        for (i, (f, _)) in fields.into_iter().enumerate() {
            if join_space && i > 0 {
                chars.push((' ', true));
            }
            chars.extend(f.iter().map(|x| (x.c, x.q)));
        }
        Ok(chars)
    }

    pub fn expand_pattern(&mut self, w: &Word, io: &Io) -> R<Pattern> {
        Ok(pattern::compile(&self.expand_tagged(w, true, io)?))
    }

    pub fn expand_pattern_ext(&mut self, w: &Word, extglob: bool, io: &Io) -> R<Pattern> {
        Ok(pattern::compile_ext(&self.expand_tagged(w, true, io)?, extglob))
    }

    /// RHS of =~ : quoted parts are matched literally.
    pub fn expand_regex(&mut self, w: &Word, io: &Io) -> R<String> {
        let mut s = String::new();
        for (c, q) in self.expand_tagged(w, false, io)? {
            if q {
                s.push_str(&regex::escape(&c.to_string()));
            } else {
                s.push(c);
            }
        }
        Ok(s)
    }

    fn is_at_list(&self, pe: &ParamExp) -> bool {
        !matches!(pe.op, ParamOp::Length)
            && ((pe.name == "@" && matches!(pe.sub, Subscript::None))
                || matches!(pe.sub, Subscript::At)
                || matches!(self.list_ref(pe), Some((_, false)))
                || matches!(pe.op, ParamOp::PrefixNames(false)))
    }

    fn expand_parts(&mut self, parts: &[WordPart], dq: bool, acc: &mut Acc, io: &Io) -> R<()> {
        for p in parts {
            match p {
                WordPart::Lit(t) => acc.push_str(t, dq, !dq && acc.split_lit),
                WordPart::SQ(t) => {
                    acc.cur_q = true;
                    acc.push_str(t, true, false);
                }
                WordPart::DQ(inner) => {
                    let only_at = matches!(inner.as_slice(), [WordPart::Param(pe)] if self.is_at_list(pe));
                    if !only_at {
                        acc.cur_q = true;
                    }
                    self.expand_parts(inner, true, acc, io)?;
                }
                WordPart::Tilde(user) => {
                    let home = if user.is_empty() {
                        self.get_str("HOME").unwrap_or_else(|| "~".into())
                    } else if user == "+" {
                        self.get_str("PWD").unwrap_or_default()
                    } else if user == "-" {
                        self.get_str("OLDPWD").unwrap_or_else(|| "~-".into())
                    } else {
                        format!("~{}", user)
                    };
                    acc.push_str(&home, true, false);
                }
                WordPart::CmdSub(prog) => {
                    let s = self.command_subst(prog, io)?;
                    acc.push_str(&s, dq, !dq);
                }
                WordPart::ProcSub(prog, input) => {
                    let p = self.process_subst(prog, *input, io)?;
                    acc.push_str(&p, true, false);
                }
                WordPart::Arith(w) => {
                    let v = self.arith_word(w, io)?;
                    acc.push_str(&v.to_string(), dq, !dq);
                }
                WordPart::Param(pe) => self.expand_param(pe, dq, acc, io)?,
            }
        }
        Ok(())
    }

    /// `<(cmd)`: run cmd to completion into a temp file and return its path (no /dev/fd on Windows).
    /// `>(cmd)`: return a temp file path; cmd is run on it with the file as stdin when the shell exits the command.
    fn process_subst(&mut self, prog: &std::sync::Arc<Program>, input: bool, io: &Io) -> R<String> {
        let dir = std::env::temp_dir();
        let n = PROCSUB_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut created = None;
        for _ in 0..128 {
            let tok = crate::shell::random_alnum(12);
            let file = dir.join(format!("flash-sh-{}-{}-{}.ps", std::process::id(), n, tok));
            match crate::shell::open_private_temp_file(&file) {
                Ok(f) => {
                    created = Some((file, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Ok(String::new()),
            }
        }
        let Some((file, f)) = created else {
            return Ok(String::new());
        };
        crate::shell::register_temp(file.clone());
        if input {
            let mut sub = self.subshell_clone();
            sub.paren_sub = true;
            let _um = crate::umask::scope(sub.umask);
            let mut io2 = io.clone();
            io2.fds[1] = Some(std::sync::Arc::new(f));
            let _ = sub.run_program(prog, &io2);
        } else {
            drop(f);
            crate::shell::register_outsub(file.clone(), std::sync::Arc::clone(prog), self.clone(), io.clone());
        }
        Ok(path::to_posix(&file))
    }

    pub fn command_subst(&mut self, prog: &Program, io: &Io) -> R<String> {
        // $(< file)
        if prog.items.len() == 1 && !prog.items[0].background && prog.items[0].cmd.rest.is_empty() {
            let pl = &prog.items[0].cmd.first;
            if pl.cmds.len() == 1 && !pl.negate {
                if let Command::Simple(sc) = &*pl.cmds[0] {
                    if sc.words.is_empty() && sc.assigns.is_empty() && sc.redirs.len() == 1 && sc.redirs[0].op == RedirOp::In {
                        let target = match self.expand_redirect(&sc.redirs[0].target, io) {
                            Ok(t) => t,
                            Err(crate::shell::RedirErr::Msg(e)) => {
                                self.errmsg(io, &e);
                                return Ok(self.finish_subst(vec![], 1, io));
                            }
                            Err(crate::shell::RedirErr::Flow(f)) => return Err(f),
                        };
                        return Ok(match std::fs::read(path::resolve(&self.cwd, &target)) {
                            Ok(b) => self.finish_subst(b, 0, io),
                            Err(e) => {
                                self.errmsg(io, &format!("{}: {}", target, crate::shell::io_err_text(&e)));
                                self.finish_subst(vec![], 1, io)
                            }
                        });
                    }
                }
            }
        }
        let (r, w) = match crate::shell::make_pipe() {
            Ok(x) => x,
            Err(_) => return Ok(String::new()),
        };
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            let mut r = r;
            let mut buf = vec![];
            let _ = r.read_to_end(&mut buf);
            buf
        });
        crate::shell::flush_out();
        let mut sub = self.subshell_clone();
        sub.jobs.inherit(&self.jobs);
        sub.paren_sub = true;
        sub.opts.errexit &= sub.opts.inherit_errexit;
        let _um = crate::umask::scope(sub.umask);
        let mut io2 = io.clone();
        io2.fds[1] = Some(std::sync::Arc::new(w));
        let saved_top = crate::shell::TOP_IO.with(|t| t.borrow_mut().replace(io2.clone()));
        let broken = crate::shell::PIPE_BROKEN.with(|b| b.replace(false));
        let mark = crate::shell::outsub_mark();
        let st = match sub.run_program(prog, &io2) {
            Ok(s) => s,
            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::CmdAbort(s)) | Err(Flow::IntArith(s)) => s,
            Err(_) => 0,
        };
        sub.status = st;
        let st = sub.run_exit_trap(&io2).unwrap_or(st);
        // `>(cmd)` consumers still waiting (an `exec >(…)` inside, or one the program left when
        // it exited early) write into this substitution: run them before reading its end
        crate::shell::run_outsubs_since(mark, true);
        crate::shell::flush_out();
        crate::shell::TOP_IO.with(|t| *t.borrow_mut() = saved_top);
        crate::shell::PIPE_BROKEN.with(|b| b.set(broken));
        drop(io2);
        drop(sub);
        Ok(self.finish_subst(reader.join().unwrap_or_default(), st, io))
    }

    fn finish_subst(&mut self, mut buf: Vec<u8>, st: i32, io: &Io) -> String {
        self.status = st;
        self.cmdsubs += 1;
        if buf.contains(&0) {
            self.errmsg(io, "warning: command substitution: ignored null byte in input");
            buf.retain(|&b| b != 0);
        }
        // Strip trailing newlines the way bash does (and Git Bash on Windows: a trailing
        // CRLF pair loses both bytes). Internal CRLF sequences are kept verbatim so
        // capture -> re-emit stays byte-exact; normalising them here silently rewrites
        // CRLF payloads (and binary data such as PNG signatures).
        while buf.last() == Some(&b'\n') {
            buf.pop();
            if path::IS_WIN && buf.last() == Some(&b'\r') { buf.pop(); }
        }
        // Keep non-UTF-8 (e.g. GBK output from native Windows programs or binary bytes) intact:
        // encode_raw_bytes round-trips invalid bytes through sentinels instead of U+FFFD loss.
        crate::shell::encode_raw_bytes(&buf)
    }

    // A quoted scalar nameref to a[@] can expand to zero or many fields.
    // Recognize it before selecting a single-field fast path.
    fn list_ref<'a>(&'a self, pe: &'a ParamExp) -> Option<(&'a str, bool)> {
        if !self.has_nref || !matches!(pe.sub, Subscript::None) { return None; }
        let t = self.ref_name(&pe.name);
        if let Some(n) = t.strip_suffix("[@]") { return Some((n, false)); }
        t.strip_suffix("[*]").map(|n| (n, true))
    }

    fn param_value(&mut self, pe: &ParamExp, io: &Io) -> R<PVal> {
        let name = pe.name.as_str();
        match name {
            "@" | "*" => {
                return Ok(PVal::List(self.pos.clone(), if name == "*" { 2 } else { 0 }));
            }
            "#" => return Ok(PVal::Str(self.pos.len().to_string())),
            "?" => return Ok(PVal::Str(self.status.to_string())),
            "$" => return Ok(PVal::Str(self.shell_pid.to_string())),
            "!" => return Ok(self.last_bg.map_or(PVal::Unset, |p| PVal::Str(p.to_string()))),
            "-" => return Ok(PVal::Str(self.flags_string())),
            "0" => return Ok(PVal::Str(self.arg0.clone())),
            _ => {}
        }
        if name.chars().all(|c| c.is_ascii_digit()) {
            let Ok(n) = name.parse::<usize>() else { return Ok(PVal::Unset); };
            if n == 0 { return Ok(PVal::Str(self.arg0.clone())); }
            return Ok(self.pos.get(n - 1).cloned().map_or(PVal::Unset, PVal::Str));
        }
        // A scalar expansion needs one lookup, not a clone of the entire variable
        // (which may itself be a large array) followed by a second lookup.
        if matches!(pe.sub, Subscript::None) {
            if let Some((n, star)) = self.list_ref(pe) { return Ok(self.list_value(n, star)); }
            return match self.scalar_value(name) {
                Ok(v) => Ok(v.map_or(PVal::Unset, PVal::Str)),
                Err(e) => { self.errmsg(io, &e); Err(Flow::CmdAbort(1)) }
            };
        }
        let star = matches!(pe.sub, Subscript::Star);
        if matches!(name, "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO" | "DIRSTACK") {
            let values = match name {
                "FUNCNAME" => self.funcname_vec(),
                "BASH_SOURCE" => self.bash_source_vec(),
                "BASH_LINENO" => self.bash_lineno_vec(),
                _ => self.dirstack_vec(),
            };
            if let Subscript::Index(w) = &pe.sub {
                let i = self.arith_word(w, io)?;
                let i = if i < 0 { values.len() as i64 + i } else { i };
                return Ok(values.get(i as usize).cloned().map_or(PVal::Unset, PVal::Str));
            }
            return Ok(PVal::List(values, u8::from(star)));
        }
        if let Subscript::Index(w) = &pe.sub {
            let value = if matches!(self.lookup(name).map(|v| &v.val), Some(Value::Assoc(_))) {
                let k = self.expand_assoc_key(w, io)?;
                if k.is_empty() {
                    self.errf(io, format_args!("{}: bad array subscript", name));
                    return Ok(PVal::Unset);
                }
                self.get_elem(name, &k, 0)
            } else {
                let i = self.arith_word(w, io)?;
                if i < 0 {
                    let bound = match self.lookup(name).filter(|v| !v.unset).map(|v| &v.val) {
                        Some(Value::Arr(m)) => m.keys().last().map_or(0, |k| *k as i64 + 1),
                        Some(Value::Str(_) | Value::Int(_)) => 1,
                        _ => 0,
                    };
                    if bound + i < 0 {
                        self.errf(io, format_args!("{}: bad array subscript", name));
                        return Ok(PVal::Unset);
                    }
                }
                self.get_elem(name, &i.to_string(), i)
            };
            return Ok(value.map_or(PVal::Unset, PVal::Str));
        }
        Ok(self.list_value(name, star))
    }

    fn list_value(&self, name: &str, star: bool) -> PVal {
        let values = match self.lookup(name).filter(|v| !v.unset).map(|v| &v.val) {
            None => vec![],
            Some(Value::Str(s)) => vec![s.clone()],
            Some(Value::Int(n)) => vec![n.to_string()],
            Some(Value::Arr(m)) => m.values().cloned().collect(),
            Some(Value::Assoc(m)) => m.values().cloned().collect(),
        };
        PVal::List(values, u8::from(star))
    }

    fn expand_param(&mut self, pe: &ParamExp, dq: bool, acc: &mut Acc, io: &Io) -> R<()> {
        // special forms first
        match &pe.op {
            ParamOp::BadSubst(raw) => {
                // a `$(( ... ))` whose closing was swallowed by a `#` comment carries bash's
                // wording `bad substitution: no closing ')' in $(( ... ))`; other malformed
                // expansions keep the `${...}: bad substitution` shape
                if raw.starts_with("no closing ") {
                    self.errf(io, format_args!("bad substitution: {}", raw));
                } else {
                    self.errf(io, format_args!("{}: bad substitution", raw));
                }
                return Err(Flow::CmdAbort(1));
            }
            ParamOp::Length => {
                // A count needs neither cloned values nor associative key sorting.
                let name = pe.name.as_str();
                let n = if matches!(name, "@" | "*") {
                    self.pos.len()
                } else if matches!(pe.sub, Subscript::At | Subscript::Star)
                    && !matches!(name, "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO" | "DIRSTACK")
                {
                    match self.lookup(name).filter(|v| !v.unset).map(|v| &v.val) {
                        Some(Value::Arr(m)) => m.len(),
                        Some(Value::Assoc(m)) => m.len(),
                        _ if self.opts.nounset => {
                            self.errf(io, format_args!("{}: unbound variable", name));
                            return Err(Flow::Exit(1));
                        }
                        Some(Value::Str(_) | Value::Int(_)) => 1,
                        None => 0,
                    }
                } else if matches!(pe.sub, Subscript::None) && !self.has_nref && is_plain_scalar_name(name) {
                    match self.lookup_raw(name).filter(|v| !v.unset).map(|v| &v.val) {
                        Some(Value::Str(s)) => if s.is_ascii() { s.len() } else { s.chars().count() },
                        Some(Value::Int(n)) => n.to_string().len(),
                        Some(Value::Arr(m)) => match m.get(&0) {
                            Some(s) => if s.is_ascii() { s.len() } else { s.chars().count() },
                            None => { self.check_unset(pe, io)?; 0 }
                        },
                        Some(Value::Assoc(m)) => match m.get("0") {
                            Some(s) => if s.is_ascii() { s.len() } else { s.chars().count() },
                            None => { self.check_unset(pe, io)?; 0 }
                        },
                        None => { self.check_unset(pe, io)?; 0 }
                    }
                } else {
                    match self.param_value(pe, io)? {
                        PVal::Unset => { self.check_unset(pe, io)?; 0 }
                        PVal::Str(s) => if s.is_ascii() { s.len() } else { s.chars().count() },
                        PVal::List(l, _) => l.len(),
                    }
                };
                acc.push_str(&n.to_string(), dq, !dq);
                return Ok(());
            }
            ParamOp::PrefixNames(star) => {
                let mut names: Vec<String> = self.globals.keys().filter(|k| k.starts_with(pe.name.as_str())).cloned().collect();
                for f in &self.locals {
                    for k in f.keys() {
                        if k.starts_with(pe.name.as_str()) && !names.contains(k) {
                            names.push(k.clone());
                        }
                    }
                }
                names.retain(|n| self.lookup(n).map_or(false, |v| !v.unset));
                crate::applets::sort_strs(&mut names);
                self.emit_list(names, u8::from(*star), dq, acc);
                return Ok(());
            }
            ParamOp::Transform(t) if matches!(t, 'A' | 'a' | 'K' | 'k') => {
                match *t {
                    'a' => {
                        if matches!(pe.name.as_str(), "@" | "*") && matches!(pe.sub, Subscript::None) {
                            let items = vec![String::new(); self.pos.len()];
                            if !items.is_empty() {
                                self.emit_list(items, if pe.name == "*" { 2 } else { 0 }, dq, acc);
                            }
                            return Ok(());
                        }
                        if let Some(v) = self.lookup(&pe.name).cloned() {
                            let f = v.flags();
                            let is_arr = matches!(v.val, Value::Arr(_) | Value::Assoc(_));
                            match &pe.sub {
                                Subscript::At | Subscript::Star => {
                                    if is_arr {
                                        let n = match &v.val {
                                            Value::Arr(m) => m.len(),
                                            Value::Assoc(m) => m.len(),
                                            _ => 0,
                                        };
                                        if n > 0 {
                                            self.emit_list(vec![f; n], u8::from(matches!(pe.sub, Subscript::Star)), dq, acc);
                                        }
                                    } else if !f.is_empty() || (!v.unset && !matches!(pe.sub, Subscript::At)) {
                                        acc.push_str(&f, dq, !dq);
                                    }
                                }
                                Subscript::Index(_) => {
                                    let pv = self.param_value(&ParamExp { name: pe.name.clone(), sub: pe.sub.clone(), op: ParamOp::Plain }, io)?;
                                    if matches!(pv, PVal::Unset) {
                                        self.check_unset(pe, io)?;
                                    } else if !(v.unset && f.is_empty()) {
                                        acc.push_str(&f, dq, !dq);
                                    }
                                }
                                Subscript::None => {
                                    if !(v.unset && f.is_empty()) {
                                        acc.push_str(&f, dq, !dq);
                                    }
                                }
                            }
                        } else if matches!(pe.sub, Subscript::Index(_)) {
                            self.check_unset(pe, io)?;
                        }
                        return Ok(());
                    }
                    'A' => {
                        if matches!(pe.name.as_str(), "@" | "*") && matches!(pe.sub, Subscript::None) {
                            if !self.pos.is_empty() {
                                let mut items = vec!["set".into(), "--".into()];
                                items.extend(self.pos.iter().map(|a| quote_q(a)));
                                self.emit_list(items, if pe.name == "*" { 2 } else { 0 }, dq, acc);
                            }
                            return Ok(());
                        }
                        if let Some(v) = self.lookup(&pe.name).cloned() {
                            let flags = v.flags();
                            let name = self.ref_name(&pe.name).to_string();
                            let whole_arr = matches!(pe.sub, Subscript::At | Subscript::Star)
                                && matches!(&v.val, Value::Arr(_) | Value::Assoc(_));
                            if whole_arr {
                                let rhs = if v.unset {
                                    None
                                } else {
                                    Some(match &v.val {
                                        Value::Arr(m) => format!(
                                            "({})",
                                            m.iter().map(|(k, x)| format!("[{}]={}", k, dquote(x))).collect::<Vec<_>>().join(" ")
                                        ),
                                        Value::Assoc(m) if m.is_empty() => "()".to_string(),
                                        Value::Assoc(m) => format!(
                                            "({} )",
                                            m.iter().map(|(k, x)| format!("[{}]={}", quote_key(k), dquote(x))).collect::<Vec<_>>().join(" ")
                                        ),
                                        _ => unreachable!(),
                                    })
                                };
                                let tail = match rhs {
                                    Some(body) => format!("{}={}", name, body),
                                    None => name.to_string(),
                                };
                                if matches!(pe.sub, Subscript::At) {
                                    self.emit_list(vec!["declare".into(), format!("-{}", flags), tail], 0, dq, acc);
                                } else {
                                    acc.push_str(&format!("declare -{} {}", flags, tail), dq, !dq);
                                }
                            } else {
                                let pv = self.param_value(&ParamExp { name: pe.name.clone(), sub: pe.sub.clone(), op: ParamOp::Plain }, io)?;
                                let elem_val = match pv {
                                    PVal::Str(s) => Some(s),
                                    PVal::List(mut l, _) if l.len() == 1 => Some(l.remove(0)),
                                    _ => None,
                                };
                                match (elem_val, flags.is_empty()) {
                                    (Some(s), true) => acc.push_str(&format!("{}={}", name, quote_q(&s)), dq, !dq),
                                    (Some(s), false) => acc.push_str(&format!("declare -{} {}={}", flags, name, quote_q(&s)), dq, !dq),
                                    (None, false) => acc.push_str(&format!("declare -{} {}", flags, name), dq, !dq),
                                    (None, true) => {}
                                }
                            }
                        }
                        return Ok(());
                    }
                    'K' | 'k' => {
                        let whole_arr = matches!(pe.sub, Subscript::At | Subscript::Star)
                            && self.lookup(&pe.name).is_some_and(|v| !v.unset && matches!(v.val, Value::Arr(_) | Value::Assoc(_)));
                        if whole_arr {
                            if let Some(v) = self.lookup(&pe.name) {
                                let is_assoc = matches!(&v.val, Value::Assoc(m) if !m.is_empty());
                                let pairs: Vec<(String, String)> = match &v.val {
                                    Value::Arr(m) => m.iter().map(|(k, x)| (k.to_string(), x.clone())).collect(),
                                    Value::Assoc(m) => m.iter().map(|(k, x)| (k.clone(), x.clone())).collect(),
                                    _ => vec![],
                                };
                                if pairs.is_empty() {
                                    return Ok(());
                                }
                                if *t == 'K' {
                                    let mut s = pairs.iter().map(|(k, x)| format!("{} {}", quote_key(k), dquote(x))).collect::<Vec<_>>().join(" ");
                                    if is_assoc {
                                        s.push(' ');
                                    }
                                    acc.push_str(&s, dq, !dq);
                                } else {
                                    let items: Vec<String> = pairs.into_iter().flat_map(|(k, x)| [k, x]).collect();
                                    self.emit_list(items, u8::from(matches!(pe.sub, Subscript::Star)), dq, acc);
                                }
                            }
                            return Ok(());
                        }
                        // Non-whole-array `@K` / `@k` behaves identically to `@Q`: fall through.
                    }
                    _ => unreachable!(),
                }
            }
            ParamOp::Keys => {
                let keys: Vec<String> = match self.lookup(&pe.name).filter(|v| !v.unset).map(|v| &v.val) {
                    Some(Value::Arr(m)) => m.keys().map(|k| k.to_string()).collect(),
                    Some(Value::Assoc(m)) => m.keys().cloned().collect(),
                    Some(Value::Str(_) | Value::Int(_)) => vec!["0".into()],
                    None => vec![],
                };
                self.emit_list(keys, u8::from(matches!(pe.sub, Subscript::Star)), dq, acc);
                return Ok(());
            }
            ParamOp::Indirect => {
                // `${!x}`: the value of x names the parameter to expand. Only a real parameter
                // name is accepted (bash's valid-name check); the value is never parsed or run
                // as shell code, so `x='a}$(cmd)${b'` is an error, not a command.
                let target_pe = match self.indirect_resolve(pe, io)? {
                    Ind::Name(t) => {
                        acc.push_str(&t, dq, !dq);
                        return Ok(());
                    }
                    Ind::Unbound => return self.indirect_unbound(pe, io),
                    Ind::Param(t) => t,
                };
                // The target's subscript is evaluated read-only: an assignment, `++` or `--`
                // there (`x='a[PATH=0]'`, `x='a[n++]'`, or `x='a[i]'` with `i='PATH=7'`) is an
                // error and changes nothing. bash would perform the assignment.
                self.arith_ro += 1;
                let val = self.param_value(&target_pe, io);
                self.arith_ro -= 1;
                let val = val?;
                if matches!(val, PVal::Unset) {
                    return self.indirect_unbound(pe, io);
                }
                self.emit_val(val, dq, acc);
                return Ok(());
            }
            ParamOp::IndirectOp(inner) => {
                return self.expand_indirect_op(pe, inner, dq, acc, io);
            }
            ParamOp::Substr(off, len)
                if matches!(pe.sub, Subscript::None)
                    && !self.has_nref
                    && is_plain_scalar_name(&pe.name)
                    && is_pure_arith_word(off)
                    && len.as_ref().is_none_or(is_pure_arith_word) =>
            {
                if matches!(self.lookup_raw(&pe.name).filter(|v| !v.unset).map(|v| &v.val), Some(Value::Str(_))) {
                    let o = self.arith_word(off, io)?;
                    let (ascii, n) = match self.lookup_raw(&pe.name).map(|v| &v.val) {
                        Some(Value::Str(s)) => {
                            let a = s.is_ascii();
                            (a, if a { s.len() as i64 } else { s.chars().count() as i64 })
                        }
                        _ => (true, 0),
                    };
                    if (o < 0 && n + o < 0) || o > n {
                        acc.push_str("", dq, !dq);
                        return Ok(());
                    }
                    let start = if o < 0 { n + o } else { o };
                    let end = match len {
                        Some(lw) => {
                            let l = self.arith_word(lw, io)?;
                            if l < 0 {
                                if n + l < start {
                                    self.errf(io, format_args!("{}: substring expression < 0", l));
                                    return Err(Flow::CmdAbort(1));
                                }
                                n + l
                            } else {
                                (start + l).min(n)
                            }
                        }
                        None => n,
                    };
                    let out = match self.lookup_raw(&pe.name).map(|v| &v.val) {
                        Some(Value::Str(s)) => {
                            if ascii {
                                s[start as usize..end as usize].to_string()
                            } else {
                                s.chars().skip(start as usize).take((end - start) as usize).collect()
                            }
                        }
                        _ => String::new(),
                    };
                    acc.push_str(&out, dq, !dq);
                    return Ok(());
                }
            }
            _ => {}
        }
        let val = self.param_value(pe, io)?;
        let is_null = |v: &PVal| match v {
            PVal::Unset => true,
            PVal::Str(s) => s.is_empty(),
            PVal::List(l, _) => l.is_empty() || (l.len() == 1 && l[0].is_empty()),
        };
        let is_unset = matches!(val, PVal::Unset);
        match &pe.op {
            ParamOp::Default(colon, w) | ParamOp::Alt(colon, w) | ParamOp::Assign(colon, w) | ParamOp::Error(colon, w) => {
                let missing = if *colon { is_null(&val) } else { is_unset || matches!(&val, PVal::List(l, _) if l.is_empty()) };
                match &pe.op {
                    ParamOp::Default(..) => {
                        if missing {
                            if dq && !matches!(w.parts.as_slice(), [WordPart::Param(p)] if self.is_at_list(p)) {
                                acc.cur_q = true;
                            }
                            let prev = acc.split_lit;
                            if !dq { acc.split_lit = true; }
                            let r = self.expand_parts(&w.parts, dq, acc, io);
                            acc.split_lit = prev;
                            return r;
                        }
                    }
                    ParamOp::Alt(..) => {
                        if !missing {
                            if dq && !matches!(w.parts.as_slice(), [WordPart::Param(p)] if self.is_at_list(p)) {
                                acc.cur_q = true;
                            }
                            let prev = acc.split_lit;
                            if !dq { acc.split_lit = true; }
                            let r = self.expand_parts(&w.parts, dq, acc, io);
                            acc.split_lit = prev;
                            return r;
                        }
                        return Ok(());
                    }
                    ParamOp::Assign(..) => {
                        if missing {
                            let v = self.expand_nosplit(w, io)?;
                            let r = match &pe.sub {
                                Subscript::Index(iw) => {
                                    let i = self.arith_word(iw, io)?;
                                    self.set_elem(&pe.name, &i.to_string(), i, v.clone())
                                }
                                _ => self.set_var(&pe.name, v.clone()),
                            };
                            if let Err(e) = r {
                                self.errmsg(io, &e);
                                return Err(Flow::CmdAbort(1));
                            }
                            acc.push_str(&v, dq, !dq);
                            return Ok(());
                        }
                    }
                    _ => {
                        if missing {
                            let msg = self.expand_nosplit(w, io)?;
                            let msg = if msg.is_empty() {
                                "parameter null or not set".to_string()
                            } else {
                                msg
                            };
                            self.errf(io, format_args!("{}: {}", pe.name, msg));
                            return Err(Flow::Exit(self.fatal_status()));
                        }
                    }
                }
                self.emit_val(val, dq, acc);
                return Ok(());
            }
            _ => {}
        }
        if is_unset {
            self.check_unset(pe, io)?;
        }
        // value transforms (applied per element for lists)
        let op = pe.op.clone();
        let transform = |sh: &mut Shell, s: String| -> R<String> { sh.apply_op(&op, s, io) };
        let val = match val {
            PVal::Unset => {
                if matches!(op, ParamOp::Transform(_)) {
                    PVal::Unset
                } else {
                    PVal::Str(transform(self, String::new())?)
                }
            }
            PVal::Str(s) => PVal::Str(transform(self, s)?),
            PVal::List(l, star) => {
                if let ParamOp::Substr(off, len) = &pe.op {
                    // slice of the list (sparse-key aware for indexed arrays)
                    let o = self.arith_word(off, io)?;
                    let mut sl: Vec<String> = if pe.name == "@" || pe.name == "*" {
                        let mut items = vec![self.arg0.clone()];
                        items.extend(l);
                        let start = if o < 0 {
                            let s = items.len() as i64 + o;
                            if s < 0 { items.len() } else { s as usize }
                        } else {
                            o as usize
                        };
                        items.into_iter().skip(start).collect()
                    } else if let Some(crate::shell::Var { val: Value::Arr(m), unset: false, .. }) = self.lookup(&pe.name) {
                        if m.is_empty() {
                            vec![]
                        } else {
                            let max_k = *m.keys().next_back().unwrap() as i64;
                            let start = if o < 0 { max_k + 1 + o } else { o };
                            if start < 0 {
                                vec![]
                            } else {
                                m.range(start as usize..).map(|(_, v)| v.clone()).collect()
                            }
                        }
                    } else {
                        let start = if o < 0 {
                            let s = l.len() as i64 + o;
                            if s < 0 { l.len() } else { s as usize }
                        } else {
                            o as usize
                        };
                        l.into_iter().skip(start).collect()
                    };
                    if let Some(lw) = len {
                        let n = self.arith_word(lw, io)?;
                        if n >= 0 {
                            sl.truncate(n as usize);
                        }
                    }
                    PVal::List(sl, star)
                } else {
                    let mut out = vec![];
                    for s in l {
                        out.push(transform(self, s)?);
                    }
                    PVal::List(out, star)
                }
            }
        };
        self.emit_val(val, dq, acc);
        Ok(())
    }

    /// Resolve a name argument the way bash's `read`, `printf -v` and `unset` do: a variable, or
    /// `name[subscript]`, whose subscript is expanded (`$i`, `${i}`, `$((...))`) and then, for an
    /// indexed array, evaluated arithmetically. Never falls back to a default index: an
    /// arithmetic error is printed and ends the script with status 1 (bash: `1+: syntax error`),
    /// and a subscript that would run a command is refused (bash would run it).
    pub fn elem_target(&mut self, t: &str, io: &Io) -> R<Result<ElemTarget, TargetErr>> {
        if crate::parser::is_name(t) {
            return Ok(Ok(ElemTarget::Var(t.to_string())));
        }
        let (name, inner) = match split_subscripted(t) {
            Some(x) => x,
            None => return Ok(Err(TargetErr::Invalid)),
        };
        match inner {
            "" => return Ok(Err(TargetErr::Invalid)),
            "@" | "*" => return Ok(Ok(ElemTarget::All)),
            _ => {}
        }
        let w = match crate::parser::parse_subscript(inner) {
            Ok(w) if inert_parts(&w.parts) => w,
            _ => {
                self.errf(io, format_args!("{}: bad array subscript", t));
                return Ok(Err(TargetErr::BadSub));
            }
        };
        if matches!(self.lookup(name).map(|v| &v.val), Some(Value::Assoc(_))) {
            let k = self.expand_nosplit(&w, io)?;
            return Ok(Ok(ElemTarget::Elem(name.to_string(), k, 0)));
        }
        let i = self.arith_word(&w, io)?;
        Ok(Ok(ElemTarget::Elem(name.to_string(), i.to_string(), i)))
    }

    /// What `${!x…}` points at. The value of x (or of `x[i]`, `$1`, `$@` …) must be a parameter
    /// reference (`indirect_target`); it is never parsed as shell code. A nameref gives the name
    /// it points at (bash), and an unset positional / empty `$@` gives `Unbound`.
    fn indirect_resolve(&mut self, pe: &ParamExp, io: &Io) -> R<Ind> {
        if self.has_nref && matches!(pe.sub, Subscript::None) {
            // bash: on a nameref, `${!ref}` is the name it points at (followed to the end of a
            // chain), not that variable's value
            if let Some(v) = self.lookup_raw(&pe.name) {
                if v.nref && !v.unset {
                    return Ok(Ind::Name(self.resolve_ref(&pe.name).into_owned()));
                }
            }
        }
        let target = match self.param_value(&ParamExp { name: pe.name.clone(), sub: pe.sub.clone(), op: ParamOp::Plain }, io)? {
            PVal::Str(s) => s,
            // `${!@}` / `${!*}` / `${!arr[@]:-d}`: the values joined, then checked as a name
            PVal::List(l, _) => l.join(" "),
            // bash 5: `unset x; echo ${!x}` -> "x: invalid indirect expansion";
            // an unset positional (`${!1}` with no arguments) expands to nothing, or
            // under `set -u` is "!1: unbound variable"
            PVal::Unset if crate::parser::is_name(&pe.name) => {
                self.errf(io, format_args!("{}: invalid indirect expansion", pe.name));
                return Err(Flow::CmdAbort(1));
            }
            PVal::Unset => return Ok(Ind::Unbound),
        };
        if target.is_empty() && matches!(pe.name.as_str(), "@" | "*") {
            return Ok(Ind::Unbound);
        }
        match indirect_target(&target) {
            Some(t) => Ok(Ind::Param(t)),
            None => {
                self.errf(io, format_args!("{}: invalid variable name", target));
                Err(Flow::CmdAbort(1))
            }
        }
    }

    /// `${!x OP}`: resolve the indirection exactly like `${!x}` (same name check, subscript
    /// evaluated read-only), then apply OP to the parameter it names, as bash does:
    /// `${!x:-d}` `${!x:=d}` `${!x:+d}` `${!x:?m}` `${!x#p}` `${!x%p}` `${!x/a/b}` `${!x^}`
    /// `${!x,}` `${!x~}` `${!x@Q}` `${!x:1:2}` … Words inside OP (the default, the pattern)
    /// are expanded normally, only when OP needs them.
    fn expand_indirect_op(&mut self, pe: &ParamExp, inner: &ParamOp, dq: bool, acc: &mut Acc, io: &Io) -> R<()> {
        let defaultish = matches!(inner, ParamOp::Default(..) | ParamOp::Alt(..) | ParamOp::Assign(..) | ParamOp::Error(..));
        let shown = indirect_shown(pe);
        let target_pe = match self.indirect_resolve(pe, io)? {
            Ind::Param(t) => t,
            other => {
                // a nameref (the value is the name it points at) or an unset positional
                let val = match other {
                    Ind::Name(n) => PVal::Str(n),
                    _ => PVal::Unset,
                };
                if matches!(val, PVal::Unset) && !defaultish {
                    self.indirect_unbound(pe, io)?;
                }
                return self.indirect_op_on_value(&shown, inner, val, dq, acc, io);
            }
        };
        // Evaluate the target's subscript once, read-only (as for `${!x}`), and hand the rest
        // a literal index / key, so OP's own words (`${!x:-$((n++))}`) are not read-only.
        let sub = match &target_pe.sub {
            Subscript::Index(w) => {
                if matches!(inner, ParamOp::Assign(..)) {
                    // bash: `x='a[5]'; ${!x:=v}` -> "a[5]: invalid variable name"
                    let shown_t = match self.param_value(&ParamExp { name: pe.name.clone(), sub: pe.sub.clone(), op: ParamOp::Plain }, io)? {
                        PVal::Str(s) => s,
                        PVal::List(l, _) => l.join(" "),
                        PVal::Unset => String::new(),
                    };
                    self.errf(io, format_args!("{}: invalid variable name", shown_t));
                    return Err(Flow::CmdAbort(1));
                }
                let assoc = matches!(self.lookup(&target_pe.name).map(|v| &v.val), Some(Value::Assoc(_)));
                self.arith_ro += 1;
                let r = if assoc {
                    self.expand_assoc_key(w, io).map(|k| Word { parts: vec![WordPart::SQ(k)] })
                } else {
                    self.arith_word(w, io).map(|i| Word { parts: vec![WordPart::Lit(i.to_string())] })
                };
                self.arith_ro -= 1;
                Subscript::Index(r?)
            }
            other => other.clone(),
        };
        let tpe = ParamExp { name: target_pe.name.clone(), sub, op: ParamOp::Plain };
        if !defaultish || matches!(inner, ParamOp::Error(..)) {
            let val = self.param_value(&tpe, io)?;
            if matches!(inner, ParamOp::Error(..)) {
                return self.indirect_op_on_value(&shown, inner, val, dq, acc, io);
            }
            if matches!(val, PVal::Unset) {
                // bash names the indirect expansion itself: "!x: unbound variable"
                self.indirect_unbound(pe, io)?;
            }
        }
        let tpe = ParamExp { op: inner.clone(), ..tpe };
        self.expand_param(&tpe, dq, acc, io)
    }

    /// Apply an operator to a value that is not a variable (a nameref's target name, an unset
    /// positional), or `${!x:?m}` on any target (bash's message names `!x`).
    fn indirect_op_on_value(&mut self, shown: &str, op: &ParamOp, val: PVal, dq: bool, acc: &mut Acc, io: &Io) -> R<()> {
        let is_unset = matches!(val, PVal::Unset);
        let is_null = match &val {
            PVal::Unset => true,
            PVal::Str(s) => s.is_empty(),
            PVal::List(l, _) => l.is_empty() || (l.len() == 1 && l[0].is_empty()),
        };
        match op {
            ParamOp::Default(colon, w) | ParamOp::Alt(colon, w) | ParamOp::Assign(colon, w) | ParamOp::Error(colon, w) => {
                let missing = if *colon { is_null } else { is_unset };
                match op {
                    ParamOp::Default(..) if missing => {
                        let prev = acc.split_lit;
                        if !dq { acc.split_lit = true; }
                        let r = self.expand_parts(&w.parts, dq, acc, io);
                        acc.split_lit = prev;
                        return r;
                    }
                    ParamOp::Alt(..) => {
                        if !missing {
                            let prev = acc.split_lit;
                            if !dq { acc.split_lit = true; }
                            let r = self.expand_parts(&w.parts, dq, acc, io);
                            acc.split_lit = prev;
                            return r;
                        }
                        return Ok(());
                    }
                    ParamOp::Assign(..) if missing => {
                        self.errf(io, format_args!("{}: cannot assign in this way", shown));
                        return Err(Flow::CmdAbort(1));
                    }
                    ParamOp::Error(..) if missing => {
                        let msg = self.expand_nosplit(w, io)?;
                        let msg = if msg.is_empty() { "parameter null or not set".to_string() } else { msg };
                        self.errf(io, format_args!("{}: {}", shown, msg));
                        return Err(Flow::Exit(self.fatal_status()));
                    }
                    _ => {}
                }
                self.emit_val(val, dq, acc);
                Ok(())
            }
            _ => {
                let val = match val {
                    PVal::Unset => {
                        if matches!(op, ParamOp::Transform(_)) {
                            PVal::Unset
                        } else {
                            PVal::Str(self.apply_op(op, String::new(), io)?)
                        }
                    }
                    PVal::Str(s) => PVal::Str(self.apply_op(op, s, io)?),
                    PVal::List(l, star) => {
                        let mut out = vec![];
                        for s in l {
                            out.push(self.apply_op(op, s, io)?);
                        }
                        PVal::List(out, star)
                    }
                };
                self.emit_val(val, dq, acc);
                Ok(())
            }
        }
    }

    /// `${!x}` whose target is not set: nothing, or under `set -u` bash's "!x: unbound variable"
    /// (named by the indirect expansion itself, not by its target) and the fatal status.
    fn indirect_unbound(&mut self, pe: &ParamExp, io: &Io) -> R<()> {
        if self.opts.nounset {
            let shown = indirect_shown(pe);
            self.errf(io, format_args!("{}: unbound variable", shown));
            return Err(Flow::Exit(self.fatal_status()));
        }
        Ok(())
    }

    fn check_unset(&mut self, pe: &ParamExp, io: &Io) -> R<()> {
        if self.opts.nounset && pe.name != "@" && pe.name != "*" {
            let shown = match &pe.sub {
                Subscript::None => pe.name.clone(),
                Subscript::At => format!("{}[@]", pe.name),
                Subscript::Star => format!("{}[*]", pe.name),
                Subscript::Index(w) => {
                    let s = self.expand_nosplit(w, io).unwrap_or_else(|_| "...".into());
                    format!("{}[{}]", pe.name, s)
                }
            };
            self.errf(io, format_args!("{}: unbound variable", shown));
            return Err(Flow::Exit(self.fatal_status()));
        }
        Ok(())
    }

    fn emit_val(&mut self, v: PVal, dq: bool, acc: &mut Acc) {
        match v {
            PVal::Unset => {}
            PVal::Str(s) => acc.push_str(&s, dq, !dq),
            PVal::List(l, kind) => self.emit_list(l, kind, dq, acc),
        }
    }

    fn emit_list(&mut self, l: Vec<String>, kind: u8, dq: bool, acc: &mut Acc) {
        let star = kind != 0;
        if acc.split_lit && !dq && !star {
            let ifs = self.ifs_str();
            if !ifs.is_empty() && !ifs.contains(' ') {
                if !l.is_empty() {
                    acc.push_str(&l.join(" "), true, false);
                }
                return;
            }
        }
        if dq && star || (star && acc.fast.is_some()) {
            // "$*", and $* where no splitting happens (x=$*): joined with the first IFS character;
            // inside an unquoted here-document, positional $* joins with space (or "" if IFS="").
            let mut tmp = [0u8; 4];
            let sep = if acc.heredoc && kind == 2 {
                if self.ifs_str().is_empty() { "" } else { " " }
            } else {
                self.ifs_str().chars().next().map_or("", |c| c.encode_utf8(&mut tmp))
            };
            acc.push_str(&l.join(sep), true, false);
            return;
        }
        if dq {
            // "$@": one field per element
            for (i, s) in l.iter().enumerate() {
                if i > 0 {
                    acc.end_field();
                    acc.cur_q = true;
                }
                if i == 0 {
                    acc.cur_q = true;
                }
                acc.push_str(s, true, false);
            }
            return;
        }
        // unquoted $@ / $*: when IFS is non-empty, bash joins elements with IFS[0]
        // and splits the combined stream; when IFS is empty, each element stays separate.
        if l.is_empty() {
            return;
        }
        if acc.fast.is_some() || self.ifs_str().is_empty() {
            for (i, s) in l.iter().enumerate() {
                if i > 0 {
                    acc.end_field();
                }
                acc.push_str(s, false, true);
            }
            return;
        }
        let mut tmp = [0u8; 4];
        let sep = self.ifs_str().chars().next().unwrap().encode_utf8(&mut tmp);
        let joined = l.join(sep);
        acc.push_str_list(&joined);
    }

    fn shell_is_c_locale(&self) -> bool {
        for k in ["LC_ALL", "LC_CTYPE", "LANG"] {
            if let Some(v) = self.get_str(k) {
                if !v.is_empty() {
                    return crate::applets::text::is_c_locale_val(Some(v.as_str()));
                }
            }
        }
        false
    }

    fn apply_op(&mut self, op: &ParamOp, s: String, io: &Io) -> R<String> {
        Ok(match op {
            ParamOp::Plain => s,
            ParamOp::RemPrefix(longest, w) => {
                let ext = self.opts.extglob();
                let pat = self.expand_pattern_ext(w, ext, io)?;
                if s.len() <= 64 {
                    let mut buf = ['\0'; 64];
                    let mut n = 0;
                    for c in s.chars() { buf[n] = c; n += 1; }
                    match pat.match_prefix(&buf[..n], *longest) {
                        Some(k) => buf[k..n].iter().collect(),
                        None => s,
                    }
                } else {
                    let cs: Vec<char> = s.chars().collect();
                    match pat.match_prefix(&cs, *longest) {
                        Some(n) => cs[n..].iter().collect(),
                        None => s,
                    }
                }
            }
            ParamOp::RemSuffix(longest, w) => {
                let ext = self.opts.extglob();
                let pat = self.expand_pattern_ext(w, ext, io)?;
                if s.len() <= 64 {
                    let mut buf = ['\0'; 64];
                    let mut n = 0;
                    for c in s.chars() { buf[n] = c; n += 1; }
                    match pat.match_suffix(&buf[..n], *longest) {
                        Some(k) => buf[..k].iter().collect(),
                        None => s,
                    }
                } else {
                    let cs: Vec<char> = s.chars().collect();
                    match pat.match_suffix(&cs, *longest) {
                        Some(n) => cs[..n].iter().collect(),
                        None => s,
                    }
                }
            }
            ParamOp::Replace(mode, pw, rw) => {
                let pat_chars = self.expand_tagged(pw, true, io)?;
                let pat_empty = pat_chars.is_empty();
                let mut pat = pattern::compile_ext(&pat_chars, self.opts.extglob());
                pat.nocase = self.opts.nocasematch;
                let rep = self.expand_tagged(rw, true, io)?;
                let expand_amp = rep.iter().any(|&(c, q)| !q && c == '&')
                    && !self.opts.misc_shopt.iter().any(|x| x == "patsub_replacement");
                replace_pattern(&s, &pat, pat_empty, &rep, *mode, expand_amp)
            }
            ParamOp::Substr(off, len) => {
                let ascii = s.is_ascii();
                let o = self.arith_word(off, io)?;
                let n = if ascii { s.len() as i64 } else { s.chars().count() as i64 };
                if (o < 0 && n + o < 0) || o > n {
                    return Ok(String::new());
                }
                let start = if o < 0 { n + o } else { o };
                let end = match len {
                    Some(lw) => {
                        let l = self.arith_word(lw, io)?;
                        if l < 0 {
                            if n + l < start {
                                self.errf(io, format_args!("{}: substring expression < 0", l));
                                return Err(Flow::CmdAbort(1));
                            }
                            n + l
                        } else {
                            (start + l).min(n)
                        }
                    }
                    None => n,
                };
                if ascii {
                    s[start as usize..end as usize].to_string()
                } else {
                    s.chars().skip(start as usize).take((end - start) as usize).collect()
                }
            }
            ParamOp::Case(all, mode, pw) => {
                let pat = match pw {
                    Some(w) => {
                        let ext = self.opts.extglob();
                        Some(self.expand_pattern_ext(w, ext, io)?)
                    }
                    None => None,
                };
                let c_loc = self.shell_is_c_locale();
                let mut out = String::new();
                for (i, c) in s.chars().enumerate() {
                    let sel = pat.as_ref().map_or(true, |p| p.matches(&c.to_string()));
                    if (*all || i == 0) && sel {
                        if c_loc {
                            match mode {
                                1 => out.push(c.to_ascii_uppercase()),
                                0 => out.push(c.to_ascii_lowercase()),
                                _ => {
                                    if c.is_ascii_uppercase() {
                                        out.push(c.to_ascii_lowercase());
                                    } else {
                                        out.push(c.to_ascii_uppercase());
                                    }
                                }
                            }
                        } else {
                            match mode {
                                1 => out.extend(c.to_uppercase()),
                                0 => out.extend(c.to_lowercase()),
                                _ => {
                                    if c.is_uppercase() {
                                        out.extend(c.to_lowercase())
                                    } else {
                                        out.extend(c.to_uppercase())
                                    }
                                }
                            }
                        }
                    } else {
                        out.push(c);
                    }
                }
                out
            }
            ParamOp::Transform(t) => match t {
                'Q' | 'K' | 'k' => quote_q(&s),
                'E' => crate::builtins::interpret_escapes(&s, false).0,
                'P' => prompt_expand(&s, self),
                'U' => if self.shell_is_c_locale() { s.to_ascii_uppercase() } else { s.to_uppercase() },
                'L' => if self.shell_is_c_locale() { s.to_ascii_lowercase() } else { s.to_lowercase() },
                'u' => {
                    let c_loc = self.shell_is_c_locale();
                    let mut c = s.chars();
                    match c.next() {
                        Some(f) if c_loc => {
                            let mut o = String::with_capacity(s.len());
                            o.push(f.to_ascii_uppercase());
                            o.push_str(c.as_str());
                            o
                        }
                        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                        None => String::new(),
                    }
                }
                _ => s,
            },
            _ => s,
        })
    }

    // -------------------------------------------------------------- globbing

    pub fn glob(&self, pat: &[(char, bool)]) -> Vec<String> {
        // split on '/'
        let mut comps: Vec<Vec<(char, bool)>> = vec![vec![]];
        for &(c, q) in pat {
            if c == '/' {
                comps.push(vec![]);
            } else {
                comps.last_mut().unwrap().push((c, q));
            }
        }
        let absolute = pat.first().map_or(false, |x| x.0 == '/');
        let mut results: Vec<String> = vec![if absolute { "/".to_string() } else { String::new() }];
        let start = if absolute { 1 } else { 0 };
        let ncomp = comps.len();
        let globignore_set = self.get_str("GLOBIGNORE").is_some_and(|g| !g.is_empty());
        for (ci, comp) in comps.iter().enumerate().skip(start) {
            let last = ci == ncomp - 1;
            if comp.is_empty() {
                // trailing slash or '//' : keep directories only (skip empty zero-segment from `**/`)
                results = results
                    .into_iter()
                    .filter(|r| !r.is_empty() && path::resolve(&self.cwd, r).is_dir())
                    .map(|r| if r.ends_with('/') { r } else { format!("{}/", r) })
                    .collect();
                continue;
            }
            let mut p = pattern::compile(comp);
            p.nocase = self.opts.nocaseglob;
            let globstar = self.opts.globstar && comp.len() == 2 && comp.iter().all(|x| x.0 == '*' && !x.1);
            let mut next = vec![];
            for base in &results {
                if !p.has_magic() {
                    let lit = p.literal();
                    let cand = join_glob(base, &lit);
                    if last {
                        if path::resolve(&self.cwd, &cand).symlink_metadata().is_ok() {
                            next.push(cand);
                        }
                    } else {
                        next.push(cand);
                    }
                    continue;
                }
                if globstar {
                    let mut acc = vec![if last && !base.is_empty() { format!("{}/", base.trim_end_matches('/')) } else { base.trim_end_matches('/').to_string() }];
                    if base.is_empty() {
                        acc = vec![String::new()];
                    }
                    let mut visited: Vec<std::path::PathBuf> = Vec::new();
                    let root_native = if base.is_empty() { self.cwd.clone() } else { path::resolve(&self.cwd, base) };
                    if let Ok(canon) = std::fs::canonicalize(&root_native) {
                        visited.push(canon);
                    }
                    let mut stack = vec![(base.clone(), 0usize)];
                    while let Some((d, depth)) = stack.pop() {
                        if depth >= 256 {
                            continue;
                        }
                        for name in self.list_dir(&d) {
                            if name.starts_with('.') && !self.opts.dotglob {
                                continue;
                            }
                            let full = join_glob(&d, &name);
                            let resolved = path::resolve(&self.cwd, &full);
                            let is_sym = resolved.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false);
                            if resolved.is_dir() {
                                acc.push(full.clone());
                                // Bash 5.2+: globstar `**` does NOT descend through symbolic links to directories.
                                if !is_sym {
                                    let ok_recurse = match std::fs::canonicalize(&resolved) {
                                        Ok(canon) => match visited.binary_search(&canon) {
                                            Ok(_) => false,
                                            Err(pos) => {
                                                visited.insert(pos, canon);
                                                true
                                            }
                                        },
                                        Err(_) => true,
                                    };
                                    if ok_recurse {
                                        stack.push((full, depth + 1));
                                    }
                                }
                            } else if last {
                                acc.push(full);
                            }
                        }
                    }
                    acc.retain(|x| !x.is_empty() || !last);
                    next.extend(acc);
                    continue;
                }
                let dot_ok = comp.first().map_or(false, |x| x.0 == '.') || self.opts.dotglob || globignore_set;
                let mut names = self.list_dir(base);
                crate::applets::sort_strs(&mut names);
                for name in names {
                    if name.starts_with('.') && !dot_ok {
                        continue;
                    }
                    if name == "." || name == ".." {
                        continue;
                    }
                    if p.matches(&name) {
                        let full = join_glob(base, &name);
                        if !last && !path::resolve(&self.cwd, &full).is_dir() {
                            continue;
                        }
                        next.push(full);
                    }
                }
            }
            if globstar && next.len() > 1 {
                crate::applets::sort_strs(&mut next);
                next.dedup();
            }
            results = next;
            if results.is_empty() {
                break;
            }
        }
        results.retain(|r| !r.is_empty());
        if let Some(gi) = self.get_str("GLOBIGNORE").filter(|g| !g.is_empty()) {
            let pats: Vec<pattern::Pattern> = gi.split(':').filter(|x| !x.is_empty()).map(pattern::compile_str).collect();
            results.retain(|r| {
                let base = r.trim_end_matches('/').rsplit('/').next().unwrap_or(r);
                base != "." && base != ".." && !pats.iter().any(|p| p.matches(r))
            });
        }
        crate::applets::sort_strs(&mut results);
        results.dedup();
        results
    }

    fn list_dir(&self, base: &str) -> Vec<String> {
        let dir = if base.is_empty() { self.cwd.clone() } else { path::resolve(&self.cwd, base) };
        match std::fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect(),
            Err(_) => vec![],
        }
    }
}

fn indirect_shown(pe: &ParamExp) -> String {
    let mut s = String::with_capacity(pe.name.len() + 6);
    s.push('!');
    s.push_str(&pe.name);
    match &pe.sub {
        Subscript::None => {}
        Subscript::At => s.push_str("[@]"),
        Subscript::Star => s.push_str("[*]"),
        Subscript::Index(_) => s.push_str("[...]"),
    }
    s
}

fn join_glob(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else {
        let mut s = String::with_capacity(base.len() + name.len() + 1);
        s.push_str(base);
        if !base.ends_with('/') { s.push('/'); }
        s.push_str(name);
        s
    }
}

fn is_plain_scalar_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && !matches!(
            name,
            "@" | "*" | "#" | "?" | "$" | "!" | "-" | "_"
                | "RANDOM" | "SRANDOM" | "EPOCHSECONDS" | "EPOCHREALTIME"
                | "SECONDS" | "LINENO" | "BASHPID" | "BASH_SUBSHELL" | "BASH_COMMAND"
                | "SHELLOPTS" | "BASHOPTS" | "BASH_EXECUTION_STRING" | "DIRSTACK"
                | "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO"
        )
}

fn is_pure_arith_word(w: &Word) -> bool {
    matches!(w.parts.as_slice(), [WordPart::Lit(t)] if !t.contains('=') && !t.contains("++") && !t.contains("--"))
}

/// bash 5.2 `patsub_replacement`: unquoted `&` stands for the matched text; quoted `&` or `\&` is literal.
fn append_replacement(o: &mut String, rep: &[(char, bool)], m: &[char], expand_amp: bool) {
    let mut i = 0;
    while i < rep.len() {
        let (c, q) = rep[i];
        if expand_amp && !q {
            if c == '\\' && rep.get(i + 1).is_some_and(|&(n, nq)| !nq && (n == '&' || n == '\\')) {
                o.push(rep[i + 1].0);
                i += 2;
                continue;
            }
            if c == '&' {
                o.extend(m.iter());
                i += 1;
                continue;
            }
        }
        o.push(c);
        i += 1;
    }
}

fn append_replacement_str(o: &mut String, rep: &[(char, bool)], rep_plain: Option<&str>, m: &str, expand_amp: bool) {
    if let Some(p) = rep_plain {
        o.push_str(p);
        return;
    }
    let mut i = 0;
    while i < rep.len() {
        let (c, q) = rep[i];
        if expand_amp && !q {
            if c == '\\' && rep.get(i + 1).is_some_and(|&(n, nq)| !nq && (n == '&' || n == '\\')) {
                o.push(rep[i + 1].0);
                i += 2;
                continue;
            }
            if c == '&' {
                o.push_str(m);
                i += 1;
                continue;
            }
        }
        o.push(c);
        i += 1;
    }
}

fn replace_pattern(s: &str, pat: &Pattern, pat_empty: bool, rep: &[(char, bool)], mode: u8, expand_amp: bool) -> String {
    // Fast O(N) byte path for literal patterns (no glob magic, case-sensitive).
    if !pat.has_magic() && !pat.nocase {
        let needle = pat.literal();
        let rep_plain: Option<String> = (!expand_amp).then(|| rep.iter().map(|&(c, _)| c).collect());
        if mode == 2 {
            if s.starts_with(&needle) {
                let mut out = String::with_capacity(s.len());
                append_replacement_str(&mut out, rep, rep_plain.as_deref(), &needle, expand_amp);
                out.push_str(&s[needle.len()..]);
                return out;
            }
            return s.to_owned();
        }
        if mode == 3 {
            if s.ends_with(&needle) {
                let mut out = String::with_capacity(s.len());
                out.push_str(&s[..s.len() - needle.len()]);
                append_replacement_str(&mut out, rep, rep_plain.as_deref(), &needle, expand_amp);
                return out;
            }
            return s.to_owned();
        }
        if pat_empty || needle.is_empty() {
            return s.to_owned();
        }
        if mode == 0 {
            let Some(pos) = memchr::memmem::find(s.as_bytes(), needle.as_bytes()) else {
                return s.to_owned();
            };
            let mut out = String::with_capacity(s.len());
            out.push_str(&s[..pos]);
            append_replacement_str(&mut out, rep, rep_plain.as_deref(), &needle, expand_amp);
            out.push_str(&s[pos + needle.len()..]);
            return out;
        }
        let mut iter = memchr::memmem::find_iter(s.as_bytes(), needle.as_bytes());
        let Some(first) = iter.next() else {
            return s.to_owned();
        };
        let mut out = String::with_capacity(s.len());
        let mut last = 0usize;
        let mut pos = first;
        loop {
            out.push_str(&s[last..pos]);
            append_replacement_str(&mut out, rep, rep_plain.as_deref(), &needle, expand_amp);
            last = pos + needle.len();
            match iter.next() {
                Some(next_pos) => pos = next_pos,
                None => break,
            }
        }
        out.push_str(&s[last..]);
        return out;
    }

    let cs: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    if mode == 3 {
        let Some(start) = pat.match_suffix(&cs, true) else { return s.to_owned(); };
        out.extend(&cs[..start]);
        append_replacement(&mut out, rep, &cs[start..], expand_amp);
        return out;
    }
    if mode == 2 {
        let Some(n) = pat.match_prefix(&cs, true) else { return s.to_owned(); };
        append_replacement(&mut out, rep, &cs[..n], expand_amp);
        out.extend(&cs[n..]);
        return out;
    }
    if pat_empty {
        return s.to_owned();
    }
    let has_ext = pat.has_ext();
    let has_star = pat.has_star();
    let fixed_len = if !has_ext && !has_star { Some(pat.len()) } else { None };
    let mut i = 0;
    while i < cs.len() {
        let end_opt = if let Some(plen) = fixed_len {
            if i + plen <= cs.len() && pat.match_chars(&cs[i..i + plen]) {
                Some(i + plen)
            } else {
                None
            }
        } else if !has_ext {
            let (m, exhausted) = pat.match_prefix_status(&cs[i..], true);
            if m.is_none() && exhausted {
                out.extend(&cs[i..]);
                break;
            }
            m.map(|len| i + len)
        } else {
            (i..=cs.len()).rev().find(|&end| pat.match_chars(&cs[i..end]))
        };
        if let Some(end) = end_opt {
            append_replacement(&mut out, rep, &cs[i..end], expand_amp);
            if end > i {
                i = end;
                if mode == 0 {
                    out.extend(&cs[i..]);
                    break;
                }
            } else {
                if mode == 0 {
                    out.extend(&cs[i..]);
                    break;
                }
                out.push(cs[i]);
                i += 1;
            }
        } else {
            out.push(cs[i]);
            i += 1;
        }
    }
    out
}

/// Keep slices of the original expansion. Empty quotes matter at their exact
/// position: $x"" and ""$x are different when x starts/ends with IFS space.
fn split_field<'a>(f: &'a [XC], trailing_quote: bool, ifs: &str) -> Vec<&'a [XC]> {
    let mut out = vec![];
    let mut start = 0;
    let mut after_ws = false;
    let mut seen_delim = false;
    for (i, x) in f.iter().enumerate() {
        if !x.s || !ifs.contains(x.c) { continue; }
        let ws = matches!(x.c, ' ' | '\t' | '\n');
        let has_field = i > start || x.empty_before;
        if has_field || (!ws && !after_ws) {
            out.push(&f[start..i]);
        }
        // Adjacent IFS whitespace and a non-whitespace separator count as
        // one delimiter. Two non-whitespace separators yield an empty field.
        // Leading IFS whitespace from unquoted $@/$*/${a[@]}/${a[*]} also
        // absorbs one immediately following non-whitespace IFS char (bash).
        let leading_list_ws = ws && !seen_delim && !has_field && x.from_list;
        after_ws = ws && (has_field || after_ws || leading_list_ws);
        if !ws { seen_delim = true; }
        start = i + 1;
    }
    if start != f.len() || trailing_quote { out.push(&f[start..]); }
    out
}

/// Brace expansion `{a,b}` / `{1..5}` / `{a..e}`. Only unquoted literal `{`, `,`, `}` are
/// structural; quoted text and expansions inside the braces travel with their alternative
/// (`{a,"b c"}` -> `a`, `b c`).
pub fn brace_expand(w: &Word) -> Vec<Word> {
    if !w.parts.iter().any(|p| matches!(p, WordPart::Lit(t) if t.contains('{'))) {
        return vec![w.clone()];
    }
    let mut units: Vec<BU> = vec![];
    for p in &w.parts {
        match p {
            WordPart::Lit(t) => units.extend(t.chars().map(BU::C)),
            other => units.push(BU::P(other.clone())),
        }
    }
    match find_brace(&units) {
        None => vec![w.clone()],
        Some((pre, alts, post)) => {
            let mut out = vec![];
            for a in alts {
                let mut u: Vec<BU> = pre.to_vec();
                u.extend(a);
                u.extend_from_slice(post);
                out.extend(brace_expand(&units_word(&u)));
            }
            out
        }
    }
}

#[derive(Clone)]
enum BU {
    C(char),
    P(WordPart),
}

fn units_word(u: &[BU]) -> Word {
    let mut parts: Vec<WordPart> = vec![];
    for x in u {
        match x {
            BU::C(c) => {
                if let Some(WordPart::Lit(s)) = parts.last_mut() {
                    s.push(*c);
                } else {
                    parts.push(WordPart::Lit(c.to_string()));
                }
            }
            BU::P(p) => parts.push(p.clone()),
        }
    }
    Word { parts }
}

#[allow(clippy::type_complexity)]
fn find_brace(cs: &[BU]) -> Option<(&[BU], Vec<Vec<BU>>, &[BU])> {
    let is = |k: usize, ch: char| matches!(cs.get(k), Some(BU::C(c)) if *c == ch);
    let mut i = 0;
    while i < cs.len() {
        if is(i, '{') && !(i > 0 && is(i - 1, '$')) {
            // find matching close
            let mut depth = 0;
            let mut commas = vec![];
            let mut j = i;
            let mut close = None;
            while j < cs.len() {
                if is(j, '{') {
                    depth += 1;
                } else if is(j, '}') {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(j);
                        break;
                    }
                } else if is(j, ',') && depth == 1 {
                    commas.push(j);
                }
                j += 1;
            }
            if let Some(c) = close {
                if !commas.is_empty() {
                    let mut alts = vec![];
                    let mut st = i + 1;
                    for &cm in &commas {
                        alts.push(cs[st..cm].to_vec());
                        st = cm + 1;
                    }
                    alts.push(cs[st..c].to_vec());
                    return Some((&cs[..i], alts, &cs[c + 1..]));
                }
                let inner: Option<String> = cs[i + 1..c].iter().map(|u| if let BU::C(ch) = u { Some(*ch) } else { None }).collect();
                if let Some(seq) = inner.as_deref().and_then(brace_seq) {
                    return Some((
                        &cs[..i],
                        seq.into_iter()
                            .map(|t| {
                                if t.is_empty() {
                                    vec![BU::P(WordPart::SQ(String::new()))]
                                } else {
                                    t.chars().map(BU::C).collect()
                                }
                            })
                            .collect(),
                        &cs[c + 1..],
                    ));
                }
            }
        }
        i += 1;
    }
    None
}

fn brace_seq(inner: &str) -> Option<Vec<String>> {
    let parts: Vec<&str> = inner.split("..").collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let step: i64 = if parts.len() == 3 { parts[2].parse().ok()? } else { 1 };
    let step = if step == 0 { 1 } else { step.abs() };
    if let (Ok(a), Ok(b)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) {
        let width = if (parts[0].starts_with('0') && parts[0].len() > 1) || (parts[1].starts_with('0') && parts[1].len() > 1) {
            parts[0].len().max(parts[1].len())
        } else {
            0
        };
        let mut v = vec![];
        let mut x = a;
        loop {
            v.push(if width > 0 { format!("{:0w$}", x, w = width) } else { x.to_string() });
            if v.len() > 100000 {
                break;
            }
            if a <= b {
                x += step;
                if x > b {
                    break;
                }
            } else {
                x -= step;
                if x < b {
                    break;
                }
            }
        }
        return Some(v);
    }
    let (ca, cb): (Vec<char>, Vec<char>) = (parts[0].chars().collect(), parts[1].chars().collect());
    if ca.len() == 1 && cb.len() == 1 && ca[0].is_ascii_alphabetic() && cb[0].is_ascii_alphabetic() {
        let (a, b) = (ca[0] as i64, cb[0] as i64);
        let mut v = vec![];
        let mut x = a;
        loop {
            let ch = (x as u8) as char;
            // In unquoted brace expansion, a generated `\` undergoes quote removal.
            v.push(if ch == '\\' { String::new() } else { ch.to_string() });
            if a <= b {
                x += step;
                if x > b {
                    break;
                }
            } else {
                x -= step;
                if x < b {
                    break;
                }
            }
        }
        return Some(v);
    }
    None
}


/// `${x@Q}`: quoted so it can be reused as shell input ('...' or $'...' for control characters).
pub fn quote_q(s: &str) -> String {
    if s.chars().any(|c| c.is_control()) {
        let mut o = String::from("$'");
        for c in s.chars() {
            match c {
                '\n' => o.push_str("\\n"),
                '\t' => o.push_str("\\t"),
                '\r' => o.push_str("\\r"),
                '\x1b' => o.push_str("\\E"),
                '\x07' => o.push_str("\\a"),
                '\x08' => o.push_str("\\b"),
                '\x0c' => o.push_str("\\f"),
                '\x0b' => o.push_str("\\v"),
                '\\' => o.push_str("\\\\"),
                '\'' => o.push_str("\\'"),
                c if c.is_control() => {
                    use std::fmt::Write as _;
                    let mut buf = [0u8; 4];
                    for &b in c.encode_utf8(&mut buf).as_bytes() {
                        let _ = write!(o, "\\{:03o}", b);
                    }
                }
                c => o.push(c),
            }
        }
        o.push('\'');
        return o;
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn dquote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            o.push('\\');
        }
        o.push(c);
    }
    o.push('"');
    o
}

pub(crate) fn quote_key(k: &str) -> String {
    if !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.') {
        k.to_string()
    } else {
        dquote(k)
    }
}

/// `${x@P}`: the prompt escapes that make sense outside an interactive shell.
fn prompt_expand(s: &str, sh: &Shell) -> String {
    let mut o = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            o.push(c);
            continue;
        }
        match it.next() {
            Some('$') => o.push('$'),
            Some('\\') => o.push('\\'),
            Some('n') => o.push('\n'),
            Some('a') => o.push('\x07'),
            Some('e') => o.push('\x1b'),
            Some('s') => o.push_str("bash"),
            Some('u') => o.push_str(&sh.get_str("USER").or_else(|| sh.get_str("USERNAME")).unwrap_or_default()),
            Some('w') => o.push_str(&sh.get_str("PWD").unwrap_or_default()),
            Some('W') => o.push_str(sh.get_str("PWD").unwrap_or_default().rsplit('/').next().unwrap_or("")),
            Some('h') | Some('H') => o.push_str(&sh.get_str("HOSTNAME").or_else(|| sh.get_str("COMPUTERNAME")).unwrap_or_default()),
            Some('[') | Some(']') => {}
            Some(d @ '0'..='7') => {
                let mut v = (d as u32) - ('0' as u32);
                for _ in 0..2 {
                    match it.peek() {
                        Some(&n @ '0'..='7') => {
                            v = v * 8 + (n as u32) - ('0' as u32);
                            it.next();
                        }
                        _ => break,
                    }
                }
                let b = (v & 0xff) as u8;
                if b < 0x80 {
                    o.push(b as char);
                } else {
                    o.push(char::from_u32(0x10FF00 + b as u32).unwrap());
                }
            }
            Some(x) => {
                o.push('\\');
                o.push(x);
            }
            None => o.push('\\'),
        }
    }
    o
}

/// What an indirect expansion names (see `Shell::indirect_resolve`).
enum Ind {
    /// a parameter reference, validated by `indirect_target`
    Param(ParamExp),
    /// `${!ref}` on a nameref: the name it points at
    Name(String),
    /// the indirection itself is unset (`${!1}` with no arguments, `${!@}` with none)
    Unbound,
}

/// Resolve the text an indirect expansion points at into a plain parameter expansion, or None
/// when it is not a valid parameter reference (bash: "invalid variable name"). Accepted:
/// a variable name, `name[@]` / `name[*]`, `name[SUB]` whose subscript expands without running
/// anything (no `$(...)`, backquotes or process substitution, no nested operators), a
/// positional parameter number, or one special parameter (`@ * # ? - $ !`).
fn indirect_target(t: &str) -> Option<ParamExp> {
    let plain = |name: String, sub: Subscript| Some(ParamExp { name, sub, op: ParamOp::Plain });
    if t.is_empty() {
        return None;
    }
    if crate::parser::is_name(t) {
        return plain(t.to_string(), Subscript::None);
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        // `00` / `007`: the number, like bash's legal_number (`0` is $0)
        let n: u64 = t.parse().ok()?;
        return plain(n.to_string(), Subscript::None);
    }
    if matches!(t, "@" | "*" | "#" | "?" | "-" | "$" | "!") {
        return plain(t.to_string(), Subscript::None);
    }
    let (name, inner) = split_subscripted(t)?;
    let sub = match inner {
        "" => return None,
        "@" => Subscript::At,
        "*" => Subscript::Star,
        _ => {
            let w = crate::parser::parse_subscript(inner).ok()?;
            if !inert_parts(&w.parts) {
                return None;
            }
            Subscript::Index(w)
        }
    };
    plain(name.to_string(), sub)
}

/// `name[subscript]` split into the name and the subscript text, or None when it is not that
/// shape: the name must be valid and the `[` after it must close exactly at the end of the text.
pub fn split_subscripted(t: &str) -> Option<(&str, &str)> {
    let open = t.find('[')?;
    let name = &t[..open];
    if !crate::parser::is_name(name) || !t.ends_with(']') {
        return None;
    }
    let mut depth = 0usize;
    for (i, c) in t[open..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 && open + i != t.len() - 1 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    Some((name, &t[open + 1..t.len() - 1]))
}

/// What a variable-name argument of `read`, `printf -v` or `unset` names.
pub enum ElemTarget {
    /// a plain variable name
    Var(String),
    /// `name[@]` / `name[*]`
    All,
    /// one element: the array's name, the key (an associative array's key text, or the index
    /// as text) and the evaluated index (0 for an associative array)
    Elem(String, String, i64),
}

/// Why a name argument was refused (the message is printed by the caller or already was).
pub enum TargetErr {
    /// not a name and not `name[subscript]`: the caller prints "not a valid identifier"
    Invalid,
    /// a subscript that would run code (`$(...)`, backquotes, `<(...)`) or does not parse:
    /// "NAME[SUB]: bad array subscript" was printed; the builtin fails with status 1
    BadSub,
}

/// True when expanding these word parts can only read values: no command or process
/// substitution, and parameter expansions limited to `$name`, `${name}`, `${name[i]}`, `${#name}`
/// (no assignment, no pattern operators, no further indirection).
pub(crate) fn inert_parts(parts: &[WordPart]) -> bool {
    parts.iter().all(|p| match p {
        WordPart::Lit(_) | WordPart::SQ(_) | WordPart::Tilde(_) => true,
        WordPart::DQ(v) => inert_parts(v),
        WordPart::Arith(w) => inert_parts(&w.parts),
        WordPart::Param(pe) => {
            matches!(pe.op, ParamOp::Plain | ParamOp::Length)
                && match &pe.sub {
                    Subscript::Index(w) => inert_parts(&w.parts),
                    _ => true,
                }
        }
        WordPart::CmdSub(_) | WordPart::ProcSub(..) => false,
    })
}
