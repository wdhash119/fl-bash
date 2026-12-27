//! Lexer + recursive-descent parser: turns script text into the AST in `ast.rs`.
//!
//! Bash's grammar is context sensitive (a `}` or `then` is only special at the start
//! of a command, `<` means something else inside `[[ ]]`, here-doc bodies start after
//! the *next* newline...). So instead of a separate token stream, the parser pulls
//! characters on demand and the "lexer" is a set of small functions (`read_word`,
//! `peek_op`, `skip_blanks`) that the grammar functions call in the right context.
use crate::ast::*;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone)]
pub struct ParseError {
    pub msg: String,
    pub line: usize,
    /// true when the input simply ended too early (used by interactive-ish callers)
    pub incomplete: bool,
}

type PResult<T> = Result<T, ParseError>;

struct PendingHeredoc {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
    line: usize,
    slot: Arc<OnceLock<Word>>,
}

pub struct Parser {
    s: Vec<char>,
    pos: usize,
    pending: Vec<PendingHeredoc>,
    warnings: Vec<(usize, String)>,
    line_memo: (usize, usize),
    start_line: usize,
    extglob_memo: (usize, bool),
    /// inside `[[ ]]`: extglob groups are always recognised there (as in bash)
    in_cond: bool,
    depth: usize,
    aliases: Option<rustc_hash::FxHashMap<String, String>>,
    /// Stack of currently-expanding aliases: `(name, end_pos_in_s, trailing_blank)`.
    active_aliases: Vec<(String, usize, bool)>,
    /// True when parsing an incremental stdin buffer before real EOF.
    eof_is_incomplete: bool,
    /// True when `skip_blanks` just consumed a `\\\n` line continuation at end of buffer.
    trailing_cont: bool,
}

const MAX_PARSE_DEPTH: usize = 256;

/// `shopt -s extglob` has run in this process: later parses (eval, source, functions) accept extglob groups.
pub static EXTGLOB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn is_meta(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')')
}

