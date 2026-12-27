//! A self-written `awk` (r4): the POSIX language plus the gawk bits agents use
//! (`length(arr)`, `tolower`, `-v`, regex FS/RS, `printf %c`, `ENVIRON`, `getline` forms,
//! `print > file`, `| getline`, `system`, `close`). Runs in-process on the shell's thread
//! (see fast.rs) or as an applet process. Strings are UTF-8 and counted in characters
//! (like gawk in a UTF-8 locale).
use crate::shell::Io;
use regex::Regex;
use crate::shell::HashMap; // FxHash: variable and array lookups are the hot path (was SipHash)
use std::io::{BufRead, Write};
use std::rc::Rc;
use std::cell::RefCell;

// ===================================================================== lexer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ere(String),
    Name(String),
    FuncName(String), // name immediately followed by '('
    Builtin(String),
    Kw(&'static str),
    Op(&'static str),
    Newline,
    Eof,
}

impl std::fmt::Display for Tok {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Num(n) => write!(f, "'{}'", n),
            Tok::Str(s) => write!(f, "\"{}\"", s),
            Tok::Ere(r) => write!(f, "/{}/", r),
            Tok::Name(s) | Tok::FuncName(s) | Tok::Builtin(s) => write!(f, "'{}'", s),
            Tok::Kw(k) | Tok::Op(k) => write!(f, "'{}'", k),
            Tok::Newline => f.write_str("newline"),
            Tok::Eof => f.write_str("end of input"),
        }
    }
}

const KEYWORDS: &[&str] = &[
    "BEGIN", "END", "BEGINFILE", "ENDFILE", "function", "func", "if", "else", "while", "for", "do", "break", "continue", "next", "nextfile", "exit",
    "return", "delete", "in", "getline", "print", "printf",
];
const BUILTINS: &[&str] = &[
    "length", "substr", "index", "split", "patsplit", "sub", "gsub", "gensub", "match", "sprintf", "tolower", "toupper", "strtonum", "asort", "asorti", "typeof", "isarray",
    "int", "sqrt", "exp", "log", "sin", "cos", "atan2", "rand", "srand", "system", "close", "fflush",
    "systime", "strftime", "mktime", "and", "or", "xor", "compl", "lshift", "rshift",
];
const OPS: &[&str] = &[
    "+=", "-=", "*=", "/=", "%=", "^=", "**=", "**", "==", "<=", ">=", "!=", "++", "--", "&&", "||", ">>", "!~", "+", "-", "*", "/",
    "%", "^", "!", ">", "<", "|", "?", ":", "~", "$", "@", "=", "(", ")", "[", "]", "{", "}", ",", ";",
];

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out: Vec<Tok> = vec![];
    let regex_ok = |out: &[Tok]| -> bool {
        match out.last() {
            Some(Tok::Name(n)) if n == "case" => matches!(
                out.len().checked_sub(2).and_then(|j| out.get(j)),
                None | Some(Tok::Op("{")) | Some(Tok::Op(";")) | Some(Tok::Op(":")) | Some(Tok::Newline)
            ),
            prev => !matches!(
                prev,
                Some(Tok::Num(_)) | Some(Tok::Str(_)) | Some(Tok::Name(_)) | Some(Tok::Builtin(_)) | Some(Tok::Ere(_))
                    | Some(Tok::Op(")")) | Some(Tok::Op("]")) | Some(Tok::Op("$")) | Some(Tok::Op("++")) | Some(Tok::Op("--"))
            ),
        }
    };
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && i + 1 < c.len() && c[i + 1] == '\n' {
            i += 2;
            continue;
        }
        if ch == '\\' && i + 2 < c.len() && c[i + 1] == '\r' && c[i + 2] == '\n' {
            i += 3;
            continue;
        }
        if ch == ' ' || ch == '\t' || ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '#' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '\n' {
            out.push(Tok::Newline);
            i += 1;
            continue;
        }
        if ch == '"' {
            let mut s = String::new();
            let mut raw_bytes: Vec<u8> = Vec::new();
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\n' {
                    return Err("unterminated string".into());
                }
                if c[i] == '\\' && i + 1 < c.len() {
                    i += 1;
                    let e = c[i];
                    match e {
                        'x' => {
                            let mut v = 0u32;
                            let mut k = 0;
                            while k < 2 && i + 1 < c.len() {
                                if let Some(d) = c[i + 1].to_digit(16) {
                                    v = (v << 4) | d;
                                    i += 1;
                                    k += 1;
                                } else {
                                    break;
                                }
                            }
                            if k > 0 {
                                raw_bytes.push((v & 0xff) as u8);
                            } else {
                                if !raw_bytes.is_empty() {
                                    s.push_str(&bytes_to_awk_str(&raw_bytes));
                                    raw_bytes.clear();
                                }
                                s.push('\\');
                                s.push('x');
                            }
                        }
                        '0'..='7' => {
                            let mut v = 0u32;
                            let mut k = 0;
                            while k < 3 && i < c.len() && c[i].is_digit(8) {
                                v = v * 8 + c[i].to_digit(8).unwrap();
                                i += 1;
                                k += 1;
                            }
                            i -= 1;
                            raw_bytes.push((v & 0xff) as u8);
                        }
                        '\n' => {}
                        other => {
                            if !raw_bytes.is_empty() {
                                s.push_str(&bytes_to_awk_str(&raw_bytes));
                                raw_bytes.clear();
                            }
                            match other {
                                'n' => s.push('\n'),
                                't' => s.push('\t'),
                                'r' => s.push('\r'),
                                '\\' => s.push('\\'),
                                '"' => s.push('"'),
                                '/' => s.push('/'),
                                'a' => s.push('\x07'),
                                'b' => s.push('\x08'),
                                'f' => s.push('\x0c'),
                                'v' => s.push('\x0b'),
                                '&' => s.push('&'),
                                _ => {
                                    // gawk keeps the backslash for unknown escapes in strings used as regexps
                                    s.push('\\');
                                    s.push(other);
                                }
                            }
                        }
                    }
                    i += 1;
                    continue;
                }
                if !raw_bytes.is_empty() {
                    s.push_str(&bytes_to_awk_str(&raw_bytes));
                    raw_bytes.clear();
                }
                s.push(c[i]);
                i += 1;
            }
            if i >= c.len() {
                return Err("unterminated string".into());
            }
            if !raw_bytes.is_empty() {
                s.push_str(&bytes_to_awk_str(&raw_bytes));
            }
            i += 1;
            out.push(Tok::Str(s));
            continue;
        }
        if ch == '/' && regex_ok(&out) {
            let mut s = String::new();
            i += 1;
            let mut in_br = false;
            while i < c.len() && (c[i] != '/' || in_br) {
                if c[i] == '\n' {
                    return Err("newline in regex".into());
                }
                if c[i] == '\\' && i + 1 < c.len() {
                    if c[i + 1] == '/' {
                        s.push('/');
                    } else {
                        s.push('\\');
                        s.push(c[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                if c[i] == '[' && !in_br {
                    in_br = true;
                    s.push('[');
                    i += 1;
                    if i < c.len() && c[i] == '^' {
                        s.push('^');
                        i += 1;
                    }
                    if i < c.len() && c[i] == ']' {
                        s.push(']');
                        i += 1;
                    }
                    continue;
                }
                if c[i] == '[' && in_br && i + 1 < c.len() && c[i + 1] == ':' {
                    // [:class:]
                    while i < c.len() && !(c[i] == ']' && c[i - 1] == ':') {
                        s.push(c[i]);
                        i += 1;
                    }
                    if i < c.len() {
                        s.push(']');
                        i += 1;
                    }
                    continue;
                }
                if c[i] == ']' && in_br {
                    in_br = false;
                }
                s.push(c[i]);
                i += 1;
            }
            if i >= c.len() {
                return Err("unterminated regexp".into());
            }
            i += 1;
            out.push(Tok::Ere(s));
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < c.len() && c[i + 1].is_ascii_digit()) {
            let st = i;
            if ch == '0' && i + 1 < c.len() && (c[i + 1] == 'x' || c[i + 1] == 'X') && i + 2 < c.len() && c[i + 2].is_ascii_hexdigit() {
                i += 2;
                while i < c.len() && c[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let h: String = c[st + 2..i].iter().collect();
                out.push(Tok::Num(i64::from_str_radix(&h, 16).unwrap_or(0) as f64));
                continue;
            }
            while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                i += 1;
            }
            if i < c.len() && (c[i] == 'e' || c[i] == 'E') {
                let save = i;
                i += 1;
                if i < c.len() && (c[i] == '+' || c[i] == '-') {
                    i += 1;
                }
                if i < c.len() && c[i].is_ascii_digit() {
                    while i < c.len() && c[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i = save;
                }
            }
            let s: String = c[st..i].iter().collect();
            // gawk: 017 in program text is octal (an extension), 018 is decimal
            if s.len() > 1 && s.starts_with('0') && s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
                out.push(Tok::Num(i64::from_str_radix(&s, 8).unwrap_or(0) as f64));
                continue;
            }
            out.push(Tok::Num(s.parse().unwrap_or(0.0)));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let st = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            let w: String = c[st..i].iter().collect();
            if let Some(k) = KEYWORDS.iter().find(|k| **k == w) {
                out.push(Tok::Kw(k));
            } else if BUILTINS.contains(&w.as_str()) {
                out.push(Tok::Builtin(w));
            } else if i < c.len() && c[i] == '(' {
                out.push(Tok::FuncName(w));
            } else {
                out.push(Tok::Name(w));
            }
            continue;
        }
        let rest: String = c[i..(i + 3).min(c.len())].iter().collect();
        match OPS.iter().find(|o| rest.starts_with(**o)) {
            Some(o) => {
                out.push(Tok::Op(o));
                i += o.chars().count();
            }
            None => return Err(format!("syntax error at '{}'", ch)),
        }
    }
    out.push(Tok::Eof);
    Ok(out)
}

// ===================================================================== AST

const LOCAL_BIT: u32 = 1 << 31;

/// Where a variable/function lives, cached in the AST node on first use.
/// For `Expr::Var` / `Expr::Index`, bit 31 (`LOCAL_BIT`) marks a local parameter slot
/// in the current function's `Frame::cells`; otherwise it is an index into `Globals::vals`.
#[derive(Debug)]
struct Slot(std::cell::Cell<u32>);

impl Slot {
    fn new() -> Slot {
        Slot(std::cell::Cell::new(u32::MAX))
    }
}

#[derive(Debug)]
enum Expr {
    Num(f64),
    Str(String),
    Ere(usize),
    Var(String, Slot),
    Field(Box<Expr>),
    Index(String, Vec<Expr>, Slot),
    Assign(&'static str, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Plus(Box<Expr>),
    Bin(&'static str, Box<Expr>, Box<Expr>),
    Cmp(&'static str, Box<Expr>, Box<Expr>),
    Concat(Box<Expr>, Box<Expr>),
    Match(bool, Box<Expr>, Box<Expr>),
    In(Vec<Expr>, String),
    Incr(bool, i8, Box<Expr>), // pre?, +1/-1
    Call(String, Vec<Expr>, Slot),
    IndirectCall(Box<Expr>, Vec<Expr>),
    Builtin(String, Vec<Expr>),
    Getline(Option<Box<Expr>>, Option<Box<Expr>>, bool), // var, source, source is a command
    Group(Box<Expr>),
}

#[derive(Debug)]
enum SwitchCase {
    Num(f64),
    Str(String),
    Ere(usize),
}

#[derive(Debug)]
enum Stmt {
    Expr(Expr),
    Print(Vec<Expr>, Option<(&'static str, Expr)>),
    Printf(Vec<Expr>, Option<(&'static str, Expr)>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    Do(Box<Stmt>, Expr),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Box<Stmt>>, Box<Stmt>),
    ForIn(String, String, Box<Stmt>),
    Switch(Expr, Vec<(Option<SwitchCase>, Vec<Stmt>)>),
    Block(Vec<Stmt>),
    Next,
    NextFile,
    Exit(Option<Expr>),
    Return(Option<Expr>),
    Break,
    Continue,
    Delete(String, Option<Vec<Expr>>),
}

enum Pattern {
    All,
    Expr(Expr),
    Range(Expr, Expr),
}

struct Func {
    params: Vec<String>,
    param_idx: HashMap<String, usize>,
    body: Stmt,
}

impl Func {
    fn new(params: Vec<String>, body: Stmt) -> Self {
        let mut param_idx = HashMap::default();
        if params.len() > 8 {
            for (i, p) in params.iter().enumerate() {
                param_idx.insert(p.clone(), i);
            }
        }
        Self { params, param_idx, body }
    }

    #[inline]
    fn param_index(&self, name: &str) -> Option<usize> {
        if self.params.len() <= 8 {
            self.params.iter().rposition(|p| p == name)
        } else {
            self.param_idx.get(name).copied()
        }
    }
}

struct Program {
    begin: Vec<Stmt>,
    beginfile: Vec<Stmt>,
    endfile: Vec<Stmt>,
    end: Vec<Stmt>,
    rules: Vec<(Pattern, Option<Stmt>)>,
    funcs: Vec<(String, Rc<Func>)>,
    func_idx: HashMap<String, usize>,
    func_pure: Vec<bool>,
    regexes: Vec<String>,
}

// ===================================================================== parser

struct Parser {
    t: Vec<Tok>,
    p: usize,
    regexes: Vec<String>,
    no_gt: usize,
    no_in: usize,
    block_ctx: u8, // 0 = rule/func, 1 = BEGIN/END/ENDFILE, 2 = BEGINFILE
    in_func: bool,
    loop_depth: usize,
    switch_depth: usize,
}

type PResult<T> = Result<T, String>;

impl Parser {
    fn peek(&self) -> &Tok {
        &self.t[self.p]
    }
    fn peek2(&self) -> &Tok {
        self.t.get(self.p + 1).unwrap_or(&Tok::Eof)
    }
    fn next(&mut self) -> Tok {
        let t = self.t[self.p].clone();
        if self.p + 1 < self.t.len() {
            self.p += 1;
        }
        t
    }
    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), Tok::Op(x) if *x == o)
    }
    fn is_kw(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Kw(x) if *x == k)
    }
    fn expect_op(&mut self, o: &str) -> PResult<()> {
        if self.is_op(o) {
            self.next();
            Ok(())
        } else {
            Err(format!("syntax error: expected '{}' near {}", o, self.peek()))
        }
    }
    fn skip_nl(&mut self) {
        while matches!(self.peek(), Tok::Newline) {
            self.next();
        }
    }
    fn skip_terms(&mut self) {
        while matches!(self.peek(), Tok::Newline) || self.is_op(";") {
            self.next();
        }
    }

    fn program(&mut self) -> PResult<Program> {
        let mut prog = Program {
            begin: vec![],
            beginfile: vec![],
            endfile: vec![],
            end: vec![],
            rules: vec![],
            funcs: Vec::new(),
            func_idx: HashMap::default(),
            func_pure: Vec::new(),
            regexes: vec![],
        };
        self.skip_terms();
        while !matches!(self.peek(), Tok::Eof) {
            if self.is_kw("BEGIN") {
                self.next();
                self.skip_nl();
                self.block_ctx = 1;
                let b = self.block()?;
                self.block_ctx = 0;
                prog.begin.push(b);
            } else if self.is_kw("BEGINFILE") {
                self.next();
                self.skip_nl();
                self.block_ctx = 2;
                let b = self.block()?;
                self.block_ctx = 0;
                prog.beginfile.push(b);
            } else if self.is_kw("ENDFILE") {
                self.next();
                self.skip_nl();
                self.block_ctx = 1;
                let b = self.block()?;
                self.block_ctx = 0;
                prog.endfile.push(b);
            } else if self.is_kw("END") {
                self.next();
                self.skip_nl();
                self.block_ctx = 1;
                let b = self.block()?;
                self.block_ctx = 0;
                prog.end.push(b);
            } else if self.is_kw("function") || self.is_kw("func") {
                self.next();
                let name = match self.next() {
                    Tok::FuncName(n) | Tok::Name(n) => n,
                    t => return Err(format!("bad function name {}", t)),
                };
                self.expect_op("(")?;
                let mut params = vec![];
                while !self.is_op(")") {
                    match self.next() {
                        Tok::Name(n) => params.push(n),
                        t => return Err(format!("bad parameter {}", t)),
                    }
                    if self.is_op(",") {
                        self.next();
                        self.skip_nl();
                    }
                }
                self.next();
                self.skip_nl();
                let prev_in_func = self.in_func;
                self.in_func = true;
                let body_res = self.block();
                self.in_func = prev_in_func;
                let body = body_res?;
                let f = Rc::new(Func::new(params, body));
                if let Some(&idx) = prog.func_idx.get(&name) {
                    prog.funcs[idx].1 = f;
                } else {
                    let idx = prog.funcs.len();
                    prog.func_idx.insert(name.clone(), idx);
                    prog.funcs.push((name, f));
                }
            } else {
                let pat = if self.is_op("{") {
                    Pattern::All
                } else {
                    let a = self.expr()?;
                    if self.is_op(",") {
                        self.next();
                        self.skip_nl();
                        let b = self.expr()?;
                        Pattern::Range(a, b)
                    } else {
                        Pattern::Expr(a)
                    }
                };
                let act = if self.is_op("{") { Some(self.block()?) } else { None };
                prog.rules.push((pat, act));
            }
            self.skip_terms();
        }
        prog.regexes = std::mem::take(&mut self.regexes);
        prog.func_pure = compute_func_purity(&prog);
        Ok(prog)
    }

    fn block(&mut self) -> PResult<Stmt> {
        self.expect_op("{")?;
        let mut v = vec![];
        self.skip_terms();
        while !self.is_op("}") {
            if matches!(self.peek(), Tok::Eof) {
                return Err("unexpected end of program (missing '}')".into());
            }
            v.push(self.stmt()?);
            self.skip_terms();
        }
        self.next();
        Ok(Stmt::Block(v))
    }

    fn simple_end(&mut self) -> PResult<()> {
        if self.is_op(";") || matches!(self.peek(), Tok::Newline) {
            self.next();
            return Ok(());
        }
        if self.is_op("}") || matches!(self.peek(), Tok::Eof) {
            return Ok(());
        }
        Err(format!("syntax error near {}", self.peek()))
    }

    fn stmt_body(&mut self) -> PResult<Stmt> {
        self.skip_nl();
        if self.is_op(";") {
            self.next();
            return Ok(Stmt::Block(vec![]));
        }
        self.stmt()
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        if self.is_op("{") {
            return self.block();
        }
        // Context-sensitive gawk `switch (expr) { case ...: ... default: ... }`:
        // only treated as a switch statement if `)` is followed by `{`, so user functions
        // or variables named `switch`, `case`, or `default` remain valid POSIX awk.
        let maybe_switch = matches!(self.peek(), Tok::FuncName(n) if n == "switch")
            || (matches!(self.peek(), Tok::Name(n) if n == "switch") && matches!(self.peek2(), Tok::Op("(")));
        if maybe_switch {
            let save = self.p;
            let save_re_len = self.regexes.len();
            self.next();
            if self.is_op("(") {
                self.next();
                self.skip_nl();
                if let Ok(scrut) = self.expr() {
                    self.skip_nl();
                    if self.is_op(")") {
                        self.next();
                        self.skip_nl();
                        if self.is_op("{") {
                            self.next();
                            self.switch_depth += 1;
                            let sw_res: PResult<Vec<(Option<SwitchCase>, Vec<Stmt>)>> = (|| {
                                let mut arms: Vec<(Option<SwitchCase>, Vec<Stmt>)> = Vec::new();
                                self.skip_terms();
                                while !self.is_op("}") && !matches!(self.peek(), Tok::Eof) {
                                    let label = if matches!(self.peek(), Tok::Name(n) if n == "case") {
                                        self.next();
                                        self.skip_nl();
                                        let pat = match self.next() {
                                            Tok::Num(n) => SwitchCase::Num(n),
                                            Tok::Op("-") => match self.next() {
                                                Tok::Num(n) => SwitchCase::Num(-n),
                                                t => return Err(format!("syntax error: expected constant after 'case -' near {}", t)),
                                            },
                                            Tok::Op("+") => match self.next() {
                                                Tok::Num(n) => SwitchCase::Num(n),
                                                t => return Err(format!("syntax error: expected constant after 'case +' near {}", t)),
                                            },
                                            Tok::Str(s) => SwitchCase::Str(s),
                                            Tok::Ere(r) => {
                                                self.regexes.push(r);
                                                SwitchCase::Ere(self.regexes.len() - 1)
                                            }
                                            t => return Err(format!("syntax error: invalid case value near {}", t)),
                                        };
                                        self.skip_nl();
                                        self.expect_op(":")?;
                                        Some(pat)
                                    } else if matches!(self.peek(), Tok::Name(n) if n == "default") && matches!(self.peek2(), Tok::Op(":")) {
                                        self.next();
                                        self.next();
                                        None
                                    } else {
                                        return Err(format!("syntax error in switch near {}", self.peek()));
                                    };
                                    self.skip_terms();
                                    let mut body = Vec::new();
                                    while !self.is_op("}")
                                        && !matches!(self.peek(), Tok::Eof)
                                        && !matches!(self.peek(), Tok::Name(n) if n == "case")
                                        && !(matches!(self.peek(), Tok::Name(n) if n == "default") && matches!(self.peek2(), Tok::Op(":")))
                                    {
                                        body.push(self.stmt()?);
                                        self.skip_terms();
                                    }
                                    arms.push((label, body));
                                }
                                self.expect_op("}")?;
                                Ok(arms)
                            })();
                            self.switch_depth -= 1;
                            return Ok(Stmt::Switch(scrut, sw_res?));
                        }
                    }
                }
            }
            self.p = save;
            self.regexes.truncate(save_re_len);
        }
        if let Tok::Kw(k) = self.peek().clone() {
            match k {
                "if" => {
                    self.next();
                    self.expect_op("(")?;
                    let c = self.expr()?;
                    self.expect_op(")")?;
                    let th = self.stmt_body()?;
                    // optional else (possibly after newlines / ;)
                    let save = self.p;
                    self.skip_terms();
                    if self.is_kw("else") {
                        self.next();
                        let el = self.stmt_body()?;
                        return Ok(Stmt::If(c, Box::new(th), Some(Box::new(el))));
                    }
                    self.p = save;
                    return Ok(Stmt::If(c, Box::new(th), None));
                }
                "while" => {
                    self.next();
                    self.expect_op("(")?;
                    let c = self.expr()?;
                    self.expect_op(")")?;
                    if self.is_op(";") {
                        self.next();
                        return Ok(Stmt::While(c, Box::new(Stmt::Block(vec![]))));
                    }
                    self.loop_depth += 1;
                    let b = self.stmt_body();
                    self.loop_depth -= 1;
                    return Ok(Stmt::While(c, Box::new(b?)));
                }
                "do" => {
                    self.next();
                    self.loop_depth += 1;
                    let b = self.stmt_body();
                    self.loop_depth -= 1;
                    let b = b?;
                    self.skip_terms();
                    if !self.is_kw("while") {
                        return Err("syntax error: do without while".into());
                    }
                    self.next();
                    self.expect_op("(")?;
                    let c = self.expr()?;
                    self.expect_op(")")?;
                    self.simple_end()?;
                    return Ok(Stmt::Do(Box::new(b), c));
                }
                "for" => {
                    self.next();
                    self.expect_op("(")?;
                    // for (k in arr)
                    if let (Tok::Name(v), Tok::Kw("in")) = (self.peek().clone(), self.peek2().clone()) {
                        let save = self.p;
                        self.next();
                        self.next();
                        if let Tok::Name(a) = self.peek().clone() {
                            self.next();
                            if self.is_op(")") {
                                self.next();
                                self.loop_depth += 1;
                                let b = self.stmt_body();
                                self.loop_depth -= 1;
                                return Ok(Stmt::ForIn(v, a, Box::new(b?)));
                            }
                        }
                        self.p = save;
                    }
                    let init = if self.is_op(";") { None } else { Some(Box::new(self.simple_stmt()?)) };
                    self.expect_op(";")?;
                    self.skip_nl();
                    let cond = if self.is_op(";") { None } else { Some(self.expr()?) };
                    self.expect_op(";")?;
                    self.skip_nl();
                    let step = if self.is_op(")") { None } else { Some(Box::new(self.simple_stmt()?)) };
                    self.expect_op(")")?;
                    if self.is_op(";") {
                        self.next();
                        return Ok(Stmt::For(init, cond, step, Box::new(Stmt::Block(vec![]))));
                    }
                    self.loop_depth += 1;
                    let b = self.stmt_body();
                    self.loop_depth -= 1;
                    return Ok(Stmt::For(init, cond, step, Box::new(b?)));
                }
                "break" => {
                    if self.loop_depth == 0 && self.switch_depth == 0 {
                        return Err("`break' is not allowed outside a loop or switch".into());
                    }
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Break);
                }
                "continue" => {
                    if self.loop_depth == 0 {
                        return Err("`continue' is not allowed outside a loop".into());
                    }
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Continue);
                }
                "next" => {
                    if self.block_ctx != 0 {
                        return Err("`next' used in BEGIN/END/BEGINFILE/ENDFILE action".into());
                    }
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Next);
                }
                "nextfile" => {
                    if self.block_ctx == 1 {
                        return Err("`nextfile' used in BEGIN/END/ENDFILE action".into());
                    }
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::NextFile);
                }
                "exit" => {
                    self.next();
                    let e = if self.at_stmt_end() { None } else { Some(self.expr()?) };
                    self.simple_end()?;
                    return Ok(Stmt::Exit(e));
                }
                "return" => {
                    if !self.in_func {
                        return Err("`return' used outside function context".into());
                    }
                    self.next();
                    let e = if self.at_stmt_end() { None } else { Some(self.expr()?) };
                    self.simple_end()?;
                    return Ok(Stmt::Return(e));
                }
                _ => {}
            }
        }
        let s = self.simple_stmt()?;
        self.simple_end()?;
        Ok(s)
    }

    fn at_stmt_end(&self) -> bool {
        self.is_op(";") || self.is_op("}") || matches!(self.peek(), Tok::Newline | Tok::Eof)
    }

    fn simple_stmt(&mut self) -> PResult<Stmt> {
        if self.is_kw("print") || self.is_kw("printf") {
            let is_printf = self.is_kw("printf");
            self.next();
            let mut args = vec![];
            if !self.at_stmt_end() && !self.is_op(">") && !self.is_op(">>") && !self.is_op("|") {
                // print (a, b) > "f"  vs  print (a) (b)
                self.no_gt += 1;
                let r = self.expr_list();
                self.no_gt -= 1;
                args = r?;
                if args.len() == 1 {
                    if let Expr::Group(_) = &args[0] {}
                }
            }
            // unwrap print (a,b): parsed as a grouping list
            if args.len() == 1 && matches!(&args[0], Expr::Call(n, _, _) if n == "\u{0}list") {
                if let Expr::Call(_, inner, _) = args.pop().unwrap() {
                    args = inner;
                }
            }
            let dest = if self.is_op(">") || self.is_op(">>") || self.is_op("|") {
                let op = match self.next() {
                    Tok::Op(o) => o,
                    _ => unreachable!(),
                };
                self.no_gt += 1;
                let d = self.concat();
                self.no_gt -= 1;
                Some((op, d?))
            } else {
                None
            };
            return Ok(if is_printf { Stmt::Printf(args, dest) } else { Stmt::Print(args, dest) });
        }
        if self.is_kw("delete") {
            self.next();
            let name = match self.next() {
                Tok::Name(n) => n,
                t => return Err(format!("delete: bad target {}", t)),
            };
            if self.is_op("[") {
                self.next();
                let idx = self.expr_list()?;
                self.expect_op("]")?;
                return Ok(Stmt::Delete(name, Some(idx)));
            }
            return Ok(Stmt::Delete(name, None));
        }
        Ok(Stmt::Expr(self.expr()?))
    }

    fn expr_list(&mut self) -> PResult<Vec<Expr>> {
        let mut v = vec![self.expr()?];
        while self.is_op(",") {
            self.next();
            self.skip_nl();
            v.push(self.expr()?);
        }
        Ok(v)
    }

    fn expr(&mut self) -> PResult<Expr> {
        let lhs = self.ternary()?;
        if let Tok::Op(o) = self.peek().clone() {
            if matches!(o, "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "^=" | "**=") && is_lvalue(&lhs) {
                self.next();
                self.skip_nl();
                let rhs = self.expr()?;
                let o = if o == "**=" { "^=" } else { o };
                return Ok(Expr::Assign(o, Box::new(lhs), Box::new(rhs)));
            }
        }
        Ok(lhs)
    }

    fn ternary(&mut self) -> PResult<Expr> {
        let c = self.or()?;
        if self.is_op("?") {
            self.next();
            self.skip_nl();
            let a = self.expr()?;
            self.skip_nl();
            self.expect_op(":")?;
            self.skip_nl();
            let b = self.expr()?;
            return Ok(Expr::Cond(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
    }

    fn or(&mut self) -> PResult<Expr> {
        let mut a = self.and()?;
        while self.is_op("||") {
            self.next();
            self.skip_nl();
            let b = self.and()?;
            a = Expr::Or(Box::new(a), Box::new(b));
        }
        Ok(a)
    }

    fn and(&mut self) -> PResult<Expr> {
        let mut a = self.in_expr()?;
        while self.is_op("&&") {
            self.next();
            self.skip_nl();
            let b = self.in_expr()?;
            a = Expr::And(Box::new(a), Box::new(b));
        }
        Ok(a)
    }

    fn in_expr(&mut self) -> PResult<Expr> {
        let mut a = self.matching()?;
        while self.is_kw("in") && self.no_in == 0 {
            self.next();
            let arr = match self.next() {
                Tok::Name(n) => n,
                t => return Err(format!("in: bad array {}", t)),
            };
            let keys = match a {
                Expr::Call(n, v, _) if n == "\u{0}list" => v,
                Expr::Group(e) => vec![*e],
                e => vec![e],
            };
            a = Expr::In(keys, arr);
        }
        Ok(a)
    }

    fn matching(&mut self) -> PResult<Expr> {
        let mut a = self.comparison()?;
        loop {
            if self.is_op("~") || self.is_op("!~") {
                let neg = self.is_op("!~");
                self.next();
                let b = self.comparison()?;
                a = Expr::Match(neg, Box::new(a), Box::new(b));
            } else {
                return Ok(a);
            }
        }
    }

    fn comparison(&mut self) -> PResult<Expr> {
        let a = self.pipe_getline()?;
        if let Tok::Op(o) = self.peek().clone() {
            let ok = match o {
                "<" | "<=" | "==" | "!=" | ">=" => true,
                ">" => self.no_gt == 0,
                _ => false,
            };
            if ok {
                self.next();
                let b = self.pipe_getline()?;
                return Ok(Expr::Cmp(o, Box::new(a), Box::new(b)));
            }
        }
        Ok(a)
    }

    fn pipe_getline(&mut self) -> PResult<Expr> {
        let mut a = self.concat()?;
        while self.is_op("|") && matches!(self.peek2(), Tok::Kw("getline")) {
            self.next();
            self.next();
            let var = if self.starts_lvalue() { Some(Box::new(self.primary_lvalue()?)) } else { None };
            a = Expr::Getline(var, Some(Box::new(a)), true);
        }
        Ok(a)
    }

    fn starts_concat_operand(&self) -> bool {
        match self.peek() {
            Tok::Num(_) | Tok::Str(_) | Tok::Ere(_) | Tok::Name(_) | Tok::FuncName(_) | Tok::Builtin(_) => true,
            Tok::Op(o) => matches!(*o, "$" | "@" | "(" | "!" | "-" | "+" | "++" | "--"),
            Tok::Kw(k) => *k == "getline" ,
            _ => false,
        }
    }

    fn concat(&mut self) -> PResult<Expr> {
        let mut a = self.additive()?;
        loop {
            if self.is_kw("in") || !self.starts_concat_operand() {
                return Ok(a);
            }
            // `a -1` / `a +1` are subtraction/addition (handled in additive); `!` would be odd
            if self.is_op("-") || self.is_op("+") || self.is_op("!") {
                return Ok(a);
            }
            let b = self.additive()?;
            a = Expr::Concat(Box::new(a), Box::new(b));
        }
    }

    fn additive(&mut self) -> PResult<Expr> {
        let mut a = self.mult()?;
        while self.is_op("+") || self.is_op("-") {
            let o = if self.is_op("+") { "+" } else { "-" };
            self.next();
            self.skip_nl_soft();
            let b = self.mult()?;
            a = Expr::Bin(o, Box::new(a), Box::new(b));
        }
        Ok(a)
    }

    fn skip_nl_soft(&mut self) {}

    fn mult(&mut self) -> PResult<Expr> {
        let mut a = self.unary()?;
        while self.is_op("*") || self.is_op("/") || self.is_op("%") {
            let o = match self.next() {
                Tok::Op(o) => o,
                _ => unreachable!(),
            };
            let b = self.unary()?;
            a = Expr::Bin(o, Box::new(a), Box::new(b));
        }
        Ok(a)
    }

    fn unary(&mut self) -> PResult<Expr> {
        if self.is_op("!") {
            self.next();
            let e = self.unary()?;
            return Ok(Expr::Not(Box::new(e)));
        }
        if self.is_op("-") {
            self.next();
            let e = self.unary()?;
            return Ok(Expr::Neg(Box::new(e)));
        }
        if self.is_op("+") {
            self.next();
            let e = self.unary()?;
            return Ok(Expr::Plus(Box::new(e)));
        }
        self.power()
    }

    fn power(&mut self) -> PResult<Expr> {
        let a = self.postfix()?;
        if self.is_op("^") || self.is_op("**") {
            self.next();
            // right associative, and binds tighter than unary minus on its left only
            let b = if self.is_op("-") {
                self.next();
                Expr::Neg(Box::new(self.power()?))
            } else {
                self.power()?
            };
            return Ok(Expr::Bin("^", Box::new(a), Box::new(b)));
        }
        Ok(a)
    }

    fn postfix(&mut self) -> PResult<Expr> {
        if self.is_op("++") || self.is_op("--") {
            let d = if self.is_op("++") { 1 } else { -1 };
            self.next();
            let e = self.primary_lvalue()?;
            return Ok(Expr::Incr(true, d, Box::new(e)));
        }
        let e = self.primary()?;
        if is_lvalue(&e) && (self.is_op("++") || self.is_op("--")) {
            let d = if self.is_op("++") { 1 } else { -1 };
            self.next();
            return Ok(Expr::Incr(false, d, Box::new(e)));
        }
        Ok(e)
    }

    fn starts_lvalue(&self) -> bool {
        matches!(self.peek(), Tok::Name(_)) || self.is_op("$")
    }

    fn primary_lvalue(&mut self) -> PResult<Expr> {
        if self.is_op("$") {
            self.next();
            let e = self.field_operand()?;
            return Ok(Expr::Field(Box::new(e)));
        }
        match self.next() {
            Tok::Name(n) => {
                if self.is_op("[") {
                    self.next();
                    let idx = self.expr_list()?;
                    self.expect_op("]")?;
                    Ok(Expr::Index(n, idx, Slot::new()))
                } else {
                    Ok(Expr::Var(n, Slot::new()))
                }
            }
            t => Err(format!("syntax error: expected variable near {}", t)),
        }
    }

    fn field_operand(&mut self) -> PResult<Expr> {
        // $ binds tighter than everything except grouping: $NF-1 is ($NF)-1, $i++ is ($i)++
        if self.is_op("++") || self.is_op("--") {
            let d = if self.is_op("++") { 1 } else { -1 };
            self.next();
            let e = self.primary_lvalue()?;
            return Ok(Expr::Incr(true, d, Box::new(e)));
        }
        if self.is_op("-") {
            self.next();
            let e = self.field_operand()?;
            return Ok(Expr::Neg(Box::new(e)));
        }
        self.primary()
    }

    fn primary(&mut self) -> PResult<Expr> {
        let t = self.next();
        match t {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Ere(r) => {
                self.regexes.push(r);
                Ok(Expr::Ere(self.regexes.len() - 1))
            }
            Tok::Op("$") => {
                let e = self.field_operand()?;
                Ok(Expr::Field(Box::new(e)))
            }
            Tok::Op("@") => {
                let target = match self.next() {
                    Tok::FuncName(n) => Expr::Var(n, Slot::new()),
                    Tok::Name(n) => {
                        if self.is_op("[") {
                            self.next();
                            let idx = self.expr_list()?;
                            self.expect_op("]")?;
                            Expr::Index(n, idx, Slot::new())
                        } else {
                            Expr::Var(n, Slot::new())
                        }
                    }
                    t => return Err(format!("syntax error: expected function variable after '@' near {}", t)),
                };
                self.expect_op("(")?;
                let mut args = vec![];
                self.skip_nl();
                if !self.is_op(")") {
                    let saved = std::mem::replace(&mut self.no_gt, 0);
                    let r = self.expr_list();
                    self.no_gt = saved;
                    args = r?;
                }
                self.skip_nl();
                self.expect_op(")")?;
                Ok(Expr::IndirectCall(Box::new(target), args))
            }
            Tok::Op("(") => {
                self.no_gt += 0;
                let saved_gt = std::mem::replace(&mut self.no_gt, 0);
                let saved_in = std::mem::replace(&mut self.no_in, 0);
                let r = self.expr_list();
                self.no_gt = saved_gt;
                self.no_in = saved_in;
                let v = r?;
                self.skip_nl();
                self.expect_op(")")?;
                if v.len() > 1 {
                    return Ok(Expr::Call("\u{0}list".into(), v, Slot::new()));
                }
                Ok(Expr::Group(Box::new(v.into_iter().next().unwrap())))
            }
            Tok::Op("-") => {
                let e = self.unary()?;
                Ok(Expr::Neg(Box::new(e)))
            }
            Tok::Op("+") => {
                let e = self.unary()?;
                Ok(Expr::Plus(Box::new(e)))
            }
            Tok::Op("!") => {
                let e = self.unary()?;
                Ok(Expr::Not(Box::new(e)))
            }
            Tok::Name(n) => {
                if self.is_op("[") {
                    self.next();
                    let idx = self.expr_list()?;
                    self.expect_op("]")?;
                    Ok(Expr::Index(n, idx, Slot::new()))
                } else {
                    Ok(Expr::Var(n, Slot::new()))
                }
            }
            Tok::FuncName(n) => {
                self.expect_op("(")?;
                let mut args = vec![];
                self.skip_nl();
                if !self.is_op(")") {
                    let saved = std::mem::replace(&mut self.no_gt, 0);
                    let r = self.expr_list();
                    self.no_gt = saved;
                    args = r?;
                }
                self.skip_nl();
                self.expect_op(")")?;
                Ok(Expr::Call(n, args, Slot::new()))
            }
            Tok::Builtin(n) => {
                if self.is_op("(") {
                    self.next();
                    let mut args = vec![];
                    self.skip_nl();
                    if !self.is_op(")") {
                        let saved = std::mem::replace(&mut self.no_gt, 0);
                        let r = self.expr_list();
                        self.no_gt = saved;
                        args = r?;
                    }
                    self.skip_nl();
                    self.expect_op(")")?;
                    Ok(Expr::Builtin(n, args))
                } else if n == "length" {
                    Ok(Expr::Builtin(n, vec![]))
                } else {
                    Err(format!("syntax error: {} needs (", n))
                }
            }
            Tok::Kw("getline") => {
                let var = if self.starts_lvalue() { Some(Box::new(self.primary_lvalue()?)) } else { None };
                if self.is_op("<") {
                    self.next();
                    let saved = self.no_gt;
                    self.no_gt = 1;
                    let src = self.primary();
                    self.no_gt = saved;
                    let src = src?;
                    return Ok(Expr::Getline(var, Some(Box::new(src)), false));
                }
                Ok(Expr::Getline(var, None, false))
            }
            t => Err(format!("syntax error near {}", t)),
        }
    }
}

fn is_lvalue(e: &Expr) -> bool {
    matches!(e, Expr::Var(..) | Expr::Field(_) | Expr::Index(..))
}

// ===================================================================== values

#[derive(Clone, Debug)]
enum Val {
    Uninit,
    Num(f64),
    Str(Rc<String>),
    StrNum(Rc<String>, f64),
}

#[inline]
fn val_str(s: String) -> Val {
    Val::Str(Rc::new(s))
}

#[inline]
fn val_str_ref(s: &str) -> Val {
    Val::Str(Rc::new(s.to_string()))
}

fn looks_numeric(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut lo = 0usize;
    let mut hi = b.len();
    while lo < hi && matches!(b[lo], b' ' | b'\t' | b'\n' | b'\r') {
        lo += 1;
    }
    while hi > lo && matches!(b[hi - 1], b' ' | b'\t' | b'\n' | b'\r') {
        hi -= 1;
    }
    if lo == hi {
        return None;
    }
    let b = &b[lo..hi];
    let first = b[0];
    if !matches!(first, b'0'..=b'9' | b'+' | b'-' | b'.') {
        return None;
    }
    let mut i = 0;
    let neg = if first == b'-' {
        i = 1;
        true
    } else if first == b'+' {
        i = 1;
        false
    } else {
        false
    };
    let ds = i;
    let mut acc: u64 = 0;
    while i < b.len() {
        let d = b[i].wrapping_sub(b'0');
        if d > 9 {
            break;
        }
        if i - ds < 15 {
            acc = acc * 10 + d as u64;
        }
        i += 1;
    }
    let int_digits = i - ds;
    if i == b.len() {
        if int_digits == 0 {
            return None;
        }
        if int_digits <= 15 {
            let v = acc as f64;
            return Some(if neg { -v } else { v });
        }
        return s[lo..hi].parse().ok();
    }
    if b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == ds || (i == ds + 1 && b[ds] == b'.') {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let es = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > es {
            i = j;
        }
    }
    if i != b.len() {
        return None;
    }
    s[lo..hi].parse().ok()
}

#[cold]
#[inline(never)]
fn str_to_num_slow(s: &str, start: usize, ds: usize, mut i: usize) -> f64 {
    let b = s.as_bytes();
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == ds || (i == ds + 1 && b[ds] == b'.') {
        return 0.0;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let es = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > es {
            i = j;
        }
    }
    s[start..i].parse().unwrap_or(0.0)
}

/// awk's string-to-number: the longest numeric prefix, 0 if none.
fn str_to_num(s: &str) -> f64 {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    let start = i;
    let neg = if i < b.len() && b[i] == b'-' {
        i += 1;
        true
    } else if i < b.len() && b[i] == b'+' {
        i += 1;
        false
    } else {
        false
    };
    let ds = i;
    let mut acc: u64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        if i - ds < 18 {
            acc = acc * 10 + (b[i] - b'0') as u64;
        }
        i += 1;
    }
    let digits = i - ds;
    if digits > 0 && digits <= 18 && (i >= b.len() || !matches!(b[i], b'.' | b'e' | b'E')) {
        let v = acc as f64;
        return if neg { -v } else { v };
    }
    if i < b.len() && b[i] == b'.' {
        let dot_pos = i;
        i += 1;
        let fs = i;
        let mut f_acc = acc;
        let mut sig = digits;
        while i < b.len() && b[i].is_ascii_digit() {
            if sig < 16 {
                f_acc = f_acc * 10 + (b[i] - b'0') as u64;
                sig += 1;
            }
            i += 1;
        }
        let fdigits = i - fs;
        if digits + fdigits > 0
            && sig <= 15
            && fdigits <= 15
            && (i >= b.len() || !matches!(b[i], b'e' | b'E'))
        {
            const POW10: [f64; 16] = [
                1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7,
                1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
            ];
            let v = (f_acc as f64) / POW10[fdigits];
            return if neg { -v } else { v };
        }
        return str_to_num_slow(s, start, ds, dot_pos);
    }
    str_to_num_slow(s, start, ds, i)
}

fn strnum(s: &str) -> Val {
    match looks_numeric(s) {
        Some(n) => Val::StrNum(Rc::new(s.to_string()), n),
        None => Val::Str(Rc::new(s.to_string())),
    }
}

fn fmt_num(n: f64, fmt: &str) -> String {
    if n.is_nan() {
        return if n.is_sign_negative() { "-nan".into() } else { "nan".into() };
    }
    if n.is_infinite() {
        return if n < 0.0 { "-inf".into() } else { "inf".into() };
    }
    if n == 0.0 {
        return "0".into();
    }
    if n == n.trunc() {
        if n.abs() < 9e18 {
            return format!("{}", n as i64);
        }
        return format!("{:.0}", n);
    }
    sprintf(fmt, &[Val::Num(n)]).unwrap_or_else(|_| format!("{}", n))
}

// ===================================================================== sprintf

#[inline]
fn push_spaces(out: &mut String, mut n: usize) {
    const SPACES: &str = "                                                                ";
    while n > 0 {
        let take = n.min(SPACES.len());
        out.push_str(&SPACES[..take]);
        n -= take;
    }
}

#[inline]
fn push_zeros(out: &mut String, mut n: usize) {
    const ZEROS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
    while n > 0 {
        let take = n.min(ZEROS.len());
        out.push_str(&ZEROS[..take]);
        n -= take;
    }
}

#[inline]
fn fmt_u64_stack(mut v: u64, conv: u8, buf: &mut [u8; 24]) -> &str {
    let mut pos = buf.len();
    match conv {
        b'o' => loop {
            pos -= 1;
            buf[pos] = b'0' + (v & 7) as u8;
            v >>= 3;
            if v == 0 { break; }
        },
        b'x' | b'X' => {
            let hex = if conv == b'X' { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
            loop {
                pos -= 1;
                buf[pos] = hex[(v & 15) as usize];
                v >>= 4;
                if v == 0 { break; }
            }
        }
        _ => loop {
            pos -= 1;
            buf[pos] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 { break; }
        },
    }
    // SAFETY: `buf[pos..]` contains only ASCII digits / hex letters.
    unsafe { std::str::from_utf8_unchecked(&buf[pos..]) }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn push_int_formatted(
    out: &mut String,
    v: f64,
    conv: u8,
    flags: u8,
    width: Option<usize>,
    prec: Option<usize>,
) {
    const F_MINUS: u8 = 1;
    const F_PLUS: u8 = 2;
    const F_SPACE: u8 = 4;
    const F_HASH: u8 = 8;
    const F_ZERO: u8 = 16;
    let left = (flags & F_MINUS) != 0;
    let zero = (flags & F_ZERO) != 0 && !left;
    let n = if v.is_finite() { v.trunc() } else { 0.0 };
    let is_unsigned = matches!(conv, b'u' | b'x' | b'X' | b'o');
    let neg = !is_unsigned && n < 0.0;
    let a = n.abs();
    let mut stack_buf = [0u8; 24];
    let big_str;
    let is_zero;
    let digits: &str = if is_unsigned && n < 0.0 {
        let u = (n as i64) as u64;
        is_zero = u == 0;
        if prec == Some(0) && is_zero {
            ""
        } else {
            fmt_u64_stack(u, conv, &mut stack_buf)
        }
    } else {
        is_zero = a == 0.0;
        if prec == Some(0) && is_zero {
            ""
        } else if a < 1e18 {
            fmt_u64_stack(a as u64, conv, &mut stack_buf)
        } else {
            big_str = match conv {
                b'o' => format!("{:o}", a as u64),
                b'x' => format!("{:x}", a as u64),
                b'X' => format!("{:X}", a as u64),
                _ => format!("{:.0}", a),
            };
            big_str.as_str()
        }
    };
    let sign = if neg {
        "-"
    } else if (flags & F_PLUS) != 0 && matches!(conv, b'd' | b'i') {
        "+"
    } else if (flags & F_SPACE) != 0 && matches!(conv, b'd' | b'i') {
        " "
    } else {
        ""
    };
    let prefix = if (flags & F_HASH) != 0 && (!is_zero || (conv == b'o' && digits.is_empty())) {
        match conv {
            b'x' => "0x",
            b'X' => "0X",
            b'o' => "0",
            _ => "",
        }
    } else {
        ""
    };
    let prec_zeros = prec.map_or(0, |p| p.saturating_sub(digits.len()));
    let body_len = sign.len() + prefix.len() + prec_zeros + digits.len();
    let w = width.unwrap_or(0);
    let pad = w.saturating_sub(body_len);
    if zero && prec.is_none() {
        out.push_str(sign);
        out.push_str(prefix);
        push_zeros(out, pad);
        out.push_str(digits);
    } else if left {
        out.push_str(sign);
        out.push_str(prefix);
        push_zeros(out, prec_zeros);
        out.push_str(digits);
        push_spaces(out, pad);
    } else {
        push_spaces(out, pad);
        out.push_str(sign);
        out.push_str(prefix);
        push_zeros(out, prec_zeros);
        out.push_str(digits);
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn push_float_fixed_fast(
    out: &mut String,
    v: f64,
    flags: u8,
    width: Option<usize>,
    prec: usize,
) -> bool {
    const F_MINUS: u8 = 1;
    const F_PLUS: u8 = 2;
    const F_SPACE: u8 = 4;
    const F_HASH: u8 = 8;
    const F_ZERO: u8 = 16;
    const POW10: [f64; 10] = [
        1.0, 10.0, 100.0, 1_000.0, 10_000.0, 100_000.0,
        1_000_000.0, 10_000_000.0, 100_000_000.0, 1_000_000_000.0,
    ];
    const POW10_U64: [u64; 10] = [
        1, 10, 100, 1_000, 10_000, 100_000,
        1_000_000, 10_000_000, 100_000_000, 1_000_000_000,
    ];
    if !v.is_finite() || prec > 9 {
        return false;
    }
    let a = v.abs();
    if a >= 1e13 {
        return false;
    }
    let scaled = a * POW10[prec];
    let fl = scaled.floor();
    // Guard against exact half-way rounding edge cases where `a * 10^p` has a 0.5-ULP rounding shift.
    if ((scaled - fl) - 0.5).abs() < 1e-9 {
        return false;
    }
    let rounded = scaled.round_ties_even() as u64;
    let scale = POW10_U64[prec];
    let int_part = rounded / scale;
    let frac_part = rounded % scale;
    let mut ibuf = [0u8; 24];
    let istr = fmt_u64_stack(int_part, b'u', &mut ibuf);
    let mut fbuf = [0u8; 24];
    let fstr = if prec > 0 { fmt_u64_stack(frac_part, b'u', &mut fbuf) } else { "" };
    let need_dot = prec > 0 || (flags & F_HASH) != 0;
    let sign = if v.is_sign_negative() && !v.is_nan() {
        "-"
    } else if (flags & F_PLUS) != 0 {
        "+"
    } else if (flags & F_SPACE) != 0 {
        " "
    } else {
        ""
    };
    let left = (flags & F_MINUS) != 0;
    let zero = (flags & F_ZERO) != 0 && !left;
    let body_len = sign.len() + istr.len() + usize::from(need_dot) + prec;
    let pad = width.unwrap_or(0).saturating_sub(body_len);
    if zero {
        out.push_str(sign);
        push_zeros(out, pad);
        out.push_str(istr);
        if need_dot { out.push('.'); }
        if prec > 0 {
            push_zeros(out, prec - fstr.len());
            out.push_str(fstr);
        }
    } else if left {
        out.push_str(sign);
        out.push_str(istr);
        if need_dot { out.push('.'); }
        if prec > 0 {
            push_zeros(out, prec - fstr.len());
            out.push_str(fstr);
        }
        push_spaces(out, pad);
    } else {
        push_spaces(out, pad);
        out.push_str(sign);
        out.push_str(istr);
        if need_dot { out.push('.'); }
        if prec > 0 {
            push_zeros(out, prec - fstr.len());
            out.push_str(fstr);
        }
    }
    true
}

fn sprintf(fmt: &str, args: &[Val]) -> Result<String, String> {
    let mut out = String::with_capacity(fmt.len() + 16);
    sprintf_into(fmt, args, &mut out)?;
    Ok(out)
}

fn sprintf_into(fmt: &str, args: &[Val], out: &mut String) -> Result<(), String> {
    let fb = fmt.as_bytes();
    let mut ai = 0usize;
    let mut i = 0usize;
    const F_MINUS: u8 = 1;
    const F_PLUS: u8 = 2;
    const F_SPACE: u8 = 4;
    const F_HASH: u8 = 8;
    const F_ZERO: u8 = 16;
    while i < fb.len() {
        let Some(rel) = memchr::memchr(b'%', &fb[i..]) else {
            out.push_str(&fmt[i..]);
            break;
        };
        if rel > 0 {
            out.push_str(&fmt[i..i + rel]);
            i += rel;
        }
        if fb.get(i + 1) == Some(&b'%') {
            out.push('%');
            i += 2;
            continue;
        }
        let mut j = i + 1;
        // Optional POSIX/gawk positional argument specifier `n$` (1-based)
        let mut pos_arg: Option<usize> = None;
        {
            let mut k = j;
            let mut pval = 0usize;
            while k < fb.len() && fb[k].is_ascii_digit() {
                pval = pval.saturating_mul(10).saturating_add((fb[k] - b'0') as usize);
                k += 1;
            }
            if k > j && k < fb.len() && fb[k] == b'$' && pval > 0 {
                pos_arg = Some(pval - 1);
                j = k + 1;
            }
        }
        let mut flags = 0u8;
        while j < fb.len() {
            match fb[j] {
                b'-' => flags |= F_MINUS,
                b'+' => flags |= F_PLUS,
                b' ' => flags |= F_SPACE,
                b'#' => flags |= F_HASH,
                b'0' => flags |= F_ZERO,
                b'\'' => {}
                _ => break,
            }
            j += 1;
        }
        const MAX_PRINTF_PAD: usize = 1024 * 1024;
        let mut width: Option<usize> = None;
        if j < fb.len() && fb[j] == b'*' {
            j += 1;
            let mut k = j;
            let mut pval = 0usize;
            while k < fb.len() && fb[k].is_ascii_digit() {
                pval = pval.saturating_mul(10).saturating_add((fb[k] - b'0') as usize);
                k += 1;
            }
            let wi = if k > j && k < fb.len() && fb[k] == b'$' && pval > 0 {
                j = k + 1;
                pval - 1
            } else {
                let idx = ai;
                ai += 1;
                idx
            };
            let Some(v) = args.get(wi) else {
                return Err("fatal: not enough arguments to satisfy format string".into());
            };
            let w = num_of(v);
            let w = if w.is_finite() { w as i64 } else { 0 };
            if w < 0 {
                flags |= F_MINUS;
            }
            width = Some((w.unsigned_abs() as usize).min(MAX_PRINTF_PAD));
        } else {
            let s = j;
            let mut val = 0usize;
            while j < fb.len() && fb[j].is_ascii_digit() {
                val = val.saturating_mul(10).saturating_add((fb[j] - b'0') as usize);
                j += 1;
            }
            if j > s {
                width = Some(val.min(MAX_PRINTF_PAD));
            }
        }
        let mut prec: Option<usize> = None;
        if j < fb.len() && fb[j] == b'.' {
            j += 1;
            if j < fb.len() && fb[j] == b'*' {
                j += 1;
                let mut k = j;
                let mut pval = 0usize;
                while k < fb.len() && fb[k].is_ascii_digit() {
                    pval = pval.saturating_mul(10).saturating_add((fb[k] - b'0') as usize);
                    k += 1;
                }
                let pi = if k > j && k < fb.len() && fb[k] == b'$' && pval > 0 {
                    j = k + 1;
                    pval - 1
                } else {
                    let idx = ai;
                    ai += 1;
                    idx
                };
                let Some(v) = args.get(pi) else {
                    return Err("fatal: not enough arguments to satisfy format string".into());
                };
                let p = num_of(v);
                prec = if !p.is_finite() {
                    Some(0)
                } else if p < 0.0 {
                    None
                } else {
                    Some(p.min(MAX_PRINTF_PAD as f64) as usize)
                };
            } else {
                let s = j;
                let mut val = 0usize;
                while j < fb.len() && fb[j].is_ascii_digit() {
                    val = val.saturating_mul(10).saturating_add((fb[j] - b'0') as usize);
                    j += 1;
                }
                prec = Some(if j == s { 0 } else { val.min(MAX_PRINTF_PAD) });
            }
        }
        while j < fb.len() && matches!(fb[j], b'h' | b'l' | b'L' | b'q' | b'j' | b'z' | b't') {
            j += 1;
        }
        if j >= fb.len() {
            out.push_str(&fmt[i..]);
            break;
        }
        let conv = fmt[j..].chars().next().unwrap();
        i = j + conv.len_utf8();
        let left = (flags & F_MINUS) != 0;
        let zero = (flags & F_ZERO) != 0 && !left;
        let next_arg = |pos_arg: Option<usize>, ai: &mut usize| -> Result<&Val, String> {
            let idx = match pos_arg {
                Some(p) => p,
                None => {
                    let cur = *ai;
                    *ai += 1;
                    cur
                }
            };
            args.get(idx).ok_or_else(|| "fatal: not enough arguments to satisfy format string".to_string())
        };
        match conv {
            'd' | 'i' | 'o' | 'x' | 'X' | 'u' => {
                let v = num_of(next_arg(pos_arg, &mut ai)?);
                push_int_formatted(out, v, conv as u8, flags, width, prec);
            }
            's' => {
                let v = next_arg(pos_arg, &mut ai)?;
                let num_tmp;
                let raw: &str = match v {
                    Val::Uninit => "",
                    Val::Str(s) | Val::StrNum(s, _) => s.as_str(),
                    Val::Num(n) => {
                        num_tmp = fmt_num(*n, "%.6g");
                        num_tmp.as_str()
                    }
                };
                let (slice, len) = if raw.is_ascii() {
                    let s = match prec {
                        Some(p) if p < raw.len() => &raw[..p],
                        _ => raw,
                    };
                    (s, s.len())
                } else {
                    match prec {
                        Some(p) => {
                            let mut byte_end = raw.len();
                            let mut cnt = 0usize;
                            for (idx, _) in raw.char_indices() {
                                if cnt == p {
                                    byte_end = idx;
                                    break;
                                }
                                cnt += 1;
                            }
                            (&raw[..byte_end], cnt)
                        }
                        None => (raw, raw.chars().count()),
                    }
                };
                let pad = width.unwrap_or(0).saturating_sub(len);
                if pad == 0 {
                    out.push_str(slice);
                } else if left {
                    out.push_str(slice);
                    push_spaces(out, pad);
                } else {
                    push_spaces(out, pad);
                    out.push_str(slice);
                }
            }
            'e' | 'E' | 'f' | 'F' | 'g' | 'G' | 'a' | 'A' => {
                let v = num_of(next_arg(pos_arg, &mut ai)?);
                let p = prec.unwrap_or(6).min(1024);
                if matches!(conv, 'f' | 'F') && push_float_fixed_fast(out, v, flags, width, p) {
                    continue;
                }
                let upper = matches!(conv, 'F' | 'E' | 'G' | 'A');
                let mut s = if v.is_infinite() {
                    if upper { "INF" } else { "inf" }.to_string()
                } else if v.is_nan() {
                    if upper { "NAN" } else { "nan" }.to_string()
                } else {
                    match conv {
                        'f' | 'F' => format!("{:.*}", p, v.abs()),
                        'e' | 'E' => crate::builtins::c_exp(v.abs(), p, conv == 'E', (flags & F_HASH) != 0),
                        'a' | 'A' => crate::builtins::c_hex_float_f64(v.abs(), prec.map(|x| x.min(1024)), conv == 'A', (flags & F_HASH) != 0),
                        _ => crate::builtins::c_general(v.abs(), p, conv == 'G', (flags & F_HASH) != 0),
                    }
                };
                if (flags & F_HASH) != 0 && p == 0 && matches!(conv, 'f' | 'F') && v.is_finite() {
                    s.push('.');
                }
                let sign = if v.is_sign_negative() && !v.is_nan() {
                    "-"
                } else if (flags & F_PLUS) != 0 {
                    "+"
                } else if (flags & F_SPACE) != 0 {
                    " "
                } else {
                    ""
                };
                let pad = width.unwrap_or(0).saturating_sub(sign.len() + s.len());
                if zero && v.is_finite() {
                    out.push_str(sign);
                    if matches!(conv, 'a' | 'A') && s.len() >= 2 {
                        out.push_str(&s[..2]);
                        push_zeros(out, pad);
                        out.push_str(&s[2..]);
                    } else {
                        push_zeros(out, pad);
                        out.push_str(&s);
                    }
                } else if left {
                    out.push_str(sign);
                    out.push_str(&s);
                    push_spaces(out, pad);
                } else {
                    push_spaces(out, pad);
                    out.push_str(sign);
                    out.push_str(&s);
                }
            }
            'c' => {
                let v = next_arg(pos_arg, &mut ai)?;
                let ch = match v {
                    Val::Num(n) => char::from_u32(*n as u32),
                    Val::StrNum(s, _) | Val::Str(s) => Some(s.chars().next().unwrap_or('\0')),
                    Val::Uninit => Some('\0'),
                };
                let len = usize::from(ch.is_some());
                let pad = width.unwrap_or(0).saturating_sub(len);
                if left {
                    if let Some(c) = ch { out.push(c); }
                    push_spaces(out, pad);
                } else {
                    push_spaces(out, pad);
                    if let Some(c) = ch { out.push(c); }
                }
            }
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    Ok(())
}

fn num_of(v: &Val) -> f64 {
    match v {
        Val::Uninit => 0.0,
        Val::Num(n) | Val::StrNum(_, n) => *n,
        Val::Str(s) => str_to_num(s),
    }
}

fn str_of(v: &Val, convfmt: &str) -> String {
    match v {
        Val::Uninit => String::new(),
        Val::Num(n) => fmt_num(*n, convfmt),
        Val::Str(s) | Val::StrNum(s, _) => s.to_string(),
    }
}

fn cmp_num(op: &str, x: f64, y: f64) -> bool {
    match op {
        "<" => x < y,
        "<=" => x <= y,
        ">" => x > y,
        ">=" => x >= y,
        "==" => x == y,
        _ => x != y,
    }
}

#[inline]
fn cmp_str_icase(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
            let c = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if c != std::cmp::Ordering::Equal {
                return c;
            }
        }
        return a.len().cmp(&b.len());
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

fn truthy(v: &Val) -> bool {
    match v {
        Val::Uninit => false,
        Val::Num(n) => *n != 0.0,
        Val::StrNum(_, n) => *n != 0.0,
        Val::Str(s) => !s.is_empty(),
    }
}

// ===================================================================== runtime

type Arr = Rc<RefCell<OrdMap>>;

thread_local! {
    static NUM_KEYS: Vec<Rc<str>> = (0..=64).map(|i| Rc::from(i.to_string())).collect();
}

#[inline]
fn num_key_rc(i: usize) -> Rc<str> {
    if i <= 64 {
        NUM_KEYS.with(|v| v[i].clone())
    } else {
        Rc::from(i.to_string())
    }
}

/// Regex-free SIMD fast matcher for `PREFIX(CLASS+)SUFFIX` / `PREFIXCLASS+SUFFIX`
/// where `PREFIX` is non-empty literal ASCII, `CLASS` is a positive ASCII character class,
/// and optional `SUFFIX` is literal ASCII whose first byte is not in `CLASS`.
struct AwkPrefixClassCap {
    prefix: Box<[u8]>,
    finder: memchr::memmem::Finder<'static>,
    lut: [bool; 256],
    min_len: usize,
    suffix: Box<[u8]>,
    has_cap: bool,
}

impl AwkPrefixClassCap {
    #[inline]
    fn find_at(&self, sb: &[u8], mut pos: usize) -> Option<(usize, usize)> {
        let pre_len = self.prefix.len();
        let suf_len = self.suffix.len();
        while pos + pre_len <= sb.len() {
            let rel = self.finder.find(&sb[pos..])?;
            let ms = pos + rel;
            let cap_start = ms + pre_len;
            let mut cap_end = cap_start;
            while cap_end < sb.len() && self.lut[sb[cap_end] as usize] {
                cap_end += 1;
            }
            if cap_end - cap_start >= self.min_len
                && (suf_len == 0 || sb[cap_end..].starts_with(&self.suffix))
            {
                return Some((ms, cap_end + suf_len));
            }
            pos = ms + 1;
        }
        None
    }
}

fn parse_awk_prefix_class_cap(src: &str, icase: bool) -> Option<AwkPrefixClassCap> {
    if icase || src.is_empty() || !src.is_ascii() {
        return None;
    }
    let b = src.as_bytes();
    let is_meta = |c: u8| matches!(c, b'^' | b'$' | b'.' | b'[' | b']' | b'(' | b')' | b'|' | b'*' | b'+' | b'?' | b'{' | b'}' | b'\\');
    let mut i = 0usize;
    while i < b.len() && !is_meta(b[i]) {
        i += 1;
    }
    // Check if the last prefix char had a quantifier (`a+`) — reject if next is `*`/`+`/`?`/`{`.
    if i == 0 || i >= b.len() || matches!(b[i], b'*' | b'+' | b'?' | b'{') {
        return None;
    }
    let prefix = b[..i].to_vec();
    let has_cap = if b[i] == b'(' {
        i += 1;
        if i < b.len() && b[i] == b'?' {
            return None;
        }
        true
    } else {
        false
    };
    if i >= b.len() {
        return None;
    }
    let mut lut = [false; 256];
    if b[i] == b'[' {
        i += 1;
        if i >= b.len() || b[i] == b'^' {
            return None;
        }
        let start_c = i;
        while i < b.len() {
            if b[i] == b']' && i > start_c {
                i += 1;
                break;
            }
            if b[i] == b'[' && i + 1 < b.len() && b[i + 1] == b':' {
                // Reject POSIX classes inside brackets here (let regex handle rare [:...:])
                return None;
            }
            if b[i] == b'\\' {
                return None;
            }
            if i + 2 < b.len() && b[i + 1] == b'-' && b[i + 2] != b']' {
                let lo = b[i];
                let hi = b[i + 2];
                if lo > hi || hi >= 0x80 {
                    return None;
                }
                for c in lo..=hi {
                    lut[c as usize] = true;
                }
                i += 3;
            } else {
                lut[b[i] as usize] = true;
                i += 1;
            }
        }
        if b.get(i.wrapping_sub(1)) != Some(&b']') {
            return None;
        }
    } else if b[i] == b'\\' && i + 1 < b.len() {
        match b[i + 1] {
            b'd' => {
                for c in b'0'..=b'9' {
                    lut[c as usize] = true;
                }
            }
            b'w' => {
                for c in b'0'..=b'9' { lut[c as usize] = true; }
                for c in b'A'..=b'Z' { lut[c as usize] = true; }
                for c in b'a'..=b'z' { lut[c as usize] = true; }
                lut[b'_' as usize] = true;
            }
            _ => return None,
        }
        i += 2;
    } else {
        return None;
    }
    let min_len = match b.get(i).copied() {
        Some(b'+') => {
            i += 1;
            1usize
        }
        Some(b'*') => {
            i += 1;
            0usize
        }
        _ => return None,
    };
    if has_cap {
        if b.get(i) != Some(&b')') {
            return None;
        }
        i += 1;
    }
    let suf_start = i;
    while i < b.len() {
        if is_meta(b[i]) {
            return None;
        }
        i += 1;
    }
    let suffix = b[suf_start..].to_vec();
    if let Some(&first_suf) = suffix.first() {
        if lut[first_suf as usize] {
            return None;
        }
    }
    let finder = memchr::memmem::Finder::new(&prefix).into_owned();
    Some(AwkPrefixClassCap {
        prefix: prefix.into_boxed_slice(),
        finder,
        lut,
        min_len,
        suffix: suffix.into_boxed_slice(),
        has_cap,
    })
}

struct AwkRegex {
    re: Regex,
    posix_alts: Option<(usize, Vec<(Regex, Vec<usize>)>)>,
    /// For each branch in `posix_alts`, optional `(first_byte, anchored_re)` used when a
    /// previous branch already matched at `pos` so later branches only check at `pos`.
    anchored_alts: Option<Vec<(Option<u8>, Option<Regex>)>>,
    fixed_cap1: Option<(usize, usize)>,
    /// Two-group fixed-delimiter fast path: `(prefix_len, delim_bytes, suffix_len)` for
    /// `PREFIX(CLASS+)DELIM(INNER2)SUFFIX` where `CLASS` cannot match `DELIM[0]`.
    fixed_cap2: Option<(usize, Vec<u8>, usize)>,
    ascii_class_plus: Option<(Box<[bool; 256]>, bool)>,
    prefix_class_cap: Option<Box<AwkPrefixClassCap>>,
    cap_locs: RefCell<Option<regex::CaptureLocations>>,
}

impl AwkRegex {
    #[inline]
    fn is_match(&self, s: &str) -> bool {
        if let Some(ref pcc) = self.prefix_class_cap {
            return pcc.find_at(s.as_bytes(), 0).is_some();
        }
        self.re.is_match(s)
    }

    #[inline]
    fn find_posix(&self, s: &str) -> Option<(usize, usize)> {
        self.find_at_posix(s, 0)
    }

    #[inline]
    fn find_at_posix(&self, s: &str, pos: usize) -> Option<(usize, usize)> {
        if let Some(ref pcc) = self.prefix_class_cap {
            return pcc.find_at(s.as_bytes(), pos);
        }
        let Some((_, ref alts)) = self.posix_alts else {
            return self.re.find_at(s, pos).map(|m| (m.start(), m.end()));
        };
        let anc = self.anchored_alts.as_deref();
        let mut best: Option<(usize, usize)> = None;
        for (idx, (b, _)) in alts.iter().enumerate() {
            if let Some(cur) = best {
                if cur.0 == pos {
                    if let Some((fb, ref are)) = anc.and_then(|v| v.get(idx)) {
                        if let Some(byte) = fb {
                            if pos >= s.len() || s.as_bytes()[pos] != *byte {
                                continue;
                            }
                        }
                        if let Some(are) = are {
                            if let Some(m) = are.find(&s[pos..]) {
                                let end = pos + m.end();
                                if end > cur.1 {
                                    best = Some((pos, end));
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            if let Some(m) = b.find_at(s, pos) {
                let cand = (m.start(), m.end());
                best = match best {
                    None => Some(cand),
                    Some(cur) if cand.0 < cur.0 || (cand.0 == cur.0 && cand.1 > cur.1) => Some(cand),
                    cur => cur,
                };
            }
        }
        best
    }

    #[inline]
    fn captures_posix_spans(&self, s: &str) -> Option<Vec<Option<(usize, usize)>>> {
        self.captures_at_posix_spans(s, 0)
    }

    #[inline]
    fn captures_at_posix_spans(&self, s: &str, pos: usize) -> Option<Vec<Option<(usize, usize)>>> {
        let Some((total_caps, ref alts)) = self.posix_alts else {
            let mut locs = self.re.capture_locations();
            self.re.captures_read_at(&mut locs, s, pos)?;
            let n = locs.len();
            let mut out = Vec::with_capacity(n);
            for g in 0..n {
                out.push(locs.get(g));
            }
            return Some(out);
        };
        let mut best: Option<Vec<Option<(usize, usize)>>> = None;
        let mut cand: Vec<Option<(usize, usize)>> = vec![None; total_caps];
        for (b, map) in alts {
            let mut locs = b.capture_locations();
            let Some(m) = b.captures_read_at(&mut locs, s, pos) else {
                continue;
            };
            cand.fill(None);
            for (li, &gi) in map.iter().enumerate() {
                cand[gi] = locs.get(li);
            }
            let better = match &best {
                None => true,
                Some(cur) => {
                    let (bs, be) = cur[0].unwrap();
                    if m.start() != bs {
                        m.start() < bs
                    } else if m.end() != be {
                        m.end() > be
                    } else {
                        let n = total_caps.min(cur.len());
                        let mut res = false;
                        for g in 1..n {
                            match (cand[g], cur[g]) {
                                (Some((cs, ce)), Some((os, oe))) if (ce - cs) != (oe - os) => {
                                    res = (ce - cs) > (oe - os);
                                    break;
                                }
                                (Some(_), None) => {
                                    res = true;
                                    break;
                                }
                                (None, Some(_)) => {
                                    res = false;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        res
                    }
                }
            };
            if better {
                best = Some(cand.clone());
            }
        }
        best
    }
}

fn awk_single_fixed_cap1(rust_pat: &str, icase: bool) -> Option<(usize, usize)> {
    if icase {
        return None;
    }
    let bs = rust_pat.as_bytes();
    let mut open = None;
    for (i, &b) in bs.iter().enumerate() {
        if b == b'(' {
            open = Some(i);
            break;
        }
        if b == b'\n' || b"^$.[]|)*+?{}\\".contains(&b) {
            return None;
        }
    }
    let open = open?;
    if bs.get(open + 1) == Some(&b'?') {
        return None;
    }
    let mut i = open + 1;
    let mut in_class = false;
    let mut close = None;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    if bs.get(i + 1) == Some(&b'^') {
                        i += 1;
                    }
                    if bs.get(i + 1) == Some(&b']') {
                        i += 1;
                    }
                }
                b'(' => return None,
                b')' => {
                    close = Some(i);
                    break;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let close = close?;
    let suffix = &bs[close + 1..];
    if suffix.iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    Some((open, suffix.len()))
}

fn awk_two_fixed_cap2(rust_pat: &str, icase: bool) -> Option<(usize, Vec<u8>, usize)> {
    if icase {
        return None;
    }
    let bs = rust_pat.as_bytes();
    let mut open1 = None;
    for (i, &b) in bs.iter().enumerate() {
        if b == b'(' {
            open1 = Some(i);
            break;
        }
        if b == b'\n' || b"^$.[]|)*+?{}\\".contains(&b) {
            return None;
        }
    }
    let open1 = open1?;
    if bs.get(open1 + 1) == Some(&b'?') {
        return None;
    }
    let find_group_close = |start: usize| -> Option<usize> {
        let mut i = start;
        let mut in_class = false;
        while i < bs.len() {
            let b = bs[i];
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_class {
                if b == b']' {
                    in_class = false;
                }
            } else {
                match b {
                    b'[' => {
                        in_class = true;
                        if bs.get(i + 1) == Some(&b'^') {
                            i += 1;
                        }
                        if bs.get(i + 1) == Some(&b']') {
                            i += 1;
                        }
                    }
                    b'(' => return None,
                    b')' => return Some(i),
                    _ => {}
                }
            }
            i += 1;
        }
        None
    };
    let close1 = find_group_close(open1 + 1)?;
    let inner1 = &rust_pat[open1 + 1..close1];
    let (lut1, _) = parse_ascii_class_plus(inner1, false)?;
    let mut open2 = None;
    for (i, &b) in bs.iter().enumerate().skip(close1 + 1) {
        if b == b'(' {
            open2 = Some(i);
            break;
        }
        if b >= 0x80 || b == b'\n' || b"^$.[]|)*+?{}\\".contains(&b) {
            return None;
        }
    }
    let open2 = open2?;
    let delim = &bs[close1 + 1..open2];
    if delim.is_empty() || lut1[delim[0] as usize] {
        return None;
    }
    if bs.get(open2 + 1) == Some(&b'?') {
        return None;
    }
    let close2 = find_group_close(open2 + 1)?;
    let suffix = &bs[close2 + 1..];
    if suffix.iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    Some((open1, delim.to_vec(), suffix.len()))
}

fn alt_required_first_byte(alt: &str, icase: bool) -> Option<u8> {
    if icase {
        return None;
    }
    let mut s = alt;
    // Strip outer grouping parens (top-level `|` was already expanded by `expand_posix_alts`).
    while let Some(rest) = s.strip_prefix('(') {
        if rest.starts_with('?') {
            return None;
        }
        s = rest;
    }
    let bs = s.as_bytes();
    let &b = bs.first()?;
    if b >= 0x80 || b"^$.[]|()*+?{\\".contains(&b) {
        return None;
    }
    if matches!(bs.get(1), Some(b'?' | b'*' | b'{')) {
        return None;
    }
    Some(b)
}

/// Expand AWK/gawk numeric regex escapes (`\xHH` 1-2 hex digits and `\OOO` 1-3 octal digits)
/// before ERE parsing, preserving `\\` so `\\x27` / `\\047` stay escaped.
fn awk_expand_num_escapes(src: &str) -> std::borrow::Cow<'_, str> {
    if !src.contains('\\') {
        return std::borrow::Cow::Borrowed(src);
    }
    let cs: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut raw_bytes: Vec<u8> = Vec::new();
    let flush_raw = |raw: &mut Vec<u8>, out: &mut String| {
        if !raw.is_empty() {
            let decoded = bytes_to_awk_str(raw);
            for ch in decoded.chars() {
                if ch == '\\' {
                    out.push('\\');
                    out.push('\\');
                } else {
                    out.push(ch);
                }
            }
            raw.clear();
        }
    };
    let mut i = 0usize;
    while i < cs.len() {
        if cs[i] == '\\' && i + 1 < cs.len() {
            match cs[i + 1] {
                '\\' => {
                    flush_raw(&mut raw_bytes, &mut out);
                    out.push('\\');
                    out.push('\\');
                    i += 2;
                    continue;
                }
                'x' => {
                    let mut j = i + 2;
                    let mut v = 0u32;
                    let mut k = 0;
                    while k < 2 && j < cs.len() {
                        if let Some(d) = cs[j].to_digit(16) {
                            v = (v << 4) | d;
                            j += 1;
                            k += 1;
                        } else {
                            break;
                        }
                    }
                    if k > 0 {
                        raw_bytes.push((v & 0xff) as u8);
                        i = j;
                        continue;
                    }
                }
                '0'..='7' => {
                    let mut j = i + 1;
                    let mut v = 0u32;
                    let mut k = 0;
                    while k < 3 && j < cs.len() {
                        if let Some(d) = cs[j].to_digit(8) {
                            v = (v << 3) | d;
                            j += 1;
                            k += 1;
                        } else {
                            break;
                        }
                    }
                    raw_bytes.push((v & 0xff) as u8);
                    i = j;
                    continue;
                }
                _ => {}
            }
            flush_raw(&mut raw_bytes, &mut out);
            out.push('\\');
            out.push(cs[i + 1]);
            i += 2;
            continue;
        }
        flush_raw(&mut raw_bytes, &mut out);
        out.push(cs[i]);
        i += 1;
    }
    flush_raw(&mut raw_bytes, &mut out);
    std::borrow::Cow::Owned(out)
}

/// Convert an AWK/gawk ERE (already passed through `awk_expand_num_escapes`) into Rust `regex`
/// syntax. Unlike POSIX `grep`, AWK interprets C/gawk escapes both outside and inside `[...]`
/// (`\a \b \f \n \r \t \v`, `\]`, `\-`, `\^`, `\\`, `\/`) and never treats `[!a]` as negation.
fn awk_ere_to_rust_inner(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut o = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < c.len() {
        match c[i] {
            '\\' if i + 1 < c.len() => {
                match c[i + 1] {
                    '<' | '>' | 'y' => o.push_str("\\b"),
                    'a' => o.push('\x07'),
                    'b' => o.push('\x08'),
                    'f' => o.push('\x0c'),
                    'n' => o.push('\n'),
                    'r' => o.push('\r'),
                    't' => o.push('\t'),
                    'v' => o.push('\x0b'),
                    '/' => o.push('/'),
                    'w' | 'W' | 's' | 'S' | 'd' | 'D' | 'B' | '.' | '^' | '$' | '*' | '+' | '?'
                    | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' => {
                        o.push('\\');
                        o.push(c[i + 1]);
                    }
                    x => o.push(x),
                }
                i += 2;
            }
            '[' => {
                let mut j = i + 1;
                let mut cls = String::from("[");
                if j < c.len() && c[j] == '^' {
                    cls.push('^');
                    j += 1;
                }
                if j < c.len() && c[j] == ']' {
                    cls.push_str("\\]");
                    j += 1;
                }
                let mut closed = false;
                while j < c.len() {
                    if c[j] == ']' {
                        closed = true;
                        j += 1;
                        break;
                    }
                    if c[j] == '\\' && j + 1 < c.len() {
                        let esc = c[j + 1];
                        match esc {
                            'a' => cls.push('\x07'),
                            'b' => cls.push('\x08'),
                            'f' => cls.push('\x0c'),
                            'n' => cls.push('\n'),
                            'r' => cls.push('\r'),
                            't' => cls.push('\t'),
                            'v' => cls.push('\x0b'),
                            ']' => cls.push_str("\\]"),
                            '-' => cls.push_str("\\-"),
                            '^' => cls.push_str("\\^"),
                            '\\' => cls.push_str("\\\\"),
                            '[' | '&' | '~' => {
                                cls.push('\\');
                                cls.push(esc);
                            }
                            other => cls.push(other),
                        }
                        j += 2;
                        continue;
                    }
                    if c[j] == '[' && j + 1 < c.len() && matches!(c[j + 1], ':' | '.' | '=') {
                        let kind = c[j + 1];
                        let mut k = j + 2;
                        while k + 1 < c.len() && !(c[k] == kind && c[k + 1] == ']') {
                            k += 1;
                        }
                        let inner: String = c[j + 2..k.min(c.len())].iter().collect();
                        if kind == ':' {
                            cls.push_str(&format!("[:{}:]", inner));
                        } else {
                            cls.push_str(&regex::escape(&inner));
                        }
                        j = k + 2;
                        continue;
                    }
                    match c[j] {
                        '\\' | '[' | '&' | '~' => {
                            cls.push('\\');
                            cls.push(c[j]);
                        }
                        x => cls.push(x),
                    }
                    j += 1;
                }
                if closed {
                    cls.push(']');
                    o.push_str(&cls);
                    i = j;
                } else {
                    o.push('[');
                    i += 1;
                }
            }
            '{' => {
                let mut j = i + 1;
                while j < c.len() && (c[j].is_ascii_digit() || c[j] == ',') {
                    j += 1;
                }
                if j < c.len() && c[j] == '}' && j > i + 1 && c[i + 1].is_ascii_digit() && !o.is_empty() {
                    o.extend(c[i..=j].iter());
                    i = j + 1;
                } else {
                    o.push_str("\\{");
                    i += 1;
                }
            }
            '}' => {
                o.push_str("\\}");
                i += 1;
            }
            x => {
                o.push(x);
                i += 1;
            }
        }
    }
    o
}

fn awk_ere_to_rust(src: &str) -> String {
    let pre = awk_expand_num_escapes(src);
    awk_ere_to_rust_inner(&pre)
}

fn compile_awk_re(src: &str, icase: bool) -> Result<AwkRegex, String> {
    let pre = awk_expand_num_escapes(src);
    let conv = awk_ere_to_rust_inner(&pre);
    let re = regex::RegexBuilder::new(&conv)
        .case_insensitive(icase)
        .build()
        .map_err(|e| format!("invalid regexp /{}/: {}", src, e.to_string().lines().last().unwrap_or("")))?;
    let (posix_alts, anchored_alts) = if pre.contains('|') {
        if let Some((total_caps, alt_strs)) = crate::applets::grep::expand_posix_alts_caps(&pre, 16) {
            let compiled: Option<Vec<(Regex, Vec<usize>)>> = alt_strs
                .iter()
                .map(|(a, map)| {
                    let rpat = awk_ere_to_rust_inner(a);
                    let bre = regex::RegexBuilder::new(&rpat).case_insensitive(icase).build().ok()?;
                    if bre.captures_len() != map.len() {
                        return None;
                    }
                    Some((bre, map.clone()))
                })
                .collect();
            if let Some(alts) = compiled {
                let anc: Vec<(Option<u8>, Option<Regex>)> = alt_strs
                    .iter()
                    .map(|(a, _)| {
                        let safe = !a.contains('^')
                            && !a.contains("\\b")
                            && !a.contains("\\B")
                            && !a.contains("\\<")
                            && !a.contains("\\>")
                            && !a.contains("\\y");
                        let are = if safe {
                            let rpat = format!(r"\A(?:{})", awk_ere_to_rust_inner(a));
                            regex::RegexBuilder::new(&rpat).case_insensitive(icase).build().ok()
                        } else {
                            None
                        };
                        let fb = if safe { alt_required_first_byte(a, icase) } else { None };
                        (fb, are)
                    })
                    .collect();
                (Some((total_caps, alts)), Some(anc))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let fixed_cap1 = if posix_alts.is_none() {
        awk_single_fixed_cap1(&conv, icase)
    } else {
        None
    };
    let fixed_cap2 = if posix_alts.is_none() && fixed_cap1.is_none() {
        awk_two_fixed_cap2(&conv, icase)
    } else {
        None
    };
    let ascii_class_plus = if posix_alts.is_none() {
        parse_ascii_class_plus(&pre, icase)
    } else {
        None
    };
    let prefix_class_cap = if posix_alts.is_none() {
        parse_awk_prefix_class_cap(&pre, icase).map(Box::new)
    } else {
        None
    };
    Ok(AwkRegex { re, posix_alts, anchored_alts, fixed_cap1, fixed_cap2, ascii_class_plus, prefix_class_cap, cap_locs: RefCell::new(None) })
}

fn parse_csv_fpat(fpat: &str, icase: bool) -> Option<(u8, u8, bool)> {
    // Recognizes canonical gawk CSV FPAT: `([^,]*)|("[^"]+")`, `([^,]+)|("[^"]+")` (either order, with or without parens).
    let (lhs, rhs) = fpat.split_once('|')?;
    if rhs.contains('|') {
        return None;
    }
    fn strip_p(s: &str) -> &str {
        s.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(s)
    }
    let parse_neg = |s: &str| -> Option<(u8, bool)> {
        let bs = strip_p(s).as_bytes();
        if bs.len() != 5 || bs[0] != b'[' || bs[1] != b'^' || bs[3] != b']' {
            return None;
        }
        let allow_empty = match bs[4] {
            b'*' => true,
            b'+' => false,
            _ => return None,
        };
        let sep = bs[2];
        if sep >= 0x80 || matches!(sep, b'^' | b']' | b'\\' | b'-') || (icase && sep.is_ascii_alphabetic()) {
            return None;
        }
        Some((sep, allow_empty))
    };
    let parse_quoted = |s: &str| -> Option<u8> {
        let bs = strip_p(s).as_bytes();
        if bs.len() != 7 || bs[1] != b'[' || bs[2] != b'^' || bs[4] != b']' || bs[5] != b'+' {
            return None;
        }
        let q = bs[0];
        if bs[3] != q || bs[6] != q || q >= 0x80 || matches!(q, b'^' | b']' | b'\\' | b'-') || (icase && q.is_ascii_alphabetic()) {
            return None;
        }
        Some(q)
    };
    if let (Some((sep, ae)), Some(q)) = (parse_neg(lhs), parse_quoted(rhs)) {
        if sep != q {
            return Some((sep, q, ae));
        }
    }
    if let (Some(q), Some((sep, ae))) = (parse_quoted(lhs), parse_neg(rhs)) {
        if sep != q {
            return Some((sep, q, ae));
        }
    }
    None
}

fn parse_ascii_class_plus(pat: &str, icase: bool) -> Option<(Box<[bool; 256]>, bool)> {
    let bs = pat.as_bytes();
    if bs.len() < 4 || bs[0] != b'[' || bs[bs.len() - 2] != b']' || bs[bs.len() - 1] != b'+' {
        return None;
    }
    let mut body = &bs[1..bs.len() - 2];
    let neg = if body.first() == Some(&b'^') {
        body = &body[1..];
        true
    } else {
        false
    };
    if body.is_empty() || body.windows(2).any(|w| w == b"[:") {
        return None;
    }
    if body.iter().any(|&b| b >= 0x80) {
        return None;
    }
    // Parse class atoms (handling common escapes and rejecting unescaped `]` so `[a]+[b]+` fails).
    let mut atoms: Vec<(u8, bool)> = Vec::with_capacity(body.len()); // (byte, escaped)
    let mut i = 0usize;
    while i < body.len() {
        let b = body[i];
        if b == b']' {
            return None;
        }
        if b == b'\\' {
            i += 1;
            let &esc = body.get(i)?;
            let mapped = match esc {
                b'a' => 0x07,
                b'b' => 0x08,
                b'f' => 0x0c,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'v' => 0x0b,
                b'\\' | b'-' | b']' | b'[' | b'^' | b'/' => esc,
                _ => return None,
            };
            atoms.push((mapped, true));
            i += 1;
        } else {
            atoms.push((b, false));
            i += 1;
        }
    }
    let mut lut = Box::new([neg; 256]);
    let fill = !neg;
    let mut k = 0usize;
    while k < atoms.len() {
        if k + 2 < atoms.len() && atoms[k + 1] == (b'-', false) {
            let lo = atoms[k].0;
            let hi = atoms[k + 2].0;
            if lo > hi {
                return None;
            }
            for b in lo..=hi {
                lut[b as usize] = fill;
                if icase && b.is_ascii_alphabetic() {
                    lut[b.to_ascii_lowercase() as usize] = fill;
                    lut[b.to_ascii_uppercase() as usize] = fill;
                }
            }
            k += 3;
        } else {
            let b = atoms[k].0;
            lut[b as usize] = fill;
            if icase && b.is_ascii_alphabetic() {
                lut[b.to_ascii_lowercase() as usize] = fill;
                lut[b.to_ascii_uppercase() as usize] = fill;
            }
            k += 1;
        }
    }
    Some((lut, neg))
}

fn parse_ascii_class_sep(fs: &str, icase: bool) -> Option<(Box<[bool; 256]>, bool)> {
    let bs = fs.as_bytes();
    let (body, is_plus) = if bs.len() >= 4 && bs[0] == b'[' && bs[bs.len() - 2] == b']' && bs[bs.len() - 1] == b'+' {
        (&bs[1..bs.len() - 2], true)
    } else if bs.len() >= 3 && bs[0] == b'[' && bs[bs.len() - 1] == b']' {
        (&bs[1..bs.len() - 1], false)
    } else {
        return None;
    };
    if body.is_empty() || body[0] == b'^' {
        return None;
    }
    if body.iter().any(|&b| b >= 0x80 || b == b'\\' || b == b']') {
        return None;
    }
    if body.windows(2).any(|w| w == b"[:") {
        return None;
    }
    let mut lut = Box::new([false; 256]);
    let mut i = 0usize;
    while i < body.len() {
        if i + 2 < body.len() && body[i + 1] == b'-' {
            let lo = body[i];
            let hi = body[i + 2];
            if lo > hi {
                return None;
            }
            for b in lo..=hi {
                lut[b as usize] = true;
                if icase && b.is_ascii_alphabetic() {
                    lut[b.to_ascii_lowercase() as usize] = true;
                    lut[b.to_ascii_uppercase() as usize] = true;
                }
            }
            i += 3;
        } else {
            let b = body[i];
            lut[b as usize] = true;
            if icase && b.is_ascii_alphabetic() {
                lut[b.to_ascii_lowercase() as usize] = true;
                lut[b.to_ascii_uppercase() as usize] = true;
            }
            i += 1;
        }
    }
    Some((lut, is_plus))
}

#[inline]
fn field_slice_lut_fast<'a>(rec: &'a str, target: usize, lut: &[bool; 256], is_plus: bool) -> &'a str {
    if rec.is_empty() || target == 0 {
        return if target == 0 { rec } else { "" };
    }
    let bs = rec.as_bytes();
    let mut cur = 1usize;
    let mut pos = 0usize;
    while cur < target {
        while pos < bs.len() && !lut[bs[pos] as usize] {
            pos += 1;
        }
        if pos >= bs.len() {
            return "";
        }
        if is_plus {
            while pos < bs.len() && lut[bs[pos] as usize] {
                pos += 1;
            }
        } else {
            pos += 1;
        }
        cur += 1;
    }
    let start = pos;
    while pos < bs.len() && !lut[bs[pos] as usize] {
        pos += 1;
    }
    &rec[start..pos]
}

#[inline]
fn parse_dense_idx(k: &str) -> Option<usize> {
    let b = k.as_bytes();
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    let mut n = 0usize;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (c - b'0') as usize;
    }
    if n < 16_777_216 { Some(n) } else { None }
}

/// Insertion-ordered map (so `for (k in a)` is stable and predictable) with O(n) key iteration
/// (no sorting), FxHash lookups, and a zero-allocation dense integer array fast path for
/// sequential non-negative integer keys `0..N` / `1..=N`.
#[derive(Default)]
struct OrdMap {
    map: HashMap<Rc<str>, usize>,
    entries: Vec<Option<(Rc<str>, Val)>>,
    /// When `> 0`, `entries[0..seq_len]` holds exact contiguous keys `"1".."seq_len"` with no
    /// tombstones, enabling zero-allocation, zero-hash in-place reuse across repeated `split()`.
    seq_len: usize,
    /// When `> 0`, `entries[0..3*match_ngroups]` holds exact contiguous `match(s, r, arr)`
    /// triplets `(i, i\x1cstart, i\x1clength)` for `0..match_ngroups`, enabling zero-hash
    /// in-place reuse across repeated `match()` calls and O(1) `arr[i]` reads.
    match_ngroups: usize,
    /// Monotonic counter incremented on removals/clears so `for (k in a)` skips per-iteration
    /// `contains_key` hash probes when the body does not delete from `a`.
    del_gen: u64,
    /// When `!dense_disabled`, `map` and `entries` are empty and live keys are stored directly
    /// in `dense[i]` for ascending non-negative integer keys `0..dense.len()`.
    dense: Vec<Option<Val>>,
    dense_len: usize,
    dense_disabled: bool,
    /// Zero-copy lazy 1-based `split()` buffer: stores a contiguous copy of the input string and
    /// `(lo, hi)` byte spans so `split($0, a, ",")` avoids per-field `Rc<String>` writes and
    /// `looks_numeric` parsing on unread elements. Materializes into `dense` on any mutation.
    lazy_active: bool,
    lazy_buf: String,
    lazy_spans: Vec<(u32, u32)>,
}

thread_local! {
    static MATCH_DEFAULT_KEYS: [[Rc<str>; 3]; 16] = std::array::from_fn(|i| {
        [
            Rc::from(i.to_string()),
            Rc::from(format!("{}\x1cstart", i)),
            Rc::from(format!("{}\x1clength", i)),
        ]
    });
}

#[inline]
fn match_default_keys(i: usize) -> [Rc<str>; 3] {
    if i < 16 {
        MATCH_DEFAULT_KEYS.with(|tbl| [tbl[i][0].clone(), tbl[i][1].clone(), tbl[i][2].clone()])
    } else {
        [
            Rc::from(i.to_string()),
            Rc::from(format!("{}\x1cstart", i)),
            Rc::from(format!("{}\x1clength", i)),
        ]
    }
}

#[inline]
fn update_val_str(slot: &mut Val, part: &str) {
    if let Val::Str(rc) = slot {
        if let Some(s) = Rc::get_mut(rc) {
            s.clear();
            s.push_str(part);
            return;
        }
    }
    *slot = val_str_ref(part);
}

#[inline]
fn update_val_strnum(slot: &mut Val, part: &str) {
    if let Val::Str(rc) | Val::StrNum(rc, _) = slot {
        if let Some(s) = Rc::get_mut(rc) {
            s.clear();
            s.push_str(part);
            let num = looks_numeric(part);
            match (slot, num) {
                (Val::Str(_), None) => return,
                (Val::StrNum(_, n), Some(v)) => {
                    *n = v;
                    return;
                }
                (slot_ref, Some(v)) => {
                    let Val::Str(owned) = std::mem::replace(slot_ref, Val::Uninit) else { unreachable!() };
                    *slot_ref = Val::StrNum(owned, v);
                    return;
                }
                (slot_ref, None) => {
                    let Val::StrNum(owned, _) = std::mem::replace(slot_ref, Val::Uninit) else { unreachable!() };
                    *slot_ref = Val::Str(owned);
                    return;
                }
            }
        }
    }
    *slot = strnum(part);
}

impl OrdMap {
    #[inline]
    fn materialize_lazy(&mut self) {
        if !self.lazy_active {
            return;
        }
        self.lazy_active = false;
        self.dense_disabled = false;
        self.dense.clear();
        let n = self.lazy_spans.len();
        if n > 0 {
            self.dense.reserve(n + 1);
            self.dense.push(None);
            for &(lo, hi) in &self.lazy_spans {
                self.dense.push(Some(strnum(&self.lazy_buf[lo as usize..hi as usize])));
            }
        }
        self.dense_len = n;
        self.seq_len = n;
    }
    #[inline]
    fn set_lazy_split_byte(&mut self, st: &str, sep: u8) -> usize {
        if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        if !self.lazy_active {
            self.map.clear();
            self.entries.clear();
            self.dense.clear();
            self.dense_len = 0;
            self.dense_disabled = false;
            self.seq_len = 0;
            self.match_ngroups = 0;
        }
        self.lazy_buf.clear();
        self.lazy_buf.push_str(st);
        self.lazy_spans.clear();
        if !st.is_empty() {
            let bs = self.lazy_buf.as_bytes();
            let mut start = 0usize;
            for pos in memchr::memchr_iter(sep, bs) {
                self.lazy_spans.push((start as u32, pos as u32));
                start = pos + 1;
            }
            self.lazy_spans.push((start as u32, bs.len() as u32));
        }
        self.lazy_active = true;
        self.lazy_spans.len()
    }
    #[inline]
    fn set_lazy_split_ws(&mut self, st: &str) -> usize {
        if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        if !self.lazy_active {
            self.map.clear();
            self.entries.clear();
            self.dense.clear();
            self.dense_len = 0;
            self.dense_disabled = false;
            self.seq_len = 0;
            self.match_ngroups = 0;
        }
        self.lazy_buf.clear();
        self.lazy_buf.push_str(st);
        self.lazy_spans.clear();
        let bs = self.lazy_buf.as_bytes();
        let n = bs.len();
        let mut i = 0usize;
        while i < n {
            while i < n && matches!(bs[i], b' ' | b'\t' | b'\n') {
                i += 1;
            }
            if i >= n {
                break;
            }
            let s = i;
            i = memchr::memchr3(b' ', b'\t', b'\n', &bs[i..]).map_or(n, |r| i + r);
            self.lazy_spans.push((s as u32, i as u32));
        }
        self.lazy_active = true;
        self.lazy_spans.len()
    }
    #[inline]
    fn get_lazy_slice(&self, i: usize) -> Option<&str> {
        if i >= 1 && i <= self.lazy_spans.len() {
            let (lo, hi) = self.lazy_spans[i - 1];
            Some(&self.lazy_buf[lo as usize..hi as usize])
        } else {
            None
        }
    }
    fn materialize_dense(&mut self) {
        self.materialize_lazy();
        if self.dense_disabled {
            return;
        }
        self.dense_disabled = true;
        if self.dense_len == 0 {
            self.dense.clear();
            return;
        }
        self.entries.reserve(self.dense_len);
        self.map.reserve(self.dense_len);
        for (i, slot) in self.dense.drain(..).enumerate() {
            if let Some(v) = slot {
                let rk = num_key_rc(i);
                let pos = self.entries.len();
                self.entries.push(Some((rk.clone(), v)));
                self.map.insert(rk, pos);
            }
        }
        self.dense_len = 0;
    }
    #[inline]
    fn len(&self) -> usize {
        if self.lazy_active {
            return self.lazy_spans.len();
        }
        if !self.dense_disabled { self.dense_len } else { self.map.len() }
    }
    #[inline]
    fn get_val(&self, k: &str) -> Option<Val> {
        if self.lazy_active {
            return parse_dense_idx(k).and_then(|i| self.get_lazy_slice(i).map(strnum));
        }
        if !self.dense_disabled {
            return parse_dense_idx(k).and_then(|i| self.dense.get(i).and_then(|o| o.as_ref())).cloned();
        }
        self.map.get(k).and_then(|&i| self.entries[i].as_ref().map(|(_, v)| v.clone()))
    }
    #[inline]
    fn get_num(&self, k: &str) -> Option<f64> {
        if self.lazy_active {
            return parse_dense_idx(k).and_then(|i| self.get_lazy_slice(i).map(str_to_num));
        }
        if !self.dense_disabled {
            return parse_dense_idx(k).and_then(|i| self.dense.get(i).and_then(|o| o.as_ref())).map(num_of);
        }
        self.map.get(k).and_then(|&i| self.entries[i].as_ref().map(|(_, v)| num_of(v)))
    }
    #[inline]
    fn contains_key(&self, k: &str) -> bool {
        if self.lazy_active {
            return parse_dense_idx(k).is_some_and(|i| i >= 1 && i <= self.lazy_spans.len());
        }
        if !self.dense_disabled {
            return parse_dense_idx(k).and_then(|i| self.dense.get(i).and_then(|o| o.as_ref())).is_some();
        }
        self.map.contains_key(k)
    }
    #[inline]
    fn get_int_val(&self, i: usize) -> Option<Val> {
        if self.lazy_active {
            return self.get_lazy_slice(i).map(strnum);
        }
        if !self.dense_disabled {
            return self.dense.get(i).and_then(|o| o.as_ref()).cloned();
        }
        if i < self.match_ngroups {
            return self.entries[i * 3].as_ref().map(|(_, v)| v.clone());
        }
        let mut buf = [0u8; 24];
        let ks = fmt_u64_stack(i as u64, b'u', &mut buf);
        self.map.get(ks).and_then(|&p| self.entries[p].as_ref().map(|(_, v)| v.clone()))
    }
    #[inline]
    fn get_int_num(&self, i: usize) -> Option<f64> {
        if self.lazy_active {
            return self.get_lazy_slice(i).map(str_to_num);
        }
        if !self.dense_disabled {
            return self.dense.get(i).and_then(|o| o.as_ref()).map(num_of);
        }
        if i < self.match_ngroups {
            return self.entries[i * 3].as_ref().map(|(_, v)| num_of(v));
        }
        let mut buf = [0u8; 24];
        let ks = fmt_u64_stack(i as u64, b'u', &mut buf);
        self.map.get(ks).and_then(|&p| self.entries[p].as_ref().map(|(_, v)| num_of(v)))
    }
    #[inline]
    fn contains_int(&self, i: usize) -> bool {
        if self.lazy_active {
            return i >= 1 && i <= self.lazy_spans.len();
        }
        if !self.dense_disabled {
            return self.dense.get(i).and_then(|o| o.as_ref()).is_some();
        }
        if i < self.match_ngroups {
            return self.entries[i * 3].is_some();
        }
        let mut buf = [0u8; 24];
        let ks = fmt_u64_stack(i as u64, b'u', &mut buf);
        self.map.contains_key(ks)
    }
    #[inline]
    fn set_int(&mut self, i: usize, v: Val) {
        self.materialize_lazy();
        self.seq_len = 0;
        self.match_ngroups = 0;
        if !self.dense_disabled {
            if i < self.dense.len() {
                if self.dense[i].is_some() {
                    self.dense[i] = Some(v);
                    return;
                }
                self.materialize_dense();
            } else if i < 16_777_216 && (i <= self.dense.len() + 64 || i <= self.dense_len.saturating_mul(4) + 64) {
                if i > self.dense.len() {
                    self.dense.resize_with(i, || None);
                }
                self.dense.push(Some(v));
                self.dense_len += 1;
                return;
            } else {
                self.materialize_dense();
            }
        }
        let mut buf = [0u8; 24];
        let ks = fmt_u64_stack(i as u64, b'u', &mut buf);
        self.set_str(ks, v);
    }
    #[inline]
    fn set_str(&mut self, k: &str, v: Val) {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(k) {
            if let Some(ref mut e) = self.entries[i] {
                e.1 = v;
                return;
            }
        }
        let rk: Rc<str> = Rc::from(k);
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), v)));
        self.map.insert(rk, idx);
    }
    #[inline]
    fn clear(&mut self) {
        if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        self.lazy_active = false;
        self.lazy_spans.clear();
        self.map.clear();
        self.entries.clear();
        self.seq_len = 0;
        self.match_ngroups = 0;
        self.dense.clear();
        self.dense_len = 0;
        self.dense_disabled = false;
    }
    #[inline]
    fn clear_for_match(&mut self) {
        if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        self.lazy_active = false;
        self.lazy_spans.clear();
        self.map.clear();
        self.entries.clear();
        self.seq_len = 0;
        self.match_ngroups = 0;
        self.dense.clear();
        self.dense_len = 0;
        self.dense_disabled = true;
    }
    /// Populate `match(s, r, arr)` with default `SUBSEP = "\x1c"` when all groups `0..groups.len()`
    /// matched. Reuses existing `entries` slots and `Rc<String>` buffers in-place with zero hashing.
    #[inline]
    fn set_match_groups_default(&mut self, groups: &[(&str, f64, f64)]) {
        let n = groups.len();
        if self.dense_disabled && self.match_ngroups == n && self.entries.len() == n * 3 {
            for (i, &(txt, gs, gl)) in groups.iter().enumerate() {
                let base = i * 3;
                if let Some((_, ref mut slot)) = self.entries[base] {
                    update_val_strnum(slot, txt);
                }
                if let Some((_, ref mut slot)) = self.entries[base + 1] {
                    *slot = Val::Num(gs);
                }
                if let Some((_, ref mut slot)) = self.entries[base + 2] {
                    *slot = Val::Num(gl);
                }
            }
            return;
        }
        self.clear_for_match();
        let need = n * 3;
        if self.entries.capacity() < need {
            self.entries.reserve(need - self.entries.len());
        }
        if self.map.capacity() < need {
            self.map.reserve(need - self.map.len());
        }
        for (i, &(txt, gs, gl)) in groups.iter().enumerate() {
            let [k0, ks, kl] = match_default_keys(i);
            let b = self.entries.len();
            self.entries.push(Some((k0.clone(), strnum(txt))));
            self.map.insert(k0, b);
            self.entries.push(Some((ks.clone(), Val::Num(gs))));
            self.map.insert(ks, b + 1);
            self.entries.push(Some((kl.clone(), Val::Num(gl))));
            self.map.insert(kl, b + 2);
        }
        self.match_ngroups = n;
    }
    #[inline]
    fn prepare_seq(&mut self) -> usize {
        if self.lazy_active {
            self.lazy_active = false;
            self.lazy_spans.clear();
            self.del_gen = self.del_gen.wrapping_add(1);
        } else if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        self.match_ngroups = 0;
        if self.dense_disabled {
            self.map.clear();
            self.entries.clear();
            self.dense.clear();
            self.dense_len = 0;
            self.dense_disabled = false;
            self.seq_len = 0;
        } else if self.seq_len == 0 && !self.dense.is_empty() {
            self.dense.clear();
            self.dense_len = 0;
        }
        self.seq_len
    }
    #[inline]
    fn put_seq_part(&mut self, idx: usize, prev_seq: usize, part: &str) {
        if idx == 0 && self.dense.is_empty() {
            self.dense.push(None);
        }
        if idx < prev_seq {
            let slot = self.dense[idx + 1].as_mut().unwrap();
            update_val_strnum(slot, part);
        } else {
            self.dense.push(Some(strnum(part)));
        }
    }
    #[inline]
    fn put_seq_str(&mut self, idx: usize, prev_seq: usize, s: &str) {
        if idx == 0 && self.dense.is_empty() {
            self.dense.push(None);
        }
        if idx < prev_seq {
            let slot = self.dense[idx + 1].as_mut().unwrap();
            update_val_str(slot, s);
        } else {
            self.dense.push(Some(val_str_ref(s)));
        }
    }
    #[inline]
    fn put_seq_val(&mut self, idx: usize, prev_seq: usize, v: Val) {
        if idx == 0 && self.dense.is_empty() {
            self.dense.push(None);
        }
        if idx < prev_seq {
            self.dense[idx + 1] = Some(v);
        } else {
            self.dense.push(Some(v));
        }
    }
    #[inline]
    fn finish_seq(&mut self, cnt: usize, prev_seq: usize) {
        if cnt == 0 {
            self.dense.clear();
        } else if cnt < prev_seq {
            self.dense.truncate(cnt + 1);
        }
        self.dense_len = cnt;
        self.seq_len = cnt;
    }
    #[inline]
    fn prepare_seq0(&mut self) -> usize {
        if self.lazy_active {
            self.lazy_active = false;
            self.lazy_spans.clear();
            self.del_gen = self.del_gen.wrapping_add(1);
        } else if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        self.match_ngroups = 0;
        self.seq_len = 0;
        if self.dense_disabled {
            self.map.clear();
            self.entries.clear();
            self.dense.clear();
            self.dense_len = 0;
            self.dense_disabled = false;
            return 0;
        }
        if self.dense_len == self.dense.len() {
            self.dense_len
        } else {
            self.dense.clear();
            self.dense_len = 0;
            0
        }
    }
    #[inline]
    fn put_seq0_str(&mut self, idx: usize, prev_len: usize, s: &str) {
        if idx < prev_len {
            let slot = self.dense[idx].as_mut().unwrap();
            update_val_str(slot, s);
        } else {
            self.dense.push(Some(val_str_ref(s)));
        }
    }
    #[inline]
    fn finish_seq0(&mut self, cnt: usize, prev_len: usize) {
        if cnt < prev_len {
            self.dense.truncate(cnt);
        }
        self.dense_len = cnt;
        self.seq_len = 0;
    }
    #[inline]
    fn set_rc(&mut self, rk: Rc<str>, v: Val) {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(rk.as_ref()) {
            if let Some(ref mut e) = self.entries[i] {
                e.1 = v;
                return;
            }
        }
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), v)));
        self.map.insert(rk, idx);
    }
    #[inline]
    fn set(&mut self, k: String, v: Val) {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(k.as_str()) {
            if let Some(ref mut e) = self.entries[i] {
                e.1 = v;
                return;
            }
        }
        let rk: Rc<str> = Rc::from(k);
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), v)));
        self.map.insert(rk, idx);
    }
    #[inline]
    fn update_num_int(&mut self, i: usize, op: &str, r: f64) -> EResult<f64> {
        self.materialize_lazy();
        self.seq_len = 0;
        self.match_ngroups = 0;
        if !self.dense_disabled {
            if let Some(Some(v)) = self.dense.get_mut(i) {
                let old = num_of(v);
                let nv = arith(op, old, r)?;
                *v = Val::Num(nv);
                return Ok(nv);
            }
            let nv = arith(op, 0.0, r)?;
            self.set_int(i, Val::Num(nv));
            return Ok(nv);
        }
        let mut buf = [0u8; 24];
        let ks = fmt_u64_stack(i as u64, b'u', &mut buf);
        self.update_num(ks, op, r)
    }
    #[inline]
    fn update_num(&mut self, k: &str, op: &str, r: f64) -> EResult<f64> {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(k) {
            if let Some(ref mut e) = self.entries[i] {
                let old = num_of(&e.1);
                let nv = arith(op, old, r)?;
                e.1 = Val::Num(nv);
                return Ok(nv);
            }
        }
        let nv = arith(op, 0.0, r)?;
        let rk: Rc<str> = Rc::from(k);
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), Val::Num(nv))));
        self.map.insert(rk, idx);
        Ok(nv)
    }
    #[inline]
    fn remove(&mut self, k: &str) {
        self.materialize_lazy();
        self.seq_len = 0;
        self.match_ngroups = 0;
        if !self.dense_disabled {
            if let Some(i) = parse_dense_idx(k) {
                if i < self.dense.len() && self.dense[i].take().is_some() {
                    self.dense_len -= 1;
                    self.del_gen = self.del_gen.wrapping_add(1);
                }
            }
            return;
        }
        if let Some(i) = self.map.remove(k) {
            self.entries[i] = None;
            self.del_gen = self.del_gen.wrapping_add(1);
        }
    }
    /// `m[k] += d` for a numeric step: (old, new) value; the key is copied only when it is new
    #[inline]
    fn add_num(&mut self, k: &str, d: f64) -> (f64, f64) {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(k) {
            if let Some(ref mut e) = self.entries[i] {
                if let Val::Num(ref mut x) = e.1 {
                    let old = *x;
                    let nv = old + d;
                    *x = nv;
                    return (old, nv);
                }
                let old = num_of(&e.1);
                e.1 = Val::Num(old + d);
                return (old, old + d);
            }
        }
        let rk: Rc<str> = Rc::from(k);
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), Val::Num(d))));
        self.map.insert(rk, idx);
        (0.0, d)
    }
    fn append_parts(&mut self, k: &str, parts: &[&str], cf: &str) -> Val {
        if !self.dense_disabled {
            self.materialize_dense();
        }
        self.seq_len = 0;
        self.match_ngroups = 0;
        if let Some(&i) = self.map.get(k) {
            if let Some(ref mut e) = self.entries[i] {
                append_val_in_place(&mut e.1, parts, cf);
                return e.1.clone();
            }
        }
        let total: usize = parts.iter().map(|s| s.len()).sum();
        let mut s = String::with_capacity(total);
        for p in parts {
            s.push_str(p);
        }
        let v = val_str(s);
        let rk: Rc<str> = Rc::from(k);
        let idx = self.entries.len();
        self.entries.push(Some((rk.clone(), v.clone())));
        self.map.insert(rk, idx);
        v
    }
    fn keys_with_idx(&self) -> Vec<(Rc<str>, usize)> {
        if self.lazy_active {
            return (1..=self.lazy_spans.len()).map(|i| (num_key_rc(i), usize::MAX)).collect();
        }
        if !self.dense_disabled {
            let mut out = Vec::with_capacity(self.dense_len);
            for (i, slot) in self.dense.iter().enumerate() {
                if slot.is_some() {
                    out.push((num_key_rc(i), usize::MAX));
                }
            }
            return out;
        }
        let mut out = Vec::with_capacity(self.map.len());
        for (idx, e) in self.entries.iter().enumerate() {
            if let Some((k, _)) = e {
                out.push((k.clone(), idx));
            }
        }
        out
    }
    fn to_entries_with_idx(&self) -> Vec<(Rc<str>, Val, usize)> {
        if self.lazy_active {
            return self
                .lazy_spans
                .iter()
                .enumerate()
                .map(|(i, &(lo, hi))| (num_key_rc(i + 1), strnum(&self.lazy_buf[lo as usize..hi as usize]), usize::MAX))
                .collect();
        }
        if !self.dense_disabled {
            let mut out = Vec::with_capacity(self.dense_len);
            for (i, slot) in self.dense.iter().enumerate() {
                if let Some(v) = slot {
                    out.push((num_key_rc(i), v.clone(), usize::MAX));
                }
            }
            return out;
        }
        let mut out = Vec::with_capacity(self.map.len());
        for (idx, e) in self.entries.iter().enumerate() {
            if let Some((k, v)) = e {
                out.push((k.clone(), v.clone(), idx));
            }
        }
        out
    }
    fn to_entries_vec(&self) -> Vec<(Rc<str>, Val)> {
        if self.lazy_active {
            return self
                .lazy_spans
                .iter()
                .enumerate()
                .map(|(i, &(lo, hi))| (num_key_rc(i + 1), strnum(&self.lazy_buf[lo as usize..hi as usize])))
                .collect();
        }
        if !self.dense_disabled {
            let mut out = Vec::with_capacity(self.dense_len);
            for (i, slot) in self.dense.iter().enumerate() {
                if let Some(v) = slot {
                    out.push((num_key_rc(i), v.clone()));
                }
            }
            return out;
        }
        self.entries.iter().filter_map(|e| e.clone()).collect()
    }
    fn to_vals_vec(&self) -> Vec<Val> {
        if self.lazy_active {
            return self
                .lazy_spans
                .iter()
                .map(|&(lo, hi)| strnum(&self.lazy_buf[lo as usize..hi as usize]))
                .collect();
        }
        if !self.dense_disabled {
            let mut out = Vec::with_capacity(self.dense_len);
            for slot in &self.dense {
                if let Some(v) = slot {
                    out.push(v.clone());
                }
            }
            return out;
        }
        let mut out = Vec::with_capacity(self.map.len());
        for e in &self.entries {
            if let Some((_, v)) = e {
                out.push(v.clone());
            }
        }
        out
    }
    fn set_from_1based_vals(&mut self, vals: Vec<Val>) {
        if self.len() > 0 {
            self.del_gen = self.del_gen.wrapping_add(1);
        }
        self.lazy_active = false;
        self.lazy_spans.clear();
        self.seq_len = 0;
        self.match_ngroups = 0;
        self.entries.clear();
        self.map.clear();
        self.dense.clear();
        let n = vals.len();
        if n == 0 {
            self.dense_len = 0;
            self.dense_disabled = false;
            return;
        }
        if n < 16_777_216 {
            self.dense.reserve(n + 1);
            self.dense.push(None);
            for v in vals {
                self.dense.push(Some(v));
            }
            self.dense_len = n;
            self.dense_disabled = false;
        } else {
            self.dense_len = 0;
            self.dense_disabled = true;
            for (i, v) in vals.into_iter().enumerate() {
                self.set((i + 1).to_string(), v);
            }
        }
    }
}

fn append_val_in_place(v: &mut Val, parts: &[&str], cf: &str) {
    let extra: usize = parts.iter().map(|p| p.len()).sum();
    match v {
        Val::Str(rc) => {
            let s = Rc::make_mut(rc);
            s.reserve(extra);
            for p in parts {
                s.push_str(p);
            }
        }
        Val::StrNum(rc, _) => {
            let mut moved = Rc::clone(rc);
            *v = Val::Uninit; // drop old ref so strong_count can be 1
            let s = Rc::make_mut(&mut moved);
            s.reserve(extra);
            for p in parts {
                s.push_str(p);
            }
            *v = Val::Str(moved);
        }
        Val::Uninit => {
            let mut s = String::with_capacity(extra);
            for p in parts {
                s.push_str(p);
            }
            *v = Val::Str(Rc::new(s));
        }
        Val::Num(n) => {
            let mut s = fmt_num(*n, cf);
            s.reserve(extra);
            for p in parts {
                s.push_str(p);
            }
            *v = Val::Str(Rc::new(s));
        }
    }
}

fn flatten_concat<'b>(e: &'b Expr, out: &mut Vec<&'b Expr>) {
    match e {
        Expr::Concat(a, b) => {
            flatten_concat(a, out);
            flatten_concat(b, out);
        }
        _ => out.push(e),
    }
}

fn func_expr_pure(e: &Expr, f: &Func, prog: &Program, pure: &[bool]) -> bool {
    match e {
        Expr::Num(_) | Expr::Str(_) | Expr::Ere(_) | Expr::Var(..) => true,
        Expr::Field(a) | Expr::Group(a) | Expr::Not(a) | Expr::Neg(a) | Expr::Plus(a) => {
            func_expr_pure(a, f, prog, pure)
        }
        Expr::Bin(_, a, b)
        | Expr::Cmp(_, a, b)
        | Expr::Concat(a, b)
        | Expr::Match(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b) => func_expr_pure(a, f, prog, pure) && func_expr_pure(b, f, prog, pure),
        Expr::Cond(a, b, c) => {
            func_expr_pure(a, f, prog, pure)
                && func_expr_pure(b, f, prog, pure)
                && func_expr_pure(c, f, prog, pure)
        }
        // Reading an array element auto-vivifies missing keys in AWK, so disallow any array indexing.
        Expr::Index(..) => false,
        Expr::In(idx, _) => idx.iter().all(|x| func_expr_pure(x, f, prog, pure)),
        Expr::Assign(_, lv, rhs) => {
            matches!(&**lv, Expr::Var(v, _) if !special_scalar(v) && f.param_index(v).is_some())
                && func_expr_pure(rhs, f, prog, pure)
        }
        Expr::Incr(_, _, lv) => {
            matches!(&**lv, Expr::Var(v, _) if !special_scalar(v) && f.param_index(v).is_some())
        }
        Expr::Builtin(name, args) => {
            !matches!(
                name.as_str(),
                "sub"
                    | "gsub"
                    | "split"
                    | "patsplit"
                    | "match"
                    | "asort"
                    | "asorti"
                    | "system"
                    | "close"
                    | "fflush"
                    | "rand"
                    | "srand"
            ) && args.iter().all(|x| func_expr_pure(x, f, prog, pure))
        }
        Expr::Call(name, args, _) => {
            if name == "\u{0}list" {
                args.iter().all(|x| func_expr_pure(x, f, prog, pure))
            } else {
                prog.func_idx.get(name).is_some_and(|&idx| pure[idx])
                    && args.iter().all(|x| func_expr_pure(x, f, prog, pure))
            }
        }
        Expr::IndirectCall(..) | Expr::Getline(..) => false,
    }
}

fn func_stmt_pure(s: &Stmt, f: &Func, prog: &Program, pure: &[bool]) -> bool {
    match s {
        Stmt::Expr(e) => func_expr_pure(e, f, prog, pure),
        Stmt::Return(opt) => opt.as_ref().map_or(true, |e| func_expr_pure(e, f, prog, pure)),
        Stmt::Break | Stmt::Continue => true,
        Stmt::Block(v) => v.iter().all(|st| func_stmt_pure(st, f, prog, pure)),
        Stmt::If(c, a, b) => {
            func_expr_pure(c, f, prog, pure)
                && func_stmt_pure(a, f, prog, pure)
                && b.as_ref().map_or(true, |x| func_stmt_pure(x, f, prog, pure))
        }
        Stmt::While(c, b) => func_expr_pure(c, f, prog, pure) && func_stmt_pure(b, f, prog, pure),
        Stmt::Do(b, c) => func_stmt_pure(b, f, prog, pure) && func_expr_pure(c, f, prog, pure),
        Stmt::For(i, c, st, b) => {
            i.as_ref().map_or(true, |x| func_stmt_pure(x, f, prog, pure))
                && c.as_ref().map_or(true, |x| func_expr_pure(x, f, prog, pure))
                && st.as_ref().map_or(true, |x| func_stmt_pure(x, f, prog, pure))
                && func_stmt_pure(b, f, prog, pure)
        }
        Stmt::ForIn(v, _, b) => {
            !special_scalar(v) && f.param_index(v).is_some() && func_stmt_pure(b, f, prog, pure)
        }
        Stmt::Switch(e, arms) => {
            func_expr_pure(e, f, prog, pure)
                && arms.iter().all(|(_, stmts)| stmts.iter().all(|st| func_stmt_pure(st, f, prog, pure)))
        }
        Stmt::Print(..)
        | Stmt::Printf(..)
        | Stmt::Next
        | Stmt::NextFile
        | Stmt::Exit(..)
        | Stmt::Delete(..) => false,
    }
}

/// Conservative fixed-point purity summary for user-defined functions: a function is pure
/// only if it performs no I/O, no global/field/array mutations, and only calls pure helpers.
fn compute_func_purity(prog: &Program) -> Vec<bool> {
    let n = prog.funcs.len();
    let mut pure = vec![true; n];
    loop {
        let mut changed = false;
        for i in 0..n {
            if pure[i] && !func_stmt_pure(&prog.funcs[i].1.body, &prog.funcs[i].1, prog, &pure) {
                pure[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    pure
}

fn expr_can_mutate(e: &Expr, prog: &Program) -> bool {
    match e {
        Expr::Num(_) | Expr::Str(_) | Expr::Ere(_) | Expr::Var(..) => false,
        Expr::Field(a) | Expr::Group(a) | Expr::Not(a) | Expr::Neg(a) | Expr::Plus(a) => {
            expr_can_mutate(a, prog)
        }
        Expr::Bin(_, a, b)
        | Expr::Cmp(_, a, b)
        | Expr::Concat(a, b)
        | Expr::Match(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b) => expr_can_mutate(a, prog) || expr_can_mutate(b, prog),
        Expr::Cond(a, b, c) => {
            expr_can_mutate(a, prog) || expr_can_mutate(b, prog) || expr_can_mutate(c, prog)
        }
        Expr::Index(_, idx, _) | Expr::In(idx, _) => idx.iter().any(|x| expr_can_mutate(x, prog)),
        Expr::Builtin(name, args) => {
            matches!(
                name.as_str(),
                "sub" | "gsub" | "split" | "patsplit" | "match" | "asort" | "asorti" | "system" | "close" | "fflush" | "rand" | "srand"
            ) || args.iter().any(|x| expr_can_mutate(x, prog))
        }
        Expr::Call(name, args, _) => {
            if name == "\u{0}list" {
                args.iter().any(|x| expr_can_mutate(x, prog))
            } else {
                !prog.func_idx.get(name).is_some_and(|&i| prog.func_pure[i])
                    || args.iter().any(|x| expr_can_mutate(x, prog))
            }
        }
        Expr::Assign(..) | Expr::Incr(..) | Expr::Getline(..) | Expr::IndirectCall(..) => true,
    }
}

#[inline]
fn val_as_str<'v>(v: &'v Val, cf: &str, tmp: &'v mut String) -> &'v str {
    match v {
        Val::Uninit => "",
        Val::Str(s) | Val::StrNum(s, _) => s.as_str(),
        Val::Num(n) => {
            *tmp = fmt_num(*n, cf);
            tmp.as_str()
        }
    }
}

#[inline]
fn cell_num(c: &Cell) -> f64 {
    match c {
        Cell::Scalar(Val::Num(x) | Val::StrNum(_, x)) => *x,
        Cell::Scalar(Val::Str(s)) => str_to_num(s),
        _ => 0.0,
    }
}

fn expr_simple_eq(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Var(x, _), Expr::Var(y, _)) => x == y,
        (Expr::Num(x), Expr::Num(y)) => x.to_bits() == y.to_bits(),
        (Expr::Str(x), Expr::Str(y)) => x == y,
        (Expr::Field(x), Expr::Field(y)) => expr_simple_eq(x, y),
        _ => false,
    }
}

#[derive(Clone)]
enum Cell {
    Untyped,
    Scalar(Val),
    Array(Arr),
}

/// Global variables: values in a Vec (AST nodes cache their index, see `Slot`), names in a
/// map for lookups by name. A name, once it has a slot, keeps it (nothing is ever removed;
/// a missing name and an uninitialized scalar behave the same everywhere).
#[derive(Default)]
struct Globals {
    idx: HashMap<String, u32>,
    vals: Vec<Cell>,
}

impl Globals {
    fn get(&self, k: &str) -> Option<&Cell> {
        self.idx.get(k).map(|&i| &self.vals[i as usize])
    }
    fn get_mut(&mut self, k: &str) -> Option<&mut Cell> {
        match self.idx.get(k) {
            Some(&i) => Some(&mut self.vals[i as usize]),
            None => None,
        }
    }
    fn insert(&mut self, k: String, c: Cell) {
        let i = self.slot_of(&k);
        self.vals[i] = c;
    }
    /// the slot for `k`, created (untyped) if needed
    fn slot_of(&mut self, k: &str) -> usize {
        if let Some(&i) = self.idx.get(k) {
            return i as usize;
        }
        let i = self.vals.len();
        self.idx.insert(k.to_string(), i as u32);
        self.vals.push(Cell::Untyped);
        i
    }
}

/// Slots of the special variables read per record (fixed at start-up, see `run`).
#[derive(Default, Clone, Copy)]
struct Specials {
    nr: usize,
    fnr: usize,
    fs: usize,
    fpat: usize,
    fieldwidths: usize,
    ignorecase: usize,
    rs: usize,
    rt: usize,
    ofs: usize,
    ors: usize,
    convfmt: usize,
    ofmt: usize,
    subsep: usize,
    rstart: usize,
    rlength: usize,
    procinfo: usize,
}

enum Ctl {
    Next,
    NextFile,
    Exit(i32),
    Return(Val),
    Break,
    Continue,
    Err(String),
}

type EResult<T> = Result<T, Ctl>;

enum OutTarget {
    Stdout,
    Stderr,
    Stream(usize),
}

enum OutStream {
    File(std::io::BufWriter<std::fs::File>),
    Cmd(crate::proc::Child, std::fs::File),
}

enum AwkRd {
    File(std::io::BufReader<std::fs::File>),
    Mem(std::io::Cursor<Vec<u8>>),
}

impl std::io::Read for AwkRd {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            AwkRd::File(r) => r.read(buf),
            AwkRd::Mem(c) => c.read(buf),
        }
    }
}

impl std::io::BufRead for AwkRd {
    #[inline]
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            AwkRd::File(r) => r.fill_buf(),
            AwkRd::Mem(c) => c.fill_buf(),
        }
    }
    #[inline]
    fn consume(&mut self, amt: usize) {
        match self {
            AwkRd::File(r) => r.consume(amt),
            AwkRd::Mem(c) => c.consume(amt),
        }
    }
}

enum AwkOut<'a> {
    File(std::io::BufWriter<&'a std::fs::File>),
    Mem(Vec<u8>),
}

impl std::io::Write for AwkOut<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            AwkOut::File(w) => w.write(buf),
            AwkOut::Mem(v) => {
                v.extend_from_slice(buf);
                Ok(buf.len())
            }
        }
    }
    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            AwkOut::File(w) => w.write_all(buf),
            AwkOut::Mem(v) => {
                v.extend_from_slice(buf);
                Ok(())
            }
        }
    }
    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            AwkOut::File(w) => w.flush(),
            AwkOut::Mem(_) => Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
enum PrintfPart {
    Lit(usize, usize),
    Pct,
    Str,
    Int { conv: u8, flags: u8, width: Option<usize>, prec: Option<usize> },
    Float { flags: u8, width: Option<usize>, prec: usize },
}

fn compile_printf_simple(fmt: &str) -> Option<Vec<PrintfPart>> {
    const F_MINUS: u8 = 1;
    const F_PLUS: u8 = 2;
    const F_SPACE: u8 = 4;
    const F_HASH: u8 = 8;
    const F_ZERO: u8 = 16;
    let fb = fmt.as_bytes();
    let mut parts = Vec::with_capacity(8);
    let mut i = 0usize;
    while i < fb.len() {
        let Some(rel) = memchr::memchr(b'%', &fb[i..]) else {
            parts.push(PrintfPart::Lit(i, fb.len()));
            break;
        };
        if rel > 0 {
            parts.push(PrintfPart::Lit(i, i + rel));
            i += rel;
        }
        let mut j = i + 1;
        if j >= fb.len() {
            return None;
        }
        if fb[j] == b'%' {
            parts.push(PrintfPart::Pct);
            i = j + 1;
            continue;
        }
        if fb[j] == b's' {
            parts.push(PrintfPart::Str);
            i = j + 1;
            continue;
        }
        let mut flags = 0u8;
        while j < fb.len() {
            match fb[j] {
                b'-' => flags |= F_MINUS,
                b'+' => flags |= F_PLUS,
                b' ' => flags |= F_SPACE,
                b'#' => flags |= F_HASH,
                b'0' => flags |= F_ZERO,
                b'\'' => {}
                _ => break,
            }
            j += 1;
        }
        let ws = j;
        let mut wval = 0usize;
        while j < fb.len() && fb[j].is_ascii_digit() {
            wval = wval.saturating_mul(10).saturating_add((fb[j] - b'0') as usize);
            j += 1;
        }
        let width = if j > ws { Some(wval.min(1024 * 1024)) } else { None };
        let mut prec: Option<usize> = None;
        if j < fb.len() && fb[j] == b'.' {
            j += 1;
            let ps = j;
            let mut pval = 0usize;
            while j < fb.len() && fb[j].is_ascii_digit() {
                pval = pval.saturating_mul(10).saturating_add((fb[j] - b'0') as usize);
                j += 1;
            }
            prec = Some(if j == ps { 0 } else { pval.min(1024 * 1024) });
        }
        if j >= fb.len() || !matches!(fb[j], b'd' | b'i' | b'u' | b'x' | b'X' | b'o' | b'f' | b'F') {
            return None;
        }
        let conv = fb[j];
        i = j + 1;
        if matches!(conv, b'f' | b'F') {
            parts.push(PrintfPart::Float { flags, width, prec: prec.unwrap_or(6).min(1024) });
        } else {
            parts.push(PrintfPart::Int { conv, flags, width, prec });
        }
    }
    Some(parts)
}

#[inline]
fn expr_is_pure_leaf(e: &Expr) -> bool {
    match e {
        Expr::Num(_) | Expr::Str(_) | Expr::Var(..) => true,
        Expr::Field(fe) => matches!(**fe, Expr::Num(_) | Expr::Var(..)),
        _ => false,
    }
}

struct AwkInput {
    rd: AwkRd,
    pending: String,
    pos: usize,
    eof: bool,
}

impl AwkInput {
    fn new(f: std::fs::File, cap: usize) -> Self {
        Self {
            rd: AwkRd::File(std::io::BufReader::with_capacity(cap, f)),
            pending: String::new(),
            pos: 0,
            eof: false,
        }
    }
    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            rd: AwkRd::Mem(std::io::Cursor::new(bytes)),
            pending: String::new(),
            pos: 0,
            eof: false,
        }
    }
}

enum InStream {
    File(AwkInput),
    Cmd(crate::proc::Child, AwkInput),
}

struct Frame {
    func: Rc<Func>,
    cells: Vec<Cell>,
}

impl Frame {
    #[inline]
    fn get_mut(&mut self, name: &str) -> Option<&mut Cell> {
        let i = self.func.param_index(name)?;
        self.cells.get_mut(i)
    }
}

struct Interp<'a> {
    prog: &'a Program,
    regs: Vec<Rc<AwkRegex>>,
    dyn_re: crate::applets::grep::BoundedReCache<Rc<AwkRegex>>,
    globals: Globals,
    sp: Specials,
    frames: Vec<Frame>,
    frame_pool: Vec<Vec<Cell>>,
    fields: Vec<String>, // fields[0] = $0
    fields_valid: bool,
    record_valid: bool,
    /// Incremental zero-copy byte spans into `fields[0]` for single-byte `FS` when `!fields_valid`.
    field_spans: Vec<(u32, u32)>,
    span_cursor: usize,
    span_fs: Option<u8>,
    span_done: bool,
    field_mode: u8, // 0 = FS, 1 = FPAT, 2 = FIELDWIDTHS
    nf: usize,
    out: Option<AwkOut<'a>>,
    mem_stdin: Option<Vec<u8>>,
    outs: Vec<(String, OutStream)>,
    ins: Vec<(String, InStream)>,
    io: &'a Io,
    cwd: std::path::PathBuf,
    env_override: Option<Vec<(String, String)>>,
    // main input
    argv_idx: usize,
    any_file_opened: bool,
    stdin_fallback_done: bool,
    cur: Option<AwkInput>,
    file_active: bool,
    rec_buf: Vec<u8>,
    fmt_buf: String,
    fmt_args: Vec<Val>,
    fmt_cache: Option<(String, Option<Vec<PrintfPart>>)>,
    sub_buf: String,
    fpat_cache: Option<(String, bool, Rc<AwkRegex>, Option<(u8, u8, bool)>)>,
    fs_cache: Option<(String, bool, Rc<AwkRegex>, Option<(Box<[bool; 256]>, bool)>)>,
    patsplit_cache: Option<(String, bool, Rc<AwkRegex>, Option<(Box<[bool; 256]>, bool)>)>,
    fw_cache: Option<(String, Vec<(usize, Option<usize>)>)>,
    rs_cache: Option<(String, bool, Rc<Regex>)>,
    /// Active `for (k in arr)` hint: `(var_raw_slot, frame_depth, arr_ptr, entries_idx)`.
    forin_hint: Option<(u32, usize, usize, usize)>,
    range_on: Vec<bool>,
    rand_seed: f64,
    rng: u64,
    exiting: Option<i32>,
    open_err: bool,
    broken: bool,
}

fn special_scalar(name: &str) -> bool {
    matches!(name, "NF" | "NR" | "FNR" | "FS" | "FPAT" | "FIELDWIDTHS" | "IGNORECASE" | "OFS" | "ORS" | "RS" | "RT" | "SUBSEP" | "RSTART" | "RLENGTH" | "FILENAME" | "ERRNO" | "CONVFMT" | "OFMT")
}

impl<'a> Interp<'a> {
    #[inline]
    fn invalidate_fields(&mut self) {
        self.fields_valid = false;
        self.field_spans.clear();
        self.span_cursor = 0;
        self.span_done = false;
    }

    #[inline]
    fn on_special_raw_write(&mut self, raw: u32) {
        if raw <= self.sp.rs as u32 {
            self.on_special_raw_write_cold(raw as usize);
        }
    }

    #[cold]
    #[inline(never)]
    fn on_special_raw_write_cold(&mut self, i: usize) {
        if i == self.sp.ofs && !self.record_valid {
            self.rebuild_record();
        } else if i == self.sp.rs {
            self.span_fs = None;
        } else if i == self.sp.fs || i == self.sp.fpat || i == self.sp.fieldwidths {
            if !self.fields_valid && !self.fields.is_empty() {
                self.split_fields();
            }
            self.field_mode = if i == self.sp.fs { 0 } else if i == self.sp.fpat { 1 } else { 2 };
            self.span_fs = None;
        }
    }

    fn flush_out_buf(&mut self) -> std::io::Result<()> {
        if let Some(w) = self.out.as_mut() { w.flush() } else { Ok(()) }
    }

    fn write_out_pair(&mut self, s: &str, ors: &str) -> std::io::Result<()> {
        if let Some(w) = self.out.as_mut() {
            write_awk_str(w, s)?;
            write_awk_str(w, ors)?;
        }
        Ok(())
    }

    fn err(&self, msg: &str) {
        self.io.errf(format_args!("awk: {}\n", msg));
    }

    fn get_var(&mut self, name: &str) -> Val {
        if name == "NF" {
            self.split_fields();
            return Val::Num(self.nf as f64);
        }
        if let Some(f) = self.frames.last_mut() {
            if let Some(c) = f.get_mut(name) {
                return match c {
                    Cell::Untyped => {
                        *c = Cell::Scalar(Val::Uninit);
                        Val::Uninit
                    }
                    Cell::Scalar(v) => v.clone(),
                    Cell::Array(_) => Val::Uninit,
                };
            }
        }
        let i = self.globals.slot_of(name);
        match &mut self.globals.vals[i] {
            Cell::Untyped => {
                self.globals.vals[i] = Cell::Scalar(Val::Uninit);
                Val::Uninit
            }
            Cell::Scalar(v) => v.clone(),
            Cell::Array(_) => Val::Uninit,
        }
    }

    /// Resolve an AST `Slot` once: local param (with `LOCAL_BIT`) if inside a function with
    /// that parameter, else its global `Globals::vals` index.
    #[inline]
    fn resolve_slot(&mut self, name: &str, slot: &Slot) -> u32 {
        let c = slot.0.get();
        if c != u32::MAX {
            return c;
        }
        let v = if let Some(fr) = self.frames.last() {
            if let Some(pi) = fr.func.param_index(name) {
                LOCAL_BIT | (pi as u32)
            } else {
                self.globals.slot_of(name) as u32
            }
        } else {
            self.globals.slot_of(name) as u32
        };
        slot.0.set(v);
        v
    }

    #[inline]
    fn cell_at(&self, raw: u32) -> &Cell {
        if (raw & LOCAL_BIT) != 0 {
            &self.frames.last().unwrap().cells[(raw & !LOCAL_BIT) as usize]
        } else {
            &self.globals.vals[raw as usize]
        }
    }

    #[inline]
    fn cell_at_mut(&mut self, raw: u32) -> &mut Cell {
        if (raw & LOCAL_BIT) != 0 {
            &mut self.frames.last_mut().unwrap().cells[(raw & !LOCAL_BIT) as usize]
        } else {
            &mut self.globals.vals[raw as usize]
        }
    }

    /// a Var node: cached local parameter slot or global slot in O(1)
    #[inline]
    fn get_var_at(&mut self, name: &str, slot: &Slot) -> EResult<Val> {
        if name == "NF" {
            let n = self.count_nf();
            return Ok(Val::Num(n as f64));
        }
        let raw = self.resolve_slot(name, slot);
        let c = self.cell_at_mut(raw);
        match c {
            Cell::Untyped => {
                *c = Cell::Scalar(Val::Uninit);
                Ok(Val::Uninit)
            }
            Cell::Scalar(v) => Ok(v.clone()),
            Cell::Array(_) => Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", name))),
        }
    }

    #[inline]
    fn set_var_at(&mut self, name: &str, slot: &Slot, v: Val) -> EResult<()> {
        if name == "NF" {
            self.set_var(name, v);
            return Ok(());
        }
        let raw = self.resolve_slot(name, slot);
        if matches!(self.cell_at(raw), Cell::Array(_)) {
            return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", name)));
        }
        if (raw & LOCAL_BIT) != 0 {
            self.frames.last_mut().unwrap().cells[(raw & !LOCAL_BIT) as usize] = Cell::Scalar(v);
            return Ok(());
        }
        let i = raw as usize;
        if i == self.sp.ofs && !self.record_valid {
            self.rebuild_record();
        }
        if i == self.sp.rs {
            self.span_fs = None;
        }
        if i == self.sp.fs || i == self.sp.fpat || i == self.sp.fieldwidths {
            // Mutating FS/FPAT/FIELDWIDTHS mid-record only affects subsequent records (gawk).
            if !self.fields_valid && !self.fields.is_empty() {
                self.split_fields();
            }
            self.field_mode = if i == self.sp.fs { 0 } else if i == self.sp.fpat { 1 } else { 2 };
            self.span_fs = None;
        }
        self.globals.vals[i] = Cell::Scalar(v);
        Ok(())
    }

    #[inline]
    fn get_array_at(&mut self, name: &str, slot: &Slot) -> EResult<Arr> {
        let raw = self.resolve_slot(name, slot);
        let c = self.cell_at_mut(raw);
        match c {
            Cell::Array(a) => Ok(a.clone()),
            Cell::Untyped => {
                let a: Arr = Rc::new(RefCell::new(OrdMap::default()));
                *c = Cell::Array(a.clone());
                Ok(a)
            }
            Cell::Scalar(_) => Err(Ctl::Err(format!("fatal: attempt to use scalar `{}' as an array", name))),
        }
    }

    /// a special variable's string value by its fixed slot (FS, RS, OFS, ORS per record)
    fn sget_slot(&self, i: usize) -> Rc<String> {
        match &self.globals.vals[i] {
            Cell::Scalar(Val::Str(s)) | Cell::Scalar(Val::StrNum(s, _)) => s.clone(),
            Cell::Untyped | Cell::Scalar(Val::Uninit) | Cell::Array(_) => Rc::new(String::new()),
            Cell::Scalar(v) => {
                let cf = self.convfmt();
                Rc::new(str_of(v, &cf))
            }
        }
    }

    /// CONVFMT, shared (no copy per use)
    fn convfmt(&self) -> Rc<String> {
        self.fmt_slot(self.sp.convfmt)
    }

    fn ofmt(&self) -> Rc<String> {
        self.fmt_slot(self.sp.ofmt)
    }

    fn fmt_slot(&self, i: usize) -> Rc<String> {
        match self.globals.vals.get(i) {
            Some(Cell::Scalar(Val::Str(s))) | Some(Cell::Scalar(Val::StrNum(s, _))) => s.clone(),
            Some(Cell::Scalar(v)) => Rc::new(str_of(v, "%.6g")),
            _ => Rc::new("%.6g".to_string()),
        }
    }

    fn set_var(&mut self, name: &str, v: Val) {
        if name == "NF" {
            self.split_fields();
            let raw = num_of(&v);
            let n = if raw.is_finite() && raw > 0.0 {
                (raw as usize).min(1_000_000)
            } else {
                0
            };
            self.fields.resize(n + 1, String::new());
            self.nf = n;
            self.rebuild_record();
            return;
        }
        if let Some(f) = self.frames.last_mut() {
            if let Some(c) = f.get_mut(name) {
                *c = Cell::Scalar(v);
                return;
            }
        }
        if name == "OFS" && !self.record_valid {
            self.rebuild_record();
        }
        if name == "RS" {
            self.span_fs = None;
        }
        if matches!(name, "FS" | "FPAT" | "FIELDWIDTHS") {
            if !self.fields_valid && !self.fields.is_empty() {
                self.split_fields();
            }
            self.field_mode = match name {
                "FS" => 0,
                "FPAT" => 1,
                _ => 2,
            };
            self.span_fs = None;
        }
        if let Some(c) = self.globals.get_mut(name) {
            *c = Cell::Scalar(v);
            return;
        }
        self.globals.insert(name.to_string(), Cell::Scalar(v));
    }

    fn get_array(&mut self, name: &str) -> EResult<Arr> {
        if let Some(f) = self.frames.last_mut() {
            if let Some(c) = f.get_mut(name) {
                return match c {
                    Cell::Array(a) => Ok(a.clone()),
                    Cell::Untyped => {
                        let a: Arr = Rc::new(RefCell::new(OrdMap::default()));
                        *c = Cell::Array(a.clone());
                        Ok(a)
                    }
                    Cell::Scalar(_) => Err(Ctl::Err(format!("fatal: attempt to use scalar `{}' as an array", name))),
                };
            }
        }
        match self.globals.get(name) {
            Some(Cell::Array(a)) => Ok(a.clone()),
            None | Some(Cell::Untyped) => {
                let a: Arr = Rc::new(RefCell::new(OrdMap::default()));
                self.globals.insert(name.to_string(), Cell::Array(a.clone()));
                Ok(a)
            }
            Some(Cell::Scalar(_)) => Err(Ctl::Err(format!("fatal: attempt to use scalar `{}' as an array", name))),
        }
    }

    #[inline]
    fn icase(&self) -> bool {
        match self.globals.vals.get(self.sp.ignorecase) {
            Some(Cell::Scalar(v)) => truthy(v),
            _ => false,
        }
    }

    fn regex(&mut self, src: &str) -> Result<Rc<AwkRegex>, Ctl> {
        let ic = self.icase();
        if let Some(r) = self.dyn_re.get(src, ic) {
            return Ok(r);
        }
        let r = Rc::new(compile_awk_re(src, ic).map_err(Ctl::Err)?);
        self.dyn_re.insert(src, ic, r.clone());
        Ok(r)
    }

    fn eval_match(&mut self, neg: bool, a: &Expr, b: &Expr) -> EResult<bool> {
        if let Expr::Ere(i) = b {
            let pat_s = self.prog.regexes[*i].as_str();
            let ic = self.icase();
            if let Some(sr) = crate::applets::grep::parse_simple_re(pat_s) {
                let m = self.with_expr_str(a, |hay| sr.is_match(hay, ic))?;
                if let Some(hit) = m {
                    return Ok(hit != neg);
                }
            }
            let re = self.reg_at(*i)?;
            let matched = self.with_expr_str(a, |hay| re.is_match(hay))?;
            return Ok(matched != neg);
        }
        let x = self.eval(a)?;
        let htmp;
        let hay = match &x {
            Val::Uninit => "",
            Val::Str(s) | Val::StrNum(s, _) => s.as_str(),
            Val::Num(n) => {
                let cf = self.convfmt();
                htmp = fmt_num(*n, &cf);
                htmp.as_str()
            }
        };
        let bv = self.eval(b)?;
        let ptmp;
        let pat = match &bv {
            Val::Uninit => "",
            Val::Str(s) | Val::StrNum(s, _) => s.as_str(),
            Val::Num(n) => {
                let cf = self.convfmt();
                ptmp = fmt_num(*n, &cf);
                ptmp.as_str()
            }
        };
        let ic = self.icase();
        let matched = if let Some(sr) = crate::applets::grep::parse_simple_re(pat) {
            if let Some(m) = sr.is_match(hay, ic) {
                m
            } else {
                self.regex(pat)?.is_match(hay)
            }
        } else {
            self.regex(pat)?.is_match(hay)
        };
        Ok(matched != neg)
    }

    #[inline]
    fn ere_matches_record(&mut self, i: usize) -> EResult<bool> {
        self.ensure_record();
        let pat_s = self.prog.regexes[i].as_str();
        let ic = self.icase();
        if let Some(sr) = crate::applets::grep::parse_simple_re(pat_s) {
            if let Some(hit) = sr.is_match(&self.fields[0], ic) {
                return Ok(hit);
            }
        }
        let r = self.reg_at(i)?;
        Ok(r.is_match(&self.fields[0]))
    }

    fn reg_at(&mut self, i: usize) -> EResult<Rc<AwkRegex>> {
        if !self.icase() {
            return Ok(self.regs[i].clone());
        }
        let src = self.prog.regexes[i].as_str();
        self.regex(src)
    }

    fn re_of(&mut self, e: &Expr) -> EResult<Rc<AwkRegex>> {
        if let Expr::Ere(i) = e {
            return self.reg_at(*i);
        }
        let v = self.eval(e)?;
        let cf = self.convfmt();
        let s = str_of(&v, &cf);
        self.regex(&s)
    }

    // ---------------------------------------------------------------- fields

    fn set_record(&mut self, s: String) {
        // keep the old field strings: the next split reuses their buffers
        if self.fields.is_empty() {
            self.fields.push(s);
        } else {
            self.fields[0] = s;
        }
        self.invalidate_fields();
        self.record_valid = true;
    }

    #[cold]
    #[inline(never)]
    fn split_alt_mode(&mut self, rec: &str) -> Option<Vec<String>> {
        if self.field_mode == 1 {
            let fpat = self.sget_slot(self.sp.fpat);
            if fpat.is_empty() {
                return None;
            }
            if rec.is_empty() {
                return Some(Vec::new());
            }
            let Ok(r) = self.regex(&fpat) else {
                return Some(vec![rec.to_string()]);
            };
            let mut out = Vec::new();
            let mut pos = 0usize;
            while pos <= rec.len() {
                match r.find_at_posix(rec, pos) {
                    Some((ms, me)) => {
                        out.push(rec[ms..me].to_string());
                        if me > ms {
                            pos = me;
                        } else if pos < rec.len() {
                            pos += rec[pos..].chars().next().map_or(1, char::len_utf8);
                        } else {
                            break;
                        }
                    }
                    None => break,
                }
            }
            return Some(out);
        }
        let fw = self.sget_slot(self.sp.fieldwidths);
        if fw.trim().is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        let mut chars = rec.chars();
        for tok in fw.split_whitespace() {
            if chars.as_str().is_empty() {
                break;
            }
            let (skip_s, width_s) = match tok.split_once(':') {
                Some((s, w)) => (Some(s), w),
                None => (None, tok),
            };
            if let Some(ss) = skip_s {
                let skip: usize = ss.parse().unwrap_or(0);
                for _ in 0..skip {
                    if chars.next().is_none() {
                        break;
                    }
                }
                if chars.as_str().is_empty() {
                    break;
                }
            }
            if width_s == "*" {
                parts.push(chars.as_str().to_string());
                break;
            }
            let w: usize = match width_s.parse() {
                Ok(n) if n > 0 => n,
                _ => break,
            };
            let start = chars.as_str();
            let mut consumed = 0usize;
            for _ in 0..w {
                match chars.next() {
                    Some(ch) => consumed += ch.len_utf8(),
                    None => break,
                }
            }
            parts.push(start[..consumed].to_string());
        }
        Some(parts)
    }

    #[inline]
    fn get_cached_fpat(&mut self, fpat: &str, ic: bool) -> Option<(Rc<AwkRegex>, Option<(u8, u8, bool)>)> {
        if let Some((ref cf, cic, ref re, csv)) = self.fpat_cache {
            if cic == ic && cf == fpat {
                return Some((re.clone(), csv));
            }
        }
        let re = self.regex(fpat).ok()?;
        let csv = parse_csv_fpat(fpat, ic);
        self.fpat_cache = Some((fpat.to_string(), ic, re.clone(), csv));
        Some((re, csv))
    }

    #[inline]
    fn get_cached_fs(&mut self, fs: &str, ic: bool) -> Option<(Rc<AwkRegex>, bool)> {
        if let Some((ref cf, cic, ref re, ref lut)) = self.fs_cache {
            if cic == ic && cf == fs {
                return Some((re.clone(), lut.is_some()));
            }
        }
        let re = self.regex(fs).ok()?;
        let lut = parse_ascii_class_sep(fs, ic);
        let has_lut = lut.is_some();
        self.fs_cache = Some((fs.to_string(), ic, re.clone(), lut));
        Some((re, has_lut))
    }

    #[inline]
    fn get_cached_patsplit(&mut self, pat: &str, ic: bool) -> EResult<(Rc<AwkRegex>, bool)> {
        if let Some((ref cp, cic, ref re, ref lut)) = self.patsplit_cache {
            if cic == ic && cp == pat {
                return Ok((re.clone(), lut.is_some()));
            }
        }
        let re = self.regex(pat)?;
        let lut = parse_ascii_class_plus(pat, ic);
        let has_lut = lut.is_some();
        self.patsplit_cache = Some((pat.to_string(), ic, re.clone(), lut));
        Ok((re, has_lut))
    }

    #[inline]
    fn get_cached_rs(&mut self, rs: &str, ic: bool) -> Option<Rc<Regex>> {
        if let Some((ref cr, cic, ref re)) = self.rs_cache {
            if cic == ic && cr == rs {
                return Some(re.clone());
            }
        }
        let re = Rc::new(compile_re(rs, ic).ok()?);
        self.rs_cache = Some((rs.to_string(), ic, re.clone()));
        Some(re)
    }

    #[inline]
    fn ensure_fw_cache(&mut self, fw: &str) -> bool {
        if self.fw_cache.as_ref().is_some_and(|(s, _)| s == fw) {
            return !self.fw_cache.as_ref().unwrap().1.is_empty();
        }
        let mut specs: Vec<(usize, Option<usize>)> = Vec::new();
        for tok in fw.split_whitespace() {
            let (skip_s, width_s) = match tok.split_once(':') {
                Some((s, w)) => (Some(s), w),
                None => (None, tok),
            };
            let skip = skip_s.map_or(0, |ss| ss.parse::<usize>().unwrap_or(0));
            if width_s == "*" {
                specs.push((skip, None));
                break;
            }
            match width_s.parse::<usize>() {
                Ok(n) if n > 0 => specs.push((skip, Some(n))),
                _ => break,
            }
        }
        let non_empty = !specs.is_empty();
        self.fw_cache = Some((fw.to_string(), specs));
        non_empty
    }

    /// Fast zero-copy field count when only `NF` is read (avoids copying `$1..$NF` into `self.fields`).
    /// Leaves `self.fields_valid == false` so subsequent `$k` accesses still split lazily.
    fn count_nf(&mut self) -> usize {
        if self.fields_valid {
            return self.nf;
        }
        if self.field_mode == 0 {
            let rs_empty = match &self.globals.vals[self.sp.rs] {
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => s.is_empty(),
                _ => self.sget_slot(self.sp.rs).is_empty(),
            };
            if !rs_empty {
                let fs_rc: Option<Rc<String>> = match &self.globals.vals[self.sp.fs] {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(s.clone()),
                    _ => None,
                };
                let fs_owned;
                let fs: &str = match &fs_rc {
                    Some(rc) => rc.as_str(),
                    None => {
                        fs_owned = self.sget_slot(self.sp.fs);
                        &fs_owned
                    }
                };
                let bs = self.fields[0].as_bytes();
                if fs == " " {
                    if bs.is_empty() {
                        return 0;
                    }
                    let mut n = 0usize;
                    let mut i = 0usize;
                    while i < bs.len() {
                        while i < bs.len() && matches!(bs[i], b' ' | b'\t' | b'\n') {
                            i += 1;
                        }
                        if i >= bs.len() {
                            break;
                        }
                        n += 1;
                        match memchr::memchr3(b' ', b'\t', b'\n', &bs[i..]) {
                            Some(rel) => i += rel + 1,
                            None => break,
                        }
                    }
                    return n;
                }
                if !self.icase() && fs.len() == 1 && !"^$.[]|()*+?{}\\ ".contains(fs) {
                    if bs.is_empty() {
                        return 0;
                    }
                    return memchr::memchr_iter(fs.as_bytes()[0], bs).count() + 1;
                }
            }
        }
        self.split_fields();
        self.nf
    }

    fn split_fields(&mut self) {
        if self.fields_valid {
            return;
        }
        let rec = std::mem::take(&mut self.fields[0]);
        if self.field_mode == 1 {
            let ic = self.icase();
            let fpat_rc: Option<Rc<String>> = match &self.globals.vals[self.sp.fpat] {
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(s.clone()),
                _ => None,
            };
            let fpat_owned;
            let fpat: &str = match &fpat_rc {
                Some(rc) => rc.as_str(),
                None => {
                    fpat_owned = self.sget_slot(self.sp.fpat);
                    &fpat_owned
                }
            };
            if !fpat.is_empty() {
                let mut n = 0usize;
                if !rec.is_empty() {
                    if let Some((r, csv_fast)) = self.get_cached_fpat(fpat, ic) {
                        let fields = &mut self.fields;
                        if let Some((sep, quote, allow_empty)) = csv_fast {
                            let bs = rec.as_bytes();
                            let mut pos = 0usize;
                            let mut prev_nonempty = false;
                            while pos < bs.len() {
                                let b = bs[pos];
                                if b == sep {
                                    if allow_empty {
                                        if prev_nonempty {
                                            prev_nonempty = false;
                                        } else {
                                            n += 1;
                                            if n < fields.len() {
                                                fields[n].clear();
                                            } else {
                                                fields.push(String::new());
                                            }
                                        }
                                    } else {
                                        prev_nonempty = false;
                                    }
                                    pos += 1;
                                    continue;
                                }
                                let unq_end = memchr::memchr(sep, &bs[pos..]).map_or(bs.len(), |r| pos + r);
                                let q_end = if b == quote && pos + 1 < bs.len() && bs[pos + 1] != quote {
                                    memchr::memchr(quote, &bs[pos + 1..]).map_or(0, |r| pos + 1 + r + 1)
                                } else {
                                    0
                                };
                                let end = unq_end.max(q_end);
                                n += 1;
                                let part = &rec[pos..end];
                                if n < fields.len() {
                                    let f = &mut fields[n];
                                    f.clear();
                                    f.push_str(part);
                                } else {
                                    fields.push(part.to_string());
                                }
                                prev_nonempty = end > pos;
                                pos = end;
                            }
                            if allow_empty && !prev_nonempty {
                                n += 1;
                                if n < fields.len() {
                                    fields[n].clear();
                                } else {
                                    fields.push(String::new());
                                }
                            }
                        } else {
                            let mut pos = 0usize;
                            let mut prev_nonempty = false;
                            let mut last_end = 0usize;
                            while pos <= rec.len() {
                                match r.find_at_posix(&rec, pos) {
                                    Some((ms, me)) => {
                                        if ms == me && prev_nonempty && ms == last_end {
                                            prev_nonempty = false;
                                            if pos < rec.len() {
                                                pos += rec[pos..].chars().next().map_or(1, char::len_utf8);
                                                continue;
                                            } else {
                                                break;
                                            }
                                        }
                                        n += 1;
                                        let part = &rec[ms..me];
                                        if n < fields.len() {
                                            let f = &mut fields[n];
                                            f.clear();
                                            f.push_str(part);
                                        } else {
                                            fields.push(part.to_string());
                                        }
                                        prev_nonempty = me > ms;
                                        last_end = me;
                                        if me > ms {
                                            pos = me;
                                        } else if pos < rec.len() {
                                            pos += rec[pos..].chars().next().map_or(1, char::len_utf8);
                                        } else {
                                            break;
                                        }
                                    }
                                    None => break,
                                }
                            }
                        }
                    } else {
                        n = 1;
                        if 1 < self.fields.len() {
                            self.fields[1].clear();
                            self.fields[1].push_str(&rec);
                        } else {
                            self.fields.push(rec.clone());
                        }
                    }
                }
                self.fields.truncate(n + 1);
                self.fields[0] = rec;
                self.nf = n;
                self.fields_valid = true;
                return;
            }
        } else if self.field_mode == 2 {
            let fw_rc: Option<Rc<String>> = match &self.globals.vals[self.sp.fieldwidths] {
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(s.clone()),
                _ => None,
            };
            let fw_owned;
            let fw: &str = match &fw_rc {
                Some(rc) => rc.as_str(),
                None => {
                    fw_owned = self.sget_slot(self.sp.fieldwidths);
                    &fw_owned
                }
            };
            if !fw.trim().is_empty() && self.ensure_fw_cache(fw) {
                let specs = &self.fw_cache.as_ref().unwrap().1;
                let fields = &mut self.fields;
                let mut n = 0usize;
                if rec.is_ascii() {
                    let len = rec.len();
                    let mut pos = 0usize;
                    for &(skip, width) in specs {
                        pos = pos.saturating_add(skip);
                        if pos >= len {
                            break;
                        }
                        let end = match width {
                            None => len,
                            Some(w) => pos.saturating_add(w).min(len),
                        };
                        n += 1;
                        let part = &rec[pos..end];
                        if n < fields.len() {
                            let f = &mut fields[n];
                            f.clear();
                            f.push_str(part);
                        } else {
                            fields.push(part.to_string());
                        }
                        pos = end;
                        if width.is_none() {
                            break;
                        }
                    }
                } else {
                    let mut chars = rec.chars();
                    for &(skip, width) in specs {
                        if chars.as_str().is_empty() {
                            break;
                        }
                        for _ in 0..skip {
                            if chars.next().is_none() {
                                break;
                            }
                        }
                        if chars.as_str().is_empty() {
                            break;
                        }
                        let part = match width {
                            None => {
                                let rem = chars.as_str();
                                n += 1;
                                if n < fields.len() {
                                    let f = &mut fields[n];
                                    f.clear();
                                    f.push_str(rem);
                                } else {
                                    fields.push(rem.to_string());
                                }
                                break;
                            }
                            Some(w) => {
                                let start = chars.as_str();
                                let mut consumed = 0usize;
                                for _ in 0..w {
                                    match chars.next() {
                                        Some(ch) => consumed += ch.len_utf8(),
                                        None => break,
                                    }
                                }
                                &start[..consumed]
                            }
                        };
                        n += 1;
                        if n < fields.len() {
                            let f = &mut fields[n];
                            f.clear();
                            f.push_str(part);
                        } else {
                            fields.push(part.to_string());
                        }
                    }
                }
                self.fields.truncate(n + 1);
                self.fields[0] = rec;
                self.nf = n;
                self.fields_valid = true;
                return;
            }
        } else if self.field_mode != 0 {
            if let Some(parts) = self.split_alt_mode(&rec) {
                self.fields[0] = rec;
                self.fields.truncate(1);
                self.nf = parts.len();
                self.fields.extend(parts);
                self.fields_valid = true;
                return;
            }
        }
        let fs_rc: Option<Rc<String>> = match &self.globals.vals[self.sp.fs] {
            Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(s.clone()),
            _ => None,
        };
        let fs_owned;
        let fs: &str = match &fs_rc {
            Some(rc) => rc.as_str(),
            None => {
                fs_owned = self.sget_slot(self.sp.fs);
                &fs_owned
            }
        };
        let rs_empty = match &self.globals.vals[self.sp.rs] {
            Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => s.is_empty(),
            _ => self.sget_slot(self.sp.rs).is_empty(),
        };
        let ic = self.icase();
        if !rs_empty && (fs == " " || (fs.len() == 1 && fs.as_bytes()[0] < 0x80)) {
            // common cases (default blanks, one plain character): split into the existing
            // field strings, reusing their buffers instead of allocating every field
            let mut n = 0;
            let fields = &mut self.fields;
            let mut put = |part: &str| {
                n += 1;
                if n < fields.len() {
                    let f = &mut fields[n];
                    f.clear();
                    f.push_str(part);
                } else {
                    fields.push(part.to_string());
                }
            };
            if !rec.is_empty() {
                let bs = rec.as_bytes();
                if fs == " " {
                    let mut i = 0usize;
                    while i < bs.len() {
                        while i < bs.len() && matches!(bs[i], b' ' | b'\t' | b'\n') {
                            i += 1;
                        }
                        if i >= bs.len() {
                            break;
                        }
                        let start = i;
                        match memchr::memchr3(b' ', b'\t', b'\n', &bs[start..]) {
                            Some(rel) => {
                                put(&rec[start..start + rel]);
                                i = start + rel + 1;
                            }
                            None => {
                                put(&rec[start..]);
                                break;
                            }
                        }
                    }
                } else {
                    let sep = fs.as_bytes()[0];
                    let mut start = 0usize;
                    for pos in memchr::memchr_iter(sep, bs) {
                        put(&rec[start..pos]);
                        start = pos + 1;
                    }
                    put(&rec[start..]);
                }
            }
            self.fields.truncate(n + 1);
            self.fields[0] = rec;
            self.nf = n;
            self.fields_valid = true;
            return;
        }
        // Multi-char regex FS with non-empty RS: reuse field buffers in-place (with ASCII LUT fastpath for `[...]+`).
        if !rs_empty && fs.chars().count() > 1 {
            if let Some((r, has_lut)) = self.get_cached_fs(fs, ic) {
                let mut n = 0usize;
                if !rec.is_empty() {
                    if has_lut {
                        let (lut, is_plus) = {
                            let (ref b, ip) = self.fs_cache.as_ref().unwrap().3.as_ref().unwrap();
                            (b.as_ref(), *ip)
                        };
                        let fields = &mut self.fields;
                        let bs = rec.as_bytes();
                        let mut i = 0usize;
                        let mut start = 0usize;
                        while i < bs.len() {
                            if lut[bs[i] as usize] {
                                n += 1;
                                let part = &rec[start..i];
                                if n < fields.len() {
                                    let f = &mut fields[n];
                                    f.clear();
                                    f.push_str(part);
                                } else {
                                    fields.push(part.to_string());
                                }
                                if is_plus {
                                    while i < bs.len() && lut[bs[i] as usize] {
                                        i += 1;
                                    }
                                } else {
                                    i += 1;
                                }
                                start = i;
                            } else {
                                i += 1;
                            }
                        }
                        n += 1;
                        let part = &rec[start..];
                        if n < fields.len() {
                            let f = &mut fields[n];
                            f.clear();
                            f.push_str(part);
                        } else {
                            fields.push(part.to_string());
                        }
                    } else {
                        let fields = &mut self.fields;
                        let mut last = 0usize;
                        let mut pos = 0usize;
                        while pos < rec.len() {
                            let hit = if r.posix_alts.is_some() {
                                r.find_at_posix(&rec, pos)
                            } else {
                                r.re.find_at(&rec, pos).map(|m| (m.start(), m.end()))
                            };
                            let Some((ms, me)) = hit else {
                                break;
                            };
                            if ms == me {
                                pos = next_char_boundary(&rec, me);
                                continue;
                            }
                            n += 1;
                            let part = &rec[last..ms];
                            if n < fields.len() {
                                let f = &mut fields[n];
                                f.clear();
                                f.push_str(part);
                            } else {
                                fields.push(part.to_string());
                            }
                            last = me;
                            pos = me;
                        }
                        n += 1;
                        let part = &rec[last..];
                        if n < fields.len() {
                            let f = &mut fields[n];
                            f.clear();
                            f.push_str(part);
                        } else {
                            fields.push(part.to_string());
                        }
                    }
                }
                self.fields.truncate(n + 1);
                self.fields[0] = rec;
                self.nf = n;
                self.fields_valid = true;
                return;
            }
        }
        let parts = self.split_with(&rec, fs, rs_empty);
        self.fields[0] = rec;
        self.fields.truncate(1);
        self.nf = parts.len();
        self.fields.extend(parts);
        self.fields_valid = true;
    }

    fn split_with(&mut self, s: &str, fs: &str, paragraph: bool) -> Vec<String> {
        self.split_with_seps(s, fs, paragraph, None)
    }

    fn split_regex_parts(r: &AwkRegex, s: &str, mut seps: Option<&mut Vec<(usize, String)>>) -> Vec<String> {
        let mut parts = Vec::new();
        let mut last = 0usize;
        let mut pos = 0usize;
        while pos < s.len() {
            let hit = if r.posix_alts.is_some() {
                r.find_at_posix(s, pos)
            } else {
                r.re.find_at(s, pos).map(|m| (m.start(), m.end()))
            };
            let Some((ms, me)) = hit else {
                break;
            };
            // POSIX/gawk: zero-length regex matches never split a non-empty FS regex.
            if ms == me {
                pos = next_char_boundary(s, me);
                continue;
            }
            parts.push(s[last..ms].to_string());
            if let Some(ref mut sev) = seps {
                sev.push((parts.len(), s[ms..me].to_string()));
            }
            last = me;
            pos = me;
        }
        parts.push(s[last..].to_string());
        parts
    }

    fn split_with_seps(&mut self, s: &str, fs: &str, paragraph: bool, mut seps: Option<&mut Vec<(usize, String)>>) -> Vec<String> {
        if s.is_empty() {
            return vec![];
        }
        if fs.is_empty() {
            let parts: Vec<String> = s.chars().map(|c| c.to_string()).collect();
            if let Some(se) = seps {
                for idx in 1..parts.len() {
                    se.push((idx, String::new()));
                }
            }
            return parts;
        }
        if fs == " " {
            if let Some(se) = seps {
                let mut parts = Vec::new();
                let bytes = s.as_bytes();
                let mut p = 0usize;
                let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n');
                let ws0 = p;
                while p < bytes.len() && is_ws(bytes[p]) { p += 1; }
                if p > ws0 {
                    se.push((0, s[ws0..p].to_string()));
                }
                while p < bytes.len() {
                    let fs_start = p;
                    while p < bytes.len() && !is_ws(bytes[p]) { p += 1; }
                    parts.push(s[fs_start..p].to_string());
                    let ws_start = p;
                    while p < bytes.len() && is_ws(bytes[p]) { p += 1; }
                    if p > ws_start {
                        se.push((parts.len(), s[ws_start..p].to_string()));
                    }
                }
                return parts;
            }
            return s.split(|c: char| c == ' ' || c == '\t' || c == '\n').filter(|x| !x.is_empty()).map(String::from).collect();
        }
        let mut v: Vec<String> = if fs.chars().count() == 1 {
            let c = fs.chars().next().unwrap();
            let parts: Vec<String> = s.split(c).map(String::from).collect();
            if let Some(se) = seps {
                for idx in 1..parts.len() {
                    se.push((idx, fs.to_string()));
                }
            }
            parts
        } else {
            match self.regex(fs) {
                Ok(r) => Self::split_regex_parts(&r, s, seps.as_deref_mut()),
                Err(_) => vec![s.to_string()],
            }
        };
        if paragraph && fs != " " {
            // in paragraph mode newline is always a separator too
            v = v.into_iter().flat_map(|x| x.split('\n').map(String::from).collect::<Vec<_>>()).collect();
        }
        v
    }

    #[inline]
    fn ensure_record(&mut self) {
        if !self.record_valid {
            self.rebuild_record();
        }
    }

    fn rebuild_record(&mut self) {
        let ofs = self.sget_slot(self.sp.ofs);
        if self.fields.is_empty() {
            self.fields.push(String::new());
        }
        let mut dst = std::mem::take(&mut self.fields[0]);
        dst.clear();
        for i in 1..=self.nf {
            if i > 1 {
                dst.push_str(&ofs);
            }
            dst.push_str(&self.fields[i]);
        }
        self.fields[0] = dst;
        self.record_valid = true;
    }

    fn get_field(&mut self, i: usize) -> Val {
        if i == 0 {
            self.ensure_record();
            return strnum(&self.fields[0]);
        }
        let s = self.field_str(i);
        if s.is_empty() {
            // gawk: a field past NF (or empty) is the null string, compared as a string
            // (`$9 == 0` is false, `$9 == ""` and `$9 < 1` are true)
            val_str_ref("")
        } else {
            strnum(s)
        }
    }

    fn set_field(&mut self, i: usize, s: String) {
        if i == 0 {
            self.set_record(s);
            return;
        }
        let i = i.min(1_000_000);
        self.split_fields();
        if i > self.nf {
            self.fields.resize(i + 1, String::new());
            self.nf = i;
        }
        self.fields[i] = s;
        self.record_valid = false;
    }

    /// Zero-alloc in-place `sub`/`gsub` directly on `$k` (`k > 0`) or a plain scalar `Expr::Var`.
    /// Returns `Ok(Some(n))` when applied in place, `Ok(None)` to fall back to general eval/assign.
    fn try_sub_inplace(
        &mut self,
        target: &Expr,
        sr: Option<crate::applets::grep::SimpleRe<'_>>,
        re_opt: Option<&AwkRegex>,
        repl: &str,
        global: bool,
        ic: bool,
    ) -> EResult<Option<usize>> {
        match target {
            Expr::Field(fe) => {
                let k_opt = match &**fe {
                    Expr::Num(fk) if *fk >= 1.0 && fk.is_finite() => Some((*fk as usize).min(1_000_000)),
                    _ => {
                        let fk = self.eval_num(fe)?;
                        if fk >= 1.0 && fk.is_finite() {
                            Some((fk as usize).min(1_000_000))
                        } else {
                            return Ok(None);
                        }
                    }
                };
                if let Some(k) = k_opt {
                    self.split_fields();
                    if k <= self.nf {
                        let mut buf = std::mem::take(&mut self.fmt_buf);
                        buf.clear();
                        let res = if let Some(sre) = sr {
                            substitute_simple_into(sre, &self.fields[k], repl, global, ic, &mut buf)
                        } else if let Some(re) = re_opt {
                            Some(substitute_into(re, &self.fields[k], repl, global, ic, &mut buf))
                        } else {
                            None
                        };
                        if let Some(n) = res {
                            if n > 0 {
                                std::mem::swap(&mut self.fields[k], &mut buf);
                                self.record_valid = false;
                            }
                            buf.clear();
                            self.fmt_buf = buf;
                            return Ok(Some(n));
                        }
                        buf.clear();
                        self.fmt_buf = buf;
                    }
                }
                Ok(None)
            }
            Expr::Var(vn, vslot) if !special_scalar(vn) => {
                let raw = self.resolve_slot(vn, vslot);
                let mut buf = std::mem::take(&mut self.fmt_buf);
                buf.clear();
                let res = match self.cell_at(raw) {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => {
                        if let Some(sre) = sr {
                            substitute_simple_into(sre, s, repl, global, ic, &mut buf)
                        } else if let Some(re) = re_opt {
                            Some(substitute_into(re, s, repl, global, ic, &mut buf))
                        } else {
                            None
                        }
                    }
                    Cell::Untyped | Cell::Scalar(Val::Uninit) => {
                        if let Some(sre) = sr {
                            substitute_simple_into(sre, "", repl, global, ic, &mut buf)
                        } else if let Some(re) = re_opt {
                            Some(substitute_into(re, "", repl, global, ic, &mut buf))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(n) = res {
                    if n > 0 {
                        let cell = self.cell_at_mut(raw);
                        if let Cell::Scalar(v) = cell {
                            update_val_str(v, &buf);
                        } else {
                            *cell = Cell::Scalar(val_str_ref(&buf));
                        }
                    }
                    buf.clear();
                    self.fmt_buf = buf;
                    return Ok(Some(n));
                }
                buf.clear();
                self.fmt_buf = buf;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    // ---------------------------------------------------------------- lvalues

    fn assign(&mut self, lv: &Expr, v: Val) -> EResult<Val> {
        match lv {
            Expr::Var(n, slot) => {
                if n == "NF" {
                    let raw = num_of(&v);
                    if !raw.is_finite() || raw < 0.0 || raw > 1_000_000.0 {
                        return Err(Ctl::Err(format!("NF set to invalid value {}", raw)));
                    }
                }
                self.set_var_at(n, slot, v.clone())?;
            }
            Expr::Field(e) => {
                let i = num_of(&self.eval(e)?);
                if !i.is_finite() || i < 0.0 || i > 1_000_000.0 {
                    return Err(Ctl::Err(format!("attempt to access field {}", i)));
                }
                let cf = self.convfmt();
                self.set_field(i as usize, str_of(&v, &cf));
            }
            Expr::Index(n, idx, slot) => {
                if let [e] = idx.as_slice() {
                    if let Expr::Field(fe) = e {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                let a = self.get_array_at(n, slot)?;
                                let k = self.field_str(kf as usize);
                                a.borrow_mut().set_str(k, v.clone());
                                return Ok(v);
                            }
                        }
                    }
                    if let Some(di) = self.peek_dense_idx(e) {
                        let a = self.get_array_at(n, slot)?;
                        a.borrow_mut().set_int(di, v.clone());
                        return Ok(v);
                    }
                    let kv = self.eval(e)?;
                    if let Val::Num(f) = kv {
                        if f >= 0.0 && f.fract() == 0.0 && f < 16_777_216.0 {
                            let a = self.get_array_at(n, slot)?;
                            a.borrow_mut().set_int(f as usize, v.clone());
                            return Ok(v);
                        }
                    }
                    let cf = if matches!(kv, Val::Num(_)) { Some(self.convfmt()) } else { None };
                    let k = str_of(&kv, cf.as_deref().map_or("", String::as_str));
                    let a = self.get_array_at(n, slot)?;
                    a.borrow_mut().set(k, v.clone());
                    return Ok(v);
                }
                let mut key_buf = std::mem::take(&mut self.sub_buf);
                let r = self.fill_subscript(idx, &mut key_buf);
                if let Err(e) = r {
                    self.sub_buf = key_buf;
                    return Err(e);
                }
                let a = self.get_array_at(n, slot)?;
                a.borrow_mut().set_str(&key_buf, v.clone());
                self.sub_buf = key_buf;
            }
            Expr::Group(e) => return self.assign(e, v),
            _ => return Err(Ctl::Err("assignment to non-lvalue".into())),
        }
        Ok(v)
    }

    fn fill_subscript(&mut self, idx: &[Expr], out: &mut String) -> EResult<()> {
        out.clear();
        if idx.len() == 1 {
            if let Expr::Field(fe) = &idx[0] {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        out.push_str(self.field_str(k as usize));
                        return Ok(());
                    }
                }
            }
            let v = self.eval(&idx[0])?;
            match &v {
                Val::Uninit => {}
                Val::Str(s) | Val::StrNum(s, _) => out.push_str(s),
                Val::Num(n) => {
                    let cf = self.convfmt();
                    out.push_str(&fmt_num(*n, &cf));
                }
            }
            return Ok(());
        }
        let sep_rc = self.sget_slot(self.sp.subsep);
        let cf = self.convfmt();
        for (i, e) in idx.iter().enumerate() {
            if i > 0 {
                out.push_str(&sep_rc);
            }
            self.push_expr_text(e, &cf, out)?;
        }
        Ok(())
    }

    fn subscript(&mut self, idx: &[Expr]) -> EResult<String> {
        let mut s = String::new();
        self.fill_subscript(idx, &mut s)?;
        Ok(s)
    }

    // ---------------------------------------------------------------- expressions

    /// $i as text, without making a value ("" past NF).
    /// When fields haven't been split yet and FS/RS are simple, hops directly to field `i`
    /// in `$0` without splitting remaining fields or allocating `String`s.
    #[inline]
    fn field_str(&mut self, i: usize) -> &str {
        if i == 0 {
            self.ensure_record();
            return &self.fields[0];
        }
        if !self.fields_valid {
            if let Some(fb) = self.span_fs {
                if let Some(&(s, e)) = self.field_spans.get(i - 1) {
                    return &self.fields[0][s as usize..e as usize];
                }
                if self.span_done {
                    return "";
                }
                if fb != b' ' && self.fields[0].len() <= u32::MAX as usize {
                    let b = self.fields[0].as_bytes();
                    if b.is_empty() {
                        self.span_done = true;
                        return "";
                    }
                    let mut p = self.span_cursor;
                    while self.field_spans.len() < i && !self.span_done {
                        if let Some(rel) = memchr::memchr(fb, &b[p..]) {
                            let e = p + rel;
                            self.field_spans.push((p as u32, e as u32));
                            p = e + 1;
                        } else {
                            self.field_spans.push((p as u32, b.len() as u32));
                            p = b.len();
                            self.span_done = true;
                        }
                    }
                    self.span_cursor = p;
                    if let Some(&(s, e)) = self.field_spans.get(i - 1) {
                        return &self.fields[0][s as usize..e as usize];
                    }
                    return "";
                }
            }
            return self.field_str_slow(i);
        }
        self.fields.get(i).map_or("", String::as_str)
    }

    /// Perform `arr[$kf] += delta` without cloning the array `Rc` or allocating the key.
    #[inline]
    fn add_num_array_field(&mut self, name: &str, slot: &Slot, kf: usize, delta: f64) -> EResult<(f64, f64)> {
        let _ = self.field_str(kf);
        let raw = self.resolve_slot(name, slot);
        let key: &str = if kf == 0 {
            &self.fields[0]
        } else if !self.fields_valid && self.span_fs.is_some() {
            match self.field_spans.get(kf - 1) {
                Some(&(s, e)) => &self.fields[0][s as usize..e as usize],
                None => "",
            }
        } else if kf <= self.nf {
            &self.fields[kf]
        } else {
            ""
        };
        let c = if (raw & LOCAL_BIT) != 0 {
            &mut self.frames.last_mut().unwrap().cells[(raw & !LOCAL_BIT) as usize]
        } else {
            &mut self.globals.vals[raw as usize]
        };
        match c {
            Cell::Array(a) => Ok(a.borrow_mut().add_num(key, delta)),
            Cell::Untyped => {
                let a: Arr = Rc::new(RefCell::new(OrdMap::default()));
                let res = a.borrow_mut().add_num(key, delta);
                *c = Cell::Array(a);
                Ok(res)
            }
            Cell::Scalar(_) => Err(Ctl::Err(format!("fatal: attempt to use scalar `{}' as an array", name))),
        }
    }

    #[inline(never)]
    fn field_str_slow(&mut self, i: usize) -> &str {
        if !self.fields_valid {
            if self.field_mode == 0 {
                let rs_nonempty = match &self.globals.vals[self.sp.rs] {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => !s.is_empty(),
                    _ => false,
                };
                if rs_nonempty {
                    let fs_byte = match &self.globals.vals[self.sp.fs] {
                        Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => {
                            let b = s.as_bytes()[0];
                            if b == b' ' || (b < 0x80 && !b"^$.[]|()*+?{\\".contains(&b)) {
                                Some(b)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(fb) = fs_byte {
                        let rec_len = self.fields[0].len();
                        if rec_len <= u32::MAX as usize {
                            if self.span_fs != Some(fb) {
                                self.field_spans.clear();
                                self.span_cursor = 0;
                                self.span_fs = Some(fb);
                                self.span_done = false;
                            }
                            if i > self.field_spans.len() && !self.span_done {
                                let b = self.fields[0].as_bytes();
                                if fb == b' ' {
                                    let mut p = self.span_cursor;
                                    while self.field_spans.len() < i {
                                        while p < b.len() && matches!(b[p], b' ' | b'\t' | b'\n') {
                                            p += 1;
                                        }
                                        if p >= b.len() {
                                            self.span_done = true;
                                            break;
                                        }
                                        let s = p;
                                        while p < b.len() && !matches!(b[p], b' ' | b'\t' | b'\n') {
                                            p += 1;
                                        }
                                        self.field_spans.push((s as u32, p as u32));
                                    }
                                    self.span_cursor = p;
                                } else if b.is_empty() {
                                    self.span_done = true;
                                } else {
                                    let mut p = self.span_cursor;
                                    while self.field_spans.len() < i && !self.span_done {
                                        if let Some(rel) = memchr::memchr(fb, &b[p..]) {
                                            let e = p + rel;
                                            self.field_spans.push((p as u32, e as u32));
                                            p = e + 1;
                                        } else {
                                            self.field_spans.push((p as u32, b.len() as u32));
                                            p = b.len();
                                            self.span_done = true;
                                        }
                                    }
                                    self.span_cursor = p;
                                }
                            }
                            if let Some(&(s, e)) = self.field_spans.get(i - 1) {
                                return &self.fields[0][s as usize..e as usize];
                            }
                            return "";
                        }
                        return field_slice_fast(&self.fields[0], i, fb);
                    }
                    // Multi-char `[...]` / `[...]+` ASCII class FS fast path: hop straight to field `i`.
                    let ic = self.icase();
                    let fs_rc: Option<Rc<String>> = match &self.globals.vals[self.sp.fs] {
                        Cell::Scalar(Val::Str(s) | Val::StrNum(s, _))
                            if s.len() >= 3 && s.starts_with('[') && (s.ends_with(']') || s.ends_with("]+")) =>
                        {
                            Some(s.clone())
                        }
                        _ => None,
                    };
                    if let Some(fs_rc) = fs_rc {
                        let cache_ok = self.fs_cache.as_ref().is_some_and(|(cf, cic, _, _)| *cic == ic && cf == fs_rc.as_str());
                        if !cache_ok {
                            let _ = self.get_cached_fs(&fs_rc, ic);
                        }
                        if let Some((_, _, _, Some((ref lut, is_plus)))) = self.fs_cache {
                            return field_slice_lut_fast(&self.fields[0], i, lut, is_plus);
                        }
                    }
                }
            }
            self.split_fields();
        }
        if i <= self.nf {
            &self.fields[i]
        } else {
            ""
        }
    }

    /// Peek a side-effect-free non-negative integer key without boxing `Val` or allocating a `String`.
    #[inline]
    fn peek_dense_idx(&mut self, e: &Expr) -> Option<usize> {
        match e {
            Expr::Num(f) if *f >= 0.0 && f.fract() == 0.0 && *f < 16_777_216.0 => Some(*f as usize),
            Expr::Var(n, slot) if n != "NF" => {
                let raw = self.resolve_slot(n, slot);
                if let Cell::Scalar(Val::Num(f)) = self.cell_at(raw) {
                    if *f >= 0.0 && f.fract() == 0.0 && *f < 16_777_216.0 {
                        return Some(*f as usize);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Evaluate an expression to a borrowed `&str` with zero cloning for `$i`, literals, and string vars.
    #[inline]
    fn with_expr_str<R>(&mut self, e: &Expr, f: impl FnOnce(&str) -> R) -> EResult<R> {
        match e {
            Expr::Str(lit) => Ok(f(lit.as_str())),
            Expr::Field(fe) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        let s = self.field_str(k as usize);
                        return Ok(f(s));
                    }
                }
                let v = self.eval(e)?;
                let mut tmp = String::new();
                let cf = if matches!(v, Val::Num(_)) { Some(self.convfmt()) } else { None };
                let s = val_as_str(&v, cf.as_deref().map_or("", String::as_str), &mut tmp);
                Ok(f(s))
            }
            Expr::Var(n, slot) if n != "NF" => {
                let raw = self.resolve_slot(n, slot);
                match self.cell_at(raw) {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => {
                        let rc = Rc::clone(s);
                        Ok(f(&rc))
                    }
                    Cell::Untyped | Cell::Scalar(Val::Uninit) => Ok(f("")),
                    Cell::Scalar(Val::Num(nv)) => {
                        let nv = *nv;
                        let cf = self.convfmt();
                        let s = fmt_num(nv, &cf);
                        Ok(f(&s))
                    }
                    Cell::Array(_) => Err(Ctl::Err(format!("attempt to use array `{}' in a scalar context", n))),
                }
            }
            _ => {
                let v = self.eval(e)?;
                let mut tmp = String::new();
                let cf = if matches!(v, Val::Num(_)) { Some(self.convfmt()) } else { None };
                let s = val_as_str(&v, cf.as_deref().map_or("", String::as_str), &mut tmp);
                Ok(f(s))
            }
        }
    }

    /// An expression in numeric context. Same result as `num_of(&self.eval(e)?)`, but `$i`,
    /// globals, array int lookups, binary ops, and literals evaluate in place without boxing `Val`.
    fn eval_num(&mut self, e: &Expr) -> EResult<f64> {
        match e {
            Expr::Num(n) => Ok(*n),
            Expr::Var(n, slot) => {
                if n == "NF" {
                    let nf = self.count_nf();
                    return Ok(nf as f64);
                }
                let raw = self.resolve_slot(n, slot);
                let c = self.cell_at_mut(raw);
                if matches!(c, Cell::Array(_)) {
                    return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                }
                if matches!(c, Cell::Untyped) {
                    *c = Cell::Scalar(Val::Uninit);
                    return Ok(0.0);
                }
                Ok(cell_num(c))
            }
            Expr::Field(fe) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        return Ok(str_to_num(self.field_str(k as usize)));
                    }
                }
                Ok(num_of(&self.eval(e)?))
            }
            Expr::Index(n, idx, slot) => {
                if let [ie] = idx.as_slice() {
                    if let Some(di) = self.peek_dense_idx(ie) {
                        let a = self.get_array_at(n, slot)?;
                        let hit = a.borrow().get_int_num(di);
                        return match hit {
                            Some(nv) => Ok(nv),
                            None => {
                                a.borrow_mut().set_int(di, Val::Uninit);
                                Ok(0.0)
                            }
                        };
                    }
                    if let Expr::Field(fe) = ie {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                let a = self.get_array_at(n, slot)?;
                                let k = self.field_str(kf as usize);
                                let hit = a.borrow().get_num(k);
                                return match hit {
                                    Some(nv) => Ok(nv),
                                    None => {
                                        a.borrow_mut().set_str(k, Val::Uninit);
                                        Ok(0.0)
                                    }
                                };
                            }
                        }
                    }
                    if let Expr::Var(vn, vslot) = ie {
                        if vn != "NF" {
                            let vraw = self.resolve_slot(vn, vslot);
                            let key_rc = match self.cell_at(vraw) {
                                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(Some(s.clone())),
                                Cell::Untyped | Cell::Scalar(Val::Uninit) => Some(None),
                                _ => None,
                            };
                            if let Some(opt_rc) = key_rc {
                                let ks = opt_rc.as_deref().map_or("", String::as_str);
                                let a = self.get_array_at(n, slot)?;
                                if let Some((hv, hd, ha, hidx)) = self.forin_hint {
                                    if hv == vraw && hd == self.frames.len() && ha == Rc::as_ptr(&a) as usize {
                                        let bm = a.borrow();
                                        if let Some(Some((ek, ev))) = bm.entries.get(hidx) {
                                            if ek.as_ref() == ks {
                                                return Ok(num_of(ev));
                                            }
                                        }
                                    }
                                }
                                let hit = a.borrow().get_num(ks);
                                return match hit {
                                    Some(nv) => Ok(nv),
                                    None => {
                                        a.borrow_mut().set_str(ks, Val::Uninit);
                                        Ok(0.0)
                                    }
                                };
                            }
                        }
                    }
                }
                Ok(num_of(&self.eval(e)?))
            }
            Expr::Bin(op, a, b) => {
                let x = self.eval_num(a)?;
                let y = self.eval_num(b)?;
                arith(op, x, y)
            }
            Expr::Neg(a) => Ok(-self.eval_num(a)?),
            Expr::Plus(a) => self.eval_num(a),
            Expr::Group(x) => self.eval_num(x),
            Expr::Call(name, args, slot) if name != "\u{0}list" => self.call_num(name, args, slot),
            Expr::Builtin(bname, bargs) if bname == "length" => {
                if bargs.is_empty() {
                    self.ensure_record();
                    let s = &self.fields[0];
                    return Ok((if s.is_ascii() { s.len() } else { s.chars().count() }) as f64);
                }
                match &bargs[0] {
                    Expr::Var(vn, vslot) if vn != "NF" => {
                        let raw = self.resolve_slot(vn, vslot);
                        match self.cell_at(raw) {
                            Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => {
                                return Ok((if s.is_ascii() { s.len() } else { s.chars().count() }) as f64);
                            }
                            Cell::Array(a) => return Ok(a.borrow().len() as f64),
                            Cell::Untyped | Cell::Scalar(Val::Uninit) => return Ok(0.0),
                            _ => {}
                        }
                    }
                    Expr::Field(fe) => {
                        if let Expr::Num(k) = **fe {
                            if k >= 0.0 {
                                let s = self.field_str(k as usize);
                                return Ok((if s.is_ascii() { s.len() } else { s.chars().count() }) as f64);
                            }
                        }
                    }
                    Expr::Builtin(inner, iargs)
                        if matches!(inner.as_str(), "tolower" | "toupper") && iargs.len() == 1 =>
                    {
                        let ascii_len = self.with_expr_str(&iargs[0], |st| {
                            if st.is_ascii() { Some(st.len()) } else { None }
                        })?;
                        if let Some(n) = ascii_len {
                            return Ok(n as f64);
                        }
                    }
                    _ => {}
                }
                Ok(num_of(&self.eval(e)?))
            }
            _ => Ok(num_of(&self.eval(e)?)),
        }
    }

    /// Fast self-concatenation (`s = s expr1 expr2 ...` or `a[k] = a[k] expr1 ...`):
    /// mutates the target `Rc<String>` in-place when unique (`Rc::make_mut`), turning O(N²)
    /// loops into amortized O(N). Returns `Ok(Some(val))` if handled, `Ok(None)` to fall back.
    fn try_self_concat(&mut self, lv: &Expr, rhs: &Expr, need_val: bool) -> EResult<Option<Val>> {
        if !matches!(rhs, Expr::Concat(..)) {
            return Ok(None);
        }
        let mut parts: Vec<&Expr> = Vec::new();
        flatten_concat(rhs, &mut parts);
        if parts.len() < 2 || parts[1..].iter().any(|p| expr_can_mutate(p, self.prog)) {
            return Ok(None);
        }
        match (lv, parts[0]) {
            (Expr::Var(n, slot), Expr::Var(n2, _)) if n == n2 && !special_scalar(n) => {
                // Ultra-fast single-tail path: `s = s expr` (zero temporary Vec/String allocation)
                if parts.len() == 2 {
                    match parts[1] {
                        Expr::Str(lit) => {
                            let raw = self.resolve_slot(n, slot);
                            let cf = if matches!(self.cell_at(raw), Cell::Scalar(Val::Num(_))) {
                                Some(self.convfmt())
                            } else {
                                None
                            };
                            let c = self.cell_at_mut(raw);
                            if matches!(c, Cell::Untyped) {
                                *c = Cell::Scalar(Val::Uninit);
                            }
                            if let Cell::Scalar(v) = c {
                                append_val_in_place(v, &[lit.as_str()], cf.as_deref().map_or("", String::as_str));
                                return Ok(Some(if need_val { v.clone() } else { Val::Uninit }));
                            }
                            return Ok(None);
                        }
                        tail => {
                            let tv = self.eval(tail)?;
                            let raw = self.resolve_slot(n, slot);
                            let need_cf = matches!(tv, Val::Num(_))
                                || matches!(self.cell_at(raw), Cell::Scalar(Val::Num(_)));
                            let cf = if need_cf { Some(self.convfmt()) } else { None };
                            let cf_s = cf.as_deref().map_or("", String::as_str);
                            let mut tmp = String::new();
                            let ts = val_as_str(&tv, cf_s, &mut tmp);
                            let c = self.cell_at_mut(raw);
                            if matches!(c, Cell::Untyped) {
                                *c = Cell::Scalar(Val::Uninit);
                            }
                            if let Cell::Scalar(v) = c {
                                append_val_in_place(v, &[ts], cf_s);
                                return Ok(Some(if need_val { v.clone() } else { Val::Uninit }));
                            }
                            return Ok(None);
                        }
                    }
                }
                // General pure tail: evaluate tail parts while target still holds its old value
                let cf = self.convfmt();
                let mut evaled: Vec<String> = Vec::with_capacity(parts.len() - 1);
                for &pe in &parts[1..] {
                    match pe {
                        Expr::Str(lit) => evaled.push(lit.clone()),
                        Expr::Field(fe) => {
                            if let Expr::Num(k) = **fe {
                                if k >= 0.0 {
                                    evaled.push(self.field_str(k as usize).to_string());
                                    continue;
                                }
                            }
                            let v = self.eval(pe)?;
                            evaled.push(str_of(&v, &cf));
                        }
                        _ => {
                            let v = self.eval(pe)?;
                            evaled.push(str_of(&v, &cf));
                        }
                    }
                }
                let refs: Vec<&str> = evaled.iter().map(String::as_str).collect();
                let raw = self.resolve_slot(n, slot);
                let c = self.cell_at_mut(raw);
                if matches!(c, Cell::Untyped) {
                    *c = Cell::Scalar(Val::Uninit);
                }
                match c {
                    Cell::Scalar(v) => {
                        append_val_in_place(v, &refs, &cf);
                        Ok(Some(if need_val { v.clone() } else { Val::Uninit }))
                    }
                    Cell::Array(_) | Cell::Untyped => Ok(None),
                }
            }
            (Expr::Index(n, idx, slot), Expr::Index(n2, idx2, _))
                if n == n2
                    && idx.len() == idx2.len()
                    && !idx.iter().any(|x| expr_can_mutate(x, self.prog))
                    && idx.iter().zip(idx2.iter()).all(|(a, b)| expr_simple_eq(a, b)) =>
            {
                let k = self.subscript(idx)?;
                if parts.len() == 2 {
                    let tv = self.eval(parts[1])?;
                    let cf = self.convfmt();
                    let mut tmp = String::new();
                    let ts = val_as_str(&tv, &cf, &mut tmp);
                    let a = self.get_array_at(n, slot)?;
                    let out_v = a.borrow_mut().append_parts(&k, &[ts], &cf);
                    return Ok(Some(if need_val { out_v } else { Val::Uninit }));
                }
                let cf = self.convfmt();
                let mut evaled: Vec<String> = Vec::with_capacity(parts.len() - 1);
                for &pe in &parts[1..] {
                    if let Expr::Str(lit) = pe {
                        evaled.push(lit.clone());
                    } else {
                        let v = self.eval(pe)?;
                        evaled.push(str_of(&v, &cf));
                    }
                }
                let refs: Vec<&str> = evaled.iter().map(String::as_str).collect();
                let a = self.get_array_at(n, slot)?;
                let out_v = a.borrow_mut().append_parts(&k, &refs, &cf);
                Ok(Some(if need_val { out_v } else { Val::Uninit }))
            }
            _ => Ok(None),
        }
    }

    #[inline]
    fn cached_numeric_var(&self, name: &str, slot: &Slot) -> Option<f64> {
        if name == "NF" {
            return None;
        }
        let raw = slot.0.get();
        if raw == u32::MAX {
            return None;
        }
        let cell = if (raw & LOCAL_BIT) != 0 {
            self.frames.last()?.cells.get((raw & !LOCAL_BIT) as usize)?
        } else {
            self.globals.vals.get(raw as usize)?
        };
        match cell {
            Cell::Scalar(Val::Num(x) | Val::StrNum(_, x)) => Some(*x),
            Cell::Scalar(Val::Uninit) => Some(0.0),
            _ => None,
        }
    }

    #[inline]
    fn try_cmp_field(&mut self, op: &str, a: &Expr, b: &Expr) -> Option<bool> {
        let cmp_ord = |op: &str, ord: std::cmp::Ordering| -> bool {
            use std::cmp::Ordering::*;
            match op {
                "<" => ord == Less,
                "<=" => ord != Greater,
                ">" => ord == Greater,
                ">=" => ord != Less,
                "==" => ord == Equal,
                _ => ord != Equal,
            }
        };
        match (a, b) {
            (Expr::Field(fe), Expr::Num(y)) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        if let Some(x) = looks_numeric(self.field_str(k as usize)) {
                            return Some(cmp_num(op, x, *y));
                        }
                    }
                }
            }
            (Expr::Num(x), Expr::Field(fe)) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        if let Some(y) = looks_numeric(self.field_str(k as usize)) {
                            return Some(cmp_num(op, *x, y));
                        }
                    }
                }
            }
            (Expr::Field(fe), Expr::Str(lit)) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        let ic = self.icase();
                        let fs = self.field_str(k as usize);
                        let ord = if ic { cmp_str_icase(fs, lit.as_str()) } else { fs.cmp(lit.as_str()) };
                        return Some(cmp_ord(op, ord));
                    }
                }
            }
            (Expr::Str(lit), Expr::Field(fe)) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        let ic = self.icase();
                        let fs = self.field_str(k as usize);
                        let ord = if ic { cmp_str_icase(lit.as_str(), fs) } else { lit.as_str().cmp(fs) };
                        return Some(cmp_ord(op, ord));
                    }
                }
            }
            _ => {}
        }
        None
    }

    /// Evaluate a condition expression directly to `bool` without boxing `Val`.
    #[inline]
    fn eval_cond(&mut self, e: &Expr) -> EResult<bool> {
        match e {
            Expr::Cmp(op, a, b) => {
                // Fast path: `i < 10000000` or `n < 2` on cached numeric global or local slots
                if let Expr::Var(na, sa) = &**a {
                    if let Some(x) = self.cached_numeric_var(na, sa) {
                        match &**b {
                            Expr::Num(y) => return Ok(cmp_num(op, x, *y)),
                            Expr::Var(nb, sb) => {
                                if let Some(y) = self.cached_numeric_var(nb, sb) {
                                    return Ok(cmp_num(op, x, y));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(r) = self.try_cmp_field(op, a, b) {
                    return Ok(r);
                }
                let v = self.eval(e)?;
                Ok(truthy(&v))
            }
            Expr::Ere(i) => self.ere_matches_record(*i),
            Expr::Match(neg, a, b) => self.eval_match(*neg, a, b),
            Expr::And(a, b) => Ok(self.eval_cond(a)? && self.eval_cond(b)?),
            Expr::Or(a, b) => Ok(self.eval_cond(a)? || self.eval_cond(b)?),
            Expr::Not(a) => Ok(!self.eval_cond(a)?),
            Expr::Group(a) => self.eval_cond(a),
            _ => Ok(truthy(&self.eval(e)?)),
        }
    }

    fn eval(&mut self, e: &Expr) -> EResult<Val> {
        Ok(match e {
            Expr::Num(n) => Val::Num(*n),
            Expr::Str(s) => val_str_ref(s),
            Expr::Ere(i) => Val::Num(self.ere_matches_record(*i)? as i32 as f64),
            Expr::Var(n, slot) => self.get_var_at(n, slot)?,
            Expr::Field(i) => {
                let n = self.eval_num(i)?;
                if n < 0.0 {
                    return Err(Ctl::Err(format!("attempt to access field {}", n)));
                }
                self.get_field(n as usize)
            }
            Expr::Index(n, idx, slot) => {
                if let [ie] = idx.as_slice() {
                    if let Some(di) = self.peek_dense_idx(ie) {
                        let a = self.get_array_at(n, slot)?;
                        let v = a.borrow().get_int_val(di);
                        return Ok(match v {
                            Some(v) => v,
                            None => {
                                a.borrow_mut().set_int(di, Val::Uninit);
                                Val::Uninit
                            }
                        });
                    }
                    if let Expr::Field(fe) = ie {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                let a = self.get_array_at(n, slot)?;
                                let k = self.field_str(kf as usize);
                                let v = a.borrow().get_val(k);
                                return Ok(match v {
                                    Some(v) => v,
                                    None => {
                                        a.borrow_mut().set_str(k, Val::Uninit);
                                        Val::Uninit
                                    }
                                });
                            }
                        }
                    }
                    if let Expr::Var(vn, vslot) = ie {
                        if vn != "NF" {
                            let vraw = self.resolve_slot(vn, vslot);
                            let key_rc = match self.cell_at(vraw) {
                                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => Some(Some(s.clone())),
                                Cell::Untyped | Cell::Scalar(Val::Uninit) => Some(None),
                                _ => None,
                            };
                            if let Some(opt_rc) = key_rc {
                                let ks = opt_rc.as_deref().map_or("", String::as_str);
                                let a = self.get_array_at(n, slot)?;
                                if let Some((hv, hd, ha, hidx)) = self.forin_hint {
                                    if hv == vraw && hd == self.frames.len() && ha == Rc::as_ptr(&a) as usize {
                                        let bm = a.borrow();
                                        if let Some(Some((ek, ev))) = bm.entries.get(hidx) {
                                            if ek.as_ref() == ks {
                                                return Ok(ev.clone());
                                            }
                                        }
                                    }
                                }
                                let v = a.borrow().get_val(ks);
                                return Ok(match v {
                                    Some(v) => v,
                                    None => {
                                        a.borrow_mut().set_str(ks, Val::Uninit);
                                        Val::Uninit
                                    }
                                });
                            }
                        }
                    }
                }
                let mut key_buf = std::mem::take(&mut self.sub_buf);
                let r = self.fill_subscript(idx, &mut key_buf);
                if let Err(e) = r {
                    self.sub_buf = key_buf;
                    return Err(e);
                }
                let a = self.get_array_at(n, slot)?;
                let v = a.borrow().get_val(&key_buf);
                let res = match v {
                    Some(v) => v,
                    None => {
                        a.borrow_mut().set_str(&key_buf, Val::Uninit);
                        Val::Uninit
                    }
                };
                self.sub_buf = key_buf;
                res
            }
            Expr::Group(e) => self.eval(e)?,
            Expr::Assign(op, lv, rhs) => {
                if *op != "=" {
                    let r = self.eval_num(rhs)?;
                    // `s += x` on a global or local scalar: update `f64` slot directly in place.
                    if let Expr::Var(n, slot) = &**lv {
                        if n != "NF" {
                            let raw = self.resolve_slot(n, slot);
                            if matches!(self.cell_at(raw), Cell::Array(_)) {
                                return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                            }
                            self.on_special_raw_write(raw);
                            let old = cell_num(self.cell_at(raw));
                            let nv = arith(&op[..1], old, r)?;
                            *self.cell_at_mut(raw) = Cell::Scalar(Val::Num(nv));
                            return Ok(Val::Num(nv));
                        }
                    }
                    // `a[k] += x`: borrowed-key & dense-int single lookup fast paths
                    if let Expr::Index(n, idx, slot) = &**lv {
                        if let [ie] = idx.as_slice() {
                            if let Expr::Field(fe) = ie {
                                if let Expr::Num(kf) = **fe {
                                    if kf >= 0.0 {
                                        if *op == "+=" {
                                            let (_, nv) = self.add_num_array_field(n, slot, kf as usize, r)?;
                                            return Ok(Val::Num(nv));
                                        }
                                        if *op == "-=" {
                                            let (_, nv) = self.add_num_array_field(n, slot, kf as usize, -r)?;
                                            return Ok(Val::Num(nv));
                                        }
                                        let a = self.get_array_at(n, slot)?;
                                        let k = self.field_str(kf as usize);
                                        let nv = a.borrow_mut().update_num(k, &op[..1], r)?;
                                        return Ok(Val::Num(nv));
                                    }
                                }
                            }
                            if let Some(di) = self.peek_dense_idx(ie) {
                                let a = self.get_array_at(n, slot)?;
                                let nv = a.borrow_mut().update_num_int(di, &op[..1], r)?;
                                return Ok(Val::Num(nv));
                            }
                        }
                        let mut key_buf = std::mem::take(&mut self.sub_buf);
                        let res = self.fill_subscript(idx, &mut key_buf);
                        if let Err(e) = res {
                            self.sub_buf = key_buf;
                            return Err(e);
                        }
                        let a = self.get_array_at(n, slot)?;
                        let nv = a.borrow_mut().update_num(&key_buf, &op[..1], r);
                        self.sub_buf = key_buf;
                        return Ok(Val::Num(nv?));
                    }
                    let l = self.eval_num(lv)?;
                    let v = Val::Num(arith(&op[..1], l, r)?);
                    return self.assign(lv, v);
                }
                if let Some(v) = self.try_self_concat(lv, rhs, true)? {
                    return Ok(v);
                }
                let r = self.eval(rhs)?;
                self.assign(lv, r)?
            }
            Expr::Cond(c, a, b) => {
                if self.eval_cond(c)? {
                    self.eval(a)?
                } else {
                    self.eval(b)?
                }
            }
            Expr::And(a, b) => Val::Num((self.eval_cond(a)? && self.eval_cond(b)?) as i32 as f64),
            Expr::Or(a, b) => Val::Num((self.eval_cond(a)? || self.eval_cond(b)?) as i32 as f64),
            Expr::Not(a) => Val::Num((!self.eval_cond(a)?) as i32 as f64),
            Expr::Neg(a) => Val::Num(-self.eval_num(a)?),
            Expr::Plus(a) => Val::Num(self.eval_num(a)?),
            Expr::Bin(op, a, b) => {
                let x = self.eval_num(a)?;
                let y = self.eval_num(b)?;
                Val::Num(arith(op, x, y)?)
            }
            Expr::Cmp(op, a, b) => {
                if let Some(r) = self.try_cmp_field(op, a, b) {
                    return Ok(Val::Num(r as i32 as f64));
                }
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                let numeric = |v: &Val| matches!(v, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
                let ord = if numeric(&x) && numeric(&y) {
                    num_of(&x).partial_cmp(&num_of(&y)).unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    let cf = self.convfmt();
                    let sx = str_of(&x, &cf);
                    let sy = str_of(&y, &cf);
                    if self.icase() {
                        cmp_str_icase(&sx, &sy)
                    } else {
                        sx.cmp(&sy)
                    }
                };
                use std::cmp::Ordering::*;
                let r = match *op {
                    "<" => ord == Less,
                    "<=" => ord != Greater,
                    ">" => ord == Greater,
                    ">=" => ord != Less,
                    "==" => ord == Equal,
                    _ => ord != Equal,
                };
                Val::Num(r as i32 as f64)
            }
            Expr::Concat(a, b) => {
                // Zero-intermediate-alloc fast path for `LIT expr` (e.g. `"k" ((i*7919)%50000)`).
                if let Expr::Str(lit) = &**a {
                    let y = self.eval(b)?;
                    let mut s = String::with_capacity(lit.len() + 20);
                    s.push_str(lit);
                    match &y {
                        Val::Str(ys) | Val::StrNum(ys, _) => s.push_str(ys),
                        Val::Uninit => {}
                        Val::Num(n) => {
                            let cf = self.convfmt();
                            push_num_fast(&mut s, *n, &cf);
                        }
                    }
                    return Ok(val_str(s));
                }
                let cf = self.convfmt();
                let mut x = self.eval(a)?;
                let y = self.eval(b)?;
                if let Val::Str(ref mut rc) = x {
                    if Rc::strong_count(rc) == 1 {
                        let s = Rc::make_mut(rc);
                        match &y {
                            Val::Str(ys) | Val::StrNum(ys, _) => s.push_str(ys),
                            Val::Uninit => {}
                            Val::Num(n) => push_num_fast(s, *n, &cf),
                        }
                        return Ok(x);
                    }
                }
                let mut s = str_of(&x, &cf);
                match &y {
                    Val::Str(ys) | Val::StrNum(ys, _) => s.push_str(ys),
                    Val::Uninit => {}
                    Val::Num(n) => push_num_fast(&mut s, *n, &cf),
                }
                val_str(s)
            }
            Expr::Match(neg, a, b) => Val::Num(self.eval_match(*neg, a, b)? as i32 as f64),
            Expr::In(keys, arr) => {
                let has = if let [ke] = keys.as_slice() {
                    if let Expr::Field(fe) = ke {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                let a = self.get_array(arr)?;
                                let k = self.field_str(kf as usize);
                                let h = a.borrow().contains_key(k);
                                return Ok(Val::Num(h as i32 as f64));
                            }
                        }
                    }
                    if let Some(di) = self.peek_dense_idx(ke) {
                        let a = self.get_array(arr)?;
                        let h = a.borrow().contains_int(di);
                        return Ok(Val::Num(h as i32 as f64));
                    }
                    let k = self.subscript(keys)?;
                    let a = self.get_array(arr)?;
                    let h = a.borrow().contains_key(k.as_str());
                    h
                } else {
                    let mut key_buf = std::mem::take(&mut self.sub_buf);
                    let r = self.fill_subscript(keys, &mut key_buf);
                    if let Err(e) = r {
                        self.sub_buf = key_buf;
                        return Err(e);
                    }
                    let a = self.get_array(arr)?;
                    let h = a.borrow().contains_key(key_buf.as_str());
                    self.sub_buf = key_buf;
                    h
                };
                Val::Num(has as i32 as f64)
            }
            Expr::Incr(pre, d, lv) => {
                // `i++` on a global or local scalar: update f64 slot directly in place
                if let Expr::Var(n, slot) = &**lv {
                    if n != "NF" {
                        let raw = self.resolve_slot(n, slot);
                        if matches!(self.cell_at(raw), Cell::Array(_)) {
                            return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                        }
                        self.on_special_raw_write(raw);
                        let old = cell_num(self.cell_at(raw));
                        let new = old + *d as f64;
                        *self.cell_at_mut(raw) = Cell::Scalar(Val::Num(new));
                        return Ok(Val::Num(if *pre { new } else { old }));
                    }
                }
                // `c[$1]++` / `c[$1,$2]++`: borrowed key, one map access
                if let Expr::Index(n, idx, slot) = &**lv {
                    if let [Expr::Field(fe)] = idx.as_slice() {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                let (old, new) = self.add_num_array_field(n, slot, kf as usize, *d as f64)?;
                                return Ok(Val::Num(if *pre { new } else { old }));
                            }
                        }
                    }
                    let mut key_buf = std::mem::take(&mut self.sub_buf);
                    let r = self.fill_subscript(idx, &mut key_buf);
                    if let Err(e) = r {
                        self.sub_buf = key_buf;
                        return Err(e);
                    }
                    let a = self.get_array_at(n, slot)?;
                    let (old, new) = a.borrow_mut().add_num(&key_buf, *d as f64);
                    self.sub_buf = key_buf;
                    return Ok(Val::Num(if *pre { new } else { old }));
                }
                let old = self.eval_num(lv)?;
                let new = old + *d as f64;
                self.assign(lv, Val::Num(new))?;
                Val::Num(if *pre { new } else { old })
            }
            Expr::Call(name, args, slot) => {
                if name == "\u{0}list" {
                    // (a, b) outside `in`: concatenate with SUBSEP like gawk's grouping
                    let k = self.subscript(args)?;
                    return Ok(val_str(k));
                }
                self.call(name, args, slot)?
            }
            Expr::IndirectCall(target, args) => {
                let tv = self.eval(target)?;
                let cf = self.convfmt();
                let fname = str_of(&tv, &cf);
                if fname.is_empty() {
                    return Err(Ctl::Err("indirect call requires non-empty function name".into()));
                }
                if self.prog.func_idx.contains_key(&fname) {
                    let tmp_slot = Slot::new();
                    self.call(&fname, args, &tmp_slot)?
                } else if BUILTINS.contains(&fname.as_str()) {
                    self.builtin(&fname, args)?
                } else {
                    return Err(Ctl::Err(format!("function `{}' not defined", fname)));
                }
            }
            Expr::Builtin(name, args) => self.builtin(name, args)?,
            Expr::Getline(var, src, is_cmd) => self.getline(var.as_deref(), src.as_deref(), *is_cmd)?,
        })
    }

    #[inline]
    fn single_return_expr(body: &Stmt) -> Option<&Expr> {
        match body {
            Stmt::Return(Some(e)) => Some(e),
            Stmt::Block(v) if v.len() == 1 => match &v[0] {
                Stmt::Return(Some(e)) => Some(e),
                _ => None,
            },
            _ => None,
        }
    }

    fn resolve_func_idx(&self, name: &str, slot: &Slot) -> EResult<usize> {
        let c = slot.0.get();
        if c != u32::MAX {
            Ok(c as usize)
        } else {
            let Some(&idx) = self.prog.func_idx.get(name) else {
                return Err(Ctl::Err(format!("function `{}' not defined", name)));
            };
            slot.0.set(idx as u32);
            Ok(idx)
        }
    }

    fn push_call_frame(&mut self, fi: usize, args: &[Expr]) -> EResult<Vec<(usize, String)>> {
        if self.frames.len() > 256 {
            return Err(Ctl::Err("function call nesting too deep".into()));
        }
        let nparams = self.prog.funcs[fi].1.params.len();
        let mut cells = self.frame_pool.pop().unwrap_or_default();
        cells.clear();
        if cells.capacity() < nparams {
            cells.reserve(nparams - cells.len());
        }
        let mut back: Vec<(usize, String)> = Vec::new();
        for i in 0..nparams {
            let cell = match args.get(i) {
                Some(Expr::Var(n, vslot)) => {
                    if n == "NF" {
                        let nf = self.count_nf();
                        Cell::Scalar(Val::Num(nf as f64))
                    } else {
                        let raw = self.resolve_slot(n, vslot);
                        match self.cell_at(raw) {
                            Cell::Array(a) => Cell::Array(a.clone()),
                            Cell::Untyped if !special_scalar(n) => {
                                back.push((i, n.clone()));
                                Cell::Untyped
                            }
                            Cell::Scalar(v) => Cell::Scalar(v.clone()),
                            Cell::Untyped => Cell::Scalar(Val::Uninit),
                        }
                    }
                }
                Some(e) => Cell::Scalar(self.eval(e)?),
                None => Cell::Untyped,
            };
            cells.push(cell);
        }
        self.frames.push(Frame { func: self.prog.funcs[fi].1.clone(), cells });
        Ok(back)
    }

    fn pop_call_frame(&mut self, back: Vec<(usize, String)>) {
        let mut frame = self.frames.pop().unwrap();
        if !back.is_empty() {
            for (pi, n) in back {
                if let Some(Cell::Array(a)) = frame.cells.get(pi) {
                    if let Some(fr) = self.frames.last_mut() {
                        if let Some(c) = fr.get_mut(&n) {
                            *c = Cell::Array(a.clone());
                            continue;
                        }
                    }
                    self.globals.insert(n, Cell::Array(a.clone()));
                }
            }
        }
        frame.cells.clear();
        if self.frame_pool.len() < 64 {
            self.frame_pool.push(frame.cells);
        }
    }

    fn call(&mut self, name: &str, args: &[Expr], slot: &Slot) -> EResult<Val> {
        let fi = self.resolve_func_idx(name, slot)?;
        let back = self.push_call_frame(fi, args)?;
        let body = &self.prog.funcs[fi].1.body;
        let out = if let Some(ret_e) = Self::single_return_expr(body) {
            self.eval(ret_e)
        } else {
            match self.exec(body) {
                Ok(()) => Ok(Val::Uninit),
                Err(Ctl::Return(v)) => Ok(v),
                Err(e) => Err(e),
            }
        };
        self.pop_call_frame(back);
        out
    }

    fn call_num(&mut self, name: &str, args: &[Expr], slot: &Slot) -> EResult<f64> {
        let fi = self.resolve_func_idx(name, slot)?;
        let back = self.push_call_frame(fi, args)?;
        let body = &self.prog.funcs[fi].1.body;
        let out = if let Some(ret_e) = Self::single_return_expr(body) {
            self.eval_num(ret_e)
        } else {
            match self.exec(body) {
                Ok(()) => Ok(0.0),
                Err(Ctl::Return(v)) => Ok(num_of(&v)),
                Err(e) => Err(e),
            }
        };
        self.pop_call_frame(back);
        out
    }

    fn call_sort_cmp(&mut self, fi: usize, i1: &str, v1: &Val, i2: &str, v2: &Val) -> EResult<std::cmp::Ordering> {
        if self.frames.len() > 256 {
            return Err(Ctl::Err("function call nesting too deep".into()));
        }
        let nparams = self.prog.funcs[fi].1.params.len();
        let mut cells = self.frame_pool.pop().unwrap_or_default();
        cells.clear();
        if cells.capacity() < nparams {
            cells.reserve(nparams - cells.len());
        }
        for pi in 0..nparams {
            let cell = match pi {
                0 => Cell::Scalar(val_str_ref(i1)),
                1 => Cell::Scalar(v1.clone()),
                2 => Cell::Scalar(val_str_ref(i2)),
                3 => Cell::Scalar(v2.clone()),
                _ => Cell::Untyped,
            };
            cells.push(cell);
        }
        self.frames.push(Frame { func: self.prog.funcs[fi].1.clone(), cells });
        let body = &self.prog.funcs[fi].1.body;
        let raw_out: EResult<f64> = if let Some(ret_e) = Self::single_return_expr(body) {
            self.eval_num(ret_e)
        } else {
            match self.exec(body) {
                Ok(()) => Ok(0.0),
                Err(Ctl::Return(v)) => Ok(num_of(&v)),
                Err(e) => Err(e),
            }
        };
        let mut frame = self.frames.pop().unwrap();
        frame.cells.clear();
        if self.frame_pool.len() < 64 {
            self.frame_pool.push(frame.cells);
        }
        let n = match raw_out {
            Ok(v) => v,
            Err(Ctl::Exit(_)) => return Err(Ctl::Err("fatal: `exit' cannot be called in the current context".into())),
            Err(e) => return Err(e),
        };
        Ok(if n < 0.0 {
            std::cmp::Ordering::Less
        } else if n > 0.0 {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        })
    }

    fn sort_entries_by_user_fn<T>(
        &mut self,
        fi: usize,
        items: Vec<T>,
        key_val: impl Fn(&T) -> (&str, &Val),
    ) -> EResult<Vec<T>> {
        let len = items.len();
        if len <= 1 {
            return Ok(items);
        }
        let mut cur: Vec<Option<T>> = items.into_iter().map(Some).collect();
        let mut next: Vec<Option<T>> = (0..len).map(|_| None).collect();
        let mut width = 1usize;
        while width < len {
            let mut left = 0usize;
            while left < len {
                let mid = left.saturating_add(width).min(len);
                let right = mid.saturating_add(width).min(len);
                let (mut l, mut r, mut out) = (left, mid, left);
                while l < mid && r < right {
                    let ord = {
                        let (k1, v1) = key_val(cur[l].as_ref().unwrap());
                        let (k2, v2) = key_val(cur[r].as_ref().unwrap());
                        self.call_sort_cmp(fi, k1, v1, k2, v2)?
                    };
                    if ord != std::cmp::Ordering::Greater {
                        next[out] = cur[l].take();
                        l += 1;
                    } else {
                        next[out] = cur[r].take();
                        r += 1;
                    }
                    out += 1;
                }
                while l < mid {
                    next[out] = cur[l].take();
                    l += 1;
                    out += 1;
                }
                while r < right {
                    next[out] = cur[r].take();
                    r += 1;
                    out += 1;
                }
                left = right;
            }
            std::mem::swap(&mut cur, &mut next);
            width = width.saturating_mul(2);
        }
        Ok(cur.into_iter().map(|x| x.unwrap()).collect())
    }

    fn builtin(&mut self, name: &str, args: &[Expr]) -> EResult<Val> {
        if name == "length" {
            let char_len = |s: &str| crate::shell::logical_char_count(s);
            if args.is_empty() {
                self.ensure_record();
                return Ok(Val::Num(char_len(&self.fields[0]) as f64));
            }
            match &args[0] {
                Expr::Str(lit) => return Ok(Val::Num(char_len(lit) as f64)),
                Expr::Field(fe) => {
                    if let Expr::Num(k) = **fe {
                        if k >= 0.0 {
                            return Ok(Val::Num(char_len(self.field_str(k as usize)) as f64));
                        }
                    }
                }
                Expr::Var(n, slot) if n != "NF" => {
                    let raw = self.resolve_slot(n, slot);
                    match self.cell_at(raw) {
                        Cell::Array(a) => return Ok(Val::Num(a.borrow().len() as f64)),
                        Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => {
                            return Ok(Val::Num(char_len(s) as f64));
                        }
                        Cell::Untyped | Cell::Scalar(Val::Uninit) => return Ok(Val::Num(0.0)),
                        Cell::Scalar(Val::Num(_)) => {}
                    }
                }
                Expr::Builtin(cname, cargs) => {
                    if (cname == "tolower" || cname == "toupper") && cargs.len() == 1 {
                        let is_lower = cname == "tolower";
                        let n = self.with_expr_str(&cargs[0], |st| {
                            if st.is_ascii() {
                                st.len()
                            } else if is_lower {
                                crate::shell::logical_char_count(&st.to_lowercase())
                            } else {
                                crate::shell::logical_char_count(&st.to_uppercase())
                            }
                        })?;
                        return Ok(Val::Num(n as f64));
                    }
                    if cname == "substr" && !cargs.is_empty() {
                        let e0 = &cargs[0];
                        let e0_owned = if expr_can_mutate(e0, self.prog) {
                            Some(self.with_expr_str(e0, |s| s.to_string())?)
                        } else {
                            None
                        };
                        let m = match cargs.get(1) { Some(e) => self.eval_num(e)?, None => 0.0 };
                        let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                        let len = if let Some(e2) = cargs.get(2) {
                            let l = self.eval_num(e2)?;
                            if !(l >= 1.0) {
                                return Ok(Val::Num(0.0));
                            }
                            l.trunc()
                        } else {
                            f64::INFINITY
                        };
                        let len_fn = |st: &str| -> usize {
                            let total = char_len(st);
                            if start > total as f64 {
                                return 0;
                            }
                            let rem = total - (start as usize - 1);
                            if len >= rem as f64 { rem } else { len as usize }
                        };
                        let n = match e0_owned {
                            Some(ref st) => len_fn(st),
                            None => self.with_expr_str(e0, len_fn)?,
                        };
                        return Ok(Val::Num(n as f64));
                    }
                }
                _ => {}
            }
            let v = self.eval(&args[0])?;
            let mut tmp = String::new();
            let cf = if matches!(v, Val::Num(_)) { Some(self.convfmt()) } else { None };
            let st = val_as_str(&v, cf.as_deref().map_or("", String::as_str), &mut tmp);
            return Ok(Val::Num(char_len(st) as f64));
        }
        match name {
            "substr" => {
                let Some(e0) = args.first() else { return Ok(val_str_ref("")); };
                let e0_owned = if expr_can_mutate(e0, self.prog) {
                    Some(self.with_expr_str(e0, |s| s.to_string())?)
                } else {
                    None
                };
                let m = match args.get(1) { Some(e) => self.eval_num(e)?, None => 0.0 };
                let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                let len = if let Some(e2) = args.get(2) {
                    let l = self.eval_num(e2)?;
                    if !(l >= 1.0) {
                        return Ok(val_str_ref(""));
                    }
                    l.trunc()
                } else {
                    f64::INFINITY
                };
                let slice_fn = |st: &str| {
                    if st.is_ascii() {
                        let n = st.len();
                        if start > n as f64 {
                            return val_str_ref("");
                        }
                        let skip = start as usize - 1;
                        let end = if len >= n as f64 { n } else { skip.saturating_add(len as usize).min(n) };
                        return val_str(st[skip..end].to_string());
                    }
                    let nchars = crate::shell::logical_char_count(st) as f64;
                    if start > nchars {
                        val_str_ref("")
                    } else {
                        let skip = start as usize - 1;
                        let take = if len >= nchars { usize::MAX } else { len as usize };
                        val_str(crate::shell::logical_char_slice(st, skip, take))
                    }
                };
                return match e0_owned {
                    Some(ref st) => Ok(slice_fn(st)),
                    None => self.with_expr_str(e0, slice_fn),
                };
            }
            "index" => {
                if args.len() < 2 {
                    return Ok(Val::Num(0.0));
                }
                let ic = self.icase();
                if !ic {
                    if let Expr::Str(needle) = &args[1] {
                        let nb = needle.as_bytes();
                        let found = self.with_expr_str(&args[0], |hay| {
                            if nb.is_empty() {
                                return 1usize;
                            }
                            let hb = hay.as_bytes();
                            let pos = if nb.len() == 1 {
                                memchr::memchr(nb[0], hb)
                            } else if hb.len() <= 256 && nb.len() <= 16 {
                                let b0 = nb[0];
                                let rest = &nb[1..];
                                let mut p = 0usize;
                                let mut hit = None;
                                while p + nb.len() <= hb.len() {
                                    let Some(rel) = memchr::memchr(b0, &hb[p..hb.len() - rest.len()]) else {
                                        break;
                                    };
                                    let idx = p + rel;
                                    if &hb[idx + 1..idx + nb.len()] == rest {
                                        hit = Some(idx);
                                        break;
                                    }
                                    p = idx + 1;
                                }
                                hit
                            } else {
                                memchr::memmem::find(hb, nb)
                            };
                            match pos {
                                Some(p) if hay.as_bytes()[..p].is_ascii() => p + 1,
                                Some(p) => hay[..p].chars().count() + 1,
                                None => 0,
                            }
                        })?;
                        return Ok(Val::Num(found as f64));
                    }
                }
                let a = self.with_expr_str(&args[0], |s| s.to_string())?;
                let b = self.with_expr_str(&args[1], |s| s.to_string())?;
                let found = if ic {
                    let al = if a.is_ascii() { a.to_ascii_lowercase() } else { a.to_lowercase() };
                    let bl = if b.is_ascii() { b.to_ascii_lowercase() } else { b.to_lowercase() };
                    memchr::memmem::find(al.as_bytes(), bl.as_bytes()).map(|p| {
                        if al.is_ascii() { p + 1 } else { al[..p].chars().count() + 1 }
                    })
                } else {
                    memchr::memmem::find(a.as_bytes(), b.as_bytes()).map(|p| {
                        if a.is_ascii() { p + 1 } else { a[..p].chars().count() + 1 }
                    })
                };
                return Ok(Val::Num(found.unwrap_or(0) as f64));
            }
            "tolower" => {
                let Some(e0) = args.first() else { return Ok(val_str_ref("")); };
                return self.with_expr_str(e0, |st| {
                    if st.is_ascii() {
                        val_str(st.to_ascii_lowercase())
                    } else {
                        val_str(st.to_lowercase())
                    }
                });
            }
            "toupper" => {
                let Some(e0) = args.first() else { return Ok(val_str_ref("")); };
                return self.with_expr_str(e0, |st| {
                    if st.is_ascii() {
                        val_str(st.to_ascii_uppercase())
                    } else {
                        val_str(st.to_uppercase())
                    }
                });
            }
            _ => {}
        }
        let cf = self.convfmt();
        macro_rules! s {
            ($i:expr) => {{
                let v = match args.get($i) {
                    Some(e) => self.eval(e)?,
                    None => Val::Uninit,
                };
                str_of(&v, &cf)
            }};
        }
        macro_rules! n {
            ($i:expr) => {{
                let v = match args.get($i) {
                    Some(e) => self.eval(e)?,
                    None => Val::Uninit,
                };
                num_of(&v)
            }};
        }
        Ok(match name {
            "split" => {
                let (arr_name, arr_slot) = match args.get(1) {
                    Some(Expr::Var(n, sl)) => (n.as_str(), sl),
                    _ => return Err(Ctl::Err("split: second argument is not an array".into())),
                };
                let sep_arr = match args.get(3) {
                    Some(Expr::Var(n, sl)) => Some((n.as_str(), sl)),
                    Some(_) => return Err(Ctl::Err("split: fourth argument is not an array".into())),
                    None => None,
                };
                // Fast path: 2-, 3-, or 4-arg split (single-byte, " " w/o seps, ASCII char-class LUT, or regex).
                // Populates OrdMap directly in place via prepare_seq/put_seq_part/finish_seq without Vec<String>.
                {
                    let is_ere = matches!(args.get(2), Some(Expr::Ere(_)));
                    let pat_owned: String;
                    let pat_rc: Rc<String>;
                    let pat: &str = if let Some(Expr::Ere(ei)) = args.get(2) {
                        self.prog.regexes[*ei].as_str()
                    } else if let Some(Expr::Str(lit)) = args.get(2) {
                        lit.as_str()
                    } else if args.len() > 2 {
                        pat_owned = s!(2);
                        &pat_owned
                    } else {
                        pat_rc = self.sget_slot(self.sp.fs);
                        pat_rc.as_str()
                    };
                    let ic = self.icase();
                    let simple_delim = if !is_ere && pat == " " {
                        if sep_arr.is_none() { Some(None) } else { None }
                    } else if pat.len() == 1 && (!is_ere || !b"^$.[]|()*+?{\\".contains(&pat.as_bytes()[0])) {
                        let b = pat.as_bytes()[0];
                        if b < 0x80 {
                            Some(Some(b))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let is_field0 = matches!(
                        args.first(),
                        Some(Expr::Field(fe)) if matches!(**fe, Expr::Num(k) if k == 0.0)
                    );
                    if let Some(delim_opt) = simple_delim {
                        if is_field0 {
                            self.ensure_record();
                        }
                        let st_owned = if is_field0 { String::new() } else { s!(0) };
                        let a = self.get_array_at(arr_name, arr_slot)?;
                        let sa_opt = match sep_arr {
                            Some((sn, sslot)) => Some(self.get_array_at(sn, sslot)?),
                            None => None,
                        };
                        let aliased = sa_opt.as_ref().is_some_and(|sa| Rc::ptr_eq(&a, sa));
                        if !aliased {
                            let st: &str = if is_field0 { &self.fields[0] } else { &st_owned };
                            let mut m = a.borrow_mut();
                            if sa_opt.is_none() && st.len() <= u32::MAX as usize {
                                let cnt = match delim_opt {
                                    None => m.set_lazy_split_ws(st),
                                    Some(b) => m.set_lazy_split_byte(st, b),
                                };
                                return Ok(Val::Num(cnt as f64));
                            }
                            let prev_seq = m.prepare_seq();
                            if st.is_empty() {
                                m.finish_seq(0, prev_seq);
                                if let Some(ref sa) = sa_opt {
                                    let mut sm = sa.borrow_mut();
                                    let prev_s = sm.prepare_seq();
                                    sm.finish_seq(0, prev_s);
                                }
                                return Ok(Val::Num(0.0));
                            }
                            let mut cnt = 0usize;
                            match delim_opt {
                                None => {
                                    for part in st.split(|c: char| c == ' ' || c == '\t' || c == '\n') {
                                        if !part.is_empty() {
                                            m.put_seq_part(cnt, prev_seq, part);
                                            cnt += 1;
                                        }
                                    }
                                }
                                Some(b) => {
                                    let mut start = 0usize;
                                    for pos in memchr::memchr_iter(b, st.as_bytes()) {
                                        m.put_seq_part(cnt, prev_seq, &st[start..pos]);
                                        cnt += 1;
                                        start = pos + 1;
                                    }
                                    m.put_seq_part(cnt, prev_seq, &st[start..]);
                                    cnt += 1;
                                    if let Some(ref sa) = sa_opt {
                                        let mut sm = sa.borrow_mut();
                                        let prev_s = sm.prepare_seq();
                                        let nsep = cnt.saturating_sub(1);
                                        if nsep > 0 {
                                            let sep_rc = Rc::new(String::from(b as char));
                                            for k in 0..nsep {
                                                sm.put_seq_val(k, prev_s, Val::Str(sep_rc.clone()));
                                            }
                                        }
                                        sm.finish_seq(nsep, prev_s);
                                    }
                                }
                            }
                            m.finish_seq(cnt, prev_seq);
                            return Ok(Val::Num(cnt as f64));
                        }
                    }
                    // Multi-char regex (literal /re/ or string): LUT fastpath for `[...]`/`[...]+`,
                    // or direct `AwkRegex` streaming into OrdMap without intermediate Vec<String>.
                    if is_ere || pat.chars().count() > 1 {
                        let pat_str = pat.to_string();
                        if let Some((r, has_lut)) = self.get_cached_fs(&pat_str, ic) {
                            if is_field0 {
                                self.ensure_record();
                            }
                            let st_owned = if is_field0 { String::new() } else { s!(0) };
                            let a = self.get_array_at(arr_name, arr_slot)?;
                            let sa_opt = match sep_arr {
                                Some((sn, sslot)) => Some(self.get_array_at(sn, sslot)?),
                                None => None,
                            };
                            let aliased = sa_opt.as_ref().is_some_and(|sa| Rc::ptr_eq(&a, sa));
                            if !aliased {
                                let st: &str = if is_field0 { &self.fields[0] } else { &st_owned };
                                let mut m = a.borrow_mut();
                                let prev_seq = m.prepare_seq();
                                let mut sm_opt = sa_opt.as_ref().map(|sa| {
                                    let mut sm = sa.borrow_mut();
                                    let prev_s = sm.prepare_seq();
                                    (sm, prev_s)
                                });
                                if st.is_empty() {
                                    m.finish_seq(0, prev_seq);
                                    if let Some((mut sm, prev_s)) = sm_opt {
                                        sm.finish_seq(0, prev_s);
                                    }
                                    return Ok(Val::Num(0.0));
                                }
                                let mut cnt = 0usize;
                                let mut scnt = 0usize;
                                if has_lut {
                                    let (lut, is_plus) = {
                                        let (ref b, ip) = self.fs_cache.as_ref().unwrap().3.as_ref().unwrap();
                                        (b.as_ref(), *ip)
                                    };
                                    let bs = st.as_bytes();
                                    let mut i = 0usize;
                                    let mut start = 0usize;
                                    while i < bs.len() {
                                        if lut[bs[i] as usize] {
                                            m.put_seq_part(cnt, prev_seq, &st[start..i]);
                                            cnt += 1;
                                            let sep_start = i;
                                            if is_plus {
                                                while i < bs.len() && lut[bs[i] as usize] {
                                                    i += 1;
                                                }
                                            } else {
                                                i += 1;
                                            }
                                            if let Some((ref mut sm, prev_s)) = sm_opt {
                                                sm.put_seq_str(scnt, prev_s, &st[sep_start..i]);
                                                scnt += 1;
                                            }
                                            start = i;
                                        } else {
                                            i += 1;
                                        }
                                    }
                                    m.put_seq_part(cnt, prev_seq, &st[start..]);
                                    cnt += 1;
                                } else {
                                    let mut last = 0usize;
                                    let mut pos = 0usize;
                                    while pos < st.len() {
                                        let hit = if r.posix_alts.is_some() {
                                            r.find_at_posix(st, pos)
                                        } else {
                                            r.re.find_at(st, pos).map(|mat| (mat.start(), mat.end()))
                                        };
                                        let Some((ms, me)) = hit else {
                                            break;
                                        };
                                        if ms == me {
                                            pos = next_char_boundary(st, me);
                                            continue;
                                        }
                                        m.put_seq_part(cnt, prev_seq, &st[last..ms]);
                                        cnt += 1;
                                        if let Some((ref mut sm, prev_s)) = sm_opt {
                                            sm.put_seq_str(scnt, prev_s, &st[ms..me]);
                                            scnt += 1;
                                        }
                                        last = me;
                                        pos = me;
                                    }
                                    m.put_seq_part(cnt, prev_seq, &st[last..]);
                                    cnt += 1;
                                }
                                m.finish_seq(cnt, prev_seq);
                                if let Some((mut sm, prev_s)) = sm_opt {
                                    sm.finish_seq(scnt, prev_s);
                                }
                                return Ok(Val::Num(cnt as f64));
                            }
                        }
                    }
                }
                let st = s!(0);
                let mut sep_entries: Vec<(usize, String)> = Vec::new();
                let seps_opt = sep_arr.as_ref().map(|_| &mut sep_entries);
                let parts = if let Some(Expr::Ere(i)) = args.get(2) {
                    if st.is_empty() {
                        vec![]
                    } else {
                        let r = self.reg_at(*i)?;
                        Self::split_regex_parts(&r, &st, seps_opt)
                    }
                } else {
                    let fs = if args.len() > 2 { s!(2) } else { (*self.sget_slot(self.sp.fs)).clone() };
                    self.split_with_seps(&st, &fs, false, seps_opt)
                };
                let a = self.get_array_at(arr_name, arr_slot)?;
                let mut m = a.borrow_mut();
                m.clear();
                for (i, p) in parts.iter().enumerate() {
                    m.set_rc(num_key_rc(i + 1), strnum(p));
                }
                drop(m);
                if let Some((sn, sslot)) = sep_arr {
                    let sa = self.get_array_at(sn, sslot)?;
                    let mut sm = sa.borrow_mut();
                    sm.clear();
                    for (idx, sep_s) in sep_entries {
                        sm.set_rc(num_key_rc(idx), val_str(sep_s));
                    }
                }
                Val::Num(parts.len() as f64)
            }
            "patsplit" => {
                let (arr_name, arr_slot) = match args.get(1) {
                    Some(Expr::Var(n, sl)) => (n.as_str(), sl),
                    _ => return Err(Ctl::Err("patsplit: second argument is not an array".into())),
                };
                let sep_arr = match args.get(3) {
                    Some(Expr::Var(n, sl)) => Some((n.as_str(), sl)),
                    Some(_) => return Err(Ctl::Err("patsplit: fourth argument is not an array".into())),
                    None => None,
                };
                let is_field0 = matches!(
                    args.first(),
                    Some(Expr::Field(fe)) if matches!(**fe, Expr::Num(k) if k == 0.0)
                );
                let st_owned = if is_field0 { String::new() } else { s!(0) };
                let ic = self.icase();
                let pat_owned: String;
                let fp_rc: Rc<String>;
                let pat: &str = if let Some(e) = args.get(2) {
                    match e {
                        Expr::Ere(i) => self.prog.regexes[*i].as_str(),
                        Expr::Str(lit) => lit.as_str(),
                        _ => {
                            let cf = self.convfmt();
                            let v = self.eval(e)?;
                            pat_owned = str_of(&v, &cf);
                            &pat_owned
                        }
                    }
                } else {
                    fp_rc = self.sget_slot(self.sp.fpat);
                    if fp_rc.is_empty() { "[^ \t\n]+" } else { fp_rc.as_str() }
                };
                let (re, has_lut) = self.get_cached_patsplit(pat, ic)?;
                let a = self.get_array_at(arr_name, arr_slot)?;
                let sa_opt = match sep_arr {
                    Some((sn, sslot)) => Some(self.get_array_at(sn, sslot)?),
                    None => None,
                };
                let aliased = sa_opt.as_ref().is_some_and(|sa| Rc::ptr_eq(&a, sa));
                if is_field0 {
                    self.ensure_record();
                }
                let st: &str = if is_field0 { &self.fields[0] } else { &st_owned };
                if !aliased {
                    let mut m = a.borrow_mut();
                    let prev_seq = m.prepare_seq();
                    let mut sm_opt = sa_opt.as_ref().map(|sa| {
                        let mut sm = sa.borrow_mut();
                        let prev_s = sm.prepare_seq0();
                        (sm, prev_s)
                    });
                    if st.is_empty() {
                        m.finish_seq(0, prev_seq);
                        if let Some((mut sm, prev_s)) = sm_opt {
                            sm.finish_seq0(0, prev_s);
                        }
                        return Ok(Val::Num(0.0));
                    }
                    let mut cnt = 0usize;
                    let use_lut = has_lut && {
                        let neg = self.patsplit_cache.as_ref().unwrap().3.as_ref().unwrap().1;
                        !neg || !ic || st.is_ascii()
                    };
                    if use_lut {
                        let lut = self.patsplit_cache.as_ref().unwrap().3.as_ref().unwrap().0.as_ref();
                        let bs = st.as_bytes();
                        let mut i = 0usize;
                        let mut last_end = 0usize;
                        while i < bs.len() {
                            if lut[bs[i] as usize] {
                                let ms = i;
                                i += 1;
                                while i < bs.len() && lut[bs[i] as usize] {
                                    i += 1;
                                }
                                if let Some((ref mut sm, prev_s)) = sm_opt {
                                    sm.put_seq0_str(cnt, prev_s, &st[last_end..ms]);
                                }
                                m.put_seq_part(cnt, prev_seq, &st[ms..i]);
                                cnt += 1;
                                last_end = i;
                            } else {
                                i += 1;
                            }
                        }
                        if let Some((mut sm, prev_s)) = sm_opt {
                            sm.put_seq0_str(cnt, prev_s, &st[last_end..]);
                            sm.finish_seq0(cnt + 1, prev_s);
                        }
                    } else {
                        let mut pos = 0usize;
                        let mut last_end = 0usize;
                        while pos <= st.len() {
                            match re.find_at_posix(st, pos) {
                                Some((ms, me)) => {
                                    if ms == me && cnt > 0 && ms == last_end {
                                        let next = next_char_boundary(st, ms);
                                        if next > st.len() {
                                            break;
                                        }
                                        pos = next;
                                        continue;
                                    }
                                    if let Some((ref mut sm, prev_s)) = sm_opt {
                                        sm.put_seq0_str(cnt, prev_s, &st[last_end..ms]);
                                    }
                                    m.put_seq_part(cnt, prev_seq, &st[ms..me]);
                                    cnt += 1;
                                    last_end = me;
                                    pos = if me > ms {
                                        me
                                    } else if pos < st.len() {
                                        next_char_boundary(st, pos)
                                    } else {
                                        break;
                                    };
                                }
                                None => break,
                            }
                        }
                        if let Some((mut sm, prev_s)) = sm_opt {
                            sm.put_seq0_str(cnt, prev_s, &st[last_end..]);
                            sm.finish_seq0(cnt + 1, prev_s);
                        }
                    }
                    m.finish_seq(cnt, prev_seq);
                    return Ok(Val::Num(cnt as f64));
                }
                let mut parts: Vec<String> = Vec::new();
                let mut seps: Vec<(usize, String)> = Vec::new();
                if !st.is_empty() {
                    let mut pos = 0usize;
                    let mut last_end = 0usize;
                    while pos <= st.len() {
                        match re.find_at_posix(st, pos) {
                            Some((ms, me)) => {
                                if ms == me && !parts.is_empty() && ms == last_end {
                                    let next = next_char_boundary(st, ms);
                                    if next > st.len() {
                                        break;
                                    }
                                    pos = next;
                                    continue;
                                }
                                seps.push((parts.len(), st[last_end..ms].to_string()));
                                parts.push(st[ms..me].to_string());
                                last_end = me;
                                pos = if me > ms {
                                    me
                                } else if pos < st.len() {
                                    next_char_boundary(st, pos)
                                } else {
                                    break;
                                };
                            }
                            None => break,
                        }
                    }
                    seps.push((parts.len(), st[last_end..].to_string()));
                }
                {
                    let mut m = a.borrow_mut();
                    m.clear();
                    for (i, p) in parts.iter().enumerate() {
                        m.set_rc(num_key_rc(i + 1), strnum(p));
                    }
                }
                if let Some(sa) = sa_opt {
                    let mut sm = sa.borrow_mut();
                    sm.clear();
                    for (idx, sep_s) in seps {
                        sm.set_rc(num_key_rc(idx), val_str(sep_s));
                    }
                }
                Val::Num(parts.len() as f64)
            }
            "typeof" => {
                let kind = match args.first() {
                    None => "untyped",
                    Some(Expr::Var(n, slot)) => {
                        let raw = self.resolve_slot(n, slot);
                        match self.cell_at(raw) {
                            Cell::Array(_) => "array",
                            Cell::Untyped => "untyped",
                            Cell::Scalar(Val::Uninit) => "unassigned",
                            Cell::Scalar(Val::Num(_)) => "number",
                            Cell::Scalar(Val::StrNum(..)) => "strnum",
                            Cell::Scalar(Val::Str(_)) => "string",
                        }
                    }
                    Some(e) => match self.eval(e)? {
                        Val::Num(_) => "number",
                        Val::StrNum(..) => "strnum",
                        Val::Str(_) => "string",
                        Val::Uninit => "unassigned",
                    },
                };
                val_str_ref(kind)
            }
            "isarray" => {
                let is_arr = match args.first() {
                    None => false,
                    Some(Expr::Var(n, slot)) => {
                        let raw = self.resolve_slot(n, slot);
                        matches!(self.cell_at(raw), Cell::Array(_))
                    }
                    Some(e) => {
                        let _ = self.eval(e)?;
                        false
                    }
                };
                Val::Num(if is_arr { 1.0 } else { 0.0 })
            }
            "gensub" => {
                if args.len() < 3 {
                    return Err(Ctl::Err("gensub: missing arguments".into()));
                }
                let re = self.re_of(&args[0])?;
                let repl_owned: String;
                let repl: &str = match &args[1] {
                    Expr::Str(lit) => lit.as_str(),
                    _ => {
                        repl_owned = s!(1);
                        &repl_owned
                    }
                };
                let (global, nth) = match &args[2] {
                    Expr::Num(n) => {
                        let ni = n.trunc() as i64;
                        (false, if ni < 1 { 1 } else { ni as usize })
                    }
                    Expr::Str(lit) if lit.starts_with('g') || lit.starts_with('G') => (true, 1usize),
                    _ => {
                        let how_v = self.eval(&args[2])?;
                        let how_s = str_of(&how_v, &cf);
                        if how_s.starts_with('g') || how_s.starts_with('G') {
                            (true, 1usize)
                        } else {
                            let n = num_of(&how_v).trunc() as i64;
                            (false, if n < 1 { 1 } else { n as usize })
                        }
                    }
                };
                let is_field0 = match args.get(3) {
                    None => true,
                    Some(Expr::Field(fe)) => matches!(**fe, Expr::Num(k) if k == 0.0),
                    _ => false,
                };
                if is_field0 {
                    self.ensure_record();
                }
                let mut out_s = String::with_capacity(self.fields[0].len() + 16);
                if is_field0 {
                    gensub_exec_into(&re, &self.fields[0], repl, global, nth, &mut out_s);
                } else {
                    let tv = self.eval(args.get(3).unwrap())?;
                    let mut ttmp = String::new();
                    let src = val_as_str(&tv, &cf, &mut ttmp);
                    gensub_exec_into(&re, src, repl, global, nth, &mut out_s);
                }
                val_str(out_s)
            }
            "strtonum" => {
                let v = match args.first() {
                    Some(e) => self.eval(e)?,
                    None => Val::Uninit,
                };
                match v {
                    Val::Num(n) => Val::Num(n),
                    Val::Uninit => Val::Num(0.0),
                    Val::Str(s) | Val::StrNum(s, _) => Val::Num(awk_strtonum(&s)),
                }
            }
            "asort" | "asorti" => {
                let by_index = name == "asorti";
                let src_name = match args.first() {
                    Some(Expr::Var(n, _)) => n.clone(),
                    _ => return Err(Ctl::Err(format!("{}: first argument is not an array", name))),
                };
                let dst_name = match args.get(1) {
                    Some(Expr::Var(n, _)) => Some(n.clone()),
                    Some(_) => return Err(Ctl::Err(format!("{}: second argument is not an array", name))),
                    None => None,
                };
                let how = if args.len() > 2 {
                    s!(2)
                } else if by_index {
                    "@ind_str_asc".to_string()
                } else {
                    "@val_type_asc".to_string()
                };
                let src_arr = self.get_array(&src_name)?;
                let dst_arr = match &dst_name {
                    Some(dn) => self.get_array(dn)?,
                    None => src_arr.clone(),
                };
                if !is_builtin_sort_order(&how) {
                    let Some(&fi) = self.prog.func_idx.get(how.as_str()) else {
                        return Err(Ctl::Err(format!("fatal: sort comparison function `{}' is not defined", how)));
                    };
                    let items = src_arr.borrow().to_entries_vec();
                    let items = self.sort_entries_by_user_fn(fi, items, |e| (e.0.as_ref(), &e.1))?;
                    let n = items.len();
                    let out_vals: Vec<Val> = items
                        .into_iter()
                        .map(|(k, v)| if by_index { val_str_ref(&k) } else { v })
                        .collect();
                    dst_arr.borrow_mut().set_from_1based_vals(out_vals);
                    return Ok(Val::Num(n as f64));
                }
                if !by_index && !how.starts_with("@ind_") {
                    let mut vals = src_arr.borrow().to_vals_vec();
                    sort_awk_vals(&mut vals, &how, &cf);
                    let n = vals.len();
                    dst_arr.borrow_mut().set_from_1based_vals(vals);
                    return Ok(Val::Num(n as f64));
                }
                let mut items: Vec<(Rc<str>, Val)> = {
                    let bm = src_arr.borrow();
                    bm.to_entries_vec()
                };
                sort_awk_entries(&mut items, &how, &cf);
                let n = items.len();
                let out_vals: Vec<Val> = items
                    .into_iter()
                    .map(|(k, v)| if by_index { val_str_ref(&k) } else { v })
                    .collect();
                dst_arr.borrow_mut().set_from_1based_vals(out_vals);
                Val::Num(n as f64)
            }
            "sub" | "gsub" => {
                let Some(pat_expr) = args.first() else {
                    return Err(Ctl::Err(format!("{}: missing arguments", name)));
                };
                let global = name == "gsub";
                let is_field0 = match args.get(2) {
                    None => true,
                    Some(Expr::Field(fe)) => matches!(**fe, Expr::Num(k) if k == 0.0),
                    _ => false,
                };
                if let Expr::Ere(i) = pat_expr {
                    let pat_s = self.prog.regexes[*i].as_str();
                    let repl_owned: String;
                    let repl: &str = match args.get(1) {
                        Some(Expr::Str(lit)) => lit.as_str(),
                        None => "",
                        _ => {
                            repl_owned = s!(1);
                            &repl_owned
                        }
                    };
                    let ic = self.icase();
                    if let Some(sr) = crate::applets::grep::parse_simple_re(pat_s) {
                        if is_field0 {
                            self.ensure_record();
                            let mut buf = std::mem::take(&mut self.fmt_buf);
                            buf.clear();
                            let res = substitute_simple_into(sr, &self.fields[0], repl, global, ic, &mut buf);
                            if let Some(n) = res {
                                if n > 0 {
                                    if self.fields.is_empty() {
                                        self.fields.push(std::mem::take(&mut buf));
                                    } else {
                                        std::mem::swap(&mut self.fields[0], &mut buf);
                                    }
                                    self.invalidate_fields();
                                    self.record_valid = true;
                                }
                                buf.clear();
                                self.fmt_buf = buf;
                                return Ok(Val::Num(n as f64));
                            }
                            buf.clear();
                            self.fmt_buf = buf;
                        } else {
                            let target = args.get(2).unwrap();
                            if let Some(n) = self.try_sub_inplace(target, Some(sr), None, repl, global, ic)? {
                                return Ok(Val::Num(n as f64));
                            }
                            let tv = self.eval(target)?;
                            let mut ttmp = String::new();
                            let src = val_as_str(&tv, &cf, &mut ttmp);
                            if let Some((res, n)) = substitute_simple(sr, src, repl, global, ic) {
                                if n > 0 && is_lvalue(target) {
                                    self.assign(target, val_str(res))?;
                                }
                                return Ok(Val::Num(n as f64));
                            }
                        }
                    }
                    let re = self.reg_at(*i)?;
                    if is_field0 {
                        self.ensure_record();
                        let mut buf = std::mem::take(&mut self.fmt_buf);
                        buf.clear();
                        let n = substitute_into(&re, &self.fields[0], repl, global, ic, &mut buf);
                        if n > 0 {
                            if self.fields.is_empty() {
                                self.fields.push(std::mem::take(&mut buf));
                            } else {
                                std::mem::swap(&mut self.fields[0], &mut buf);
                            }
                            self.invalidate_fields();
                            self.record_valid = true;
                        }
                        buf.clear();
                        self.fmt_buf = buf;
                        return Ok(Val::Num(n as f64));
                    }
                    let target = args.get(2).unwrap();
                    if let Some(n) = self.try_sub_inplace(target, None, Some(&re), repl, global, ic)? {
                        return Ok(Val::Num(n as f64));
                    }
                    let tv = self.eval(target)?;
                    let src = str_of(&tv, &cf);
                    let mut res = String::new();
                    let n = substitute_into(&re, &src, repl, global, ic, &mut res);
                    if n > 0 && is_lvalue(target) {
                        self.assign(target, val_str(res))?;
                    }
                    return Ok(Val::Num(n as f64));
                }
                let pv = self.eval(pat_expr)?;
                let mut ptmp = String::new();
                let pat_s = val_as_str(&pv, &cf, &mut ptmp);
                let repl_owned: String;
                let repl: &str = match args.get(1) {
                    Some(Expr::Str(lit)) => lit.as_str(),
                    None => "",
                    _ => {
                        repl_owned = s!(1);
                        &repl_owned
                    }
                };
                let ic = self.icase();
                if let Some(sr) = crate::applets::grep::parse_simple_re(pat_s) {
                    if is_field0 {
                        self.ensure_record();
                        let mut buf = std::mem::take(&mut self.fmt_buf);
                        buf.clear();
                        let res = substitute_simple_into(sr, &self.fields[0], repl, global, ic, &mut buf);
                        if let Some(n) = res {
                            if n > 0 {
                                if self.fields.is_empty() {
                                    self.fields.push(std::mem::take(&mut buf));
                                } else {
                                    std::mem::swap(&mut self.fields[0], &mut buf);
                                }
                                self.invalidate_fields();
                                self.record_valid = true;
                            }
                            buf.clear();
                            self.fmt_buf = buf;
                            return Ok(Val::Num(n as f64));
                        }
                        buf.clear();
                        self.fmt_buf = buf;
                    } else {
                        let target = args.get(2).unwrap();
                        if let Some(n) = self.try_sub_inplace(target, Some(sr), None, repl, global, ic)? {
                            return Ok(Val::Num(n as f64));
                        }
                        let tv = self.eval(target)?;
                        let mut ttmp = String::new();
                        let src = val_as_str(&tv, &cf, &mut ttmp);
                        if let Some((res, n)) = substitute_simple(sr, src, repl, global, ic) {
                            if n > 0 && is_lvalue(target) {
                                self.assign(target, val_str(res))?;
                            }
                            return Ok(Val::Num(n as f64));
                        }
                    }
                }
                let re = self.regex(pat_s)?;
                if is_field0 {
                    self.ensure_record();
                    let mut buf = std::mem::take(&mut self.fmt_buf);
                    buf.clear();
                    let n = substitute_into(&re, &self.fields[0], repl, global, ic, &mut buf);
                    if n > 0 {
                        if self.fields.is_empty() {
                            self.fields.push(std::mem::take(&mut buf));
                        } else {
                            std::mem::swap(&mut self.fields[0], &mut buf);
                        }
                        self.invalidate_fields();
                        self.record_valid = true;
                    }
                    buf.clear();
                    self.fmt_buf = buf;
                    return Ok(Val::Num(n as f64));
                }
                let target = args.get(2).unwrap();
                if let Some(n) = self.try_sub_inplace(target, None, Some(&re), repl, global, ic)? {
                    return Ok(Val::Num(n as f64));
                }
                let tv = self.eval(target)?;
                let src = str_of(&tv, &cf);
                let mut res = String::new();
                let n = substitute_into(&re, &src, repl, global, ic, &mut res);
                if n > 0 && is_lvalue(target) {
                    self.assign(target, val_str(res))?;
                }
                Val::Num(n as f64)
            }
            "match" => {
                let Some(pat_expr) = args.get(1) else {
                    return Err(Ctl::Err("match: missing regexp".into()));
                };
                let is_default_subsep = match &self.globals.vals[self.sp.subsep] {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => s.as_str() == "\x1c",
                    _ => false,
                };
                // Fast zero-alloc path for `match($k, /re/[, arr])` (most common in line processing).
                if let (Some(Expr::Field(fe)), Expr::Ere(re_idx)) = (args.first(), pat_expr) {
                    if let Expr::Num(kf) = **fe {
                        if kf >= 0.0 {
                            let ki = kf as usize;
                            let re = self.reg_at(*re_idx)?;
                            let arr = match args.get(2) {
                                Some(Expr::Var(a, slot)) => Some(self.get_array_at(a, slot)?),
                                _ => None,
                            };
                            let subsep_opt = if arr.is_some() && !is_default_subsep {
                                Some(self.sget_slot(self.sp.subsep))
                            } else {
                                None
                            };
                            let st = self.field_str(ki);
                            let is_ascii = st.is_ascii();
                            let (start, len) = if let Some(arr) = arr {
                                let mut m = arr.borrow_mut();
                                if let Some((pre, suf)) = re.fixed_cap1 {
                                    let hit_span = if let Some(ref pcc) = re.prefix_class_cap {
                                        pcc.find_at(st.as_bytes(), 0)
                                    } else {
                                        re.re.find(st).map(|h| (h.start(), h.end()))
                                    };
                                    if let Some((ms, me)) = hit_span {
                                        let (c1s, c1e) = (ms + pre, me - suf);
                                        let (gs0, gl0, gs1, gl1) = if is_ascii {
                                            ((ms + 1) as f64, (me - ms) as f64, (c1s + 1) as f64, (c1e - c1s) as f64)
                                        } else {
                                            let c0 = st[..ms].chars().count();
                                            let l0 = st[ms..me].chars().count();
                                            let c1 = c0 + st[ms..c1s].chars().count();
                                            let l1 = st[c1s..c1e].chars().count();
                                            ((c0 + 1) as f64, l0 as f64, (c1 + 1) as f64, l1 as f64)
                                        };
                                        if subsep_opt.is_none() {
                                            m.set_match_groups_default(&[(&st[ms..me], gs0, gl0), (&st[c1s..c1e], gs1, gl1)]);
                                        } else {
                                            let subsep = subsep_opt.as_deref().unwrap();
                                            m.clear_for_match();
                                            m.set("0".into(), strnum(&st[ms..me]));
                                            m.set(format!("0{}start", subsep), Val::Num(gs0));
                                            m.set(format!("0{}length", subsep), Val::Num(gl0));
                                            m.set("1".into(), strnum(&st[c1s..c1e]));
                                            m.set(format!("1{}start", subsep), Val::Num(gs1));
                                            m.set(format!("1{}length", subsep), Val::Num(gl1));
                                        }
                                        (gs0, gl0)
                                    } else {
                                        if m.len() > 0 {
                                            m.clear_for_match();
                                        }
                                        (0.0, -1.0)
                                    }
                                } else if let Some((pre, ref delim, suf)) = re.fixed_cap2 {
                                    if let Some(hit) = re.re.find(st) {
                                        let (ms, me) = (hit.start(), hit.end());
                                        let c1s = ms + pre;
                                        let c2e = me - suf;
                                        let mid = &st.as_bytes()[c1s..c2e];
                                        let rel = if delim.len() == 1 {
                                            memchr::memchr(delim[0], mid)
                                        } else {
                                            memchr::memmem::find(mid, delim)
                                        };
                                        let rel = rel.unwrap_or(0);
                                        let c1e = c1s + rel;
                                        let c2s = (c1e + delim.len()).min(c2e);
                                        let (gs0, gl0, gs1, gl1, gs2, gl2) = if is_ascii {
                                            (
                                                (ms + 1) as f64,
                                                (me - ms) as f64,
                                                (c1s + 1) as f64,
                                                (c1e - c1s) as f64,
                                                (c2s + 1) as f64,
                                                (c2e - c2s) as f64,
                                            )
                                        } else {
                                            let c0 = st[..ms].chars().count();
                                            let l0 = st[ms..me].chars().count();
                                            let c1 = c0 + st[ms..c1s].chars().count();
                                            let l1 = st[c1s..c1e].chars().count();
                                            let c2 = c1 + l1 + st[c1e..c2s].chars().count();
                                            let l2 = st[c2s..c2e].chars().count();
                                            ((c0 + 1) as f64, l0 as f64, (c1 + 1) as f64, l1 as f64, (c2 + 1) as f64, l2 as f64)
                                        };
                                        if subsep_opt.is_none() {
                                            m.set_match_groups_default(&[
                                                (&st[ms..me], gs0, gl0),
                                                (&st[c1s..c1e], gs1, gl1),
                                                (&st[c2s..c2e], gs2, gl2),
                                            ]);
                                        } else {
                                            let subsep = subsep_opt.as_deref().unwrap();
                                            m.clear_for_match();
                                            m.set("0".into(), strnum(&st[ms..me]));
                                            m.set(format!("0{}start", subsep), Val::Num(gs0));
                                            m.set(format!("0{}length", subsep), Val::Num(gl0));
                                            m.set("1".into(), strnum(&st[c1s..c1e]));
                                            m.set(format!("1{}start", subsep), Val::Num(gs1));
                                            m.set(format!("1{}length", subsep), Val::Num(gl1));
                                            m.set("2".into(), strnum(&st[c2s..c2e]));
                                            m.set(format!("2{}start", subsep), Val::Num(gs2));
                                            m.set(format!("2{}length", subsep), Val::Num(gl2));
                                        }
                                        (gs0, gl0)
                                    } else {
                                        if m.len() > 0 {
                                            m.clear_for_match();
                                        }
                                        (0.0, -1.0)
                                    }
                                } else if re.posix_alts.is_none() {
                                    // Pure-DFA pre-find: skips PikeVM entirely on non-matching lines and starts
                                    // captures directly at the leftmost match offset on hits.
                                    if let Some(hit) = re.re.find(st) {
                                        let mut locs = re.cap_locs.borrow_mut().take().unwrap_or_else(|| re.re.capture_locations());
                                        let cap_hit = re.re.captures_read_at(&mut locs, st, hit.start());
                                        let res = if cap_hit.is_some() {
                                            let ng = locs.len();
                                            let mut all_some = subsep_opt.is_none();
                                            if all_some {
                                                for i in 0..ng {
                                                    if locs.get(i).is_none() {
                                                        all_some = false;
                                                        break;
                                                    }
                                                }
                                            }
                                            if all_some && ng <= 16 {
                                                let mut groups: [(&str, f64, f64); 16] = [("", 0.0, 0.0); 16];
                                                for i in 0..ng {
                                                    let (bs, be) = locs.get(i).unwrap();
                                                    let (gs, gl) = if is_ascii {
                                                        ((bs + 1) as f64, (be - bs) as f64)
                                                    } else {
                                                        ((st[..bs].chars().count() + 1) as f64, st[bs..be].chars().count() as f64)
                                                    };
                                                    groups[i] = (&st[bs..be], gs, gl);
                                                }
                                                m.set_match_groups_default(&groups[..ng]);
                                                (groups[0].1, groups[0].2)
                                            } else {
                                                m.clear_for_match();
                                                let mut full = (0.0, -1.0);
                                                for i in 0..ng {
                                                    if let Some((bs, be)) = locs.get(i) {
                                                        let (gs, gl) = if is_ascii {
                                                            ((bs + 1) as f64, (be - bs) as f64)
                                                        } else {
                                                            ((st[..bs].chars().count() + 1) as f64, st[bs..be].chars().count() as f64)
                                                        };
                                                        if i == 0 {
                                                            full = (gs, gl);
                                                        }
                                                        if let Some(ref subsep) = subsep_opt {
                                                            m.set(i.to_string(), strnum(&st[bs..be]));
                                                            m.set(format!("{}{}start", i, subsep), Val::Num(gs));
                                                            m.set(format!("{}{}length", i, subsep), Val::Num(gl));
                                                        } else {
                                                            let [k0, ks, kl] = match_default_keys(i);
                                                            m.set_rc(k0, strnum(&st[bs..be]));
                                                            m.set_rc(ks, Val::Num(gs));
                                                            m.set_rc(kl, Val::Num(gl));
                                                        }
                                                    }
                                                }
                                                full
                                            }
                                        } else {
                                            if m.len() > 0 {
                                                m.clear_for_match();
                                            }
                                            (0.0, -1.0)
                                        };
                                        *re.cap_locs.borrow_mut() = Some(locs);
                                        res
                                    } else {
                                        if m.len() > 0 {
                                            m.clear_for_match();
                                        }
                                        (0.0, -1.0)
                                    }
                                } else {
                                    if let Some(spans) = re.captures_posix_spans(st) {
                                        m.clear_for_match();
                                        let mut full = (0.0, -1.0);
                                        for (i, g) in spans.into_iter().enumerate() {
                                            if let Some((s0, e0)) = g {
                                                let txt = &st[s0..e0];
                                                let (gs, gl) = if is_ascii {
                                                    ((s0 + 1) as f64, (e0 - s0) as f64)
                                                } else {
                                                    ((st[..s0].chars().count() + 1) as f64, txt.chars().count() as f64)
                                                };
                                                if i == 0 {
                                                    full = (gs, gl);
                                                }
                                                if let Some(ref subsep) = subsep_opt {
                                                    m.set(i.to_string(), strnum(txt));
                                                    m.set(format!("{}{}start", i, subsep), Val::Num(gs));
                                                    m.set(format!("{}{}length", i, subsep), Val::Num(gl));
                                                } else {
                                                    let [k0, ks, kl] = match_default_keys(i);
                                                    m.set_rc(k0, strnum(txt));
                                                    m.set_rc(ks, Val::Num(gs));
                                                    m.set_rc(kl, Val::Num(gl));
                                                }
                                            }
                                        }
                                        full
                                    } else {
                                        if m.len() > 0 {
                                            m.clear_for_match();
                                        }
                                        (0.0, -1.0)
                                    }
                                }
                            } else {
                                match re.find_posix(st) {
                                    Some((ms, me)) => {
                                        if is_ascii {
                                            ((ms + 1) as f64, (me - ms) as f64)
                                        } else {
                                            ((st[..ms].chars().count() + 1) as f64, st[ms..me].chars().count() as f64)
                                        }
                                    }
                                    None => (0.0, -1.0),
                                }
                            };
                            self.globals.vals[self.sp.rstart] = Cell::Scalar(Val::Num(start));
                            self.globals.vals[self.sp.rlength] = Cell::Scalar(Val::Num(len));
                            return Ok(Val::Num(start));
                        }
                    }
                }
                let st = s!(0);
                let simple_span = if !matches!(pat_expr, Expr::Ere(_)) {
                    let pv = self.eval(pat_expr)?;
                    let mut ptmp = String::new();
                    let pat_s = val_as_str(&pv, &cf, &mut ptmp);
                    let ic = self.icase();
                    if let Some(sr) = crate::applets::grep::parse_simple_re(pat_s) {
                        sr.find(&st, ic).map(|found| (found, None))
                    } else {
                        Some((None, Some(self.regex(pat_s)?)))
                    }
                } else {
                    Some((None, Some(self.re_of(pat_expr)?)))
                };
                let is_ascii = st.is_ascii();
                let (start, len) = match simple_span {
                    Some((found, None)) => {
                        let res = match found {
                            Some((bs, be)) => {
                                let (gs, gl) = if is_ascii {
                                    ((bs + 1) as f64, (be - bs) as f64)
                                } else {
                                    ((st[..bs].chars().count() + 1) as f64, st[bs..be].chars().count() as f64)
                                };
                                (gs, gl, Some(&st[bs..be]))
                            }
                            None => (0.0, -1.0, None),
                        };
                        if let Some(Expr::Var(a, slot)) = args.get(2) {
                            let arr = self.get_array_at(a, slot)?;
                            let mut m = arr.borrow_mut();
                            if let Some(ms) = res.2 {
                                if is_default_subsep {
                                    m.set_match_groups_default(&[(ms, res.0, res.1)]);
                                } else {
                                    let subsep = self.sget_slot(self.sp.subsep);
                                    m.clear_for_match();
                                    m.set("0".into(), strnum(ms));
                                    m.set(format!("0{}start", subsep), Val::Num(res.0));
                                    m.set(format!("0{}length", subsep), Val::Num(res.1));
                                }
                            } else if m.len() > 0 {
                                m.clear_for_match();
                            }
                        }
                        (res.0, res.1)
                    }
                    other => {
                        let re = match other {
                            Some((_, Some(r))) => r,
                            _ => self.re_of(pat_expr)?,
                        };
                        if let Some(Expr::Var(a, slot)) = args.get(2) {
                            let arr = self.get_array_at(a, slot)?;
                            let mut m = arr.borrow_mut();
                            if let Some(spans) = re.captures_posix_spans(&st) {
                                let subsep_opt = if is_default_subsep { None } else { Some(self.sget_slot(self.sp.subsep)) };
                                m.clear_for_match();
                                let mut full = (0.0, -1.0);
                                for (i, g) in spans.into_iter().enumerate() {
                                    if let Some((s0, e0)) = g {
                                        let txt = &st[s0..e0];
                                        let (gs, gl) = if is_ascii {
                                            ((s0 + 1) as f64, (e0 - s0) as f64)
                                        } else {
                                            ((st[..s0].chars().count() + 1) as f64, txt.chars().count() as f64)
                                        };
                                        if i == 0 {
                                            full = (gs, gl);
                                        }
                                        if let Some(ref subsep) = subsep_opt {
                                            m.set(i.to_string(), strnum(txt));
                                            m.set(format!("{}{}start", i, subsep), Val::Num(gs));
                                            m.set(format!("{}{}length", i, subsep), Val::Num(gl));
                                        } else {
                                            let [k0, ks, kl] = match_default_keys(i);
                                            m.set_rc(k0, strnum(txt));
                                            m.set_rc(ks, Val::Num(gs));
                                            m.set_rc(kl, Val::Num(gl));
                                        }
                                    }
                                }
                                full
                            } else {
                                if m.len() > 0 {
                                    m.clear_for_match();
                                }
                                (0.0, -1.0)
                            }
                        } else {
                            match re.find_posix(&st) {
                                Some((ms, me)) => {
                                    if is_ascii {
                                        ((ms + 1) as f64, (me - ms) as f64)
                                    } else {
                                        ((st[..ms].chars().count() + 1) as f64, st[ms..me].chars().count() as f64)
                                    }
                                }
                                None => (0.0, -1.0),
                            }
                        }
                    }
                };
                self.globals.vals[self.sp.rstart] = Cell::Scalar(Val::Num(start));
                self.globals.vals[self.sp.rlength] = Cell::Scalar(Val::Num(len));
                Val::Num(start)
            }
            "sprintf" => {
                if args.is_empty() {
                    return Ok(val_str_ref(""));
                }
                if args.len() == 2 {
                    if let Expr::Str(f) = &args[0] {
                        if f == "%s" {
                            let v = self.eval(&args[1])?;
                            return Ok(match v {
                                Val::Str(_) => v,
                                Val::StrNum(s, _) => Val::Str(s),
                                Val::Uninit => val_str_ref(""),
                                Val::Num(n) => val_str(fmt_num(n, "%.6g")),
                            });
                        }
                    }
                }
                if let Expr::Str(fmt_lit) = &args[0] {
                    if !args[1..].iter().any(|a| expr_can_mutate(a, self.prog)) {
                        let mut out = String::with_capacity(fmt_lit.len() + 16);
                        if self.try_printf_simple(fmt_lit, &args[1..], &mut out)? {
                            return Ok(val_str(out));
                        }
                    }
                }
                let fv;
                let mut ftmp = String::new();
                let f: &str = match &args[0] {
                    Expr::Str(lit) => lit.as_str(),
                    e => {
                        fv = self.eval(e)?;
                        val_as_str(&fv, &cf, &mut ftmp)
                    }
                };
                let mut vals = std::mem::take(&mut self.fmt_args);
                vals.clear();
                for e in &args[1..] {
                    match self.eval(e) {
                        Ok(v) => vals.push(v),
                        Err(err) => {
                            vals.clear();
                            self.fmt_args = vals;
                            return Err(err);
                        }
                    }
                }
                let s_res = sprintf(f, &vals);
                vals.clear();
                self.fmt_args = vals;
                val_str(s_res.map_err(Ctl::Err)?)
            }
            "int" => Val::Num(n!(0).trunc()),
            "sqrt" => Val::Num(n!(0).sqrt()),
            "exp" => Val::Num(n!(0).exp()),
            "log" => Val::Num(n!(0).ln()),
            "sin" => Val::Num(n!(0).sin()),
            "cos" => Val::Num(n!(0).cos()),
            "atan2" => {
                let y = n!(0);
                let x = n!(1);
                Val::Num(y.atan2(x))
            }
            "rand" => {
                // xorshift; deterministic for a given srand seed
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                Val::Num((self.rng >> 11) as f64 / (1u64 << 53) as f64)
            }
            "srand" => {
                let old = self.rand_seed;
                let seed = if args.is_empty() {
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as f64).unwrap_or(0.0)
                } else {
                    n!(0)
                };
                self.rand_seed = seed;
                self.rng = (seed as u64).wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407) | 1;
                Val::Num(old)
            }
            "system" => {
                let cmd = s!(0);
                let _ = self.flush_out_buf();
                for (_, o) in &mut self.outs {
                    if let OutStream::File(f) = o {
                        let _ = f.flush();
                    }
                }
                let st = match self.shell_cmd(&cmd).and_then(|mut c| {
                    crate::shell::spawn_with_io(&mut c, self.io, crate::proc::CommandKind::External)
                }) {
                    Ok(mut c) => {
                        let pid = c.id();
                        let code = c.wait().map(crate::proc::status_code).unwrap_or(127);
                        crate::proc::unregister(pid);
                        code
                    }
                    Err(_) => 127,
                };
                Val::Num(st as f64)
            }
            "close" => {
                let k = s!(0);
                let mut r = -1.0;
                if let Some(pos) = self.outs.iter().position(|(n, _)| *n == k) {
                    let (_, o) = self.outs.remove(pos);
                    r = match o {
                        OutStream::File(mut f) => {
                            let _ = f.flush();
                            0.0
                        }
                        OutStream::Cmd(mut c, writer) => {
                            drop(writer);
                            let pid = c.id();
                            let code = c.wait().map(crate::proc::status_code).unwrap_or(1) as f64;
                            crate::proc::unregister(pid);
                            code
                        }
                    };
                }
                if let Some(pos) = self.ins.iter().position(|(n, _)| *n == k) {
                    let (_, i) = self.ins.remove(pos);
                    r = match i {
                        InStream::File(_) => 0.0,
                        InStream::Cmd(mut c, rd) => {
                            drop(rd);
                            let pid = c.id();
                            let code = c.wait().map(crate::proc::status_code).unwrap_or(1) as f64;
                            crate::proc::unregister(pid);
                            code
                        }
                    };
                }
                Val::Num(r)
            }
            "fflush" => {
                let _ = self.flush_out_buf();
                for (_, o) in &mut self.outs {
                    if let OutStream::File(f) = o {
                        let _ = f.flush();
                    }
                }
                Val::Num(0.0)
            }
            "systime" => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as f64)
                    .unwrap_or(0.0);
                Val::Num(secs)
            }
            "strftime" => {
                let fmt_owned: String;
                let fmt: &str = match args.first() {
                    None => "%a %b %e %H:%M:%S %Z %Y",
                    Some(Expr::Str(lit)) => lit.as_str(),
                    Some(_) => {
                        fmt_owned = s!(0);
                        &fmt_owned
                    }
                };
                let ts = if args.len() >= 2 {
                    let v = n!(1);
                    if v.is_finite() { v.trunc() as i64 } else { 0 }
                } else {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0)
                };
                let utc = args.len() >= 3 && n!(2) != 0.0;
                let s = if utc {
                    crate::applets::sys_ops::format_date(fmt, ts, 0, 0, "UTC")
                } else {
                    let tz = self.awk_tz();
                    let (off, tz_name, _) = crate::applets::sys_ops::resolve_tz_at(tz.as_deref(), false, ts);
                    crate::applets::sys_ops::format_date(fmt, ts, 0, off, &tz_name)
                };
                val_str(s)
            }
            "mktime" => {
                let spec = s!(0);
                let utc = args.len() >= 2 && n!(1) != 0.0;
                let tz = self.awk_tz();
                Val::Num(awk_mktime(&spec, utc, tz.as_deref()))
            }
            "and" | "or" | "xor" => {
                if args.len() < 2 {
                    return Err(Ctl::Err(format!("{}: called with less than two arguments", name)));
                }
                let mut acc = 0u64;
                for (k, arg) in args.iter().enumerate() {
                    let v = self.eval_num(arg)?;
                    if !v.is_finite() || v < 0.0 {
                        return Err(Ctl::Err(format!("{}: argument {} negative value is not allowed", name, k + 1)));
                    }
                    let u = v.trunc() as u64;
                    if k == 0 {
                        acc = u;
                    } else {
                        match name {
                            "and" => acc &= u,
                            "or" => acc |= u,
                            _ => acc ^= u,
                        }
                    }
                }
                Val::Num(acc as f64)
            }
            "compl" => {
                let v = n!(0);
                if !v.is_finite() || v < 0.0 {
                    return Err(Ctl::Err("compl: negative value is not allowed".into()));
                }
                let u = v.trunc() as u64;
                Val::Num(((!u) & ((1u64 << 53) - 1)) as f64)
            }
            "lshift" | "rshift" => {
                if args.len() < 2 {
                    return Err(Ctl::Err(format!("{}: called with less than two arguments", name)));
                }
                let v = n!(0);
                let c = n!(1);
                if !v.is_finite() || v < 0.0 || !c.is_finite() || c < 0.0 {
                    return Err(Ctl::Err(format!("{}: negative value is not allowed", name)));
                }
                let u = v.trunc() as u64;
                let sh = c.trunc() as u64;
                let res = if sh >= 64 {
                    0
                } else if name == "lshift" {
                    u.wrapping_shl(sh as u32)
                } else {
                    u.wrapping_shr(sh as u32)
                };
                Val::Num(res as f64)
            }
            _ => return Err(Ctl::Err(format!("unknown function {}", name))),
        })
    }

    fn awk_tz(&self) -> Option<String> {
        if let Some(Cell::Array(env_arr)) = self.globals.get("ENVIRON") {
            if let Some(v) = env_arr.borrow().get_val("TZ") {
                return Some(str_of(&v, "%.6g"));
            }
        }
        std::env::var("TZ").ok()
    }

    fn shell_cmd(&self, cmd: &str) -> std::io::Result<std::process::Command> {
        let exe = std::env::current_exe()?;
        let mut c = crate::proc::inherited_command(exe);
        c.arg("-c").arg(cmd).current_dir(&self.cwd);
        crate::umask::apply_to_command(&mut c);
        if let Some(ref ev) = self.env_override {
            c.env_clear();
            for (k, v) in ev {
                c.env(k, v);
            }
        } else if !crate::shell::INHERITED_ENCODED.load(std::sync::atomic::Ordering::Relaxed) {
            c.env_clear();
            for (k, v) in std::env::vars_os() {
                c.env(k, crate::shell::encode_os_str(&v, false));
            }
        }
        c.env_remove("FLASH_SH_APPLET");
        c.env("FLASH_SH_ENCODED", "1");
        Ok(c)
    }

    fn getline(&mut self, var: Option<&Expr>, src: Option<&Expr>, is_cmd: bool) -> EResult<Val> {
        match src {
            None => {
                // from the main input
                match self.read_main_record()? {
                    Some(rec) => {
                        self.bump_nr();
                        match var {
                            Some(v) => {
                                self.assign(v, strnum(&rec))?;
                            }
                            None => self.set_record(rec),
                        }
                        Ok(Val::Num(1.0))
                    }
                    None => Ok(Val::Num(0.0)),
                }
            }
            Some(e) => {
                let key_owned: String;
                let key: &str = match e {
                    Expr::Str(lit) => lit.as_str(),
                    _ => {
                        let cf = self.convfmt();
                        let v = self.eval(e)?;
                        key_owned = str_of(&v, &cf);
                        &key_owned
                    }
                };
                if key.is_empty() {
                    let op_s = if is_cmd { "|" } else { "<" };
                    return Err(Ctl::Err(format!("fatal: expression for `{}' redirection has null string value", op_s)));
                }
                let idx = match self.ins.iter().position(|(n, _)| n == key) {
                    Some(pos) => pos,
                    None => {
                        let strm = if is_cmd {
                            let _ = self.flush_out_buf();
                            match self.shell_cmd(key).and_then(|mut c| crate::shell::spawn_piped(&mut c, self.io, 1)) {
                                Ok((c, f)) => InStream::Cmd(c, AwkInput::new(f, 64 * 1024)),
                                Err(e) => {
                                    self.globals.insert("ERRNO".into(), Cell::Scalar(val_str(crate::shell::io_err_text(&e))));
                                    return Ok(Val::Num(-1.0));
                                }
                            }
                        } else if let Some(fd_num) = if key == "-" { Some(0) } else { awk_dev_fd(key) } {
                            if let Some(f) = self.io.get_fd(fd_num) {
                                let f = f.try_clone().map_err(|e| Ctl::Err(e.to_string()))?;
                                InStream::File(AwkInput::new(f, 64 * 1024))
                            } else if cfg!(windows) || fd_num <= 2 {
                                self.globals.insert("ERRNO".into(), Cell::Scalar(val_str_ref("Bad file descriptor")));
                                return Ok(Val::Num(-1.0));
                            } else {
                                match std::fs::File::open(crate::path::resolve(&self.cwd, key)) {
                                    Ok(f) => InStream::File(AwkInput::new(f, 64 * 1024)),
                                    Err(e) => {
                                        self.globals.insert("ERRNO".into(), Cell::Scalar(val_str(crate::shell::io_err_text(&e))));
                                        return Ok(Val::Num(-1.0));
                                    }
                                }
                            }
                        } else {
                            match std::fs::File::open(crate::path::resolve(&self.cwd, key)) {
                                Ok(f) => InStream::File(AwkInput::new(f, 64 * 1024)),
                                Err(e) => {
                                    self.globals.insert("ERRNO".into(), Cell::Scalar(val_str(crate::shell::io_err_text(&e))));
                                    return Ok(Val::Num(-1.0));
                                }
                            }
                        };
                        self.ins.push((key.to_string(), strm));
                        self.ins.len() - 1
                    }
                };
                // Fast path: single-byte RS (e.g. `\n`) or paragraph mode (`RS == ""`) with no pending regex-RS buffer.
                let rs_fast = match &self.globals.vals[self.sp.rs] {
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => Some(Some(s.as_bytes()[0])),
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.is_empty() => Some(None),
                    _ => None,
                };
                if let Some(rs_mode) = rs_fast {
                    let has_pending = match &self.ins[idx].1 {
                        InStream::File(inp) | InStream::Cmd(_, inp) => inp.pos < inp.pending.len(),
                    };
                    if !has_pending {
                        let mut rec_buf = std::mem::take(&mut self.rec_buf);
                        let (got_ok, para_rt_nls, got_delim) = match rs_mode {
                            Some(d) => {
                                let mut gd = false;
                                let mut found_in_buf: Option<usize> = None;
                                {
                                    let inp = match &mut self.ins[idx].1 {
                                        InStream::File(inp) | InStream::Cmd(_, inp) => inp,
                                    };
                                    match inp.rd.fill_buf() {
                                        Ok([]) | Err(_) => {
                                            self.rec_buf = rec_buf;
                                            return Ok(Val::Num(0.0));
                                        }
                                        Ok(avail) => {
                                            if let Some(rel) = memchr::memchr(d, avail) {
                                                found_in_buf = Some(rel);
                                                gd = true;
                                            }
                                        }
                                    }
                                }
                                rec_buf.clear();
                                if let Some(rel) = found_in_buf {
                                    let inp = match &mut self.ins[idx].1 {
                                        InStream::File(inp) | InStream::Cmd(_, inp) => inp,
                                    };
                                    let avail = inp.rd.fill_buf().unwrap();
                                    rec_buf.extend_from_slice(&avail[..rel]);
                                    inp.rd.consume(rel + 1);
                                } else {
                                    let inp = match &mut self.ins[idx].1 {
                                        InStream::File(inp) | InStream::Cmd(_, inp) => inp,
                                    };
                                    match inp.rd.read_until(d, &mut rec_buf) {
                                        Ok(0) | Err(_) => {
                                            self.rec_buf = rec_buf;
                                            return Ok(Val::Num(0.0));
                                        }
                                        Ok(_) => {}
                                    }
                                    gd = rec_buf.last() == Some(&d);
                                    if gd {
                                        rec_buf.pop();
                                    }
                                }
                                (true, None, gd)
                            }
                            None => {
                                let inp = match &mut self.ins[idx].1 {
                                    InStream::File(inp) | InStream::Cmd(_, inp) => inp,
                                };
                                match read_para_into_buf(&mut inp.rd, &mut rec_buf) {
                                    Some(nls) => (true, Some(nls), false),
                                    None => (false, None, false),
                                }
                            }
                        };
                        if !got_ok {
                            self.rec_buf = rec_buf;
                            return Ok(Val::Num(0.0));
                        }
                        if let Some(nls) = para_rt_nls {
                            self.set_rt_newlines(nls);
                        } else if let Some(d) = rs_mode {
                            let rt_matches = match &self.globals.vals[self.sp.rt] {
                                Cell::Scalar(Val::Str(r)) => {
                                    if got_delim { r.as_bytes() == [d] } else { r.is_empty() }
                                }
                                _ => false,
                            };
                            if !rt_matches {
                                let rt = if got_delim {
                                    self.sget_slot(self.sp.rs)
                                } else {
                                    Rc::new(String::new())
                                };
                                self.globals.vals[self.sp.rt] = Cell::Scalar(Val::Str(rt));
                            }
                        }
                        let assign_res: EResult<()> = (|| {
                            let text_cow = crate::shell::encode_raw_cow(&rec_buf);
                            let text: &str = &text_cow;
                            match var {
                                Some(Expr::Var(vn, vslot)) if !special_scalar(vn) => {
                                    let raw = self.resolve_slot(vn, vslot);
                                    let cell = self.cell_at_mut(raw);
                                    if let Cell::Scalar(v) = cell {
                                        update_val_strnum(v, text);
                                    } else {
                                        *cell = Cell::Scalar(strnum(text));
                                    }
                                }
                                Some(v) => {
                                    self.assign(v, strnum(text))?;
                                }
                                None => {
                                    if self.fields.is_empty() {
                                        self.fields.push(text.to_string());
                                    } else {
                                        self.fields[0].clear();
                                        self.fields[0].push_str(text);
                                    }
                                    self.invalidate_fields();
                                    self.record_valid = true;
                                }
                            }
                            Ok(())
                        })();
                        self.rec_buf = rec_buf;
                        assign_res?;
                        return Ok(Val::Num(1.0));
                    }
                }
                let rs = self.sget_slot(self.sp.rs);
                let rs_re = if rs.len() > 1 {
                    let ic = self.icase();
                    self.get_cached_rs(&rs, ic)
                } else {
                    None
                };
                let inp = match &mut self.ins[idx].1 {
                    InStream::File(r) | InStream::Cmd(_, r) => r,
                };
                match read_record_stream(inp, &rs, rs_re.as_deref()) {
                    Some((rec, rt)) => {
                        self.globals.vals[self.sp.rt] = Cell::Scalar(val_str(rt));
                        match var {
                            Some(v) => {
                                self.assign(v, strnum(&rec))?;
                            }
                            None => {
                                self.set_record(rec);
                            }
                        }
                        Ok(Val::Num(1.0))
                    }
                    None => Ok(Val::Num(0.0)),
                }
            }
        }
    }

    fn bump_nr(&mut self) {
        self.bump_slot(self.sp.nr);
        self.bump_slot(self.sp.fnr);
    }

    fn bump_nr_by(&mut self, delta: u64) {
        if delta == 0 {
            return;
        }
        let d = delta as f64;
        self.bump_slot_by(self.sp.nr, d);
        self.bump_slot_by(self.sp.fnr, d);
    }

    fn bump_slot(&mut self, i: usize) {
        let c = &mut self.globals.vals[i];
        let n = match c {
            Cell::Scalar(v) => num_of(v),
            Cell::Untyped | Cell::Array(_) => 0.0,
        };
        *c = Cell::Scalar(Val::Num(n + 1.0));
    }

    fn bump_slot_by(&mut self, i: usize, d: f64) {
        let c = &mut self.globals.vals[i];
        let n = match c {
            Cell::Scalar(v) => num_of(v),
            Cell::Untyped | Cell::Array(_) => 0.0,
        };
        *c = Cell::Scalar(Val::Num(n + d));
    }

    // ---------------------------------------------------------------- statements

    fn exec(&mut self, s: &Stmt) -> EResult<()> {
        match s {
            Stmt::Expr(e) => {
                match e {
                    Expr::Assign("=", lv, rhs) => {
                        if matches!(&**rhs, Expr::Concat(..)) {
                            if self.try_self_concat(lv, rhs, false)?.is_some() {
                                return Ok(());
                            }
                        }
                        if let (Expr::Var(vn, vslot), Expr::Builtin(fname, bargs)) = (&**lv, &**rhs) {
                            if fname == "sprintf" && !bargs.is_empty() && !special_scalar(vn) {
                                if let Expr::Str(fmt_lit) = &bargs[0] {
                                    let pure = bargs[1..].iter().all(|a| expr_is_pure_leaf(a) || !expr_can_mutate(a, self.prog));
                                    if pure {
                                        let mut buf = std::mem::take(&mut self.fmt_buf);
                                        buf.clear();
                                        let ok = self.try_printf_simple(fmt_lit, &bargs[1..], &mut buf);
                                        match ok {
                                            Ok(true) => {
                                                let raw = self.resolve_slot(vn, vslot);
                                                let cell = self.cell_at_mut(raw);
                                                if let Cell::Scalar(v) = cell {
                                                    update_val_str(v, &buf);
                                                } else {
                                                    *cell = Cell::Scalar(val_str_ref(&buf));
                                                }
                                                buf.clear();
                                                self.fmt_buf = buf;
                                                return Ok(());
                                            }
                                            Ok(false) => {
                                                buf.clear();
                                                self.fmt_buf = buf;
                                            }
                                            Err(err) => {
                                                buf.clear();
                                                self.fmt_buf = buf;
                                                return Err(err);
                                            }
                                        }
                                    }
                                }
                            }
                            if fname == "gensub" && bargs.len() >= 3 && !special_scalar(vn) {
                                let re = self.re_of(&bargs[0])?;
                                let repl_owned: String;
                                let repl: &str = match &bargs[1] {
                                    Expr::Str(lit) => lit.as_str(),
                                    e => {
                                        repl_owned = self.with_expr_str(e, |s| s.to_string())?;
                                        &repl_owned
                                    }
                                };
                                let (global, nth) = match &bargs[2] {
                                    Expr::Num(n) => {
                                        let ni = n.trunc() as i64;
                                        (false, if ni < 1 { 1 } else { ni as usize })
                                    }
                                    Expr::Str(s) if s.starts_with('g') || s.starts_with('G') => (true, 1usize),
                                    e => {
                                        let hv = self.eval(e)?;
                                        let cf = self.convfmt();
                                        let hs = str_of(&hv, &cf);
                                        if hs.starts_with('g') || hs.starts_with('G') {
                                            (true, 1usize)
                                        } else {
                                            let ni = num_of(&hv).trunc() as i64;
                                            (false, if ni < 1 { 1 } else { ni as usize })
                                        }
                                    }
                                };
                                let is_field0 = match bargs.get(3) {
                                    None => true,
                                    Some(Expr::Field(fe)) => matches!(&**fe, Expr::Num(k) if *k == 0.0),
                                    _ => false,
                                };
                                let mut buf = std::mem::take(&mut self.fmt_buf);
                                buf.clear();
                                let res: EResult<()> = if is_field0 {
                                    self.ensure_record();
                                    gensub_exec_into(&re, &self.fields[0], repl, global, nth, &mut buf);
                                    Ok(())
                                } else {
                                    self.with_expr_str(bargs.get(3).unwrap(), |src| {
                                        gensub_exec_into(&re, src, repl, global, nth, &mut buf);
                                    })
                                };
                                if res.is_ok() {
                                    let raw = self.resolve_slot(vn, vslot);
                                    let cell = self.cell_at_mut(raw);
                                    if let Cell::Scalar(v) = cell {
                                        update_val_str(v, &buf);
                                    } else {
                                        *cell = Cell::Scalar(val_str_ref(&buf));
                                    }
                                }
                                buf.clear();
                                self.fmt_buf = buf;
                                return res;
                            }
                        }
                        if let (Expr::Index(n, idx, slot), Expr::Field(vf)) = (&**lv, &**rhs) {
                            if let ([Expr::Field(kf)], Expr::Num(vfi)) = (idx.as_slice(), &**vf) {
                                if let Expr::Num(kfi) = **kf {
                                    if kfi >= 0.0 && *vfi >= 0.0 {
                                        let a = self.get_array_at(n, slot)?;
                                        let v = self.get_field(*vfi as usize);
                                        let k = self.field_str(kfi as usize);
                                        a.borrow_mut().set_str(k, v);
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        // Fast paths for `a[i] = rhs` (dense int key) and `a["k" expr] = rhs` (borrowed concat key).
                        if let Expr::Index(n, idx, slot) = &**lv {
                            if let [ke] = idx.as_slice() {
                                if let Some(di) = self.peek_dense_idx(ke) {
                                    let val = self.eval(rhs)?;
                                    let a = self.get_array_at(n, slot)?;
                                    a.borrow_mut().set_int(di, val);
                                    return Ok(());
                                }
                                if let Expr::Concat(ca, cb) = ke {
                                    if let Expr::Str(lit) = &**ca {
                                        let mut key_buf = std::mem::take(&mut self.sub_buf);
                                        key_buf.clear();
                                        key_buf.push_str(lit);
                                        let eval_res: EResult<Val> = (|| {
                                            let kb = self.eval(cb)?;
                                            match &kb {
                                                Val::Str(ys) | Val::StrNum(ys, _) => key_buf.push_str(ys),
                                                Val::Uninit => {}
                                                Val::Num(num) => {
                                                    let cf = self.convfmt();
                                                    push_num_fast(&mut key_buf, *num, &cf);
                                                }
                                            }
                                            self.eval(rhs)
                                        })();
                                        match eval_res {
                                            Ok(val) => {
                                                let a = self.get_array_at(n, slot);
                                                match a {
                                                    Ok(arr) => {
                                                        arr.borrow_mut().set_str(&key_buf, val);
                                                        self.sub_buf = key_buf;
                                                        return Ok(());
                                                    }
                                                    Err(e) => {
                                                        self.sub_buf = key_buf;
                                                        return Err(e);
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                self.sub_buf = key_buf;
                                                return Err(e);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Expr::Incr(_, d, lv) => {
                        if let Expr::Var(n, slot) = &**lv {
                            if n != "NF" {
                                let raw = self.resolve_slot(n, slot);
                                if matches!(self.cell_at(raw), Cell::Array(_)) {
                                    return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                                }
                                self.on_special_raw_write(raw);
                                let old = cell_num(self.cell_at(raw));
                                *self.cell_at_mut(raw) = Cell::Scalar(Val::Num(old + *d as f64));
                                return Ok(());
                            }
                        }
                        if let Expr::Index(n, idx, slot) = &**lv {
                            if let [Expr::Field(fe)] = idx.as_slice() {
                                if let Expr::Num(kf) = **fe {
                                    if kf >= 0.0 {
                                        self.add_num_array_field(n, slot, kf as usize, *d as f64)?;
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                    Expr::Assign(op, lv, rhs) if *op != "=" => {
                        if let Expr::Var(n, slot) = &**lv {
                            if n != "NF" {
                                let r = self.eval_num(rhs)?;
                                let raw = self.resolve_slot(n, slot);
                                if matches!(self.cell_at(raw), Cell::Array(_)) {
                                    return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                                }
                                self.on_special_raw_write(raw);
                                let old = cell_num(self.cell_at(raw));
                                let nv = arith(&op[..1], old, r)?;
                                *self.cell_at_mut(raw) = Cell::Scalar(Val::Num(nv));
                                return Ok(());
                            }
                        }
                        if let Expr::Index(n, idx, slot) = &**lv {
                            if let [ke] = idx.as_slice() {
                                if !expr_can_mutate(rhs, self.prog) {
                                    if let Expr::Field(fe) = ke {
                                        if let Expr::Num(kf) = **fe {
                                            if kf >= 0.0 {
                                                let r = self.eval_num(rhs)?;
                                                if *op == "+=" {
                                                    self.add_num_array_field(n, slot, kf as usize, r)?;
                                                    return Ok(());
                                                }
                                                if *op == "-=" {
                                                    self.add_num_array_field(n, slot, kf as usize, -r)?;
                                                    return Ok(());
                                                }
                                                let a = self.get_array_at(n, slot)?;
                                                let k = self.field_str(kf as usize);
                                                let mut m = a.borrow_mut();
                                                m.update_num(k, &op[..1], r)?;
                                                return Ok(());
                                            }
                                        }
                                    } else if let Some(di) = self.peek_dense_idx(ke) {
                                        let r = self.eval_num(rhs)?;
                                        let a = self.get_array_at(n, slot)?;
                                        a.borrow_mut().update_num_int(di, &op[..1], r)?;
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                self.eval(e)?;
            }
            Stmt::Print(args, dest) => {
                self.exec_print(args, dest.as_ref())?;
            }
            Stmt::Printf(args, dest) => {
                if args.is_empty() {
                    return Err(Ctl::Err("printf: no format".into()));
                }
                let mut buf = std::mem::take(&mut self.fmt_buf);
                buf.clear();
                let res: EResult<()> = (|| {
                    if let Expr::Str(fmt_lit) = &args[0] {
                        if !args[1..].iter().any(|a| expr_can_mutate(a, self.prog))
                            && self.try_printf_simple(fmt_lit, &args[1..], &mut buf)?
                        {
                            if dest.is_none() {
                                if let Some(w) = self.out.as_mut() {
                                    if write_awk_str(w, &buf).is_err() {
                                        self.broken = true;
                                        return Err(Ctl::Exit(141));
                                    }
                                }
                                return Ok(());
                            }
                            return self.emit(dest.as_ref(), &buf, "");
                        }
                    }
                    let cf = self.convfmt();
                    let fv;
                    let mut ftmp = String::new();
                    let f: &str = match &args[0] {
                        Expr::Str(lit) => lit.as_str(),
                        e => {
                            fv = self.eval(e)?;
                            val_as_str(&fv, &cf, &mut ftmp)
                        }
                    };
                    let mut vals = std::mem::take(&mut self.fmt_args);
                    vals.clear();
                    for a in &args[1..] {
                        match self.eval(a) {
                            Ok(v) => vals.push(v),
                            Err(err) => {
                                vals.clear();
                                self.fmt_args = vals;
                                return Err(err);
                            }
                        }
                    }
                    let s_res = sprintf_into(f, &vals, &mut buf);
                    vals.clear();
                    self.fmt_args = vals;
                    s_res.map_err(Ctl::Err)?;
                    self.emit(dest.as_ref(), &buf, "")
                })();
                self.fmt_buf = buf;
                res?;
            }
            Stmt::If(c, a, b) => {
                if self.eval_cond(c)? {
                    self.exec(a)?;
                } else if let Some(b) = b {
                    self.exec(b)?;
                }
            }
            Stmt::While(c, b) => loop {
                if !self.eval_cond(c)? {
                    break;
                }
                match self.exec(b) {
                    Err(Ctl::Break) => break,
                    Err(Ctl::Continue) => continue,
                    r => r?,
                }
            },
            Stmt::Do(b, c) => loop {
                match self.exec(b) {
                    Err(Ctl::Break) => break,
                    Err(Ctl::Continue) => {}
                    r => r?,
                }
                if !self.eval_cond(c)? {
                    break;
                }
            },
            Stmt::For(init, cond, step, body) => {
                if let Some(i) = init {
                    self.exec(i)?;
                }
                loop {
                    if let Some(c) = cond {
                        if !self.eval_cond(c)? {
                            break;
                        }
                    }
                    match self.exec(body) {
                        Err(Ctl::Break) => break,
                        Err(Ctl::Continue) => {}
                        r => r?,
                    }
                    if let Some(s) = step {
                        self.exec(s)?;
                    }
                }
            }
            Stmt::ForIn(var, arr, body) => {
                let a = self.get_array(arr)?;
                let sorted_in: Option<String> = match &self.globals.vals[self.sp.procinfo] {
                    Cell::Array(pi) => {
                        let bm = pi.borrow();
                        if bm.len() == 0 {
                            None
                        } else {
                            bm.get_val("sorted_in").and_then(|v| {
                                let cf = self.convfmt();
                                let s = str_of(&v, &cf);
                                if s.is_empty() || s == "@unsorted" {
                                    None
                                } else {
                                    Some(s)
                                }
                            })
                        }
                    }
                    _ => None,
                };
                let keys: Vec<(Rc<str>, usize)> = if a.borrow().len() == 0 {
                    Vec::new()
                } else if let Some(how) = sorted_in {
                    match how.as_str() {
                        "@ind_str_asc" => {
                            let mut ks = a.borrow().keys_with_idx();
                            ks.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                            ks
                        }
                        "@ind_str_desc" => {
                            let mut ks = a.borrow().keys_with_idx();
                            ks.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                            ks
                        }
                        "@ind_num_asc" | "@ind_num_desc" => {
                            let desc = how == "@ind_num_desc";
                            let mut ks: Vec<(f64, Rc<str>, usize)> = a
                                .borrow()
                                .keys_with_idx()
                                .into_iter()
                                .map(|(k, idx)| (str_to_num(&k), k, idx))
                                .collect();
                            ks.sort_unstable_by(|a, b| {
                                let ord = a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1));
                                if desc { ord.reverse() } else { ord }
                            });
                            ks.into_iter().map(|(_, k, idx)| (k, idx)).collect()
                        }
                        "@val_type_asc"
                        | "@val_type_desc"
                        | "@val_str_asc"
                        | "@val_str_desc"
                        | "@val_num_asc"
                        | "@val_num_desc" => {
                            let cf = self.convfmt();
                            let mut items = a.borrow().to_entries_with_idx();
                            sort_awk_entries_with_idx(&mut items, &how, &cf);
                            items.into_iter().map(|(k, _, idx)| (k, idx)).collect()
                        }
                        _ => {
                            let Some(&fi) = self.prog.func_idx.get(how.as_str()) else {
                                return Err(Ctl::Err(format!("fatal: sort comparison function `{}' is not defined", how)));
                            };
                            let items = a.borrow().to_entries_with_idx();
                            let items = self.sort_entries_by_user_fn(fi, items, |e| (e.0.as_ref(), &e.1))?;
                            items.into_iter().map(|(k, _, idx)| (k, idx)).collect()
                        }
                    }
                } else {
                    a.borrow().keys_with_idx()
                };
                let start_del_gen = a.borrow().del_gen;
                let arr_ptr = Rc::as_ptr(&a) as usize;
                let is_special = special_scalar(var);
                let var_raw: Option<u32> = if !is_special {
                    if let Some(fr) = self.frames.last() {
                        if let Some(pi) = fr.func.param_index(var) {
                            Some(LOCAL_BIT | (pi as u32))
                        } else {
                            Some(self.globals.slot_of(var) as u32)
                        }
                    } else {
                        Some(self.globals.slot_of(var) as u32)
                    }
                } else {
                    None
                };
                let depth = self.frames.len();
                let prev_hint = self.forin_hint;
                let mut res: EResult<()> = Ok(());
                for (k, idx) in keys {
                    if a.borrow().del_gen != start_del_gen && !a.borrow().contains_key(k.as_ref()) {
                        continue;
                    }
                    if let Some(raw) = var_raw {
                        let c = self.cell_at_mut(raw);
                        if let Cell::Scalar(v) = c {
                            update_val_strnum(v, &k);
                        } else {
                            *c = Cell::Scalar(strnum(&k));
                        }
                        self.forin_hint = if idx != usize::MAX {
                            Some((raw, depth, arr_ptr, idx))
                        } else {
                            None
                        };
                    } else {
                        self.set_var(var, strnum(&k));
                        self.forin_hint = None;
                    }
                    match self.exec(body) {
                        Err(Ctl::Break) => break,
                        Err(Ctl::Continue) => {}
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                        Ok(()) => {}
                    }
                }
                self.forin_hint = prev_hint;
                res?;
            }
            Stmt::Switch(scrut, arms) => {
                let sv = self.eval(scrut)?;
                let numeric = |v: &Val| matches!(v, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
                let mut match_idx: Option<usize> = None;
                let mut default_idx: Option<usize> = None;
                let ic = self.icase();
                let cf = self.convfmt();
                let sv_str = str_of(&sv, &cf);
                for (ai, (label, _)) in arms.iter().enumerate() {
                    match label {
                        None => {
                            if default_idx.is_none() {
                                default_idx = Some(ai);
                            }
                        }
                        Some(SwitchCase::Num(cn)) => {
                            let hit = if numeric(&sv) {
                                num_of(&sv) == *cn
                            } else {
                                let cs = fmt_num(*cn, &cf);
                                if ic { cmp_str_icase(&sv_str, &cs) == std::cmp::Ordering::Equal } else { sv_str == cs }
                            };
                            if hit {
                                match_idx = Some(ai);
                                break;
                            }
                        }
                        Some(SwitchCase::Str(cs)) => {
                            let hit = if ic {
                                cmp_str_icase(&sv_str, cs) == std::cmp::Ordering::Equal
                            } else {
                                sv_str == *cs
                            };
                            if hit {
                                match_idx = Some(ai);
                                break;
                            }
                        }
                        Some(SwitchCase::Ere(ei)) => {
                            let re = self.reg_at(*ei)?;
                            if re.is_match(&sv_str) {
                                match_idx = Some(ai);
                                break;
                            }
                        }
                    }
                }
                if let Some(start_arm) = match_idx.or(default_idx) {
                    'sw: for (_, body) in &arms[start_arm..] {
                        for st in body {
                            match self.exec(st) {
                                Ok(()) => {}
                                Err(Ctl::Break) => break 'sw,
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
            }
            Stmt::Block(v) => {
                for s in v {
                    self.exec(s)?;
                }
            }
            Stmt::Next => return Err(Ctl::Next),
            Stmt::NextFile => return Err(Ctl::NextFile),
            Stmt::Exit(e) => {
                let code = match e {
                    Some(e) => num_of(&self.eval(e)?) as i32,
                    None => self.exiting.unwrap_or(0),
                };
                return Err(Ctl::Exit(code));
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Val::Uninit,
                };
                return Err(Ctl::Return(v));
            }
            Stmt::Break => return Err(Ctl::Break),
            Stmt::Continue => return Err(Ctl::Continue),
            Stmt::Delete(n, idx) => {
                let a = self.get_array(n)?;
                match idx {
                    None => *a.borrow_mut() = OrdMap::default(),
                    Some(idx) => {
                        let mut key_buf = std::mem::take(&mut self.sub_buf);
                        let r = self.fill_subscript(idx, &mut key_buf);
                        if let Err(e) = r {
                            self.sub_buf = key_buf;
                            return Err(e);
                        }
                        a.borrow_mut().remove(&key_buf);
                        self.sub_buf = key_buf;
                    }
                }
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn exec_print(&mut self, args: &[Expr], dest: Option<&(&'static str, Expr)>) -> EResult<()> {
        let is_field0 = args.is_empty()
            || matches!(args, [Expr::Field(fe)] if matches!(**fe, Expr::Num(k) if k == 0.0));
        if is_field0 {
            self.ensure_record();
            let ors = self.sget_slot(self.sp.ors);
            match dest {
                None => {
                    if let Some(w) = self.out.as_mut() {
                        if write_awk_str(w, &self.fields[0]).is_err() || write_awk_str(w, &ors).is_err() {
                            self.broken = true;
                            return Err(Ctl::Exit(141));
                        }
                    }
                }
                Some((op, e)) => {
                    let key_owned: String;
                    let key: &str = match e {
                        Expr::Str(lit) => lit.as_str(),
                        _ => {
                            let cf = self.convfmt();
                            let v = self.eval(e)?;
                            key_owned = str_of(&v, &cf);
                            &key_owned
                        }
                    };
                    if key.is_empty() {
                        return Err(Ctl::Err(format!("fatal: expression for `{}' redirection has null string value", op)));
                    }
                    match self.resolve_out_target(*op, key)? {
                        OutTarget::Stdout => {
                            if let Some(w) = self.out.as_mut() {
                                if write_awk_str(w, &self.fields[0]).is_err() || write_awk_str(w, &ors).is_err() {
                                    self.broken = true;
                                    return Err(Ctl::Exit(141));
                                }
                            }
                        }
                        OutTarget::Stderr => {
                            let _ = self.flush_out_buf();
                            if let Some(ref f) = self.io.fds[2] {
                                let mut w = &**f;
                                let _ = write_awk_str(&mut w, &self.fields[0]);
                                let _ = write_awk_str(&mut w, &ors);
                            }
                        }
                        OutTarget::Stream(idx) => {
                            let line = &self.fields[0];
                            match &mut self.outs[idx].1 {
                                OutStream::File(f) => {
                                    let _ = write_awk_str(f, line);
                                    let _ = write_awk_str(f, &ors);
                                }
                                OutStream::Cmd(_, writer) => {
                                    let _ = write_awk_str(writer, line);
                                    let _ = write_awk_str(writer, &ors);
                                }
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        let pure_args = !args.iter().any(|a| expr_can_mutate(a, self.prog));
        let mut buf = std::mem::take(&mut self.fmt_buf);
        buf.clear();
        let res: EResult<()> = (|| {
            if pure_args {
                let mut multi_field_done = false;
                if !self.fields_valid && self.field_mode == 0 {
                    fn check_print_atoms(e: &Expr, max_k: &mut usize) -> bool {
                        match e {
                            Expr::Str(_) => true,
                            Expr::Field(fe) => {
                                if let Expr::Num(kf) = **fe {
                                    let ki = kf as usize;
                                    if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
                                        if ki > *max_k {
                                            *max_k = ki;
                                        }
                                        return true;
                                    }
                                }
                                false
                            }
                            Expr::Builtin(bname, bargs) => match bname.as_str() {
                                "substr" if matches!(bargs.len(), 2 | 3) => {
                                    check_print_atoms(&bargs[0], max_k)
                                        && matches!(&bargs[0], Expr::Field(_) | Expr::Str(_))
                                        && matches!(bargs[1], Expr::Num(_))
                                        && bargs.get(2).is_none_or(|e| matches!(e, Expr::Num(_)))
                                }
                                "tolower" | "toupper" | "length" if bargs.len() == 1 => {
                                    matches!(&bargs[0], Expr::Field(_)) && check_print_atoms(&bargs[0], max_k)
                                }
                                _ => false,
                            },
                            Expr::Concat(a, b) => {
                                check_print_atoms(a, max_k) && check_print_atoms(b, max_k)
                            }
                            _ => false,
                        }
                    }
                    fn emit_print_atoms(
                        e: &Expr,
                        rec: &str,
                        spans: &[(usize, usize); 16],
                        count: usize,
                        buf: &mut String,
                    ) {
                        match e {
                            Expr::Str(s) => buf.push_str(s.as_str()),
                            Expr::Field(fe) => {
                                if let Expr::Num(kf) = **fe {
                                    let fi = kf as usize - 1;
                                    if fi < count {
                                        let (s, e) = spans[fi];
                                        buf.push_str(&rec[s..e]);
                                    }
                                }
                            }
                            Expr::Builtin(bname, bargs) => {
                                let src_s: &str = match &bargs[0] {
                                    Expr::Str(lit) => lit.as_str(),
                                    Expr::Field(fe) => {
                                        if let Expr::Num(kf) = **fe {
                                            let fi = kf as usize - 1;
                                            if fi < count {
                                                let (s, e) = spans[fi];
                                                &rec[s..e]
                                            } else {
                                                ""
                                            }
                                        } else {
                                            ""
                                        }
                                    }
                                    _ => "",
                                };
                                match bname.as_str() {
                                    "substr" => {
                                        let m = match bargs[1] { Expr::Num(v) => v, _ => 0.0 };
                                        let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                                        let len = match bargs.get(2) {
                                            Some(Expr::Num(l)) => {
                                                if !(*l >= 1.0) { return; }
                                                l.trunc()
                                            }
                                            _ => f64::INFINITY,
                                        };
                                        if src_s.is_ascii() {
                                            let n = src_s.len();
                                            if start <= n as f64 {
                                                let skip = start as usize - 1;
                                                let end = if len >= n as f64 { n } else { skip.saturating_add(len as usize).min(n) };
                                                buf.push_str(&src_s[skip..end]);
                                            }
                                        } else {
                                            let nchars = crate::shell::logical_char_count(src_s) as f64;
                                            if start <= nchars {
                                                let skip = start as usize - 1;
                                                let take = if len >= nchars { usize::MAX } else { len as usize };
                                                buf.push_str(&crate::shell::logical_char_slice(src_s, skip, take));
                                            }
                                        }
                                    }
                                    "tolower" | "toupper" => {
                                        let is_lower = bname == "tolower";
                                        if src_s.is_ascii() {
                                            let sb = src_s.as_bytes();
                                            let mut chunk = [0u8; 256];
                                            let mut off = 0usize;
                                            buf.reserve(sb.len());
                                            while off < sb.len() {
                                                let n = (sb.len() - off).min(256);
                                                if is_lower {
                                                    for k in 0..n { chunk[k] = sb[off + k].to_ascii_lowercase(); }
                                                } else {
                                                    for k in 0..n { chunk[k] = sb[off + k].to_ascii_uppercase(); }
                                                }
                                                buf.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
                                                off += n;
                                            }
                                        } else if is_lower {
                                            buf.push_str(&src_s.to_lowercase());
                                        } else {
                                            buf.push_str(&src_s.to_uppercase());
                                        }
                                    }
                                    "length" => {
                                        let n = if src_s.is_ascii() {
                                            src_s.len()
                                        } else {
                                            crate::shell::logical_char_count(src_s)
                                        };
                                        let mut nb = [0u8; 24];
                                        buf.push_str(fmt_u64_stack(n as u64, b'u', &mut nb));
                                    }
                                    _ => {}
                                }
                            }
                            Expr::Concat(a, b) => {
                                emit_print_atoms(a, rec, spans, count, buf);
                                emit_print_atoms(b, rec, spans, count, buf);
                            }
                            _ => {}
                        }
                    }
                    let mut max_k = 0usize;
                    let mut all_const_f = true;
                    for a in args {
                        if !check_print_atoms(a, &mut max_k) {
                            all_const_f = false;
                            break;
                        }
                    }
                    if all_const_f && max_k >= 1 {
                        let rs_nonempty = matches!(
                            &self.globals.vals[self.sp.rs],
                            Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if !s.is_empty()
                        );
                        let fs_sep = if rs_nonempty {
                            match &self.globals.vals[self.sp.fs] {
                                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => {
                                    let b = s.as_bytes()[0];
                                    if b != b' ' && b < 0x80 && !b"^$.[]|()*+?{\\".contains(&b) {
                                        Some(b)
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(fb) = fs_sep {
                            let rec = &self.fields[0];
                            let rb = rec.as_bytes();
                            let mut spans = [(0usize, 0usize); 16];
                            let mut count = 0usize;
                            if !rb.is_empty() {
                                let mut pos = 0usize;
                                while count < max_k {
                                    match memchr::memchr(fb, &rb[pos..]) {
                                        Some(rel) => {
                                            spans[count] = (pos, pos + rel);
                                            count += 1;
                                            pos += rel + 1;
                                        }
                                        None => {
                                            spans[count] = (pos, rb.len());
                                            count += 1;
                                            break;
                                        }
                                    }
                                }
                            }
                            let ofs_rc = if args.len() > 1 {
                                Some(self.sget_slot(self.sp.ofs))
                            } else {
                                None
                            };
                            let ofs_s = ofs_rc.as_deref().map_or("", String::as_str);
                            for (idx, a) in args.iter().enumerate() {
                                if idx > 0 {
                                    buf.push_str(ofs_s);
                                }
                                emit_print_atoms(a, &self.fields[0], &spans, count, &mut buf);
                            }
                            multi_field_done = true;
                        }
                    }
                }
                if !multi_field_done {
                    let ofmt = self.ofmt();
                    let ofs = if args.len() > 1 {
                        Some(self.sget_slot(self.sp.ofs))
                    } else {
                        None
                    };
                    let ofs_s = ofs.as_deref().map_or("", String::as_str);
                    for (idx, a) in args.iter().enumerate() {
                        if idx > 0 {
                            buf.push_str(ofs_s);
                        }
                        self.push_expr_text(a, &ofmt, &mut buf)?;
                    }
                }
            } else {
                let ofmt = self.ofmt();
                let mut parts = Vec::with_capacity(args.len());
                for a in args {
                    let v = self.eval(a)?;
                    parts.push(match v {
                        Val::Num(n) => fmt_num(n, &ofmt),
                        other => str_of(&other, &ofmt),
                    });
                }
                let ofs = self.sget_slot(self.sp.ofs);
                for (idx, p) in parts.iter().enumerate() {
                    if idx > 0 {
                        buf.push_str(&ofs);
                    }
                    buf.push_str(p);
                }
            }
            if dest.is_none() {
                if let Cell::Scalar(Val::Str(ors) | Val::StrNum(ors, _)) = &self.globals.vals[self.sp.ors] {
                    let ors_str: &str = ors.as_str();
                    if let Some(w) = self.out.as_mut() {
                        if write_awk_str(w, &buf).is_err() || write_awk_str(w, ors_str).is_err() {
                            self.broken = true;
                            return Err(Ctl::Exit(141));
                        }
                    }
                    return Ok(());
                }
            }
            let ors = self.sget_slot(self.sp.ors);
            self.emit(dest, &buf, &ors)
        })();
        self.fmt_buf = buf;
        res
    }

    #[inline]
    fn push_concat_text(&mut self, e: &Expr, cf: &str, out: &mut String) -> EResult<()> {
        if let Expr::Concat(a, b) = e {
            self.push_concat_text(a, cf, out)?;
            self.push_concat_text(b, cf, out)
        } else {
            self.push_expr_text(e, cf, out)
        }
    }

    #[inline]
    fn push_expr_text(&mut self, e: &Expr, num_fmt: &str, out: &mut String) -> EResult<()> {
        match e {
            Expr::Str(lit) => out.push_str(lit),
            Expr::Num(n) => out.push_str(&fmt_num(*n, num_fmt)),
            Expr::Concat(a, b) => {
                let cf = self.convfmt();
                self.push_concat_text(a, &cf, out)?;
                self.push_concat_text(b, &cf, out)?;
            }
            Expr::Field(fe) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        out.push_str(self.field_str(k as usize));
                        return Ok(());
                    }
                }
                let v = self.eval(e)?;
                let mut tmp = String::new();
                out.push_str(val_as_str(&v, num_fmt, &mut tmp));
            }
            Expr::Var(n, slot) if n != "NF" => {
                let raw = self.resolve_slot(n, slot);
                let c = self.cell_at_mut(raw);
                match c {
                    Cell::Untyped => {
                        *c = Cell::Scalar(Val::Uninit);
                    }
                    Cell::Scalar(Val::Uninit) => {}
                    Cell::Array(_) => {
                        return Err(Ctl::Err(format!("fatal: attempt to use array `{}' in a scalar context", n)));
                    }
                    Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) => out.push_str(s),
                    Cell::Scalar(Val::Num(x)) => {
                        let x = *x;
                        out.push_str(&fmt_num(x, num_fmt));
                    }
                }
            }
            Expr::Builtin(bname, bargs) => match bname.as_str() {
                "tolower" | "toupper" => {
                    if let Some(e0) = bargs.first() {
                        let is_lower = bname == "tolower";
                        self.with_expr_str(e0, |st| {
                            if st.is_ascii() {
                                let sb = st.as_bytes();
                                let mut chunk = [0u8; 256];
                                let mut off = 0usize;
                                out.reserve(sb.len());
                                while off < sb.len() {
                                    let n = (sb.len() - off).min(256);
                                    if is_lower {
                                        for k in 0..n {
                                            chunk[k] = sb[off + k].to_ascii_lowercase();
                                        }
                                    } else {
                                        for k in 0..n {
                                            chunk[k] = sb[off + k].to_ascii_uppercase();
                                        }
                                    }
                                    // ASCII bytes are always valid UTF-8.
                                    out.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
                                    off += n;
                                }
                            } else if is_lower {
                                out.push_str(&st.to_lowercase());
                            } else {
                                out.push_str(&st.to_uppercase());
                            }
                        })?;
                    }
                }
                "substr" => {
                    if let Some(e0) = bargs.first() {
                        let e0_owned = if expr_can_mutate(e0, self.prog) {
                            Some(self.with_expr_str(e0, |s| s.to_string())?)
                        } else {
                            None
                        };
                        let m = match bargs.get(1) { Some(e) => self.eval_num(e)?, None => 0.0 };
                        let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                        let len = if let Some(e2) = bargs.get(2) {
                            let l = self.eval_num(e2)?;
                            if !(l >= 1.0) {
                                return Ok(());
                            }
                            l.trunc()
                        } else {
                            f64::INFINITY
                        };
                        let mut push_sub = |st: &str| {
                            if st.is_ascii() {
                                let n = st.len();
                                if start <= n as f64 {
                                    let skip = start as usize - 1;
                                    let end = if len >= n as f64 { n } else { skip.saturating_add(len as usize).min(n) };
                                    out.push_str(&st[skip..end]);
                                }
                            } else {
                                let nchars = crate::shell::logical_char_count(st) as f64;
                                if start <= nchars {
                                    let skip = start as usize - 1;
                                    let take = if len >= nchars { usize::MAX } else { len as usize };
                                    out.push_str(&crate::shell::logical_char_slice(st, skip, take));
                                }
                            }
                        };
                        match e0_owned {
                            Some(ref st) => push_sub(st),
                            None => self.with_expr_str(e0, push_sub)?,
                        }
                    }
                }
                "gensub" if bargs.len() >= 3 => {
                    let re = self.re_of(&bargs[0])?;
                    let repl_owned;
                    let repl: &str = match &bargs[1] {
                        Expr::Str(lit) => lit.as_str(),
                        e => {
                            repl_owned = self.with_expr_str(e, |s| s.to_string())?;
                            &repl_owned
                        }
                    };
                    let (global, nth) = match &bargs[2] {
                        Expr::Num(n) => {
                            let ni = n.trunc() as i64;
                            (false, if ni < 1 { 1 } else { ni as usize })
                        }
                        Expr::Str(s) if s.starts_with('g') || s.starts_with('G') => (true, 1),
                        e => {
                            let hv = self.eval(e)?;
                            let cf = self.convfmt();
                            let hs = str_of(&hv, &cf);
                            if hs.starts_with('g') || hs.starts_with('G') {
                                (true, 1)
                            } else {
                                let ni = num_of(&hv).trunc() as i64;
                                (false, if ni < 1 { 1 } else { ni as usize })
                            }
                        }
                    };
                    if let Some(t) = bargs.get(3) {
                        self.with_expr_str(t, |src| gensub_exec_into(&re, src, repl, global, nth, out))?;
                    } else {
                        self.ensure_record();
                        gensub_exec_into(&re, &self.fields[0], repl, global, nth, out);
                    }
                }
                "sprintf" if !bargs.is_empty() => {
                    if let Expr::Str(fmt_lit) = &bargs[0] {
                        if !bargs[1..].iter().any(|a| expr_can_mutate(a, self.prog))
                            && self.try_printf_simple(fmt_lit, &bargs[1..], out)?
                        {
                            return Ok(());
                        }
                    }
                    let v = self.eval(e)?;
                    let mut tmp = String::new();
                    out.push_str(val_as_str(&v, num_fmt, &mut tmp));
                }
                _ => {
                    let v = self.eval(e)?;
                    let mut tmp = String::new();
                    out.push_str(val_as_str(&v, num_fmt, &mut tmp));
                }
            },
            _ => {
                let v = self.eval(e)?;
                let mut tmp = String::new();
                out.push_str(val_as_str(&v, num_fmt, &mut tmp));
            }
        }
        Ok(())
    }

    /// Zero-allocation fast path for `printf` with a literal format containing only simple
    /// Fast path for `printf`/`sprintf` with simple `%%`, `%s`, `%[-+ #0]*[0-9]*(\.[0-9]*)?[diuxXofF]`
    /// specifiers: evaluates arguments directly into `out` without allocating `Vec<Val>`.
    fn try_printf_simple(&mut self, fmt: &str, args: &[Expr], out: &mut String) -> EResult<bool> {
        const F_MINUS: u8 = 1;
        const F_PLUS: u8 = 2;
        const F_SPACE: u8 = 4;
        const F_HASH: u8 = 8;
        const F_ZERO: u8 = 16;
        let cache_hit = self.fmt_cache.as_ref().is_some_and(|(cf, _)| cf == fmt);
        if !cache_hit {
            let compiled = compile_printf_simple(fmt);
            self.fmt_cache = Some((fmt.to_string(), compiled));
        }
        let cached = self.fmt_cache.take();
        let Some((cached_fmt, Some(parts))) = cached else {
            self.fmt_cache = cached;
            return Ok(false);
        };
        let needed_args = parts
            .iter()
            .filter(|p| !matches!(p, PrintfPart::Lit(..) | PrintfPart::Pct))
            .count();
        if args.len() < needed_args {
            self.fmt_cache = Some((cached_fmt, Some(parts)));
            return Ok(false);
        }
        let mut ai = 0usize;
        let res: EResult<()> = (|| {
            if !self.fields_valid && self.field_mode == 0 && !args.is_empty() && needed_args == args.len() {
                let mut max_k = 0usize;
                let mut all_const_f = true;
                let mut pi = 0usize;
                for &part in &parts {
                    match part {
                        PrintfPart::Lit(..) | PrintfPart::Pct => {}
                        PrintfPart::Str | PrintfPart::Int { .. } | PrintfPart::Float { .. } => {
                            let ok = match &args[pi] {
                                Expr::Field(fe) => {
                                    if let Expr::Num(kf) = **fe {
                                        let ki = kf as usize;
                                        if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
                                            if ki > max_k { max_k = ki; }
                                            true
                                        } else { false }
                                    } else { false }
                                }
                                Expr::Num(_) if !matches!(part, PrintfPart::Str) => true,
                                Expr::Str(_) if matches!(part, PrintfPart::Str) => true,
                                _ => false,
                            };
                            if !ok {
                                all_const_f = false;
                                break;
                            }
                            pi += 1;
                        }
                    }
                }
                if all_const_f && max_k >= 1 {
                    let rs_nonempty = matches!(
                        &self.globals.vals[self.sp.rs],
                        Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if !s.is_empty()
                    );
                    let fs_sep = if rs_nonempty {
                        match &self.globals.vals[self.sp.fs] {
                            Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => {
                                let b = s.as_bytes()[0];
                                if b != b' ' && b < 0x80 {
                                    Some(b)
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some(fb) = fs_sep {
                        let rec = &self.fields[0];
                        let rb = rec.as_bytes();
                        let mut spans = [(0usize, 0usize); 16];
                        let mut count = 0usize;
                        if !rb.is_empty() {
                            let mut pos = 0usize;
                            while count < max_k {
                                match memchr::memchr(fb, &rb[pos..]) {
                                    Some(rel) => {
                                        spans[count] = (pos, pos + rel);
                                        count += 1;
                                        pos += rel + 1;
                                    }
                                    None => {
                                        spans[count] = (pos, rb.len());
                                        count += 1;
                                        break;
                                    }
                                }
                            }
                        }
                        fn field_slice<'a>(
                            arg: &'a Expr,
                            rec: &'a str,
                            spans: &[(usize, usize); 16],
                            count: usize,
                        ) -> &'a str {
                            match arg {
                                Expr::Str(lit) => lit.as_str(),
                                Expr::Field(fe) => {
                                    if let Expr::Num(kf) = **fe {
                                        let fi = kf as usize - 1;
                                        if fi < count {
                                            let (s, e) = spans[fi];
                                            return &rec[s..e];
                                        }
                                    }
                                    ""
                                }
                                _ => "",
                            }
                        }
                        let field_num = |arg: &Expr| -> f64 {
                            match arg {
                                Expr::Num(n) => *n,
                                _ => str_to_num(field_slice(arg, rec, &spans, count)),
                            }
                        };
                        for &part in &parts {
                            match part {
                                PrintfPart::Lit(s, e) => out.push_str(&cached_fmt[s..e]),
                                PrintfPart::Pct => out.push('%'),
                                PrintfPart::Str => {
                                    out.push_str(field_slice(&args[ai], rec, &spans, count));
                                    ai += 1;
                                }
                                PrintfPart::Int { conv, flags, width, prec } => {
                                    let v = field_num(&args[ai]);
                                    ai += 1;
                                    push_int_formatted(out, v, conv, flags, width, prec);
                                }
                                PrintfPart::Float { flags, width, prec: p } => {
                                    let v = field_num(&args[ai]);
                                    ai += 1;
                                    if !push_float_fixed_fast(out, v, flags, width, p) {
                                        let mut s = if v.is_infinite() {
                                            "inf".to_string()
                                        } else if v.is_nan() {
                                            "nan".to_string()
                                        } else {
                                            format!("{:.*}", p, v.abs())
                                        };
                                        if (flags & F_HASH) != 0 && p == 0 {
                                            s.push('.');
                                        }
                                        let sign = if v < 0.0 {
                                            "-"
                                        } else if (flags & F_PLUS) != 0 {
                                            "+"
                                        } else if (flags & F_SPACE) != 0 {
                                            " "
                                        } else {
                                            ""
                                        };
                                        let left = (flags & F_MINUS) != 0;
                                        let zero = (flags & F_ZERO) != 0 && !left;
                                        let pad = width.unwrap_or(0).saturating_sub(sign.len() + s.len());
                                        if zero && v.is_finite() {
                                            out.push_str(sign);
                                            push_zeros(out, pad);
                                            out.push_str(&s);
                                        } else if left {
                                            out.push_str(sign);
                                            out.push_str(&s);
                                            push_spaces(out, pad);
                                        } else {
                                            push_spaces(out, pad);
                                            out.push_str(sign);
                                            out.push_str(&s);
                                        }
                                    }
                                }
                            }
                        }
                        return Ok(());
                    }
                }
            }
            for &part in &parts {
                match part {
                    PrintfPart::Lit(s, e) => out.push_str(&cached_fmt[s..e]),
                    PrintfPart::Pct => out.push('%'),
                    PrintfPart::Str => {
                        if let Some(arg) = args.get(ai) {
                            self.push_expr_text(arg, "%.6g", out)?;
                        }
                        ai += 1;
                    }
                    PrintfPart::Int { conv, flags, width, prec } => {
                        let v = match args.get(ai) {
                            Some(arg) => self.eval_num(arg)?,
                            None => 0.0,
                        };
                        ai += 1;
                        push_int_formatted(out, v, conv, flags, width, prec);
                    }
                    PrintfPart::Float { flags, width, prec: p } => {
                        let v = match args.get(ai) {
                            Some(arg) => self.eval_num(arg)?,
                            None => 0.0,
                        };
                        ai += 1;
                        if !push_float_fixed_fast(out, v, flags, width, p) {
                            let mut s = if v.is_infinite() {
                                "inf".to_string()
                            } else if v.is_nan() {
                                "nan".to_string()
                            } else {
                                format!("{:.*}", p, v.abs())
                            };
                            if (flags & F_HASH) != 0 && p == 0 {
                                s.push('.');
                            }
                            let sign = if v < 0.0 {
                                "-"
                            } else if (flags & F_PLUS) != 0 {
                                "+"
                            } else if (flags & F_SPACE) != 0 {
                                " "
                            } else {
                                ""
                            };
                            let left = (flags & F_MINUS) != 0;
                            let zero = (flags & F_ZERO) != 0 && !left;
                            let pad = width.unwrap_or(0).saturating_sub(sign.len() + s.len());
                            if zero && v.is_finite() {
                                out.push_str(sign);
                                push_zeros(out, pad);
                                out.push_str(&s);
                            } else if left {
                                out.push_str(sign);
                                out.push_str(&s);
                                push_spaces(out, pad);
                            } else {
                                push_spaces(out, pad);
                                out.push_str(sign);
                                out.push_str(&s);
                            }
                        }
                    }
                }
            }
            for arg in &args[ai.min(args.len())..] {
                let _ = self.eval(arg)?;
            }
            Ok(())
        })();
        self.fmt_cache = Some((cached_fmt, Some(parts)));
        res?;
        Ok(true)
    }

    fn resolve_out_target(&mut self, op: &'static str, key: &str) -> EResult<OutTarget> {
        if op != "|" {
            if key == "/dev/stdout" || key == "/dev/fd/1" || key == "-" {
                return Ok(OutTarget::Stdout);
            }
            if key == "/dev/stderr" || key == "/dev/fd/2" {
                return Ok(OutTarget::Stderr);
            }
        }
        if let Some(pos) = self.outs.iter().position(|(n, _)| n == key) {
            return Ok(OutTarget::Stream(pos));
        }
        let stream = if op == "|" {
            let _ = self.flush_out_buf();
            let (ch, writer) = self
                .shell_cmd(key)
                .and_then(|mut c| crate::shell::spawn_piped(&mut c, self.io, 0))
                .map_err(|e| Ctl::Err(e.to_string()))?;
            OutStream::Cmd(ch, writer)
        } else if let Some(fd_num) = awk_dev_fd(key) {
            if let Some(fd) = self.io.get_fd(fd_num) {
                match fd.try_clone() {
                    Ok(f) => OutStream::File(std::io::BufWriter::with_capacity(64 * 1024, f)),
                    Err(e) => return Err(Ctl::Err(format!("can't redirect to `{}' ({})", key, crate::shell::io_err_text(&e)))),
                }
            } else if cfg!(windows) || fd_num <= 2 {
                return Err(Ctl::Err(format!("can't redirect to `{}' (Bad file descriptor)", key)));
            } else {
                let p = crate::path::resolve(&self.cwd, key);
                let f = if op == ">>" {
                    crate::umask::open_create(&p, std::fs::OpenOptions::new().create(true).append(true))
                } else {
                    crate::umask::open_create(&p, std::fs::OpenOptions::new().write(true).create(true).truncate(true))
                };
                match f {
                    Ok(f) => OutStream::File(std::io::BufWriter::with_capacity(64 * 1024, f)),
                    Err(e) => return Err(Ctl::Err(format!("can't redirect to `{}' ({})", key, crate::shell::io_err_text(&e)))),
                }
            }
        } else {
            let p = crate::path::resolve(&self.cwd, key);
            let f = if op == ">>" {
                crate::umask::open_create(&p, std::fs::OpenOptions::new().create(true).append(true))
            } else {
                crate::umask::open_create(&p, std::fs::OpenOptions::new().write(true).create(true).truncate(true))
            };
            match f {
                Ok(f) => OutStream::File(std::io::BufWriter::with_capacity(64 * 1024, f)),
                Err(e) => return Err(Ctl::Err(format!("can't redirect to `{}' ({})", key, crate::shell::io_err_text(&e)))),
            }
        };
        self.outs.push((key.to_string(), stream));
        Ok(OutTarget::Stream(self.outs.len() - 1))
    }

    fn emit(&mut self, dest: Option<&(&'static str, Expr)>, s: &str, ors: &str) -> EResult<()> {
        match dest {
            None => {
                if self.write_out_pair(s, ors).is_err() {
                    self.broken = true;
                    return Err(Ctl::Exit(141));
                }
            }
            Some((op, e)) => {
                let key_owned: String;
                let key: &str = match e {
                    Expr::Str(lit) => lit.as_str(),
                    _ => {
                        let cf = self.convfmt();
                        let v = self.eval(e)?;
                        key_owned = str_of(&v, &cf);
                        &key_owned
                    }
                };
                if key.is_empty() {
                    return Err(Ctl::Err(format!("fatal: expression for `{}' redirection has null string value", op)));
                }
                match self.resolve_out_target(*op, key)? {
                    OutTarget::Stdout => {
                        if self.write_out_pair(s, ors).is_err() {
                            return Err(Ctl::Exit(141));
                        }
                    }
                    OutTarget::Stderr => {
                        let _ = self.flush_out_buf();
                        if let Some(ref f) = self.io.fds[2] {
                            let mut w = &**f;
                            let _ = write_awk_str(&mut w, s);
                            let _ = write_awk_str(&mut w, ors);
                        }
                    }
                    OutTarget::Stream(idx) => match &mut self.outs[idx].1 {
                        OutStream::File(f) => {
                            let _ = write_awk_str(f, s);
                            let _ = write_awk_str(f, ors);
                        }
                        OutStream::Cmd(_, writer) => {
                            let _ = write_awk_str(writer, s);
                            let _ = write_awk_str(writer, ors);
                        }
                    },
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn set_rt_newlines(&mut self, n: usize) {
        let matches = match &self.globals.vals[self.sp.rt] {
            Cell::Scalar(Val::Str(r)) => {
                r.len() == n && (n == 0 || r.as_bytes().iter().all(|&b| b == b'\n'))
            }
            _ => false,
        };
        if !matches {
            self.globals.vals[self.sp.rt] = Cell::Scalar(val_str("\n".repeat(n)));
        }
    }

    // ---------------------------------------------------------------- main input

    #[inline]
    fn put_rec_bytes(fields: &mut Vec<String>, slice: &[u8]) {
        if fields.is_empty() {
            fields.push(String::new());
        }
        let dst = &mut fields[0];
        dst.clear();
        if slice.is_ascii() {
            // SAFETY: ASCII is valid UTF-8 and contains no U+10FF7F..=U+10FFFF raw-tunnel scalars.
            dst.push_str(unsafe { std::str::from_utf8_unchecked(slice) });
            return;
        }
        match std::str::from_utf8(slice) {
            Ok(s) if !crate::shell::has_raw_tunnel(s) => dst.push_str(s),
            _ => *dst = bytes_to_awk_str(slice),
        }
    }

    /// SIMD chunk prefilter for single-rule literal regexes (`RS=="\n"`, `!IGNORECASE`, `END`
    /// does not inspect `$0`/`NF`/`RT`). Skips entire non-matching 256 KiB chunks in one
    /// `memmem::Finder` scan while maintaining exact `NR`/`FNR`/`FILENAME`/`ARGIND`.
    /// Returns `Ok(None)` at EOF, `Ok(Some(true))` when the loaded record already matched the
    /// filter, or `Ok(Some(false))` when fallback loaded a record that still needs `eval_cond`.
    fn read_main_into_record_filtered(
        &mut self,
        finder: &memchr::memmem::Finder<'_>,
        needle: &[u8],
        mode: u8, // 0 = Contains, 1 = Prefix, 2 = Suffix, 3 = Exact
    ) -> EResult<Option<bool>> {
        loop {
            if self.cur.is_none() {
                if !self.open_next_file()? {
                    return Ok(None);
                }
            }
            let rs_is_nl = matches!(
                &self.globals.vals[self.sp.rs],
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.as_bytes() == b"\n"
            );
            let has_pending = {
                let inp = self.cur.as_ref().unwrap();
                inp.pos < inp.pending.len()
            };
            if !rs_is_nl || has_pending || self.icase() {
                return Ok(if self.read_main_into_record()? { Some(false) } else { None });
            }
            enum ChunkAct {
                Eof,
                Fallback,
                SkipAll { bytes: usize, lines: u64 },
                Matched { consume: usize, skipped: u64 },
            }
            let act = {
                let rd = &mut self.cur.as_mut().unwrap().rd;
                match rd.fill_buf() {
                    Ok([]) | Err(_) => ChunkAct::Eof,
                    Ok(avail) => match memchr::memrchr(b'\n', avail) {
                        None => ChunkAct::Fallback,
                        Some(last_nl) => {
                            let complete = &avail[..=last_nl];
                            let mut scan = 0usize;
                            let mut found = None;
                            while scan < complete.len() {
                                match finder.find(&complete[scan..]) {
                                    None => break,
                                    Some(rel) => {
                                        let hit = scan + rel;
                                        let ls = memchr::memrchr(b'\n', &complete[..hit]).map_or(0, |p| p + 1);
                                        let le = hit + memchr::memchr(b'\n', &complete[hit..]).unwrap();
                                        let line = &complete[ls..le];
                                        let ok = match mode {
                                            0 => true,
                                            1 => line.starts_with(needle),
                                            2 => line.ends_with(needle),
                                            _ => line == needle,
                                        };
                                        if ok {
                                            found = Some((ls, le));
                                            break;
                                        }
                                        scan = le + 1;
                                    }
                                }
                            }
                            match found {
                                Some((ls, le)) => {
                                    Self::put_rec_bytes(&mut self.fields, &complete[ls..le]);
                                    let skipped = if ls == 0 {
                                        0
                                    } else {
                                        memchr::memchr_iter(b'\n', &complete[..ls]).count() as u64
                                    };
                                    ChunkAct::Matched { consume: le + 1, skipped }
                                }
                                None => {
                                    let lines = memchr::memchr_iter(b'\n', complete).count() as u64;
                                    ChunkAct::SkipAll { bytes: last_nl + 1, lines }
                                }
                            }
                        }
                    },
                }
            };
            match act {
                ChunkAct::Eof => {
                    self.cur = None;
                    continue;
                }
                ChunkAct::Fallback => {
                    return Ok(if self.read_main_into_record()? { Some(false) } else { None });
                }
                ChunkAct::SkipAll { bytes, lines } => {
                    self.cur.as_mut().unwrap().rd.consume(bytes);
                    self.bump_nr_by(lines);
                    continue;
                }
                ChunkAct::Matched { consume, skipped } => {
                    self.cur.as_mut().unwrap().rd.consume(consume);
                    if skipped > 0 {
                        self.bump_nr_by(skipped);
                    }
                    let rt_matches = matches!(
                        &self.globals.vals[self.sp.rt],
                        Cell::Scalar(Val::Str(r)) if r.as_bytes() == b"\n"
                    );
                    if !rt_matches {
                        let rt = self.sget_slot(self.sp.rs);
                        self.globals.vals[self.sp.rt] = Cell::Scalar(Val::Str(rt));
                    }
                    self.invalidate_fields();
                    self.record_valid = true;
                    return Ok(Some(true));
                }
            }
        }
    }

    /// Read next main-loop record straight into `self.fields[0]` with zero per-record
    /// heap allocations for single-byte `RS` (the 99.9% case).
    fn read_main_into_record(&mut self) -> EResult<bool> {
        loop {
            if self.cur.is_none() {
                if !self.open_next_file()? {
                    return Ok(false);
                }
            }
            let rs_fast = match &self.globals.vals[self.sp.rs] {
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => Some(Some(s.as_bytes()[0])),
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.is_empty() => Some(None),
                _ => None,
            };
            if let Some(rs_mode) = rs_fast {
                let has_pending = {
                    let inp = self.cur.as_ref().unwrap();
                    inp.pos < inp.pending.len()
                };
                if !has_pending {
                    match rs_mode {
                        Some(d) => {
                            let rd = &mut self.cur.as_mut().unwrap().rd;
                            let fast = match rd.fill_buf() {
                                Ok([]) => {
                                    self.cur = None;
                                    continue;
                                }
                                Ok(avail) => {
                                    if let Some(rel) = memchr::memchr(d, avail) {
                                        Self::put_rec_bytes(&mut self.fields, &avail[..rel]);
                                        rd.consume(rel + 1);
                                        Some(true)
                                    } else {
                                        None
                                    }
                                }
                                Err(_) => {
                                    self.cur = None;
                                    continue;
                                }
                            };
                            let got_delim = match fast {
                                Some(gd) => gd,
                                None => {
                                    self.rec_buf.clear();
                                    let rd = &mut self.cur.as_mut().unwrap().rd;
                                    match rd.read_until(d, &mut self.rec_buf) {
                                        Ok(0) | Err(_) => {
                                            self.cur = None;
                                            continue;
                                        }
                                        Ok(_) => {}
                                    }
                                    let gd = self.rec_buf.last() == Some(&d);
                                    if gd {
                                        self.rec_buf.pop();
                                    }
                                    Self::put_rec_bytes(&mut self.fields, &self.rec_buf);
                                    gd
                                }
                            };
                            let rt_matches = match &self.globals.vals[self.sp.rt] {
                                Cell::Scalar(Val::Str(r)) => {
                                    if got_delim {
                                        r.as_bytes() == [d]
                                    } else {
                                        r.is_empty()
                                    }
                                }
                                _ => false,
                            };
                            if !rt_matches {
                                let rt = if got_delim {
                                    self.sget_slot(self.sp.rs)
                                } else {
                                    Rc::new(String::new())
                                };
                                self.globals.vals[self.sp.rt] = Cell::Scalar(Val::Str(rt));
                            }
                            self.invalidate_fields();
                            self.record_valid = true;
                            return Ok(true);
                        }
                        None => {
                            let rd = &mut self.cur.as_mut().unwrap().rd;
                            match read_para_into_buf(rd, &mut self.rec_buf) {
                                Some(nls) => {
                                    Self::put_rec_bytes(&mut self.fields, &self.rec_buf);
                                    self.set_rt_newlines(nls);
                                    self.invalidate_fields();
                                    self.record_valid = true;
                                    return Ok(true);
                                }
                                None => {
                                    self.cur = None;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            let Some(rec) = self.read_main_record()? else {
                return Ok(false);
            };
            self.set_record(rec);
            return Ok(true);
        }
    }

    fn read_main_record(&mut self) -> EResult<Option<String>> {
        loop {
            if self.cur.is_none() {
                if !self.open_next_file()? {
                    return Ok(None);
                }
            }
            let rs = self.sget_slot(self.sp.rs);
            let rs_re = if rs.len() > 1 {
                let ic = self.icase();
                self.get_cached_rs(&rs, ic)
            } else {
                None
            };
            let inp = self.cur.as_mut().unwrap();
            match read_record_stream(inp, &rs, rs_re.as_deref()) {
                Some((r, rt)) => {
                    self.globals.vals[self.sp.rt] = Cell::Scalar(val_str(rt));
                    return Ok(Some(r));
                }
                None => {
                    self.cur = None;
                }
            }
        }
    }

    fn run_endfile(&mut self) -> EResult<()> {
        let prog = self.prog;
        for b in &prog.endfile {
            match self.exec(b) {
                Ok(()) | Err(Ctl::Next) | Err(Ctl::NextFile) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Open the next input operand from live `ARGV[1..ARGC]` (handling `ARGV[i]=""`, `delete ARGV[i]`,
    /// dynamic `ARGC` updates, `var=value`, `BEGINFILE`, and `ENDFILE`).
    fn open_next_file(&mut self) -> EResult<bool> {
        if self.file_active {
            self.file_active = false;
            self.run_endfile()?;
        }
        let prog = self.prog;
        loop {
            let argc = num_of(&self.get_var("ARGC"));
            let argc = if argc.is_finite() && argc > 0.0 { (argc as usize).min(1_000_000) } else { 0 };
            let (fname, opened, mem_in, err_text, cur_argind) = if self.argv_idx >= argc {
                if !self.any_file_opened && !self.stdin_fallback_done {
                    // no non-empty file operands were opened: read stdin once, advancing argv_idx
                    // like gawk so runtime ARGV[k]/ARGC additions after stdin EOF are still visited.
                    self.stdin_fallback_done = true;
                    self.argv_idx += 1;
                    if let Some(mb) = self.mem_stdin.take() {
                        ("-".to_string(), None, Some(mb), None, None)
                    } else {
                        let opened = self.io.fds[0].as_ref().and_then(|f| f.try_clone().ok());
                        if opened.is_none() {
                            return Ok(false);
                        }
                        ("-".to_string(), opened, None, None, None)
                    }
                } else {
                    return Ok(false);
                }
            } else {
                let idx = self.argv_idx;
                self.argv_idx += 1;
                let cf = self.convfmt();
                let key = num_key_rc(idx);
                let f_opt: Option<String> = match self.globals.get("ARGV") {
                    Some(Cell::Array(arr)) => arr.borrow().get_val(&key).map(|v| str_of(&v, &cf)),
                    _ => None,
                };
                let Some(f) = f_opt else { continue; };
                if f.is_empty() {
                    continue;
                }
                if is_assign_operand(&f) {
                    let (k, v) = f.split_once('=').unwrap();
                    let v = unescape(v);
                    self.set_var(k, strnum(&v));
                    continue;
                }
                self.any_file_opened = true;
                if f == "-" || awk_dev_fd(&f) == Some(0) {
                    if let Some(mb) = self.mem_stdin.take() {
                        (f, None, Some(mb), None, Some(idx))
                    } else {
                        let opened = self.io.fds[0].as_ref().and_then(|fd| fd.try_clone().ok());
                        if opened.is_none() {
                            continue;
                        }
                        (f, opened, None, None, Some(idx))
                    }
                } else if let Some(fd_num) = awk_dev_fd(&f) {
                    if let Some(fd) = self.io.get_fd(fd_num) {
                        match fd.try_clone() {
                            Ok(h) => (f, Some(h), None, None, Some(idx)),
                            Err(e) => (f, None, None, Some(crate::shell::io_err_text(&e)), Some(idx)),
                        }
                    } else if cfg!(windows) || fd_num <= 2 {
                        (f, None, None, Some("Bad file descriptor".to_string()), Some(idx))
                    } else {
                        match std::fs::File::open(crate::path::resolve(&self.cwd, &f)) {
                            Ok(h) => (f, Some(h), None, None, Some(idx)),
                            Err(e) => (f, None, None, Some(crate::shell::io_err_text(&e)), Some(idx)),
                        }
                    }
                } else {
                    match std::fs::File::open(crate::path::resolve(&self.cwd, &f)) {
                        Ok(h) => (f, Some(h), None, None, Some(idx)),
                        Err(e) => (f, None, None, Some(crate::shell::io_err_text(&e)), Some(idx)),
                    }
                }
            };
            self.globals.insert("FNR".into(), Cell::Scalar(Val::Num(0.0)));
            self.globals.insert("FILENAME".into(), Cell::Scalar(val_str_ref(&fname)));
            if let Some(ai) = cur_argind {
                self.globals.insert("ARGIND".into(), Cell::Scalar(Val::Num(ai as f64)));
            }
            self.globals.insert(
                "ERRNO".into(),
                Cell::Scalar(val_str_ref(err_text.as_deref().unwrap_or(""))),
            );
            if !prog.beginfile.is_empty() {
                let mut skip = false;
                for b in &prog.beginfile {
                    match self.exec(b) {
                        Ok(()) => {}
                        Err(Ctl::NextFile) => {
                            skip = true;
                            break;
                        }
                        Err(Ctl::Exit(c)) => return Err(Ctl::Exit(c)),
                        Err(Ctl::Err(e)) => return Err(Ctl::Err(e)),
                        Err(_) => {}
                    }
                }
                if skip {
                    if err_text.is_none() {
                        self.run_endfile()?;
                    }
                    continue;
                }
            }
            if let Some(mb) = mem_in {
                self.cur = Some(AwkInput::from_bytes(mb));
                self.file_active = true;
                return Ok(true);
            }
            if let Some(h) = opened {
                self.cur = Some(AwkInput::new(h, 256 * 1024));
                self.file_active = true;
                return Ok(true);
            }
            if let Some(et) = err_text {
                return Err(Ctl::Err(format!("fatal: cannot open file `{}' for reading: {}", fname, et)));
            }
        }
    }

    #[inline(never)]
    fn try_fast_sub_print(&mut self) -> Option<i32> {
        let prog = self.prog;
        if !prog.end.is_empty()
            || !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 1
        {
            return None;
        }
        let (Pattern::All, Some(Stmt::Block(stmts))) = &prog.rules[0] else {
            return None;
        };
        if self.sget_slot(self.sp.rs).as_str() != "\n"
            || self.sget_slot(self.sp.ors).as_str() != "\n"
            || self.icase()
        {
            return None;
        }
        enum FastSubPlan {
            Lit {
                lit: Vec<u8>,
                repl: Vec<u8>,
                global: bool,
            },
            AsciiClassPlus {
                lut: [bool; 256],
                repl: Vec<u8>,
                global: bool,
            },
            Case {
                upper: bool,
            },
        }
        let plan = if stmts.len() == 1 {
            let Stmt::Print(pargs, None) = &stmts[0] else {
                return None;
            };
            if pargs.len() != 1 {
                return None;
            }
            let Expr::Builtin(cname, cargs) = &pargs[0] else {
                return None;
            };
            let upper = match cname.as_str() {
                "tolower" => false,
                "toupper" => true,
                _ => return None,
            };
            if cargs.len() != 1
                || !matches!(&cargs[0], Expr::Field(fe) if matches!(**fe, Expr::Num(k) if k == 0.0))
            {
                return None;
            }
            Some(FastSubPlan::Case { upper })
        } else if stmts.len() == 2 {
            let Stmt::Expr(Expr::Builtin(bname, args)) = &stmts[0] else {
                return None;
            };
            let global = match bname.as_str() {
                "gsub" => true,
                "sub" => false,
                _ => return None,
            };
            match args.len() {
                2 => {}
                3 => match &args[2] {
                    Expr::Field(fe) if matches!(**fe, Expr::Num(k) if k == 0.0) => {}
                    _ => return None,
                },
                _ => return None,
            }
            let Stmt::Print(pargs, None) = &stmts[1] else {
                return None;
            };
            if !(pargs.is_empty()
                || (pargs.len() == 1 && matches!(&pargs[0], Expr::Field(fe) if matches!(**fe, Expr::Num(k) if k == 0.0))))
            {
                return None;
            }
            let Expr::Str(repl_s) = &args[1] else {
                return None;
            };
            let pat_str: &str = match &args[0] {
                Expr::Ere(idx) => prog.regexes[*idx].as_str(),
                Expr::Str(s) => s.as_str(),
                _ => return None,
            };
            if let Some(crate::applets::grep::SimpleRe::Contains(lit)) =
                crate::applets::grep::parse_simple_re(pat_str)
            {
                if !lit.is_empty() && lit.is_ascii() && !lit.as_bytes().contains(&b'\n') {
                    let mut exp = String::with_capacity(repl_s.len());
                    if repl_s.as_bytes().iter().any(|&b| b == b'&' || b == b'\\') {
                        push_awk_repl(&mut exp, repl_s, lit);
                    } else {
                        exp.push_str(repl_s);
                    }
                    Some(FastSubPlan::Lit {
                        lit: lit.as_bytes().to_vec(),
                        repl: exp.into_bytes(),
                        global,
                    })
                } else {
                    None
                }
            } else if !repl_s.as_bytes().iter().any(|&b| b == b'&' || b == b'\\') {
                let re = match &args[0] {
                    Expr::Ere(idx) => self.reg_at(*idx).ok()?,
                    Expr::Str(s) => self.regex(s).ok()?,
                    _ => return None,
                };
                match &re.ascii_class_plus {
                    Some((lut, false)) if !lut[b'\n' as usize] => Some(FastSubPlan::AsciiClassPlus {
                        lut: **lut,
                        repl: repl_s.as_bytes().to_vec(),
                        global,
                    }),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        }?;

        let finder_owned = match &plan {
            FastSubPlan::Lit { lit, .. } => Some(memchr::memmem::Finder::new(lit).into_owned()),
            FastSubPlan::AsciiClassPlus { .. } | FastSubPlan::Case { .. } => None,
        };
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);

        let transform_block = |block: &[u8], out_buf: &mut Vec<u8>| match &plan {
            FastSubPlan::Case { upper } => {
                if block.is_ascii() {
                    let old_len = out_buf.len();
                    out_buf.extend_from_slice(block);
                    if *upper {
                        out_buf[old_len..].make_ascii_uppercase();
                    } else {
                        out_buf[old_len..].make_ascii_lowercase();
                    }
                } else if let Ok(s) = std::str::from_utf8(block) {
                    if *upper {
                        out_buf.extend_from_slice(s.to_uppercase().as_bytes());
                    } else {
                        out_buf.extend_from_slice(s.to_lowercase().as_bytes());
                    }
                } else {
                    let old_len = out_buf.len();
                    out_buf.extend_from_slice(block);
                    if *upper {
                        out_buf[old_len..].make_ascii_uppercase();
                    } else {
                        out_buf[old_len..].make_ascii_lowercase();
                    }
                }
            }
            FastSubPlan::Lit { lit, repl, global: true } => {
                let finder = finder_owned.as_ref().unwrap();
                let mut last = 0usize;
                for pos in finder.find_iter(block) {
                    out_buf.extend_from_slice(&block[last..pos]);
                    out_buf.extend_from_slice(repl);
                    last = pos + lit.len();
                }
                out_buf.extend_from_slice(&block[last..]);
            }
            FastSubPlan::Lit { lit, repl, global: false } => {
                let finder = finder_owned.as_ref().unwrap();
                let mut pos = 0usize;
                for nl in memchr::memchr_iter(b'\n', block) {
                    let line = &block[pos..nl];
                    if let Some(m) = finder.find(line) {
                        out_buf.extend_from_slice(&line[..m]);
                        out_buf.extend_from_slice(repl);
                        out_buf.extend_from_slice(&line[m + lit.len()..]);
                    } else {
                        out_buf.extend_from_slice(line);
                    }
                    out_buf.push(b'\n');
                    pos = nl + 1;
                }
                if pos < block.len() {
                    let line = &block[pos..];
                    if let Some(m) = finder.find(line) {
                        out_buf.extend_from_slice(&line[..m]);
                        out_buf.extend_from_slice(repl);
                        out_buf.extend_from_slice(&line[m + lit.len()..]);
                    } else {
                        out_buf.extend_from_slice(line);
                    }
                }
            }
            FastSubPlan::AsciiClassPlus { lut, repl, global: true } => {
                let mut i = 0usize;
                let mut last = 0usize;
                let len = block.len();
                while i < len {
                    if lut[block[i] as usize] {
                        out_buf.extend_from_slice(&block[last..i]);
                        out_buf.extend_from_slice(repl);
                        i += 1;
                        while i < len && lut[block[i] as usize] {
                            i += 1;
                        }
                        last = i;
                    } else {
                        i += 1;
                    }
                }
                out_buf.extend_from_slice(&block[last..]);
            }
            FastSubPlan::AsciiClassPlus { lut, repl, global: false } => {
                let mut pos = 0usize;
                for nl in memchr::memchr_iter(b'\n', block) {
                    let line = &block[pos..nl];
                    let mut i = 0usize;
                    while i < line.len() && !lut[line[i] as usize] {
                        i += 1;
                    }
                    if i < line.len() {
                        out_buf.extend_from_slice(&line[..i]);
                        out_buf.extend_from_slice(repl);
                        i += 1;
                        while i < line.len() && lut[line[i] as usize] {
                            i += 1;
                        }
                        out_buf.extend_from_slice(&line[i..]);
                    } else {
                        out_buf.extend_from_slice(line);
                    }
                    out_buf.push(b'\n');
                    pos = nl + 1;
                }
                if pos < block.len() {
                    let line = &block[pos..];
                    let mut i = 0usize;
                    while i < line.len() && !lut[line[i] as usize] {
                        i += 1;
                    }
                    if i < line.len() {
                        out_buf.extend_from_slice(&line[..i]);
                        out_buf.extend_from_slice(repl);
                        i += 1;
                        while i < line.len() && lut[line[i] as usize] {
                            i += 1;
                        }
                        out_buf.extend_from_slice(&line[i..]);
                    } else {
                        out_buf.extend_from_slice(line);
                    }
                }
            }
        };

        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(Ctl::Exit(c)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        let _ = self.flush_out_buf();
                        return Some(c);
                    }
                    Err(Ctl::Err(e)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Some(2);
                    }
                    Err(_) => break,
                }
                // An interleaved ARGV assignment may have changed RS/ORS/IGNORECASE:
                // flush what we have and seamlessly hand `self.cur` to the general loop.
                if self.sget_slot(self.sp.rs).as_str() != "\n"
                    || self.sget_slot(self.sp.ors).as_str() != "\n"
                    || self.icase()
                {
                    if !out_buf.is_empty() {
                        if let Some(w) = self.out.as_mut() {
                            if w.write_all(&out_buf).is_err() {
                                self.broken = true;
                                return Some(141);
                            }
                        }
                    }
                    return None;
                }
            }
            let cur = self.cur.as_mut().unwrap();
            if cur.pos < cur.pending.len() {
                if !out_buf.is_empty() {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                }
                return None;
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let end = last_nl + 1;
                                transform_block(&avail[..end], &mut out_buf);
                                Some(end)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        transform_block(line, &mut out_buf);
                        out_buf.push(b'\n');
                    }
                }
                if out_buf.len() >= 128 * 1024 {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                    out_buf.clear();
                }
            }
        }
        if !out_buf.is_empty() {
            if let Some(w) = self.out.as_mut() {
                if w.write_all(&out_buf).is_err() {
                    self.broken = true;
                    return Some(141);
                }
            }
        }
        let mut code = if self.open_err { 2 } else { 0 };
        if self.flush_out_buf().is_err() && code == 0 {
            code = 141;
        }
        Some(code)
    }

    /// Streaming 256 KiB chunked field-projection / `printf` fast path for single-rule awk
    /// programs (`{print substr($1,1,10), $2, $4}`, `{print tolower($2), $4}`,
    /// `{printf "%s:%d\n", $2, $4}`, `$6=="err" {printf "%s=%s\n", $2, $4}`): avoids per-line
    /// `String` record copies, full field splitting, `NR`/`FNR` updates, and AST dispatch.
    #[inline(never)]
    fn try_fast_field_emit(&mut self) -> Option<i32> {
        const F_MINUS: u8 = 1;
        const F_PLUS: u8 = 2;
        const F_SPACE: u8 = 4;
        const F_HASH: u8 = 8;
        const F_ZERO: u8 = 16;

        let prog = self.prog;
        if !prog.end.is_empty()
            || !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 1
        {
            return None;
        }
        if self.field_mode != 0
            || self.icase()
            || self.sget_slot(self.sp.rs).as_str() != "\n"
            || self.sget_slot(self.sp.ors).as_str() != "\n"
        {
            return None;
        }
        let fs_str = self.sget_slot(self.sp.fs);
        if fs_str.len() != 1 || fs_str.as_bytes()[0] >= 0x80 {
            return None;
        }
        let fs_byte = fs_str.as_bytes()[0];
        let ofs_bytes = self.sget_slot(self.sp.ofs).as_bytes().to_vec();

        enum FastCond<'a> {
            Always,
            StrEq(usize, &'a [u8], bool), // (field_idx_0based, lit, negate)
            NumCmp(usize, &'static str, f64, String, bool), // (field_idx_0based, op, y, y_str, swap)
            NrCmp(&'static str, f64, bool, bool), // (op, y, swap, is_fnr)
            NrRange(f64, f64, bool, bool),        // (lo, hi, lo_inclusive, hi_inclusive)
            NfCmp(&'static str, f64, bool),       // (op, y, swap)
            LenCmp(usize, &'static str, f64, bool), // (field_idx 0=$0..=16, op, y, swap)
            FieldRegex(usize, FastFieldRe<'a>, bool), // (field_idx 0=$0..=16, re, negate)
        }
        let mut max_k = 0usize;
        let mut uses_nr_fnr = false;
        let mut uses_cond_nf_len = false;
        let convfmt = self.convfmt();
        let ofmt = self.ofmt();
        let parse_nr_cmp = |ce: &Expr| -> Option<(&'static str, f64, bool, bool)> {
            let Expr::Cmp(op, a, b) = unwrap_grp(ce) else { return None };
            let ua = unwrap_grp(a);
            let ub = unwrap_grp(b);
            if let (Expr::Var(v, _), Some(y)) = (ua, parse_num_lit(ub)) {
                if v == "NR" || v == "FNR" {
                    return Some((op, y, false, v == "FNR"));
                }
            } else if let (Some(y), Expr::Var(v, _)) = (parse_num_lit(ua), ub) {
                if v == "NR" || v == "FNR" {
                    return Some((op, y, true, v == "FNR"));
                }
            }
            None
        };
        let parse_len_field = |e: &Expr| -> Option<usize> {
            let Expr::Builtin(bn, bargs) = unwrap_grp(e) else { return None };
            if bn != "length" { return None; }
            if bargs.is_empty() {
                return Some(0);
            }
            if bargs.len() == 1 {
                if let Expr::Field(fe) = unwrap_grp(&bargs[0]) {
                    if let Expr::Num(kf) = **fe {
                        let ki = kf as usize;
                        if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                            return Some(ki);
                        }
                    }
                }
            }
            None
        };
        let cond = match &prog.rules[0].0 {
            Pattern::All => FastCond::Always,
            Pattern::Expr(pe) => match unwrap_grp(pe) {
                e @ Expr::Cmp(op, a, b) => {
                    if let Some((nop, y, swap, is_fnr)) = parse_nr_cmp(e) {
                        uses_nr_fnr = true;
                        FastCond::NrCmp(nop, y, swap, is_fnr)
                    } else {
                        let ua = unwrap_grp(a);
                        let ub = unwrap_grp(b);
                        if let (Expr::Var(v, _), Some(y)) = (ua, parse_num_lit(ub)) {
                            if v == "NF" {
                                uses_cond_nf_len = true;
                                FastCond::NfCmp(op, y, false)
                            } else {
                                return None;
                            }
                        } else if let (Some(y), Expr::Var(v, _)) = (parse_num_lit(ua), ub) {
                            if v == "NF" {
                                uses_cond_nf_len = true;
                                FastCond::NfCmp(op, y, true)
                            } else {
                                return None;
                            }
                        } else if let (Some(lk), Some(y)) = (parse_len_field(ua), parse_num_lit(ub)) {
                            if lk > max_k { max_k = lk; }
                            uses_cond_nf_len = true;
                            FastCond::LenCmp(lk, op, y, false)
                        } else if let (Some(y), Some(lk)) = (parse_num_lit(ua), parse_len_field(ub)) {
                            if lk > max_k { max_k = lk; }
                            uses_cond_nf_len = true;
                            FastCond::LenCmp(lk, op, y, true)
                        } else {
                            let parse_fld = |x: &Expr| -> Option<usize> {
                                if let Expr::Field(fe) = unwrap_grp(x) {
                                    if let Expr::Num(kf) = **fe {
                                        let ki = kf as usize;
                                        if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
                                            return Some(ki);
                                        }
                                    }
                                }
                                None
                            };
                            match (parse_fld(ua), ub, parse_fld(ub), ua) {
                                (Some(ki), Expr::Str(lit), _, _)
                                    if (*op == "==" || *op == "!=")
                                        && looks_numeric(lit).is_none()
                                        && !crate::shell::has_raw_tunnel(lit) =>
                                {
                                    if ki > max_k { max_k = ki; }
                                    FastCond::StrEq(ki - 1, lit.as_bytes(), *op == "!=")
                                }
                                (_, _, Some(ki), Expr::Str(lit))
                                    if (*op == "==" || *op == "!=")
                                        && looks_numeric(lit).is_none()
                                        && !crate::shell::has_raw_tunnel(lit) =>
                                {
                                    if ki > max_k { max_k = ki; }
                                    FastCond::StrEq(ki - 1, lit.as_bytes(), *op == "!=")
                                }
                                (Some(ki), _, _, _) => {
                                    let y = parse_num_lit(ub)?;
                                    if ki > max_k { max_k = ki; }
                                    FastCond::NumCmp(ki - 1, op, y, fmt_num(y, &convfmt), false)
                                }
                                (_, _, Some(ki), _) => {
                                    let y = parse_num_lit(ua)?;
                                    if ki > max_k { max_k = ki; }
                                    FastCond::NumCmp(ki - 1, op, y, fmt_num(y, &convfmt), true)
                                }
                                _ => return None,
                            }
                        }
                    }
                }
                Expr::And(lhs, rhs) => {
                    let (Some((op1, y1, sw1, f1)), Some((op2, y2, sw2, f2))) =
                        (parse_nr_cmp(lhs), parse_nr_cmp(rhs))
                    else {
                        return None;
                    };
                    if f1 || f2 {
                        return None;
                    }
                    fn norm(op: &str, sw: bool) -> &str {
                        if !sw { op } else {
                            match op { "<" => ">", "<=" => ">=", ">" => "<", ">=" => "<=", o => o }
                        }
                    }
                    let (n1, n2) = (norm(op1, sw1), norm(op2, sw2));
                    let range = match (n1, n2) {
                        (">" | ">=", "<" | "<=") => Some((y1, y2, n1 == ">=", n2 == "<=")),
                        ("<" | "<=", ">" | ">=") => Some((y2, y1, n2 == ">=", n1 == "<=")),
                        _ => None,
                    }?;
                    uses_nr_fnr = true;
                    FastCond::NrRange(range.0, range.1, range.2, range.3)
                }
                _ => {
                    let (ki, re, neg) = parse_field_regex_cond(pe, &prog.regexes)?;
                    if ki > max_k { max_k = ki; }
                    FastCond::FieldRegex(ki, re, neg)
                }
            },
            _ => return None,
        };

        enum SplitSep {
            Ws,
            Byte(u8),
            Lit(Vec<u8>),
        }
        let mut field_sub: Option<(usize, Vec<u8>, Vec<u8>, bool)> = None;
        let mut field_split: Option<(usize, String, SplitSep, Option<String>)> = None;
        let mut field_rewrite_ast: Option<(usize, &Expr)> = None;
        let mut max_split_k = 0usize;
        let mut uses_split_count = false;
        let is_awk_special_var = |v: &str| -> bool {
            matches!(
                v,
                "ARGC" | "ARGV" | "CONVFMT" | "ENVIRON" | "FIELDWIDTHS" | "FILENAME" | "FNR"
                    | "FPAT" | "FS" | "FUNCTAB" | "IGNORECASE" | "NF" | "NR" | "OFMT" | "OFS"
                    | "ORS" | "PROCINFO" | "RLENGTH" | "RS" | "RSTART" | "RT" | "SUBSEP" | "SYMTAB"
            )
        };
        let single_stmt: Option<&Stmt> = match &prog.rules[0].1 {
            Some(Stmt::Block(stmts)) if stmts.len() == 1 => Some(&stmts[0]),
            Some(Stmt::Block(stmts)) if stmts.len() == 2 => {
                let rewrite_match: Option<(usize, &Expr)> = match (&stmts[0], &stmts[1]) {
                    (Stmt::Expr(Expr::Assign("=", lhs, rhs)), Stmt::Print(pargs, None))
                        if pargs.is_empty()
                            || (pargs.len() == 1
                                && matches!(&pargs[0], Expr::Field(fe) if matches!(**fe, Expr::Num(k) if k == 0.0))) =>
                    {
                        if let Expr::Field(fe) = &**lhs {
                            if let Expr::Num(kf) = **fe {
                                let ki = kf as usize;
                                if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
                                    Some((ki, &**rhs))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some((rk, rhs_e)) = rewrite_match {
                    if rk > max_k { max_k = rk; }
                    field_rewrite_ast = Some((rk, rhs_e));
                    Some(&stmts[1])
                } else {
                let split_call: Option<(Option<&str>, &[Expr])> = match &stmts[0] {
                    Stmt::Expr(Expr::Builtin(bname, bargs)) if bname == "split" => Some((None, bargs.as_slice())),
                    Stmt::Expr(Expr::Assign("=", lhs, rhs)) => {
                        if let (Expr::Var(vn, _), Expr::Builtin(bname, bargs)) = (&**lhs, &**rhs) {
                            if bname == "split" && !is_awk_special_var(vn) {
                                Some((Some(vn.as_str()), bargs.as_slice()))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some((cnt_var, bargs)) = split_call {
                    if bargs.len() == 2 || bargs.len() == 3 {
                        let src_k = if let Expr::Field(fe) = &bargs[0] {
                            if let Expr::Num(kf) = **fe {
                                let ki = kf as usize;
                                if kf >= 0.0 && ki <= 16 && (ki as f64) == kf { Some(ki) } else { None }
                            } else { None }
                        } else { None };
                        let arr_name = match &bargs[1] {
                            Expr::Var(an, _) if !is_awk_special_var(an) && cnt_var != Some(an.as_str()) => Some(an.as_str()),
                            _ => None,
                        };
                        let sep_opt: Option<SplitSep> = match bargs.get(2) {
                            None => Some(if fs_byte == b' ' { SplitSep::Ws } else { SplitSep::Byte(fs_byte) }),
                            Some(Expr::Str(s)) => {
                                if s == " " {
                                    Some(SplitSep::Ws)
                                } else if s.len() == 1 && s.as_bytes()[0] < 0x80 {
                                    Some(SplitSep::Byte(s.as_bytes()[0]))
                                } else if !s.is_empty() && s.is_ascii() && !s.as_bytes().contains(&b'\n') {
                                    if let Some(crate::applets::grep::SimpleRe::Contains(lit)) =
                                        crate::applets::grep::parse_simple_re(s)
                                    {
                                        if lit.len() == 1 {
                                            Some(SplitSep::Byte(lit.as_bytes()[0]))
                                        } else {
                                            Some(SplitSep::Lit(lit.as_bytes().to_vec()))
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            }
                            Some(Expr::Ere(ei)) => {
                                let ps = prog.regexes[*ei].as_str();
                                if let Some(crate::applets::grep::SimpleRe::Contains(lit)) =
                                    crate::applets::grep::parse_simple_re(ps)
                                {
                                    if !lit.is_empty() && lit.is_ascii() && !lit.as_bytes().contains(&b'\n') {
                                        if lit.len() == 1 {
                                            Some(SplitSep::Byte(lit.as_bytes()[0]))
                                        } else {
                                            Some(SplitSep::Lit(lit.as_bytes().to_vec()))
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let (Some(sk), Some(an), Some(sep)) = (src_k, arr_name, sep_opt) {
                            if sk > max_k { max_k = sk; }
                            field_split = Some((sk, an.to_string(), sep, cnt_var.map(|s| s.to_string())));
                            Some(&stmts[1])
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    }
                } else if let Stmt::Expr(Expr::Builtin(bname, bargs)) = &stmts[0] {
                    let global = match bname.as_str() {
                        "gsub" => Some(true),
                        "sub" => Some(false),
                        _ => None,
                    };
                    if let (Some(global), 3) = (global, bargs.len()) {
                        let target_k = if let Expr::Field(fe) = &bargs[2] {
                            if let Expr::Num(kf) = **fe {
                                let ki = kf as usize;
                                if kf >= 1.0 && ki <= 16 && (ki as f64) == kf { Some(ki) } else { None }
                            } else { None }
                        } else { None };
                        let pat_str = match &bargs[0] {
                            Expr::Ere(idx) => Some(prog.regexes[*idx].as_str()),
                            Expr::Str(s) => Some(s.as_str()),
                            _ => None,
                        };
                        let repl_s = match &bargs[1] {
                            Expr::Str(s) => Some(s.as_str()),
                            _ => None,
                        };
                        if let (Some(tk), Some(ps), Some(rs)) = (target_k, pat_str, repl_s) {
                            if let Some(crate::applets::grep::SimpleRe::Contains(lit)) =
                                crate::applets::grep::parse_simple_re(ps)
                            {
                                if !lit.is_empty() && lit.is_ascii() && !lit.as_bytes().contains(&b'\n') {
                                    let mut exp = String::with_capacity(rs.len());
                                    if rs.as_bytes().iter().any(|&b| b == b'&' || b == b'\\') {
                                        push_awk_repl(&mut exp, rs, lit);
                                    } else {
                                        exp.push_str(rs);
                                    }
                                    if tk > max_k { max_k = tk; }
                                    field_sub = Some((tk, lit.as_bytes().to_vec(), exp.into_bytes(), global));
                                    Some(&stmts[1])
                                } else {
                                    return None;
                                }
                            } else {
                                return None;
                            }
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
                }
            }
            Some(st) => Some(st),
            None => None,
        };

        enum EmitOp<'a> {
            Lit(&'a [u8]),
            Field(usize), // 0 = $0, 1..=16 = $k
            FieldArith(usize, u8, f64, bool, bool), // (k, op 0..=4, c, lhs_is_const, use_ofmt)
            FieldBinField(usize, u8, usize, bool),  // (k1, op 0..=2 (+,-,*), k2, use_ofmt)
            SplitElem(usize), // 1..=16 = arr[k]
            SplitCount,
            Nr,
            Fnr,
            Substr(usize, usize, Option<usize>), // (k, skip0, len_opt)
            SubstrEmpty,
            Lower(usize),
            Upper(usize),
            Len(usize),
            Int { k: usize, const_v: Option<f64>, var_kind: u8, conv: u8, flags: u8, width: Option<usize>, prec: Option<usize> },
            Float { k: usize, const_v: Option<f64>, flags: u8, width: Option<usize>, prec: usize },
        }

        let split_arr_ref = field_split.as_ref().map(|(_, an, _, _)| an.as_str());
        let split_cnt_ref = field_split.as_ref().and_then(|(_, _, _, cv)| cv.as_deref());

        fn push_atom_ops<'a>(
            e: &'a Expr,
            split_arr: Option<&str>,
            split_cnt: Option<&str>,
            top_print: bool,
            max_k: &mut usize,
            max_split_k: &mut usize,
            uses_nr_fnr: &mut bool,
            uses_split_count: &mut bool,
            ops: &mut Vec<EmitOp<'a>>,
        ) -> bool {
            match e {
                Expr::Str(s) => {
                    if !s.is_empty() {
                        ops.push(EmitOp::Lit(s.as_bytes()));
                    }
                    true
                }
                Expr::Var(v, _) if v == "NR" => {
                    *uses_nr_fnr = true;
                    ops.push(EmitOp::Nr);
                    true
                }
                Expr::Var(v, _) if v == "FNR" => {
                    *uses_nr_fnr = true;
                    ops.push(EmitOp::Fnr);
                    true
                }
                Expr::Var(v, _) if split_cnt == Some(v.as_str()) => {
                    *uses_split_count = true;
                    ops.push(EmitOp::SplitCount);
                    true
                }
                Expr::Index(an, idxs, _) if split_arr == Some(an.as_str()) && idxs.len() == 1 => {
                    if let Expr::Num(kf) = idxs[0] {
                        let ki = kf as usize;
                        if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
                            if ki > *max_split_k { *max_split_k = ki; }
                            ops.push(EmitOp::SplitElem(ki));
                            return true;
                        }
                    }
                    false
                }
                Expr::Field(fe) => {
                    if let Expr::Num(kf) = **fe {
                        let ki = kf as usize;
                        if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                            if ki > *max_k { *max_k = ki; }
                            ops.push(EmitOp::Field(ki));
                            return true;
                        }
                    }
                    false
                }
                Expr::Bin(bop @ ("+" | "-" | "*" | "/" | "%"), a, b) => {
                    let op_code = match *bop {
                        "+" => 0u8,
                        "-" => 1u8,
                        "*" => 2u8,
                        "/" => 3u8,
                        _ => 4u8,
                    };
                    let parse_fld = |x: &Expr| -> Option<usize> {
                        if let Expr::Field(fe) = x {
                            if let Expr::Num(kf) = **fe {
                                let ki = kf as usize;
                                if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                                    return Some(ki);
                                }
                            }
                        }
                        None
                    };
                    match (parse_fld(a), &**b, parse_fld(b), &**a) {
                        (Some(ki), Expr::Num(c), _, _) if (op_code < 3 || *c != 0.0) && c.is_finite() => {
                            if ki > *max_k { *max_k = ki; }
                            ops.push(EmitOp::FieldArith(ki, op_code, *c, false, top_print));
                            true
                        }
                        (_, _, Some(ki), Expr::Num(c)) if op_code < 3 && c.is_finite() => {
                            if ki > *max_k { *max_k = ki; }
                            ops.push(EmitOp::FieldArith(ki, op_code, *c, true, top_print));
                            true
                        }
                        (Some(k1), _, Some(k2), _) if op_code < 3 => {
                            if k1 > *max_k { *max_k = k1; }
                            if k2 > *max_k { *max_k = k2; }
                            ops.push(EmitOp::FieldBinField(k1, op_code, k2, top_print));
                            true
                        }
                        _ => false,
                    }
                }
                Expr::Concat(a, b) => {
                    push_atom_ops(a, split_arr, split_cnt, false, max_k, max_split_k, uses_nr_fnr, uses_split_count, ops)
                        && push_atom_ops(b, split_arr, split_cnt, false, max_k, max_split_k, uses_nr_fnr, uses_split_count, ops)
                }
                Expr::Builtin(bname, bargs) => match bname.as_str() {
                    "substr" if matches!(bargs.len(), 2 | 3) => {
                        let Expr::Field(fe) = &bargs[0] else { return false };
                        let Expr::Num(kf) = **fe else { return false };
                        let ki = kf as usize;
                        if !(kf >= 0.0 && ki <= 16 && (ki as f64) == kf) { return false; }
                        let Expr::Num(m) = bargs[1] else { return false };
                        let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                        if start > (usize::MAX as f64) { return false; }
                        let skip = (start as usize) - 1;
                        let len_opt = match bargs.get(2) {
                            None => None,
                            Some(Expr::Num(l)) => {
                                if !(*l >= 1.0) {
                                    ops.push(EmitOp::SubstrEmpty);
                                    return true;
                                }
                                if l.is_infinite() || *l > (usize::MAX as f64) {
                                    None
                                } else {
                                    Some(l.trunc() as usize)
                                }
                            }
                            _ => return false,
                        };
                        if ki > *max_k { *max_k = ki; }
                        ops.push(EmitOp::Substr(ki, skip, len_opt));
                        true
                    }
                    "tolower" | "toupper" | "length" if bargs.len() == 1 => {
                        let Expr::Field(fe) = &bargs[0] else { return false };
                        let Expr::Num(kf) = **fe else { return false };
                        let ki = kf as usize;
                        if !(kf >= 0.0 && ki <= 16 && (ki as f64) == kf) { return false; }
                        if ki > *max_k { *max_k = ki; }
                        match bname.as_str() {
                            "tolower" => ops.push(EmitOp::Lower(ki)),
                            "toupper" => ops.push(EmitOp::Upper(ki)),
                            _ => ops.push(EmitOp::Len(ki)),
                        }
                        true
                    }
                    _ => false,
                },
                _ => false,
            }
        }

        let mut ops: Vec<EmitOp<'_>> = Vec::with_capacity(12);
        let mut field_rewrite: Option<(usize, Vec<EmitOp<'_>>)> = None;
        let append_nl: bool;
        if let Some((rk, rhs_e)) = field_rewrite_ast {
            let mut rops: Vec<EmitOp<'_>> = Vec::with_capacity(6);
            if !push_atom_ops(
                rhs_e,
                None,
                None,
                false,
                &mut max_k,
                &mut max_split_k,
                &mut uses_nr_fnr,
                &mut uses_split_count,
                &mut rops,
            ) {
                return None;
            }
            field_rewrite = Some((rk, rops));
            append_nl = true;
        } else {
        match single_stmt {
            None => {
                ops.push(EmitOp::Field(0));
                append_nl = true;
            }
            Some(Stmt::Print(args, None)) if args.is_empty() => {
                ops.push(EmitOp::Field(0));
                append_nl = true;
            }
            Some(Stmt::Print(args, None)) => {
                for (idx, a) in args.iter().enumerate() {
                    if idx > 0 && !ofs_bytes.is_empty() {
                        ops.push(EmitOp::Lit(&ofs_bytes));
                    }
                    if !push_atom_ops(
                        a,
                        split_arr_ref,
                        split_cnt_ref,
                        true,
                        &mut max_k,
                        &mut max_split_k,
                        &mut uses_nr_fnr,
                        &mut uses_split_count,
                        &mut ops,
                    ) {
                        return None;
                    }
                }
                append_nl = true;
            }
            Some(Stmt::Printf(pargs, None)) => {
                let Some(Expr::Str(fmt)) = pargs.first() else {
                    return None;
                };
                let args = &pargs[1..];
                let parts = compile_printf_simple(fmt)?;
                let needed = parts
                    .iter()
                    .filter(|p| !matches!(p, PrintfPart::Lit(..) | PrintfPart::Pct))
                    .count();
                if needed != args.len() {
                    return None;
                }
                let fb = fmt.as_bytes();
                let mut ai = 0usize;
                for part in parts {
                    match part {
                        PrintfPart::Lit(s, e) => {
                            if e > s {
                                ops.push(EmitOp::Lit(&fb[s..e]));
                            }
                        }
                        PrintfPart::Pct => ops.push(EmitOp::Lit(b"%")),
                        PrintfPart::Str => {
                            if !push_atom_ops(
                                &args[ai],
                                split_arr_ref,
                                split_cnt_ref,
                                false,
                                &mut max_k,
                                &mut max_split_k,
                                &mut uses_nr_fnr,
                                &mut uses_split_count,
                                &mut ops,
                            ) {
                                return None;
                            }
                            ai += 1;
                        }
                        PrintfPart::Int { conv, flags, width, prec } => {
                            let (k, const_v, var_kind) = match &args[ai] {
                                Expr::Field(fe) => {
                                    let Expr::Num(kf) = **fe else { return None };
                                    let ki = kf as usize;
                                    if !(kf >= 0.0 && ki <= 16 && (ki as f64) == kf) { return None };
                                    if ki > max_k { max_k = ki; }
                                    (ki, None, 0u8)
                                }
                                Expr::Num(n) => (0, Some(*n), 0u8),
                                Expr::Var(v, _) if v == "NR" => {
                                    uses_nr_fnr = true;
                                    (0, None, 1u8)
                                }
                                Expr::Var(v, _) if v == "FNR" => {
                                    uses_nr_fnr = true;
                                    (0, None, 2u8)
                                }
                                Expr::Var(v, _) if split_cnt_ref == Some(v.as_str()) => {
                                    uses_split_count = true;
                                    (0, None, 3u8)
                                }
                                _ => return None,
                            };
                            ops.push(EmitOp::Int { k, const_v, var_kind, conv, flags, width, prec });
                            ai += 1;
                        }
                        PrintfPart::Float { flags, width, prec } => {
                            let (k, const_v) = match &args[ai] {
                                Expr::Field(fe) => {
                                    let Expr::Num(kf) = **fe else { return None };
                                    let ki = kf as usize;
                                    if !(kf >= 0.0 && ki <= 16 && (ki as f64) == kf) { return None };
                                    if ki > max_k { max_k = ki; }
                                    (ki, None)
                                }
                                Expr::Num(n) => (0, Some(*n)),
                                _ => return None,
                            };
                            ops.push(EmitOp::Float { k, const_v, flags, width, prec });
                            ai += 1;
                        }
                    }
                }
                append_nl = false;
            }
            _ => return None,
        }
        }
        if max_k == 0
            && !uses_nr_fnr
            && !uses_cond_nf_len
            && !matches!(cond, FastCond::FieldRegex(..))
            && field_split.is_none()
            && field_rewrite.is_none()
        {
            return None;
        }
        if let Some((sub_k, ..)) = &field_sub {
            for op in &ops {
                match op {
                    EmitOp::Field(0) => return None,
                    EmitOp::Field(_) | EmitOp::SplitElem(_) | EmitOp::SplitCount | EmitOp::Lit(_) | EmitOp::Nr | EmitOp::Fnr | EmitOp::SubstrEmpty => {}
                    EmitOp::FieldBinField(k1, _, k2, _) => {
                        if *k1 == 0 || *k1 == *sub_k || *k2 == 0 || *k2 == *sub_k { return None; }
                    }
                    EmitOp::FieldArith(k, ..)
                    | EmitOp::Substr(k, _, _)
                    | EmitOp::Lower(k)
                    | EmitOp::Upper(k)
                    | EmitOp::Len(k) => {
                        if *k == 0 || *k == *sub_k { return None; }
                    }
                    EmitOp::Int { k, const_v: None, var_kind: 0, .. }
                    | EmitOp::Float { k, const_v: None, .. } => {
                        if *k == 0 || *k == *sub_k { return None; }
                    }
                    EmitOp::Int { .. } | EmitOp::Float { .. } => {}
                }
            }
        }
        let field_sub_finder = field_sub
            .as_ref()
            .map(|(_, lit, _, _)| memchr::memmem::Finder::new(lit).into_owned());
        let field_split_finder = field_split.as_ref().and_then(|(_, _, sep, _)| match sep {
            SplitSep::Lit(lit) => Some(memchr::memmem::Finder::new(lit).into_owned()),
            _ => None,
        });
        let has_argv_assign = self.has_pending_argv_assign();
        if uses_nr_fnr && (self.cur.is_some() || has_argv_assign) {
            return None;
        }
        let init_nr = if uses_nr_fnr {
            let n = match &self.globals.vals[self.sp.nr] {
                Cell::Scalar(v) => num_of(v),
                _ => return None,
            };
            if n != 0.0 { return None; }
            0u64
        } else {
            0u64
        };
        let cond_k: usize = match &cond {
            FastCond::Always | FastCond::NrCmp(..) | FastCond::NrRange(..) | FastCond::NfCmp(..) => 0,
            FastCond::StrEq(fi, ..) | FastCond::NumCmp(fi, ..) => *fi + 1,
            FastCond::LenCmp(lk, ..) | FastCond::FieldRegex(lk, ..) => *lk,
        };
        let block_prefilter: Option<(memchr::memmem::Finder<'_>, bool)> =
            if !uses_nr_fnr && !has_argv_assign {
                match &cond {
                    FastCond::FieldRegex(ki, re, false) => match re {
                        FastFieldRe::Contains(finder) if !finder.needle().is_empty() => {
                            Some((memchr::memmem::Finder::new(finder.needle()), *ki == 0))
                        }
                        FastFieldRe::Exact(lit) | FastFieldRe::Prefix(lit) | FastFieldRe::Suffix(lit)
                            if !lit.is_empty() =>
                        {
                            Some((memchr::memmem::Finder::new(*lit), false))
                        }
                        _ => None,
                    },
                    FastCond::StrEq(_, lit, false)
                        if !lit.is_empty() && !lit.contains(&b'\n') =>
                    {
                        Some((memchr::memmem::Finder::new(*lit), false))
                    }
                    _ => None,
                }
            } else {
                None
            };

        #[derive(Clone, Copy)]
        enum SimpleEmitOp<'a> {
            Lit(&'a [u8]),
            Byte(u8),
            Field(usize),
            PlainInt(usize, bool),
        }
        let simple_ops: Option<Vec<SimpleEmitOp<'_>>> = if matches!(cond, FastCond::Always)
            && !has_argv_assign
            && !uses_nr_fnr
            && field_sub.is_none()
            && field_split.is_none()
            && field_rewrite.is_none()
        {
            let mut sops = Vec::with_capacity(ops.len() + usize::from(append_nl));
            let mut ok = true;
            for op in &ops {
                match op {
                    EmitOp::Lit(b) if b.len() == 1 => sops.push(SimpleEmitOp::Byte(b[0])),
                    EmitOp::Lit(b) => sops.push(SimpleEmitOp::Lit(*b)),
                    EmitOp::Field(k) => sops.push(SimpleEmitOp::Field(*k)),
                    EmitOp::Int {
                        k,
                        const_v: None,
                        var_kind: 0,
                        conv,
                        flags: 0,
                        width: None,
                        prec: None,
                    } if matches!(*conv, b'd' | b'i' | b'u') => {
                        sops.push(SimpleEmitOp::PlainInt(*k, *conv == b'u'));
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if append_nl {
                    sops.push(SimpleEmitOp::Byte(b'\n'));
                }
                Some(sops)
            } else {
                None
            }
        } else {
            None
        };

        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut num_tmp = String::with_capacity(64);
        let mut spans = [(0usize, 0usize); 16];
        let mut split_spans = [(0usize, 0usize); 16];
        let mut total_nr: u64 = init_nr;
        let mut cur_fnr: u64 = 0;

        let mut process_line = |line: &[u8], nr: u64, fnr: u64, skip_cond: bool, out_buf: &mut Vec<u8>| {
            let mut count = 0usize;
            let mut split_pos = 0usize;
            let mut split_eof = line.is_empty();
            if !skip_cond {
                if cond_k > 0 {
                    split_fields_to(
                        line,
                        fs_byte,
                        cond_k,
                        &mut spans,
                        &mut count,
                        &mut split_pos,
                        &mut split_eof,
                    );
                }
                match &cond {
                    FastCond::Always => {}
                    FastCond::NrCmp(op, y, swap, is_fnr) => {
                        let x = if *is_fnr { fnr as f64 } else { nr as f64 };
                        let hit = if *swap { cmp_num(op, *y, x) } else { cmp_num(op, x, *y) };
                        if !hit { return; }
                    }
                    FastCond::NrRange(lo, hi, lo_inc, hi_inc) => {
                        let x = nr as f64;
                        let ok_lo = if *lo_inc { x >= *lo } else { x > *lo };
                        let ok_hi = if *hi_inc { x <= *hi } else { x < *hi };
                        if !(ok_lo && ok_hi) { return; }
                    }
                    FastCond::NfCmp(op, y, swap) => {
                        let nf: usize = if line.is_empty() {
                            0
                        } else if fs_byte == b' ' {
                            let mut n = 0usize;
                            let mut pos = 0usize;
                            while pos < line.len() {
                                while pos < line.len() && matches!(line[pos], b' ' | b'\t' | b'\n') {
                                    pos += 1;
                                }
                                if pos >= line.len() { break; }
                                n += 1;
                                match memchr::memchr3(b' ', b'\t', b'\n', &line[pos..]) {
                                    Some(rel) => pos += rel + 1,
                                    None => break,
                                }
                            }
                            n
                        } else {
                            1 + memchr::memchr_iter(fs_byte, line).count()
                        };
                        let x = nf as f64;
                        let hit = if *swap { cmp_num(op, *y, x) } else { cmp_num(op, x, *y) };
                        if !hit { return; }
                    }
                    FastCond::LenCmp(lk, op, y, swap) => {
                        let fb = if *lk == 0 {
                            line
                        } else if *lk <= count {
                            let (s, e) = spans[*lk - 1];
                            &line[s..e]
                        } else {
                            b""
                        };
                        let len = if fb.is_ascii() {
                            fb.len()
                        } else if let Ok(s) = std::str::from_utf8(fb) {
                            s.chars().count()
                        } else {
                            let s = bytes_to_string(fb.to_vec());
                            crate::shell::logical_char_count(&s)
                        };
                        let x = len as f64;
                        let hit = if *swap { cmp_num(op, *y, x) } else { cmp_num(op, x, *y) };
                        if !hit { return; }
                    }
                    FastCond::StrEq(fi, lit, neg) => {
                        let fb = if *fi < count {
                            let (s, e) = spans[*fi];
                            &line[s..e]
                        } else {
                            b""
                        };
                        if (fb == *lit) == *neg {
                            return;
                        }
                    }
                    FastCond::NumCmp(fi, op, y, y_str, swap) => {
                        let fb = if *fi < count {
                            let (s, e) = spans[*fi];
                            &line[s..e]
                        } else {
                            b""
                        };
                        if !eval_fast_num_cmp(fb, op, *y, y_str.as_str(), *swap) {
                            return;
                        }
                    }
                    FastCond::FieldRegex(ki, re, neg) => {
                        let fb = if *ki == 0 {
                            line
                        } else if *ki <= count {
                            let (s, e) = spans[*ki - 1];
                            &line[s..e]
                        } else {
                            b""
                        };
                        if re.is_match(fb) == *neg {
                            return;
                        }
                    }
                }
            }
            if max_k > count {
                split_fields_to(
                    line,
                    fs_byte,
                    max_k,
                    &mut spans,
                    &mut count,
                    &mut split_pos,
                    &mut split_eof,
                );
            }
            let get_f = |k: usize| -> &[u8] {
                if k == 0 {
                    line
                } else if k <= count {
                    let (s, e) = spans[k - 1];
                    &line[s..e]
                } else {
                    b""
                }
            };
            let mut split_count: usize = 0;
            let mut split_src: &[u8] = b"";
            if let Some((src_k, _, ref sep, _)) = field_split {
                split_src = get_f(src_k);
                if !split_src.is_empty() {
                    let lim = if uses_split_count { usize::MAX } else { max_split_k };
                    if lim > 0 {
                        match sep {
                            SplitSep::Ws => {
                                let mut pos = 0usize;
                                while split_count < lim && pos < split_src.len() {
                                    while pos < split_src.len() && matches!(split_src[pos], b' ' | b'\t' | b'\n') {
                                        pos += 1;
                                    }
                                    if pos >= split_src.len() {
                                        break;
                                    }
                                    let s = pos;
                                    match memchr::memchr3(b' ', b'\t', b'\n', &split_src[s..]) {
                                        Some(rel) => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (s, s + rel);
                                            }
                                            split_count += 1;
                                            pos = s + rel + 1;
                                        }
                                        None => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (s, split_src.len());
                                            }
                                            split_count += 1;
                                            break;
                                        }
                                    }
                                }
                            }
                            SplitSep::Byte(sb) => {
                                let mut pos = 0usize;
                                while split_count < lim {
                                    match memchr::memchr(*sb, &split_src[pos..]) {
                                        Some(rel) => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (pos, pos + rel);
                                            }
                                            split_count += 1;
                                            pos += rel + 1;
                                        }
                                        None => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (pos, split_src.len());
                                            }
                                            split_count += 1;
                                            break;
                                        }
                                    }
                                }
                            }
                            SplitSep::Lit(lit) => {
                                let finder = field_split_finder.as_ref().unwrap();
                                let mut pos = 0usize;
                                while split_count < lim {
                                    match finder.find(&split_src[pos..]) {
                                        Some(rel) => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (pos, pos + rel);
                                            }
                                            split_count += 1;
                                            pos += rel + lit.len();
                                        }
                                        None => {
                                            if split_count < max_split_k {
                                                split_spans[split_count] = (pos, split_src.len());
                                            }
                                            split_count += 1;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let parse_fast_f64 = |fb: &[u8]| -> f64 {
                if !fb.is_empty() && fb.len() <= 15 && fb[0].is_ascii_digit() && fb[1..].iter().all(u8::is_ascii_digit) {
                    let mut v = 0u64;
                    for &b in fb {
                        v = v * 10 + (b - b'0') as u64;
                    }
                    v as f64
                } else if fb.len() >= 2
                    && fb.len() <= 16
                    && fb[0] == b'-'
                    && fb[1].is_ascii_digit()
                    && fb[2..].iter().all(u8::is_ascii_digit)
                {
                    let mut v = 0u64;
                    for &b in &fb[1..] {
                        v = v * 10 + (b - b'0') as u64;
                    }
                    -(v as f64)
                } else {
                    str_to_num(std::str::from_utf8(fb).unwrap_or(""))
                }
            };
            let emit_num_fast = |res: f64, use_ofmt: bool, out_buf: &mut Vec<u8>| {
                if res == 0.0 {
                    out_buf.push(b'0');
                } else if res.is_finite() && res == res.trunc() && res.abs() < 9e18 {
                    let iv = res as i64;
                    let mut nb = [0u8; 24];
                    if iv < 0 {
                        out_buf.push(b'-');
                        out_buf.extend_from_slice(fmt_u64_stack(iv.unsigned_abs(), b'u', &mut nb).as_bytes());
                    } else {
                        out_buf.extend_from_slice(fmt_u64_stack(iv as u64, b'u', &mut nb).as_bytes());
                    }
                } else {
                    let fmt_s = if use_ofmt { ofmt.as_str() } else { convfmt.as_str() };
                    out_buf.extend_from_slice(fmt_num(res, fmt_s).as_bytes());
                }
            };
            let emit_arith = |k: usize, op_code: u8, c: f64, lhs_is_const: bool, use_ofmt: bool, out_buf: &mut Vec<u8>| {
                let x = parse_fast_f64(get_f(k));
                let (a, b) = if lhs_is_const { (c, x) } else { (x, c) };
                let res = match op_code {
                    0 => a + b,
                    1 => a - b,
                    2 => a * b,
                    3 => a / b,
                    _ => a % b,
                };
                emit_num_fast(res, use_ofmt, out_buf);
            };
            let emit_bin_field = |k1: usize, op_code: u8, k2: usize, use_ofmt: bool, out_buf: &mut Vec<u8>| {
                let a = parse_fast_f64(get_f(k1));
                let b = parse_fast_f64(get_f(k2));
                let res = match op_code {
                    0 => a + b,
                    1 => a - b,
                    _ => a * b,
                };
                emit_num_fast(res, use_ofmt, out_buf);
            };
            if let Some((rk, ref rops)) = field_rewrite {
                let emit_rops = |out_buf: &mut Vec<u8>| {
                    for op in rops {
                        match op {
                            EmitOp::Lit(b) => out_buf.extend_from_slice(b),
                            EmitOp::Field(k) => out_buf.extend_from_slice(get_f(*k)),
                            EmitOp::FieldArith(k, oc, c, lic, uo) => emit_arith(*k, *oc, *c, *lic, *uo, out_buf),
                            EmitOp::FieldBinField(k1, oc, k2, uo) => emit_bin_field(*k1, *oc, *k2, *uo, out_buf),
                            EmitOp::Nr => {
                                let mut nb = [0u8; 24];
                                out_buf.extend_from_slice(fmt_u64_stack(nr, b'u', &mut nb).as_bytes());
                            }
                            EmitOp::Fnr => {
                                let mut nb = [0u8; 24];
                                out_buf.extend_from_slice(fmt_u64_stack(fnr, b'u', &mut nb).as_bytes());
                            }
                            EmitOp::SubstrEmpty => {}
                            EmitOp::Substr(k, skip, len_opt) => {
                                let fb = get_f(*k);
                                if fb.is_ascii() {
                                    if *skip < fb.len() {
                                        let end = match len_opt {
                                            Some(l) => skip.saturating_add(*l).min(fb.len()),
                                            None => fb.len(),
                                        };
                                        out_buf.extend_from_slice(&fb[*skip..end]);
                                    }
                                } else if let Ok(s) = std::str::from_utf8(fb) {
                                    let take = len_opt.unwrap_or(usize::MAX);
                                    for ch in s.chars().skip(*skip).take(take) {
                                        let mut enc = [0u8; 4];
                                        out_buf.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                                    }
                                } else {
                                    let s = bytes_to_string(fb.to_vec());
                                    let take = len_opt.unwrap_or(usize::MAX);
                                    let sub = crate::shell::logical_char_slice(&s, *skip, take);
                                    let raw = crate::shell::decode_raw_bytes(&sub);
                                    out_buf.extend_from_slice(raw.as_ref());
                                }
                            }
                            EmitOp::Lower(k) => {
                                let fb = get_f(*k);
                                if fb.is_ascii() {
                                    let start = out_buf.len();
                                    out_buf.extend_from_slice(fb);
                                    out_buf[start..].make_ascii_lowercase();
                                } else if let Ok(s) = std::str::from_utf8(fb) {
                                    out_buf.extend_from_slice(s.to_lowercase().as_bytes());
                                } else {
                                    let start = out_buf.len();
                                    out_buf.extend_from_slice(fb);
                                    out_buf[start..].make_ascii_lowercase();
                                }
                            }
                            EmitOp::Upper(k) => {
                                let fb = get_f(*k);
                                if fb.is_ascii() {
                                    let start = out_buf.len();
                                    out_buf.extend_from_slice(fb);
                                    out_buf[start..].make_ascii_uppercase();
                                } else if let Ok(s) = std::str::from_utf8(fb) {
                                    out_buf.extend_from_slice(s.to_uppercase().as_bytes());
                                } else {
                                    let start = out_buf.len();
                                    out_buf.extend_from_slice(fb);
                                    out_buf[start..].make_ascii_uppercase();
                                }
                            }
                            EmitOp::Len(k) => {
                                let fb = get_f(*k);
                                let n = if fb.is_ascii() {
                                    fb.len()
                                } else if let Ok(s) = std::str::from_utf8(fb) {
                                    s.chars().count()
                                } else {
                                    let s = bytes_to_string(fb.to_vec());
                                    crate::shell::logical_char_count(&s)
                                };
                                let mut nb = [0u8; 24];
                                out_buf.extend_from_slice(fmt_u64_stack(n as u64, b'u', &mut nb).as_bytes());
                            }
                            EmitOp::SplitElem(_) | EmitOp::SplitCount | EmitOp::Int { .. } | EmitOp::Float { .. } => {}
                        }
                    }
                };
                if fs_byte != b' ' && ofs_bytes.len() == 1 && ofs_bytes[0] == fs_byte && rk <= count {
                    let (s, e) = spans[rk - 1];
                    out_buf.extend_from_slice(&line[..s]);
                    emit_rops(out_buf);
                    out_buf.extend_from_slice(&line[e..]);
                } else {
                    let mut fi = 0usize;
                    if !line.is_empty() {
                        if fs_byte == b' ' {
                            let mut pos = 0usize;
                            while pos < line.len() {
                                while pos < line.len() && matches!(line[pos], b' ' | b'\t' | b'\n') {
                                    pos += 1;
                                }
                                if pos >= line.len() {
                                    break;
                                }
                                let s = pos;
                                let e = memchr::memchr3(b' ', b'\t', b'\n', &line[s..]).map_or(line.len(), |r| s + r);
                                fi += 1;
                                if fi > 1 {
                                    out_buf.extend_from_slice(&ofs_bytes);
                                }
                                if fi == rk {
                                    emit_rops(out_buf);
                                } else {
                                    out_buf.extend_from_slice(&line[s..e]);
                                }
                                pos = if e < line.len() { e + 1 } else { line.len() };
                            }
                        } else {
                            let mut pos = 0usize;
                            loop {
                                let rel = memchr::memchr(fs_byte, &line[pos..]);
                                let e = rel.map_or(line.len(), |r| pos + r);
                                fi += 1;
                                if fi > 1 {
                                    out_buf.extend_from_slice(&ofs_bytes);
                                }
                                if fi == rk {
                                    emit_rops(out_buf);
                                } else {
                                    out_buf.extend_from_slice(&line[pos..e]);
                                }
                                if rel.is_none() {
                                    break;
                                }
                                pos = e + 1;
                            }
                        }
                    }
                    while fi < rk {
                        fi += 1;
                        if fi > 1 {
                            out_buf.extend_from_slice(&ofs_bytes);
                        }
                        if fi == rk {
                            emit_rops(out_buf);
                        }
                    }
                }
                out_buf.push(b'\n');
                return;
            }
            for op in &ops {
                match op {
                    EmitOp::Lit(b) => {
                        if b.len() == 1 {
                            out_buf.push(b[0]);
                        } else {
                            out_buf.extend_from_slice(b);
                        }
                    }
                    EmitOp::FieldArith(k, oc, c, lic, uo) => emit_arith(*k, *oc, *c, *lic, *uo, out_buf),
                    EmitOp::FieldBinField(k1, oc, k2, uo) => emit_bin_field(*k1, *oc, *k2, *uo, out_buf),
                    EmitOp::SplitElem(k) => {
                        if *k <= split_count && *k <= max_split_k {
                            let (s, e) = split_spans[*k - 1];
                            out_buf.extend_from_slice(&split_src[s..e]);
                        }
                    }
                    EmitOp::SplitCount => {
                        let mut nb = [0u8; 24];
                        out_buf.extend_from_slice(fmt_u64_stack(split_count as u64, b'u', &mut nb).as_bytes());
                    }
                    EmitOp::Field(k) => {
                        let fb = get_f(*k);
                        if let Some((sub_k, ref lit, ref repl, global)) = field_sub {
                            if *k == sub_k {
                                let finder = field_sub_finder.as_ref().unwrap();
                                if global {
                                    let mut last = 0usize;
                                    for pos in finder.find_iter(fb) {
                                        out_buf.extend_from_slice(&fb[last..pos]);
                                        out_buf.extend_from_slice(repl);
                                        last = pos + lit.len();
                                    }
                                    out_buf.extend_from_slice(&fb[last..]);
                                } else if let Some(pos) = finder.find(fb) {
                                    out_buf.extend_from_slice(&fb[..pos]);
                                    out_buf.extend_from_slice(repl);
                                    out_buf.extend_from_slice(&fb[pos + lit.len()..]);
                                } else {
                                    out_buf.extend_from_slice(fb);
                                }
                                continue;
                            }
                        }
                        out_buf.extend_from_slice(fb);
                    }
                    EmitOp::Nr => {
                        let mut nb = [0u8; 24];
                        out_buf.extend_from_slice(fmt_u64_stack(nr, b'u', &mut nb).as_bytes());
                    }
                    EmitOp::Fnr => {
                        let mut nb = [0u8; 24];
                        out_buf.extend_from_slice(fmt_u64_stack(fnr, b'u', &mut nb).as_bytes());
                    }
                    EmitOp::SubstrEmpty => {}
                    EmitOp::Substr(k, skip, len_opt) => {
                        let fb = get_f(*k);
                        if fb.is_ascii() {
                            if *skip < fb.len() {
                                let end = match len_opt {
                                    Some(l) => skip.saturating_add(*l).min(fb.len()),
                                    None => fb.len(),
                                };
                                out_buf.extend_from_slice(&fb[*skip..end]);
                            }
                        } else if let Ok(s) = std::str::from_utf8(fb) {
                            let take = len_opt.unwrap_or(usize::MAX);
                            for ch in s.chars().skip(*skip).take(take) {
                                let mut enc = [0u8; 4];
                                out_buf.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                            }
                        } else {
                            let s = bytes_to_string(fb.to_vec());
                            let take = len_opt.unwrap_or(usize::MAX);
                            let sub = crate::shell::logical_char_slice(&s, *skip, take);
                            let raw = crate::shell::decode_raw_bytes(&sub);
                            out_buf.extend_from_slice(raw.as_ref());
                        }
                    }
                    EmitOp::Lower(k) => {
                        let fb = get_f(*k);
                        if fb.is_ascii() {
                            let start = out_buf.len();
                            out_buf.extend_from_slice(fb);
                            out_buf[start..].make_ascii_lowercase();
                        } else if let Ok(s) = std::str::from_utf8(fb) {
                            out_buf.extend_from_slice(s.to_lowercase().as_bytes());
                        } else {
                            let start = out_buf.len();
                            out_buf.extend_from_slice(fb);
                            out_buf[start..].make_ascii_lowercase();
                        }
                    }
                    EmitOp::Upper(k) => {
                        let fb = get_f(*k);
                        if fb.is_ascii() {
                            let start = out_buf.len();
                            out_buf.extend_from_slice(fb);
                            out_buf[start..].make_ascii_uppercase();
                        } else if let Ok(s) = std::str::from_utf8(fb) {
                            out_buf.extend_from_slice(s.to_uppercase().as_bytes());
                        } else {
                            let start = out_buf.len();
                            out_buf.extend_from_slice(fb);
                            out_buf[start..].make_ascii_uppercase();
                        }
                    }
                    EmitOp::Len(k) => {
                        let fb = get_f(*k);
                        let n = if fb.is_ascii() {
                            fb.len()
                        } else if let Ok(s) = std::str::from_utf8(fb) {
                            s.chars().count()
                        } else {
                            let s = bytes_to_string(fb.to_vec());
                            crate::shell::logical_char_count(&s)
                        };
                        let mut nb = [0u8; 24];
                        out_buf.extend_from_slice(fmt_u64_stack(n as u64, b'u', &mut nb).as_bytes());
                    }
                    EmitOp::Int { k, const_v, var_kind, conv, flags, width, prec } => {
                        if *var_kind != 0 {
                            let nv = match *var_kind {
                                1 => nr,
                                2 => fnr,
                                _ => split_count as u64,
                            };
                            if *flags == 0 && width.is_none() && prec.is_none() && matches!(*conv, b'd' | b'i' | b'u') {
                                let mut nb = [0u8; 24];
                                out_buf.extend_from_slice(fmt_u64_stack(nv, b'u', &mut nb).as_bytes());
                                continue;
                            }
                            num_tmp.clear();
                            push_int_formatted(&mut num_tmp, nv as f64, *conv, *flags, *width, *prec);
                            out_buf.extend_from_slice(num_tmp.as_bytes());
                            continue;
                        }
                        if const_v.is_none()
                            && *flags == 0
                            && width.is_none()
                            && prec.is_none()
                            && matches!(*conv, b'd' | b'i' | b'u')
                        {
                            emit_fast_plain_int(get_f(*k), *conv == b'u', out_buf);
                            continue;
                        }
                        let v = match const_v {
                            Some(n) => *n,
                            None => parse_fast_f64(get_f(*k)),
                        };
                        num_tmp.clear();
                        push_int_formatted(&mut num_tmp, v, *conv, *flags, *width, *prec);
                        out_buf.extend_from_slice(num_tmp.as_bytes());
                    }
                    EmitOp::Float { k, const_v, flags, width, prec } => {
                        let v = match const_v {
                            Some(n) => *n,
                            None => parse_fast_f64(get_f(*k)),
                        };
                        num_tmp.clear();
                        if !push_float_fixed_fast(&mut num_tmp, v, *flags, *width, *prec) {
                            let mut s = if v.is_infinite() {
                                "inf".to_string()
                            } else if v.is_nan() {
                                "nan".to_string()
                            } else {
                                format!("{:.*}", *prec, v.abs())
                            };
                            if (*flags & F_HASH) != 0 && *prec == 0 {
                                s.push('.');
                            }
                            let sign = if v < 0.0 {
                                "-"
                            } else if (*flags & F_PLUS) != 0 {
                                "+"
                            } else if (*flags & F_SPACE) != 0 {
                                " "
                            } else {
                                ""
                            };
                            let left = (*flags & F_MINUS) != 0;
                            let zero = (*flags & F_ZERO) != 0 && !left;
                            let pad = width.unwrap_or(0).saturating_sub(sign.len() + s.len());
                            if zero && v.is_finite() {
                                num_tmp.push_str(sign);
                                push_zeros(&mut num_tmp, pad);
                                num_tmp.push_str(&s);
                            } else if left {
                                num_tmp.push_str(sign);
                                num_tmp.push_str(&s);
                                push_spaces(&mut num_tmp, pad);
                            } else {
                                push_spaces(&mut num_tmp, pad);
                                num_tmp.push_str(sign);
                                num_tmp.push_str(&s);
                            }
                        }
                        out_buf.extend_from_slice(num_tmp.as_bytes());
                    }
                }
            }
            if append_nl {
                out_buf.push(b'\n');
            }
        };

        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {
                        cur_fnr = 0;
                    }
                    Ok(false) => break,
                    Err(Ctl::Exit(c)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        let _ = self.flush_out_buf();
                        return Some(c);
                    }
                    Err(Ctl::Err(e)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Some(2);
                    }
                    Err(_) => break,
                }
                if self.field_mode != 0
                    || self.icase()
                    || self.sget_slot(self.sp.rs).as_str() != "\n"
                    || self.sget_slot(self.sp.ors).as_str() != "\n"
                    || self.sget_slot(self.sp.fs).as_bytes() != [fs_byte]
                    || self.sget_slot(self.sp.ofs).as_bytes() != ofs_bytes.as_slice()
                {
                    if total_nr != init_nr {
                        self.globals.vals[self.sp.nr] = Cell::Scalar(Val::Num(total_nr as f64));
                        self.globals.vals[self.sp.fnr] = Cell::Scalar(Val::Num(cur_fnr as f64));
                    }
                    if !out_buf.is_empty() {
                        if let Some(w) = self.out.as_mut() {
                            if w.write_all(&out_buf).is_err() {
                                self.broken = true;
                                return Some(141);
                            }
                        }
                    }
                    return None;
                }
            }
            let cur = self.cur.as_mut().unwrap();
            if cur.pos < cur.pending.len() {
                if total_nr != init_nr {
                    self.globals.vals[self.sp.nr] = Cell::Scalar(Val::Num(total_nr as f64));
                    self.globals.vals[self.sp.fnr] = Cell::Scalar(Val::Num(cur_fnr as f64));
                }
                if !out_buf.is_empty() {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                }
                return None;
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let block = &avail[..last_nl + 1];
                                if let Some(ref sops) = simple_ops {
                                    let mut s_spans = [(0usize, 0usize); 16];
                                    let mut pos = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', block) {
                                        let line = &block[pos..nl];
                                        pos = nl + 1;
                                        let mut count = 0usize;
                                        let mut split_pos = 0usize;
                                        let mut split_eof = line.is_empty();
                                        if max_k > 0 {
                                            split_fields_to(
                                                line,
                                                fs_byte,
                                                max_k,
                                                &mut s_spans,
                                                &mut count,
                                                &mut split_pos,
                                                &mut split_eof,
                                            );
                                        }
                                        for sop in sops {
                                            match *sop {
                                                SimpleEmitOp::Lit(b) => out_buf.extend_from_slice(b),
                                                SimpleEmitOp::Byte(b) => out_buf.push(b),
                                                SimpleEmitOp::Field(k) => {
                                                    let fb = if k == 0 {
                                                        line
                                                    } else if k <= count {
                                                        let (s, e) = s_spans[k - 1];
                                                        &line[s..e]
                                                    } else {
                                                        b""
                                                    };
                                                    out_buf.extend_from_slice(fb);
                                                }
                                                SimpleEmitOp::PlainInt(k, is_u) => {
                                                    let fb = if k == 0 {
                                                        line
                                                    } else if k <= count {
                                                        let (s, e) = s_spans[k - 1];
                                                        &line[s..e]
                                                    } else {
                                                        b""
                                                    };
                                                    emit_fast_plain_int(fb, is_u, &mut out_buf);
                                                }
                                            }
                                        }
                                    }
                                } else if let Some((ref finder, skip_cond)) = block_prefilter {
                                    let mut scan = 0usize;
                                    while scan < block.len() {
                                        let Some(rel) = finder.find(&block[scan..]) else {
                                            break;
                                        };
                                        let hit = scan + rel;
                                        let ls = scan
                                            + memchr::memrchr(b'\n', &block[scan..hit])
                                                .map_or(0, |p| p + 1);
                                        let le = hit + memchr::memchr(b'\n', &block[hit..]).unwrap();
                                        process_line(&block[ls..le], 0, 0, skip_cond, &mut out_buf);
                                        scan = le + 1;
                                    }
                                } else {
                                    let mut pos = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', block) {
                                        total_nr += 1;
                                        cur_fnr += 1;
                                        process_line(&block[pos..nl], total_nr, cur_fnr, false, &mut out_buf);
                                        pos = nl + 1;
                                    }
                                }
                                Some(last_nl + 1)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        total_nr += 1;
                        cur_fnr += 1;
                        process_line(line, total_nr, cur_fnr, false, &mut out_buf);
                    }
                }
                if out_buf.len() >= 128 * 1024 {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                    out_buf.clear();
                }
            }
        }
        if !out_buf.is_empty() {
            if let Some(w) = self.out.as_mut() {
                if w.write_all(&out_buf).is_err() {
                    self.broken = true;
                    return Some(141);
                }
            }
        }
        let mut code = if self.open_err { 2 } else { 0 };
        if self.flush_out_buf().is_err() && code == 0 {
            code = 141;
        }
        Some(code)
    }

    fn has_pending_argv_assign(&mut self) -> bool {
        let argc = num_of(&self.get_var("ARGC"));
        let argc = if argc.is_finite() && argc > 0.0 { (argc as usize).min(1_000_000) } else { 0 };
        if self.argv_idx >= argc {
            return false;
        }
        let cf = self.convfmt();
        let Some(Cell::Array(arr)) = self.globals.get("ARGV") else {
            return false;
        };
        let b = arr.borrow();
        for idx in self.argv_idx..argc {
            let key = num_key_rc(idx);
            if let Some(v) = b.get_val(&key) {
                let s = str_of(&v, &cf);
                if !s.is_empty() && is_assign_operand(&s) {
                    return true;
                }
            }
        }
        false
    }

    /// Streaming 256 KiB chunked dedup fast path for `!seen[$0]++` / `!seen[$k]++`.
    #[inline(never)]
    fn try_fast_dedup(&mut self) -> Option<i32> {
        let prog = self.prog;
        if !prog.end.is_empty()
            || !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 1
            || self.cur.is_some()
            || self.has_pending_argv_assign()
        {
            return None;
        }
        if self.field_mode != 0
            || self.icase()
            || self.sget_slot(self.sp.rs).as_str() != "\n"
            || self.sget_slot(self.sp.ors).as_str() != "\n"
        {
            return None;
        }
        let fs_str = self.sget_slot(self.sp.fs);
        if fs_str.len() != 1 || fs_str.as_bytes()[0] >= 0x80 {
            return None;
        }
        let fs_byte = fs_str.as_bytes()[0];

        // Match pattern `!arr[$k]++` with default or `{print}` / `{print $0}` action.
        let Pattern::Expr(Expr::Not(inner)) = &prog.rules[0].0 else {
            return None;
        };
        let Expr::Incr(false, 1, target) = &**inner else {
            return None;
        };
        let Expr::Index(arr_name, idxs, _) = &**target else {
            return None;
        };
        if idxs.len() != 1
            || matches!(arr_name.as_str(), "ENVIRON" | "PROCINFO" | "ARGV" | "SYMTAB")
            || !matches!(self.globals.get(arr_name), None | Some(Cell::Untyped))
        {
            return None;
        }
        let Expr::Field(fe) = &idxs[0] else {
            return None;
        };
        let Expr::Num(kf) = **fe else {
            return None;
        };
        let key_k = kf as usize;
        if !(kf >= 0.0 && key_k <= 16 && (key_k as f64) == kf) {
            return None;
        }
        let action_ok = match &prog.rules[0].1 {
            None => true,
            Some(Stmt::Print(args, None)) => {
                args.is_empty()
                    || (args.len() == 1
                        && matches!(&args[0], Expr::Field(f) if matches!(&**f, Expr::Num(n) if *n == 0.0)))
            }
            Some(Stmt::Block(stmts)) if stmts.len() == 1 => match &stmts[0] {
                Stmt::Print(args, None) => {
                    args.is_empty()
                        || (args.len() == 1
                            && matches!(&args[0], Expr::Field(f) if matches!(&**f, Expr::Num(n) if *n == 0.0)))
                }
                _ => false,
            },
            _ => false,
        };
        if !action_ok {
            return None;
        }

        let mut seen: rustc_hash::FxHashSet<Box<[u8]>> = rustc_hash::FxHashSet::default();
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut spans = [(0usize, 0usize); 16];

        let mut process_line = |line: &[u8], out_buf: &mut Vec<u8>| {
            let key: &[u8] = if key_k == 0 {
                line
            } else {
                let mut count = 0usize;
                if !line.is_empty() {
                    if fs_byte == b' ' {
                        let mut pos = 0usize;
                        while count < key_k && pos < line.len() {
                            while pos < line.len() && matches!(line[pos], b' ' | b'\t' | b'\n') {
                                pos += 1;
                            }
                            if pos >= line.len() {
                                break;
                            }
                            let s = pos;
                            match memchr::memchr3(b' ', b'\t', b'\n', &line[s..]) {
                                Some(rel) => {
                                    spans[count] = (s, s + rel);
                                    count += 1;
                                    pos = s + rel + 1;
                                }
                                None => {
                                    spans[count] = (s, line.len());
                                    count += 1;
                                    break;
                                }
                            }
                        }
                    } else {
                        let mut pos = 0usize;
                        while count < key_k {
                            match memchr::memchr(fs_byte, &line[pos..]) {
                                Some(rel) => {
                                    spans[count] = (pos, pos + rel);
                                    count += 1;
                                    pos += rel + 1;
                                }
                                None => {
                                    spans[count] = (pos, line.len());
                                    count += 1;
                                    break;
                                }
                            }
                        }
                    }
                }
                if key_k <= count {
                    let (s, e) = spans[key_k - 1];
                    &line[s..e]
                } else {
                    b""
                }
            };
            if !seen.contains(key) {
                seen.insert(key.into());
                out_buf.extend_from_slice(line);
                out_buf.push(b'\n');
            }
        };

        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(Ctl::Err(e)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Some(2);
                    }
                    Err(_) => break,
                }
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let block = &avail[..last_nl + 1];
                                let mut pos = 0usize;
                                for nl in memchr::memchr_iter(b'\n', block) {
                                    process_line(&block[pos..nl], &mut out_buf);
                                    pos = nl + 1;
                                }
                                Some(last_nl + 1)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        process_line(line, &mut out_buf);
                    }
                }
                if out_buf.len() >= 128 * 1024 {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                    out_buf.clear();
                }
            }
        }
        if !out_buf.is_empty() {
            if let Some(w) = self.out.as_mut() {
                if w.write_all(&out_buf).is_err() {
                    self.broken = true;
                    return Some(141);
                }
            }
        }
        let mut code = if self.open_err { 2 } else { 0 };
        if self.flush_out_buf().is_err() && code == 0 {
            code = 141;
        }
        Some(code)
    }

    /// Streaming 256 KiB chunked two-file hash-join fast path for classic awk join idioms:
    /// `NR == FNR { a[$k1] = $v1; next } $k2 in a { print $0, a[$k2] }` (and anti-join
    /// `!($k2 in a) { print ... }`). Avoids per-line `String`/`Val`/`OrdMap` allocations.
    #[inline(never)]
    fn try_fast_hash_join(&mut self) -> Option<i32> {
        let prog = self.prog;
        if !prog.end.is_empty()
            || !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 2
            || self.cur.is_some()
            || self.has_pending_argv_assign()
        {
            return None;
        }
        if self.field_mode != 0
            || self.icase()
            || self.sget_slot(self.sp.rs).as_str() != "\n"
            || self.sget_slot(self.sp.ors).as_str() != "\n"
        {
            return None;
        }
        let init_nr = match &self.globals.vals[self.sp.nr] {
            Cell::Scalar(v) => num_of(v),
            _ => return None,
        };
        if init_nr != 0.0 {
            return None;
        }
        let fs_str = self.sget_slot(self.sp.fs);
        if fs_str.len() != 1 || fs_str.as_bytes()[0] >= 0x80 {
            return None;
        }
        let fs_byte = fs_str.as_bytes()[0];
        let ofs_bytes = self.sget_slot(self.sp.ofs).as_bytes().to_vec();

        let Pattern::Expr(Expr::Cmp("==", lhs0, rhs0)) = &prog.rules[0].0 else {
            return None;
        };
        let nr_eq_fnr = matches!(
            (&**lhs0, &**rhs0),
            (Expr::Var(a, _), Expr::Var(b, _))
                if (a == "NR" && b == "FNR") || (a == "FNR" && b == "NR")
        );
        if !nr_eq_fnr {
            return None;
        }
        let Some(Stmt::Block(b0)) = &prog.rules[0].1 else {
            return None;
        };
        if b0.len() != 2 || !matches!(b0[1], Stmt::Next) {
            return None;
        }
        let Stmt::Expr(Expr::Assign("=", lv0, rv0)) = &b0[0] else {
            return None;
        };
        let Expr::Index(arr_name, idxs0, _) = &**lv0 else {
            return None;
        };
        if idxs0.len() != 1 {
            return None;
        }
        if let Some(c) = self.globals.get(arr_name) {
            if !matches!(c, Cell::Untyped) {
                return None;
            }
        }
        let parse_fld = |e: &Expr| -> Option<usize> {
            let Expr::Field(fe) = e else { return None };
            let Expr::Num(kf) = **fe else { return None };
            let ki = kf as usize;
            if kf >= 0.0 && ki <= 16 && (ki as f64) == kf { Some(ki) } else { None }
        };
        let k1 = parse_fld(&idxs0[0])?;
        enum BuildVal<'a> {
            Field(usize),
            Const(&'a [u8]),
        }
        let mut const_val_buf: Vec<u8> = Vec::new();
        let build_val = match &**rv0 {
            e if parse_fld(e).is_some() => BuildVal::Field(parse_fld(e).unwrap()),
            Expr::Str(s) => BuildVal::Const(s.as_bytes()),
            Expr::Num(n) => {
                const_val_buf = fmt_num(*n, &self.convfmt()).into_bytes();
                BuildVal::Const(&[])
            }
            _ => return None,
        };
        let build_val_is_num = !const_val_buf.is_empty();
        let build_max_k = match build_val {
            BuildVal::Field(vk) => k1.max(vk),
            BuildVal::Const(_) => k1,
        };

        let (k2, negate) = match &prog.rules[1].0 {
            Pattern::Expr(Expr::In(idxs, an)) if an == arr_name && idxs.len() == 1 => {
                (parse_fld(&idxs[0])?, false)
            }
            Pattern::Expr(Expr::Not(inner)) => match &**inner {
                Expr::In(idxs, an) if an == arr_name && idxs.len() == 1 => {
                    (parse_fld(&idxs[0])?, true)
                }
                _ => return None,
            },
            _ => return None,
        };

        enum JoinEmit<'a> {
            Lit(&'a [u8]),
            Field(usize),
            JoinedVal,
        }
        fn push_join_ops<'a>(
            e: &'a Expr,
            arr_name: &str,
            k2: usize,
            negate: bool,
            probe_max_k: &mut usize,
            ops: &mut Vec<JoinEmit<'a>>,
        ) -> bool {
            match e {
                Expr::Str(s) => {
                    if !s.is_empty() {
                        ops.push(JoinEmit::Lit(s.as_bytes()));
                    }
                    true
                }
                Expr::Field(fe) => {
                    if let Expr::Num(kf) = **fe {
                        let ki = kf as usize;
                        if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                            if ki > *probe_max_k { *probe_max_k = ki; }
                            ops.push(JoinEmit::Field(ki));
                            return true;
                        }
                    }
                    false
                }
                Expr::Index(an, idxs, _) if !negate && an == arr_name && idxs.len() == 1 => {
                    if let Expr::Field(fe) = &idxs[0] {
                        if let Expr::Num(kf) = **fe {
                            let ki = kf as usize;
                            if kf >= 0.0 && ki == k2 && (ki as f64) == kf {
                                ops.push(JoinEmit::JoinedVal);
                                return true;
                            }
                        }
                    }
                    false
                }
                Expr::Concat(a, b) => {
                    push_join_ops(a, arr_name, k2, negate, probe_max_k, ops)
                        && push_join_ops(b, arr_name, k2, negate, probe_max_k, ops)
                }
                _ => false,
            }
        }
        let mut probe_max_k = k2;
        let mut ops: Vec<JoinEmit<'_>> = Vec::with_capacity(8);
        let stmt1 = match &prog.rules[1].1 {
            Some(Stmt::Block(st)) if st.len() == 1 => Some(&st[0]),
            Some(st) => Some(st),
            None => None,
        };
        match stmt1 {
            None => ops.push(JoinEmit::Field(0)),
            Some(Stmt::Print(args, None)) if args.is_empty() => ops.push(JoinEmit::Field(0)),
            Some(Stmt::Print(args, None)) => {
                for (idx, a) in args.iter().enumerate() {
                    if idx > 0 && !ofs_bytes.is_empty() {
                        ops.push(JoinEmit::Lit(&ofs_bytes));
                    }
                    if !push_join_ops(a, arr_name, k2, negate, &mut probe_max_k, &mut ops) {
                        return None;
                    }
                }
            }
            _ => return None,
        }

        let mut map: rustc_hash::FxHashMap<Box<[u8]>, Box<[u8]>> = rustc_hash::FxHashMap::default();
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut spans = [(0usize, 0usize); 16];
        let mut building = true;
        let mut total_nr = 0u64;

        let split_into = |line: &[u8], max_k: usize, spans: &mut [(usize, usize); 16]| -> usize {
            let mut count = 0usize;
            if max_k > 0 && !line.is_empty() {
                if fs_byte == b' ' {
                    let mut pos = 0usize;
                    while count < max_k && pos < line.len() {
                        while pos < line.len() && matches!(line[pos], b' ' | b'\t' | b'\n') {
                            pos += 1;
                        }
                        if pos >= line.len() { break; }
                        let s = pos;
                        match memchr::memchr3(b' ', b'\t', b'\n', &line[s..]) {
                            Some(rel) => {
                                spans[count] = (s, s + rel);
                                count += 1;
                                pos = s + rel + 1;
                            }
                            None => {
                                spans[count] = (s, line.len());
                                count += 1;
                                break;
                            }
                        }
                    }
                } else {
                    let mut pos = 0usize;
                    while count < max_k {
                        match memchr::memchr(fs_byte, &line[pos..]) {
                            Some(rel) => {
                                spans[count] = (pos, pos + rel);
                                count += 1;
                                pos += rel + 1;
                            }
                            None => {
                                spans[count] = (pos, line.len());
                                count += 1;
                                break;
                            }
                        }
                    }
                }
            }
            count
        };

        let mut handle_line = |line: &[u8], building: bool, out_buf: &mut Vec<u8>| {
            if building {
                let count = split_into(line, build_max_k, &mut spans);
                let get_f = |k: usize| -> &[u8] {
                    if k == 0 { line } else if k <= count { let (s, e) = spans[k - 1]; &line[s..e] } else { b"" }
                };
                let key = get_f(k1);
                let val: &[u8] = if build_val_is_num {
                    &const_val_buf
                } else {
                    match build_val {
                        BuildVal::Field(vk) => get_f(vk),
                        BuildVal::Const(c) => c,
                    }
                };
                if let Some(slot) = map.get_mut(key) {
                    *slot = val.into();
                } else {
                    map.insert(key.into(), val.into());
                }
            } else {
                let count = split_into(line, probe_max_k, &mut spans);
                let get_f = |k: usize| -> &[u8] {
                    if k == 0 { line } else if k <= count { let (s, e) = spans[k - 1]; &line[s..e] } else { b"" }
                };
                let found = map.get(get_f(k2));
                if negate {
                    if found.is_some() { return; }
                } else if found.is_none() {
                    return;
                }
                let jv = found.map(|b| b.as_ref()).unwrap_or(b"");
                for op in &ops {
                    match op {
                        JoinEmit::Lit(b) => out_buf.extend_from_slice(b),
                        JoinEmit::Field(k) => out_buf.extend_from_slice(get_f(*k)),
                        JoinEmit::JoinedVal => out_buf.extend_from_slice(jv),
                    }
                }
                out_buf.push(b'\n');
            }
        };

        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {
                        if total_nr > 0 {
                            building = false;
                        }
                    }
                    Ok(false) => break,
                    Err(Ctl::Err(e)) => {
                        if !out_buf.is_empty() {
                            if let Some(w) = self.out.as_mut() {
                                let _ = w.write_all(&out_buf);
                            }
                        }
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Some(2);
                    }
                    Err(_) => break,
                }
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let block = &avail[..last_nl + 1];
                                let mut pos = 0usize;
                                for nl in memchr::memchr_iter(b'\n', block) {
                                    total_nr += 1;
                                    handle_line(&block[pos..nl], building, &mut out_buf);
                                    pos = nl + 1;
                                }
                                Some(last_nl + 1)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        total_nr += 1;
                        handle_line(line, building, &mut out_buf);
                    }
                }
                if out_buf.len() >= 128 * 1024 {
                    if let Some(w) = self.out.as_mut() {
                        if w.write_all(&out_buf).is_err() {
                            self.broken = true;
                            return Some(141);
                        }
                    }
                    out_buf.clear();
                }
            }
        }
        if !out_buf.is_empty() {
            if let Some(w) = self.out.as_mut() {
                if w.write_all(&out_buf).is_err() {
                    self.broken = true;
                    return Some(141);
                }
            }
        }
        let mut code = if self.open_err { 2 } else { 0 };
        if self.flush_out_buf().is_err() && code == 0 {
            code = 141;
        }
        Some(code)
    }

    /// Streaming 256 KiB chunked scalar aggregation fast path for single-rule awk programs
    /// (`{s+=$3}`, `{s+=$3; n++}`, `{if($3>m) m=$3}`, `{if(NR==1 || $3<m) m=$3}`, with optional
    /// filter conditions like `NR > 1`, `$2 == "grp_7"`, `$2 ~ /re/`, `$3 > 50000`): avoids
    /// per-line `String` copies, full field splitting, and AST dispatch, populating scalar globals
    /// and final `NR`/`FNR`/`$0` before `END` runs.
    #[inline(never)]
    fn try_fast_scalar_agg(&mut self) -> Result<bool, i32> {
        let prog = self.prog;
        if !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 1
            || self.cur.is_some()
            || self.has_pending_argv_assign()
        {
            return Ok(false);
        }
        if self.field_mode != 0
            || self.icase()
            || self.sget_slot(self.sp.rs).as_str() != "\n"
        {
            return Ok(false);
        }
        let fs_str = self.sget_slot(self.sp.fs);
        if fs_str.len() != 1 || fs_str.as_bytes()[0] >= 0x80 {
            return Ok(false);
        }
        let fs_byte = fs_str.as_bytes()[0];
        let cf = self.convfmt();
        let Some(cond) = parse_fast_rule_cond(&prog.rules[0].0, &prog.regexes, &cf) else {
            return Ok(false);
        };
        let cond_k = cond.cond_k();
        let stmts: &[Stmt] = match &prog.rules[0].1 {
            Some(Stmt::Block(v)) if (1..=4).contains(&v.len()) => v.as_slice(),
            Some(st) => std::slice::from_ref(st),
            None => return Ok(false),
        };
        let is_safe_scalar = |name: &str| -> bool {
            !matches!(
                name,
                "NR" | "FNR" | "NF" | "FS" | "RS" | "OFS" | "ORS" | "OFMT" | "CONVFMT" | "SUBSEP"
                    | "FILENAME" | "ARGIND" | "ARGC" | "ARGV" | "ENVIRON" | "PROCINFO" | "SYMTAB"
                    | "RLENGTH" | "RSTART" | "IGNORECASE" | "BINMODE" | "FPAT" | "FIELDWIDTHS"
                    | "RT" | "ERRNO"
            ) && !matches!(self.globals.get(name), Some(Cell::Array(_)))
        };
        let parse_field_idx = |e: &Expr| -> Option<usize> {
            let Expr::Field(fe) = e else { return None };
            let Expr::Num(kf) = **fe else { return None };
            let ki = kf as usize;
            if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                Some(ki)
            } else {
                None
            }
        };
        enum ScalarOp<'a> {
            AddConst(&'a str, f64),
            AddField(&'a str, usize, f64),
            ExtField {
                name: &'a str,
                k: usize,
                is_max: bool,
                init_on_nr1: bool,
            },
        }
        let mut ops: Vec<ScalarOp<'_>> = Vec::with_capacity(stmts.len());
        let mut names_seen: Vec<&str> = Vec::with_capacity(stmts.len());
        let mut max_k = 0usize;
        let mut has_init_on_nr1 = false;
        for st in stmts {
            let op = match st {
                Stmt::Expr(Expr::Incr(_, dir, target)) => {
                    let Expr::Var(name, _) = &**target else { return Ok(false) };
                    ScalarOp::AddConst(name.as_str(), *dir as f64)
                }
                Stmt::Expr(Expr::Assign(op @ ("+=" | "-="), lhs, rhs)) => {
                    let Expr::Var(name, _) = &**lhs else { return Ok(false) };
                    let sign = if *op == "+=" { 1.0 } else { -1.0 };
                    match &**rhs {
                        Expr::Num(n) => ScalarOp::AddConst(name.as_str(), sign * *n),
                        other => match parse_field_idx(other) {
                            Some(vk) => {
                                max_k = max_k.max(vk);
                                ScalarOp::AddField(name.as_str(), vk, sign)
                            }
                            None => return Ok(false),
                        },
                    }
                }
                Stmt::If(if_cond, then_b, None) => {
                    let then_stmt = match &**then_b {
                        Stmt::Block(v) if v.len() == 1 => &v[0],
                        other => other,
                    };
                    let Stmt::Expr(Expr::Assign("=", lhs, rhs)) = then_stmt else { return Ok(false) };
                    let Expr::Var(mname, _) = &**lhs else { return Ok(false) };
                    let Some(fk) = parse_field_idx(rhs) else { return Ok(false) };
                    let parse_cmp = |ce: &Expr| -> Option<bool> {
                        let Expr::Cmp(cop, a, b) = ce else { return None };
                        if parse_field_idx(a) == Some(fk) && matches!(&**b, Expr::Var(v, _) if v == mname) {
                            match *cop {
                                ">" => Some(true),
                                "<" => Some(false),
                                _ => None,
                            }
                        } else if matches!(&**a, Expr::Var(v, _) if v == mname) && parse_field_idx(b) == Some(fk) {
                            match *cop {
                                "<" => Some(true),
                                ">" => Some(false),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    };
                    let is_nr_eq_1 = |ce: &Expr| -> bool {
                        matches!(
                            ce,
                            Expr::Cmp("==", a, b)
                                if (matches!(&**a, Expr::Var(v, _) if v == "NR") && matches!(&**b, Expr::Num(n) if *n == 1.0))
                                    || (matches!(&**b, Expr::Var(v, _) if v == "NR") && matches!(&**a, Expr::Num(n) if *n == 1.0))
                        )
                    };
                    let (is_max, init_on_nr1) = if let Some(im) = parse_cmp(if_cond) {
                        (im, false)
                    } else if let Expr::Or(a, b) = if_cond {
                        if is_nr_eq_1(a) {
                            let Some(im) = parse_cmp(b) else { return Ok(false) };
                            (im, true)
                        } else if is_nr_eq_1(b) {
                            let Some(im) = parse_cmp(a) else { return Ok(false) };
                            (im, true)
                        } else {
                            return Ok(false);
                        }
                    } else {
                        return Ok(false);
                    };
                    if init_on_nr1 {
                        has_init_on_nr1 = true;
                    }
                    max_k = max_k.max(fk);
                    ScalarOp::ExtField { name: mname.as_str(), k: fk, is_max, init_on_nr1 }
                }
                _ => return Ok(false),
            };
            let tname = match &op {
                ScalarOp::AddConst(n, _) | ScalarOp::AddField(n, _, _) | ScalarOp::ExtField { name: n, .. } => *n,
            };
            if !is_safe_scalar(tname) || names_seen.contains(&tname) {
                return Ok(false);
            }
            names_seen.push(tname);
            ops.push(op);
        }

        if matches!(cond, FastRuleCond::NrCmp(..)) || has_init_on_nr1 {
            let init_nr = match &self.globals.vals[self.sp.nr] {
                Cell::Scalar(v) => num_of(v),
                _ => return Ok(false),
            };
            let init_fnr = match &self.globals.vals[self.sp.fnr] {
                Cell::Scalar(v) => num_of(v),
                _ => return Ok(false),
            };
            if init_nr != 0.0 || init_fnr != 0.0 {
                return Ok(false);
            }
        }

        #[inline(always)]
        fn parse_fast_int(fb: &[u8]) -> Option<f64> {
            if !fb.is_empty() && fb.len() <= 15 {
                let (neg, digs) = if fb[0] == b'-' { (true, &fb[1..]) } else { (false, fb) };
                if !digs.is_empty() && digs.iter().all(u8::is_ascii_digit) {
                    let mut n = 0u64;
                    for &b in digs {
                        n = n * 10 + (b - b'0') as u64;
                    }
                    let f = n as f64;
                    return Some(if neg { -f } else { f });
                }
            }
            None
        }

        #[inline(always)]
        fn fast_parse_num(fb: &[u8]) -> f64 {
            if let Some(f) = parse_fast_int(fb) {
                return f;
            }
            std::str::from_utf8(fb).map_or(0.0, str_to_num)
        }

        struct ExtState {
            val: Val,
            cur_num: f64,
            is_num: bool,
            best_raw: Vec<u8>,
            raw_dirty: bool,
            mutated: bool,
        }

        enum OpState {
            Sum(f64),
            Ext(ExtState),
        }

        let mut states: Vec<OpState> = Vec::with_capacity(ops.len());
        for op in &ops {
            match op {
                ScalarOp::AddConst(name, _) | ScalarOp::AddField(name, _, _) => {
                    let init = match self.globals.get(name) {
                        Some(Cell::Scalar(v)) => num_of(v),
                        _ => 0.0,
                    };
                    states.push(OpState::Sum(init));
                }
                ScalarOp::ExtField { name, .. } => {
                    let init_val = match self.globals.get(name) {
                        Some(Cell::Scalar(v)) => v.clone(),
                        _ => Val::Uninit,
                    };
                    let is_num = matches!(init_val, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
                    let cur_num = if is_num { num_of(&init_val) } else { 0.0 };
                    states.push(OpState::Ext(ExtState {
                        val: init_val,
                        cur_num,
                        is_num,
                        best_raw: Vec::new(),
                        raw_dirty: false,
                        mutated: false,
                    }));
                }
            }
        }

        let block_prefilter = if !has_init_on_nr1 { cond.block_prefilter() } else { None };
        let mut spans = [(0usize, 0usize); 16];
        let mut total_nr: u64 = 0;
        let mut cur_fnr: u64 = 0;
        let mut matched_any = false;
        let mut last_line: Vec<u8> = Vec::new();
        let need_last_rec = stmts_use_record(&prog.end);

        let mut process_line = |line: &[u8], nr: u64, fnr: u64, skip_cond: bool| {
            let mut count = 0usize;
            let mut split_pos = 0usize;
            let mut split_eof = line.is_empty();
            if !skip_cond {
                if cond_k > 0 {
                    split_fields_to(
                        line,
                        fs_byte,
                        cond_k,
                        &mut spans,
                        &mut count,
                        &mut split_pos,
                        &mut split_eof,
                    );
                }
                if !cond.matches(line, &spans, count, nr, fnr) {
                    return;
                }
            }
            matched_any = true;
            if max_k > count {
                split_fields_to(
                    line,
                    fs_byte,
                    max_k,
                    &mut spans,
                    &mut count,
                    &mut split_pos,
                    &mut split_eof,
                );
            }
            let get_f = |k: usize| -> &[u8] {
                if k == 0 {
                    line
                } else if k <= count {
                    let (s, e) = spans[k - 1];
                    &line[s..e]
                } else {
                    b""
                }
            };
            for (op, st) in ops.iter().zip(states.iter_mut()) {
                match (op, st) {
                    (ScalarOp::AddConst(_, d), OpState::Sum(acc)) => {
                        *acc += *d;
                    }
                    (ScalarOp::AddField(_, k, sign), OpState::Sum(acc)) => {
                        *acc += *sign * fast_parse_num(get_f(*k));
                    }
                    (ScalarOp::ExtField { k, is_max, init_on_nr1, .. }, OpState::Ext(es)) => {
                        let fb = get_f(*k);
                        if let Some(f) = parse_fast_int(fb) {
                            if (*init_on_nr1 && nr == 1)
                                || (es.is_num && if *is_max { f > es.cur_num } else { f < es.cur_num })
                            {
                                es.cur_num = f;
                                es.is_num = true;
                                es.best_raw.clear();
                                es.best_raw.extend_from_slice(fb);
                                es.raw_dirty = true;
                                es.mutated = true;
                                continue;
                            }
                            if es.is_num {
                                continue;
                            }
                        }
                        // Cold path: non-integer field or non-numeric current extremum
                        if es.raw_dirty {
                            let bs = std::mem::take(&mut es.best_raw);
                            es.val = Val::StrNum(Rc::new(bytes_to_string(bs)), es.cur_num);
                            es.raw_dirty = false;
                        }
                        let fs_owned = bytes_to_string(fb.to_vec());
                        let fval = if let Some(x) = looks_numeric(&fs_owned) {
                            Val::StrNum(Rc::new(fs_owned), x)
                        } else {
                            Val::Str(Rc::new(fs_owned))
                        };
                        let take = if *init_on_nr1 && nr == 1 {
                            true
                        } else {
                            let f_num = matches!(fval, Val::StrNum(..));
                            let ord = if f_num && es.is_num {
                                num_of(&fval).partial_cmp(&es.cur_num).unwrap_or(std::cmp::Ordering::Equal)
                            } else {
                                str_of(&fval, &cf).cmp(&str_of(&es.val, &cf))
                            };
                            if *is_max {
                                ord == std::cmp::Ordering::Greater
                            } else {
                                ord == std::cmp::Ordering::Less
                            }
                        };
                        if take {
                            es.is_num = matches!(fval, Val::StrNum(..));
                            es.cur_num = if es.is_num { num_of(&fval) } else { 0.0 };
                            es.val = fval;
                            es.mutated = true;
                        }
                    }
                    _ => {}
                }
            }
        };

        let mut last_had_nl = false;
        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {
                        cur_fnr = 0;
                    }
                    Ok(false) => break,
                    Err(Ctl::Err(e)) => {
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Err(2);
                    }
                    Err(_) => break,
                }
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let block = &avail[..last_nl + 1];
                                if let Some((ref finder, skip_cond)) = block_prefilter {
                                    let lines = memchr::memchr_iter(b'\n', block).count() as u64;
                                    total_nr += lines;
                                    cur_fnr += lines;
                                    if need_last_rec {
                                        let ls = memchr::memrchr(b'\n', &block[..last_nl])
                                            .map_or(0, |p| p + 1);
                                        last_line.clear();
                                        last_line.extend_from_slice(&block[ls..last_nl]);
                                    }
                                    let mut scan = 0usize;
                                    while scan < block.len() {
                                        let Some(rel) = finder.find(&block[scan..]) else {
                                            break;
                                        };
                                        let hit = scan + rel;
                                        let ls = scan
                                            + memchr::memrchr(b'\n', &block[scan..hit])
                                                .map_or(0, |p| p + 1);
                                        let le = hit + memchr::memchr(b'\n', &block[hit..]).unwrap();
                                        process_line(&block[ls..le], 0, 0, skip_cond);
                                        scan = le + 1;
                                    }
                                } else {
                                    let mut pos = 0usize;
                                    let mut last_s = 0usize;
                                    let mut last_e = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', block) {
                                        total_nr += 1;
                                        cur_fnr += 1;
                                        process_line(&block[pos..nl], total_nr, cur_fnr, false);
                                        last_s = pos;
                                        last_e = nl;
                                        pos = nl + 1;
                                    }
                                    if need_last_rec && pos > 0 {
                                        last_line.clear();
                                        last_line.extend_from_slice(&block[last_s..last_e]);
                                    }
                                }
                                last_had_nl = true;
                                Some(last_nl + 1)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        last_had_nl = had_nl;
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        total_nr += 1;
                        cur_fnr += 1;
                        process_line(line, total_nr, cur_fnr, false);
                        if need_last_rec {
                            last_line.clear();
                            last_line.extend_from_slice(line);
                        }
                    }
                }
            }
        }
        if total_nr > 0 {
            self.globals.vals[self.sp.nr] = Cell::Scalar(Val::Num(total_nr as f64));
            self.globals.vals[self.sp.fnr] = Cell::Scalar(Val::Num(cur_fnr as f64));
            self.globals.vals[self.sp.rt] = Cell::Scalar(val_str(if last_had_nl { "\n".to_string() } else { String::new() }));
            if matched_any {
                for (op, st) in ops.iter().zip(states.into_iter()) {
                    match (op, st) {
                        (ScalarOp::AddConst(name, _) | ScalarOp::AddField(name, _, _), OpState::Sum(acc)) => {
                            self.set_var(name, Val::Num(acc));
                        }
                        (ScalarOp::ExtField { name, .. }, OpState::Ext(es)) => {
                            if es.mutated {
                                let v = if es.raw_dirty {
                                    Val::StrNum(Rc::new(bytes_to_string(es.best_raw)), es.cur_num)
                                } else {
                                    es.val
                                };
                                self.set_var(name, v);
                            }
                        }
                        _ => {}
                    }
                }
            }
            if need_last_rec {
                self.set_record(bytes_to_string(last_line));
            }
        }
        Ok(true)
    }

    /// Streaming 256 KiB chunked group-by aggregation fast path for single-rule awk programs
    /// (`{s[$k]+=$v}`, `{s[$k]-=$v}`, `{s[$k]++}`, `{s[$k]+=CONST}`, optional filter conditions
    /// like `$3 > 50000` / `$2 ~ /pat/` / `NR > 1`, and multi-array same-key blocks like
    /// `{s[$k]+=$v; c[$k]++}`): avoids per-line `String` record/key/value allocations, then
    /// populates the awk arrays and final `NR`/`FNR`/`$0` before `END` runs.
    #[inline(never)]
    fn try_fast_group_agg(&mut self) -> Result<bool, i32> {
        let prog = self.prog;
        if !prog.beginfile.is_empty()
            || !prog.endfile.is_empty()
            || prog.rules.len() != 1
            || self.cur.is_some()
            || self.has_pending_argv_assign()
        {
            return Ok(false);
        }
        if self.field_mode != 0
            || self.icase()
            || self.sget_slot(self.sp.rs).as_str() != "\n"
        {
            return Ok(false);
        }
        let fs_str = self.sget_slot(self.sp.fs);
        if fs_str.len() != 1 || fs_str.as_bytes()[0] >= 0x80 {
            return Ok(false);
        }
        let fs_byte = fs_str.as_bytes()[0];
        let convfmt = self.convfmt();
        let Some(cond) = parse_fast_rule_cond(&prog.rules[0].0, &prog.regexes, &convfmt) else {
            return Ok(false);
        };
        if matches!(cond, FastRuleCond::NrCmp(..)) {
            let init_nr = match &self.globals.vals[self.sp.nr] {
                Cell::Scalar(v) => num_of(v),
                _ => return Ok(false),
            };
            let init_fnr = match &self.globals.vals[self.sp.fnr] {
                Cell::Scalar(v) => num_of(v),
                _ => return Ok(false),
            };
            if init_nr != 0.0 || init_fnr != 0.0 {
                return Ok(false);
            }
        }
        let cond_k = cond.cond_k();
        let stmts: &[Stmt] = match &prog.rules[0].1 {
            Some(Stmt::Block(v)) if (1..=3).contains(&v.len()) => v.as_slice(),
            Some(st) => std::slice::from_ref(st),
            None => return Ok(false),
        };
        let parse_field_idx = |e: &Expr| -> Option<usize> {
            let Expr::Field(fe) = e else { return None };
            let Expr::Num(kf) = **fe else { return None };
            let ki = kf as usize;
            if kf >= 0.0 && ki <= 16 && (ki as f64) == kf {
                Some(ki)
            } else {
                None
            }
        };
        #[derive(Clone, Copy)]
        enum AggVal {
            Const(f64),
            Field(usize, f64), // (field_idx, sign: +1.0 or -1.0)
            MinMaxField(usize, bool), // (field_idx, is_max)
        }
        let mut key_k_opt: Option<usize> = None;
        let mut arr_names: Vec<&str> = Vec::with_capacity(stmts.len());
        let mut agg_vals: [AggVal; 3] = [AggVal::Const(0.0); 3];
        let mut max_k = cond_k;
        for (si, st) in stmts.iter().enumerate() {
            let (arr_name, kk, av): (&str, usize, AggVal) = match st {
                Stmt::If(cond, then_st, None) => {
                    let assign_st = match &**then_st {
                        Stmt::Block(v) if v.len() == 1 => &v[0],
                        other => other,
                    };
                    let Stmt::Expr(Expr::Assign("=", lhs, rhs)) = assign_st else { return Ok(false) };
                    let Expr::Index(name, idxs, _) = &**lhs else { return Ok(false) };
                    if idxs.len() != 1 { return Ok(false); }
                    let Some(kk) = parse_field_idx(&idxs[0]) else { return Ok(false) };
                    let Some(vk) = parse_field_idx(rhs) else { return Ok(false) };
                    let Expr::Or(c_lhs, c_rhs) = unwrap_grp(cond) else { return Ok(false) };
                    let Expr::Not(not_in) = unwrap_grp(c_lhs) else { return Ok(false) };
                    let Expr::In(in_idxs, in_name) = unwrap_grp(not_in) else { return Ok(false) };
                    if in_name != name || in_idxs.len() != 1 || parse_field_idx(&in_idxs[0]) != Some(kk) {
                        return Ok(false);
                    }
                    let Expr::Cmp(cop, ca, cb) = unwrap_grp(c_rhs) else { return Ok(false) };
                    let is_same_arr_elem = |e: &Expr| -> bool {
                        matches!(e, Expr::Index(n2, i2, _) if n2 == name && i2.len() == 1 && parse_field_idx(&i2[0]) == Some(kk))
                    };
                    let is_max = if parse_field_idx(ca) == Some(vk) && is_same_arr_elem(cb) {
                        match *cop {
                            ">" => true,
                            "<" => false,
                            _ => return Ok(false),
                        }
                    } else if is_same_arr_elem(ca) && parse_field_idx(cb) == Some(vk) {
                        match *cop {
                            "<" => true,
                            ">" => false,
                            _ => return Ok(false),
                        }
                    } else {
                        return Ok(false);
                    };
                    (name.as_str(), kk, AggVal::MinMaxField(vk, is_max))
                }
                Stmt::Expr(expr) => match expr {
                    Expr::Incr(_, dir, target) => {
                        let Expr::Index(name, idxs, _) = &**target else { return Ok(false) };
                        if idxs.len() != 1 { return Ok(false); }
                        let Some(kk) = parse_field_idx(&idxs[0]) else { return Ok(false) };
                        (name.as_str(), kk, AggVal::Const(*dir as f64))
                    }
                    Expr::Assign(op @ ("+=" | "-="), lhs, rhs) => {
                        let Expr::Index(name, idxs, _) = &**lhs else { return Ok(false) };
                        if idxs.len() != 1 { return Ok(false); }
                        let Some(kk) = parse_field_idx(&idxs[0]) else { return Ok(false) };
                        let sign = if *op == "+=" { 1.0 } else { -1.0 };
                        let av = match &**rhs {
                            Expr::Num(n) => AggVal::Const(sign * *n),
                            other => match parse_field_idx(other) {
                                Some(vk) => AggVal::Field(vk, sign),
                                None => return Ok(false),
                            },
                        };
                        (name.as_str(), kk, av)
                    }
                    _ => return Ok(false),
                },
                _ => return Ok(false),
            };
            if let Some(prev_k) = key_k_opt {
                if prev_k != kk {
                    return Ok(false);
                }
            } else {
                key_k_opt = Some(kk);
            }
            if matches!(arr_name, "ENVIRON" | "PROCINFO" | "ARGV" | "SYMTAB")
                || !matches!(self.globals.get(arr_name), None | Some(Cell::Untyped))
                || arr_names.contains(&arr_name)
            {
                return Ok(false);
            }
            arr_names.push(arr_name);
            agg_vals[si] = av;
            max_k = max_k.max(kk);
            match av {
                AggVal::Field(vk, _) | AggVal::MinMaxField(vk, _) => max_k = max_k.max(vk),
                AggVal::Const(_) => {}
            }
        }
        let key_k = key_k_opt.unwrap();
        let n_ops = arr_names.len();

        #[inline(always)]
        fn fast_parse_num(fb: &[u8]) -> f64 {
            if !fb.is_empty() && fb.len() <= 15 {
                let (neg, digs) = if fb[0] == b'-' { (true, &fb[1..]) } else { (false, fb) };
                if !digs.is_empty() && digs.iter().all(u8::is_ascii_digit) {
                    let mut n = 0u64;
                    for &b in digs {
                        n = n * 10 + (b - b'0') as u64;
                    }
                    let f = n as f64;
                    return if neg { -f } else { f };
                }
            }
            std::str::from_utf8(fb).map_or(0.0, str_to_num)
        }
        #[inline(always)]
        fn fast_parse_num_opt(fb: &[u8]) -> Option<f64> {
            if !fb.is_empty() && fb.len() <= 15 {
                let (neg, digs) = if fb[0] == b'-' { (true, &fb[1..]) } else { (false, fb) };
                if !digs.is_empty() && digs.iter().all(u8::is_ascii_digit) {
                    let mut n = 0u64;
                    for &b in digs {
                        n = n * 10 + (b - b'0') as u64;
                    }
                    let f = n as f64;
                    return Some(if neg { -f } else { f });
                }
            }
            std::str::from_utf8(fb).ok().and_then(looks_numeric)
        }

        enum GrpSlot {
            Unset,
            Num(f64),
            StrNum(Box<[u8]>, f64),
            Str(Box<[u8]>),
        }

        let block_prefilter = cond.block_prefilter();
        let mut entries: Vec<(Box<[u8]>, [GrpSlot; 3])> = Vec::new();
        let mut idx_map: rustc_hash::FxHashMap<Box<[u8]>, usize> = rustc_hash::FxHashMap::default();
        let mut spans = [(0usize, 0usize); 16];
        let mut total_nr: u64 = 0;
        let mut cur_fnr: u64 = 0;
        let mut last_line: Vec<u8> = Vec::new();
        let need_last_rec = stmts_use_record(&prog.end);

        let mut process_line = |line: &[u8], nr: u64, fnr: u64, skip_cond: bool| {
            let mut count = 0usize;
            let mut split_pos = 0usize;
            let mut split_eof = line.is_empty();
            if !skip_cond {
                if cond_k > 0 {
                    split_fields_to(
                        line,
                        fs_byte,
                        cond_k,
                        &mut spans,
                        &mut count,
                        &mut split_pos,
                        &mut split_eof,
                    );
                }
                if !cond.matches(line, &spans, count, nr, fnr) {
                    return;
                }
            }
            if max_k > count {
                split_fields_to(
                    line,
                    fs_byte,
                    max_k,
                    &mut spans,
                    &mut count,
                    &mut split_pos,
                    &mut split_eof,
                );
            }
            let get_f = |k: usize| -> &[u8] {
                if k == 0 {
                    line
                } else if k <= count {
                    let (s, e) = spans[k - 1];
                    &line[s..e]
                } else {
                    b""
                }
            };
            let key = get_f(key_k);
            let pos = if let Some(&p) = idx_map.get(key) {
                p
            } else {
                let boxed: Box<[u8]> = key.into();
                let p = entries.len();
                idx_map.insert(boxed.clone(), p);
                entries.push((boxed, [GrpSlot::Unset, GrpSlot::Unset, GrpSlot::Unset]));
                p
            };
            let accs = &mut entries[pos].1;
            for si in 0..n_ops {
                match agg_vals[si] {
                    AggVal::Const(c) => {
                        match &mut accs[si] {
                            GrpSlot::Num(v) => *v += c,
                            slot => *slot = GrpSlot::Num(c),
                        }
                    }
                    AggVal::Field(vk, sign) => {
                        let delta = sign * fast_parse_num(get_f(vk));
                        match &mut accs[si] {
                            GrpSlot::Num(v) => *v += delta,
                            slot => *slot = GrpSlot::Num(delta),
                        }
                    }
                    AggVal::MinMaxField(vk, is_max) => {
                        let fb = get_f(vk);
                        let new_num = fast_parse_num_opt(fb);
                        match &mut accs[si] {
                            GrpSlot::Unset => {
                                accs[si] = match new_num {
                                    Some(n) => GrpSlot::StrNum(fb.into(), n),
                                    None => GrpSlot::Str(fb.into()),
                                };
                            }
                            GrpSlot::StrNum(cur_b, cur_n) => {
                                if let Some(nn) = new_num {
                                    if (is_max && nn > *cur_n) || (!is_max && nn < *cur_n) {
                                        *cur_b = fb.into();
                                        *cur_n = nn;
                                    }
                                } else {
                                    let ord = fb.cmp(cur_b.as_ref());
                                    if (is_max && ord.is_gt()) || (!is_max && ord.is_lt()) {
                                        accs[si] = GrpSlot::Str(fb.into());
                                    }
                                }
                            }
                            GrpSlot::Str(cur_b) => {
                                let ord = fb.cmp(cur_b.as_ref());
                                if (is_max && ord.is_gt()) || (!is_max && ord.is_lt()) {
                                    accs[si] = match new_num {
                                        Some(n) => GrpSlot::StrNum(fb.into(), n),
                                        None => GrpSlot::Str(fb.into()),
                                    };
                                }
                            }
                            GrpSlot::Num(cur_n) => {
                                let ord_gt = match new_num {
                                    Some(nn) => if is_max { nn > *cur_n } else { nn < *cur_n },
                                    None => {
                                        let cs = fmt_num(*cur_n, &convfmt);
                                        let ord = fb.cmp(cs.as_bytes());
                                        if is_max { ord.is_gt() } else { ord.is_lt() }
                                    }
                                };
                                if ord_gt {
                                    accs[si] = match new_num {
                                        Some(n) => GrpSlot::StrNum(fb.into(), n),
                                        None => GrpSlot::Str(fb.into()),
                                    };
                                }
                            }
                        }
                    }
                }
            }
        };

        let mut last_had_nl = false;
        loop {
            if self.cur.is_none() {
                match self.open_next_file() {
                    Ok(true) => {
                        cur_fnr = 0;
                    }
                    Ok(false) => break,
                    Err(Ctl::Err(e)) => {
                        self.err(&e);
                        let _ = self.flush_out_buf();
                        return Err(2);
                    }
                    Err(_) => break,
                }
            }
            loop {
                let consumed = {
                    let rd = &mut self.cur.as_mut().unwrap().rd;
                    match rd.fill_buf() {
                        Ok([]) => None,
                        Ok(avail) => {
                            if let Some(last_nl) = memchr::memrchr(b'\n', avail) {
                                let block = &avail[..last_nl + 1];
                                if let Some((ref finder, skip_cond)) = block_prefilter {
                                    let lines = memchr::memchr_iter(b'\n', block).count() as u64;
                                    total_nr += lines;
                                    cur_fnr += lines;
                                    if need_last_rec {
                                        let ls = memchr::memrchr(b'\n', &block[..last_nl])
                                            .map_or(0, |p| p + 1);
                                        last_line.clear();
                                        last_line.extend_from_slice(&block[ls..last_nl]);
                                    }
                                    let mut scan = 0usize;
                                    while scan < block.len() {
                                        let Some(rel) = finder.find(&block[scan..]) else {
                                            break;
                                        };
                                        let hit = scan + rel;
                                        let ls = scan
                                            + memchr::memrchr(b'\n', &block[scan..hit])
                                                .map_or(0, |p| p + 1);
                                        let le = hit + memchr::memchr(b'\n', &block[hit..]).unwrap();
                                        process_line(&block[ls..le], 0, 0, skip_cond);
                                        scan = le + 1;
                                    }
                                } else {
                                    let mut pos = 0usize;
                                    let mut last_s = 0usize;
                                    let mut last_e = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', block) {
                                        total_nr += 1;
                                        cur_fnr += 1;
                                        process_line(&block[pos..nl], total_nr, cur_fnr, false);
                                        last_s = pos;
                                        last_e = nl;
                                        pos = nl + 1;
                                    }
                                    if need_last_rec && pos > 0 {
                                        last_line.clear();
                                        last_line.extend_from_slice(&block[last_s..last_e]);
                                    }
                                }
                                last_had_nl = true;
                                Some(last_nl + 1)
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    }
                };
                match consumed {
                    None => {
                        self.cur = None;
                        break;
                    }
                    Some(n) if n > 0 => {
                        self.cur.as_mut().unwrap().rd.consume(n);
                    }
                    Some(_) => {
                        self.rec_buf.clear();
                        let rd = &mut self.cur.as_mut().unwrap().rd;
                        match rd.read_until(b'\n', &mut self.rec_buf) {
                            Ok(0) | Err(_) => {
                                self.cur = None;
                                break;
                            }
                            Ok(_) => {}
                        }
                        let had_nl = self.rec_buf.last() == Some(&b'\n');
                        last_had_nl = had_nl;
                        let line = if had_nl {
                            &self.rec_buf[..self.rec_buf.len() - 1]
                        } else {
                            &self.rec_buf[..]
                        };
                        total_nr += 1;
                        cur_fnr += 1;
                        process_line(line, total_nr, cur_fnr, false);
                        if need_last_rec {
                            last_line.clear();
                            last_line.extend_from_slice(line);
                        }
                    }
                }
            }
        }
        if total_nr > 0 {
            self.globals.vals[self.sp.nr] = Cell::Scalar(Val::Num(total_nr as f64));
            self.globals.vals[self.sp.fnr] = Cell::Scalar(Val::Num(cur_fnr as f64));
            self.globals.vals[self.sp.rt] = Cell::Scalar(val_str(if last_had_nl { "\n".to_string() } else { String::new() }));
            if !entries.is_empty() {
                let keys_rc: Vec<Rc<str>> = entries
                    .iter()
                    .map(|(kb, _)| match std::str::from_utf8(kb) {
                        Ok(s) => Rc::from(s),
                        Err(_) => Rc::from(bytes_to_string(kb.to_vec())),
                    })
                    .collect();
                for (si, &aname) in arr_names.iter().enumerate() {
                    if let Ok(arr) = self.get_array(aname) {
                        let mut m = arr.borrow_mut();
                        for (ei, ks) in keys_rc.iter().enumerate() {
                            let val = match &entries[ei].1[si] {
                                GrpSlot::Unset => Val::Num(0.0),
                                GrpSlot::Num(v) => Val::Num(*v),
                                GrpSlot::StrNum(b, n) => {
                                    let s = match std::str::from_utf8(b) {
                                        Ok(s) => Rc::new(s.to_owned()),
                                        Err(_) => Rc::new(bytes_to_string(b.to_vec())),
                                    };
                                    Val::StrNum(s, *n)
                                }
                                GrpSlot::Str(b) => {
                                    let s = match std::str::from_utf8(b) {
                                        Ok(s) => Rc::new(s.to_owned()),
                                        Err(_) => Rc::new(bytes_to_string(b.to_vec())),
                                    };
                                    Val::Str(s)
                                }
                            };
                            m.set_rc(Rc::clone(ks), val);
                        }
                    }
                }
            }
            if need_last_rec {
                self.set_record(bytes_to_string(last_line));
            }
        }
        Ok(true)
    }

    fn run(&mut self) -> i32 {
        let prog = self.prog;
        let mut code = 0;
        let mut exited = false;
        for b in &prog.begin {
            match self.exec(b) {
                Ok(()) => {}
                Err(Ctl::Exit(c)) => {
                    code = c;
                    exited = true;
                    break;
                }
                Err(Ctl::Err(e)) => {
                    self.err(&e);
                    return 2;
                }
                Err(_) => {}
            }
        }
        if !exited {
            if let Some(fc) = self.try_fast_sub_print() {
                return fc;
            }
            if let Some(fc) = self.try_fast_field_emit() {
                return fc;
            }
            if let Some(fc) = self.try_fast_dedup() {
                return fc;
            }
            if let Some(fc) = self.try_fast_hash_join() {
                return fc;
            }
        }
        let mut fast_agg_done = false;
        if !exited {
            match self.try_fast_scalar_agg() {
                Ok(true) => fast_agg_done = true,
                Ok(false) => {}
                Err(rc) => return rc,
            }
        }
        if !exited && !fast_agg_done {
            match self.try_fast_group_agg() {
                Ok(true) => fast_agg_done = true,
                Ok(false) => {}
                Err(rc) => return rc,
            }
        }
        if !exited && !fast_agg_done && (!prog.rules.is_empty() || !prog.end.is_empty() || !prog.beginfile.is_empty() || !prog.endfile.is_empty()) {
            let chunk_filter: Option<(memchr::memmem::Finder<'_>, &[u8], u8)> = if prog.rules.len() == 1
                && prog.beginfile.is_empty()
                && prog.endfile.is_empty()
                && !stmts_use_record(&prog.end)
            {
                let pat_str: Option<&str> = match &prog.rules[0].0 {
                    Pattern::Expr(Expr::Ere(idx)) => Some(prog.regexes[*idx].as_str()),
                    Pattern::Expr(Expr::Match(false, lhs, rhs))
                        if matches!(&**lhs, Expr::Field(fe) if matches!(&**fe, Expr::Num(k) if *k == 0.0)) =>
                    {
                        match &**rhs {
                            Expr::Ere(idx) => Some(prog.regexes[*idx].as_str()),
                            Expr::Str(s) => Some(s.as_str()),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                pat_str.and_then(|ps| {
                    use crate::applets::grep::SimpleRe;
                    let (lit, mode) = match crate::applets::grep::parse_simple_re(ps)? {
                        SimpleRe::Contains(l) => (l, 0u8),
                        SimpleRe::Prefix(l) => (l, 1u8),
                        SimpleRe::Suffix(l) => (l, 2u8),
                        SimpleRe::Exact(l) => (l, 3u8),
                    };
                    if lit.is_empty() || lit.contains('\n') || crate::shell::has_raw_tunnel(lit) {
                        return None;
                    }
                    let nb = lit.as_bytes();
                    Some((memchr::memmem::Finder::new(nb), nb, mode))
                })
            } else {
                None
            };
            'records: loop {
                let prefiltered = if let Some((ref finder, needle, mode)) = chunk_filter {
                    match self.read_main_into_record_filtered(finder, needle, mode) {
                        Ok(Some(hit)) => hit,
                        Ok(None) => break 'records,
                        Err(Ctl::Exit(c)) => {
                            code = c;
                            exited = true;
                            break 'records;
                        }
                        Err(Ctl::Err(e)) => {
                            self.err(&e);
                            let _ = self.flush_out_buf();
                            return 2;
                        }
                        Err(_) => break 'records,
                    }
                } else {
                    match self.read_main_into_record() {
                        Ok(true) => false,
                        Ok(false) => break 'records,
                        Err(Ctl::Exit(c)) => {
                            code = c;
                            exited = true;
                            break 'records;
                        }
                        Err(Ctl::Err(e)) => {
                            self.err(&e);
                            let _ = self.flush_out_buf();
                            return 2;
                        }
                        Err(_) => break 'records,
                    }
                };
                self.bump_nr();
                for (ri, (pat, act)) in prog.rules.iter().enumerate() {
                    let fire = if prefiltered && ri == 0 {
                        Ok(true)
                    } else {
                        match pat {
                            Pattern::All => Ok(true),
                            Pattern::Expr(e) => self.eval_cond(e),
                            Pattern::Range(a, b) => {
                                if self.range_on[ri] {
                                    match self.eval_cond(b) {
                                        Ok(hit) => {
                                            if hit {
                                                self.range_on[ri] = false;
                                            }
                                            Ok(true)
                                        }
                                        Err(e) => Err(e),
                                    }
                                } else {
                                    match self.eval_cond(a) {
                                        Ok(true) => match self.eval_cond(b) {
                                            Ok(hit) => {
                                                self.range_on[ri] = !hit;
                                                Ok(true)
                                            }
                                            Err(e) => Err(e),
                                        },
                                        Ok(false) => Ok(false),
                                        Err(e) => Err(e),
                                    }
                                }
                            }
                        }
                    };
                    let r = match fire {
                        Ok(true) => match act {
                            Some(a) => self.exec(a),
                            None => {
                                self.ensure_record();
                                let ors = self.sget_slot(self.sp.ors);
                                if let Some(w) = self.out.as_mut() {
                                    if write_awk_str(w, &self.fields[0]).is_err() || write_awk_str(w, &ors).is_err() {
                                        self.broken = true;
                                        Err(Ctl::Exit(141))
                                    } else {
                                        Ok(())
                                    }
                                } else {
                                    Ok(())
                                }
                            }
                        },
                        Ok(false) => Ok(()),
                        Err(e) => Err(e),
                    };
                    match r {
                        Ok(()) => {}
                        Err(Ctl::Next) => continue 'records,
                        Err(Ctl::NextFile) => {
                            self.cur = None;
                            continue 'records;
                        }
                        Err(Ctl::Exit(c)) => {
                            code = c;
                            exited = true;
                            break 'records;
                        }
                        Err(Ctl::Err(e)) => {
                            self.err(&e);
                            let _ = self.flush_out_buf();
                            return 2;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        if code == 0 && self.open_err {
            code = 2;
        }
        if !(exited && self.broken) {
            self.exiting = Some(code);
            for b in &prog.end {
                match self.exec(b) {
                    Ok(()) => {}
                    Err(Ctl::Exit(c)) => {
                        code = c;
                        break;
                    }
                    Err(Ctl::Err(e)) => {
                        self.err(&e);
                        code = 2;
                        break;
                    }
                    Err(_) => {}
                }
            }
        }
        if self.flush_out_buf().is_err() && code == 0 {
            code = 141;
        }
        for (_, o) in self.outs.drain(..) {
            match o {
                OutStream::File(mut f) => {
                    let _ = f.flush();
                }
                OutStream::Cmd(mut c, writer) => {
                    drop(writer);
                    let pid = c.id();
                    let _ = c.wait();
                    crate::proc::unregister(pid);
                }
            }
        }
        for (_, i) in self.ins.drain(..) {
            if let InStream::Cmd(mut c, rd) = i {
                drop(rd);
                let pid = c.id();
                let _ = c.wait();
                crate::proc::unregister(pid);
            }
        }
        if code == 0 {
            if let Some(e) = self.exiting {
                if e == 2 {
                    return 2;
                }
            }
        }
        code
    }
}

fn stmts_use_record(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_uses_record)
}

fn stmt_uses_record(s: &Stmt) -> bool {
    match s {
        Stmt::Expr(e) => expr_uses_record(e),
        Stmt::Print(args, dest) => {
            args.is_empty()
                || args.iter().any(expr_uses_record)
                || dest.as_ref().is_some_and(|(_, e)| expr_uses_record(e))
        }
        Stmt::Printf(args, dest) => {
            args.iter().any(expr_uses_record)
                || dest.as_ref().is_some_and(|(_, e)| expr_uses_record(e))
        }
        Stmt::If(c, a, b) => {
            expr_uses_record(c)
                || stmt_uses_record(a)
                || b.as_deref().is_some_and(stmt_uses_record)
        }
        Stmt::While(c, b) | Stmt::Do(b, c) => expr_uses_record(c) || stmt_uses_record(b),
        Stmt::For(i, c, p, b) => {
            i.as_deref().is_some_and(stmt_uses_record)
                || c.as_ref().is_some_and(expr_uses_record)
                || p.as_deref().is_some_and(stmt_uses_record)
                || stmt_uses_record(b)
        }
        Stmt::ForIn(_, _, b) => stmt_uses_record(b),
        Stmt::Switch(e, cases) => {
            expr_uses_record(e)
                || cases.iter().any(|(_, body)| stmts_use_record(body))
        }
        Stmt::Block(v) => stmts_use_record(v),
        Stmt::Exit(e) | Stmt::Return(e) => e.as_ref().is_some_and(expr_uses_record),
        Stmt::Delete(_, idx) => idx.as_ref().is_some_and(|v| v.iter().any(expr_uses_record)),
        Stmt::Next | Stmt::NextFile | Stmt::Break | Stmt::Continue => false,
    }
}

fn expr_uses_record(e: &Expr) -> bool {
    match e {
        Expr::Num(_) | Expr::Str(_) => false,
        Expr::Ere(_) | Expr::Field(_) | Expr::Call(..) | Expr::IndirectCall(..) | Expr::Getline(..) => true,
        Expr::Var(n, _) => matches!(n.as_str(), "NF" | "RT" | "RSTART" | "RLENGTH"),
        Expr::Index(_, idx, _) | Expr::In(idx, _) => idx.iter().any(expr_uses_record),
        Expr::Assign(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Bin(_, a, b)
        | Expr::Cmp(_, a, b)
        | Expr::Concat(a, b)
        | Expr::Match(_, a, b) => expr_uses_record(a) || expr_uses_record(b),
        Expr::Cond(c, a, b) => expr_uses_record(c) || expr_uses_record(a) || expr_uses_record(b),
        Expr::Not(a) | Expr::Neg(a) | Expr::Plus(a) | Expr::Incr(_, _, a) | Expr::Group(a) => expr_uses_record(a),
        Expr::Builtin(name, args) => {
            if (name == "length" && args.is_empty())
                || ((name == "sub" || name == "gsub") && args.len() < 3)
                || (name == "gensub" && args.len() < 4)
            {
                return true;
            }
            args.iter().any(expr_uses_record)
        }
    }
}

enum FastFieldRe<'a> {
    Exact(&'a [u8]),
    Prefix(&'a [u8]),
    Suffix(&'a [u8]),
    Contains(memchr::memmem::Finder<'static>),
    BytesRe(regex::bytes::Regex),
}

impl<'a> FastFieldRe<'a> {
    fn compile(pat_str: &'a str) -> Option<Self> {
        if pat_str.is_ascii() && !pat_str.contains('\n') && !pat_str.contains('\r') {
            if let Some(sr) = crate::applets::grep::parse_simple_re(pat_str) {
                use crate::applets::grep::SimpleRe;
                return Some(match sr {
                    SimpleRe::Exact(lit) => FastFieldRe::Exact(lit.as_bytes()),
                    SimpleRe::Prefix(lit) => FastFieldRe::Prefix(lit.as_bytes()),
                    SimpleRe::Suffix(lit) => FastFieldRe::Suffix(lit.as_bytes()),
                    SimpleRe::Contains(lit) => {
                        FastFieldRe::Contains(memchr::memmem::Finder::new(lit.as_bytes()).into_owned())
                    }
                });
            }
        }
        let conv = awk_ere_to_rust(pat_str);
        if crate::shell::has_raw_tunnel(&conv) || conv.contains("(?") {
            return None;
        }
        let bre = regex::bytes::RegexBuilder::new(&conv)
            .unicode(true)
            .build()
            .ok()?;
        Some(FastFieldRe::BytesRe(bre))
    }

    #[inline(always)]
    fn is_match(&self, fb: &[u8]) -> bool {
        match self {
            FastFieldRe::Exact(lit) => fb == *lit,
            FastFieldRe::Prefix(lit) => fb.starts_with(lit),
            FastFieldRe::Suffix(lit) => fb.ends_with(lit),
            FastFieldRe::Contains(finder) => finder.find(fb).is_some(),
            FastFieldRe::BytesRe(bre) => {
                if fb.is_ascii() {
                    bre.is_match(fb)
                } else if let Ok(s) = std::str::from_utf8(fb) {
                    if !crate::shell::has_raw_tunnel(s) {
                        bre.is_match(fb)
                    } else {
                        let enc = bytes_to_awk_str(fb);
                        bre.is_match(enc.as_bytes())
                    }
                } else {
                    let enc = bytes_to_awk_str(fb);
                    bre.is_match(enc.as_bytes())
                }
            }
        }
    }
}

#[inline]
fn unwrap_grp(mut e: &Expr) -> &Expr {
    while let Expr::Group(inner) = e {
        e = inner;
    }
    e
}

#[inline]
fn parse_num_lit(e: &Expr) -> Option<f64> {
    match unwrap_grp(e) {
        Expr::Num(y) => Some(*y),
        Expr::Neg(inner) => match unwrap_grp(inner) {
            Expr::Num(y) => Some(-*y),
            _ => None,
        },
        Expr::Plus(inner) => match unwrap_grp(inner) {
            Expr::Num(y) => Some(*y),
            _ => None,
        },
        _ => None,
    }
}

fn parse_field_regex_cond<'a>(
    e: &'a Expr,
    regexes: &'a [String],
) -> Option<(usize, FastFieldRe<'a>, bool)> {
    let mut cur = unwrap_grp(e);
    let mut neg = false;
    while let Expr::Not(inner) = cur {
        neg = !neg;
        cur = unwrap_grp(inner);
    }
    match cur {
        Expr::Ere(ei) => {
            let re = FastFieldRe::compile(regexes[*ei].as_str())?;
            Some((0, re, neg))
        }
        Expr::Match(mneg, lhs, rhs) => {
            let ki = match unwrap_grp(lhs) {
                Expr::Field(fe) => match **fe {
                    Expr::Num(kf) => {
                        let k = kf as usize;
                        if kf >= 0.0 && k <= 16 && (k as f64) == kf {
                            k
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                },
                _ => return None,
            };
            // Do not unwrap `Expr::Group` on rhs: `$2 ~ (/pat/)` evaluates `/pat/` against `$0` first in AWK.
            let pat_str = match &**rhs {
                Expr::Ere(ei) => regexes[*ei].as_str(),
                Expr::Str(s) => s.as_str(),
                _ => return None,
            };
            let re = FastFieldRe::compile(pat_str)?;
            Some((ki, re, neg ^ *mneg))
        }
        _ => None,
    }
}

enum FastRuleCond<'a> {
    Always,
    StrEq(usize, &'a [u8], bool),                   // (field_idx_0based, lit, negate)
    NumCmp(usize, &'static str, f64, String, bool), // (field_idx_0based, op, y, y_str, swap)
    NrCmp(&'static str, f64, bool, bool),           // (op, y, swap, is_fnr)
    FieldRegex(usize, FastFieldRe<'a>, bool),       // (field_idx 0=$0..=16, re, negate)
}

impl<'a> FastRuleCond<'a> {
    #[inline(always)]
    fn cond_k(&self) -> usize {
        match self {
            FastRuleCond::Always | FastRuleCond::NrCmp(..) => 0,
            FastRuleCond::StrEq(fi, ..) | FastRuleCond::NumCmp(fi, ..) => *fi + 1,
            FastRuleCond::FieldRegex(ki, ..) => *ki,
        }
    }

    #[inline(always)]
    fn matches(&self, line: &[u8], spans: &[(usize, usize); 16], count: usize, nr: u64, fnr: u64) -> bool {
        match self {
            FastRuleCond::Always => true,
            FastRuleCond::NrCmp(op, y, swap, is_fnr) => {
                let x = if *is_fnr { fnr as f64 } else { nr as f64 };
                if *swap { cmp_num(op, *y, x) } else { cmp_num(op, x, *y) }
            }
            FastRuleCond::StrEq(fi, lit, neg) => {
                let fb = if *fi < count {
                    let (s, e) = spans[*fi];
                    &line[s..e]
                } else {
                    b""
                };
                (fb == *lit) != *neg
            }
            FastRuleCond::NumCmp(fi, op, y, y_str, swap) => {
                let fb = if *fi < count {
                    let (s, e) = spans[*fi];
                    &line[s..e]
                } else {
                    b""
                };
                eval_fast_num_cmp(fb, op, *y, y_str.as_str(), *swap)
            }
            FastRuleCond::FieldRegex(ki, re, neg) => {
                let fb = if *ki == 0 {
                    line
                } else if *ki <= count {
                    let (s, e) = spans[*ki - 1];
                    &line[s..e]
                } else {
                    b""
                };
                re.is_match(fb) != *neg
            }
        }
    }

    fn block_prefilter(&self) -> Option<(memchr::memmem::Finder<'_>, bool)> {
        match self {
            FastRuleCond::FieldRegex(ki, re, false) => match re {
                FastFieldRe::Contains(finder) if !finder.needle().is_empty() => {
                    Some((memchr::memmem::Finder::new(finder.needle()), *ki == 0))
                }
                FastFieldRe::Exact(lit) | FastFieldRe::Prefix(lit) | FastFieldRe::Suffix(lit)
                    if !lit.is_empty() =>
                {
                    let lit_s: &[u8] = *lit;
                    Some((memchr::memmem::Finder::new(lit_s), false))
                }
                _ => None,
            },
            FastRuleCond::StrEq(_, lit, false) if !lit.is_empty() && !lit.contains(&b'\n') => {
                let lit_s: &[u8] = *lit;
                Some((memchr::memmem::Finder::new(lit_s), false))
            }
            _ => None,
        }
    }
}

fn parse_fast_rule_cond<'a>(
    pat: &'a Pattern,
    regexes: &'a [String],
    convfmt: &str,
) -> Option<FastRuleCond<'a>> {
    let parse_cmp_field = |e: &Expr| -> Option<usize> {
        let Expr::Field(fe) = unwrap_grp(e) else { return None };
        let Expr::Num(kf) = **fe else { return None };
        let ki = kf as usize;
        if kf >= 1.0 && ki <= 16 && (ki as f64) == kf {
            Some(ki)
        } else {
            None
        }
    };
    match pat {
        Pattern::All => Some(FastRuleCond::Always),
        Pattern::Expr(pe) => match unwrap_grp(pe) {
            Expr::Cmp(op, a, b) => {
                let ua = unwrap_grp(a);
                let ub = unwrap_grp(b);
                if let (Expr::Var(v, _), Some(y)) = (ua, parse_num_lit(ub)) {
                    if v == "NR" || v == "FNR" {
                        Some(FastRuleCond::NrCmp(op, y, false, v == "FNR"))
                    } else {
                        None
                    }
                } else if let (Some(y), Expr::Var(v, _)) = (parse_num_lit(ua), ub) {
                    if v == "NR" || v == "FNR" {
                        Some(FastRuleCond::NrCmp(op, y, true, v == "FNR"))
                    } else {
                        None
                    }
                } else {
                    match (parse_cmp_field(ua), ub, parse_cmp_field(ub), ua) {
                        (Some(ki), Expr::Str(lit), _, _)
                            if (*op == "==" || *op == "!=")
                                && looks_numeric(lit).is_none()
                                && !crate::shell::has_raw_tunnel(lit) =>
                        {
                            Some(FastRuleCond::StrEq(ki - 1, lit.as_bytes(), *op == "!="))
                        }
                        (_, _, Some(ki), Expr::Str(lit))
                            if (*op == "==" || *op == "!=")
                                && looks_numeric(lit).is_none()
                                && !crate::shell::has_raw_tunnel(lit) =>
                        {
                            Some(FastRuleCond::StrEq(ki - 1, lit.as_bytes(), *op == "!="))
                        }
                        (Some(ki), _, _, _) => {
                            let y = parse_num_lit(ub)?;
                            Some(FastRuleCond::NumCmp(ki - 1, op, y, fmt_num(y, convfmt), false))
                        }
                        (_, _, Some(ki), _) => {
                            let y = parse_num_lit(ua)?;
                            Some(FastRuleCond::NumCmp(ki - 1, op, y, fmt_num(y, convfmt), true))
                        }
                        _ => None,
                    }
                }
            }
            _ => {
                let (ki, re, neg) = parse_field_regex_cond(pe, regexes)?;
                Some(FastRuleCond::FieldRegex(ki, re, neg))
            }
        },
        _ => None,
    }
}

#[inline(always)]
fn find_byte_short(hay: &[u8], needle: u8) -> Option<usize> {
    let lim = hay.len().min(16);
    let mut i = 0usize;
    while i < lim {
        if hay[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    if lim == hay.len() {
        None
    } else {
        memchr::memchr(needle, &hay[16..]).map(|r| 16 + r)
    }
}

#[cold]
#[inline(never)]
fn emit_plain_int_slow(fb: &[u8], is_unsigned: bool, out_buf: &mut Vec<u8>) {
    let v = std::str::from_utf8(fb).map_or(0.0, str_to_num);
    let n = if v.is_finite() { v.trunc() } else { 0.0 };
    if is_unsigned && n < 0.0 {
        let mut nb = [0u8; 24];
        out_buf.extend_from_slice(fmt_u64_stack((n as i64) as u64, b'u', &mut nb).as_bytes());
    } else {
        let neg = !is_unsigned && n < 0.0;
        let a = n.abs();
        if neg {
            out_buf.push(b'-');
        }
        if a < 1e18 {
            let mut nb = [0u8; 24];
            out_buf.extend_from_slice(fmt_u64_stack(a as u64, b'u', &mut nb).as_bytes());
        } else {
            let s = format!("{:.0}", a);
            out_buf.extend_from_slice(s.as_bytes());
        }
    }
}

#[inline(always)]
fn emit_fast_plain_int(fb: &[u8], is_unsigned: bool, out_buf: &mut Vec<u8>) {
    if fb.is_empty() {
        out_buf.push(b'0');
        return;
    }
    let b0 = fb[0];
    if (b'1'..=b'9').contains(&b0) {
        let mut i = 1usize;
        while i < fb.len() && fb[i].is_ascii_digit() {
            i += 1;
        }
        if i <= 15 {
            if i == fb.len() {
                out_buf.extend_from_slice(fb);
                return;
            }
            let next = fb[i];
            if !matches!(next, b'.' | b'e' | b'E') {
                out_buf.extend_from_slice(&fb[..i]);
                return;
            }
            if next == b'.' && i <= 11 {
                let mut j = i + 1;
                while j < fb.len() && fb[j].is_ascii_digit() {
                    j += 1;
                }
                if j - (i + 1) <= 3 && (j == fb.len() || !matches!(fb[j], b'e' | b'E')) {
                    out_buf.extend_from_slice(&fb[..i]);
                    return;
                }
            }
        }
    } else if b0 == b'0' {
        if fb.len() == 1 {
            out_buf.push(b'0');
            return;
        }
        let b1 = fb[1];
        if b1 == b'.' {
            let mut j = 2usize;
            while j < fb.len() && fb[j].is_ascii_digit() {
                j += 1;
            }
            if j - 2 <= 3 && (j == fb.len() || !matches!(fb[j], b'e' | b'E')) {
                out_buf.push(b'0');
                return;
            }
        } else if !b1.is_ascii_digit() && !matches!(b1, b'e' | b'E') {
            out_buf.push(b'0');
            return;
        }
    } else if b0 == b'-' && !is_unsigned && fb.len() >= 2 {
        let b1 = fb[1];
        if (b'1'..=b'9').contains(&b1) {
            let mut i = 2usize;
            while i < fb.len() && fb[i].is_ascii_digit() {
                i += 1;
            }
            if i - 1 <= 15 {
                if i == fb.len() {
                    out_buf.extend_from_slice(fb);
                    return;
                }
                let next = fb[i];
                if !matches!(next, b'.' | b'e' | b'E') {
                    out_buf.extend_from_slice(&fb[..i]);
                    return;
                }
                if next == b'.' && i - 1 <= 11 {
                    let mut j = i + 1;
                    while j < fb.len() && fb[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j - (i + 1) <= 3 && (j == fb.len() || !matches!(fb[j], b'e' | b'E')) {
                        out_buf.extend_from_slice(&fb[..i]);
                        return;
                    }
                }
            }
        } else if b1 == b'0' && fb.len() >= 3 && fb[2] == b'.' {
            let mut j = 3usize;
            while j < fb.len() && fb[j].is_ascii_digit() {
                j += 1;
            }
            if j - 3 <= 3 && (j == fb.len() || !matches!(fb[j], b'e' | b'E')) {
                out_buf.push(b'0');
                return;
            }
        }
    } else if !matches!(b0, b' ' | b'\t' | b'\n' | b'\r' | b'+' | b'-' | b'.') {
        out_buf.push(b'0');
        return;
    }
    emit_plain_int_slow(fb, is_unsigned, out_buf);
}

#[inline(always)]
fn split_fields_to(
    line: &[u8],
    fs_byte: u8,
    target: usize,
    spans: &mut [(usize, usize); 16],
    count: &mut usize,
    pos: &mut usize,
    eof: &mut bool,
) {
    if *eof || *count >= target {
        return;
    }
    if fs_byte == b' ' {
        while *count < target && *pos < line.len() {
            while *pos < line.len() && matches!(line[*pos], b' ' | b'\t' | b'\n') {
                *pos += 1;
            }
            if *pos >= line.len() {
                *eof = true;
                break;
            }
            let s = *pos;
            match memchr::memchr3(b' ', b'\t', b'\n', &line[s..]) {
                Some(rel) => {
                    spans[*count] = (s, s + rel);
                    *count += 1;
                    *pos = s + rel + 1;
                }
                None => {
                    spans[*count] = (s, line.len());
                    *count += 1;
                    *eof = true;
                    break;
                }
            }
        }
    } else {
        while *count < target {
            match find_byte_short(&line[*pos..], fs_byte) {
                Some(rel) => {
                    spans[*count] = (*pos, *pos + rel);
                    *count += 1;
                    *pos += rel + 1;
                }
                None => {
                    spans[*count] = (*pos, line.len());
                    *count += 1;
                    *eof = true;
                    break;
                }
            }
        }
    }
}

#[inline(always)]
fn eval_fast_num_cmp(fb: &[u8], op: &str, y: f64, y_str: &str, swap: bool) -> bool {
    if !fb.is_empty() && fb.len() <= 15 {
        let (neg, digs) = if fb[0] == b'-' { (true, &fb[1..]) } else { (false, fb) };
        if !digs.is_empty() && digs.iter().all(u8::is_ascii_digit) {
            let mut n = 0u64;
            for &b in digs {
                n = n * 10 + (b - b'0') as u64;
            }
            let x = if neg { -(n as f64) } else { n as f64 };
            return if swap { cmp_num(op, y, x) } else { cmp_num(op, x, y) };
        }
    }
    let owned;
    let fs = match std::str::from_utf8(fb) {
        Ok(s) if !crate::shell::has_raw_tunnel(s) => s,
        _ => {
            owned = bytes_to_awk_str(fb);
            owned.as_str()
        }
    };
    if let Some(x) = looks_numeric(fs) {
        if swap { cmp_num(op, y, x) } else { cmp_num(op, x, y) }
    } else {
        let ord = if swap { y_str.cmp(fs) } else { fs.cmp(y_str) };
        match op {
            "<" => ord == std::cmp::Ordering::Less,
            "<=" => ord != std::cmp::Ordering::Greater,
            ">" => ord == std::cmp::Ordering::Greater,
            ">=" => ord != std::cmp::Ordering::Less,
            "==" => ord == std::cmp::Ordering::Equal,
            _ => ord != std::cmp::Ordering::Equal,
        }
    }
}

fn field_slice_fast(rec: &str, idx: usize, fs: u8) -> &str {
    let b = rec.as_bytes();
    let target = idx - 1;
    if fs == b' ' {
        let mut i = 0usize;
        let mut cur = 0usize;
        while i < b.len() {
            while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n') {
                i += 1;
            }
            if i >= b.len() {
                return "";
            }
            let s = i;
            while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\n') {
                i += 1;
            }
            if cur == target {
                return &rec[s..i];
            }
            cur += 1;
        }
        return "";
    }
    if b.is_empty() {
        return "";
    }
    let mut pos = 0usize;
    let mut cur = 0usize;
    while cur < target {
        match memchr::memchr(fs, &b[pos..]) {
            Some(rel) => {
                pos += rel + 1;
                cur += 1;
            }
            None => return "",
        }
    }
    let end = memchr::memchr(fs, &b[pos..]).map_or(b.len(), |r| pos + r);
    &rec[pos..end]
}

fn is_assign_operand(f: &str) -> bool {
    match f.split_once('=') {
        Some((k, _)) => !k.is_empty() && k.chars().next().map_or(false, |c| c.is_alphabetic() || c == '_') && k.chars().all(|c| c.is_alphanumeric() || c == '_'),
        None => false,
    }
}

fn awk_dev_fd(path: &str) -> Option<usize> {
    match path {
        "/dev/stdin" => Some(0),
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => path.strip_prefix("/dev/fd/")?.parse::<usize>().ok(),
    }
}

/// Losslessly encode arbitrary bytes into an awk String using the shell's reversible
/// raw-byte tunnel codec (escaping literal `U+10FF7F..=U+10FFFF` so they never collide
/// with `0x80..=0xFF` raw-byte sentinels).
#[inline]
fn bytes_to_awk_str(bytes: &[u8]) -> String {
    crate::shell::encode_raw_bytes(bytes)
}

/// Write an awk String back to raw bytes, restoring any tunneled invalid UTF-8 bytes verbatim
/// and unescaping literal `U+10FF7F..=U+10FFFF` scalars.
#[inline]
fn write_awk_str<W: Write + ?Sized>(w: &mut W, s: &str) -> std::io::Result<()> {
    w.write_all(&crate::shell::decode_raw_bytes(s))
}

/// Valid UTF-8 without raw-tunnel code points becomes the String without a second copy;
/// invalid UTF-8 bytes and literal `U+10FF7F..=U+10FFFF` are encoded reversibly.
#[inline]
fn bytes_to_string(buf: Vec<u8>) -> String {
    crate::shell::encode_raw_vec(buf)
}

fn read_record_stream(inp: &mut AwkInput, rs: &str, rs_re: Option<&Regex>) -> Option<(String, String)> {
    // Drain any buffered remainder from an earlier regex-RS read first if RS changed mid-stream.
    if inp.pos < inp.pending.len() && rs.len() <= 1 {
        let slice = &inp.pending[inp.pos..];
        if rs.is_empty() {
            let trimmed_off = slice.bytes().take_while(|&b| b == b'\n').count();
            inp.pos += trimmed_off;
            if inp.pos >= inp.pending.len() {
                inp.pending.clear();
                inp.pos = 0;
            } else {
                let s = &inp.pending[inp.pos..];
                if let Some(rel) = memchr::memmem::find(s.as_bytes(), b"\n\n") {
                    let rec = s[..rel].to_string();
                    let mut end = rel + 2;
                    while end < s.len() && s.as_bytes()[end] == b'\n' {
                        end += 1;
                    }
                    let rt = s[rel..end].to_string();
                    inp.pos += end;
                    return Some((rec, rt));
                } else if inp.eof {
                    let mut rec = s.to_string();
                    let mut rt = String::new();
                    while rec.ends_with('\n') {
                        rec.pop();
                        rt.push('\n');
                    }
                    inp.pending.clear();
                    inp.pos = 0;
                    return if rec.is_empty() { None } else { Some((rec, rt)) };
                }
            }
        } else {
            let d = rs.as_bytes()[0];
            if let Some(rel) = memchr::memchr(d, slice.as_bytes()) {
                let rec = slice[..rel].to_string();
                let rt = rs.to_string();
                inp.pos += rel + 1;
                return Some((rec, rt));
            } else if inp.eof {
                let rec = slice.to_string();
                inp.pending.clear();
                inp.pos = 0;
                return Some((rec, String::new()));
            }
        }
    }
    let rd = &mut inp.rd;
    let mut buf = Vec::new();
    if rs == "\n" {
        match rd.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let rt = if buf.last() == Some(&b'\n') {
            buf.pop();
            "\n".to_string()
        } else {
            String::new()
        };
        return Some((bytes_to_string(buf), rt));
    }
    if rs.is_empty() {
        let mut buf = Vec::new();
        let nls = read_para_into_buf(rd, &mut buf)?;
        return Some((bytes_to_string(buf), "\n".repeat(nls)));
    }
    if rs.len() == 1 {
        let d = rs.as_bytes()[0];
        match rd.read_until(d, &mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let rt = if buf.last() == Some(&d) {
            buf.pop();
            rs.to_string()
        } else {
            String::new()
        };
        return Some((bytes_to_string(buf), rt));
    }
    // regex RS (gawk): read remaining stream once into per-stream buffer and advance `pos` cursor in O(1)
    let re = rs_re?;
    if !inp.eof {
        let mut all = Vec::new();
        let _ = std::io::Read::read_to_end(&mut inp.rd, &mut all);
        inp.eof = true;
        if !all.is_empty() {
            if inp.pending.is_empty() {
                inp.pending = bytes_to_string(all);
                inp.pos = 0;
            } else {
                inp.pending.push_str(&bytes_to_string(all));
            }
        }
    }
    if inp.pos >= inp.pending.len() {
        return None;
    }
    let slice = &inp.pending[inp.pos..];
    let mut search_pos = 0usize;
    let mut found = None;
    while search_pos < slice.len() {
        let Some(m) = re.find_at(slice, search_pos) else {
            break;
        };
        if m.end() > m.start() {
            found = Some((m.start(), m.end()));
            break;
        }
        search_pos = next_char_boundary(slice, m.end());
    }
    match found {
        Some((ms, me)) => {
            let first = slice[..ms].to_string();
            let rt = slice[ms..me].to_string();
            inp.pos += me;
            Some((first, rt))
        }
        None => {
            let first = slice.to_string();
            inp.pos = inp.pending.len();
            Some((first, String::new()))
        }
    }
}

#[inline(never)]
fn read_para_into_buf(rd: &mut AwkRd, rec_buf: &mut Vec<u8>) -> Option<usize> {
    loop {
        let avail = rd.fill_buf().ok()?;
        if avail.is_empty() {
            return None;
        }
        if avail[0] == b'\n' {
            let skip = avail.iter().position(|&b| b != b'\n').unwrap_or(avail.len());
            rd.consume(skip);
        } else {
            break;
        }
    }
    rec_buf.clear();
    loop {
        let avail = match rd.fill_buf() {
            Ok([]) | Err(_) => break,
            Ok(b) => b,
        };
        if rec_buf.last() == Some(&b'\n') && avail[0] == b'\n' {
            rec_buf.pop();
            let mut rt_nls = 1usize;
            let skip = avail.iter().position(|&b| b != b'\n').unwrap_or(avail.len());
            rd.consume(skip);
            rt_nls += skip;
            while let Ok(more) = rd.fill_buf() {
                if more.is_empty() || more[0] != b'\n' {
                    break;
                }
                let s = more.iter().position(|&b| b != b'\n').unwrap_or(more.len());
                rd.consume(s);
                rt_nls += s;
            }
            return Some(rt_nls);
        }
        if let Some(rel) = memchr::memmem::find(avail, b"\n\n") {
            rec_buf.extend_from_slice(&avail[..rel]);
            let mut end = rel + 2;
            while end < avail.len() && avail[end] == b'\n' {
                end += 1;
            }
            let mut rt_nls = end - rel;
            let at_chunk_end = end == avail.len();
            rd.consume(end);
            if at_chunk_end {
                while let Ok(more) = rd.fill_buf() {
                    if more.is_empty() || more[0] != b'\n' {
                        break;
                    }
                    let s = more.iter().position(|&b| b != b'\n').unwrap_or(more.len());
                    rd.consume(s);
                    rt_nls += s;
                }
            }
            return Some(rt_nls);
        }
        rec_buf.extend_from_slice(avail);
        let n = avail.len();
        rd.consume(n);
    }
    if rec_buf.is_empty() {
        return None;
    }
    let mut rt_nls = 0usize;
    while rec_buf.last() == Some(&b'\n') {
        rec_buf.pop();
        rt_nls += 1;
    }
    Some(rt_nls)
}

fn compile_re(src: &str, icase: bool) -> Result<Regex, String> {
    let conv = awk_ere_to_rust(src);
    regex::RegexBuilder::new(&conv)
        .case_insensitive(icase)
        .build()
        .map_err(|e| format!("invalid regexp /{}/: {}", src, e.to_string().lines().last().unwrap_or("")))
}

#[inline]
fn push_awk_repl(out: &mut String, repl: &str, matched: &str) {
    let bs = repl.as_bytes();
    let mut i = 0;
    let mut chunk = 0;
    while i < bs.len() {
        if bs[i] == b'\\' {
            let mut k = 1usize;
            while i + k < bs.len() && bs[i + k] == b'\\' {
                k += 1;
            }
            if bs.get(i + k) == Some(&b'&') {
                out.push_str(&repl[chunk..i]);
                for _ in 0..(k / 2) {
                    out.push('\\');
                }
                if k % 2 == 1 {
                    out.push('&');
                } else {
                    out.push_str(matched);
                }
                i += k + 1;
                chunk = i;
            } else {
                i += k;
            }
        } else if bs[i] == b'&' {
            out.push_str(&repl[chunk..i]);
            out.push_str(matched);
            i += 1;
            chunk = i;
        } else {
            i += 1;
        }
    }
    if chunk < bs.len() {
        out.push_str(&repl[chunk..]);
    }
}

/// gawk `mktime("YYYY MM DD HH MM SS [DST]" [, utc])`: returns Unix epoch seconds or `-1`.
fn awk_mktime(spec: &str, utc: bool, tz: Option<&str>) -> f64 {
    let mut parts = spec.split_whitespace();
    let mut nums = [0i64; 6];
    for slot in &mut nums {
        let Some(tok) = parts.next() else { return -1.0; };
        let Ok(v) = tok.parse::<i64>() else { return -1.0; };
        *slot = v;
    }
    let (mut y, mut m, d, h, mi, s) = (nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]);
    // Normalize month into 1..=12 (supporting out-of-range month arithmetic like C mktime).
    let m0 = m - 1;
    let y_adj = m0.div_euclid(12);
    y = y.saturating_add(y_adj);
    m = m0.rem_euclid(12) + 1;
    // Howard Hinnant civil-to-days from 1970-01-01 (day 1 = start of month, then add d - 1).
    let y_eff = if m <= 2 { y - 1 } else { y };
    let era = y_eff.div_euclid(400);
    let yoe = y_eff.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468 + (d - 1);
    let naive = days.saturating_mul(86400)
        .saturating_add(h.saturating_mul(3600))
        .saturating_add(mi.saturating_mul(60))
        .saturating_add(s);
    if utc {
        return naive as f64;
    }
    let (off1, _, _) = crate::applets::sys_ops::resolve_tz_at(tz, false, naive);
    let (off2, _, _) = crate::applets::sys_ops::resolve_tz_at(tz, false, naive - off1);
    (naive - off2) as f64
}

fn substitute_simple_into(
    sr: crate::applets::grep::SimpleRe<'_>,
    src: &str,
    repl: &str,
    global: bool,
    icase: bool,
    out: &mut String,
) -> Option<usize> {
    use crate::applets::grep::SimpleRe;
    let lit = match sr {
        SimpleRe::Exact(s) | SimpleRe::Prefix(s) | SimpleRe::Suffix(s) | SimpleRe::Contains(s) => s,
    };
    if lit.is_empty() {
        return None;
    }
    if icase && (!src.is_ascii() || !lit.is_ascii()) {
        return None;
    }
    let plain_repl = !repl.as_bytes().iter().any(|&b| b == b'&' || b == b'\\');
    if !global || !matches!(sr, SimpleRe::Contains(_)) {
        let found = sr.find(src, icase)?;
        let Some((s, e)) = found else {
            return Some(0);
        };
        out.clear();
        out.reserve(src.len() + repl.len());
        out.push_str(&src[..s]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(out, repl, &src[s..e]);
        }
        out.push_str(&src[e..]);
        return Some(1);
    }
    let mut last = 0usize;
    let mut n = 0usize;
    let sb = src.as_bytes();
    let lb = lit.as_bytes();
    while last + lb.len() <= sb.len() {
        let rel = if icase {
            sb[last..].windows(lb.len()).position(|w| w.eq_ignore_ascii_case(lb))
        } else {
            memchr::memmem::find(&sb[last..], lb)
        };
        let Some(off) = rel else { break };
        if n == 0 {
            out.clear();
            out.reserve(src.len() + repl.len());
        }
        let s = last + off;
        let e = s + lb.len();
        out.push_str(&src[last..s]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(out, repl, &src[s..e]);
        }
        n += 1;
        last = e;
    }
    if n == 0 {
        return Some(0);
    }
    out.push_str(&src[last..]);
    Some(n)
}

fn substitute_simple(
    sr: crate::applets::grep::SimpleRe<'_>,
    src: &str,
    repl: &str,
    global: bool,
    icase: bool,
) -> Option<(String, usize)> {
    let mut out = String::new();
    let n = substitute_simple_into(sr, src, repl, global, icase, &mut out)?;
    Some((out, n))
}

fn substitute_into(re: &AwkRegex, src: &str, repl: &str, global: bool, icase: bool, out: &mut String) -> usize {
    let plain_repl = !repl.as_bytes().iter().any(|&b| b == b'&' || b == b'\\');
    if let Some((ref lut, neg)) = re.ascii_class_plus {
        if !neg || !icase || src.is_ascii() {
            let bs = src.as_bytes();
            let mut i = 0usize;
            while i < bs.len() && !lut[bs[i] as usize] {
                i += 1;
            }
            if i >= bs.len() {
                return 0;
            }
            out.clear();
            out.reserve(src.len() + repl.len());
            let mut last = 0usize;
            let mut n = 0usize;
            while i < bs.len() {
                if lut[bs[i] as usize] {
                    let ms = i;
                    i += 1;
                    while i < bs.len() && lut[bs[i] as usize] {
                        i += 1;
                    }
                    out.push_str(&src[last..ms]);
                    if plain_repl {
                        out.push_str(repl);
                    } else {
                        push_awk_repl(out, repl, &src[ms..i]);
                    }
                    n += 1;
                    last = i;
                    if !global {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push_str(&src[last..]);
            return n;
        }
    }
    if let Some(ref pcc) = re.prefix_class_cap {
        let sb = src.as_bytes();
        let Some((m0s, m0e)) = pcc.find_at(sb, 0) else {
            return 0;
        };
        out.clear();
        out.reserve(src.len() + repl.len());
        out.push_str(&src[..m0s]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(out, repl, &src[m0s..m0e]);
        }
        let mut n = 1usize;
        let mut last = m0e;
        if global {
            while let Some((ms, me)) = pcc.find_at(sb, last) {
                out.push_str(&src[last..ms]);
                if plain_repl {
                    out.push_str(repl);
                } else {
                    push_awk_repl(out, repl, &src[ms..me]);
                }
                n += 1;
                last = me;
            }
        }
        out.push_str(&src[last..]);
        return n;
    }
    let Some((m0s, m0e)) = re.find_posix(src) else {
        return 0;
    };
    out.clear();
    out.reserve(src.len() + repl.len());
    if !global {
        out.push_str(&src[..m0s]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(out, repl, &src[m0s..m0e]);
        }
        out.push_str(&src[m0e..]);
        return 1;
    }
    let mut last = 0;
    let mut n = 0;
    let mut prev_nonempty = false;
    let mut next_m = Some((m0s, m0e));
    let mut pos;
    while let Some((ms, me)) = next_m {
        // an empty match immediately following a non-empty match is skipped (gawk behaviour)
        if ms == me && prev_nonempty && ms == last {
            let next = next_char_boundary(src, ms);
            if next > src.len() {
                break;
            }
            next_m = re.find_at_posix(src, next);
            continue;
        }
        out.push_str(&src[last..ms]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(out, repl, &src[ms..me]);
        }
        n += 1;
        prev_nonempty = me > ms;
        last = me;
        if ms == me {
            // empty match: copy one character and move on
            let next = next_char_boundary(src, me);
            if me < src.len() {
                out.push_str(&src[me..next]);
            }
            last = next.min(src.len());
            pos = next;
        } else {
            pos = me;
        }
        next_m = if pos <= src.len() { re.find_at_posix(src, pos) } else { None };
    }
    if last <= src.len() {
        out.push_str(&src[last.min(src.len())..]);
    }
    n
}

fn next_char_boundary(s: &str, i: usize) -> usize {
    let mut j = i + 1;
    while j < s.len() && !s.is_char_boundary(j) {
        j += 1;
    }
    j
}

fn push_gensub_repl_spans(out: &mut String, repl: &str, src: &str, caps: &[Option<(usize, usize)>]) {
    let bs = repl.as_bytes();
    let mut i = 0;
    let mut chunk = 0;
    while i < bs.len() {
        if bs[i] == b'&' {
            out.push_str(&repl[chunk..i]);
            if let Some(Some((s, e))) = caps.first() {
                out.push_str(&src[*s..*e]);
            }
            i += 1;
            chunk = i;
        } else if bs[i] == b'\\' && i + 1 < bs.len() {
            out.push_str(&repl[chunk..i]);
            let nx = bs[i + 1];
            match nx {
                b'\\' | b'&' => out.push(nx as char),
                b'0'..=b'9' => {
                    let g = (nx - b'0') as usize;
                    if let Some(Some((s, e))) = caps.get(g) {
                        out.push_str(&src[*s..*e]);
                    }
                }
                _ => out.push(nx as char),
            }
            i += 2;
            chunk = i;
        } else {
            i += 1;
        }
    }
    if chunk < bs.len() {
        out.push_str(&repl[chunk..]);
    }
}

#[inline]
fn gensub_repl_uses_group_gt1(repl: &str) -> bool {
    let bs = repl.as_bytes();
    let mut i = 0;
    while i < bs.len() {
        if bs[i] == b'\\' && i + 1 < bs.len() {
            if matches!(bs[i + 1], b'2'..=b'9') {
                return true;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

#[inline]
fn push_gensub_repl_fixed1(out: &mut String, repl: &str, src: &str, ms: usize, me: usize, pre: usize, suf: usize) {
    let bs = repl.as_bytes();
    let mut i = 0;
    let mut chunk = 0;
    while i < bs.len() {
        if bs[i] == b'&' {
            out.push_str(&repl[chunk..i]);
            out.push_str(&src[ms..me]);
            i += 1;
            chunk = i;
        } else if bs[i] == b'\\' && i + 1 < bs.len() {
            out.push_str(&repl[chunk..i]);
            let nx = bs[i + 1];
            match nx {
                b'\\' | b'&' => out.push(nx as char),
                b'0' => out.push_str(&src[ms..me]),
                b'1' => out.push_str(&src[ms + pre..me - suf]),
                b'2'..=b'9' => {}
                _ => out.push(nx as char),
            }
            i += 2;
            chunk = i;
        } else {
            i += 1;
        }
    }
    if chunk < bs.len() {
        out.push_str(&repl[chunk..]);
    }
}

#[inline]
fn push_gensub_repl_locs(out: &mut String, repl: &str, src: &str, locs: &regex::CaptureLocations) {
    let bs = repl.as_bytes();
    let mut i = 0;
    let mut chunk = 0;
    while i < bs.len() {
        if bs[i] == b'&' {
            out.push_str(&repl[chunk..i]);
            if let Some((s, e)) = locs.get(0) {
                out.push_str(&src[s..e]);
            }
            i += 1;
            chunk = i;
        } else if bs[i] == b'\\' && i + 1 < bs.len() {
            out.push_str(&repl[chunk..i]);
            let nx = bs[i + 1];
            match nx {
                b'\\' | b'&' => out.push(nx as char),
                b'0'..=b'9' => {
                    let g = (nx - b'0') as usize;
                    if let Some((s, e)) = locs.get(g) {
                        out.push_str(&src[s..e]);
                    }
                }
                _ => out.push(nx as char),
            }
            i += 2;
            chunk = i;
        } else {
            i += 1;
        }
    }
    if chunk < bs.len() {
        out.push_str(&repl[chunk..]);
    }
}

fn gensub_exec_into(re: &AwkRegex, src: &str, repl: &str, global: bool, nth: usize, out: &mut String) {
    // Regex-free SIMD fast path for `PREFIX(CLASS+)SUFFIX` (e.g. `ID-([0-9]+)`): uses
    // `memmem::Finder` + 256-byte ASCII class LUT, bypassing the regex DFA completely.
    if let Some(ref pcc) = re.prefix_class_cap {
        if pcc.has_cap && !gensub_repl_uses_group_gt1(repl) {
            let sb = src.as_bytes();
            let pre = pcc.prefix.len();
            let suf = pcc.suffix.len();
            let mut last = 0usize;
            let mut pos = 0usize;
            let mut count = 0usize;
            let mut matched_any = false;
            while let Some((ms, me)) = pcc.find_at(sb, pos) {
                count += 1;
                if global || count == nth {
                    out.push_str(&src[last..ms]);
                    push_gensub_repl_fixed1(out, repl, src, ms, me, pre, suf);
                    matched_any = true;
                    last = me;
                    if !global {
                        break;
                    }
                }
                pos = me;
            }
            if !matched_any {
                out.push_str(src);
            } else if last <= src.len() {
                out.push_str(&src[last..]);
            }
            return;
        }
    }
    // Pure-DFA fast path when pattern has a single fixed-offset capture group `PREFIX(INNER)SUFFIX`.
    if let Some((pre, suf)) = re.fixed_cap1 {
        if !gensub_repl_uses_group_gt1(repl) {
            let mut last = 0usize;
            let mut pos = 0usize;
            let mut count = 0usize;
            let mut prev_nonempty = false;
            let mut matched_any = false;
            while pos <= src.len() {
                let Some(m) = re.re.find_at(src, pos) else {
                    break;
                };
                let (ms, me) = (m.start(), m.end());
                if ms == me && prev_nonempty && ms == last {
                    let next = next_char_boundary(src, ms);
                    if next > src.len() {
                        break;
                    }
                    pos = next;
                    continue;
                }
                count += 1;
                prev_nonempty = me > ms;
                if global || count == nth {
                    out.push_str(&src[last..ms]);
                    push_gensub_repl_fixed1(out, repl, src, ms, me, pre, suf);
                    matched_any = true;
                    last = me;
                    if !global {
                        break;
                    }
                    if ms == me {
                        let next = next_char_boundary(src, me);
                        if me < src.len() {
                            out.push_str(&src[me..next]);
                        }
                        last = next.min(src.len());
                        pos = next;
                    } else {
                        pos = me;
                    }
                } else {
                    pos = if ms == me {
                        let next = next_char_boundary(src, me);
                        if next > src.len() {
                            break;
                        }
                        next
                    } else {
                        me
                    };
                }
            }
            if !matched_any {
                out.push_str(src);
            } else if last <= src.len() {
                out.push_str(&src[last..]);
            }
            return;
        }
    }
    if re.posix_alts.is_none() {
        let mut locs = re.cap_locs.borrow_mut().take().unwrap_or_else(|| re.re.capture_locations());
        let mut last = 0usize;
        let mut pos = 0usize;
        let mut count = 0usize;
        let mut prev_nonempty = false;
        let mut matched_any = false;
        while pos <= src.len() {
            let Some(m) = re.re.captures_read_at(&mut locs, src, pos) else {
                break;
            };
            let (ms, me) = (m.start(), m.end());
            if ms == me && prev_nonempty && ms == last {
                let next = next_char_boundary(src, ms);
                if next > src.len() {
                    break;
                }
                pos = next;
                continue;
            }
            count += 1;
            prev_nonempty = me > ms;
            if global || count == nth {
                out.push_str(&src[last..ms]);
                push_gensub_repl_locs(out, repl, src, &locs);
                matched_any = true;
                last = me;
                if !global {
                    break;
                }
                if ms == me {
                    let next = next_char_boundary(src, me);
                    if me < src.len() {
                        out.push_str(&src[me..next]);
                    }
                    last = next.min(src.len());
                    pos = next;
                } else {
                    pos = me;
                }
            } else {
                pos = if ms == me {
                    let next = next_char_boundary(src, me);
                    if next > src.len() {
                        break;
                    }
                    next
                } else {
                    me
                };
            }
        }
        *re.cap_locs.borrow_mut() = Some(locs);
        if !matched_any {
            out.push_str(src);
        } else if last <= src.len() {
            out.push_str(&src[last..]);
        }
        return;
    }
    let mut last = 0usize;
    let mut pos = 0usize;
    let mut count = 0usize;
    let mut prev_nonempty = false;
    let mut matched_any = false;
    while pos <= src.len() {
        let Some(caps) = re.captures_at_posix_spans(src, pos) else {
            break;
        };
        let (ms, me) = caps[0].unwrap();
        if ms == me && prev_nonempty && ms == last {
            let next = next_char_boundary(src, ms);
            if next > src.len() {
                break;
            }
            pos = next;
            continue;
        }
        count += 1;
        prev_nonempty = me > ms;
        if global || count == nth {
            out.push_str(&src[last..ms]);
            push_gensub_repl_spans(out, repl, src, &caps);
            matched_any = true;
            last = me;
            if !global {
                break;
            }
            if ms == me {
                let next = next_char_boundary(src, me);
                if me < src.len() {
                    out.push_str(&src[me..next]);
                }
                last = next.min(src.len());
                pos = next;
            } else {
                pos = me;
            }
        } else {
            pos = if ms == me {
                let next = next_char_boundary(src, me);
                if next > src.len() {
                    break;
                }
                next
            } else {
                me
            };
        }
    }
    if !matched_any {
        out.push_str(src);
    } else if last <= src.len() {
        out.push_str(&src[last..]);
    }
}

/// gawk `strtonum`: leading `0x`/`0X` hex or `0[0-7]+` octal (only when starting directly at `0`),
/// otherwise standard awk decimal `str_to_num`.
fn awk_strtonum(s: &str) -> f64 {
    let b = s.as_bytes();
    if b.first() == Some(&b'0') && b.len() >= 2 {
        if matches!(b[1], b'x' | b'X') && b.get(2).is_some_and(u8::is_ascii_hexdigit) {
            let mut i = 2;
            let mut v = 0.0f64;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                let d = match b[i] {
                    b'0'..=b'9' => (b[i] - b'0') as f64,
                    b'a'..=b'f' => (b[i] - b'a' + 10) as f64,
                    _ => (b[i] - b'A' + 10) as f64,
                };
                v = v * 16.0 + d;
                i += 1;
            }
            return v;
        }
        if b[1].is_ascii_digit() {
            let mut i = 1;
            let mut all_oct = true;
            while i < b.len() && b[i].is_ascii_digit() {
                if b[i] > b'7' {
                    all_oct = false;
                }
                i += 1;
            }
            let has_frac = i < b.len() && matches!(b[i], b'.' | b'e' | b'E');
            if all_oct && !has_frac {
                let mut v = 0.0f64;
                for &ch in &b[1..i] {
                    v = v * 8.0 + (ch - b'0') as f64;
                }
                return v;
            }
        }
    }
    str_to_num(s)
}

#[inline]
fn cmp_val_str_noalloc(a: &Val, b: &Val, cf: &str) -> std::cmp::Ordering {
    match (a, b) {
        (Val::Str(sa) | Val::StrNum(sa, _), Val::Str(sb) | Val::StrNum(sb, _)) => sa.as_str().cmp(sb.as_str()),
        (Val::Uninit, Val::Uninit) => std::cmp::Ordering::Equal,
        (Val::Uninit, Val::Str(sb) | Val::StrNum(sb, _)) => "".cmp(sb.as_str()),
        (Val::Str(sa) | Val::StrNum(sa, _), Val::Uninit) => sa.as_str().cmp(""),
        _ => {
            let mut ta = String::new();
            let mut tb = String::new();
            val_as_str(a, cf, &mut ta).cmp(val_as_str(b, cf, &mut tb))
        }
    }
}

#[inline]
fn cmp_awk_type_val(a: &Val, b: &Val, cf: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let a_num = matches!(a, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
    let b_num = matches!(b, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
    match (a_num, b_num) {
        (true, true) => num_of(a).partial_cmp(&num_of(b)).unwrap_or(Ordering::Equal),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => cmp_val_str_noalloc(a, b, cf),
    }
}

#[inline]
fn push_num_fast(out: &mut String, n: f64, cf: &str) {
    if n == 0.0 {
        out.push('0');
        return;
    }
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        let mut buf = [0u8; 24];
        let iv = n as i64;
        let s = if iv < 0 {
            fmt_u64_stack(iv.unsigned_abs(), b'd', &mut buf)
        } else {
            fmt_u64_stack(iv as u64, b'u', &mut buf)
        };
        if iv < 0 {
            out.push('-');
        }
        out.push_str(s);
        return;
    }
    out.push_str(&fmt_num(n, cf));
}

fn sort_awk_vals(items: &mut [Val], how: &str, cf: &str) {
    use std::cmp::Ordering;
    if how == "@unsorted" {
        return;
    }
    let desc = how.ends_with("_desc");
    // Pure-string fast path for `@val_type_*` / `@val_str_*` (common in `asort(a)` on string tables).
    if matches!(how, "@val_type_asc" | "@val_type_desc" | "@val_str_asc" | "@val_str_desc")
        && items.iter().all(|v| matches!(v, Val::Str(_)))
    {
        items.sort_by(|va, vb| {
            let (Val::Str(sa), Val::Str(sb)) = (va, vb) else { unreachable!() };
            let ord = sa.as_str().cmp(sb.as_str());
            if desc { ord.reverse() } else { ord }
        });
        return;
    }
    match how {
        "@val_num_asc" | "@val_num_desc" => items.sort_by(|va, vb| {
            let ord = num_of(va)
                .partial_cmp(&num_of(vb))
                .unwrap_or(Ordering::Equal)
                .then_with(|| cmp_val_str_noalloc(va, vb, cf));
            if desc { ord.reverse() } else { ord }
        }),
        "@val_str_asc" | "@val_str_desc" => items.sort_by(|va, vb| {
            let ord = cmp_val_str_noalloc(va, vb, cf);
            if desc { ord.reverse() } else { ord }
        }),
        _ => items.sort_by(|va, vb| {
            let ord = cmp_awk_type_val(va, vb, cf);
            if desc { ord.reverse() } else { ord }
        }),
    }
}

fn sort_awk_entries_with_idx(items: &mut [(Rc<str>, Val, usize)], how: &str, cf: &str) {
    use std::cmp::Ordering;
    if how == "@unsorted" {
        return;
    }
    let cmp_f64 = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    let desc = how.ends_with("_desc");
    items.sort_by(|(ka, va, _), (kb, vb, _)| {
        let ord = match how {
            "@val_type_asc" | "@val_type_desc" => cmp_awk_type_val(va, vb, cf),
            "@val_num_asc" | "@val_num_desc" => cmp_f64(num_of(va), num_of(vb)).then_with(|| cmp_val_str_noalloc(va, vb, cf)),
            "@val_str_asc" | "@val_str_desc" => cmp_val_str_noalloc(va, vb, cf),
            "@ind_num_asc" | "@ind_num_desc" => cmp_f64(str_to_num(ka), str_to_num(kb)).then_with(|| ka.cmp(kb)),
            "@ind_str_asc" | "@ind_str_desc" => ka.cmp(kb),
            _ => cmp_awk_type_val(va, vb, cf),
        };
        if desc { ord.reverse() } else { ord }
    });
}

fn sort_awk_entries(items: &mut [(Rc<str>, Val)], how: &str, cf: &str) {
    use std::cmp::Ordering;
    if how == "@unsorted" {
        return;
    }
    let cmp_f64 = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    let desc = how.ends_with("_desc");
    items.sort_by(|(ka, va), (kb, vb)| {
        let ord = match how {
            "@val_type_asc" | "@val_type_desc" => cmp_awk_type_val(va, vb, cf),
            "@val_num_asc" | "@val_num_desc" => cmp_f64(num_of(va), num_of(vb)).then_with(|| cmp_val_str_noalloc(va, vb, cf)),
            "@val_str_asc" | "@val_str_desc" => cmp_val_str_noalloc(va, vb, cf),
            "@ind_num_asc" | "@ind_num_desc" => cmp_f64(str_to_num(ka), str_to_num(kb)).then_with(|| ka.cmp(kb)),
            "@ind_str_asc" | "@ind_str_desc" => ka.cmp(kb),
            _ => cmp_awk_type_val(va, vb, cf),
        };
        if desc { ord.reverse() } else { ord }
    });
}

fn is_builtin_sort_order(s: &str) -> bool {
    matches!(
        s,
        "@unsorted"
            | "@ind_str_asc"
            | "@ind_str_desc"
            | "@ind_num_asc"
            | "@ind_num_desc"
            | "@val_type_asc"
            | "@val_type_desc"
            | "@val_str_asc"
            | "@val_str_desc"
            | "@val_num_asc"
            | "@val_num_desc"
    )
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut raw_bytes: Vec<u8> = Vec::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '\\' || i + 1 >= cs.len() {
            if !raw_bytes.is_empty() {
                out.push_str(&bytes_to_awk_str(&raw_bytes));
                raw_bytes.clear();
            }
            out.push(cs[i]);
            i += 1;
            continue;
        }
        i += 1;
        match cs[i] {
            'x' => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 2 && i + 1 < cs.len() {
                    if let Some(d) = cs[i + 1].to_digit(16) {
                        v = (v << 4) | d;
                        i += 1;
                        k += 1;
                    } else {
                        break;
                    }
                }
                if k > 0 {
                    raw_bytes.push((v & 0xff) as u8);
                } else {
                    if !raw_bytes.is_empty() {
                        out.push_str(&bytes_to_awk_str(&raw_bytes));
                        raw_bytes.clear();
                    }
                    out.push('\\');
                    out.push('x');
                }
            }
            '0'..='7' => {
                let mut v = 0u32;
                let mut k = 0;
                while k < 3 && i < cs.len() {
                    if let Some(d) = cs[i].to_digit(8) {
                        v = (v << 3) | d;
                        i += 1;
                        k += 1;
                    } else {
                        break;
                    }
                }
                i -= 1;
                raw_bytes.push((v & 0xff) as u8);
            }
            other => {
                if !raw_bytes.is_empty() {
                    out.push_str(&bytes_to_awk_str(&raw_bytes));
                    raw_bytes.clear();
                }
                match other {
                    'a' => out.push('\x07'),
                    'b' => out.push('\x08'),
                    'f' => out.push('\x0c'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'v' => out.push('\x0b'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '/' => out.push('/'),
                    o => {
                        out.push('\\');
                        out.push(o);
                    }
                }
            }
        }
        i += 1;
    }
    if !raw_bytes.is_empty() {
        out.push_str(&bytes_to_awk_str(&raw_bytes));
    }
    out
}

fn arith(op: &str, x: f64, y: f64) -> Result<f64, Ctl> {
    Ok(match op {
        "+" => x + y,
        "-" => x - y,
        "*" => x * y,
        "/" => {
            if y == 0.0 {
                return Err(Ctl::Err("division by zero attempted".into()));
            }
            x / y
        }
        "%" => {
            if y == 0.0 {
                return Err(Ctl::Err("division by zero attempted in `%'".into()));
            }
            x % y
        }
        "^" => {
            if y == y.trunc() && y.abs() < 1024.0 {
                x.powi(y as i32)
            } else {
                x.powf(y)
            }
        }
        _ => 0.0,
    })
}

// ===================================================================== entry points

pub fn main(args: Vec<String>) -> i32 {
    let io = Io::from_std();
    run(args, &io, std::env::current_dir().unwrap_or_default())
}

/// Zero-pipe / zero-thread in-memory `awk` for stdin-only `$(echo/printf ... | awk ...)`:
/// skips `std::env::vars_os()`, 256 KiB `BufReader`, 64 KiB `BufWriter`, OS pipes, and threads.
/// Returns `None` if files, `-f`, `ENVIRON`, `system`, `getline`, `|`, or `ARGV` appear (caller falls back).
pub fn run_in_mem(args: &[String], input: &[u8], io: &Io, cwd: std::path::PathBuf) -> Option<(Vec<u8>, i32)> {
    let mut fs: Option<String> = None;
    let mut assigns: Vec<(String, String)> = vec![];
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if let Some(rest) = a.strip_prefix("-F") {
            if rest.is_empty() {
                i += 1;
                fs = Some(args.get(i)?.clone());
            } else {
                fs = Some(rest.to_string());
            }
        } else if let Some(rest) = a.strip_prefix("-v") {
            let kv = if rest.is_empty() {
                i += 1;
                args.get(i)?.clone()
            } else {
                rest.to_string()
            };
            let (k, v) = kv.split_once('=')?;
            if k == "ENVIRON" {
                return None;
            }
            assigns.push((k.to_string(), unescape(v)));
        } else if a.starts_with('-') && a.len() > 1 {
            if a == "--posix" || a == "--traditional" {
                // accepted
            } else {
                return None;
            }
        } else {
            break;
        }
        i += 1;
    }
    let src = args.get(i)?;
    i += 1;
    if i < args.len() {
        return None;
    }
    if src.contains("ENVIRON")
        || src.contains("system")
        || src.contains("getline")
        || src.contains("ARGV")
        || src.contains('|')
    {
        return None;
    }
    let toks = lex(src).ok()?;
    let mut p = Parser { t: toks, p: 0, regexes: vec![], no_gt: 0, no_in: 0, block_ctx: 0, in_func: false, loop_depth: 0, switch_depth: 0 };
    let prog = p.program().ok()?;
    let mut regs = Vec::with_capacity(prog.regexes.len());
    for r in &prog.regexes {
        regs.push(Rc::new(compile_awk_re(r, false).ok()?));
    }
    let mut it = Interp {
        prog: &prog,
        regs,
        dyn_re: crate::applets::grep::BoundedReCache::new(256),
        globals: Globals::default(),
        sp: Specials::default(),
        frames: vec![],
        frame_pool: Vec::new(),
        fields: vec![String::new()],
        fields_valid: true,
        record_valid: true,
        field_spans: Vec::new(),
        span_cursor: 0,
        span_fs: None,
        span_done: false,
        field_mode: 0,
        nf: 0,
        out: Some(AwkOut::Mem(Vec::with_capacity(64))),
        mem_stdin: Some(input.to_vec()),
        outs: Vec::new(),
        ins: Vec::new(),
        io,
        cwd,
        env_override: None,
        argv_idx: 1,
        any_file_opened: false,
        stdin_fallback_done: false,
        cur: None,
        file_active: false,
        rec_buf: Vec::new(),
        fmt_buf: String::new(),
        fmt_args: Vec::new(),
        fmt_cache: None,
        sub_buf: String::new(),
        fpat_cache: None,
        fs_cache: None,
        patsplit_cache: None,
        fw_cache: None,
        rs_cache: None,
        forin_hint: None,
        range_on: vec![false; prog.rules.len()],
        rand_seed: 0.0,
        rng: 0x2545F4914F6CDD1D,
        exiting: None,
        open_err: false,
        broken: false,
    };
    let g = &mut it.globals;
    for (k, v) in [("FS", " "), ("FPAT", ""), ("FIELDWIDTHS", ""), ("OFS", " "), ("ORS", "\n"), ("RS", "\n"), ("RT", ""), ("SUBSEP", "\x1c"), ("CONVFMT", "%.6g"), ("OFMT", "%.6g"), ("FILENAME", ""), ("ERRNO", "")] {
        g.insert(k.into(), Cell::Scalar(val_str_ref(v)));
    }
    for k in ["NR", "FNR", "RSTART", "IGNORECASE"] {
        g.insert(k.into(), Cell::Scalar(Val::Num(0.0)));
    }
    g.insert("RLENGTH".into(), Cell::Scalar(Val::Num(-1.0)));
    g.insert("ENVIRON".into(), Cell::Array(Rc::new(RefCell::new(OrdMap::default()))));
    let argv: Arr = Rc::new(RefCell::new(OrdMap::default()));
    argv.borrow_mut().set("0".into(), val_str_ref("awk"));
    g.insert("ARGV".into(), Cell::Array(argv));
    g.insert("ARGC".into(), Cell::Scalar(Val::Num(1.0)));
    g.insert("ARGIND".into(), Cell::Scalar(Val::Num(0.0)));
    g.insert("PROCINFO".into(), Cell::Array(Rc::new(RefCell::new(OrdMap::default()))));
    it.sp = Specials {
        nr: g.slot_of("NR"),
        fnr: g.slot_of("FNR"),
        fs: g.slot_of("FS"),
        fpat: g.slot_of("FPAT"),
        fieldwidths: g.slot_of("FIELDWIDTHS"),
        ignorecase: g.slot_of("IGNORECASE"),
        rs: g.slot_of("RS"),
        rt: g.slot_of("RT"),
        ofs: g.slot_of("OFS"),
        ors: g.slot_of("ORS"),
        convfmt: g.slot_of("CONVFMT"),
        ofmt: g.slot_of("OFMT"),
        subsep: g.slot_of("SUBSEP"),
        rstart: g.slot_of("RSTART"),
        rlength: g.slot_of("RLENGTH"),
        procinfo: g.slot_of("PROCINFO"),
    };
    if let Some(f) = fs {
        let f = if f == "t" { "\t".to_string() } else { unescape(&f) };
        it.globals.insert("FS".into(), Cell::Scalar(val_str(f)));
    }
    for (k, v) in assigns {
        it.set_var(&k, strnum(&v));
    }
    let st = it.run();
    let out_bytes = match it.out.take() {
        Some(AwkOut::Mem(v)) => v,
        _ => Vec::new(),
    };
    Some((out_bytes, st))
}

/// `awk [-F fs] [-v var=val]... [-f progfile | 'prog'] [file|var=val]...`
pub fn run(args: Vec<String>, io: &Io, cwd: std::path::PathBuf) -> i32 {
    run_with_env(args, io, cwd, None)
}

pub fn run_with_env(args: Vec<String>, io: &Io, cwd: std::path::PathBuf, env_override: Option<Vec<(String, String)>>) -> i32 {
    let mut fs: Option<String> = None;
    let mut assigns: Vec<(String, String)> = vec![];
    let mut progfiles: Vec<String> = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "--version" || a == "-V" {
            io.out("flash-sh awk (POSIX awk subset + common gawk extensions)\n");
            return 0;
        }
        if let Some(rest) = a.strip_prefix("-F") {
            if rest.is_empty() {
                i += 1;
                fs = args.get(i).cloned();
            } else {
                fs = Some(rest.to_string());
            }
        } else if let Some(rest) = a.strip_prefix("-v") {
            let kv = if rest.is_empty() {
                i += 1;
                args.get(i).cloned().unwrap_or_default()
            } else {
                rest.to_string()
            };
            match kv.split_once('=') {
                Some((k, v)) => assigns.push((k.to_string(), unescape(v))),
                None => {
                    io.errf(format_args!("awk: `{}' argument to `-v' not in `var=value' form\n", kv));
                    return 2;
                }
            }
        } else if let Some(rest) = a.strip_prefix("-f") {
            if rest.is_empty() {
                i += 1;
                progfiles.push(args.get(i).cloned().unwrap_or_default());
            } else {
                progfiles.push(rest.to_string());
            }
        } else if a.starts_with('-') && a.len() > 1 && a != "-" {
            if a == "--posix" || a == "--traditional" || a == "-e" {
                if a == "-e" {
                    i += 1;
                    if let Some(p) = args.get(i) {
                        progfiles.push(format!("\u{0}{}", p));
                    }
                }
            } else {
                io.errf(format_args!("awk: unknown option {}\n", a));
                return 2;
            }
        } else {
            break;
        }
        i += 1;
    }
    let src = if progfiles.is_empty() {
        match args.get(i) {
            Some(p) => {
                i += 1;
                p.clone()
            }
            None => {
                io.err("usage: awk [-F fs][-v var=value][prog | -f progfile][file ...]\n");
                return 2;
            }
        }
    } else {
        let mut s = String::new();
        for p in &progfiles {
            if let Some(inline) = p.strip_prefix('\u{0}') {
                s.push_str(inline);
            } else if let Some(fd_num) = if p == "-" { Some(0) } else { awk_dev_fd(p) } {
                let mut b = Vec::new();
                let res = if let Some(fd) = io.get_fd(fd_num) {
                    let mut r = &**fd;
                    std::io::Read::read_to_end(&mut r, &mut b)
                } else if cfg!(windows) || fd_num <= 2 {
                    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "Bad file descriptor"))
                } else {
                    std::fs::read(crate::path::resolve(&cwd, p)).map(|v| {
                        let n = v.len();
                        b = v;
                        n
                    })
                };
                match res {
                    Ok(_) => s.push_str(&bytes_to_string(b)),
                    Err(e) => {
                        io.errf(format_args!("awk: fatal: can't open source file `{}' for reading: {}\n", p, crate::shell::io_err_text(&e)));
                        return 2;
                    }
                }
            } else {
                match std::fs::read(crate::path::resolve(&cwd, p)) {
                    Ok(b) => s.push_str(&bytes_to_string(b)),
                    Err(e) => {
                        io.errf(format_args!("awk: fatal: can't open source file `{}' for reading: {}\n", p, crate::shell::io_err_text(&e)));
                        return 2;
                    }
                }
            }
            s.push('\n');
        }
        s
    };
    let files: Vec<String> = args[i.min(args.len())..].to_vec();
    let toks = match lex(&src) {
        Ok(t) => t,
        Err(e) => {
            io.errf(format_args!("awk: {}\n", e));
            return 1;
        }
    };
    let mut p = Parser { t: toks, p: 0, regexes: vec![], no_gt: 0, no_in: 0, block_ctx: 0, in_func: false, loop_depth: 0, switch_depth: 0 };
    let prog = match p.program() {
        Ok(pr) => pr,
        Err(e) => {
            io.errf(format_args!("awk: {}\n", e));
            return 1;
        }
    };
    let mut regs = vec![];
    for r in &prog.regexes {
        match compile_awk_re(r, false) {
            Ok(x) => regs.push(Rc::new(x)),
            Err(e) => {
                io.errf(format_args!("awk: {}\n", e));
                return 2;
            }
        }
    }
    let out = io.fds[1].as_deref().map(|f| AwkOut::File(std::io::BufWriter::with_capacity(64 * 1024, f)));
    let mut it = Interp {
        prog: &prog,
        regs,
        dyn_re: crate::applets::grep::BoundedReCache::new(2048),
        globals: Globals::default(),
        sp: Specials::default(),
        frames: vec![],
        frame_pool: Vec::new(),
        fields: vec![String::new()],
        fields_valid: true,
        record_valid: true,
        field_spans: Vec::new(),
        span_cursor: 0,
        span_fs: None,
        span_done: false,
        field_mode: 0,
        nf: 0,
        out,
        mem_stdin: None,
        outs: Vec::new(),
        ins: Vec::new(),
        io,
        cwd,
        env_override,
        argv_idx: 1,
        any_file_opened: false,
        stdin_fallback_done: false,
        cur: None,
        file_active: false,
        rec_buf: Vec::new(),
        fmt_buf: String::new(),
        fmt_args: Vec::new(),
        fmt_cache: None,
        sub_buf: String::new(),
        fpat_cache: None,
        fs_cache: None,
        patsplit_cache: None,
        fw_cache: None,
        rs_cache: None,
        forin_hint: None,
        range_on: vec![false; prog.rules.len()],
        rand_seed: 0.0,
        rng: 0x2545F4914F6CDD1D,
        exiting: None,
        open_err: false,
        broken: false,
    };
    let g = &mut it.globals;
    for (k, v) in [("FS", " "), ("FPAT", ""), ("FIELDWIDTHS", ""), ("OFS", " "), ("ORS", "\n"), ("RS", "\n"), ("RT", ""), ("SUBSEP", "\x1c"), ("CONVFMT", "%.6g"), ("OFMT", "%.6g"), ("FILENAME", ""), ("ERRNO", "")] {
        g.insert(k.into(), Cell::Scalar(val_str_ref(v)));
    }
    for k in ["NR", "FNR", "RSTART", "IGNORECASE"] {
        g.insert(k.into(), Cell::Scalar(Val::Num(0.0)));
    }
    g.insert("RLENGTH".into(), Cell::Scalar(Val::Num(-1.0)));
    let env: Arr = Rc::new(RefCell::new(OrdMap::default()));
    let need_env = src.contains("ENVIRON")
        || assigns.iter().any(|(k, _)| k == "ENVIRON")
        || (it.env_override.is_some() && (src.contains("strftime") || src.contains("mktime")));
    if need_env {
        if let Some(ref ev) = it.env_override {
            for (k, v) in ev {
                env.borrow_mut().set(k.clone(), strnum(v));
            }
        } else {
            let inherited_encoded = crate::shell::INHERITED_ENCODED.load(std::sync::atomic::Ordering::Relaxed);
            for (k, v) in std::env::vars_os() {
                let val = crate::shell::encode_os_str(&v, inherited_encoded);
                env.borrow_mut().set(k.to_string_lossy().into_owned(), strnum(&val));
            }
        }
    }
    g.insert("ENVIRON".into(), Cell::Array(env));
    let argv: Arr = Rc::new(RefCell::new(OrdMap::default()));
    argv.borrow_mut().set("0".into(), val_str_ref("awk"));
    for (k, f) in files.iter().enumerate() {
        argv.borrow_mut().set((k + 1).to_string(), strnum(f));
    }
    g.insert("ARGV".into(), Cell::Array(argv));
    g.insert("ARGC".into(), Cell::Scalar(Val::Num((files.len() + 1) as f64)));
    g.insert("ARGIND".into(), Cell::Scalar(Val::Num(0.0)));
    let procinfo: Arr = Rc::new(RefCell::new(OrdMap::default()));
    g.insert("PROCINFO".into(), Cell::Array(procinfo));
    it.sp = Specials {
        nr: g.slot_of("NR"),
        fnr: g.slot_of("FNR"),
        fs: g.slot_of("FS"),
        fpat: g.slot_of("FPAT"),
        fieldwidths: g.slot_of("FIELDWIDTHS"),
        ignorecase: g.slot_of("IGNORECASE"),
        rs: g.slot_of("RS"),
        rt: g.slot_of("RT"),
        ofs: g.slot_of("OFS"),
        ors: g.slot_of("ORS"),
        convfmt: g.slot_of("CONVFMT"),
        ofmt: g.slot_of("OFMT"),
        subsep: g.slot_of("SUBSEP"),
        rstart: g.slot_of("RSTART"),
        rlength: g.slot_of("RLENGTH"),
        procinfo: g.slot_of("PROCINFO"),
    };
    let g = &mut it.globals;
    if let Some(f) = fs {
        let f = if f == "t" { "\t".to_string() } else { unescape(&f) };
        g.insert("FS".into(), Cell::Scalar(val_str(f)));
    }
    for (k, v) in assigns {
        it.set_var(&k, strnum(&v));
    }
    it.run()
}
