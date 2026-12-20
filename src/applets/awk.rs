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
    "length", "substr", "index", "split", "patsplit", "sub", "gsub", "gensub", "match", "sprintf", "tolower", "toupper", "strtonum", "asort", "asorti",
    "int", "sqrt", "exp", "log", "sin", "cos", "atan2", "rand", "srand", "system", "close", "fflush",
];
const OPS: &[&str] = &[
    "+=", "-=", "*=", "/=", "%=", "^=", "**=", "**", "==", "<=", ">=", "!=", "++", "--", "&&", "||", ">>", "!~", "+", "-", "*", "/",
    "%", "^", "!", ">", "<", "|", "?", ":", "~", "$", "=", "(", ")", "[", "]", "{", "}", ",", ";",
];

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out: Vec<Tok> = vec![];
    let regex_ok = |prev: Option<&Tok>| -> bool {
        !matches!(
            prev,
            Some(Tok::Num(_)) | Some(Tok::Str(_)) | Some(Tok::Name(_)) | Some(Tok::Builtin(_)) | Some(Tok::Ere(_))
                | Some(Tok::Op(")")) | Some(Tok::Op("]")) | Some(Tok::Op("$")) | Some(Tok::Op("++")) | Some(Tok::Op("--"))
        )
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
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' && i + 1 < c.len() {
                    i += 1;
                    let e = c[i];
                    match e {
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
                        '\n' => {}
                        '0'..='7' => {
                            let mut v = 0u32;
                            let mut k = 0;
                            while k < 3 && i < c.len() && c[i].is_digit(8) {
                                v = v * 8 + c[i].to_digit(8).unwrap();
                                i += 1;
                                k += 1;
                            }
                            i -= 1;
                            s.push(char::from_u32(v).unwrap_or('?'));
                        }
                        other => {
                            // gawk keeps the backslash for unknown escapes in strings used as regexps
                            s.push('\\');
                            s.push(other);
                        }
                    }
                    i += 1;
                    continue;
                }
                s.push(c[i]);
                i += 1;
            }
            if i >= c.len() {
                return Err("unterminated string".into());
            }
            i += 1;
            out.push(Tok::Str(s));
            continue;
        }
        if ch == '/' && regex_ok(out.last()) {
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

/// Where a global variable lives in `Globals::vals`, found by name on first use and then
/// remembered in the AST node (variable lookups were the hot path: a hash per access).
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
    Call(String, Vec<Expr>),
    Builtin(String, Vec<Expr>),
    Getline(Option<Box<Expr>>, Option<Box<Expr>>, bool), // var, source, source is a command
    Group(Box<Expr>),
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
    body: Stmt,
}

struct Program {
    begin: Vec<Stmt>,
    beginfile: Vec<Stmt>,
    endfile: Vec<Stmt>,
    end: Vec<Stmt>,
    rules: Vec<(Pattern, Option<Stmt>)>,
    funcs: Vec<(String, Rc<Func>)>,
    regexes: Vec<String>,
}

// ===================================================================== parser

