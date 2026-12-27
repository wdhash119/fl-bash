//! `$(( ))` / `(( ))` / `let` arithmetic: 64-bit signed integers, C operator precedence.

pub trait ArithEnv {
    fn get_var(&mut self, name: &str, idx: Option<i64>) -> Result<Option<String>, String>;
    fn set_var(&mut self, name: &str, idx: Option<i64>, v: i64) -> Result<(), String>;
    /// The variable's value when it is a plain decimal integer (no copy); None = use get_var.
    fn get_int_fast(&self, _name: &str) -> Option<i64> {
        None
    }
    fn nounset(&self) -> bool {
        false
    }
    /// associative arrays: `n[x]` in arithmetic uses the subscript text `x` as the key
    fn is_assoc(&self, _name: &str) -> bool {
        false
    }
    fn get_key(&mut self, _name: &str, _key: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Fast path: associative array element value when it is a plain decimal integer (zero copy).
    fn get_key_int_fast(&self, _name: &str, _key: &str) -> Option<i64> {
        None
    }
    /// Fast path: indexed array element value when it is a plain decimal integer (zero copy).
    fn get_arr_int_fast(&self, _name: &str, _idx: i64) -> Option<i64> {
        None
    }
    fn set_key(&mut self, _name: &str, _key: &str, _v: i64) -> Result<(), String> {
        Ok(())
    }
    /// Read-only evaluation: every assignment operator (`=`, `+=` and the other compound
    /// assignments, `++`, `--`) is an error and nothing is written. It holds for the whole
    /// evaluation, including expressions reached through a variable's value (`i='PATH=7'`).
    fn read_only(&self) -> bool {
        false
    }
}

/// The message of a refused assignment in read-only evaluation (`${!x}` subscripts).
pub const RO_MSG: &str = "assignment not allowed in an indirect expansion subscript";


fn key_text(e: &E, env: &mut dyn ArithEnv, d: usize) -> Result<String, EvE> {
    Ok(match e {
        // bash: an associative array's subscript is its text, not a number
        E::SubSrc(t) => t.clone(),
        E::Var(n, None) => n.clone(),
        E::Num(n) => n.to_string(),
        _ => ev(e, env, d)?.to_string(),
    })
}

fn val_of(s: Option<String>, name: &str, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, EvE> {
    match s {
        None => {
            if env.nounset() {
                Err(EvE::Plain(format!("{}: unbound variable", name)))
            } else {
                Ok(0)
            }
        }
        Some(s) => {
            let t = s.trim();
            let digits = t.strip_prefix(['-', '+']).unwrap_or(t);
            let octal_like = digits.len() > 1 && digits.starts_with('0');
            if t.is_empty() {
                Ok(0)
            } else if let (false, Ok(n)) = (octal_like, t.parse::<i64>()) {
                Ok(n)
            } else {
                match eval_depth_cmd(&s, env, depth + 1) {
                    Ok(v) => Ok(v),
                    Err((m, true)) => Err(EvE::Sub(m)),
                    Err((m, false)) => Err(EvE::Plain(m)),
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum E {
    Num(i64),
    Var(String, Option<Box<E>>),
    Un(&'static str, Box<E>),
    /// operator, operands, and where bash's error pointer (`lasttp`) is after the right operand
    Bin(&'static str, Box<E>, Box<E>, u32),
    Assign(&'static str, String, Option<Box<E>>, Box<E>, u32),
    IncDec(bool /*pre*/, bool /*inc*/, String, Option<Box<E>>),
    Tern(Box<E>, Box<E>, Box<E>),
    Comma(Box<E>, Box<E>),
    /// an array subscript: its own expression text, evaluated (and reported) on its own like bash
    SubSrc(String),
}

#[derive(Debug, Clone, PartialEq)]
enum T {
    Num(i64),
    Id(String),
    Op(&'static str),
    /// `[...]` right after a name: the subscript text
    Sub(String),
    /// a token bash would reject when it reads it (bad number, unknown character), and where
    /// bash cuts the shown expression (a bad number: right after it; else the whole text)
    Bad(&'static str, u32),
}

const OPS: &[&str] = &[
    "<<=", ">>=", "**", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "+=", "-=", "*=", "/=", "%=", "&=",
    "^=", "|=", "+", "-", "*", "/", "%", "<", ">", "&", "^", "|", "!", "~", "?", ":", "=", "(", ")", ",",
];

/// An error at a position: bash prints `EXPR: MSG (error token is "REST")`, where REST is the
/// expression text from the start of the last token it had read.
#[derive(Debug)]
struct XErr {
    msg: &'static str,
    at: usize,
    /// show the expression only up to here (bash, for a bad number)
    end: Option<usize>,
}

/// Errors while evaluating: positioned ones are formatted with the expression; others
/// (readonly, unbound, errors of a nested expression held in a variable) are passed through.
/// `Sub` marks an error raised while evaluating an array subscript `a[SUB]` (bash prints it
/// without the `((:`/`let:` prefix and aborts the command/line like an integer-assignment error).
enum EvE {
    At(&'static str, u32),
    Plain(String),
    Sub(String),
}

impl From<String> for EvE {
    fn from(s: String) -> EvE {
        EvE::Plain(s)
    }
}

/// bash's strlong(): `0x..` hex, `0..` octal, `base#digits`, else decimal; wraps on overflow.
fn parse_num(s: &str) -> Result<i64, &'static str> {
    let b = s.as_bytes();
    let mut base: i64 = 10;
    let mut found_base = false;
    let mut i = 0;
    if b[0] == b'0' {
        i = 1;
        if b.len() == 1 {
            return Ok(0);
        }
        if b[1] == b'x' || b[1] == b'X' {
            base = 16;
            i = 2;
        } else {
            base = 8;
        }
        found_base = true;
    }
    let mut v: i64 = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c == b'#' {
            if found_base {
                return Err("invalid number");
            }
            if !(2..=64).contains(&v) {
                return Err("invalid arithmetic base");
            }
            base = v;
            v = 0;
            found_base = true;
            // bash only checks that something digit-like follows (`2#3` is "value too great")
            if b.get(i).and_then(|&n| digit_val(n, base)).is_none() {
                return Err("invalid integer constant");
            }
            continue;
        }
        match digit_val(c, base) {
            Some(d) => {
                if d >= base {
                    return Err("value too great for base");
                }
                v = v.wrapping_mul(base).wrapping_add(d);
            }
            None => break,
        }
    }
    Ok(v)
}

fn digit_val(c: u8, base: i64) -> Option<i64> {
    Some(match c {
        b'0'..=b'9' => (c - b'0') as i64,
        b'a'..=b'z' => (c - b'a') as i64 + 10,
        b'A'..=b'Z' => (c - b'A') as i64 + if base <= 36 { 10 } else { 36 },
        b'@' => 62,
        b'_' => 63,
        _ => return None,
    })
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// Tokens with their byte offsets. A bad token ends the list (bash stops reading there).
fn lex(s: &str) -> (Vec<T>, Vec<u32>) {
    let c = s.as_bytes();
    let mut i = 0;
    let mut out = vec![];
    let mut offs = vec![];
    while i < c.len() {
        let ch = c[i];
        if is_ws(ch) {
            i += 1;
            continue;
        }
        let st = i;
        if ch.is_ascii_digit() {
            while i < c.len() && (c[i].is_ascii_alphanumeric() || c[i] == b'#' || c[i] == b'_' || c[i] == b'@') {
                i += 1;
            }
            offs.push(st as u32);
            match parse_num(&s[st..i]) {
                Ok(n) => out.push(T::Num(n)),
                Err(m) => {
                    out.push(T::Bad(m, i as u32));
                    break;
                }
            }
            continue;
        }
        if ch == b'_' || ch.is_ascii_alphabetic() {
            while i < c.len() && (c[i] == b'_' || c[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            offs.push(st as u32);
            out.push(T::Id(s[st..i].to_string()));
            if c.get(i) == Some(&b'[') {
                // bash reads `name[...]` as one token; the subscript is its own expression
                let mut depth = 0usize;
                let mut j = i;
                let mut close = None;
                while j < c.len() {
                    match c[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(j);
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                match close {
                    Some(j) => {
                        offs.push(i as u32);
                        out.push(T::Sub(s[i + 1..j].to_string()));
                        i = j + 1;
                    }
                    None => {
                        offs.push(st as u32);
                        out.push(T::Bad("bad array subscript", c.len() as u32));
                        break;
                    }
                }
            }
            continue;
        }
        offs.push(st as u32);
        if (ch == b'+' || ch == b'-') && c.get(i + 1) == Some(&ch) && c.get(i + 2) != Some(&b'=') {
            // `++`/`--` is an increment only after a name (postfix) or before one (prefix);
            // otherwise bash reads two signs: `5 ++ 3` is 5 + (+3).
            let after_name = matches!(out.last(), Some(T::Id(_)) | Some(T::Sub(_)));
            let mut j = i + 2;
            while j < c.len() && is_ws(c[j]) {
                j += 1;
            }
            let before_name = j < c.len() && (c[j] == b'_' || c[j].is_ascii_alphabetic());
            if after_name || before_name {
                out.push(T::Op(if ch == b'+' { "++" } else { "--" }));
                i += 2;
            } else {
                out.push(T::Op(if ch == b'+' { "+" } else { "-" }));
                i += 1;
            }
            continue;
        }
        let mut found = false;
        for op in OPS {
            if c[i..].starts_with(op.as_bytes()) {
                out.push(T::Op(op));
                i += op.len();
                found = true;
                break;
            }
        }
        if !found {
            out.push(T::Bad("arithmetic syntax error: invalid arithmetic operator", c.len() as u32));
            break;
        }
    }
    (out, offs)
}

struct P {
    t: Vec<T>,
    offs: Vec<u32>,
    i: usize,
    depth: usize,
}

fn prec(op: &str) -> Option<(u8, bool)> {
    // (precedence, right-assoc)
    Some(match op {
        "||" => (3, false),
        "&&" => (4, false),
        "|" => (5, false),
        "^" => (6, false),
        "&" => (7, false),
        "==" | "!=" => (8, false),
        "<" | ">" | "<=" | ">=" => (9, false),
        "<<" | ">>" => (10, false),
        "+" | "-" => (11, false),
        "*" | "/" | "%" => (12, false),
        "**" => (13, true),
        _ => return None,
    })
}

type PR<X> = Result<X, XErr>;

impl P {
    fn peek(&self) -> Option<&T> {
        self.t.get(self.i)
    }
    /// bash's `lasttp`: the start of the token being looked at, or of the last one at the end
    fn lasttp(&self) -> u32 {
        let n = self.offs.len();
        if n == 0 {
            0
        } else {
            self.offs[self.i.min(n - 1)]
        }
    }
    fn err<X>(&self, msg: &'static str) -> PR<X> {
        Err(XErr { msg, at: self.lasttp() as usize, end: None })
    }
    /// step to the next token; a bad token is classified by its position instead:
    /// operand position reports `operand expected`, operator position reports the
    /// token's own message (bash's readtok does the same)
    fn bump(&mut self) -> PR<()> {
        self.i += 1;
        Ok(())
    }
    /// A bad token met where an operand is expected: bash reports the generic
    /// `operand expected` for unknown operator characters, but keeps specific
    /// diagnostics (value too great for base, bad array subscript) as they are.
    fn bad_operand(&self, m: &'static str, end: u32) -> XErr {
        if m == "arithmetic syntax error: invalid arithmetic operator" {
            XErr { msg: "arithmetic syntax error: operand expected", at: self.lasttp() as usize, end: None }
        } else {
            XErr { msg: m, at: self.lasttp() as usize, end: Some(end as usize) }
        }
    }
    /// `[...]` after a name: the subscript as its own expression
    fn subscript(&mut self) -> PR<Option<Box<E>>> {
        if let Some(T::Sub(text)) = self.peek().cloned() {
            if text.trim().is_empty() {
                return self.err("bad array subscript");
            }
            self.bump()?;
            return Ok(Some(Box::new(E::SubSrc(text))));
        }
        Ok(None)
    }
    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), Some(T::Op(x)) if *x == o)
    }
    fn is_assign_op(&self) -> bool {
        matches!(self.peek(), Some(T::Op(o)) if matches!(*o, "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "^=" | "|="))
    }
    fn comma(&mut self) -> PR<E> {
        let mut l = self.assign()?;
        while self.is_op(",") {
            self.bump()?;
            let r = self.assign()?;
            l = E::Comma(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn assign(&mut self) -> PR<E> {
        // lvalue op= expr
        if let Some(T::Id(name)) = self.peek().cloned() {
            let save = self.i;
            self.bump()?;
            let idx = self.subscript()?;
            if let Some(T::Op(op)) = self.peek().cloned() {
                if self.is_assign_op() {
                    self.bump()?;
                    let r = self.assign()?;
                    let at = self.lasttp();
                    return Ok(E::Assign(op, name, idx, Box::new(r), at));
                }
            }
            self.i = save;
        }
        let e = self.ternary()?;
        if self.is_assign_op() {
            return self.err("attempted assignment to non-variable");
        }
        Ok(e)
    }
    fn ternary(&mut self) -> PR<E> {
        let c = self.binary(0)?;
        if self.is_op("?") {
            self.bump()?;
            if self.peek().is_none() || self.is_op(":") {
                return self.err("expression expected");
            }
            let a = self.comma()?;
            if !self.is_op(":") {
                return self.err("`:' expected for conditional expression");
            }
            self.bump()?;
            if self.peek().is_none() {
                return self.err("expression expected");
            }
            let b = self.ternary()?;
            return Ok(E::Tern(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
    }
    fn binary(&mut self, min: u8) -> PR<E> {
        let mut l = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(T::Op(o)) => *o,
                // a bad token right after a complete operand: operator position
                Some(T::Bad(m, end)) => {
                    return Err(XErr { msg: m, at: self.lasttp() as usize, end: Some(*end as usize) });
                }
                _ => break,
            };
            let (p, right) = match prec(op) {
                Some(x) => x,
                None => break,
            };
            if p < min {
                break;
            }
            self.bump()?;
            // bash reports division by 0 at the divisor, other errors at the token it is on
            let rhs_at = self.lasttp();
            let r = self.binary(if right { p } else { p + 1 })?;
            let at = if op == "/" || op == "%" { rhs_at } else { self.lasttp() };
            l = E::Bin(op, Box::new(l), Box::new(r), at);
        }
        Ok(l)
    }
    fn unary(&mut self) -> PR<E> {
        if self.depth >= 256 {
            return self.err("expression recursion level exceeded");
        }
        match self.peek().cloned() {
            Some(T::Op(o)) if matches!(o, "+" | "-" | "!" | "~") => {
                self.bump()?;
                self.depth += 1;
                let e = self.unary();
                self.depth -= 1;
                Ok(E::Un(o, Box::new(e?)))
            }
            Some(T::Op(o)) if o == "++" || o == "--" => {
                self.bump()?;
                match self.peek().cloned() {
                    Some(T::Id(n)) => {
                        self.bump()?;
                        let idx = self.subscript()?;
                        Ok(E::IncDec(true, o == "++", n, idx))
                    }
                    _ => self.err("arithmetic syntax error: operand expected"),
                }
            }
            _ => self.postfix(),
        }
    }
    fn postfix(&mut self) -> PR<E> {
        match self.peek().cloned() {
            Some(T::Num(n)) => {
                self.bump()?;
                Ok(E::Num(n))
            }
            Some(T::Id(n)) => {
                self.bump()?;
                let idx = self.subscript()?;
                if self.is_op("++") || self.is_op("--") {
                    let inc = self.is_op("++");
                    self.bump()?;
                    return Ok(E::IncDec(false, inc, n, idx));
                }
                Ok(E::Var(n, idx))
            }
            Some(T::Op("(")) => {
                if self.depth >= 256 {
                    return self.err("expression recursion level exceeded");
                }
                self.bump()?;
                self.depth += 1;
                let e = self.comma();
                self.depth -= 1;
                let e = e?;
                if !self.is_op(")") {
                    return self.err("missing `)'");
                }
                self.bump()?;
                Ok(e)
            }
            _ => match self.peek() {
                Some(T::Bad(m, end)) => Err(self.bad_operand(m, *end)),
                _ => self.err("arithmetic syntax error: operand expected"),
            },
        }
    }
}

/// `EXPR: MSG (error token is "REST")` as bash prints it (leading blanks of EXPR dropped).
fn fmt_err(src: &str, msg: &str, at: usize) -> String {
    let at = at.min(src.len());
    format!("{}: {} (error token is \"{}\")", src.trim_start_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r')), msg, &src[at..])
}

/// An error message that bash prefixes with the command (`((: `, `let: `, `[[: `): the
/// positioned expression errors. `x: unbound variable` / `x: readonly variable` are not.
pub fn is_expr_err(e: &str) -> bool {
    e.ends_with("\")") && e.contains(" (error token is \"")
}

pub fn is_unbound(e: &str) -> bool {
    e.ends_with(": unbound variable")
}

#[derive(Clone)]
pub struct Compiled(std::rc::Rc<E>);

pub fn compile(src: &str) -> Result<Option<Compiled>, String> {
    if let Some(e) = PARSE_CACHE.with(|c| c.borrow().get(src).cloned()) {
        return Ok(Some(Compiled(e)));
    }
    let (toks, offs) = lex(src);
    if toks.is_empty() {
        return Ok(None);
    }
    let mut p = P { t: toks, offs, i: 0, depth: 0 };
    let parsed = (|| {
        let e = p.comma()?;
        if p.i < p.t.len() {
            return p.err("arithmetic syntax error in expression");
        }
        Ok(e)
    })();
    let e = match parsed {
        Ok(e) => std::rc::Rc::new(e),
        Err(x) => return Err(fmt_err(&src[..x.end.unwrap_or(src.len()).min(src.len())], x.msg, x.at)),
    };
    PARSE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 512 {
            c.clear();
        }
        c.insert(src.to_string(), e.clone());
    });
    Ok(Some(Compiled(e)))
}

#[inline]
pub fn eval_compiled_cmd(e: &Compiled, src: &str, env: &mut dyn ArithEnv) -> Result<i64, (String, bool)> {
    match ev(&e.0, env, 0) {
        Ok(v) => Ok(v),
        Err(EvE::At(m, at)) => Err((fmt_err(src, m, at as usize), false)),
        Err(EvE::Plain(s)) => Err((s, false)),
        Err(EvE::Sub(s)) => Err((s, true)),
    }
}

pub fn eval(src: &str, env: &mut dyn ArithEnv) -> Result<i64, String> {
    eval_depth_cmd(src, env, 0).map_err(|(m, _)| m)
}

pub fn eval_cmd(src: &str, env: &mut dyn ArithEnv) -> Result<i64, (String, bool)> {
    eval_depth_cmd(src, env, 0)
}

fn eval_depth(src: &str, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, String> {
    eval_depth_cmd(src, env, depth).map_err(|(m, _)| m)
}

#[cold]
#[inline(never)]
fn eval_partial_comma_on_err(src: &str, env: &mut dyn ArithEnv, depth: usize) -> Option<(String, bool)> {
    if depth >= 64 {
        return None;
    }
    let mut s = src.trim();
    while let Some(rest) = s.strip_prefix('(') {
        let b = rest.as_bytes();
        let mut pd = 1usize;
        let mut bd = 0usize;
        let mut saw_comma_at_1 = false;
        for &ch in b {
            match ch {
                b'[' => bd += 1,
                b']' => bd = bd.saturating_sub(1),
                b'(' if bd == 0 => pd += 1,
                b')' if bd == 0 => {
                    pd -= 1;
                    if pd == 0 {
                        break;
                    }
                }
                b',' if bd == 0 && pd == 1 => saw_comma_at_1 = true,
                _ => {}
            }
        }
        if saw_comma_at_1 {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    let b = s.as_bytes();
    let mut pd = 0usize;
    let mut bd = 0usize;
    let mut start = 0usize;
    let mut parts: Vec<&str> = Vec::new();
    for (i, &ch) in b.iter().enumerate() {
        match ch {
            b'[' => bd += 1,
            b']' => bd = bd.saturating_sub(1),
            b'(' if bd == 0 => pd += 1,
            b')' if bd == 0 => {
                if pd == 0 {
                    parts.push(&s[start..i]);
                    start = b.len();
                    break;
                }
                pd -= 1;
            }
            b',' if bd == 0 && pd == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < b.len() {
        parts.push(&s[start..]);
    }
    if parts.len() <= 1 {
        // Also handle leading parenthesized sub-expression before a failing operator (e.g. `(a=1)+`):
        // single-pass bash evaluates `(a=1)` before hitting the syntax error on `+`.
        if s.starts_with('(') {
            let mut pd = 0usize;
            let mut bd = 0usize;
            let mut close_at = None;
            for (i, &ch) in b.iter().enumerate() {
                match ch {
                    b'[' => bd += 1,
                    b']' => bd = bd.saturating_sub(1),
                    b'(' if bd == 0 => pd += 1,
                    b')' if bd == 0 => {
                        pd -= 1;
                        if pd == 0 {
                            close_at = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(ci) = close_at {
                if !s[ci + 1..].trim().is_empty() {
                    let lhs = &s[1..ci];
                    return match compile(lhs) {
                        Ok(Some(c)) => eval_compiled_cmd(&c, lhs, env).err(),
                        Ok(None) => None,
                        Err(_) => eval_partial_comma_on_err(lhs, env, depth + 1),
                    };
                }
            }
        }
        return None;
    }
    for part in parts {
        match compile(part) {
            Ok(Some(c)) => {
                if let Err(e) = eval_compiled_cmd(&c, part, env) {
                    return Some(e);
                }
            }
            Ok(None) => return None,
            Err(_) => return eval_partial_comma_on_err(part, env, depth + 1),
        }
    }
    None
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Zero-allocation fast evaluator for common simple arithmetic expressions
/// (`NAME`, `NAME++`, `++NAME`, `NAME op INT|NAME`, `NAME +=|-=|= INT|NAME`, `INT op INT`).
/// Returns `None` on anything complex, non-integer variables, div/mod by zero, or read-only
/// mutations so the full parser/evaluator handles exact Bash diagnostics and semantics.
#[inline]
fn try_eval_fast(src: &str, env: &mut dyn ArithEnv) -> Option<Result<i64, (String, bool)>> {
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut end = b.len();
    while i < end && is_ws(b[i]) {
        i += 1;
    }
    while end > i && is_ws(b[end - 1]) {
        end -= 1;
    }
    if i == end {
        return Some(Ok(0));
    }
    let s = &src[i..end];
    let sb = s.as_bytes();
    if let Some(n) = plain_int(s) {
        return Some(Ok(n));
    }
    // Prefix ++NAME / --NAME
    if sb.len() >= 3 && ((sb[0] == b'+' && sb[1] == b'+') || (sb[0] == b'-' && sb[1] == b'-')) {
        let inc = sb[0] == b'+';
        let rest = s[2..].trim_start_matches(|c: char| is_ws(c as u8));
        let rb = rest.as_bytes();
        if !rb.is_empty() && is_ident_start(rb[0]) && rb[1..].iter().all(|&c| is_ident_cont(c)) {
            if env.read_only() {
                return None;
            }
            let cur = env.get_int_fast(rest)?;
            let nv = if inc { cur.wrapping_add(1) } else { cur.wrapping_sub(1) };
            return Some(match env.set_var(rest, None, nv) {
                Ok(()) => Ok(nv),
                Err(e) => Err((e, false)),
            });
        }
        return None;
    }
    // Leading identifier or integer operand
    let (lhs_name, lhs_val, mut p): (Option<&str>, Option<i64>, usize) = if is_ident_start(sb[0]) {
        let mut j = 1usize;
        while j < sb.len() && is_ident_cont(sb[j]) {
            j += 1;
        }
        (Some(&s[..j]), None, j)
    } else if sb[0].is_ascii_digit() || (sb[0] == b'-' && sb.get(1).is_some_and(|c| c.is_ascii_digit())) {
        let mut j = if sb[0] == b'-' { 1 } else { 0 };
        while j < sb.len() && sb[j].is_ascii_digit() {
            j += 1;
        }
        let n = plain_int(&s[..j])?;
        (None, Some(n), j)
    } else {
        return None;
    };
    while p < sb.len() && is_ws(sb[p]) {
        p += 1;
    }
    if p == sb.len() {
        let name = lhs_name?;
        return env.get_int_fast(name).map(Ok);
    }
    // Postfix NAME++ / NAME--
    if let Some(name) = lhs_name {
        if &sb[p..] == b"++" || &sb[p..] == b"--" {
            if env.read_only() {
                return None;
            }
            let inc = sb[p] == b'+';
            let cur = env.get_int_fast(name)?;
            let nv = if inc { cur.wrapping_add(1) } else { cur.wrapping_sub(1) };
            return Some(match env.set_var(name, None, nv) {
                Ok(()) => Ok(cur),
                Err(e) => Err((e, false)),
            });
        }
    }
    // Binary or simple assignment operator
    let (op, op_len): (u8, usize) = match sb[p] {
        b'+' if sb.get(p + 1) == Some(&b'=') => (b'A', 2), // +=
        b'-' if sb.get(p + 1) == Some(&b'=') => (b'S', 2), // -=
        b'=' if sb.get(p + 1) == Some(&b'=') => (b'E', 2), // ==
        b'!' if sb.get(p + 1) == Some(&b'=') => (b'N', 2), // !=
        b'<' if sb.get(p + 1) == Some(&b'=') => (b'L', 2), // <=
        b'>' if sb.get(p + 1) == Some(&b'=') => (b'G', 2), // >=
        b'+' if sb.get(p + 1) != Some(&b'+') => (b'+', 1),
        b'-' if sb.get(p + 1) != Some(&b'-') => (b'-', 1),
        b'*' if !matches!(sb.get(p + 1), Some(b'*' | b'=')) => (b'*', 1),
        b'/' if sb.get(p + 1) != Some(&b'=') => (b'/', 1),
        b'%' if sb.get(p + 1) != Some(&b'=') => (b'%', 1),
        b'<' if sb.get(p + 1) != Some(&b'<') => (b'<', 1),
        b'>' if sb.get(p + 1) != Some(&b'>') => (b'>', 1),
        b'=' => (b'=', 1),
        _ => return None,
    };
    p += op_len;
    while p < sb.len() && is_ws(sb[p]) {
        p += 1;
    }
    if p >= sb.len() {
        return None;
    }
    let rhs_s = &s[p..];
    let rhs_b = rhs_s.as_bytes();
    let rv = if let Some(n) = plain_int(rhs_s) {
        n
    } else if is_ident_start(rhs_b[0]) && rhs_b[1..].iter().all(|&c| is_ident_cont(c)) {
        env.get_int_fast(rhs_s)?
    } else if rhs_b.len() >= 4 && rhs_b[rhs_b.len() - 1] == b']' && is_ident_start(rhs_b[0]) {
        let lb = memchr::memchr(b'[', rhs_b)?;
        if !rhs_b[1..lb].iter().all(|&c| is_ident_cont(c)) {
            return None;
        }
        let arr_name = &rhs_s[..lb];
        let sub = &rhs_s[lb + 1..rhs_s.len() - 1];
        if env.is_assoc(arr_name) {
            if sub.is_empty()
                || sub.as_bytes().iter().any(|&c| matches!(c, b'\\' | b'$' | b'`' | b'[' | b']' | b'"' | b'\''))
            {
                return None;
            }
            env.get_key_int_fast(arr_name, sub)?
        } else {
            let sub_t = sub.trim();
            let idx = if let Some(n) = plain_int(sub_t) {
                n
            } else if !sub_t.is_empty()
                && is_ident_start(sub_t.as_bytes()[0])
                && sub_t.as_bytes()[1..].iter().all(|&c| is_ident_cont(c))
            {
                env.get_int_fast(sub_t)?
            } else {
                return None;
            };
            env.get_arr_int_fast(arr_name, idx)?
        }
    } else {
        return None;
    };
    if matches!(op, b'=' | b'A' | b'S') {
        let name = lhs_name?;
        if env.read_only() {
            return None;
        }
        let nv = match op {
            b'=' => rv,
            b'A' => env.get_int_fast(name)?.wrapping_add(rv),
            b'S' => env.get_int_fast(name)?.wrapping_sub(rv),
            _ => unreachable!(),
        };
        return Some(match env.set_var(name, None, nv) {
            Ok(()) => Ok(nv),
            Err(e) => Err((e, false)),
        });
    }
    let lv = match lhs_val {
        Some(v) => v,
        None => env.get_int_fast(lhs_name?)?,
    };
    let out = match op {
        b'+' => lv.wrapping_add(rv),
        b'-' => lv.wrapping_sub(rv),
        b'*' => lv.wrapping_mul(rv),
        b'/' => {
            if rv == 0 || (lv == i64::MIN && rv == -1) {
                return None;
            }
            lv / rv
        }
        b'%' => {
            if rv == 0 || (lv == i64::MIN && rv == -1) {
                return None;
            }
            lv % rv
        }
        b'<' => i64::from(lv < rv),
        b'>' => i64::from(lv > rv),
        b'L' => i64::from(lv <= rv),
        b'G' => i64::from(lv >= rv),
        b'E' => i64::from(lv == rv),
        b'N' => i64::from(lv != rv),
        _ => return None,
    };
    Some(Ok(out))
}

fn eval_depth_cmd(src: &str, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, (String, bool)> {
    if depth > 1024 {
        return Err((fmt_err(src, "expression recursion level exceeded", 0), false));
    }
    if let Some(res) = try_eval_fast(src, env) {
        return res;
    }
    let e = match compile(src) {
        Ok(Some(e)) => e,
        Ok(None) => return Ok(0),
        Err(full_err) => {
            if let Some(early) = eval_partial_comma_on_err(src, env, depth) {
                return Err(early);
            }
            return Err((full_err, false));
        }
    };
    match ev(&e.0, env, depth) {
        Ok(v) => Ok(v),
        Err(EvE::At(m, at)) => Err((fmt_err(src, m, at as usize), false)),
        Err(EvE::Plain(s)) => Err((s, false)),
        Err(EvE::Sub(s)) => Err((s, true)),
    }
}

thread_local! {
    static PARSE_CACHE: std::cell::RefCell<crate::shell::HashMap<String, std::rc::Rc<E>>> =
        std::cell::RefCell::new(crate::shell::HashMap::default());
}

/// A plain decimal integer as arithmetic would read it: optional `-`, digits, no leading zero
/// (that would be octal), no blanks. Anything else returns None (use the full evaluator).
#[inline]
pub fn plain_int(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let (neg, d) = if b.first() == Some(&b'-') { (true, &b[1..]) } else { (false, b) };
    if d.is_empty() || d.len() > 18 || (d.len() > 1 && d[0] == b'0') {
        return None;
    }
    let mut acc: i64 = 0;
    for &c in d {
        let dig = c.wrapping_sub(b'0');
        if dig > 9 {
            return None;
        }
        acc = acc * 10 + dig as i64;
    }
    Some(if neg { -acc } else { acc })
}

fn read_var(name: &str, idx: Option<i64>, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, EvE> {
    if idx.is_none() {
        if let Some(n) = env.get_int_fast(name) {
            return Ok(n);
        }
    }
    let v = env.get_var(name, idx)?;
    Ok(val_of(v, name, env, depth)?)
}

fn ev(e: &E, env: &mut dyn ArithEnv, d: usize) -> Result<i64, EvE> {
    Ok(match e {
        E::Num(n) => *n,
        E::Var(n, Some(x)) if env.is_assoc(n) => {
            let k = key_text(x, env, d)?;
            if let Some(v) = env.get_key_int_fast(n, &k) {
                v
            } else {
                let v = env.get_key(n, &k)?;
                val_of(v, n, env, d)?
            }
        }
        E::Assign(op, name, Some(x), rhs, at) if env.is_assoc(name) => {
            if env.read_only() {
                return Err(EvE::At(RO_MSG, 0));
            }
            if *op == "=" {
                let r = ev(rhs, env, d)?;
                let k = key_text(x, env, d)?;
                env.set_key(name, &k, r)?;
                r
            } else {
                let k = key_text(x, env, d)?;
                let cur = env.get_key(name, &k)?;
                let cur = val_of(cur, name, env, d)?;
                let r = ev(rhs, env, d)?;
                let v = binop(&op[..op.len() - 1], cur, r).map_err(|m| EvE::At(m, *at))?;
                env.set_key(name, &k, v)?;
                v
            }
        }
        E::IncDec(pre, inc, name, Some(x)) if env.is_assoc(name) => {
            if env.read_only() {
                return Err(EvE::At(RO_MSG, 0));
            }
            let k = key_text(x, env, d)?;
            let cur = env.get_key(name, &k)?;
            let cur = val_of(cur, name, env, d)?;
            let nv = if *inc { cur.wrapping_add(1) } else { cur.wrapping_sub(1) };
            env.set_key(name, &k, nv)?;
            if *pre {
                nv
            } else {
                cur
            }
        }
        E::Var(n, idx) => {
            let i = match idx {
                Some(x) => Some(ev(x, env, d)?),
                None => None,
            };
            read_var(n, i, env, d)?
        }
        E::Un(op, x) => {
            let v = ev(x, env, d)?;
            match *op {
                "-" => v.wrapping_neg(),
                "+" => v,
                "!" => (v == 0) as i64,
                _ => !v,
            }
        }
        E::Bin(op, a, b, at) => {
            if *op == "&&" {
                let l = ev(a, env, d)?;
                return Ok(if l == 0 { 0 } else { (ev(b, env, d)? != 0) as i64 });
            }
            if *op == "||" {
                let l = ev(a, env, d)?;
                return Ok(if l != 0 { 1 } else { (ev(b, env, d)? != 0) as i64 });
            }
            let l = ev(a, env, d)?;
            let r = ev(b, env, d)?;
            binop(op, l, r).map_err(|m| EvE::At(m, *at))?
        }
        E::Assign(op, name, idx, rhs, at) => {
            if env.read_only() {
                return Err(EvE::At(RO_MSG, 0));
            }
            if *op == "=" {
                let r = ev(rhs, env, d)?;
                let i = match idx {
                    Some(x) => Some(ev(x, env, d)?),
                    None => None,
                };
                env.set_var(name, i, r)?;
                r
            } else {
                let i = match idx {
                    Some(x) => Some(ev(x, env, d)?),
                    None => None,
                };
                let cur = read_var(name, i, env, d)?;
                let r = ev(rhs, env, d)?;
                let v = binop(&op[..op.len() - 1], cur, r).map_err(|m| EvE::At(m, *at))?;
                env.set_var(name, i, v)?;
                v
            }
        }
        E::IncDec(pre, inc, name, idx) => {
            if env.read_only() {
                return Err(EvE::At(RO_MSG, 0));
            }
            let i = match idx {
                Some(x) => Some(ev(x, env, d)?),
                None => None,
            };
            let cur = read_var(name, i, env, d)?;
            let nv = if *inc { cur.wrapping_add(1) } else { cur.wrapping_sub(1) };
            env.set_var(name, i, nv)?;
            if *pre {
                nv
            } else {
                cur
            }
        }
        E::Tern(c, a, b) => {
            if ev(c, env, d)? != 0 {
                ev(a, env, d)?
            } else {
                ev(b, env, d)?
            }
        }
        E::Comma(a, b) => {
            ev(a, env, d)?;
            ev(b, env, d)?
        }
        E::SubSrc(t) => eval_depth(t, env, d + 1).map_err(EvE::Sub)?,
    })
}

fn binop(op: &str, l: i64, r: i64) -> Result<i64, &'static str> {
    Ok(match op {
        "+" => l.wrapping_add(r),
        "-" => l.wrapping_sub(r),
        "*" => l.wrapping_mul(r),
        "/" | "%" => {
            if r == 0 {
                return Err("division by 0");
            }
            if op == "/" {
                l.wrapping_div(r)
            } else {
                l.wrapping_rem(r)
            }
        }
        "**" => {
            if r < 0 {
                return Err("exponent less than 0");
            }
            wrapping_pow_u64(l, r as u64)
        }
        "<<" => l.wrapping_shl(r as u32),
        ">>" => l.wrapping_shr(r as u32),
        "<" => (l < r) as i64,
        ">" => (l > r) as i64,
        "<=" => (l <= r) as i64,
        ">=" => (l >= r) as i64,
        "==" => (l == r) as i64,
        "!=" => (l != r) as i64,
        "&" => l & r,
        "^" => l ^ r,
        "|" => l | r,
        _ => return Err("arithmetic syntax error: invalid arithmetic operator"),
    })
}

#[inline]
fn wrapping_pow_u64(mut base: i64, mut exp: u64) -> i64 {
    if exp == 0 {
        return 1;
    }
    if base == 1 {
        return 1;
    }
    if base == -1 {
        return if exp & 1 == 0 { 1 } else { -1 };
    }
    if base == 0 {
        return 0;
    }
    let mut acc: i64 = 1;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = acc.wrapping_mul(base);
        }
        exp >>= 1;
        if exp > 0 {
            base = base.wrapping_mul(base);
        }
    }
    acc
}

/// Compact stack-machine opcodes for pure-integer `for ((...)); do ((...)); done` loops
/// evaluated directly on a local `[i64; 8]` register file (zero HashMap lookups per iteration).
#[derive(Clone, Copy, Debug)]
enum RegOp {
    Push(i64),
    Load(u8),
    Store(u8),
    PreInc(u8),
    PostInc(u8),
    PreDec(u8),
    PostDec(u8),
    Neg,
    Not,
    BitNot,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Shl,
    Shr,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    BitAnd,
    BitXor,
    BitOr,
    Pop,
    Jump(u32),
    JumpIfZero(u32),
    JumpIfNonZero(u32),
}

pub struct RegLoop {
    pub vars: Vec<String>,
    pub cond_written: u8,
    pub iter_written: u8,
    cond_ops: Vec<RegOp>,
    step_ops: Option<Vec<RegOp>>,
    body_ops: Option<Vec<RegOp>>,
}

fn reg_special_var(name: &str) -> bool {
    matches!(
        name,
        "RANDOM" | "SRANDOM" | "EPOCHSECONDS" | "EPOCHREALTIME" | "_" | "SECONDS" | "LINENO"
        | "BASHPID" | "BASH_SUBSHELL" | "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO"
        | "SHELLOPTS" | "BASHOPTS" | "DIRSTACK" | "BASH_EXECUTION_STRING"
        | "OPTIND" | "PATH" | "IFS" | "FUNCNEST"
    )
}

fn intern_reg(vars: &mut Vec<String>, name: &str) -> Option<u8> {
    if reg_special_var(name) {
        return None;
    }
    if let Some(pos) = vars.iter().position(|v| v == name) {
        return Some(pos as u8);
    }
    if vars.len() >= 8 {
        return None;
    }
    let idx = vars.len() as u8;
    vars.push(name.to_string());
    Some(idx)
}

fn bin_to_reg_op(op: &str) -> Option<RegOp> {
    Some(match op {
        "+" => RegOp::Add,
        "-" => RegOp::Sub,
        "*" => RegOp::Mul,
        "/" => RegOp::Div,
        "%" => RegOp::Mod,
        "**" => RegOp::Pow,
        "<<" => RegOp::Shl,
        ">>" => RegOp::Shr,
        "<" => RegOp::Lt,
        "<=" => RegOp::Le,
        ">" => RegOp::Gt,
        ">=" => RegOp::Ge,
        "==" => RegOp::Eq,
        "!=" => RegOp::Ne,
        "&" => RegOp::BitAnd,
        "^" => RegOp::BitXor,
        "|" => RegOp::BitOr,
        _ => return None,
    })
}

fn compile_reg_expr(e: &E, vars: &mut Vec<String>, written: &mut u8, ops: &mut Vec<RegOp>) -> Option<()> {
    match e {
        E::Num(n) => ops.push(RegOp::Push(*n)),
        E::Var(name, None) => {
            let r = intern_reg(vars, name)?;
            ops.push(RegOp::Load(r));
        }
        E::Var(_, Some(_)) | E::SubSrc(_) => return None,
        E::Un(op, x) => {
            compile_reg_expr(x, vars, written, ops)?;
            match *op {
                "+" => {}
                "-" => ops.push(RegOp::Neg),
                "!" => ops.push(RegOp::Not),
                "~" => ops.push(RegOp::BitNot),
                _ => return None,
            }
        }
        E::Bin("&&", a, b, _) => {
            compile_reg_expr(a, vars, written, ops)?;
            let jz = ops.len();
            ops.push(RegOp::JumpIfZero(0));
            compile_reg_expr(b, vars, written, ops)?;
            ops.push(RegOp::Push(0));
            ops.push(RegOp::Ne);
            let jmp_end = ops.len();
            ops.push(RegOp::Jump(0));
            let false_pc = ops.len() as u32;
            ops.push(RegOp::Push(0));
            let end_pc = ops.len() as u32;
            ops[jz] = RegOp::JumpIfZero(false_pc);
            ops[jmp_end] = RegOp::Jump(end_pc);
        }
        E::Bin("||", a, b, _) => {
            compile_reg_expr(a, vars, written, ops)?;
            let jnz = ops.len();
            ops.push(RegOp::JumpIfNonZero(0));
            compile_reg_expr(b, vars, written, ops)?;
            ops.push(RegOp::Push(0));
            ops.push(RegOp::Ne);
            let jmp_end = ops.len();
            ops.push(RegOp::Jump(0));
            let true_pc = ops.len() as u32;
            ops.push(RegOp::Push(1));
            let end_pc = ops.len() as u32;
            ops[jnz] = RegOp::JumpIfNonZero(true_pc);
            ops[jmp_end] = RegOp::Jump(end_pc);
        }
        E::Bin(op, a, b, _) => {
            compile_reg_expr(a, vars, written, ops)?;
            compile_reg_expr(b, vars, written, ops)?;
            ops.push(bin_to_reg_op(op)?);
        }
        E::Assign(op, name, None, rhs, _) => {
            let r = intern_reg(vars, name)?;
            *written |= 1u8 << r;
            if *op == "=" {
                compile_reg_expr(rhs, vars, written, ops)?;
                ops.push(RegOp::Store(r));
            } else {
                ops.push(RegOp::Load(r));
                compile_reg_expr(rhs, vars, written, ops)?;
                ops.push(bin_to_reg_op(&op[..op.len() - 1])?);
                ops.push(RegOp::Store(r));
            }
        }
        E::Assign(_, _, Some(_), _, _) => return None,
        E::IncDec(pre, inc, name, None) => {
            let r = intern_reg(vars, name)?;
            *written |= 1u8 << r;
            ops.push(match (*pre, *inc) {
                (true, true) => RegOp::PreInc(r),
                (false, true) => RegOp::PostInc(r),
                (true, false) => RegOp::PreDec(r),
                (false, false) => RegOp::PostDec(r),
            });
        }
        E::IncDec(_, _, _, Some(_)) => return None,
        E::Tern(c, a, b) => {
            compile_reg_expr(c, vars, written, ops)?;
            let jz = ops.len();
            ops.push(RegOp::JumpIfZero(0));
            compile_reg_expr(a, vars, written, ops)?;
            let jmp_end = ops.len();
            ops.push(RegOp::Jump(0));
            let else_pc = ops.len() as u32;
            compile_reg_expr(b, vars, written, ops)?;
            let end_pc = ops.len() as u32;
            ops[jz] = RegOp::JumpIfZero(else_pc);
            ops[jmp_end] = RegOp::Jump(end_pc);
        }
        E::Comma(a, b) => {
            compile_reg_expr(a, vars, written, ops)?;
            ops.push(RegOp::Pop);
            compile_reg_expr(b, vars, written, ops)?;
        }
    }
    Some(())
}

pub fn try_compile_reg_loop(
    cond: &Compiled,
    step: Option<&Compiled>,
    body: Option<&Compiled>,
) -> Option<RegLoop> {
    let mut vars = Vec::new();
    let mut cond_written = 0u8;
    let mut iter_written = 0u8;
    let mut cond_ops = Vec::with_capacity(16);
    compile_reg_expr(&cond.0, &mut vars, &mut cond_written, &mut cond_ops)?;
    if cond_ops.len() > 128 {
        return None;
    }
    let step_ops = match step {
        None => None,
        Some(c) => {
            let mut ops = Vec::with_capacity(16);
            compile_reg_expr(&c.0, &mut vars, &mut iter_written, &mut ops)?;
            if ops.len() > 128 {
                return None;
            }
            Some(ops)
        }
    };
    let body_ops = match body {
        None => None,
        Some(c) => {
            let mut ops = Vec::with_capacity(16);
            compile_reg_expr(&c.0, &mut vars, &mut iter_written, &mut ops)?;
            if ops.len() > 128 {
                return None;
            }
            Some(ops)
        }
    };
    Some(RegLoop { vars, cond_written, iter_written, cond_ops, step_ops, body_ops })
}

#[inline(always)]
fn exec_reg_ops(ops: &[RegOp], regs: &mut [i64; 8], stack: &mut [i64; 32]) -> Option<i64> {
    let mut sp = 0usize;
    let mut pc = 0usize;
    let len = ops.len();
    while pc < len {
        match ops[pc] {
            RegOp::Push(n) => {
                if sp >= 32 { return None; }
                stack[sp] = n;
                sp += 1;
            }
            RegOp::Load(r) => {
                if sp >= 32 { return None; }
                stack[sp] = regs[r as usize];
                sp += 1;
            }
            RegOp::Store(r) => {
                regs[r as usize] = stack[sp - 1];
            }
            RegOp::PreInc(r) => {
                if sp >= 32 { return None; }
                let nv = regs[r as usize].wrapping_add(1);
                regs[r as usize] = nv;
                stack[sp] = nv;
                sp += 1;
            }
            RegOp::PostInc(r) => {
                if sp >= 32 { return None; }
                let ov = regs[r as usize];
                regs[r as usize] = ov.wrapping_add(1);
                stack[sp] = ov;
                sp += 1;
            }
            RegOp::PreDec(r) => {
                if sp >= 32 { return None; }
                let nv = regs[r as usize].wrapping_sub(1);
                regs[r as usize] = nv;
                stack[sp] = nv;
                sp += 1;
            }
            RegOp::PostDec(r) => {
                if sp >= 32 { return None; }
                let ov = regs[r as usize];
                regs[r as usize] = ov.wrapping_sub(1);
                stack[sp] = ov;
                sp += 1;
            }
            RegOp::Neg => stack[sp - 1] = stack[sp - 1].wrapping_neg(),
            RegOp::Not => stack[sp - 1] = i64::from(stack[sp - 1] == 0),
            RegOp::BitNot => stack[sp - 1] = !stack[sp - 1],
            RegOp::Add => { sp -= 1; stack[sp - 1] = stack[sp - 1].wrapping_add(stack[sp]); }
            RegOp::Sub => { sp -= 1; stack[sp - 1] = stack[sp - 1].wrapping_sub(stack[sp]); }
            RegOp::Mul => { sp -= 1; stack[sp - 1] = stack[sp - 1].wrapping_mul(stack[sp]); }
            RegOp::Div => {
                sp -= 1;
                let r = stack[sp];
                if r == 0 { return None; }
                stack[sp - 1] = stack[sp - 1].wrapping_div(r);
            }
            RegOp::Mod => {
                sp -= 1;
                let r = stack[sp];
                if r == 0 { return None; }
                stack[sp - 1] = stack[sp - 1].wrapping_rem(r);
            }
            RegOp::Pow => {
                sp -= 1;
                let r = stack[sp];
                if r < 0 { return None; }
                stack[sp - 1] = wrapping_pow_u64(stack[sp - 1], r as u64);
            }
            RegOp::Shl => { sp -= 1; stack[sp - 1] = stack[sp - 1].wrapping_shl(stack[sp] as u32); }
            RegOp::Shr => { sp -= 1; stack[sp - 1] = stack[sp - 1].wrapping_shr(stack[sp] as u32); }
            RegOp::Lt => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] < stack[sp]); }
            RegOp::Le => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] <= stack[sp]); }
            RegOp::Gt => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] > stack[sp]); }
            RegOp::Ge => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] >= stack[sp]); }
            RegOp::Eq => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] == stack[sp]); }
            RegOp::Ne => { sp -= 1; stack[sp - 1] = i64::from(stack[sp - 1] != stack[sp]); }
            RegOp::BitAnd => { sp -= 1; stack[sp - 1] &= stack[sp]; }
            RegOp::BitXor => { sp -= 1; stack[sp - 1] ^= stack[sp]; }
            RegOp::BitOr => { sp -= 1; stack[sp - 1] |= stack[sp]; }
            RegOp::Pop => sp -= 1,
            RegOp::Jump(target) => { pc = target as usize; continue; }
            RegOp::JumpIfZero(target) => {
                sp -= 1;
                if stack[sp] == 0 { pc = target as usize; continue; }
            }
            RegOp::JumpIfNonZero(target) => {
                sp -= 1;
                if stack[sp] != 0 { pc = target as usize; continue; }
            }
        }
        pc += 1;
    }
    Some(stack[sp - 1])
}

/// Run a compiled `RegLoop` over `regs`. Returns `Ok((exit_status, ran_any))` on normal termination,
/// or `Err((exit_status, ran_any))` with `regs` rolled back to the start of the failing iteration so
/// the caller can flush `regs` and let the standard evaluator raise the exact Bash diagnostic.
pub fn run_reg_loop(rl: &RegLoop, regs: &mut [i64; 8]) -> Result<(i32, bool), (i32, bool)> {
    let mut stack = [0i64; 32];
    let mut st = 0i32;
    let mut ran_any = false;
    loop {
        let iter_start_regs = *regs;
        let cv = match exec_reg_ops(&rl.cond_ops, regs, &mut stack) {
            Some(v) => v,
            None => {
                *regs = iter_start_regs;
                return Err((st, ran_any));
            }
        };
        if cv == 0 {
            return Ok((st, ran_any));
        }
        let bv = match rl.body_ops.as_deref() {
            None => 0,
            Some(ops) => match exec_reg_ops(ops, regs, &mut stack) {
                Some(v) => v,
                None => {
                    *regs = iter_start_regs;
                    return Err((st, ran_any));
                }
            },
        };
        ran_any = true;
        st = if bv != 0 { 0 } else { 1 };
        if let Some(ops) = rl.step_ops.as_deref() {
            if exec_reg_ops(ops, regs, &mut stack).is_none() {
                *regs = iter_start_regs;
                return Err((st, ran_any));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    struct M(HashMap<String, String>);
    impl ArithEnv for M {
        fn get_var(&mut self, n: &str, _i: Option<i64>) -> Result<Option<String>, String> {
            Ok(self.0.get(n).cloned())
        }
        fn set_var(&mut self, n: &str, _i: Option<i64>, v: i64) -> Result<(), String> {
            self.0.insert(n.into(), v.to_string());
            Ok(())
        }
    }
    #[test]
    fn arith() {
        let mut m = M(HashMap::new());
        assert_eq!(eval("1+2*3", &mut m).unwrap(), 7);
        assert_eq!(eval("(1+2)*3", &mut m).unwrap(), 9);
        assert_eq!(eval("2**10", &mut m).unwrap(), 1024);
        assert_eq!(eval("x=5, x+=2, x", &mut m).unwrap(), 7);
        assert_eq!(eval("x++ + ++x", &mut m).unwrap(), 16);
        assert_eq!(eval("0x1f + 010 + 2#101", &mut m).unwrap(), 31 + 8 + 5);
        assert_eq!(eval("1 ? 2 : 3", &mut m).unwrap(), 2);
        assert_eq!(eval("0 && (y=1)", &mut m).unwrap(), 0);
        assert!(m.0.get("y").is_none());
        assert_eq!(eval("-7 / 2", &mut m).unwrap(), -3);
        assert_eq!(eval("-7 % 2", &mut m).unwrap(), -1);
        assert!(eval("1/0", &mut m).is_err());
    }

    /// read-only evaluation: assignments, compound assignments, ++ and -- are refused and
    /// write nothing, also when reached through a variable's value
    struct Ro(HashMap<String, String>);
    impl ArithEnv for Ro {
        fn get_var(&mut self, n: &str, _i: Option<i64>) -> Result<Option<String>, String> {
            Ok(self.0.get(n).cloned())
        }
        fn set_var(&mut self, n: &str, _i: Option<i64>, v: i64) -> Result<(), String> {
            self.0.insert(n.into(), v.to_string());
            Ok(())
        }
        fn read_only(&self) -> bool {
            true
        }
    }
    #[test]
    fn read_only_refuses_assignment() {
        let mut m = Ro(HashMap::new());
        m.0.insert("n".into(), "3".into());
        m.0.insert("i".into(), "PATH=7".into());
        m.0.insert("j".into(), "k++".into());
        for src in ["PATH=0", "n+=1", "n-=1", "n*=2", "n<<=1", "n|=1", "n++", "++n", "n--", "--n", "i", "j", "1+(q=2)", "0 || (q=1)"] {
            let e = eval(src, &mut m).unwrap_err();
            assert!(e.contains(RO_MSG), "{}: {}", src, e);
        }
        assert_eq!(m.0.get("n").map(|s| s.as_str()), Some("3"));
        assert!(m.0.get("PATH").is_none() && m.0.get("q").is_none() && m.0.get("k").is_none());
        // reading still works, including through values
        m.0.insert("e".into(), "n*2".into());
        assert_eq!(eval("n+1", &mut m).unwrap(), 4);
        assert_eq!(eval("e+1", &mut m).unwrap(), 7);
        assert_eq!(eval("n==3 ? n<=3 : n>=3", &mut m).unwrap(), 1);
        assert_eq!(eval("0 && (q=1)", &mut m).unwrap(), 0);
    }
}