pub fn is_name(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    it.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

pub fn parse_script(src: &str) -> PResult<Program> {
    parse_script_with_warnings(src).map(|(prog, _)| prog)
}

pub fn parse_script_with_warnings(src: &str) -> PResult<(Program, Vec<(usize, String)>)> {
    let mut p = Parser::new(src);
    let prog = p.parse_list(&|_| false)?;
    p.skip_ws_nl()?;
    if p.pos < p.s.len() {
        return Err(p.unexpected());
    }
    if !p.pending.is_empty() {
        let pend = std::mem::take(&mut p.pending);
        let warn_line = p.eof_warn_line();
        for h in pend {
            // here-doc at end of input with no newline: body is empty
            let _ = h.slot.set(Word { parts: vec![] });
            p.warnings.push((
                warn_line,
                format!("warning: here-document at line {} delimited by end-of-file (wanted `{}')", h.line, h.delim),
            ));
        }
    }
    Ok((prog, p.warnings))
}

/// The subscript text of an indirect target (`${!x}` with `x='arr[SUB]'`), read as one word
/// the way `${arr[SUB]}` reads it - never as a script. The caller decides which parts it allows.
pub fn parse_subscript(src: &str) -> PResult<Word> {
    let mut p = Parser::new(src);
    let parts = p.parse_parts(Mode::Param, &|_| false)?;
    if p.pos < p.s.len() {
        return p.err("bad array subscript");
    }
    Ok(Word { parts })
}

impl Parser {
    pub fn new(src: &str) -> Parser {
        Self::new_with_line(src, 1)
    }

    pub fn new_with_line(src: &str, start_line: usize) -> Parser {
        Parser {
            s: src.chars().collect(),
            pos: 0,
            pending: vec![],
            warnings: vec![],
            line_memo: (0, start_line),
            start_line,
            extglob_memo: (0, false),
            in_cond: false,
            depth: 0,
            aliases: None,
            active_aliases: vec![],
            eof_is_incomplete: false,
            trailing_cont: false,
        }
    }

    pub fn set_aliases(&mut self, map: Option<rustc_hash::FxHashMap<String, String>>) {
        self.aliases = map;
    }

    pub fn set_eof_is_incomplete(&mut self, v: bool) {
        self.eof_is_incomplete = v;
    }

    pub fn take_warnings(&mut self) -> Vec<(usize, String)> {
        std::mem::take(&mut self.warnings)
    }

    fn pop_finished_aliases(&mut self) -> bool {
        let mut had_trailing_blank = false;
        while let Some((_, end, tb)) = self.active_aliases.last() {
            if self.pos >= *end {
                let tb = *tb;
                self.active_aliases.pop();
                if tb {
                    had_trailing_blank = true;
                }
            } else {
                break;
            }
        }
        had_trailing_blank
    }

    fn try_expand_alias_once(&mut self) -> bool {
        if self.aliases.is_none() {
            return false;
        }
        self.skip_blanks();
        let _ = self.pop_finished_aliases();
        let start = self.pos;
        let mut i = start;
        while i < self.s.len() {
            let c = self.s[i];
            if is_meta(c) || matches!(c, '\'' | '"' | '\\' | '$' | '`' | '=' | '/') {
                break;
            }
            i += 1;
        }
        if i == start || (i < self.s.len() && !is_meta(self.s[i])) {
            return false;
        }
        let word: String = self.s[start..i].iter().collect();
        if self.active_aliases.len() >= 64 || self.active_aliases.iter().any(|(n, _, _)| n == &word) {
            return false;
        }
        let Some(repl) = self.aliases.as_ref().and_then(|m| m.get(&word)).cloned() else {
            return false;
        };
        let repl_chars: Vec<char> = repl.chars().collect();
        let old_len = i - start;
        let new_len = repl_chars.len();
        let delta = new_len as isize - old_len as isize;
        let trailing_blank = repl_chars.last().is_some_and(|c| *c == ' ' || *c == '\t');
        self.s.splice(start..i, repl_chars);
        for (_, end, _) in &mut self.active_aliases {
            if *end >= start {
                *end = (*end as isize + delta).max(0) as usize;
            }
        }
        self.active_aliases.push((word, start + new_len, trailing_blank));
        // Reset line memo if it pointed past the splice site
        if self.line_memo.0 > start {
            self.line_memo = (0, self.start_line);
        }
        true
    }

    fn expand_aliases_at_cmd(&mut self) {
        if self.aliases.is_none() {
            return;
        }
        while self.try_expand_alias_once() {}
    }

    fn flush_pending_eof(&mut self) -> PResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.eof_is_incomplete {
            return Err(ParseError {
                msg: "syntax error: unexpected end of file".into(),
                line: self.line(),
                incomplete: true,
            });
        }
        let pend = std::mem::take(&mut self.pending);
        let warn_line = self.eof_warn_line();
        for h in pend {
            let _ = h.slot.set(Word { parts: vec![] });
            self.warnings.push((
                warn_line,
                format!("warning: here-document at line {} delimited by end-of-file (wanted `{}')", h.line, h.delim),
            ));
        }
        Ok(())
    }

    /// Parse one complete top-level logical line (all `;`/`&`-separated items up to `\n` or EOF),
    /// matching Bash's incremental line-by-line parse-then-execute semantics.
    pub fn parse_next_line(&mut self) -> PResult<Option<Vec<ListItem>>> {
        self.trailing_cont = false;
        self.skip_ws_nl()?;
        if self.pos >= self.s.len() {
            if self.eof_is_incomplete && self.trailing_cont {
                return Err(ParseError {
                    msg: "syntax error: unexpected end of file".into(),
                    line: self.line(),
                    incomplete: true,
                });
            }
            self.flush_pending_eof()?;
            return Ok(None);
        }
        let mut items = vec![];
        loop {
            self.skip_blanks();
            self.expand_aliases_at_cmd();
            self.skip_blanks();
            match self.peek() {
                None => {
                    if self.eof_is_incomplete && (self.trailing_cont || !self.pending.is_empty()) {
                        return Err(ParseError {
                            msg: "syntax error: unexpected end of file".into(),
                            line: self.line(),
                            incomplete: true,
                        });
                    }
                    self.flush_pending_eof()?;
                    break;
                }
                Some('\n') => {
                    self.eat_newline()?;
                    break;
                }
                _ => {}
            }
            if self.at_list_end() {
                return Err(self.unexpected());
            }
            let cmd = self.parse_and_or()?;
            self.skip_blanks();
            let mut background = false;
            match self.peek() {
                Some('&') if self.peek_op_at1() != Some('&') && self.peek_op_at1() != Some('>') => {
                    self.pos += 1;
                    background = true;
                    self.skip_blanks();
                    items.push(ListItem { cmd: Arc::new(cmd), background });
                    if self.peek() == Some('\n') {
                        self.eat_newline()?;
                        break;
                    }
                    if self.pos >= self.s.len() {
                        if self.eof_is_incomplete && (self.trailing_cont || !self.pending.is_empty()) {
                            return Err(ParseError {
                                msg: "syntax error: unexpected end of file".into(),
                                line: self.line(),
                                incomplete: true,
                            });
                        }
                        self.flush_pending_eof()?;
                        break;
                    }
                }
                Some(';') if self.peek_op_at1() != Some(';') && self.peek_op_at1() != Some('&') => {
                    self.pos += 1;
                    self.skip_blanks();
                    items.push(ListItem { cmd: Arc::new(cmd), background });
                    if self.peek() == Some('\n') {
                        self.eat_newline()?;
                        break;
                    }
                    if self.pos >= self.s.len() {
                        if self.eof_is_incomplete && (self.trailing_cont || !self.pending.is_empty()) {
                            return Err(ParseError {
                                msg: "syntax error: unexpected end of file".into(),
                                line: self.line(),
                                incomplete: true,
                            });
                        }
                        self.flush_pending_eof()?;
                        break;
                    }
                }
                Some('\n') => {
                    self.eat_newline()?;
                    items.push(ListItem { cmd: Arc::new(cmd), background });
                    break;
                }
                None => {
                    if self.eof_is_incomplete && (self.trailing_cont || !self.pending.is_empty()) {
                        return Err(ParseError {
                            msg: "syntax error: unexpected end of file".into(),
                            line: self.line(),
                            incomplete: true,
                        });
                    }
                    self.flush_pending_eof()?;
                    items.push(ListItem { cmd: Arc::new(cmd), background });
                    break;
                }
                _ => return Err(self.unexpected()),
            }
        }
        if items.is_empty() {
            self.parse_next_line()
        } else {
            Ok(Some(items))
        }
    }

    fn enter_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        if self.depth >= MAX_PARSE_DEPTH {
            return self.err("syntax nested too deeply");
        }
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        r
    }

    /// bash reads a script line by line, so `shopt -s extglob` only affects the lines after it.
    fn extglob_ok(&mut self) -> bool {
        if self.in_cond || EXTGLOB.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let mut ls = self.pos.min(self.s.len());
        while ls > 0 && self.s[ls - 1] != '\n' {
            ls -= 1;
        }
        let (mut prev_ls, mut state) = self.extglob_memo;
        if ls < prev_ls {
            prev_ls = 0;
            state = false;
        }
        if ls > prev_ls {
            const PAT_ON: [char; 16] = ['s', 'h', 'o', 'p', 't', ' ', '-', 's', ' ', 'e', 'x', 't', 'g', 'l', 'o', 'b'];
            const PAT_OFF: [char; 16] = ['s', 'h', 'o', 'p', 't', ' ', '-', 'u', ' ', 'e', 'x', 't', 'g', 'l', 'o', 'b'];
            let slice = &self.s[prev_ls..ls];
            if slice.len() >= 16 {
                let end = slice.len() - 16;
                let mut i = 0;
                while i <= end {
                    if slice[i] == 's' && slice[i + 1] == 'h' {
                        let w = &slice[i..i + 16];
                        if w == PAT_ON {
                            state = true;
                            i += 16;
                            continue;
                        } else if w == PAT_OFF {
                            state = false;
                            i += 16;
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            self.extglob_memo = (ls, state);
        }
        state
    }

    fn line(&mut self) -> usize {
        let (mp, ml) = self.line_memo;
        let (start, mut line) = if self.pos >= mp { (mp, ml) } else { (0, self.start_line) };
        for i in start..self.pos.min(self.s.len()) {
            if self.s[i] == '\n' {
                line += 1;
            }
        }
        self.line_memo = (self.pos, line);
        line
    }

    fn eof_warn_line(&mut self) -> usize {
        let mut ln = self.line();
        if self.pos > 0 && self.s.get(self.pos - 1) == Some(&'\n') && ln > 1 {
            ln -= 1;
        }
        ln
    }

    fn err<T>(&mut self, msg: &str) -> PResult<T> {
        let line = self.line();
        Err(ParseError { msg: msg.to_string(), line, incomplete: self.pos >= self.s.len() })
    }

    fn unexpected(&mut self) -> ParseError {
        let line = self.line();
        if self.pos >= self.s.len() {
            return ParseError { msg: "syntax error: unexpected end of file".into(), line, incomplete: true };
        }
        let mut tok = String::new();
        let mut i = self.pos;
        while i < self.s.len() && !matches!(self.s[i], ' ' | '\t' | '\r' | '\n') {
            tok.push(self.s[i]);
            i += 1;
            if tok.len() >= 2 && is_meta(tok.chars().next().unwrap()) {
                break;
            }
        }
        if tok.is_empty() {
            tok = "newline".into();
        }
        ParseError { msg: format!("syntax error near unexpected token `{}'", tok), line, incomplete: false }
    }

    fn peek(&self) -> Option<char> {
        self.s.get(self.pos).copied()
    }
    fn peek_at(&self, n: usize) -> Option<char> {
        self.s.get(self.pos + n).copied()
    }
    fn starts_with(&self, t: &str) -> bool {
        let mut i = self.pos;
        for c in t.chars() {
            if self.s.get(i) != Some(&c) {
                return false;
            }
            i += 1;
        }
        true
    }
    /// Skip `\<newline>` (and `\<CR><LF>`) line continuations starting at `i` (POSIX allows
    /// line continuations even inside multi-character operators like `&\n&` or `|\n|`).
    #[inline]
    fn skip_cont_at(&self, mut i: usize) -> usize {
        while i < self.s.len() && self.s[i] == '\\' {
            if self.s.get(i + 1) == Some(&'\n') {
                i += 2;
            } else if self.s.get(i + 1) == Some(&'\r') && self.s.get(i + 2) == Some(&'\n') {
                i += 3;
            } else {
                break;
            }
        }
        i
    }
    #[inline]
    fn peek_op_at1(&self) -> Option<char> {
        self.s.get(self.skip_cont_at(self.pos + 1)).copied()
    }
    #[inline]
    fn match_op(&self, op: &str) -> Option<usize> {
        let mut i = self.pos;
        for want in op.chars() {
            if i > self.pos {
                i = self.skip_cont_at(i);
            }
            if self.s.get(i) != Some(&want) {
                return None;
            }
            i += 1;
        }
        Some(i)
    }

    /// Skip spaces, tabs, line continuations and comments (not newlines).
    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(' ') | Some('\t') | Some('\r') => self.pos += 1,
                Some('\\') if self.peek_at(1) == Some('\n') => {
                    self.pos += 2;
                    if self.pos >= self.s.len() {
                        self.trailing_cont = true;
                    }
                }
                Some('\\') if self.peek_at(1) == Some('\r') && self.peek_at(2) == Some('\n') => {
                    self.pos += 3;
                    if self.pos >= self.s.len() {
                        self.trailing_cont = true;
                    }
                }
                Some('#') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// Consume one newline and read any pending here-doc bodies.
    fn eat_newline(&mut self) -> PResult<()> {
        debug_assert_eq!(self.peek(), Some('\n'));
        let crlf = self.pos > 0 && self.s[self.pos - 1] == '\r';
        self.pos += 1;
        if !self.pending.is_empty() {
            self.read_heredocs(crlf)?;
        }
        Ok(())
    }

    fn skip_ws_nl(&mut self) -> PResult<()> {
        loop {
            self.skip_blanks();
            if self.peek() == Some('\n') {
                self.eat_newline()?;
            } else {
                return Ok(());
            }
        }
    }

    fn read_heredocs(&mut self, crlf: bool) -> PResult<()> {
        let pend = std::mem::take(&mut self.pending);
        for h in pend {
            let mut body = String::new();
            let mut found = false;
            let mut continued = false;
            while self.pos < self.s.len() {
                let start = self.pos;
                while self.pos < self.s.len() && self.s[self.pos] != '\n' {
                    self.pos += 1;
                }
                let mut line: String = self.s[start..self.pos].iter().collect();
                let had_nl = self.pos < self.s.len();
                if had_nl {
                    self.pos += 1;
                }
                if h.strip_tabs && !continued {
                    line = line.trim_start_matches('\t').to_string();
                }
                let cmp = line.strip_suffix('\r').unwrap_or(&line);
                if !continued && cmp == h.delim {
                    found = true;
                    break;
                }
                if !h.quoted {
                    let bs = cmp.bytes().rev().take_while(|&b| b == b'\\').count();
                    continued = bs % 2 == 1;
                }
                body.push_str(if crlf { cmp } else { &line });
                body.push('\n');
            }
            if !found {
                if self.eof_is_incomplete {
                    return Err(ParseError {
                        msg: "syntax error: unexpected end of file".into(),
                        line: self.line(),
                        incomplete: true,
                    });
                }
                let warn_line = self.eof_warn_line();
                self.warnings.push((
                    warn_line,
                    format!("warning: here-document at line {} delimited by end-of-file (wanted `{}')", h.line, h.delim),
                ));
            }
            let w = if h.quoted {
                Word { parts: vec![WordPart::SQ(body)] }
            } else {
                let mut sub = Parser::new(&body);
                let parts = sub.parse_parts(Mode::Heredoc, &|_| false)?;
                Word { parts }
            };
            let _ = h.slot.set(w);
        }
        Ok(())
    }

    /// Skip any `\<newline>` (or `\<cr><lf>`) line continuations at `self.pos`.
    #[inline]
    fn skip_bsnl(&mut self) {
        while self.pos + 1 < self.s.len() && self.s[self.pos] == '\\' {
            if self.s[self.pos + 1] == '\n' {
                self.pos += 2;
            } else if self.s[self.pos + 1] == '\r' && self.s.get(self.pos + 2) == Some(&'\n') {
                self.pos += 3;
            } else {
                break;
            }
        }
    }

    /// If the next token is the reserved word `kw` (honoring `\<newline>` continuations and
    /// followed by a delimiter), returns the index immediately after it.
    fn keyword_end(&self, kw: &str) -> Option<usize> {
        // Fast path: contiguous keyword with no backslash continuation.
        if self.starts_with(kw) {
            let end = self.pos + kw.len();
            match self.s.get(end) {
                None => return Some(end),
                Some(&c) if is_meta(c) => return Some(end),
                Some(&'\\') if matches!(self.s.get(end + 1), Some('\n') | Some('\r')) => {}
                _ => return None,
            }
        }
        let mut p = self.pos;
        for kc in kw.chars() {
            while p + 1 < self.s.len() && self.s[p] == '\\' {
                if self.s[p + 1] == '\n' {
                    p += 2;
                } else if self.s[p + 1] == '\r' && self.s.get(p + 2) == Some(&'\n') {
                    p += 3;
                } else {
                    break;
                }
            }
            if self.s.get(p) != Some(&kc) {
                return None;
            }
            p += 1;
        }
        while p + 1 < self.s.len() && self.s[p] == '\\' {
            if self.s[p + 1] == '\n' {
                p += 2;
            } else if self.s[p + 1] == '\r' && self.s.get(p + 2) == Some(&'\n') {
                p += 3;
            } else {
                break;
            }
        }
        match self.s.get(p) {
            None => Some(p),
            Some(&c) if is_meta(c) => Some(p),
            _ => None,
        }
    }

    /// Is the next token the reserved word `kw` (followed by a delimiter)?
    fn at_keyword(&self, kw: &str) -> bool {
        self.keyword_end(kw).is_some()
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if let Some(end) = self.keyword_end(kw) {
            self.pos = end;
            true
        } else {
            false
        }
    }

    fn at_any_keyword(&self, kws: &[&str]) -> bool {
        kws.iter().any(|k| self.at_keyword(k))
    }

    fn expect_keyword(&mut self, kw: &str) -> PResult<()> {
        self.skip_ws_nl()?;
        if self.eat_keyword(kw) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    // ---------------------------------------------------------------- lists

    /// Parse a command list until `stop` says we are at a terminator (not consumed).
    pub fn parse_list(&mut self, stop: &dyn Fn(&Parser) -> bool) -> PResult<Program> {
        let mut items = vec![];
        loop {
            self.skip_ws_nl()?;
            self.expand_aliases_at_cmd();
            self.skip_ws_nl()?;
            if self.pos >= self.s.len() || stop(self) || self.at_list_end() {
                break;
            }
            let cmd = self.parse_and_or()?;
            self.skip_blanks();
            let mut background = false;
            match self.peek() {
                Some('&') if self.peek_op_at1() != Some('&') && self.peek_op_at1() != Some('>') => {
                    self.pos += 1;
                    background = true;
                    self.skip_blanks();
                }
                Some(';') if self.peek_op_at1() != Some(';') && self.peek_op_at1() != Some('&') => {
                    self.pos += 1;
                    self.skip_blanks();
                }
                Some('\n') => {
                    self.eat_newline()?;
                }
                None => {}
                _ => {
                    items.push(ListItem { cmd: Arc::new(cmd), background });
                    if stop(self) || self.at_list_end() {
                        break;
                    }
                    return Err(self.unexpected());
                }
            }
            items.push(ListItem { cmd: Arc::new(cmd), background });
        }
        Ok(Program { items })
    }

    fn at_list_end(&self) -> bool {
        match self.peek() {
            Some(')') => true,
            Some(';') if self.peek_op_at1() == Some(';') || self.peek_op_at1() == Some('&') => true,
            _ => self.at_any_keyword(&["then", "elif", "else", "fi", "do", "done", "esac", "}"]),
        }
    }

    fn parse_and_or(&mut self) -> PResult<AndOr> {
        let first = self.parse_pipeline()?;
        let mut rest = vec![];
        loop {
            self.skip_blanks();
            let (op, end) = if let Some(end) = self.match_op("&&") {
                (AndOrOp::And, end)
            } else if let Some(end) = self.match_op("||") {
                (AndOrOp::Or, end)
            } else {
                break;
            };
            self.pos = end;
            self.skip_ws_nl()?;
            self.expand_aliases_at_cmd();
            rest.push((op, self.parse_pipeline()?));
        }
        Ok(AndOr { first, rest })
    }

    fn parse_pipeline(&mut self) -> PResult<Pipeline> {
        self.skip_blanks();
        self.expand_aliases_at_cmd();
        let mut negate = false;
        let mut time = None;
        loop {
            if self.eat_keyword("time") {
                self.skip_blanks();
                let mut posix = false;
                if self.starts_with("-p")
                    && self
                        .peek_at(2)
                        .is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | ';' | '&' | '#' | '}'))
                {
                    self.pos += 2;
                    posix = true;
                }
                time = Some(posix || time == Some(true));
                self.skip_blanks();
                self.expand_aliases_at_cmd();
                continue;
            }
            if self.eat_keyword("!") {
                negate = !negate;
                self.skip_blanks();
                self.expand_aliases_at_cmd();
                continue;
            }
            break;
        }
        if time.is_some() {
            let bare_time = match self.peek() {
                None | Some('\n') | Some('#') | Some(';') => true,
                Some('&') => self.peek_op_at1() != Some('&'),
                Some('}') => self.at_keyword("}"),
                _ => false,
            };
            if bare_time {
                return Ok(Pipeline { negate, cmds: vec![], time });
            }
        }
        let mut cmds = vec![Arc::new(self.parse_command()?)];
        loop {
            self.skip_blanks();
            if self.peek() == Some('|') && self.peek_op_at1() != Some('|') {
                let both = if let Some(end) = self.match_op("|&") {
                    self.pos = end;
                    true
                } else {
                    self.pos += 1;
                    false
                };
                if both {
                    // |& == 2>&1 |
                    let last = Arc::get_mut(cmds.last_mut().unwrap()).unwrap();
                    let r = Redir { fd: Some(2), fd_var: None, op: RedirOp::DupOut, target: Word::lit("1"), heredoc: None };
                    match last {
                        Command::Simple(sc) => sc.redirs.push(r),
                        Command::Compound(_, rs) => rs.push(r),
                        _ => {}
                    }
                }
                self.skip_ws_nl()?;
                self.expand_aliases_at_cmd();
                cmds.push(Arc::new(self.parse_command()?));
            } else {
                break;
            }
        }
        Ok(Pipeline { negate, cmds, time })
    }

    // ------------------------------------------------------------- commands

    fn parse_command(&mut self) -> PResult<Command> {
        self.enter_depth(|p| p.parse_command_inner())
    }

    fn parse_command_inner(&mut self) -> PResult<Command> {
        self.skip_blanks();
        let c = match self.peek() {
            None => return Err(self.unexpected()),
            Some(c) => c,
        };
        if c == '(' {
            if self.peek_at(1) == Some('(') {
                if let Some(cmd) = self.try_arith_command()? {
                    return self.finish_compound(cmd);
                }
            }
            self.pos += 1;
            let body = self.parse_list(&|p| p.peek() == Some(')'))?;
            if body.items.is_empty() {
                return Err(self.unexpected());
            }
            self.skip_ws_nl()?;
            if self.peek() != Some(')') {
                return Err(self.unexpected());
            }
            self.pos += 1;
            return self.finish_compound(Compound::Subshell(body));
        }
        if self.eat_keyword("{") {
            let body = self.parse_list(&|p| p.at_keyword("}"))?;
            if body.items.is_empty() {
                return Err(self.unexpected());
            }
            self.expect_keyword("}")?;
            return self.finish_compound(Compound::Brace(body));
        }
        if self.eat_keyword("if") {
            return self.parse_if();
        }
        if self.eat_keyword("while") {
            let cond = self.parse_list(&|p| p.at_keyword("do"))?;
            if cond.items.is_empty() {
                return Err(self.unexpected());
            }
            let body = self.parse_do_group()?;
            return self.finish_compound(Compound::While(cond, body, false));
        }
        if self.eat_keyword("until") {
            let cond = self.parse_list(&|p| p.at_keyword("do"))?;
            if cond.items.is_empty() {
                return Err(self.unexpected());
            }
            let body = self.parse_do_group()?;
            return self.finish_compound(Compound::While(cond, body, true));
        }
        if self.eat_keyword("for") {
            return self.parse_for();
        }
        if self.at_keyword("select") {
            return self.err("select: interactive select loop is not supported");
        }
        if self.eat_keyword("case") {
            return self.parse_case();
        }
        if self.eat_keyword("[[") {
            let line = self.line();
            let e = self.parse_cond_or()?;
            self.skip_blanks();
            if !self.eat_keyword("]]") {
                return Err(self.unexpected());
            }
            return self.finish_compound(Compound::Cond(e, line));
        }
        if self.eat_keyword("function") {
            self.skip_blanks();
            let w = self.read_word(false)?;
            let name = match w.and_then(|w| w.as_plain()) {
                Some(n) => n,
                None => return Err(self.unexpected()),
            };
            self.skip_blanks();
            if self.starts_with("()") {
                self.pos += 2;
            } else if self.peek() == Some('(') {
                self.pos += 1;
                self.skip_blanks();
                if self.peek() != Some(')') {
                    return Err(self.unexpected());
                }
                self.pos += 1;
            }
            self.skip_ws_nl()?;
            let body_start = self.pos;
            let body = self.parse_command()?;
            let body_src: String = self.s[body_start..self.pos].iter().collect();
            return Ok(Command::FuncDef(name, Arc::new(body), Arc::from(body_src.trim())));
        }
        if self.at_any_keyword(&["then", "elif", "else", "fi", "do", "done", "esac", "}"]) {
            return Err(self.unexpected());
        }
        if matches!(c, ')' | ';' | '|' | '&') && !self.at_redir_start() {
            return Err(self.unexpected());
        }
        self.parse_simple()
    }

    fn finish_compound(&mut self, c: Compound) -> PResult<Command> {
        let mut redirs = vec![];
        loop {
            self.skip_blanks();
            if self.at_redir_start() {
                redirs.push(self.parse_redir()?);
            } else {
                break;
            }
        }
        Ok(Command::Compound(c, redirs))
    }

    fn parse_do_group(&mut self) -> PResult<Program> {
        self.skip_ws_nl()?;
        if self.eat_keyword("{") {
            let body = self.parse_list(&|p| p.at_keyword("}"))?;
            if body.items.is_empty() {
                return Err(self.unexpected());
            }
            self.expect_keyword("}")?;
            return Ok(body);
        }
        self.expect_keyword("do")?;
        let body = self.parse_list(&|p| p.at_keyword("done"))?;
        if body.items.is_empty() {
            return Err(self.unexpected());
        }
        self.expect_keyword("done")?;
        Ok(body)
    }

    fn parse_if(&mut self) -> PResult<Command> {
        let mut arms = vec![];
        let mut els = None;
        let cond = self.parse_list(&|p| p.at_keyword("then"))?;
        if cond.items.is_empty() {
            return Err(self.unexpected());
        }
        self.expect_keyword("then")?;
        let body = self.parse_list(&|p| p.at_any_keyword(&["elif", "else", "fi"]))?;
        if body.items.is_empty() {
            return Err(self.unexpected());
        }
        arms.push((cond, body));
        loop {
            self.skip_ws_nl()?;
            if self.eat_keyword("elif") {
                let cond = self.parse_list(&|p| p.at_keyword("then"))?;
                if cond.items.is_empty() {
                    return Err(self.unexpected());
                }
                self.expect_keyword("then")?;
                let body = self.parse_list(&|p| p.at_any_keyword(&["elif", "else", "fi"]))?;
                if body.items.is_empty() {
                    return Err(self.unexpected());
                }
                arms.push((cond, body));
            } else if self.eat_keyword("else") {
                let eb = self.parse_list(&|p| p.at_keyword("fi"))?;
                if eb.items.is_empty() {
                    return Err(self.unexpected());
                }
                els = Some(eb);
                self.expect_keyword("fi")?;
                break;
            } else {
                self.expect_keyword("fi")?;
                break;
            }
        }
        self.finish_compound(Compound::If(arms, els))
    }

    fn parse_for(&mut self) -> PResult<Command> {
        let for_line = self.line();
        self.skip_blanks();
        if self.starts_with("((") {
            self.pos += 2;
            let mut exprs = vec![];
            for i in 0..3 {
                if i < 2 {
                    let parts = self.parse_parts(Mode::Arith, &|p: &Parser| p.peek() == Some(';'))?;
                    exprs.push(Word { parts });
                    if self.peek() != Some(';') {
                        return Err(self.unexpected());
                    }
                    self.pos += 1;
                } else {
                    match self.parse_arith_until_close_inner(true, None)? {
                        Some(w) => exprs.push(w),
                        None => return Err(self.unexpected()),
                    }
                }
            }
            self.skip_blanks();
            if self.peek() == Some(';') {
                self.pos += 1;
            }
            let body = self.parse_do_group()?;
            let mut it = exprs.into_iter();
            let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            return self.finish_compound(Compound::ArithFor(a, b, c, body, for_line));
        }
        let name = match self.read_word(false)?.and_then(|w| w.as_plain()) {
            Some(n) if !n.is_empty() => n,
            _ => return Err(self.unexpected()),
        };
        self.skip_blanks();
        let mut items = None;
        // optional newlines before `in`
        let save = self.pos;
        self.skip_ws_nl()?;
        if self.eat_keyword("in") {
            let mut ws = vec![];
            loop {
                self.skip_blanks();
                match self.peek() {
                    Some(';') => {
                        self.pos += 1;
                        break;
                    }
                    Some('\n') => {
                        self.eat_newline()?;
                        break;
                    }
                    None => break,
                    _ => match self.read_word(false)? {
                        Some(w) => ws.push(w),
                        None => return Err(self.unexpected()),
                    },
                }
            }
            items = Some(ws);
        } else {
            self.pos = save;
            self.skip_blanks();
            if self.peek() == Some(';') {
                self.pos += 1;
            }
        }
        let body = self.parse_do_group()?;
        self.finish_compound(Compound::For(name, items, body))
    }

    fn parse_case(&mut self) -> PResult<Command> {
        self.skip_blanks();
        let word = match self.read_word(false)? {
            Some(w) => w,
            None => return Err(self.unexpected()),
        };
        self.expect_keyword("in")?;
        let mut arms = vec![];
        loop {
            self.skip_ws_nl()?;
            if self.eat_keyword("esac") {
                break;
            }
            if self.peek() == Some('(') {
                self.pos += 1;
            }
            let mut pats = vec![];
            loop {
                self.skip_blanks();
                match self.read_word(false)? {
                    Some(w) => pats.push(w),
                    None => return Err(self.unexpected()),
                }
                self.skip_blanks();
                match self.peek() {
                    Some('|') => self.pos += 1,
                    Some(')') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return Err(self.unexpected()),
                }
            }
            let body = self.parse_list(&|p| p.at_keyword("esac"))?;
            self.skip_ws_nl()?;
            let term = if let Some(end) = self.match_op(";;&") {
                self.pos = end;
                CaseTerm::Continue
            } else if let Some(end) = self.match_op(";;") {
                self.pos = end;
                CaseTerm::Break
            } else if let Some(end) = self.match_op(";&") {
                self.pos = end;
                CaseTerm::Fallthrough
            } else if self.at_keyword("esac") {
                CaseTerm::Break
            } else {
                return Err(self.unexpected());
            };
            arms.push((pats, body, term));
        }
        self.finish_compound(Compound::Case(word, arms))
    }

    fn try_arith_command(&mut self) -> PResult<Option<Compound>> {
        let save = self.pos;
        let line = self.line();
        self.pos += 2;
        match self.parse_arith_until_close(None)? {
            Some(word) => Ok(Some(Compound::Arith(word, line))),
            None => {
                self.pos = save;
                Ok(None)
            }
        }
    }

    // ------------------------------------------------------------ [[ ]]

    fn cond_skip(&mut self) -> PResult<()> {
        self.skip_ws_nl()
    }

    fn parse_cond_or(&mut self) -> PResult<CondExpr> {
        let mut l = self.parse_cond_and()?;
        loop {
            self.cond_skip()?;
            if self.starts_with("||") {
                self.pos += 2;
                let r = self.parse_cond_and()?;
                l = CondExpr::Or(Box::new(l), Box::new(r));
            } else {
                return Ok(l);
            }
        }
    }

    fn parse_cond_and(&mut self) -> PResult<CondExpr> {
        let mut l = self.parse_cond_not()?;
        loop {
            self.cond_skip()?;
            if self.starts_with("&&") {
                self.pos += 2;
                let r = self.parse_cond_not()?;
                l = CondExpr::And(Box::new(l), Box::new(r));
            } else {
                return Ok(l);
            }
        }
    }

    fn parse_cond_not(&mut self) -> PResult<CondExpr> {
        self.enter_depth(|p| p.parse_cond_not_inner())
    }

    fn parse_cond_not_inner(&mut self) -> PResult<CondExpr> {
        self.cond_skip()?;
        if self.peek() == Some('!') && matches!(self.peek_at(1), Some(' ') | Some('\t') | Some('(')) {
            self.pos += 1;
            let e = self.parse_cond_not()?;
            return Ok(CondExpr::Not(Box::new(e)));
        }
        if self.peek() == Some('(') {
            self.pos += 1;
            let e = self.parse_cond_or()?;
            self.cond_skip()?;
            if self.peek() != Some(')') {
                return Err(self.unexpected());
            }
            self.pos += 1;
            return Ok(e);
        }
        self.parse_cond_primary()
    }

    fn cond_word(&mut self) -> PResult<Word> {
        self.cond_skip()?;
        match self.read_word(true)? {
            Some(w) => Ok(w),
            None => Err(self.unexpected()),
        }
    }

    fn parse_cond_primary(&mut self) -> PResult<CondExpr> {
        let w1 = self.cond_word()?;
        if let Some(op) = w1.as_plain() {
            if op.len() == 2 && op.starts_with('-') && "abcdefghknoprstuvwxzGLNOSR".contains(&op[1..]) {
                // unary operator, unless followed by a binary operator / end
                let save = self.pos;
                self.skip_blanks();
                let at_end = self.starts_with("]]") || self.starts_with("&&") || self.starts_with("||") || self.peek() == Some(')');
                if !at_end {
                    let arg = self.cond_word()?;
                    return Ok(CondExpr::Unary(op, arg));
                }
                self.pos = save;
            }
        }
        self.skip_blanks();
        // binary operator?
        let ops = ["==", "!=", "=~", "=", "<", ">", "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef"];
        for op in ops {
            if self.starts_with(op) {
                let after = self.peek_at(op.chars().count());
                if matches!(after, Some(' ') | Some('\t') | Some('\r') | Some('\n')) {
                    self.pos += op.chars().count();
                    self.skip_blanks();
                    let rhs = if op == "=~" {
                        self.read_regex_word()?
                    } else {
                        self.cond_word()?
                    };
                    return Ok(CondExpr::Binary(op.to_string(), w1, rhs));
                }
            }
        }
        Ok(CondExpr::Word(w1))
    }

    /// RHS of `=~`: unquoted ( ) | are part of the regex.
    fn read_regex_word(&mut self) -> PResult<Word> {
        let mut parts: Vec<WordPart> = vec![];
        let mut depth = 0i32;
        loop {
            let c = match self.peek() {
                None => break,
                Some(c) => c,
            };
            if (c == ' ' || c == '\t' || c == '\r' || c == '\n') && depth == 0 {
                break;
            }
            if c == ')' && depth == 0 {
                break;
            }
            if (self.starts_with("&&") || self.starts_with("||")) && depth == 0 {
                break;
            }
            if c == '(' {
                depth += 1;
            }
            if c == ')' {
                depth -= 1;
            }
            if matches!(c, '(' | ')' | '|' | '<' | '>' | '&' | ';' | ' ' | '\t') {
                push_lit(&mut parts, c);
                self.pos += 1;
                continue;
            }
            let sub = self.parse_parts(Mode::Normal, &|p: &Parser| {
                matches!(p.peek(), Some('(') | Some(')') | Some('|') | Some('<') | Some('>') | Some('&') | Some(';') | Some(' ') | Some('\t') | Some('\r') | Some('\n'))
            })?;
            if sub.is_empty() {
                break;
            }
            for p in sub {
                match (parts.last_mut(), p) {
                    (Some(WordPart::Lit(a)), WordPart::Lit(b)) => a.push_str(&b),
                    (_, p) => parts.push(p),
                }
            }
        }
        Ok(Word { parts })
    }

    // ------------------------------------------------------- simple commands

    fn redir_var_end(&self) -> Option<usize> {
        if self.peek() != Some('{') {
            return None;
        }
        let mut i = self.pos + 1;
        if !self.s.get(i).is_some_and(|c| *c == '_' || c.is_ascii_alphabetic()) {
            return None;
        }
        i += 1;
        while self.s.get(i).is_some_and(|c| *c == '_' || c.is_ascii_alphanumeric()) {
            i += 1;
        }
        if self.s.get(i) == Some(&'[') {
            i += 1;
            let sub_start = i;
            let mut depth = 1usize;
            while i < self.s.len() && depth > 0 {
                match self.s[i] {
                    '\\' => i += 2,
                    '[' => { depth += 1; i += 1; }
                    ']' => { depth -= 1; i += 1; }
                    '\n' => return None,
                    _ => i += 1,
                }
            }
            if depth != 0 || i <= sub_start + 1 {
                return None;
            }
        }
        if self.s.get(i) == Some(&'}')
            && matches!(self.s.get(i + 1), Some('<') | Some('>'))
            && self.s.get(i + 2) != Some(&'(')
        {
            Some(i)
        } else {
            None
        }
    }

    fn at_redir_start(&self) -> bool {
        if self.starts_with("<(") || self.starts_with(">(") {
            return false;
        }
        if self.redir_var_end().is_some() {
            return true;
        }
        let mut i = self.pos;
        while i < self.s.len() && self.s[i].is_ascii_digit() {
            i += 1;
        }
        match self.s.get(i) {
            Some('<') | Some('>') => true,
            Some('&') if i == self.pos => self.peek_op_at1() == Some('>'),
            _ => false,
        }
    }

    fn parse_redir(&mut self) -> PResult<Redir> {
        let mut fd = None;
        let mut fd_var = None;
        if let Some(end) = self.redir_var_end() {
            fd_var = Some(self.s[self.pos + 1..end].iter().collect());
            self.pos = end + 1;
        } else {
            let start = self.pos;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos > start {
                let n: String = self.s[start..self.pos].iter().collect();
                fd = n.parse().ok();
            }
        }
        let ops: &[(&str, RedirOp)] = &[
            ("&>>", RedirOp::AndAppend),
            ("&>", RedirOp::AndOut),
            ("<<<", RedirOp::HereString),
            ("<<-", RedirOp::HereDoc),
            ("<<", RedirOp::HereDoc),
            ("<>", RedirOp::InOut),
            ("<&", RedirOp::DupIn),
            ("<", RedirOp::In),
            (">>", RedirOp::Append),
            (">|", RedirOp::Clobber),
            (">&", RedirOp::DupOut),
            (">", RedirOp::Out),
        ];
        for (t, op) in ops {
            if let Some(end) = self.match_op(t) {
                let strip = *t == "<<-";
                self.pos = end;
                self.skip_blanks();
                let target = match self.read_word(false)? {
                    Some(w) => w,
                    None => return Err(self.unexpected()),
                };
                if *op == RedirOp::HereDoc {
                    let quoted = target.parts.iter().any(|p| !matches!(p, WordPart::Lit(_)));
                    let delim = word_raw_text(&target.parts);
                    let slot = Arc::new(OnceLock::new());
                    let line = self.line();
                    self.pending.push(PendingHeredoc { delim, strip_tabs: strip, quoted, line, slot: slot.clone() });
                    return Ok(Redir { fd, fd_var, op: op.clone(), target, heredoc: Some(slot) });
                }
                return Ok(Redir { fd, fd_var, op: op.clone(), target, heredoc: None });
            }
        }
        Err(self.unexpected())
    }

    fn parse_simple(&mut self) -> PResult<Command> {
        let line = self.line();
        let mut sc = SimpleCmd { assigns: vec![], words: vec![], redirs: vec![], line, decl_assigns: vec![] };
        let mut decl = false;
        loop {
            self.skip_blanks();
            let c = match self.peek() {
                None => break,
                Some(c) => c,
            };
            if self.at_redir_start() {
                sc.redirs.push(self.parse_redir()?);
                continue;
            }
            if is_meta(c) && !(self.starts_with("<(") || self.starts_with(">(")) {
                if c == '(' && sc.words.len() == 1 && sc.assigns.is_empty() {
                    // function definition: name ( )
                    let save = self.pos;
                    self.pos += 1;
                    self.skip_blanks();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        let name = match sc.words[0].as_plain() {
                            Some(n) if n != "in" => n,
                            Some(n) => return self.err(&format!("syntax error near unexpected token `{}'", n)),
                            None => return Err(self.unexpected()),
                        };
                        self.skip_ws_nl()?;
                        let body_start = self.pos;
                        let body = self.parse_command()?;
                        let body_src: String = self.s[body_start..self.pos].iter().collect();
                        return Ok(Command::FuncDef(name, Arc::new(body), Arc::from(body_src.trim())));
                    }
                    self.pos = save;
                    return Err(self.unexpected());
                }
                break;
            }
            if sc.words.is_empty() {
                if let Some(a) = self.try_assignment()? {
                    sc.assigns.push(a);
                    continue;
                }
                if self.try_expand_alias_once() {
                    self.expand_aliases_at_cmd();
                    continue;
                }
            } else {
                if self.pop_finished_aliases() {
                    self.expand_aliases_at_cmd();
                    continue;
                }
                if decl {
                    if let Some(a) = self.try_assignment()? {
                        sc.words.push(Word::lit(&a.name));
                        sc.decl_assigns.push((sc.words.len() - 1, a));
                        continue;
                    }
                }
            }
            match self.read_word(false)? {
                Some(w) => {
                    if sc.words.is_empty() {
                        if let Some(n) = w.as_plain() {
                            decl = matches!(n.as_str(), "local" | "declare" | "typeset" | "export" | "readonly");
                        }
                    }
                    sc.words.push(w)
                }
                None => break,
            }
        }
        if sc.words.is_empty() && sc.assigns.is_empty() && sc.redirs.is_empty() {
            return Err(self.unexpected());
        }
        Ok(Command::Simple(sc))
    }

    fn try_assignment(&mut self) -> PResult<Option<Assign>> {
        // NAME= / NAME+= / NAME[sub]=
        let start = self.pos;
        let mut i = self.pos;
        while i < self.s.len() && (self.s[i] == '_' || self.s[i].is_ascii_alphanumeric()) {
            i += 1;
        }
        if i == start || self.s[start].is_ascii_digit() {
            return Ok(None);
        }
        let name: String = self.s[start..i].iter().collect();
        let mut index = None;
        self.pos = i;
        if self.peek() == Some('[') {
            self.pos += 1;
            // quotes work in a subscript (h['a]b']=1, h["$k"]=1), as in bash
            let parts = self.parse_parts(Mode::Param, &|p: &Parser| p.peek() == Some(']'))?;
            if self.peek() != Some(']') {
                self.pos = start;
                return Ok(None);
            }
            self.pos += 1;
            index = Some(Word { parts });
        }
        let append = if self.starts_with("+=") {
            self.pos += 2;
            true
        } else if self.peek() == Some('=') {
            self.pos += 1;
            false
        } else {
            self.pos = start;
            return Ok(None);
        };
        if self.peek() == Some('(') && index.is_none() {
            self.pos += 1;
            let mut ws = vec![];
            loop {
                self.skip_ws_nl()?;
                match self.peek() {
                    Some(')') => {
                        self.pos += 1;
                        break;
                    }
                    None => return Err(self.unexpected()),
                    Some('[') => {
                        // Keyed compound element `[key]=val` / `[key]+=val` may contain unquoted
                        // spaces inside `[...]` (e.g. `declare -A m=([a b]=1)` or `a=([1 + 2]=x)`).
                        let elem_start = self.pos;
                        self.pos += 1;
                        let key_parts = self.parse_parts(Mode::Param, &|p: &Parser| p.peek() == Some(']'))?;
                        if self.peek() == Some(']') {
                            self.pos += 1;
                            let eq_tok = if self.starts_with("+=") {
                                self.pos += 2;
                                Some("]+=")
                            } else if self.peek() == Some('=') {
                                self.pos += 1;
                                Some("]=")
                            } else {
                                None
                            };
                            if let Some(tok) = eq_tok {
                                let val_parts = self.parse_parts(Mode::Assign, &|p: &Parser| p.peek().map_or(true, is_meta))?;
                                let mut parts = Vec::with_capacity(key_parts.len() + val_parts.len() + 2);
                                parts.push(WordPart::Lit("[".to_string()));
                                parts.extend(key_parts);
                                parts.push(WordPart::Lit(tok.to_string()));
                                parts.extend(val_parts);
                                ws.push(Word { parts });
                                continue;
                            }
                        }
                        self.pos = elem_start;
                        match self.read_word(false)? {
                            Some(w) => ws.push(w),
                            None => return Err(self.unexpected()),
                        }
                    }
                    _ => match self.read_word(false)? {
                        Some(w) => ws.push(w),
                        None => return Err(self.unexpected()),
                    },
                }
            }
            return Ok(Some(Assign { name, index, append, value: AssignValue::Array(ws) }));
        }
        let parts = self.parse_parts(Mode::Assign, &|p: &Parser| p.peek().map_or(true, is_meta))?;
        Ok(Some(Assign { name, index, append, value: AssignValue::Scalar(Word { parts }) }))
    }

    /// Read one shell word. Returns None if no word starts here.
    pub fn read_word(&mut self, in_cond: bool) -> PResult<Option<Word>> {
        let saved_cond = self.in_cond;
        self.in_cond = in_cond;
        let r = self.read_word_inner(in_cond);
        self.in_cond = saved_cond;
        r
    }

    fn read_word_inner(&mut self, in_cond: bool) -> PResult<Option<Word>> {
        let parts = if in_cond {
            let start = self.pos;
            self.parse_parts(Mode::Normal, &|p: &Parser| {
                p.peek().map_or(true, |c| matches!(c, ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')'))
                    || (p.pos == start && p.starts_with("]]") && p.peek_at(2).map_or(true, |c| is_meta(c)))
            })?
        } else {
            self.parse_parts(Mode::Normal, &|p: &Parser| p.peek().map_or(true, is_meta))?
        };
        if parts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Word { parts }))
        }
    }

    // ------------------------------------------------------------ word parts

    fn parse_parts(&mut self, mode: Mode, stop: &dyn Fn(&Parser) -> bool) -> PResult<Vec<WordPart>> {
        self.enter_depth(|p| p.parse_parts_inner(mode, stop))
    }

    fn parse_parts_inner(&mut self, mode: Mode, stop: &dyn Fn(&Parser) -> bool) -> PResult<Vec<WordPart>> {
        let mut parts: Vec<WordPart> = vec![];
        let word_start = self.pos;
        loop {
            if self.pos >= self.s.len() {
                if mode == Mode::DQ {
                    return self.err("unexpected EOF while looking for matching `\"'");
                }
                break;
            }
            if mode == Mode::Normal
                && self.pos == word_start
                && (self.starts_with("<(") || self.starts_with(">("))
            {
                let input = self.s[self.pos] == '<';
                self.pos += 1;
                let prog = self.parse_cmdsub_body()?;
                parts.push(WordPart::ProcSub(Arc::new(prog), input));
                continue;
            }
            if stop(self) {
                break;
            }
            let c = self.s[self.pos];
            if mode == Mode::Normal
                && matches!(c, '?' | '*' | '+' | '@' | '!')
                && self.peek_at(1) == Some('(')
                && self.extglob_ok()
            {
                // extglob group: read it as part of the word, `|` and nested groups included
                push_lit(&mut parts, c);
                push_lit(&mut parts, '(');
                self.pos += 2;
                loop {
                    let inner = self.parse_parts(Mode::Normal, &|p: &Parser| {
                        p.peek().map_or(true, |c| matches!(c, ')' | '|' | '\n'))
                    })?;
                    parts.extend(inner);
                    match self.peek() {
                        Some('|') => {
                            push_lit(&mut parts, '|');
                            self.pos += 1;
                        }
                        Some(')') => {
                            push_lit(&mut parts, ')');
                            self.pos += 1;
                            break;
                        }
                        _ => return self.err("syntax error in extended glob pattern"),
                    }
                }
                continue;
            }
            match c {
                '\\' => {
                    let n = self.peek_at(1);
                    self.pos += 1;
                    match (mode, n) {
                        (_, None) => push_lit(&mut parts, '\\'),
                        (_, Some('\n')) => {
                            self.pos += 1;
                        }
                        (_, Some('\r')) if self.peek_at(1) == Some('\n') => {
                            self.pos += 2;
                        }
                        (Mode::Normal | Mode::Assign | Mode::Param, Some(n)) => {
                            self.pos += 1;
                            push_sq(&mut parts, n);
                        }
                        (Mode::DQ | Mode::ParamDQ, Some(n)) => {
                            if matches!(n, '$' | '`' | '"' | '\\') || (mode == Mode::ParamDQ && n == '}') {
                                self.pos += 1;
                                push_sq(&mut parts, n);
                            } else {
                                push_lit(&mut parts, '\\');
                            }
                        }
                        (Mode::Heredoc, Some(n)) => {
                            if matches!(n, '$' | '`' | '\\') {
                                self.pos += 1;
                                push_sq(&mut parts, n);
                            } else {
                                push_lit(&mut parts, '\\');
                            }
                        }
                        (Mode::Arith, Some(_)) => {
                            // bash's arithmetic lexer has no backslash escapes: keep the
                            // backslash literally (it becomes an invalid operator token);
                            // line continuations above are still removed
                            push_lit(&mut parts, '\\');
                        }
                    }
                }
                '\'' if matches!(mode, Mode::Normal | Mode::Assign | Mode::Param) => {
                    let qline = self.line();
                    self.pos += 1;
                    let start = self.pos;
                    while self.pos < self.s.len() && self.s[self.pos] != '\'' {
                        self.pos += 1;
                    }
                    if self.pos >= self.s.len() {
                        // bash reports the line the quote opened on
                        return Err(ParseError { msg: "unexpected EOF while looking for matching `''".into(), line: qline, incomplete: true });
                    }
                    let t: String = self.s[start..self.pos].iter().collect();
                    self.pos += 1;
                    parts.push(WordPart::SQ(t));
                }
                '\'' if mode == Mode::ParamDQ => {
                    // In Bash, inside `"${var:-'...'}"`, single quotes are preserved literally
                    // AND protect a closing `}` inside them from ending the parameter expansion.
                    let start = self.pos;
                    self.pos += 1;
                    while self.pos < self.s.len() && self.s[self.pos] != '\'' {
                        self.pos += 1;
                    }
                    if self.pos >= self.s.len() {
                        return self.err("bad substitution: no closing `}'");
                    }
                    self.pos += 1;
                    let t: String = self.s[start..self.pos].iter().collect();
                    parts.push(WordPart::SQ(t));
                }
                '"' if mode != Mode::Heredoc && mode != Mode::DQ => {
                    let qline = self.line();
                    self.pos += 1;
                    let inner = match self.parse_parts(Mode::DQ, &|p: &Parser| p.peek() == Some('"')) {
                        Ok(v) => v,
                        Err(mut e) => {
                            // only a DQ-level EOF is blamed on the opening quote's line;
                            // nested unterminated $( reports the EOF line, as in bash
                            if e.msg.contains("matching `\"'") { e.line = qline; }
                            return Err(e);
                        }
                    };
                    self.pos += 1; // closing quote
                    parts.push(WordPart::DQ(inner));
                }
                '$' => {
                    self.parse_dollar(mode, &mut parts)?;
                }
                '`' => {
                    let qline = self.line();
                    self.pos += 1;
                    let mut raw = String::new();
                    loop {
                        match self.peek() {
                            None => return Err(ParseError { msg: "unexpected EOF while looking for matching ``'".into(), line: qline, incomplete: true }),
                            Some('`') => {
                                self.pos += 1;
                                break;
                            }
                            Some('\\') => {
                                let n = self.peek_at(1);
                                match n {
                                    Some('`') | Some('$') | Some('\\') => {
                                        raw.push(n.unwrap());
                                        self.pos += 2;
                                    }
                                    Some('"') if mode == Mode::DQ => {
                                        raw.push('"');
                                        self.pos += 2;
                                    }
                                    _ => {
                                        raw.push('\\');
                                        self.pos += 1;
                                    }
                                }
                            }
                            Some(ch) => {
                                raw.push(ch);
                                self.pos += 1;
                            }
                        }
                    }
                    let prog = parse_script(&raw)?;
                    parts.push(WordPart::CmdSub(Arc::new(prog)));
                }
                '~' if {
                    let normal_assign_tilde = mode == Mode::Normal
                        && self.pos > word_start
                        && matches!(self.s[self.pos - 1], '=' | ':')
                        && {
                            let mut eq = word_start;
                            while eq < self.pos && (self.s[eq].is_ascii_alphanumeric() || self.s[eq] == '_') {
                                eq += 1;
                            }
                            eq > word_start
                                && (self.s[word_start].is_ascii_alphabetic() || self.s[word_start] == '_')
                                && self.s.get(eq) == Some(&'=')
                                && (self.pos == eq + 1 || self.s[self.pos - 1] == ':')
                        };
                    (mode == Mode::Normal && (self.pos == word_start || normal_assign_tilde))
                        || (mode == Mode::Assign && (self.pos == word_start || self.s[self.pos - 1] == ':'))
                        || (mode == Mode::Param && self.pos == word_start)
                } =>
                {
                    let in_assign_word = mode == Mode::Assign
                        || (mode == Mode::Normal && self.pos > word_start);
                    let mut j = self.pos + 1;
                    if j < self.s.len() && self.s[j] == '+' {
                        j += 1;
                    } else {
                        while j < self.s.len() && (self.s[j].is_ascii_alphanumeric() || matches!(self.s[j], '_' | '-' | '.')) {
                            j += 1;
                        }
                    }
                    let end_ok = j >= self.s.len()
                        || self.s[j] == '/'
                        || is_meta(self.s[j])
                        || (mode == Mode::Param && self.s[j] == '}')
                        || (in_assign_word && self.s[j] == ':');
                    if end_ok {
                        let user: String = self.s[self.pos + 1..j].iter().collect();
                        self.pos = j;
                        parts.push(WordPart::Tilde(user));
                    } else {
                        self.pos += 1;
                        push_lit(&mut parts, '~');
                    }
                }
                _ => {
                    self.pos += 1;
                    push_lit(&mut parts, c);
                }
            }
        }
        // inside double quotes plain text is quoted text
        if mode == Mode::DQ || mode == Mode::ParamDQ {
            for p in parts.iter_mut() {
                if let WordPart::Lit(t) = p {
                    *p = WordPart::SQ(std::mem::take(t));
                }
            }
        }
        Ok(parts)
    }

    fn parse_dollar(&mut self, mode: Mode, parts: &mut Vec<WordPart>) -> PResult<()> {
        let n = self.peek_at(1);
        match n {
            Some('\'') if matches!(mode, Mode::Normal | Mode::Assign | Mode::Param) => {
                let qline = self.line();
                self.pos += 2;
                let s = match self.read_ansi_c() {
                    Ok(s) => s,
                    Err(mut e) => {
                        if e.msg.starts_with("unexpected EOF") { e.line = qline; }
                        return Err(e);
                    }
                };
                parts.push(WordPart::SQ(s));
            }
            Some('\'') if mode == Mode::ParamDQ => {
                let start = self.pos;
                self.pos += 2;
                let s = self.read_ansi_c()?;
                let raw: String = self.s[start..self.pos].iter().collect();
                parts.push(WordPart::ExtQuote(raw, s));
            }
            Some('"') if matches!(mode, Mode::Normal | Mode::Assign | Mode::Param | Mode::ParamDQ) => {
                let qline = self.line();
                self.pos += 2;
                let inner = match self.parse_parts(Mode::DQ, &|p: &Parser| p.peek() == Some('"')) {
                    Ok(v) => v,
                    Err(mut e) => {
                        if e.msg.contains("matching `\"'") { e.line = qline; }
                        return Err(e);
                    }
                };
                self.pos += 1;
                parts.push(WordPart::DQ(inner));
            }
            Some('(') if self.peek_at(2) == Some('(') => {
                let qline = self.line();
                let save = self.pos;
                self.pos += 3;
                let inner = match self.parse_arith_until_close(Some(save)) {
                    Ok(v) => v,
                    Err(mut e) => {
                        if e.msg.starts_with("unexpected EOF") { e.line = qline; }
                        return Err(e);
                    }
                };
                match inner {
                    Some(w) => parts.push(WordPart::Arith(w)),
                    None => {
                        self.pos = save + 1;
                        let prog = self.parse_cmdsub_body()?;
                        parts.push(WordPart::CmdSub(Arc::new(prog)));
                    }
                }
            }
            Some('(') => {
                self.pos += 1;
                let prog = self.parse_cmdsub_body()?;
                parts.push(WordPart::CmdSub(Arc::new(prog)));
            }
            Some('{') => {
                self.pos += 2;
                let pe = self.parse_brace_param(mode)?;
                parts.push(WordPart::Param(Box::new(pe)));
            }
            Some('[') => {
                // old-style $[expr]
                self.pos += 2;
                let ps = self.parse_parts(Mode::Arith, &|p: &Parser| p.peek() == Some(']'))?;
                self.pos += 1;
                parts.push(WordPart::Arith(Word { parts: ps }));
            }
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                self.pos += 1;
                let mut name = String::new();
                loop {
                    self.skip_bsnl();
                    match self.peek() {
                        Some(c) if c == '_' || c.is_ascii_alphanumeric() => {
                            name.push(c);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                parts.push(WordPart::Param(Box::new(ParamExp { name, sub: Subscript::None, op: ParamOp::Plain, unbraced: true })));
            }
            Some(c) if c.is_ascii_digit() || matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!') => {
                self.pos += 2;
                parts.push(WordPart::Param(Box::new(ParamExp { name: c.to_string(), sub: Subscript::None, op: ParamOp::Plain, unbraced: true })));
            }
            _ => {
                self.pos += 1;
                push_lit(parts, '$');
            }
        }
        Ok(())
    }

    /// After `$((`: read until the matching `))`. Returns None if this is really `$( (...) )`.
    /// `dollar_pos` is the `$` of a `$((` form (only that form has bash's expansion-time
    /// comment scan that can swallow the closing parens); pass None for `((...))` forms.
    fn parse_arith_until_close(&mut self, dollar_pos: Option<usize>) -> PResult<Option<Word>> {
        self.parse_arith_until_close_inner(false, dollar_pos)
    }

    fn parse_arith_until_close_inner(&mut self, forbid_semi: bool, dollar_pos: Option<usize>) -> PResult<Option<Word>> {
        let mut parts = vec![];
        let mut depth = 0i32;
        loop {
            let c = match self.peek() {
                None => return self.err("unexpected EOF while looking for matching `)'"),
                Some(c) => c,
            };
            if forbid_semi && depth == 0 && c == ';' {
                return Err(self.unexpected());
            }
            if c == ')' && depth == 0 {
                if self.peek_at(1) == Some(')') {
                    let close_end = self.pos + 2;
                    if let Some(dp) = dollar_pos {
                        // bash expands `$(( text ))` by scanning the raw text for the
                        // closing `)` with comment rules: a `#` starting a word comments
                        // to end of line. When the closing `))` sits on the same line after
                        // such a `#` (no newline follows it), the comment swallows the
                        // close and bash reports `bad substitution: no closing ')' in ...`.
                        if let Some(raw) = self.arith_comment_swallow(dp, close_end) {
                            self.pos = close_end;
                            return Ok(Some(Word {
                                parts: vec![WordPart::Param(Box::new(ParamExp {
                                    name: String::new(),
                                    sub: Subscript::None,
                                    op: ParamOp::BadSubst(format!("no closing `)' in {}", raw)),
                                    unbraced: false,
                                }))],
                            }));
                        }
                    }
                    self.pos += 2;
                    return Ok(Some(Word { parts }));
                }
                return Ok(None);
            }
            if c == '(' {
                depth += 1;
                self.pos += 1;
                push_lit(&mut parts, c);
                continue;
            }
            if c == ')' {
                depth -= 1;
                self.pos += 1;
                push_lit(&mut parts, c);
                continue;
            }
            let sub = if forbid_semi && depth == 0 {
                self.parse_parts(Mode::Arith, &|p: &Parser| matches!(p.peek(), Some('(') | Some(')') | Some(';')))?
            } else {
                self.parse_parts(Mode::Arith, &|p: &Parser| matches!(p.peek(), Some('(') | Some(')')))?
            };
            for part in sub {
                match (parts.last_mut(), part) {
                    (Some(WordPart::Lit(a)), WordPart::Lit(b)) => a.push_str(&b),
                    (_, p) => parts.push(p),
                }
            }
        }
    }

    /// bash's `$(( ... ))` comment scan: a `#` at the start of a word (first content char,
    /// after whitespace or `(`) comments to the end of the line. When no newline follows
    /// it before the closing `))`, the close is swallowed and the expansion reports
    /// `bad substitution: no closing ')' in $(( ... ))`. Returns the raw `$(( ... ))` text.
    fn arith_comment_swallow(&self, dollar_pos: usize, close_end: usize) -> Option<String> {
        let begin = dollar_pos + 3;
        let content_end = close_end.saturating_sub(2);
        if begin > content_end {
            return None;
        }
        let content = &self.s[begin..content_end];
        let mut prev: Option<char> = None;
        for (i, &ch) in content.iter().enumerate() {
            if ch == '#' {
                let starts_word = match prev {
                    None => true,
                    Some(p) => p.is_whitespace() || p == '(',
                };
                if starts_word && !content[i + 1..].contains(&'\n') {
                    return Some(self.s[dollar_pos..close_end].iter().collect());
                }
            }
            prev = Some(ch);
        }
        None
    }

    fn parse_cmdsub_body(&mut self) -> PResult<Program> {
        // self.pos at '('
        self.pos += 1;
        let saved_pending = std::mem::take(&mut self.pending);
        let prog = self.parse_list(&|p| p.peek() == Some(')'))?;
        self.skip_ws_nl()?;
        if self.peek() != Some(')') {
            if self.peek().is_none() {
                return self.err("unexpected EOF while looking for matching `)'");
            }
            return Err(self.unexpected());
        }
        self.pos += 1;
        let mut inner = std::mem::replace(&mut self.pending, saved_pending);
        self.pending.append(&mut inner);
        Ok(prog)
    }

    fn read_ansi_c(&mut self) -> PResult<String> {
        let mut out: Vec<u8> = Vec::new();
        let push_ch = |buf: &mut Vec<u8>, ch: char| {
            let mut tmp = [0u8; 4];
            buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        };
        let push_src_ch = |p: &mut Parser, buf: &mut Vec<u8>, ch: char| {
            if ch == crate::shell::RAW_BYTE_ESC {
                if let Some(nx) = p.peek().filter(|&n| (0x10FF7F..=0x10FFFF).contains(&(n as u32))) {
                    p.pos += 1;
                    push_ch(buf, nx);
                } else {
                    push_ch(buf, ch);
                }
            } else if (0x10FF80..=0x10FFFF).contains(&(ch as u32)) {
                buf.push((ch as u32 - crate::shell::RAW_BYTE_BASE) as u8);
            } else {
                push_ch(buf, ch);
            }
        };
        loop {
            let c = match self.peek() {
                None => return self.err("unexpected EOF while looking for matching `''"),
                Some(c) => c,
            };
            self.pos += 1;
            if c == '\'' {
                // Bash truncates ANSI-C $'...' strings at the first NUL byte.
                if let Some(z) = out.iter().position(|&b| b == 0) {
                    out.truncate(z);
                }
                return Ok(crate::shell::encode_raw_bytes(&out));
            }
            if c != '\\' {
                push_src_ch(self, &mut out, c);
                continue;
            }
            let e = match self.peek() {
                None => {
                    out.push(b'\\');
                    continue;
                }
                Some(e) => e,
            };
            self.pos += 1;
            match e {
                'n' => out.push(b'\n'),
                't' => out.push(b'\t'),
                'r' => out.push(b'\r'),
                'a' => out.push(0x07),
                'b' => out.push(0x08),
                'e' | 'E' => out.push(0x1b),
                'f' => out.push(0x0c),
                'v' => out.push(0x0b),
                '\\' => out.push(b'\\'),
                '\'' => out.push(b'\''),
                '"' => out.push(b'"'),
                '?' => out.push(b'?'),
                'x' => {
                    let mut v = 0u32;
                    let mut k = 0;
                    while k < 2 {
                        match self.peek().and_then(|c| c.to_digit(16)) {
                            Some(d) => {
                                v = v * 16 + d;
                                self.pos += 1;
                                k += 1;
                            }
                            None => break,
                        }
                    }
                    if k == 0 {
                        out.push(b'\\');
                        out.push(b'x');
                    } else {
                        out.push((v & 0xff) as u8);
                    }
                }
                'u' | 'U' => {
                    let max = if e == 'u' { 4 } else { 8 };
                    let mut v = 0u32;
                    let mut k = 0;
                    while k < max {
                        match self.peek().and_then(|c| c.to_digit(16)) {
                            Some(d) => {
                                v = v * 16 + d;
                                self.pos += 1;
                                k += 1;
                            }
                            None => break,
                        }
                    }
                    if k == 0 {
                        out.push(b'\\');
                        push_ch(&mut out, e);
                    } else if let Some(ch) = char::from_u32(v) {
                        push_ch(&mut out, ch);
                    }
                }
                '0'..='7' => {
                    let mut v = e.to_digit(8).unwrap();
                    let mut k = 1;
                    while k < 3 {
                        match self.peek().and_then(|c| c.to_digit(8)) {
                            Some(d) => {
                                v = v * 8 + d;
                                self.pos += 1;
                                k += 1;
                            }
                            None => break,
                        }
                    }
                    out.push((v & 0xff) as u8);
                }
                'c' => {
                    if let Some(ch) = self.peek() {
                        self.pos += 1;
                        out.push(((ch as u32) & 0x1f) as u8);
                    }
                }
                other => {
                    out.push(b'\\');
                    push_src_ch(self, &mut out, other);
                }
            }
        }
    }

    fn parse_brace_param(&mut self, mode: Mode) -> PResult<ParamExp> {
        self.enter_depth(|p| p.parse_brace_param_inner(mode))
    }

    /// Consume through the matching `}` of a malformed `${...}` and defer the
    /// `bad substitution` diagnostic to expansion time (matching Bash).
    fn defer_bad_subst(&mut self, open_pos: usize) -> PResult<ParamExp> {
        let mut depth = 1usize;
        let mut sq = false;
        let mut dq = false;
        while self.pos < self.s.len() {
            let c = self.s[self.pos];
            self.pos += 1;
            if sq {
                if c == '\'' { sq = false; }
                continue;
            }
            if c == '\\' && self.pos < self.s.len() {
                self.pos += 1;
                continue;
            }
            if dq {
                if c == '"' { dq = false; }
                else if c == '$' && self.peek() == Some('{') { self.pos += 1; depth += 1; }
                continue;
            }
            match c {
                '\'' => sq = true,
                '"' => dq = true,
                '$' if self.peek() == Some('{') => { self.pos += 1; depth += 1; }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let raw: String = self.s[open_pos..self.pos].iter().collect();
                        return Ok(ParamExp {
                            name: String::new(),
                            sub: Subscript::None,
                            op: ParamOp::BadSubst(format!("${{{}", raw)),
                            unbraced: false,
                        });
                    }
                }
                _ => {}
            }
        }
        // EOF: bash blames the line `${` opened on and reports a missing `}`
        let mut line = 1usize;
        for &c in &self.s[..open_pos.min(self.s.len())] {
            if c == '\n' { line += 1; }
        }
        Err(ParseError { msg: "unexpected EOF while looking for matching `}'".into(), line, incomplete: true })
    }

    fn parse_brace_param_inner(&mut self, mode: Mode) -> PResult<ParamExp> {
        let open_pos = self.pos;
        let in_dq = matches!(mode, Mode::DQ | Mode::ParamDQ | Mode::Heredoc);
        let wmode = if in_dq { Mode::ParamDQ } else { Mode::Param };
        let mut prefix_op = None;
        // ${#name} / ${#}
        if self.peek() == Some('#') && self.peek_at(1) != Some('}') {
            let nx = self.peek_at(1);
            if nx.map_or(false, |c| c == '_' || c.is_ascii_alphanumeric() || matches!(c, '@' | '*' | '?' | '$' | '!' | '-' | '#')) {
                self.pos += 1;
                prefix_op = Some(ParamOp::Length);
            }
        } else if self.peek() == Some('!') && self.peek_at(1).map_or(false, |c| c == '_' || c.is_ascii_alphanumeric() || matches!(c, '@' | '*' | '#')) {
            self.pos += 1;
            prefix_op = Some(ParamOp::Indirect);
        }
        self.skip_bsnl();
        let name: String;
        match self.peek() {
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                let mut nm = String::new();
                loop {
                    self.skip_bsnl();
                    match self.peek() {
                        Some(c) if c == '_' || c.is_ascii_alphanumeric() => {
                            nm.push(c);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                name = nm;
            }
            Some(c) if c.is_ascii_digit() => {
                let mut nm = String::new();
                loop {
                    self.skip_bsnl();
                    match self.peek() {
                        Some(c) if c.is_ascii_digit() => {
                            nm.push(c);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                name = nm;
            }
            Some(c) if matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!') => {
                self.pos += 1;
                name = c.to_string();
            }
            _ => return self.defer_bad_subst(open_pos),
        }
        self.skip_bsnl();
        let mut sub = Subscript::None;
        if self.peek() == Some('[') {
            self.pos += 1;
            if self.starts_with("@]") {
                self.pos += 2;
                sub = Subscript::At;
            } else if self.starts_with("*]") {
                self.pos += 2;
                sub = Subscript::Star;
            } else {
                // bash reads the subscript as an arithmetic context: backslash and single
                // quotes stay literal there (only double-quoted parts are stripped), so
                // parse with the same rules as $((...)) expressions
                let ps = self.parse_parts(Mode::Arith, &|p: &Parser| p.peek() == Some(']'))?;
                if self.peek() != Some(']') || ps.is_empty() {
                    return self.defer_bad_subst(open_pos);
                }
                self.pos += 1;
                sub = Subscript::Index(Word { parts: ps });
            }
        }
        let mut indirect_op = false;
        if let Some(op) = prefix_op {
            if matches!(op, ParamOp::Indirect) && matches!(sub, Subscript::None) && matches!(self.peek(), Some('*') | Some('@')) && self.peek_at(1) == Some('}') {
                let star = self.peek() == Some('*');
                self.pos += 2;
                return Ok(ParamExp { name, sub, op: ParamOp::PrefixNames(star), unbraced: false });
            }
            // `${!x:-d}`, `${!x#p}`, `${!x/a/b}`, `${!x^}`, `${!x@Q}`, `${!x:1:2}` …: bash expands the
            // indirection first and applies the operator to the parameter it names. Parse the
            // operator below and wrap it. (`${#!x}` stays a bad substitution, as in bash.)
            if matches!(op, ParamOp::Indirect) && self.peek() != Some('}') {
                indirect_op = true;
            } else if self.peek() != Some('}') {
                return self.defer_bad_subst(open_pos);
            }
            if !indirect_op {
                self.pos += 1;
                let op = if matches!(op, ParamOp::Indirect) && matches!(sub, Subscript::At | Subscript::Star) {
                    ParamOp::Keys
                } else {
                    op
                };
                return Ok(ParamExp { name, sub, op, unbraced: false });
            }
        }
        let close = |p: &Parser| p.peek() == Some('}');
        let op = if self.peek() == Some('}') {
            ParamOp::Plain
        } else {
            let colon = self.peek() == Some(':') && matches!(self.peek_at(1), Some('-') | Some('=') | Some('?') | Some('+'));
            if colon {
                self.pos += 1;
            }
            match self.peek() {
                Some('-') | Some('=') | Some('?') | Some('+') => {
                    let c = self.peek().unwrap();
                    self.pos += 1;
                    let w = Word { parts: self.parse_parts(wmode, &close)? };
                    match c {
                        '-' => ParamOp::Default(colon, w),
                        '=' => ParamOp::Assign(colon, w),
                        '?' => ParamOp::Error(colon, w),
                        _ => ParamOp::Alt(colon, w),
                    }
                }
                Some('#') | Some('%') => {
                    let c = self.peek().unwrap();
                    self.pos += 1;
                    let longest = self.peek() == Some(c);
                    if longest {
                        self.pos += 1;
                    }
                    let w = Word { parts: self.parse_parts(Mode::Param, &close)? };
                    if c == '#' {
                        ParamOp::RemPrefix(longest, w)
                    } else {
                        ParamOp::RemSuffix(longest, w)
                    }
                }
                Some('/') => {
                    self.pos += 1;
                    let m = match self.peek() {
                        Some('/') => {
                            self.pos += 1;
                            1
                        }
                        Some('#') => {
                            self.pos += 1;
                            2
                        }
                        Some('%') => {
                            self.pos += 1;
                            3
                        }
                        _ => 0,
                    };
                    let mut pat_parts = Vec::new();
                    if m == 1 && self.peek() == Some('/') {
                        self.pos += 1;
                        pat_parts.push(WordPart::Lit("/".into()));
                    }
                    pat_parts.extend(self.parse_parts(Mode::Param, &|p: &Parser| matches!(p.peek(), Some('/') | Some('}')))?);
                    let pat = Word { parts: pat_parts };
                    let rep = if self.peek() == Some('/') {
                        self.pos += 1;
                        Word { parts: self.parse_parts(Mode::Param, &close)? }
                    } else {
                        Word { parts: vec![] }
                    };
                    ParamOp::Replace(m, pat, rep)
                }
                Some(':') => {
                    self.pos += 1;
                    let off = self.parse_substr_arith(true)?;
                    let len = if self.peek() == Some(':') {
                        self.pos += 1;
                        Some(self.parse_substr_arith(false)?)
                    } else {
                        None
                    };
                    ParamOp::Substr(off, len)
                }
                Some('^') | Some(',') | Some('~') => {
                    let c = self.peek().unwrap();
                    self.pos += 1;
                    let all = self.peek() == Some(c);
                    if all {
                        self.pos += 1;
                    }
                    let pat = if self.peek() == Some('}') { None } else { Some(Word { parts: self.parse_parts(Mode::Param, &close)? }) };
                    ParamOp::Case(all, match c { '^' => 1, ',' => 0, _ => 2 }, pat)
                }
                Some('@') if self.peek_at(1).map_or(false, |c| "QEPAKaULuk".contains(c)) && self.peek_at(2) == Some('}') => {
                    let c = self.peek_at(1).unwrap();
                    self.pos += 2;
                    ParamOp::Transform(c)
                }
                _ => return self.defer_bad_subst(open_pos),
            }
        };
        if self.peek() != Some('}') {
            return self.defer_bad_subst(open_pos);
        }
        self.pos += 1;
        let op = if indirect_op { ParamOp::IndirectOp(Box::new(op)) } else { op };
        Ok(ParamExp { name, sub, op, unbraced: false })
    }

    fn parse_substr_arith(&mut self, stop_colon: bool) -> PResult<Word> {
        let mut parts = vec![];
        let mut paren = 0i32;
        let mut ternary = 0i32;
        loop {
            match self.peek() {
                None => break,
                Some('}') if paren == 0 => break,
                Some(':') if stop_colon && paren == 0 && ternary == 0 => break,
                Some('(') => {
                    paren += 1;
                    self.pos += 1;
                    push_lit(&mut parts, '(');
                }
                Some(')') => {
                    paren = (paren - 1).max(0);
                    self.pos += 1;
                    push_lit(&mut parts, ')');
                }
                Some('?') => {
                    ternary += 1;
                    self.pos += 1;
                    push_lit(&mut parts, '?');
                }
                Some(':') => {
                    if ternary > 0 {
                        ternary -= 1;
                    }
                    self.pos += 1;
                    push_lit(&mut parts, ':');
                }
                _ => {
                    let mut sub = self.parse_parts(Mode::Arith, &|p: &Parser| {
                        matches!(p.peek(), Some('(') | Some(')') | Some('?') | Some(':') | Some('}'))
                    })?;
                    if sub.is_empty() {
                        break;
                    }
                    parts.append(&mut sub);
                }
            }
        }
        Ok(Word { parts })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Normal,
    Assign,
    DQ,
    Param,
    ParamDQ,
    Heredoc,
    Arith,
}

fn push_lit(parts: &mut Vec<WordPart>, c: char) {
    if let Some(WordPart::Lit(s)) = parts.last_mut() {
        s.push(c);
    } else {
        parts.push(WordPart::Lit(c.to_string()));
    }
}

fn push_sq(parts: &mut Vec<WordPart>, c: char) {
    if let Some(WordPart::SQ(s)) = parts.last_mut() {
        s.push(c);
    } else {
        parts.push(WordPart::SQ(c.to_string()));
    }
}

/// Text of a word with quotes removed (for here-doc delimiters).
fn word_raw_text(parts: &[WordPart]) -> String {
    let mut s = String::new();
    for p in parts {
        match p {
            WordPart::Lit(t) | WordPart::SQ(t) | WordPart::ExtQuote(_, t) => s.push_str(t),
            WordPart::DQ(inner) => s.push_str(&word_raw_text(inner)),
            WordPart::Param(pe) => {
                s.push('$');
                s.push_str(&pe.name)
            }
            _ => {}
        }
    }
    s
}


impl From<ParseError> for String {
    fn from(e: ParseError) -> String {
        e.msg
    }
}
