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

fn val_of(s: Option<String>, name: &str, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, String> {
    match s {
        None => {
            if env.nounset() {
                Err(format!("{}: unbound variable", name))
            } else {
                Ok(0)
            }
        }
        Some(s) => {
            let t = s.trim();
            let digits = t.strip_prefix('-').unwrap_or(t);
            let octal_like = digits.len() > 1 && digits.starts_with('0');
            if t.is_empty() {
                Ok(0)
            } else if let (false, Ok(n)) = (octal_like, t.parse::<i64>()) {
                Ok(n)
            } else {
                eval_depth(&s, env, depth + 1)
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
enum EvE {
    At(&'static str, u32),
    Plain(String),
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
            out.push(T::Bad("syntax error: invalid arithmetic operator", c.len() as u32));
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
        if m == "syntax error: invalid arithmetic operator" {
            XErr { msg: "syntax error: operand expected", at: self.lasttp() as usize, end: None }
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
            let b = self.assign()?;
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
                    _ => self.err("syntax error: operand expected"),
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
                _ => self.err("syntax error: operand expected"),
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
            return p.err("syntax error in expression");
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
pub fn eval_compiled(e: &Compiled, src: &str, env: &mut dyn ArithEnv) -> Result<i64, String> {
    match ev(&e.0, env, 0) {
        Ok(v) => Ok(v),
        Err(EvE::At(m, at)) => Err(fmt_err(src, m, at as usize)),
        Err(EvE::Plain(s)) => Err(s),
    }
}

pub fn eval(src: &str, env: &mut dyn ArithEnv) -> Result<i64, String> {
    eval_depth(src, env, 0)
}

fn eval_depth(src: &str, env: &mut dyn ArithEnv, depth: usize) -> Result<i64, String> {
    if depth > 1024 {
        return Err(fmt_err(src, "expression recursion level exceeded", 0));
    }
    let Some(e) = compile(src)? else {
        return Ok(0);
    };
    match ev(&e.0, env, depth) {
        Ok(v) => Ok(v),
        Err(EvE::At(m, at)) => Err(fmt_err(src, m, at as usize)),
        Err(EvE::Plain(s)) => Err(s),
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
            let v = env.get_key(n, &k)?;
            val_of(v, n, env, d)?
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
        E::SubSrc(t) => eval_depth(t, env, d + 1)?,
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
            l.wrapping_pow(r.min(u32::MAX as i64) as u32)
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
        _ => return Err("syntax error: invalid arithmetic operator"),
    })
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