struct Parser {
    t: Vec<Tok>,
    p: usize,
    regexes: Vec<String>,
    no_gt: usize,
    no_in: usize,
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
        let mut prog = Program { begin: vec![], beginfile: vec![], endfile: vec![], end: vec![], rules: vec![], funcs: Vec::new(), regexes: vec![] };
        self.skip_terms();
        while !matches!(self.peek(), Tok::Eof) {
            if self.is_kw("BEGIN") {
                self.next();
                self.skip_nl();
                prog.begin.push(self.block()?);
            } else if self.is_kw("BEGINFILE") {
                self.next();
                self.skip_nl();
                prog.beginfile.push(self.block()?);
            } else if self.is_kw("ENDFILE") {
                self.next();
                self.skip_nl();
                prog.endfile.push(self.block()?);
            } else if self.is_kw("END") {
                self.next();
                self.skip_nl();
                prog.end.push(self.block()?);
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
                let body = self.block()?;
                let f = Rc::new(Func { params, body });
                if let Some(slot) = prog.funcs.iter_mut().find(|(n, _)| *n == name) {
                    slot.1 = f;
                } else {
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
                    let b = self.stmt_body()?;
                    return Ok(Stmt::While(c, Box::new(b)));
                }
                "do" => {
                    self.next();
                    let b = self.stmt_body()?;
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
                                let b = self.stmt_body()?;
                                return Ok(Stmt::ForIn(v, a, Box::new(b)));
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
                    let b = self.stmt_body()?;
                    return Ok(Stmt::For(init, cond, step, Box::new(b)));
                }
                "break" => {
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Break);
                }
                "continue" => {
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Continue);
                }
                "next" => {
                    self.next();
                    self.simple_end()?;
                    return Ok(Stmt::Next);
                }
                "nextfile" => {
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
            if args.len() == 1 && matches!(&args[0], Expr::Call(n, _) if n == "\u{0}list") {
                if let Expr::Call(_, inner) = args.pop().unwrap() {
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
                Expr::Call(n, v) if n == "\u{0}list" => v,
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
            Tok::Op(o) => matches!(*o, "$" | "(" | "!" | "-" | "+" | "++" | "--"),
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
                    return Ok(Expr::Call("\u{0}list".into(), v));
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
                Ok(Expr::Call(n, args))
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
    let t = s.trim_matches(|c| c == ' ' || c == '\t' || c == '\n' || c == '\r');
    if t.is_empty() {
        return None;
    }
    let b = t.as_bytes();
    let mut i = 0;
    if b[i] == b'+' || b[i] == b'-' {
        i += 1;
    }
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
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
    t.parse().ok()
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
    sprintf(fmt, &[Val::Num(n)])
}

// ===================================================================== sprintf

fn sprintf(fmt: &str, args: &[Val]) -> String {
    let f: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut ai = 0;
    let mut i = 0;
    let next_arg = |ai: &mut usize| -> Val {
        let v = args.get(*ai).cloned().unwrap_or(Val::Uninit);
        *ai += 1;
        v
    };
    while i < f.len() {
        if f[i] != '%' {
            out.push(f[i]);
            i += 1;
            continue;
        }
        if f.get(i + 1) == Some(&'%') {
            out.push('%');
            i += 2;
            continue;
        }
        let mut j = i + 1;
        let mut flags = String::new();
        while j < f.len() && "-+ #0".contains(f[j]) {
            flags.push(f[j]);
            j += 1;
        }
        const MAX_PRINTF_PAD: usize = 1024 * 1024;
        let mut width: Option<usize> = None;
        if j < f.len() && f[j] == '*' {
            let w = num_of(&next_arg(&mut ai));
            let w = if w.is_finite() { w as i64 } else { 0 };
            if w < 0 {
                flags.push('-');
            }
            width = Some((w.unsigned_abs() as usize).min(MAX_PRINTF_PAD));
            j += 1;
        } else {
            let s = j;
            while j < f.len() && f[j].is_ascii_digit() {
                j += 1;
            }
            if j > s {
                width = Some(
                    f[s..j]
                        .iter()
                        .collect::<String>()
                        .parse::<usize>()
                        .unwrap_or(MAX_PRINTF_PAD)
                        .min(MAX_PRINTF_PAD),
                );
            }
        }
        let mut prec: Option<usize> = None;
        if j < f.len() && f[j] == '.' {
            j += 1;
            if j < f.len() && f[j] == '*' {
                let p = num_of(&next_arg(&mut ai));
                let p = if p.is_finite() && p > 0.0 { p.min(MAX_PRINTF_PAD as f64) as usize } else { 0 };
                prec = Some(p);
                j += 1;
            } else {
                let s = j;
                while j < f.len() && f[j].is_ascii_digit() {
                    j += 1;
                }
                prec = Some(if j == s {
                    0
                } else {
                    f[s..j]
                        .iter()
                        .collect::<String>()
                        .parse::<usize>()
                        .unwrap_or(MAX_PRINTF_PAD)
                        .min(MAX_PRINTF_PAD)
                });
            }
        }
        while j < f.len() && "hlLqjzt".contains(f[j]) {
            j += 1;
        }
        if j >= f.len() {
            out.extend(f[i..].iter());
            break;
        }
        let conv = f[j];
        i = j + 1;
        let left = flags.contains('-');
        let zero = flags.contains('0') && !left;
        let body = match conv {
            'd' | 'i' | 'o' | 'x' | 'X' | 'u' => {
                let v = num_of(&next_arg(&mut ai));
                let n = if v.is_finite() { v.trunc() } else { 0.0 };
                let neg = n < 0.0;
                let a = n.abs();
                let mut digits = match conv {
                    'o' => format!("{:o}", a as u64),
                    'x' => format!("{:x}", a as u64),
                    'X' => format!("{:X}", a as u64),
                    _ => {
                        if a < 1e18 {
                            format!("{}", a as u64)
                        } else {
                            format!("{:.0}", a)
                        }
                    }
                };
                if let Some(p) = prec {
                    if p == 0 && a == 0.0 {
                        digits.clear();
                    } else if digits.len() < p {
                        let mut z = "0".repeat(p - digits.len());
                        z.push_str(&digits);
                        digits = z;
                    }
                }
                if flags.contains('#') && a != 0.0 {
                    match conv {
                        'x' => digits.insert_str(0, "0x"),
                        'X' => digits.insert_str(0, "0X"),
                        'o' => digits.insert(0, '0'),
                        _ => {}
                    }
                }
                let sign = if neg {
                    "-"
                } else if flags.contains('+') && matches!(conv, 'd' | 'i') {
                    "+"
                } else if flags.contains(' ') && matches!(conv, 'd' | 'i') {
                    " "
                } else {
                    ""
                };
                if zero && prec.is_none() {
                    let w = width.unwrap_or(0);
                    if digits.len() + sign.len() < w {
                        let mut z = "0".repeat(w - digits.len() - sign.len());
                        z.push_str(&digits);
                        digits = z;
                    }
                }
                format!("{}{}", sign, digits)
            }
            'e' | 'E' | 'f' | 'F' | 'g' | 'G' => {
                let v = num_of(&next_arg(&mut ai));
                let p = prec.unwrap_or(6).min(1024);
                let mut s = if v.is_infinite() {
                    "inf".to_string()
                } else if v.is_nan() {
                    "nan".to_string()
                } else {
                    match conv {
                        'f' | 'F' => format!("{:.*}", p, v.abs()),
                        'e' | 'E' => crate::builtins::c_exp(v.abs(), p, conv == 'E'),
                        _ => crate::builtins::c_general(v.abs(), p, conv == 'G', flags.contains('#')),
                    }
                };
                if flags.contains('#') && p == 0 && matches!(conv, 'f' | 'F') {
                    s.push('.');
                }
                let sign = if v.is_sign_negative() && !(v == 0.0 && !v.is_sign_negative()) && (v != 0.0 || v.is_sign_negative()) && v < 0.0 {
                    "-"
                } else if flags.contains('+') {
                    "+"
                } else if flags.contains(' ') {
                    " "
                } else {
                    ""
                };
                if zero && v.is_finite() {
                    let w = width.unwrap_or(0);
                    if s.len() + sign.len() < w {
                        let mut z = "0".repeat(w - s.len() - sign.len());
                        z.push_str(&s);
                        s = z;
                    }
                }
                format!("{}{}", sign, s)
            }
            'c' => {
                let v = next_arg(&mut ai);
                match v {
                    Val::Num(n) => char::from_u32(n as u32).map(|c| c.to_string()).unwrap_or_default(),
                    Val::StrNum(ref s, _) | Val::Str(ref s) => s.chars().next().map(|c| c.to_string()).unwrap_or_default(),
                    Val::Uninit => String::new(),
                }
            }
            's' => {
                let v = next_arg(&mut ai);
                let mut s = str_of(&v, "%.6g");
                if let Some(p) = prec {
                    s = s.chars().take(p).collect();
                }
                s
            }
            other => {
                out.push('%');
                out.push(other);
                continue;
            }
        };
        let len = body.chars().count();
        let w = width.unwrap_or(0);
        if len < w {
            let pad = " ".repeat(w - len);
            if left {
                out.push_str(&body);
                out.push_str(&pad);
            } else {
                out.push_str(&pad);
                out.push_str(&body);
            }
        } else {
            out.push_str(&body);
        }
    }
    out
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

/// Insertion-ordered map (so `for (k in a)` is stable and predictable) with O(n) key iteration
/// (no sorting) and FxHash lookups.
#[derive(Default)]
struct OrdMap {
    map: HashMap<Rc<str>, usize>,
    entries: Vec<Option<(Rc<str>, Val)>>,
}

impl OrdMap {
    #[inline]
    fn get(&self, k: &str) -> Option<&Val> {
        self.map.get(k).and_then(|&i| self.entries[i].as_ref().map(|(_, v)| v))
    }
    #[inline]
    fn set(&mut self, k: String, v: Val) {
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
    fn remove(&mut self, k: &str) {
        if let Some(i) = self.map.remove(k) {
            self.entries[i] = None;
        }
    }
    /// `m[k] += d` for a numeric step: (old, new) value; the key is copied only when it is new
    #[inline]
    fn add_num(&mut self, k: &str, d: f64) -> (f64, f64) {
        if let Some(&i) = self.map.get(k) {
            if let Some(ref mut e) = self.entries[i] {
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
    fn keys(&self) -> Vec<Rc<str>> {
        let mut out = Vec::with_capacity(self.map.len());
        for e in &self.entries {
            if let Some((k, _)) = e {
                out.push(k.clone());
            }
        }
        out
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

fn expr_can_mutate(e: &Expr) -> bool {
    match e {
        Expr::Num(_) | Expr::Str(_) | Expr::Ere(_) | Expr::Var(..) => false,
        Expr::Field(a) | Expr::Group(a) | Expr::Not(a) | Expr::Neg(a) | Expr::Plus(a) => expr_can_mutate(a),
        Expr::Bin(_, a, b)
        | Expr::Cmp(_, a, b)
        | Expr::Concat(a, b)
        | Expr::Match(_, a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b) => expr_can_mutate(a) || expr_can_mutate(b),
        Expr::Cond(a, b, c) => expr_can_mutate(a) || expr_can_mutate(b) || expr_can_mutate(c),
        Expr::Index(_, idx, _) | Expr::In(idx, _) => idx.iter().any(expr_can_mutate),
        Expr::Builtin(name, args) => {
            matches!(
                name.as_str(),
                "sub" | "gsub" | "split" | "patsplit" | "match" | "asort" | "asorti" | "system" | "close" | "fflush" | "rand" | "srand"
            ) || args.iter().any(expr_can_mutate)
        }
        Expr::Assign(..) | Expr::Incr(..) | Expr::Call(..) | Expr::Getline(..) => true,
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
    /// `slot_of` remembered in the AST node
    fn slot(&mut self, k: &str, cache: &Slot) -> usize {
        let c = cache.0.get();
        if c != u32::MAX {
            return c as usize;
        }
        let i = self.slot_of(k);
        cache.0.set(i as u32);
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

enum OutStream {
    File(std::io::BufWriter<std::fs::File>),
    Cmd(std::process::Child),
}

enum InStream {
    File(std::io::BufReader<std::fs::File>),
    Cmd(std::process::Child, std::io::BufReader<std::fs::File>),
}

struct Interp<'a> {
    prog: &'a Program,
    regs: Vec<Rc<Regex>>,
    dyn_re: Vec<(String, bool, Rc<Regex>)>,
    globals: Globals,
    sp: Specials,
    frames: Vec<HashMap<String, Cell>>,
    fields: Vec<String>, // fields[0] = $0
    fields_valid: bool,
    record_valid: bool,
    field_mode: u8, // 0 = FS, 1 = FPAT, 2 = FIELDWIDTHS
    nf: usize,
    out: Option<std::io::BufWriter<&'a std::fs::File>>,
    outs: Vec<(String, OutStream)>,
    ins: Vec<(String, InStream)>,
    io: &'a Io,
    cwd: std::path::PathBuf,
    env_override: Option<Vec<(String, String)>>,
    // main input
    files: Vec<String>,
    file_idx: usize,
    cur: Option<std::io::BufReader<std::fs::File>>,
    file_active: bool,
    rec_buf: Vec<u8>,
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

    /// a Var node: function parameter by name, else its cached global slot
    fn get_var_at(&mut self, name: &str, slot: &Slot) -> Val {
        if name == "NF" || self.frames.last().map_or(false, |f| f.contains_key(name)) {
            return self.get_var(name);
        }
        let i = self.globals.slot(name, slot);
        match &self.globals.vals[i] {
            Cell::Untyped => {
                self.globals.vals[i] = Cell::Scalar(Val::Uninit);
                Val::Uninit
            }
            Cell::Scalar(v) => v.clone(),
            Cell::Array(_) => Val::Uninit,
        }
    }

    fn set_var_at(&mut self, name: &str, slot: &Slot, v: Val) {
        if name == "NF" || self.frames.last().map_or(false, |f| f.contains_key(name)) {
            return self.set_var(name, v);
        }
        let i = self.globals.slot(name, slot);
        if i == self.sp.fs || i == self.sp.fpat || i == self.sp.fieldwidths {
            // Mutating FS/FPAT/FIELDWIDTHS mid-record only affects subsequent records (gawk).
            if !self.fields_valid && !self.fields.is_empty() {
                self.split_fields();
            }
            self.field_mode = if i == self.sp.fs { 0 } else if i == self.sp.fpat { 1 } else { 2 };
        }
        self.globals.vals[i] = Cell::Scalar(v);
    }

    fn get_array_at(&mut self, name: &str, slot: &Slot) -> EResult<Arr> {
        if self.frames.last().map_or(false, |f| f.contains_key(name)) {
            return self.get_array(name);
        }
        let i = self.globals.slot(name, slot);
        match &self.globals.vals[i] {
            Cell::Array(a) => Ok(a.clone()),
            Cell::Untyped => {
                let a: Arr = Rc::new(RefCell::new(OrdMap::default()));
                self.globals.vals[i] = Cell::Array(a.clone());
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

    fn sget(&mut self, name: &str) -> String {
        let v = self.get_var(name);
        if let Val::Num(_) = v {
            let cf = self.convfmt();
            return str_of(&v, &cf);
        }
        str_of(&v, "")
    }

    /// `sget` for per-record lookups (RS, FS): a string value is shared, not copied.
    #[allow(dead_code)]
    fn sget_rc(&mut self, name: &str) -> Rc<String> {
        match self.get_var(name) {
            Val::Str(s) | Val::StrNum(s, _) => s,
            Val::Uninit => Rc::new(String::new()),
            v => {
                let cf = self.convfmt();
                Rc::new(str_of(&v, &cf))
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
        if matches!(name, "FS" | "FPAT" | "FIELDWIDTHS") {
            if !self.fields_valid && !self.fields.is_empty() {
                self.split_fields();
            }
            self.field_mode = match name {
                "FS" => 0,
                "FPAT" => 1,
                _ => 2,
            };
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

    fn regex(&mut self, src: &str) -> Result<Rc<Regex>, Ctl> {
        let ic = self.icase();
        if let Some((_, _, r)) = self.dyn_re.iter().find(|(k, c, _)| *c == ic && k == src) {
            return Ok(r.clone());
        }
        let r = Rc::new(compile_re(src, ic).map_err(Ctl::Err)?);
        if self.dyn_re.len() > 256 {
            self.dyn_re.clear();
        }
        self.dyn_re.push((src.to_string(), ic, r.clone()));
        Ok(r)
    }

    fn reg_at(&mut self, i: usize) -> EResult<Rc<Regex>> {
        if !self.icase() {
            return Ok(self.regs[i].clone());
        }
        let src = self.prog.regexes[i].as_str();
        self.regex(src)
    }

    fn re_of(&mut self, e: &Expr) -> EResult<Rc<Regex>> {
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
        self.fields_valid = false;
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
                match r.find_at(rec, pos) {
                    Some(m) => {
                        out.push(m.as_str().to_string());
                        if m.end() > m.start() {
                            pos = m.end();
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

    fn split_fields(&mut self) {
        if self.fields_valid {
            return;
        }
        let rec = std::mem::take(&mut self.fields[0]);
        if self.field_mode != 0 {
            if let Some(parts) = self.split_alt_mode(&rec) {
                self.fields[0] = rec;
                self.fields.truncate(1);
                self.nf = parts.len();
                self.fields.extend(parts);
                self.fields_valid = true;
                return;
            }
        }
        let fs = self.sget_slot(self.sp.fs);
        let rs_empty = self.sget_slot(self.sp.rs).is_empty();
        let ic = self.icase();
        if !rs_empty && (&*fs == " " || (!ic && fs.len() == 1 && !"^$.[]|()*+?{}\\ ".contains(&*fs))) {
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
                if &*fs == " " {
                    rec.split(|c: char| c == ' ' || c == '\t' || c == '\n').filter(|x| !x.is_empty()).for_each(&mut put);
                } else {
                    let c = fs.chars().next().unwrap();
                    rec.split(c).for_each(&mut put);
                }
            }
            self.fields.truncate(n + 1);
            self.fields[0] = rec;
            self.nf = n;
            self.fields_valid = true;
            return;
        }
        let parts = self.split_with(&rec, &fs, rs_empty);
        self.fields[0] = rec;
        self.fields.truncate(1);
        self.nf = parts.len();
        self.fields.extend(parts);
        self.fields_valid = true;
    }

    fn split_with(&mut self, s: &str, fs: &str, paragraph: bool) -> Vec<String> {
        self.split_with_seps(s, fs, paragraph, None)
    }

    fn split_regex_parts(r: &Regex, s: &str, seps: Option<&mut Vec<(usize, String)>>) -> Vec<String> {
        if let Some(se) = seps {
            let mut parts = Vec::new();
            let mut last = 0usize;
            for m in r.find_iter(s) {
                parts.push(s[last..m.start()].to_string());
                se.push((parts.len(), m.as_str().to_string()));
                last = m.end();
            }
            parts.push(s[last..].to_string());
            parts
        } else {
            r.split(s).map(String::from).collect()
        }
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
        let mut v: Vec<String> = if fs.chars().count() == 1 && fs != "\\" {
            let c = fs.chars().next().unwrap();
            if !self.icase() && (c == '\t' || !"^$.[]|()*+?{}".contains(c)) {
                let parts: Vec<String> = s.split(c).map(String::from).collect();
                if let Some(se) = seps {
                    for idx in 1..parts.len() {
                        se.push((idx, fs.to_string()));
                    }
                }
                parts
            } else {
                let esc = regex::escape(fs);
                match self.regex(&esc) {
                    Ok(r) => Self::split_regex_parts(&r, s, seps.as_deref_mut()),
                    Err(_) => vec![s.to_string()],
                }
            }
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

    fn rebuild_record(&mut self) {
        let ofs = self.sget("OFS");
        let r = self.fields[1..=self.nf].join(&ofs);
        self.fields[0] = r;
    }

    fn get_field(&mut self, i: usize) -> Val {
        if i == 0 {
            return strnum(&self.fields[0]);
        }
        self.split_fields();
        if i <= self.nf {
            strnum(&self.fields[i])
        } else {
            // gawk: a field past NF is the null string, compared as a string
            // (`$9 == 0` is false, `$9 == ""` and `$9 < 1` are true)
            val_str_ref("")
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
        self.rebuild_record();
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
                self.set_var_at(n, slot, v.clone());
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
                let k = self.subscript(idx)?;
                let a = self.get_array_at(n, slot)?;
                a.borrow_mut().set(k, v.clone());
            }
            Expr::Group(e) => return self.assign(e, v),
            _ => return Err(Ctl::Err("assignment to non-lvalue".into())),
        }
        Ok(v)
    }

    fn subscript(&mut self, idx: &[Expr]) -> EResult<String> {
        if idx.len() == 1 {
            // `a[$1]`: the field text is the key (no intermediate value)
            if let Expr::Field(fe) = &idx[0] {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        return Ok(self.field_str(k as usize).to_string());
                    }
                }
            }
            let v = self.eval(&idx[0])?;
            if let Val::Num(_) = v {
                let cf = self.convfmt();
                return Ok(str_of(&v, &cf));
            }
            return Ok(str_of(&v, ""));
        }
        let cf = self.convfmt();
        let sep = self.sget("SUBSEP");
        let mut parts = vec![];
        for e in idx {
            let v = self.eval(e)?;
            parts.push(str_of(&v, &cf));
        }
        Ok(parts.join(&sep))
    }

    // ---------------------------------------------------------------- expressions

    /// $i as text, without making a value ("" past NF).
    /// When fields haven't been split yet and FS/RS are simple, hops directly to field `i`
    /// in `$0` without splitting remaining fields or allocating `String`s.
    fn field_str(&mut self, i: usize) -> &str {
        if i == 0 {
            return &self.fields[0];
        }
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
                        return field_slice_fast(&self.fields[0], i, fb);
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

    fn get_global_num(&self, i: usize) -> f64 {
        match &self.globals.vals[i] {
            Cell::Scalar(Val::Num(x) | Val::StrNum(_, x)) => *x,
            Cell::Scalar(Val::Str(s)) => str_to_num(s),
            _ => 0.0,
        }
    }

    /// An expression in numeric context. Same result as `num_of(&self.eval(e)?)`, but `$i`,
    /// globals, binary ops, and literals evaluate in place without boxing `Val`.
    fn eval_num(&mut self, e: &Expr) -> EResult<f64> {
        match e {
            Expr::Num(n) => Ok(*n),
            Expr::Var(n, slot) => {
                if n == "NF" || self.frames.last().is_some_and(|f| f.contains_key(n)) {
                    return Ok(num_of(&self.get_var(n)));
                }
                let i = self.globals.slot(n, slot);
                if matches!(self.globals.vals[i], Cell::Untyped) {
                    self.globals.vals[i] = Cell::Scalar(Val::Uninit);
                    return Ok(0.0);
                }
                Ok(self.get_global_num(i))
            }
            Expr::Field(fe) => {
                if let Expr::Num(k) = **fe {
                    if k >= 0.0 {
                        return Ok(str_to_num(self.field_str(k as usize)));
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
        if parts.len() < 2 || parts[1..].iter().any(|p| expr_can_mutate(p)) {
            return Ok(None);
        }
        match (lv, parts[0]) {
            (Expr::Var(n, slot), Expr::Var(n2, _)) if n == n2 && !special_scalar(n) => {
                // Ultra-fast path: `s = s "lit"` (zero temporary Vec/String allocation)
                if parts.len() == 2 {
                    if let Expr::Str(lit) = parts[1] {
                        let cf = self.convfmt();
                        if let Some(f) = self.frames.last_mut() {
                            if let Some(c) = f.get_mut(n) {
                                if matches!(c, Cell::Untyped) {
                                    *c = Cell::Scalar(Val::Uninit);
                                }
                                if let Cell::Scalar(v) = c {
                                    append_val_in_place(v, &[lit.as_str()], &cf);
                                    return Ok(Some(if need_val { v.clone() } else { Val::Uninit }));
                                }
                            }
                        }
                        let i = self.globals.slot(n, slot);
                        if matches!(self.globals.vals[i], Cell::Untyped) {
                            self.globals.vals[i] = Cell::Scalar(Val::Uninit);
                        }
                        match &mut self.globals.vals[i] {
                            Cell::Scalar(v) => {
                                append_val_in_place(v, &[lit.as_str()], &cf);
                                return Ok(Some(if need_val { v.clone() } else { Val::Uninit }));
                            }
                            Cell::Array(_) | Cell::Untyped => return Ok(None),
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
                if let Some(f) = self.frames.last_mut() {
                    if let Some(c) = f.get_mut(n) {
                        if matches!(c, Cell::Untyped) {
                            *c = Cell::Scalar(Val::Uninit);
                        }
                        if let Cell::Scalar(v) = c {
                            append_val_in_place(v, &refs, &cf);
                            return Ok(Some(if need_val { v.clone() } else { Val::Uninit }));
                        }
                    }
                }
                let i = self.globals.slot(n, slot);
                if matches!(self.globals.vals[i], Cell::Untyped) {
                    self.globals.vals[i] = Cell::Scalar(Val::Uninit);
                }
                match &mut self.globals.vals[i] {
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
                    && !idx.iter().any(expr_can_mutate)
                    && idx.iter().zip(idx2.iter()).all(|(a, b)| expr_simple_eq(a, b)) =>
            {
                let k = self.subscript(idx)?;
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
    fn global_numeric_var(&self, name: &str, slot: &Slot) -> Option<f64> {
        if name == "NF" || !self.frames.is_empty() {
            return None;
        }
        let i = slot.0.get();
        if i == u32::MAX {
            return None;
        }
        match self.globals.vals.get(i as usize) {
            Some(Cell::Scalar(Val::Num(x) | Val::StrNum(_, x))) => Some(*x),
            Some(Cell::Scalar(Val::Uninit)) => Some(0.0),
            _ => None,
        }
    }

    /// Evaluate a condition expression directly to `bool` without boxing `Val`.
    #[inline]
    fn eval_cond(&mut self, e: &Expr) -> EResult<bool> {
        match e {
            Expr::Cmp(op, a, b) => {
                // Fast path: `i < 10000000` or `i < n` on cached numeric global slots
                if let Expr::Var(na, sa) = &**a {
                    if let Some(x) = self.global_numeric_var(na, sa) {
                        match &**b {
                            Expr::Num(y) => return Ok(cmp_num(op, x, *y)),
                            Expr::Var(nb, sb) => {
                                if let Some(y) = self.global_numeric_var(nb, sb) {
                                    return Ok(cmp_num(op, x, y));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let v = self.eval(e)?;
                Ok(truthy(&v))
            }
            Expr::Ere(i) => {
                let r = self.reg_at(*i)?;
                Ok(r.is_match(&self.fields[0]))
            }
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
            Expr::Ere(i) => {
                let r = self.reg_at(*i)?;
                Val::Num(r.is_match(&self.fields[0]) as i32 as f64)
            }
            Expr::Var(n, slot) => self.get_var_at(n, slot),
            Expr::Field(i) => {
                let n = self.eval_num(i)?;
                if n < 0.0 {
                    return Err(Ctl::Err(format!("attempt to access field {}", n)));
                }
                self.get_field(n as usize)
            }
            Expr::Index(n, idx, slot) => {
                let k = self.subscript(idx)?;
                let a = self.get_array_at(n, slot)?;
                let v = a.borrow().get(&k).cloned();
                match v {
                    Some(v) => v,
                    None => {
                        a.borrow_mut().set(k, Val::Uninit);
                        Val::Uninit
                    }
                }
            }
            Expr::Group(e) => self.eval(e)?,
            Expr::Assign(op, lv, rhs) => {
                if *op != "=" {
                    let r = self.eval_num(rhs)?;
                    // `s += x` on a global scalar: update `f64` slot directly in place.
                    if let Expr::Var(n, slot) = &**lv {
                        if n != "NF" && !self.frames.last().is_some_and(|f| f.contains_key(n)) {
                            let i = self.globals.slot(n, slot);
                            let nv = arith(&op[..1], self.get_global_num(i), r)?;
                            self.globals.vals[i] = Cell::Scalar(Val::Num(nv));
                            return Ok(Val::Num(nv));
                        }
                    }
                    // `a[k] += x`: the key is computed once, one map access
                    if let Expr::Index(n, idx, slot) = &**lv {
                        let k = self.subscript(idx)?;
                        let a = self.get_array_at(n, slot)?;
                        let mut m = a.borrow_mut();
                        let l = m.get(&k).map_or(0.0, num_of);
                        let v = Val::Num(arith(&op[..1], l, r)?);
                        m.set(k, v.clone());
                        return Ok(v);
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
                // `$3 > 500`: a field that looks numeric against a number compares as numbers,
                // read straight from the field text
                if let (Expr::Field(fe), Expr::Num(y)) = (&**a, &**b) {
                    if let Expr::Num(k) = **fe {
                        if k >= 0.0 {
                            // only a field that exists and looks numeric (an empty field is a
                            // string, one past NF is uninitialized: both take the general path)
                            let k = k as usize;
                            let fx = if k == 0 || { self.split_fields(); k <= self.nf } { looks_numeric(self.field_str(k)) } else { None };
                            if let Some(x) = fx {
                                return Ok(Val::Num(cmp_num(op, x, *y) as i32 as f64));
                            }
                        }
                    }
                }
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                let numeric = |v: &Val| matches!(v, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
                let ord = if numeric(&x) && numeric(&y) {
                    num_of(&x).partial_cmp(&num_of(&y)).unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    let cf = self.convfmt();
                    str_of(&x, &cf).cmp(&str_of(&y, &cf))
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
                let cf = self.convfmt();
                let mut x = self.eval(a)?;
                let y = self.eval(b)?;
                if let Val::Str(ref mut rc) = x {
                    if Rc::strong_count(rc) == 1 {
                        let s = Rc::make_mut(rc);
                        match &y {
                            Val::Str(ys) | Val::StrNum(ys, _) => s.push_str(ys),
                            Val::Uninit => {}
                            Val::Num(n) => s.push_str(&fmt_num(*n, &cf)),
                        }
                        return Ok(x);
                    }
                }
                let mut s = str_of(&x, &cf);
                match &y {
                    Val::Str(ys) | Val::StrNum(ys, _) => s.push_str(ys),
                    Val::Uninit => {}
                    Val::Num(n) => s.push_str(&fmt_num(*n, &cf)),
                }
                val_str(s)
            }
            Expr::Match(neg, a, b) => {
                let x = self.eval(a)?;
                let cf = self.convfmt();
                let s = str_of(&x, &cf);
                let r = self.re_of(b)?;
                Val::Num((r.is_match(&s) != *neg) as i32 as f64)
            }
            Expr::In(keys, arr) => {
                let k = self.subscript(keys)?;
                let a = self.get_array(arr)?;
                let has = a.borrow().map.contains_key(k.as_str());
                Val::Num(has as i32 as f64)
            }
            Expr::Incr(pre, d, lv) => {
                // `i++` on a global scalar: update f64 slot directly in place
                if let Expr::Var(n, slot) = &**lv {
                    if n != "NF" && !self.frames.last().is_some_and(|f| f.contains_key(n)) {
                        let i = self.globals.slot(n, slot);
                        let old = self.get_global_num(i);
                        let new = old + *d as f64;
                        self.globals.vals[i] = Cell::Scalar(Val::Num(new));
                        return Ok(Val::Num(if *pre { new } else { old }));
                    }
                }
                // `c[$1]++`: one key, one map access
                if let Expr::Index(n, idx, slot) = &**lv {
                    if let [Expr::Field(fe)] = idx.as_slice() {
                        if let Expr::Num(kf) = **fe {
                            if kf >= 0.0 {
                                // the field text is the key: look it up borrowed, allocate only
                                // for a new key (one hash per record instead of two)
                                let a = self.get_array_at(n, slot)?;
                                let k = self.field_str(kf as usize);
                                let (old, new) = a.borrow_mut().add_num(k, *d as f64);
                                return Ok(Val::Num(if *pre { new } else { old }));
                            }
                        }
                    }
                    let k = self.subscript(idx)?;
                    let a = self.get_array_at(n, slot)?;
                    let mut m = a.borrow_mut();
                    let old = m.get(&k).map_or(0.0, num_of);
                    let new = old + *d as f64;
                    m.set(k, Val::Num(new));
                    return Ok(Val::Num(if *pre { new } else { old }));
                }
                let old = self.eval_num(lv)?;
                let new = old + *d as f64;
                self.assign(lv, Val::Num(new))?;
                Val::Num(if *pre { new } else { old })
            }
            Expr::Call(name, args) => {
                if name == "\u{0}list" {
                    // (a, b) outside `in`: concatenate with SUBSEP like gawk's grouping
                    let k = self.subscript(args)?;
                    return Ok(val_str(k));
                }
                self.call(name, args)?
            }
            Expr::Builtin(name, args) => self.builtin(name, args)?,
            Expr::Getline(var, src, is_cmd) => self.getline(var.as_deref(), src.as_deref(), *is_cmd)?,
        })
    }

    fn call(&mut self, name: &str, args: &[Expr]) -> EResult<Val> {
        let f = match self.prog.funcs.iter().find(|(n, _)| n == name) {
            Some((_, f)) => f.clone(),
            None => return Err(Ctl::Err(format!("function `{}' not defined", name))),
        };
        if self.frames.len() > 256 {
            return Err(Ctl::Err("function call nesting too deep".into()));
        }
        let mut frame: HashMap<String, Cell> = HashMap::default();
        let mut back: Vec<(String, String)> = vec![];
        for (i, p) in f.params.iter().enumerate() {
            let cell = match args.get(i) {
                Some(Expr::Var(n, _)) if self.is_array_name(n) => Cell::Array(self.get_array(n)?),
                Some(Expr::Var(n, _)) if self.is_untyped(n) => {
                    // Untyped variable: callee may turn it into an array (visible to caller)
                    back.push((p.clone(), n.clone()));
                    Cell::Untyped
                }
                Some(e) => Cell::Scalar(self.eval(e)?),
                None => Cell::Untyped,
            };
            frame.insert(p.clone(), cell);
        }
        self.frames.push(frame);
        let r = self.exec(&f.body);
        let frame = self.frames.pop().unwrap();
        for (p, n) in back {
            if let Some(Cell::Array(a)) = frame.get(&p) {
                if let Some(fr) = self.frames.last_mut() {
                    if fr.contains_key(&n) {
                        fr.insert(n, Cell::Array(a.clone()));
                        continue;
                    }
                }
                self.globals.insert(n, Cell::Array(a.clone()));
            }
        }
        match r {
            Ok(()) => Ok(Val::Uninit),
            Err(Ctl::Return(v)) => Ok(v),
            Err(e) => Err(e),
        }
    }

    fn is_array_name(&self, n: &str) -> bool {
        if let Some(f) = self.frames.last() {
            if let Some(c) = f.get(n) {
                return matches!(c, Cell::Array(_));
            }
        }
        matches!(self.globals.get(n), Some(Cell::Array(_)))
    }

    fn is_untyped(&self, n: &str) -> bool {
        if let Some(f) = self.frames.last() {
            if let Some(c) = f.get(n) {
                return matches!(c, Cell::Untyped);
            }
        }
        !special_scalar(n) && matches!(self.globals.get(n), None | Some(Cell::Untyped))
    }

    fn builtin(&mut self, name: &str, args: &[Expr]) -> EResult<Val> {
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
            "length" => {
                let char_len = |s: &str| if s.is_ascii() { s.len() } else { s.chars().count() };
                if args.is_empty() {
                    return Ok(Val::Num(char_len(&self.fields[0]) as f64));
                }
                if let Expr::Field(fe) = &args[0] {
                    if let Expr::Num(k) = **fe {
                        if k >= 0.0 {
                            return Ok(Val::Num(char_len(self.field_str(k as usize)) as f64));
                        }
                    }
                }
                if let Expr::Var(n, slot) = &args[0] {
                    if self.is_array_name(n) {
                        let a = self.get_array(n)?;
                        let l = a.borrow().map.len();
                        return Ok(Val::Num(l as f64));
                    }
                    if n != "NF" && !self.frames.last().is_some_and(|f| f.contains_key(n)) {
                        let i = self.globals.slot(n, slot);
                        if let Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) = &self.globals.vals[i] {
                            return Ok(Val::Num(char_len(s) as f64));
                        }
                    }
                }
                Val::Num(char_len(&s!(0)) as f64)
            }
            "substr" => {
                // gawk 5.2 rules (fitted against gawk over start/length -2..6 step .25):
                // start < 1 (or NaN) counts from 1 without shortening length; a fractional
                // start or length is truncated; length < 1 (or NaN) gives "".
                let st = s!(0);
                let m = n!(1);
                let start = if m.is_nan() || m < 1.0 { 1.0 } else { m.trunc() };
                let len = if args.len() > 2 {
                    let l = n!(2);
                    if !(l >= 1.0) {
                        return Ok(val_str_ref(""));
                    }
                    l.trunc()
                } else {
                    f64::INFINITY
                };
                let nchars = st.chars().count() as f64;
                if start > nchars {
                    val_str_ref("")
                } else {
                    let skip = start as usize - 1;
                    let take = if len >= nchars { usize::MAX } else { len as usize };
                    val_str(st.chars().skip(skip).take(take).collect::<String>())
                }
            }
            "index" => {
                let a = s!(0);
                let b = s!(1);
                let found = if self.icase() {
                    let al = a.to_lowercase();
                    let bl = b.to_lowercase();
                    al.find(&bl).map(|p| al[..p].chars().count() + 1)
                } else {
                    a.find(&b).map(|p| a[..p].chars().count() + 1)
                };
                Val::Num(found.unwrap_or(0) as f64)
            }
            "split" => {
                let st = s!(0);
                let arr = match args.get(1) {
                    Some(Expr::Var(n, _)) => n.clone(),
                    _ => return Err(Ctl::Err("split: second argument is not an array".into())),
                };
                let sep_arr = match args.get(3) {
                    Some(Expr::Var(n, _)) => Some(n.clone()),
                    Some(_) => return Err(Ctl::Err("split: fourth argument is not an array".into())),
                    None => None,
                };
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
                    let fs = if args.len() > 2 { s!(2) } else { self.sget("FS") };
                    self.split_with_seps(&st, &fs, false, seps_opt)
                };
                let a = self.get_array(&arr)?;
                let mut m = a.borrow_mut();
                *m = OrdMap::default();
                for (i, p) in parts.iter().enumerate() {
                    m.set((i + 1).to_string(), strnum(p));
                }
                drop(m);
                if let Some(sn) = sep_arr {
                    let sa = self.get_array(&sn)?;
                    let mut sm = sa.borrow_mut();
                    *sm = OrdMap::default();
                    for (idx, sep_s) in sep_entries {
                        sm.set(idx.to_string(), val_str(sep_s));
                    }
                }
                Val::Num(parts.len() as f64)
            }
            "patsplit" => {
                let st = s!(0);
                let arr = match args.get(1) {
                    Some(Expr::Var(n, _)) => n.clone(),
                    _ => return Err(Ctl::Err("patsplit: second argument is not an array".into())),
                };
                let sep_arr = match args.get(3) {
                    Some(Expr::Var(n, _)) => Some(n.clone()),
                    Some(_) => return Err(Ctl::Err("patsplit: fourth argument is not an array".into())),
                    None => None,
                };
                let re = if let Some(e) = args.get(2) {
                    self.re_of(e)?
                } else {
                    let fp = self.sget_slot(self.sp.fpat);
                    if fp.is_empty() {
                        self.regex("[^ \t\n]+")?
                    } else {
                        self.regex(&fp)?
                    }
                };
                let a = self.get_array(&arr)?;
                let sa_opt = match &sep_arr {
                    Some(sn) => Some(self.get_array(sn)?),
                    None => None,
                };
                let mut parts: Vec<String> = Vec::new();
                let mut seps: Vec<(usize, String)> = Vec::new();
                if !st.is_empty() {
                    let mut pos = 0usize;
                    let mut last_end = 0usize;
                    while pos <= st.len() {
                        match re.find_at(&st, pos) {
                            Some(m) => {
                                if m.start() == m.end() && !parts.is_empty() && m.start() == last_end {
                                    let next = next_char_boundary(&st, m.start());
                                    if next > st.len() {
                                        break;
                                    }
                                    pos = next;
                                    continue;
                                }
                                seps.push((parts.len(), st[last_end..m.start()].to_string()));
                                parts.push(m.as_str().to_string());
                                last_end = m.end();
                                pos = if m.end() > m.start() {
                                    m.end()
                                } else if pos < st.len() {
                                    next_char_boundary(&st, pos)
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
                    *m = OrdMap::default();
                    for (i, p) in parts.iter().enumerate() {
                        m.set((i + 1).to_string(), strnum(p));
                    }
                }
                if let Some(sa) = sa_opt {
                    let mut sm = sa.borrow_mut();
                    *sm = OrdMap::default();
                    for (idx, sep_s) in seps {
                        sm.set(idx.to_string(), val_str(sep_s));
                    }
                }
                Val::Num(parts.len() as f64)
            }
            "gensub" => {
                if args.len() < 3 {
                    return Err(Ctl::Err("gensub: missing arguments".into()));
                }
                let re = self.re_of(&args[0])?;
                let repl = s!(1);
                let how_v = self.eval(&args[2])?;
                let how_s = str_of(&how_v, &cf);
                let (global, nth) = if how_s.starts_with('g') || how_s.starts_with('G') {
                    (true, 1usize)
                } else {
                    let n = num_of(&how_v).trunc() as i64;
                    (false, if n < 1 { 1 } else { n as usize })
                };
                let src_owned;
                let src: &str = if let Some(t) = args.get(3) {
                    let tv = self.eval(t)?;
                    src_owned = str_of(&tv, &cf);
                    &src_owned
                } else {
                    &self.fields[0]
                };
                val_str(gensub_exec(&re, src, &repl, global, nth))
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
                let mut items: Vec<(Rc<str>, Val)> = {
                    let bm = src_arr.borrow();
                    bm.entries.iter().filter_map(|e| e.clone()).collect()
                };
                sort_awk_entries(&mut items, &how, &cf);
                let n = items.len();
                let mut dm = dst_arr.borrow_mut();
                *dm = OrdMap::default();
                for (i, (k, v)) in items.into_iter().enumerate() {
                    let out_v = if by_index { val_str_ref(&k) } else { v };
                    dm.set((i + 1).to_string(), out_v);
                }
                Val::Num(n as f64)
            }
            "sub" | "gsub" => {
                let re = match args.first() {
                    Some(e) => self.re_of(e)?,
                    None => return Err(Ctl::Err(format!("{}: missing arguments", name))),
                };
                let repl = s!(1);
                let global = name == "gsub";
                let is_field0 = match args.get(2) {
                    None => true,
                    Some(Expr::Field(fe)) => matches!(**fe, Expr::Num(k) if k == 0.0),
                    _ => false,
                };
                if is_field0 {
                    let (res, n) = substitute(&re, &self.fields[0], &repl, global);
                    if n > 0 {
                        self.set_record(res);
                    }
                    return Ok(Val::Num(n as f64));
                }
                let target = args.get(2).unwrap();
                let tv = self.eval(target)?;
                let src = str_of(&tv, &cf);
                let (res, n) = substitute(&re, &src, &repl, global);
                if n > 0 {
                    self.assign(target, val_str(res))?;
                }
                Val::Num(n as f64)
            }
            "match" => {
                let st = s!(0);
                let re = match args.get(1) {
                    Some(e) => self.re_of(e)?,
                    None => return Err(Ctl::Err("match: missing regexp".into())),
                };
                let (start, len) = if let Some(Expr::Var(a, _)) = args.get(2) {
                    let subsep = self.sget("SUBSEP");
                    let arr = self.get_array(a)?;
                    let mut m = arr.borrow_mut();
                    *m = OrdMap::default();
                    if let Some(c) = re.captures(&st) {
                        let mut full = (0.0, -1.0);
                        for (i, g) in c.iter().enumerate() {
                            if let Some(g) = g {
                                let gs = (st[..g.start()].chars().count() + 1) as f64;
                                let gl = g.as_str().chars().count() as f64;
                                if i == 0 {
                                    full = (gs, gl);
                                }
                                m.set(i.to_string(), strnum(g.as_str()));
                                m.set(format!("{}{}start", i, subsep), Val::Num(gs));
                                m.set(format!("{}{}length", i, subsep), Val::Num(gl));
                            }
                        }
                        full
                    } else {
                        (0.0, -1.0)
                    }
                } else {
                    match re.find(&st) {
                        Some(m) => ((st[..m.start()].chars().count() + 1) as f64, m.as_str().chars().count() as f64),
                        None => (0.0, -1.0),
                    }
                };
                self.set_var("RSTART", Val::Num(start));
                self.set_var("RLENGTH", Val::Num(len));
                Val::Num(start)
            }
            "sprintf" => {
                if args.is_empty() {
                    return Ok(val_str_ref(""));
                }
                let f = s!(0);
                let mut vals = vec![];
                for e in &args[1..] {
                    vals.push(self.eval(e)?);
                }
                val_str(sprintf(&f, &vals))
            }
            "tolower" => val_str(s!(0).to_lowercase()),
            "toupper" => val_str(s!(0).to_uppercase()),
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
                let st = match self.shell_cmd(&cmd, true) {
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
                        OutStream::Cmd(mut c) => {
                            drop(c.stdin.take());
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
            _ => return Err(Ctl::Err(format!("unknown function {}", name))),
        })
    }

    fn shell_cmd(&mut self, cmd: &str, inherit: bool) -> std::io::Result<std::process::Child> {
        let exe = std::env::current_exe()?;
        let mut c = std::process::Command::new(exe);
        c.arg("-c").arg(cmd).current_dir(&self.cwd);
        crate::umask::apply_to_command(&mut c);
        if let Some(ref ev) = self.env_override {
            c.env_clear();
            for (k, v) in ev {
                c.env(k, v);
            }
        }
        c.env_remove("FLASH_SH_APPLET");
        let mut io2 = self.io.clone();
        if !inherit {
            io2.fds[1] = None;
        }
        let mut ch = if inherit {
            crate::shell::spawn_with_io(&mut c, &io2)?
        } else {
            use std::process::Stdio;
            crate::builtins::hand_off(&self.io);
            c.stdin(match &self.io.fds[0] {
                Some(f) => Stdio::from(f.try_clone()?),
                None => Stdio::null(),
            });
            c.stdout(Stdio::piped());
            c.stderr(match &self.io.fds[2] {
                Some(f) => Stdio::from(f.try_clone()?),
                None => Stdio::null(),
            });
            crate::proc::configure(&mut c);
            let ch = c.spawn()?;
            crate::proc::register(&ch);
            crate::jobs::note_child(ch.id());
            ch
        };
        let _ = &mut ch;
        Ok(ch)
    }

    fn getline(&mut self, var: Option<&Expr>, src: Option<&Expr>, is_cmd: bool) -> EResult<Val> {
        let cf = self.convfmt();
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
                let v = self.eval(e)?;
                let key = str_of(&v, &cf);
                let idx = match self.ins.iter().position(|(n, _)| *n == key) {
                    Some(pos) => pos,
                    None => {
                        let strm = if is_cmd {
                            let _ = self.flush_out_buf();
                            match self.shell_cmd(&key, false) {
                                Ok(mut c) => {
                                    let out = c.stdout.take().unwrap();
                                    #[cfg(windows)]
                                    let f = std::fs::File::from(std::os::windows::io::OwnedHandle::from(out));
                                    #[cfg(unix)]
                                    let f = std::fs::File::from(std::os::unix::io::OwnedFd::from(out));
                                    InStream::Cmd(c, std::io::BufReader::new(f))
                                }
                                Err(_) => return Ok(Val::Num(-1.0)),
                            }
                        } else if key == "-" || key == "/dev/stdin" {
                            match &self.io.fds[0] {
                                Some(f) => {
                                    let f = f.try_clone().map_err(|e| Ctl::Err(e.to_string()))?;
                                    InStream::File(std::io::BufReader::new(f))
                                }
                                None => return Ok(Val::Num(-1.0)),
                            }
                        } else {
                            match std::fs::File::open(crate::path::resolve(&self.cwd, &key)) {
                                Ok(f) => InStream::File(std::io::BufReader::new(f)),
                                Err(_) => return Ok(Val::Num(-1.0)),
                            }
                        };
                        self.ins.push((key, strm));
                        self.ins.len() - 1
                    }
                };
                let rs = self.sget("RS");
                let rd: &mut std::io::BufReader<std::fs::File> = match &mut self.ins[idx].1 {
                    InStream::File(r) => r,
                    InStream::Cmd(_, r) => r,
                };
                match read_record(rd, &rs) {
                    Some((rec, rt)) => {
                        self.globals.vals[self.sp.rt] = Cell::Scalar(val_str(rt));
                        match var {
                            Some(v) => {
                                self.assign(v, strnum(&rec))?;
                            }
                            None => {
                                self.set_record(rec);
                                self.bump_nr_only();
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

    fn bump_nr_only(&mut self) {
        self.bump_slot(self.sp.nr);
    }

    fn bump_slot(&mut self, i: usize) {
        let c = &mut self.globals.vals[i];
        let n = match c {
            Cell::Scalar(v) => num_of(v),
            Cell::Untyped | Cell::Array(_) => 0.0,
        };
        *c = Cell::Scalar(Val::Num(n + 1.0));
    }

    #[allow(dead_code)]
    fn set_global_num(&mut self, name: &str, n: f64) {
        match self.globals.get_mut(name) {
            Some(c) => *c = Cell::Scalar(Val::Num(n)),
            None => {
                self.globals.insert(name.to_string(), Cell::Scalar(Val::Num(n)));
            }
        }
    }

    // ---------------------------------------------------------------- statements

    fn exec(&mut self, s: &Stmt) -> EResult<()> {
        match s {
            Stmt::Expr(e) => {
                match e {
                    Expr::Assign("=", lv, rhs) if matches!(&**rhs, Expr::Concat(..)) => {
                        if self.try_self_concat(lv, rhs, false)?.is_some() {
                            return Ok(());
                        }
                    }
                    Expr::Incr(_, d, lv) => {
                        if let Expr::Var(n, slot) = &**lv {
                            if n != "NF" && self.frames.is_empty() {
                                let i = self.globals.slot(n, slot);
                                let old = self.get_global_num(i);
                                self.globals.vals[i] = Cell::Scalar(Val::Num(old + *d as f64));
                                return Ok(());
                            }
                        }
                    }
                    Expr::Assign(op, lv, rhs) if *op != "=" => {
                        if let Expr::Var(n, slot) = &**lv {
                            if n != "NF" && self.frames.is_empty() {
                                let r = self.eval_num(rhs)?;
                                let i = self.globals.slot(n, slot);
                                let nv = arith(&op[..1], self.get_global_num(i), r)?;
                                self.globals.vals[i] = Cell::Scalar(Val::Num(nv));
                                return Ok(());
                            }
                        }
                    }
                    _ => {}
                }
                self.eval(e)?;
            }
            Stmt::Print(args, dest) => {
                let ofmt = self.ofmt();
                let line = if args.is_empty() {
                    self.fields[0].clone()
                } else {
                    let ofs = self.sget_slot(self.sp.ofs);
                    let mut parts = Vec::with_capacity(args.len());
                    for a in args {
                        let v = self.eval(a)?;
                        parts.push(match v {
                            Val::Num(n) => fmt_num(n, &ofmt),
                            other => str_of(&other, &ofmt),
                        });
                    }
                    parts.join(&*ofs)
                };
                let ors = self.sget_slot(self.sp.ors);
                self.emit(dest.as_ref(), &line, &ors)?;
            }
            Stmt::Printf(args, dest) => {
                if args.is_empty() {
                    return Err(Ctl::Err("printf: no format".into()));
                }
                let cf = self.convfmt();
                let fv = self.eval(&args[0])?;
                let f = str_of(&fv, &cf);
                let mut vals = vec![];
                for a in &args[1..] {
                    vals.push(self.eval(a)?);
                }
                let s = sprintf(&f, &vals);
                self.emit(dest.as_ref(), &s, "")?;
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
                let keys = a.borrow().keys();
                for k in keys {
                    if !a.borrow().map.contains_key(k.as_ref()) {
                        continue;
                    }
                    self.set_var(var, strnum(&k));
                    match self.exec(body) {
                        Err(Ctl::Break) => break,
                        Err(Ctl::Continue) => {}
                        r => r?,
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
                        let k = self.subscript(idx)?;
                        a.borrow_mut().remove(&k);
                    }
                }
            }
        }
        Ok(())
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
                let cf = self.convfmt();
                let v = self.eval(e)?;
                let key = str_of(&v, &cf);
                let idx = match self.outs.iter().position(|(n, _)| *n == key) {
                    Some(pos) => pos,
                    None => {
                        let stream = if *op == "|" {
                            let _ = self.flush_out_buf();
                            let exe = std::env::current_exe().map_err(|e| Ctl::Err(e.to_string()))?;
                            let mut c = std::process::Command::new(exe);
                            c.arg("-c").arg(&key).current_dir(&self.cwd);
                            crate::umask::apply_to_command(&mut c);
                            if let Some(ref ev) = self.env_override {
                                c.env_clear();
                                for (k, v) in ev {
                                    c.env(k, v);
                                }
                            }
                            c.env_remove("FLASH_SH_APPLET");
                            c.stdin(std::process::Stdio::piped());
                            let mut io2 = self.io.clone();
                            io2.fds[0] = None;
                            let ch = {
                                use std::process::Stdio;
                                c.stdout(match &io2.fds[1] {
                                    Some(f) => Stdio::from(f.try_clone().map_err(|e| Ctl::Err(e.to_string()))?),
                                    None => Stdio::null(),
                                });
                                c.stderr(match &io2.fds[2] {
                                    Some(f) => Stdio::from(f.try_clone().map_err(|e| Ctl::Err(e.to_string()))?),
                                    None => Stdio::null(),
                                });
                                crate::proc::configure(&mut c);
                                let ch = c.spawn().map_err(|e| Ctl::Err(e.to_string()))?;
                                crate::proc::register(&ch);
                                crate::jobs::note_child(ch.id());
                                ch
                            };
                            OutStream::Cmd(ch)
                        } else if key == "/dev/stdout" || key == "-" {
                            if self.write_out_pair(s, ors).is_err() {
                                return Err(Ctl::Exit(141));
                            }
                            return Ok(());
                        } else if key == "/dev/stderr" {
                            let _ = self.flush_out_buf();
                            if let Some(ref f) = self.io.fds[2] {
                                let mut w = &**f;
                                let _ = write_awk_str(&mut w, s);
                                let _ = write_awk_str(&mut w, ors);
                            }
                            return Ok(());
                        } else {
                            let p = crate::path::resolve(&self.cwd, &key);
                            let f = if *op == ">>" {
                                crate::umask::open_create(&p, std::fs::OpenOptions::new().create(true).append(true))
                            } else {
                                crate::umask::open_create(&p, std::fs::OpenOptions::new().write(true).create(true).truncate(true))
                            };
                            match f {
                                Ok(f) => OutStream::File(std::io::BufWriter::new(f)),
                                Err(e) => return Err(Ctl::Err(format!("can't redirect to `{}' ({})", key, crate::shell::io_err_text(&e)))),
                            }
                        };
                        self.outs.push((key, stream));
                        self.outs.len() - 1
                    }
                };
                match &mut self.outs[idx].1 {
                    OutStream::File(f) => {
                        let _ = write_awk_str(f, s);
                        let _ = write_awk_str(f, ors);
                    }
                    OutStream::Cmd(c) => {
                        if let Some(i) = c.stdin.as_mut() {
                            let _ = write_awk_str(i, s);
                            let _ = write_awk_str(i, ors);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- main input

    /// Read next main-loop record straight into `self.fields[0]` with zero per-record
    /// heap allocations for single-byte `RS` (the 99.9% case).
    fn read_main_into_record(&mut self) -> EResult<bool> {
        fn put_rec(fields: &mut Vec<String>, slice: &[u8]) {
            if fields.is_empty() { fields.push(String::new()); }
            let dst = &mut fields[0];
            dst.clear();
            match std::str::from_utf8(slice) {
                Ok(s) => dst.push_str(s),
                Err(_) => *dst = bytes_to_awk_str(slice),
            }
        }
        loop {
            if self.cur.is_none() {
                if !self.open_next_file()? {
                    return Ok(false);
                }
            }
            let single_rs = match &self.globals.vals[self.sp.rs] {
                Cell::Scalar(Val::Str(s) | Val::StrNum(s, _)) if s.len() == 1 => Some(s.as_bytes()[0]),
                _ => None,
            };
            if let Some(d) = single_rs {
                let rd = self.cur.as_mut().unwrap();
                let fast = match rd.fill_buf() {
                    Ok([]) => {
                        self.cur = None;
                        continue;
                    }
                    Ok(avail) => {
                        if let Some(rel) = memchr::memchr(d, avail) {
                            let mut rec = &avail[..rel];
                            if cfg!(windows) && d == b'\n' && rec.last() == Some(&b'\r') {
                                rec = &rec[..rec.len() - 1];
                            }
                            put_rec(&mut self.fields, rec);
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
                        let rd = self.cur.as_mut().unwrap();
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
                            if cfg!(windows) && d == b'\n' && self.rec_buf.last() == Some(&b'\r') {
                                self.rec_buf.pop();
                            }
                        }
                        put_rec(&mut self.fields, &self.rec_buf);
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
                self.fields_valid = false;
                self.record_valid = true;
                return Ok(true);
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
            let rd = self.cur.as_mut().unwrap();
            match read_record(rd, &rs) {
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

    /// Open the next input operand (handling `var=value`, `BEGINFILE`, and `ENDFILE`).
    fn open_next_file(&mut self) -> EResult<bool> {
        if self.file_active {
            self.file_active = false;
            self.run_endfile()?;
        }
        let prog = self.prog;
        loop {
            let (fname, opened, err_text) = if self.file_idx >= self.files.len() {
                if self.file_idx == self.files.len() && !self.files.iter().any(|f| !is_assign_operand(f)) {
                    // no file operands at all: read stdin once
                    self.file_idx += 1;
                    let opened = self.io.fds[0].as_ref().and_then(|f| f.try_clone().ok());
                    if opened.is_none() {
                        return Ok(false);
                    }
                    ("-".to_string(), opened, None)
                } else {
                    return Ok(false);
                }
            } else {
                let f = self.files[self.file_idx].clone();
                self.file_idx += 1;
                if is_assign_operand(&f) {
                    let (k, v) = f.split_once('=').unwrap();
                    let v = unescape(v);
                    self.set_var(k, strnum(&v));
                    continue;
                }
                if f == "-" || f == "/dev/stdin" {
                    let opened = self.io.fds[0].as_ref().and_then(|fd| fd.try_clone().ok());
                    if opened.is_none() {
                        continue;
                    }
                    (f, opened, None)
                } else {
                    match std::fs::File::open(crate::path::resolve(&self.cwd, &f)) {
                        Ok(h) => (f, Some(h), None),
                        Err(e) => (f, None, Some(crate::shell::io_err_text(&e))),
                    }
                }
            };
            self.globals.insert("FNR".into(), Cell::Scalar(Val::Num(0.0)));
            self.globals.insert("FILENAME".into(), Cell::Scalar(val_str_ref(&fname)));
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
                    continue;
                }
            }
            if let Some(h) = opened {
                self.cur = Some(std::io::BufReader::with_capacity(256 * 1024, h));
                self.file_active = true;
                return Ok(true);
            }
            if let Some(et) = err_text {
                self.err(&format!("fatal: cannot open file `{}' for reading: {}", fname, et));
                self.open_err = true;
                self.exiting = Some(2);
            }
        }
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
        if !exited && (!prog.rules.is_empty() || !prog.end.is_empty() || !prog.beginfile.is_empty() || !prog.endfile.is_empty()) {
            'records: loop {
                match self.read_main_into_record() {
                    Ok(true) => {}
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
                self.bump_nr();
                for (ri, (pat, act)) in prog.rules.iter().enumerate() {
                    let fire = match pat {
                        Pattern::All => Ok(true),
                        Pattern::Expr(e) => self.eval(e).map(|v| truthy(&v)),
                        Pattern::Range(a, b) => {
                            if self.range_on[ri] {
                                match self.eval(b) {
                                    Ok(v) => {
                                        if truthy(&v) {
                                            self.range_on[ri] = false;
                                        }
                                        Ok(true)
                                    }
                                    Err(e) => Err(e),
                                }
                            } else {
                                match self.eval(a) {
                                    Ok(v) if truthy(&v) => match self.eval(b) {
                                        Ok(w) => {
                                            self.range_on[ri] = !truthy(&w);
                                            Ok(true)
                                        }
                                        Err(e) => Err(e),
                                    },
                                    Ok(_) => Ok(false),
                                    Err(e) => Err(e),
                                }
                            }
                        }
                    };
                    let r = match fire {
                        Ok(true) => match act {
                            Some(a) => self.exec(a),
                            None => {
                                let rec = self.fields[0].clone();
                                let ors = self.sget("ORS");
                                self.emit(None, &rec, &ors)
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
                OutStream::Cmd(mut c) => {
                    drop(c.stdin.take());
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

/// Supplementary Private Use Area-B range (U+10FF80..=U+10FFFF) used to losslessly tunnel
/// invalid UTF-8 bytes (e.g. GBK/Shift-JIS/arbitrary binary bytes) through awk String values
/// and restore the exact raw bytes on output (`print`, `printf`, `>`, `>>`, `|`).
const RAW_BYTE_BASE: u32 = 0x10FF00;

fn bytes_to_awk_str(mut bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(e) => {
                let n = e.valid_up_to();
                if n > 0 {
                    out.push_str(std::str::from_utf8(&bytes[..n]).unwrap());
                }
                let bad_len = e.error_len().unwrap_or(bytes.len() - n);
                for &b in &bytes[n..n + bad_len] {
                    if b >= 0x80 {
                        out.push(char::from_u32(RAW_BYTE_BASE + b as u32).unwrap());
                    } else {
                        out.push(b as char);
                    }
                }
                bytes = &bytes[n + bad_len..];
                if bytes.is_empty() {
                    break;
                }
            }
        }
    }
    out
}

/// Write an awk String back to raw bytes, restoring any tunneled invalid UTF-8 bytes verbatim.
/// Fast path: strings without 0xF4 (all ASCII and normal BMP/CJK UTF-8) bypass decoding completely.
fn write_awk_str<W: Write + ?Sized>(w: &mut W, s: &str) -> std::io::Result<()> {
    let b = s.as_bytes();
    if !b.contains(&0xF4) {
        return w.write_all(b);
    }
    let mut buf = Vec::with_capacity(b.len());
    let mut cbuf = [0u8; 4];
    for c in s.chars() {
        let u = c as u32;
        if (RAW_BYTE_BASE + 0x80..=RAW_BYTE_BASE + 0xFF).contains(&u) {
            buf.push((u - RAW_BYTE_BASE) as u8);
        } else {
            buf.extend_from_slice(c.encode_utf8(&mut cbuf).as_bytes());
        }
    }
    w.write_all(&buf)
}

/// Valid UTF-8 (the usual case) becomes the String without a second copy; invalid UTF-8 bytes
/// (such as GBK) are losslessly tunneled via U+10FF80..=U+10FFFF instead of U+FFFD replacement.
fn bytes_to_string(buf: Vec<u8>) -> String {
    match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => bytes_to_awk_str(e.as_bytes()),
    }
}

fn read_record(rd: &mut dyn BufRead, rs: &str) -> Option<(String, String)> {
    let mut buf = Vec::new();
    if rs == "\n" {
        match rd.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let rt = if buf.last() == Some(&b'\n') {
            buf.pop();
            if cfg!(windows) && buf.last() == Some(&b'\r') {
                buf.pop();
            }
            "\n".to_string()
        } else {
            String::new()
        };
        return Some((bytes_to_string(buf), rt));
    }
    if rs.is_empty() {
        // paragraph mode: skip leading newlines, record ends at a blank line
        loop {
            let b = rd.fill_buf().ok()?;
            if b.is_empty() {
                return None;
            }
            if b[0] == b'\n' {
                rd.consume(1);
            } else if cfg!(windows) && b.starts_with(b"\r\n") {
                rd.consume(2);
            } else {
                break;
            }
        }
        let mut line = Vec::new();
        let mut rt = String::new();
        loop {
            line.clear();
            match rd.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if cfg!(windows) && line.ends_with(b"\r\n") {
                line.truncate(line.len() - 2);
                line.push(b'\n');
            }
            if line == b"\n" {
                rt.push('\n');
                // eat further blank lines
                loop {
                    match rd.fill_buf() {
                        Ok(b) if !b.is_empty() && b[0] == b'\n' => {
                            rd.consume(1);
                            rt.push('\n');
                        }
                        Ok(b) if cfg!(windows) && b.starts_with(b"\r\n") => {
                            rd.consume(2);
                            rt.push('\n');
                        }
                        _ => break,
                    }
                }
                break;
            }
            buf.extend_from_slice(&line);
        }
        if buf.is_empty() {
            return None;
        }
        while buf.last() == Some(&b'\n') {
            buf.pop();
            rt.insert(0, '\n');
        }
        return Some((bytes_to_string(buf), rt));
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
    // regex RS (gawk): read everything that is left and split lazily
    let re = compile_re(rs, false).ok()?;
    let mut all = Vec::new();
    let _ = rd.read_to_end(&mut all);
    let mut text = PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    text.push_str(&bytes_to_string(all));
    if text.is_empty() {
        return None;
    }
    // put back the remainder through a small trick: we cannot unread, so handle by returning
    // the first record and keeping the rest in a thread-local
    let (first, rt, rest) = match re.find(&text) {
        Some(m) => (text[..m.start()].to_string(), text[m.start()..m.end()].to_string(), text[m.end()..].to_string()),
        None => (text, String::new(), String::new()),
    };
    PENDING.with(|p| *p.borrow_mut() = rest);
    Some((first, rt))
}

thread_local! {
    static PENDING: RefCell<String> = const { RefCell::new(String::new()) };
}

fn compile_re(src: &str, icase: bool) -> Result<Regex, String> {
    let conv = crate::applets::grep::ere_to_rust(src);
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
        if bs[i] == b'\\' && i + 1 < bs.len() && (bs[i + 1] == b'&' || bs[i + 1] == b'\\') {
            out.push_str(&repl[chunk..i]);
            out.push(bs[i + 1] as char);
            i += 2;
            chunk = i;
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

fn substitute(re: &Regex, src: &str, repl: &str, global: bool) -> (String, usize) {
    let Some(m0) = re.find(src) else {
        return (String::new(), 0);
    };
    let plain_repl = !repl.as_bytes().iter().any(|&b| b == b'&' || b == b'\\');
    if !global {
        let mut out = String::with_capacity(src.len() + repl.len());
        out.push_str(&src[..m0.start()]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(&mut out, repl, m0.as_str());
        }
        out.push_str(&src[m0.end()..]);
        return (out, 1);
    }
    let mut out = String::with_capacity(src.len() + repl.len());
    let mut last = 0;
    let mut n = 0;
    let mut next_m = Some(m0);
    let mut pos;
    while let Some(m) = next_m {
        // an empty match right after the previous match is skipped (gawk behaviour)
        if m.start() == m.end() && n > 0 && m.start() == last && last != 0 {
            let next = next_char_boundary(src, m.start());
            if next > src.len() {
                break;
            }
            next_m = re.find_at(src, next);
            continue;
        }
        out.push_str(&src[last..m.start()]);
        if plain_repl {
            out.push_str(repl);
        } else {
            push_awk_repl(&mut out, repl, m.as_str());
        }
        n += 1;
        last = m.end();
        if m.start() == m.end() {
            // empty match: copy one character and move on
            let next = next_char_boundary(src, m.end());
            if m.end() < src.len() {
                out.push_str(&src[m.end()..next]);
            }
            last = next.min(src.len());
            pos = next;
        } else {
            pos = m.end();
        }
        next_m = if pos <= src.len() { re.find_at(src, pos) } else { None };
    }
    if last <= src.len() {
        out.push_str(&src[last.min(src.len())..]);
    }
    (out, n)
}

fn next_char_boundary(s: &str, i: usize) -> usize {
    let mut j = i + 1;
    while j < s.len() && !s.is_char_boundary(j) {
        j += 1;
    }
    j
}

fn push_gensub_repl(out: &mut String, repl: &str, caps: &regex::Captures<'_>) {
    let bs = repl.as_bytes();
    let mut i = 0;
    let mut chunk = 0;
    while i < bs.len() {
        if bs[i] == b'&' {
            out.push_str(&repl[chunk..i]);
            if let Some(m) = caps.get(0) {
                out.push_str(m.as_str());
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
                    if let Some(m) = caps.get(g) {
                        out.push_str(m.as_str());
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

fn gensub_exec(re: &Regex, src: &str, repl: &str, global: bool, nth: usize) -> String {
    let mut out = String::with_capacity(src.len() + repl.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    let mut count = 0usize;
    let mut matched_any = false;
    while pos <= src.len() {
        let Some(caps) = re.captures_at(src, pos) else {
            break;
        };
        let m = caps.get(0).unwrap();
        if m.start() == m.end() && count > 0 && m.start() == last && last != 0 {
            let next = next_char_boundary(src, m.start());
            if next > src.len() {
                break;
            }
            pos = next;
            continue;
        }
        count += 1;
        if global || count == nth {
            out.push_str(&src[last..m.start()]);
            push_gensub_repl(&mut out, repl, &caps);
            matched_any = true;
            last = m.end();
            if !global {
                break;
            }
            if m.start() == m.end() {
                let next = next_char_boundary(src, m.end());
                if m.end() < src.len() {
                    out.push_str(&src[m.end()..next]);
                }
                last = next.min(src.len());
                pos = next;
            } else {
                pos = m.end();
            }
        } else {
            pos = if m.start() == m.end() {
                let next = next_char_boundary(src, m.end());
                if next > src.len() {
                    break;
                }
                next
            } else {
                m.end()
            };
        }
    }
    if !matched_any {
        return src.to_string();
    }
    if last <= src.len() {
        out.push_str(&src[last..]);
    }
    out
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

fn sort_awk_entries(items: &mut [(Rc<str>, Val)], how: &str, cf: &str) {
    use std::cmp::Ordering;
    if how == "@unsorted" {
        return;
    }
    let cmp_f64 = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    let cmp_type_val = |a: &Val, b: &Val| -> Ordering {
        let a_num = matches!(a, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
        let b_num = matches!(b, Val::Num(_) | Val::StrNum(..) | Val::Uninit);
        match (a_num, b_num) {
            (true, true) => cmp_f64(num_of(a), num_of(b)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => str_of(a, cf).cmp(&str_of(b, cf)),
        }
    };
    let desc = how.ends_with("_desc");
    items.sort_by(|(ka, va), (kb, vb)| {
        let ord = match how {
            "@val_type_asc" | "@val_type_desc" => cmp_type_val(va, vb),
            "@val_num_asc" | "@val_num_desc" => cmp_f64(num_of(va), num_of(vb)).then_with(|| str_of(va, cf).cmp(&str_of(vb, cf))),
            "@val_str_asc" | "@val_str_desc" => str_of(va, cf).cmp(&str_of(vb, cf)),
            "@ind_num_asc" | "@ind_num_desc" => cmp_f64(str_to_num(ka), str_to_num(kb)).then_with(|| ka.cmp(kb)),
            "@ind_str_asc" | "@ind_str_desc" => ka.cmp(kb),
            _ => cmp_type_val(va, vb),
        };
        if desc { ord.reverse() } else { ord }
    });
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('/') => out.push('/'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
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
            return 2;
        }
    };
    let mut p = Parser { t: toks, p: 0, regexes: vec![], no_gt: 0, no_in: 0 };
    let prog = match p.program() {
        Ok(pr) => pr,
        Err(e) => {
            io.errf(format_args!("awk: {}\n", e));
            return 2;
        }
    };
    let mut regs = vec![];
    for r in &prog.regexes {
        match compile_re(r, false) {
            Ok(x) => regs.push(Rc::new(x)),
            Err(e) => {
                io.errf(format_args!("awk: {}\n", e));
                return 2;
            }
        }
    }
    let out = io.fds[1].as_deref().map(|f| std::io::BufWriter::with_capacity(64 * 1024, f));
    let mut it = Interp {
        prog: &prog,
        regs,
        dyn_re: Vec::new(),
        globals: Globals::default(),
        sp: Specials::default(),
        frames: vec![],
        fields: vec![String::new()],
        fields_valid: true,
        record_valid: false,
        field_mode: 0,
        nf: 0,
        out,
        outs: Vec::new(),
        ins: Vec::new(),
        io,
        cwd,
        env_override,
        files: files.clone(),
        file_idx: 0,
        cur: None,
        file_active: false,
        rec_buf: Vec::new(),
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
    if let Some(ref ev) = it.env_override {
        for (k, v) in ev {
            env.borrow_mut().set(k.clone(), strnum(v));
        }
    } else {
        for (k, v) in std::env::vars_os() {
            env.borrow_mut().set(k.to_string_lossy().into_owned(), strnum(&v.to_string_lossy()));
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
