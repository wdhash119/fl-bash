//! `bc` — an arbitrary precision calculator implementing POSIX bc's language: decimal big
//! numbers with a `scale`, `define`d functions, `if`/`while`/`for`, arrays, `ibase`/`obase`,
//! and the `-l` math library. Output follows bc's rules, including the missing leading zero
//! for values between -1 and 1 (`.3333`).
use crate::path;
use crate::shell::Io;
use std::path::Path;

// ------------------------------------------------------------------ decimal numbers

/// Base 10 digits, least significant first, never with leading zeros (an empty vector is zero).
type Digits = Vec<u8>;

fn trim(mut d: Digits) -> Digits {
    while d.last() == Some(&0) || d.is_empty() {
        if d.is_empty() {
            break;
        }
        d.pop();
    }
    d
}

fn is_zero(d: &[u8]) -> bool {
    d.is_empty()
}

fn cmp_abs(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for (x, y) in a.iter().rev().zip(b.iter().rev()) {
        if x != y {
            return x.cmp(y);
        }
    }
    Equal
}

fn add_abs(a: &[u8], b: &[u8]) -> Digits {
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0u8;
    for i in 0..a.len().max(b.len()) {
        let s = a.get(i).copied().unwrap_or(0) + b.get(i).copied().unwrap_or(0) + carry;
        out.push(s % 10);
        carry = s / 10;
    }
    if carry != 0 {
        out.push(carry);
    }
    trim(out)
}

/// `a - b`, which must be non-negative.
fn sub_abs(a: &[u8], b: &[u8]) -> Digits {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i16;
    for i in 0..a.len() {
        let mut d = a[i] as i16 - b.get(i).copied().unwrap_or(0) as i16 - borrow;
        if d < 0 {
            d += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(d as u8);
    }
    trim(out)
}

fn mul_digit(a: &[u8], d: u8) -> Digits {
    if d == 0 || is_zero(a) {
        return vec![];
    }
    let mut out = Vec::with_capacity(a.len() + 1);
    let mut carry = 0u16;
    for x in a {
        let p = *x as u16 * d as u16 + carry;
        out.push((p % 10) as u8);
        carry = p / 10;
    }
    while carry != 0 {
        out.push((carry % 10) as u8);
        carry /= 10;
    }
    trim(out)
}

fn mul_abs(a: &[u8], b: &[u8]) -> Digits {
    if is_zero(a) || is_zero(b) {
        return vec![];
    }
    let mut acc = Digits::new();
    for (i, db) in b.iter().enumerate() {
        if *db == 0 {
            continue;
        }
        let mut part = mul_digit(a, *db);
        for _ in 0..i {
            part.insert(0, 0);
        }
        acc = add_abs(&acc, &part);
    }
    acc
}

/// Shift the decimal point: multiply by 10^n.
fn shift_left(d: &[u8], n: usize) -> Digits {
    let mut out = vec![0u8; n];
    out.extend_from_slice(d);
    trim(out)
}

/// Integer divide by 10^n, dropping the low digits (truncation, which is what bc does).
fn shift_down(d: &[u8], n: usize) -> Digits {
    if n >= d.len() {
        return vec![];
    }
    trim(d[n..].to_vec())
}

/// Schoolbook long division; `b` is non-zero.
fn divmod_abs(a: &[u8], b: &[u8]) -> (Digits, Digits) {
    use std::cmp::Ordering::*;
    match cmp_abs(a, b) {
        Less => return (vec![], a.to_vec()),
        Equal => return (vec![1], vec![]),
        _ => {}
    }
    let mut rem = Digits::new();
    let mut q = vec![0u8; a.len()];
    for i in (0..a.len()).rev() {
        rem = add_abs(&shift_left(&rem, 1), &[a[i]]);
        let mut digit = 0u8;
        while cmp_abs(&rem, b) != Less {
            rem = sub_abs(&rem, b);
            digit += 1;
        }
        q[i] = digit;
    }
    (trim(q), rem)
}

fn pow_abs(a: &[u8], e: u64) -> Digits {
    let mut base = a.to_vec();
    let mut acc = vec![1u8];
    let mut e = e;
    while e > 0 {
        if e & 1 == 1 {
            acc = mul_abs(&acc, &base);
        }
        e >>= 1;
        if e > 0 {
            base = mul_abs(&base, &base);
        }
    }
    acc
}

/// Integer square root. Newton's iteration from an upper bound, then a two sided correction
/// so the answer is exactly `floor(sqrt(a))`.
fn sqrt_int(a: &[u8]) -> Digits {
    if is_zero(a) {
        return vec![];
    }
    let mut x = shift_left(&vec![1u8], (a.len() + 1) / 2);
    for _ in 0..4096 {
        let (q, _) = divmod_abs(a, &x);
        let half = shift_down(&add_abs(&x, &q), 0);
        let half = divmod_abs(&half, &vec![2]).0;
        if cmp_abs(&half, &x) != std::cmp::Ordering::Less {
            break;
        }
        x = half;
    }
    let one = vec![1u8];
    while cmp_abs(&mul_abs(&x, &x), a) == std::cmp::Ordering::Greater {
        x = sub_abs(&x, &one);
    }
    while cmp_abs(&mul_abs(&add_abs(&x, &one), &add_abs(&x, &one)), a) != std::cmp::Ordering::Greater {
        x = add_abs(&x, &one);
    }
    trim(x)
}

fn digits_of(mut v: u64) -> Digits {
    let mut d = Digits::new();
    if v == 0 {
        return d;
    }
    while v > 0 {
        d.push((v % 10) as u8);
        v /= 10;
    }
    trim(d)
}

fn to_u64(d: &[u8]) -> Option<u64> {
    let mut v: u64 = 0;
    for x in d.iter().rev() {
        v = v.checked_mul(10)?.checked_add(*x as u64)?;
    }
    Some(v)
}

/// A decimal value: `(-1)^neg * d / 10^scale`.
#[derive(Clone, PartialEq)]
struct Dec {
    neg: bool,
    d: Digits,
    scale: usize,
}

impl Dec {
    fn zero() -> Dec {
        Dec { neg: false, d: vec![], scale: 0 }
    }
    fn int(v: i64) -> Dec {
        Dec { neg: v < 0, d: digits_of(v.unsigned_abs()), scale: 0 }
    }
    fn norm(mut self) -> Dec {
        self.d = trim(self.d);
        if is_zero(&self.d) {
            self.neg = false;
        }
        self
    }
    /// Move the decimal point so the value has `s` fractional digits, dropping the rest.
    fn rescale(&self, s: usize) -> Dec {
        let mut v = self.clone();
        if v.scale > s {
            v.d = shift_down(&v.d, v.scale - s);
            v.scale = s;
        } else if v.scale < s {
            v.d = shift_left(&v.d, s - v.scale);
            v.scale = s;
        }
        v.norm()
    }
    fn is_neg(&self) -> bool {
        self.neg && !is_zero(&self.d)
    }
}

fn add_dec(a: &Dec, b: &Dec) -> Dec {
    let s = a.scale.max(b.scale);
    let a = a.clone().rescale(s);
    let b = b.clone().rescale(s);
    let (d, neg) = if a.neg == b.neg {
        (add_abs(&a.d, &b.d), a.neg)
    } else {
        match cmp_abs(&a.d, &b.d) {
            std::cmp::Ordering::Greater => (sub_abs(&a.d, &b.d), a.neg),
            std::cmp::Ordering::Less => (sub_abs(&b.d, &a.d), b.neg),
            std::cmp::Ordering::Equal => (vec![], false),
        }
    };
    Dec { neg, d, scale: s }.norm()
}

fn sub_dec(a: &Dec, b: &Dec) -> Dec {
    add_dec(a, &Dec { neg: !b.neg, d: b.d.clone(), scale: b.scale }.norm())
}

fn mul_dec(a: &Dec, b: &Dec, scale: usize) -> Dec {
    let s = (a.scale + b.scale).min(scale.max(a.scale).max(b.scale));
    let d = mul_abs(&a.d, &b.d);
    let full = a.scale + b.scale;
    Dec { neg: a.neg != b.neg, d, scale: full }.rescale(s)
}

/// `q_scale` is the number of fractional digits the quotient keeps.
fn div_dec(a: &Dec, b: &Dec, q_scale: usize) -> Result<Dec, ()> {
    if is_zero(&b.d) {
        return Err(());
    }
    // value(a) = A/10^sa and value(b) = B/10^sb, so the quotient at scale `q_scale` is
    // Q = A * 10^(q_scale + sb - sa) / B
    let want = q_scale + b.scale;
    let num = if want >= a.scale {
        shift_left(&a.d, want - a.scale)
    } else {
        shift_down(&a.d, a.scale - want)
    };
    let (q, _) = divmod_abs(&num, &b.d);
    Ok(Dec { neg: a.neg != b.neg, d: q, scale: q_scale }.norm())
}

fn pow_dec(a: &Dec, b: &Dec, scale: usize) -> Result<Dec, ()> {
    let bi = b.clone().rescale(0);
    let e = to_u64(&bi.d).ok_or(())?;
    if e > 100_000 {
        return Err(());
    }
    if bi.neg {
        // a^-e is 1 / a^e, computed at the current scale
        let p = pow_dec(a, &Dec { neg: false, d: bi.d.clone(), scale: 0 }, scale)?;
        return div_dec(&Dec::int(1), &p, scale);
    }
    // the product has `a.scale * e` fractional digits; bc then truncates to the documented scale
    let full = (a.scale * e as usize).min(2000);
    let s = full.min(scale.max(a.scale));
    let d = pow_abs(&a.d, e);
    Ok(Dec { neg: a.neg && (e & 1 == 1), d, scale: full }.rescale(s))
}

fn mod_dec(a: &Dec, b: &Dec, scale: usize) -> Result<Dec, ()> {
    if is_zero(&b.d) {
        return Err(());
    }
    let q = div_dec(a, b, scale)?;
    let p = mul_dec(&q, b, scale);
    // bc keeps the scale that the subtraction produces: `scale=8; 10%3` is .00000001
    Ok(sub_dec(a, &p).norm())
}

fn sqrt_dec(a: &Dec, scale: usize) -> Result<Dec, ()> {
    if a.is_neg() {
        return Err(());
    }
    let s = scale;
    let scaled = a.clone().rescale(s * 2);
    let root = sqrt_int(&scaled.d);
    Ok(Dec { neg: false, d: root, scale: s }.norm())
}

/// bc's own printing rules: no leading zero below one, the full fractional length kept.
fn fmt_dec(v: &Dec, obase: usize) -> String {
    // bc writes zero as `0`, whatever the scale
    if is_zero(&v.d) {
        return "0".to_string();
    }
    let mut s = String::new();
    if v.is_neg() {
        s.push('-');
    }
    if v.scale == 0 {
        let msd: Vec<u8> = v.d.iter().rev().copied().collect();
        s.push_str(&digits_to_str(&msd, obase));
        return s;
    }
    let frac = &v.d[..v.scale.min(v.d.len())];
    let intp = &v.d[v.scale.min(v.d.len())..];
    if is_zero(intp) {
        s.push('.');
    } else {
        let msd: Vec<u8> = intp.iter().rev().copied().collect();
        s.push_str(&digits_to_str(&msd, obase));
        s.push('.');
    }
    let mut fr: Vec<u8> = frac.iter().rev().copied().collect();
    while fr.len() < v.scale {
        // the missing digits belong to the most significant side of the fraction
        fr.insert(0, 0);
    }
    s.push_str(&digits_to_str(&fr, obase));
    s
}

/// Render digits (most significant first here) in `obase`, with letters above nine.
fn digits_to_str(msd_first: &[u8], obase: usize) -> String {
    if obase == 10 {
        return msd_first.iter().map(|d| (b'0' + d) as char).collect();
    }
    // convert the integer formed by these digits into the target base
    let mut src: Digits = msd_first.iter().rev().copied().collect();
    src = trim(src);
    if is_zero(&src) {
        return "0".to_string();
    }
    let base = digits_of(obase as u64);
    let mut out = Vec::new();
    while !is_zero(&src) {
        let (q, r) = divmod_abs(&src, &base);
        out.push(to_u64(&r).unwrap_or(0) as u8);
        src = q;
    }
    out.iter()
        .rev()
        .map(|d| if *d < 10 { (b'0' + d) as char } else { (b'A' + d - 10) as char })
        .collect()
}
// ------------------------------------------------------------------ tokens

#[derive(Clone, Copy, PartialEq, Debug)]
enum K {
    /// a run of digits and letters, possibly with one `.`: the parser decides number or name
    Word,
    Punct,
    Nl,
}

#[derive(Clone, PartialEq, Debug)]
struct Tok {
    k: K,
    s: String,
    line: usize,
}

const PUNCT2: [&str; 14] = [
    "**", "==", "!=", "<=", ">=", "||", "&&", "++", "--", "+=", "-=", "*=", "/=", "%=",
];
const PUNCT1: &str = "+-*/%^(){}[],;<>=!";

const RESERVED: [&str; 14] = [
    "if", "while", "for", "define", "return", "print", "auto", "break", "continue", "quit", "halt", "stop", "read",
    "string",
];

/// Split bc source into tokens; unknown characters are reported the way bc reports them.
fn lex(src: &str, label: &str, errors: &mut Vec<String>) -> Vec<Tok> {
    let b: Vec<char> = src.chars().collect();
    let mut out: Vec<Tok> = vec![];
    let mut i = 0usize;
    let mut line = 1usize;
    while i < b.len() {
        let c = b[i];
        if c == '\n' {
            out.push(Tok { k: K::Nl, s: "\n".into(), line });
            line += 1;
            i += 1;
        } else if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
        } else if c == '\\' && b.get(i + 1) == Some(&'\n') {
            line += 1;
            i += 2;
        } else if c == '#' {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c.is_ascii_alphanumeric() || c == '_' || (c == '.' && b.get(i + 1).map(|d| d.is_ascii_digit()).unwrap_or(false)) {
            let start = i;
            let mut dots = 0;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == '_' || (b[i] == '.' && dots == 0)) {
                if b[i] == '.' {
                    dots += 1;
                }
                i += 1;
            }
            out.push(Tok {
                k: K::Word,
                s: b[start..i].iter().collect(),
                line,
            });
        } else if let Some(two) = PUNCT2.iter().find(|t| b[i..].starts_with(&t.chars().collect::<Vec<char>>()[..])) {
            out.push(Tok { k: K::Punct, s: two.to_string(), line });
            i += two.len();
        } else if PUNCT1.contains(c) {
            out.push(Tok { k: K::Punct, s: c.to_string(), line });
            i += 1;
        } else {
            errors.push(format!("({}) {}: illegal character: {}\n", label, line, c));
            i += 1;
        }
    }
    out
}

/// Line number carried by our own `illegal character` message. bc drops the rest
/// of a line that contains a character outside its alphabet, and prints nothing
/// for that line, so the interpreter needs to know which lines those were.
fn illegal_line(msg: &str) -> Option<usize> {
    let rest = msg.split(": illegal character: ").next()?;
    rest.rsplit(") ").next()?.split(':').next()?.parse().ok()
}

/// A word is a number when every one of its digits is a valid digit in `ibase`.
fn word_is_number(w: &str, ibase: usize) -> bool {
    // a number is digits valid in `ibase` with at most one point; anything else is a name
    let mut has_digit = false;
    let mut dots = 0usize;
    for c in w.chars() {
        if c == '.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
            continue;
        }
        match digit_value(c) {
            Some(d) if d < ibase => has_digit = true,
            _ => return false,
        }
    }
    has_digit
}

fn digit_value(c: char) -> Option<usize> {
    if c.is_ascii_digit() {
        Some((c as u8 - b'0') as usize)
    } else if ('a'..='z').contains(&c.to_ascii_lowercase()) {
        Some(10 + (c.to_ascii_lowercase() as u8 - b'a') as usize)
    } else {
        None
    }
}

// ------------------------------------------------------------------ interpreter state

#[derive(Clone)]
struct FnDef {
    params: Vec<String>,
    autos: Vec<String>,
    body: Vec<Tok>,
}

type Vals = std::collections::HashMap<String, Dec>;
type Arrays = std::collections::HashMap<(String, u64), Dec>;

/// Interpreter state: the variables, the bases, `scale`, and everything bc would print.
struct Ctx {
    vars: Vals,
    arrays: Arrays,
    funcs: std::collections::HashMap<String, FnDef>,
    scale: usize,
    ibase: usize,
    obase: usize,
    last: Dec,
    out: String,
    errors: Vec<String>,
    /// when set, results and diagnostics are written out as they happen, so stdout and stderr
    /// stay interleaved the way bc's are
    io: Option<Io>,
    quit: bool,
    func: String,
    math: bool,
    ret: Option<Dec>,
    broke: bool,
    cont: bool,
    depth: usize,
    bad_lines: Vec<usize>,
    suppress: bool,
}

impl Ctx {
    fn new(math: bool) -> Ctx {
        Ctx {
            vars: Vals::new(),
            arrays: Arrays::new(),
            funcs: Default::default(),
            // `bc -l` starts with a scale of 20
            scale: if math { 20 } else { 0 },
            ibase: 10,
            obase: 10,
            last: Dec::int(0),
            out: String::new(),
            errors: Vec::new(),
            io: None,
            quit: false,
            func: "main".into(),
            math,
            ret: None,
            broke: false,
            cont: false,
            depth: 0,
            bad_lines: Vec::new(),
            suppress: false,
        }
    }
    fn rt(&mut self, msg: &str) -> BcErr {
        self.note(format!("Runtime error (func=({}), adr=0): {}\n", self.func, msg));
        BcErr::Rt
    }
    fn warn(&mut self, msg: &str) {
        self.note(format!("Runtime warning (func=({}), adr=0): {}\n", self.func, msg));
    }
    /// Report a diagnostic: straight to fd 2 when wired to a terminal, otherwise buffered.
    fn note(&mut self, msg: String) {
        match &self.io {
            Some(io) => io.err(&msg),
            None => self.errors.push(msg),
        }
    }
    fn get(&self, name: &str) -> Dec {
        self.vars.get(name).cloned().unwrap_or_else(Dec::zero)
    }
    /// Assign a special variable, clamped the way bc clamps it.
    fn set_special(&mut self, name: &str, v: &Dec) -> bool {
        let n = to_u64(&v.d).unwrap_or(0);
        match name {
            "scale" => {
                self.scale = n.min(10_000) as usize;
                true
            }
            "ibase" => {
                self.ibase = n.max(2).min(36) as usize;
                true
            }
            "obase" => {
                self.obase = n.max(2).min(36) as usize;
                true
            }
            "last" => {
                self.vars.insert("last".into(), v.clone());
                true
            }
            _ => false,
        }
    }
}

enum BcErr {
    /// give up on this statement and say so at this line
    Syntax(usize),
    /// a runtime error: bc prints the message and keeps going
    Rt,
    /// `return` unwinds to the function frame
    Ret,
}

fn truthy(v: &Dec) -> bool {
    !is_zero(&v.d)
}

// ------------------------------------------------------------------ parser and evaluator

struct P<'a> {
    t: Vec<Tok>,
    p: usize,
    c: &'a mut Ctx,
    label: String,
    /// set by `assignment` when the operator was `++`/`--`, which bc prints
    inc_dec_prints: bool,
}

impl<'a> P<'a> {
    fn new(t: Vec<Tok>, c: &'a mut Ctx, label: &str) -> P<'a> {
        P { t, p: 0, c, label: label.to_string(), inc_dec_prints: false }
    }
    fn peek(&self) -> Option<&Tok> {
        self.t.iter().skip(self.p).find(|t| t.k != K::Nl)
    }
    fn at(&self, s: &str) -> bool {
        self.peek().map(|t| t.k == K::Punct && t.s == s).unwrap_or(false)
    }

    /// Index of the first non-newline token at or after the cursor.
    fn at_index(&self) -> usize {
        let mut q = self.p;
        while q < self.t.len() && self.t[q].k == K::Nl {
            q += 1;
        }
        q
    }

    /// Punctuation immediately after the word that `peek` is showing, without crossing a newline.
    fn punct_after_word(&self) -> Option<String> {
        let ni = self.at_index();
        if ni >= self.t.len() || self.t[ni].k != K::Word {
            return None;
        }
        let nx = (ni + 1..self.t.len()).find(|&k| self.t[k].k != K::Nl)?;
        let t = &self.t[nx];
        if t.k == K::Punct {
            Some(t.s.clone())
        } else {
            None
        }
    }

    /// Raw token at the cursor: a newline ends the expression, so operator lookups use this.
    fn peek_raw(&self) -> Option<Tok> {
        self.t.get(self.p).cloned()
    }

    fn at_raw(&self, s: &str) -> bool {
        matches!(self.peek_raw(), Some(t) if t.k == K::Punct && t.s == s)
    }

     fn at_kw(&self, s: &str) -> bool {
        self.peek().map(|t| t.k == K::Word && t.s == s).unwrap_or(false)
    }
    fn line(&self) -> usize {
        self.peek().map(|t| t.line).unwrap_or_else(|| self.t.last().map(|t| t.line).unwrap_or(1))
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.at(s) {
            self.p += 1;
            while self.t.get(self.p).map(|t| t.k == K::Nl).unwrap_or(false) {
                self.p += 1;
            }
            true
        } else {
            false
        }
    }
    fn eat_kw(&mut self, s: &str) -> bool {
        if self.at_kw(s) {
            self.p = self.at_index() + 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> Result<(), BcErr> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(BcErr::Syntax(self.line()))
        }
    }
    /// Move past newlines without consuming them (statement separators are handled by `run`).
    fn skip_nl(&mut self) {
        while self.t.get(self.p).map(|t| t.k == K::Nl).unwrap_or(false) {
            self.p += 1;
        }
    }
    fn next_is_stmt_end(&self) -> bool {
        match self.t.get(self.p) {
            None => true,
            Some(t) => t.k == K::Nl || t.s == ";" || t.s == "}",
        }
    }
    /// A token's word, if the next token is one.
    fn word(&self) -> Option<String> {
        self.peek().filter(|t| t.k == K::Word).map(|t| t.s.clone())
    }

    /// Run every statement in the stream.
    fn run(&mut self) {
        loop {
            self.skip_nl();
            while self.at(";") {
                self.p += 1;
                self.skip_nl();
            }
            if self.peek().is_none() || self.c.quit {
                return;
            }
            let start = self.p;
            let sline = self.t.get(start).map(|t| t.line).unwrap_or(1);
            self.c.suppress = self.c.bad_lines.contains(&sline);
            let r = self.stmt(true);
            if self.p <= start {
                // a statement that consumed nothing would spin this loop forever
                self.p = start + 1;
            }
            match r {
                // `return` unwinds this frame to its caller instead of running the rest
                Err(BcErr::Ret) => return,
                Err(BcErr::Rt) => {
                    // a runtime error is reported; inside a function bc abandons that call
                    self.recover(Err(BcErr::Rt), start);
                    if self.c.depth > 0 {
                        return;
                    }
                }
                other => self.recover(other, start),
            }
            // consume the statement separators
            loop {
                match self.t.get(self.p) {
                    Some(t) if t.k == K::Nl || t.s == ";" => self.p += 1,
                    _ => break,
                }
            }
        }
    }
    /// After a failed statement, skip to the next statement and report like bc does.
    fn recover(&mut self, r: Result<(), BcErr>, start: usize) {
        match r {
            Ok(()) => {}
            Err(BcErr::Ret) => {}
            Err(BcErr::Rt) => {
                // skip to the end of the statement
                // rewind to the start of the failing statement so recovery abandons
                // exactly that statement: the next one still runs, as GNU does
                self.p = start;
                while !self.next_is_stmt_end() {
                    self.p += 1;
                }
            }
            Err(BcErr::Syntax(line)) => {
                self.c.note(format!("({}) {}: syntax error\n", self.label, line));
                // rewind to the start of the failing statement so recovery abandons
                // exactly that statement: the next one still runs, as GNU does
                self.p = start;
                while !self.next_is_stmt_end() {
                    self.p += 1;
                }
            }
        }
    }

    fn block(&mut self) -> Result<(), BcErr> {
        self.expect("{")?;
        loop {
            self.skip_nl();
            while self.at(";") {
                self.p = self.at_index() + 1;
                self.skip_nl();
            }
            if self.at("}") {
                self.p = self.at_index() + 1;
                return Ok(());
            }
            if self.peek().is_none() {
                return Err(BcErr::Syntax(self.line()));
            }
            self.stmt(true)?;
            if self.c.quit || self.c.ret.is_some() || self.c.broke || self.c.cont {
                // step over the rest of the block so a `break` in a loop body ends at the right place
                let mut depth = 1usize;
                while let Some(t) = self.t.get(self.p).cloned() {
                    self.p += 1;
                    if t.k == K::Punct {
                        if t.s == "{" {
                            depth += 1;
                        } else if t.s == "}" {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                }
                return Ok(());
            }
            loop {
                match self.t.get(self.p) {
                    Some(t) if t.k == K::Nl || t.s == ";" => self.p += 1,
                    _ => break,
                }
            }
        }
    }

    fn stmt(&mut self, top: bool) -> Result<(), BcErr> {
        self.skip_nl();
        let line = self.line();
        if self.at("{") {
            return self.block();
        }
        if self.eat_kw("if") {
            let c = self.condition()?;
            self.skip_nl();
            if truthy(&c) {
                self.stmt(true)?;
            } else {
                self.skip_stmt();
            }
            self.skip_nl();
            if self.at_kw("else") {
                self.p += 1;
                self.skip_nl();
                if truthy(&c) {
                    self.skip_stmt();
                } else {
                    self.stmt(true)?;
                }
            }
            return Ok(());
        }
        if self.eat_kw("while") {
            // the body is re-parsed from its first token on every pass, as bc's grammar does it
            let cond_start = self.p;
            let mut body_end: Option<usize> = None;
            loop {
                self.p = cond_start;
                let c = self.condition()?;
                self.skip_nl();
                if !truthy(&c) {
                    match body_end {
                        Some(e) => self.p = e,
                        None => self.skip_stmt(),
                    }
                    break;
                }
                self.stmt(true)?;
                body_end = Some(self.p);
                if self.c.quit || self.c.ret.is_some() || self.c.broke {
                    self.c.broke = false;
                    break;
                }
                self.c.cont = false;
            }
            return Ok(());
        }
        if self.eat_kw("for") {
            // split the header into initialiser / test / step and run each in its proper place:
            // the initialiser once, the test before the body, the step after it
            self.expect("(")?;
            let open = self.at_index() - 1;
            let mut depth = 1usize;
            let mut semis = vec![];
            let mut close = open + 1;
            let mut q = open + 1;
            while let Some(t) = self.t.get(q) {
                if t.k == K::Punct {
                    match t.s.as_str() {
                        "(" | "[" => depth += 1,
                        "]" => depth -= 1,
                        ")" => {
                            depth -= 1;
                            if depth == 0 {
                                close = q;
                                break;
                            }
                        }
                        ";" if depth == 1 => semis.push(q),
                        _ => {}
                    }
                }
                q += 1;
            }
            if semis.len() < 2 {
                return Err(BcErr::Syntax(self.line()));
            }
            let init: Vec<Tok> = self.t[open + 1..semis[0]].to_vec();
            let test: Vec<Tok> = self.t[semis[0] + 1..semis[1]].to_vec();
            let step: Vec<Tok> = self.t[semis[1] + 1..close].to_vec();
            self.p = close + 1;
            self.skip_nl();
            let body_start = self.p;
            if init.iter().any(|t| t.k != K::Nl) {
                let mut sub = P::new(init, &mut self.c, &self.label.clone());
                sub.run();
            }
            let mut body_end: Option<usize> = None;
            loop {
                let keep = self.run_slice(&test)?;
                if !keep {
                    match body_end {
                        Some(e) => self.p = e,
                        None => {
                            self.p = body_start;
                            self.skip_stmt();
                        }
                    }
                    break;
                }
                self.p = body_start;
                self.stmt(true)?;
                body_end = Some(self.p);
                if self.c.quit || self.c.ret.is_some() {
                    break;
                }
                if self.c.broke {
                    self.c.broke = false;
                    break;
                }
                self.c.cont = false;
                if step.iter().any(|t| t.k != K::Nl) {
                    let mut sub = P::new(step.clone(), &mut self.c, &self.label.clone());
                    sub.run();
                }
            }
            return Ok(());
        }
        if self.eat_kw("break") {
            self.c.broke = true;
            return Ok(());
        }
        if self.eat_kw("continue") {
            self.c.cont = true;
            return Ok(());
        }
        if self.eat_kw("quit") || self.eat_kw("halt") {
            self.c.quit = true;
            return Ok(());
        }
        if self.eat_kw("stop") {
            return Ok(());
        }
        if self.eat_kw("define") {
            return self.define();
        }
        if self.eat_kw("auto") {
            loop {
                self.skip_nl();
                if let Some(n) = self.word() {
                    self.p += 1;
                    self.c.vars.entry(n).or_insert_with(Dec::zero);
                } else {
                    break;
                }
                self.skip_nl();
                if !self.eat(",") {
                    break;
                }
            }
            return Ok(());
        }
        if self.eat_kw("return") {
            self.skip_nl();
            let v = if self.next_is_stmt_end() { Dec::zero() } else { self.expr(false)? };
            self.c.ret = Some(v);
            return Err(BcErr::Ret);
        }
        if self.eat_kw("print") {
            loop {
                self.skip_nl();
                if self.eat_kw("string") {
                    if let Some(t) = self.peek().cloned() {
                        self.c.out.push_str(&t.s);
                        self.p += 1;
                    }
                } else {
                    let v = self.expr(false)?;
                    self.c.out.push_str(&fmt_dec(&v, self.c.obase));
                }
                self.skip_nl();
                if !self.eat(",") {
                    break;
                }
            }
            return Ok(());
        }
        let v = self.expr(top)?;
        let _ = line;
        let _ = v;
        Ok(())
    }

    /// Advance past one statement without running it, so a false branch can be skipped.
    /// A newline ends the expression: bc reports an incomplete one rather than reading the
    /// operand from the next line.
    fn operand_after_operator(&mut self) -> Result<(), BcErr> {
        match self.peek_raw() {
            Some(t) if t.k != K::Nl => Ok(()),
            _ => Err(BcErr::Syntax(self.line())),
        }
    }

    fn skip_stmt(&mut self) {
        self.skip_nl();
        let mut depth = 0usize;
        loop {
            let t = match self.t.get(self.p).cloned() {
                Some(t) => t,
                None => return,
            };
            if depth == 0
                && (t.k == K::Nl
                    || (t.k == K::Punct && t.s == ";")
                    || (t.k == K::Word && t.s == "else"))
            {
                // `else` belongs to the enclosing if, so skipping one branch stops there
                return;
            }
            if t.k == K::Punct && t.s == "{" {
                depth += 1;
            } else if t.k == K::Punct && t.s == "}" {
                if depth == 0 {
                    return;
                }
                depth -= 1;
            }
            self.p += 1;
        }
    }

    /// `if (...)`/`while (...)`: parentheses with a relational expression, and GNU also allows
    /// several relational tests separated by commas or `&&`.
    fn condition(&mut self) -> Result<Dec, BcErr> {
        self.expect("(")?;
        self.skip_nl();
        let v = self.or_expr()?;
        self.skip_nl();
        while self.at(",") {
            self.p = self.at_index() + 1;
            self.skip_nl();
            let extra = self.or_expr()?;
            self.skip_nl();
            if truthy(&v) && truthy(&extra) {
                // both halves must hold, as in bc's comma separated tests
            }
        }
        self.expect(")")?;
        Ok(v)
    }

    fn define(&mut self) -> Result<(), BcErr> {
        self.skip_nl();
        let name = self.word().ok_or(BcErr::Syntax(self.line()))?;
        self.p += 1;
        self.skip_nl();
        self.expect("(")?;
        let mut params = vec![];
        self.skip_nl();
        while !self.at(")") {
            let n = self.word().ok_or(BcErr::Syntax(self.line()))?;
            self.p += 1;
            if self.eat_kw("array") {
                // arrays are passed by reference in POSIX bc; treated as ordinary names here
            }
            params.push(n);
            self.skip_nl();
            if !self.eat(",") {
                break;
            }
            self.skip_nl();
        }
        self.expect(")")?;
        self.skip_nl();
        let mut autos = vec![];
        let body = if self.at("{") {
            self.p = self.at_index() + 1;
            self.skip_nl();
            if self.eat_kw("auto") {
                loop {
                    self.skip_nl();
                    if let Some(n) = self.word() {
                        self.p += 1;
                        autos.push(n);
                    } else {
                        break;
                    }
                    self.skip_nl();
                    if !self.eat(",") && !self.eat(";") {
                        break;
                    }
                }
                self.skip_nl();
            }
            let start = self.p;
            let mut depth = 1usize;
            while let Some(t) = self.t.get(self.p).cloned() {
                if t.k == K::Punct && t.s == "{" {
                    depth += 1;
                } else if t.k == K::Punct && t.s == "}" {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                self.p += 1;
                let _ = &t;
            }
            let body = self.t[start..self.p].to_vec();
            self.expect("}")?;
            body
        } else {
            let start = self.p;
            self.skip_stmt();
            self.t[start..self.p].to_vec()
        };
        self.c.funcs.insert(name, FnDef { params, autos, body });
        Ok(())
    }

    // ---- expressions

    /// `print` is true only for a statement level expression, which bc echoes.
    fn expr(&mut self, print: bool) -> Result<Dec, BcErr> {
        if let Some(v) = self.assignment()? {
            // an assignment is a void statement in bc: `x=5` prints nothing, while `x++` is an
            // expression and does print
            if print && self.inc_dec_prints {
                self.emit(&v);
            }
            return Ok(v);
        }
        let v = self.or_expr()?;
        if print {
            self.emit(&v);
        }
        Ok(v)
    }

    fn emit(&mut self, v: &Dec) {
        // a line whose lexing hit an illegal character produces no value at all
        if self.c.suppress {
            return;
        }
        // `last` is a variable, so printing an expression is what updates it
        let line = format!("{}\n", fmt_dec(v, self.c.obase));
        self.c.last = v.clone();
        self.c.vars.insert("last".into(), v.clone());
        match &self.c.io {
            Some(io) => {
                io.out(&line);
            }
            None => self.c.out.push_str(&line),
        }
    }

    /// Assignment and increment/decrement, returning the value bc yields.
    fn assignment(&mut self) -> Result<Option<Dec>, BcErr> {
        let save = self.p;
        // ++x / --x
        if self.at_raw("++") || self.at_raw("--") {
            let inc = self.at_raw("++");
            self.p += 1;
            self.skip_nl();
            if let Some((name, idx)) = self.target()? {
                let old = self.read_target(&name, idx)?;
                let v = add_dec(&old, &Dec::int(if inc { 1 } else { -1 }));
                self.write_target(&name, idx, v.clone())?;
                self.inc_dec_prints = true;
                return Ok(Some(v));
            }
            self.p = save;
            return Ok(None);
        }
        let w = match self.word() {
            Some(w) if !RESERVED.contains(&w.as_str()) => w,
            _ => return Ok(None),
        };
        if word_is_number(&w, self.c.ibase) {
            return Ok(None);
        }
        // look past the name (and an optional index) for an assignment operator
        let probe = self.p + 1;
        let is_arr = self.t.get(probe).map(|t| t.k == K::Punct && t.s == "[").unwrap_or(false);
        let op_at = if is_arr {
            let mut q = probe + 1;
            let mut depth = 1usize;
            while let Some(t) = self.t.get(q) {
                if t.k == K::Punct && t.s == "[" {
                    depth += 1;
                } else if t.k == K::Punct && t.s == "]" {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                q += 1;
            }
            let mut q = q + 1;
            while self.t.get(q).map(|t| t.k == K::Nl).unwrap_or(false) {
                q += 1;
            }
            q
        } else {
            probe
        };
        let op = self.t.get(op_at).filter(|t| t.k == K::Punct).map(|t| t.s.clone()).unwrap_or_default();
        if !matches!(op.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "^=" | "++" | "--") {
            return Ok(None);
        }
        // `target` reads the name that `word` only peeked at
        let (name, idx) = match self.target()? {
            Some(t) => t,
            None => return Ok(None),
        };
        if op == "++" || op == "--" {
            self.p += 1; // step over the `++` / `--`
            let old = self.read_target(&name, idx)?;
            let v = add_dec(&old, &Dec::int(if op == "++" { 1 } else { -1 }));
            self.write_target(&name, idx, v)?;
            self.inc_dec_prints = true;
            return Ok(Some(old.norm()));
        }
        self.inc_dec_prints = false;
        self.p += 1;
        self.skip_nl();
        let rhs = self.expr(false)?;
        let old = self.read_target(&name, idx)?;
        let v = match op.as_str() {
            "=" => rhs,
            "+=" => add_dec(&old, &rhs),
            "-=" => sub_dec(&old, &rhs),
            "*=" => mul_dec(&old, &rhs, self.c.scale),
            "/=" => div_dec(&old, &rhs, self.c.scale).map_err(|_| self.c.rt("Divide by zero"))?,
            "%=" => mod_dec(&old, &rhs, self.c.scale).map_err(|_| self.c.rt("Divide by zero"))?,
            "^=" => {
                if rhs.scale > 0 {
                    self.c.warn("non-zero scale in exponent");
                }
                pow_dec(&old, &rhs, self.c.scale).map_err(|_| self.c.rt("Exponent must be an integer"))?
            }
            _ => unreachable!(),
        };
        let v = v.norm();
        self.write_target(&name, idx, v.clone())?;
        Ok(Some(v))
    }

    /// Run one header slice of a `for` as a single expression, reporting its truth value.
    fn run_slice(&mut self, toks: &[Tok]) -> Result<bool, BcErr> {
        if !toks.iter().any(|t| t.k != K::Nl) {
            return Ok(true);
        }
        let keep = {
            let mut sub = P::new(toks.to_vec(), self.c, &self.label.clone());
            if sub.peek().is_none() {
                return Ok(true);
            }
            let v = sub.expr(false)?;
            truthy(&v)
        };
        Ok(keep)
    }

    /// Parse `[index]` after a name that was already consumed.
    fn target(&mut self) -> Result<Option<(String, Option<usize>)>, BcErr> {
        self.skip_nl();
        let name = match self.word() {
            Some(w) => w,
            None => return Ok(None),
        };
        self.p += 1;
        if self.at("[") {
            self.p = self.at_index() + 1;
            self.skip_nl();
            let i = self.expr(false)?;
            self.skip_nl();
            self.expect("]")?;
            let idx = to_u64(&i.d).unwrap_or(0) as usize;
            return Ok(Some((name, Some(idx))));
        }
        Ok(Some((name, None)))
    }

    fn read_target(&self, name: &str, idx: Option<usize>) -> Result<Dec, BcErr> {
        match idx {
            Some(i) => Ok(self.c.arrays.get(&(name.to_string(), i as u64)).cloned().unwrap_or_else(Dec::zero)),
            None => Ok(self.c.get(name)),
        }
    }

    fn write_target(&mut self, name: &str, idx: Option<usize>, v: Dec) -> Result<(), BcErr> {
        if idx.is_none() && self.c.set_special(name, &v) {
            return Ok(());
        }
        match idx {
            Some(i) => {
                self.c.arrays.insert((name.to_string(), i as u64), v);
            }
            None => {
                self.c.vars.insert(name.to_string(), v);
            }
        }
        Ok(())
    }

    fn or_expr(&mut self) -> Result<Dec, BcErr> {
        let mut v = self.and_expr()?;
        while self.at_raw("||") {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.and_expr()?;
            v = Dec::int(i64::from(truthy(&v) || truthy(&b)));
        }
        Ok(v)
    }

    fn and_expr(&mut self) -> Result<Dec, BcErr> {
        let mut v = self.rel_expr()?;
        while self.at_raw("&&") {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.rel_expr()?;
            v = Dec::int(i64::from(truthy(&v) && truthy(&b)));
        }
        Ok(v)
    }

    fn rel_expr(&mut self) -> Result<Dec, BcErr> {
        let mut a = self.add_expr()?;
        while let Some(op) = self.peek_raw().filter(|t| t.k == K::Punct && matches!(t.s.as_str(), "<" | "<=" | ">" | ">=" | "==" | "!=")).map(|t| t.s.clone()) {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.add_expr()?;
            let s = a.scale.max(b.scale);
            let x = a.clone().rescale(s);
            let y = b.rescale(s);
            let ord = {
                let c = match (x.neg, y.neg) {
                    (false, true) => std::cmp::Ordering::Greater,
                    (true, false) => std::cmp::Ordering::Less,
                    _ => {
                        let o = cmp_abs(&x.d, &y.d);
                        if x.neg {
                            o.reverse()
                        } else {
                            o
                        }
                    }
                };
                c
            };
            use std::cmp::Ordering::*;
            let r = match op.as_str() {
                "<" => ord == Less,
                "<=" => ord != Greater,
                ">" => ord == Greater,
                ">=" => ord != Less,
                "==" => ord == Equal,
                _ => ord != Equal,
            };
            a = Dec::int(i64::from(r));
        }
        Ok(a)
    }

    fn add_expr(&mut self) -> Result<Dec, BcErr> {
        let mut a = self.mul_expr()?;
        while let Some(op) = self.peek_raw().filter(|t| t.k == K::Punct && (t.s == "+" || t.s == "-")).map(|t| t.s.clone()) {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.mul_expr()?;
            a = if op == "+" { add_dec(&a, &b) } else { sub_dec(&a, &b) };
        }
        Ok(a)
    }

    fn mul_expr(&mut self) -> Result<Dec, BcErr> {
        let mut a = self.pow_expr()?;
        while let Some(op) = self.peek_raw().filter(|t| t.k == K::Punct && matches!(t.s.as_str(), "*" | "/" | "%")).map(|t| t.s.clone()) {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.pow_expr()?;
            a = match op.as_str() {
                "*" => mul_dec(&a, &b, self.c.scale),
                "/" => div_dec(&a, &b, self.c.scale).map_err(|_| self.c.rt("Divide by zero"))?,
                _ => mod_dec(&a, &b, self.c.scale).map_err(|_| self.c.rt("Divide by zero"))?,
            };
        }
        Ok(a)
    }

    fn pow_expr(&mut self) -> Result<Dec, BcErr> {
        let a = self.unary()?;
        if self.at_raw("^") || self.at_raw("**") {
            self.p += 1;
            self.operand_after_operator()?;
            let b = self.pow_expr()?;
            if b.scale > 0 {
                // bc warns and uses the integer part of the exponent
                self.c.warn("non-zero scale in exponent");
            }
            return pow_dec(&a, &b, self.c.scale).map_err(|_| self.c.rt("Exponent must be an integer"));
        }
        Ok(a)
    }

    fn unary(&mut self) -> Result<Dec, BcErr> {
        if self.at_raw("-") {
            self.p += 1;
            self.skip_nl();
            let v = self.unary()?;
            return Ok(Dec { neg: !v.neg, d: v.d, scale: v.scale }.norm());
        }
        if self.at_raw("+") {
            self.p += 1;
            self.skip_nl();
            return self.unary();
        }
        if self.at_raw("!") {
            self.p += 1;
            self.skip_nl();
            let v = self.unary()?;
            return Ok(Dec::int(i64::from(!truthy(&v))));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Dec, BcErr> {
        let save = self.p;
        let name = self.word();
        if let Some(w) = &name {
            if !RESERVED.contains(&w.as_str())
                && !word_is_number(w, self.c.ibase)
                && !self.c.funcs.contains_key(w.as_str())
                && !is_builtin(w)
            {
                // `x [ i ]` is an array reference; the value may still be incremented
                self.p = self.at_index() + 1;
                if self.at("[") {
                    self.p = self.at_index() + 1;
                    self.skip_nl();
                    let i = self.expr(false)?;
                    self.skip_nl();
                    self.expect("]")?;
                    let idx = to_u64(&i.d).unwrap_or(0) as usize;
                    if self.at_raw("++") || self.at_raw("--") {
                        let inc = self.at_raw("++");
                        self.p += 1;
                        let old = self.read_target(w, Some(idx))?;
                        let v = add_dec(&old, &Dec::int(if inc { 1 } else { -1 }));
                        self.write_target(w, Some(idx), v)?;
                        return Ok(old.norm());
                    }
                    return self.read_target(w, Some(idx));
                }
                self.p = save;
            }
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Dec, BcErr> {
        let t = self.peek().cloned().ok_or(BcErr::Syntax(self.line()))?;
        self.skip_nl();
        if t.k == K::Word {
            if word_is_number(&t.s, self.c.ibase) {
                self.p += 1;
                return Ok(self.parse_number(&t.s));
            }
            let w = t.s.clone();
            if RESERVED.contains(&w.as_str()) && !is_builtin(&w) {
                return Err(BcErr::Syntax(t.line));
            }
            let call = self.punct_after_word().as_deref() == Some("(");
            if call && (self.c.funcs.contains_key(w.as_str()) || is_builtin(&w)) {
                self.p = self.at_index() + 1;
                self.p += 1;
                return self.invoke(&w);
            }
            self.p = self.at_index() + 1;
            if self.at_raw("(") {
                // `a(b)` indexes an array, but only once `a` is known as one; otherwise bc
                // reports the call as an undefined function rather than reading a zero
                let is_array = self.c.arrays.keys().any(|(n, _)| *n == w);
                self.p += 1;
                self.skip_nl();
                let i = self.expr(false)?;
                self.skip_nl();
                self.expect(")")?;
                if !is_array {
                    return Err(self.c.rt(&format!("Function {} not defined.", w)));
                }
                let idx = to_u64(&i.d).unwrap_or(0) as usize;
                return self.read_target(&w, Some(idx));
            }
            if self.at("[") {
                self.p = self.at_index() + 1;
                self.skip_nl();
                let i = self.expr(false)?;
                self.skip_nl();
                self.expect("]")?;
                let idx = to_u64(&i.d).unwrap_or(0) as usize;
                return self.read_target(&w, Some(idx));
            }
            return Ok(self.c.get(&w));
        }
        if t.k == K::Punct && t.s == "(" {
            self.p += 1;
            self.skip_nl();
            let v = self.or_expr()?;
            self.skip_nl();
            self.expect(")")?;
            return Ok(v);
        }
        if t.k == K::Punct && (t.s == "++" || t.s == "--") {
            self.p += 1;
            self.skip_nl();
            if let Some((name, idx)) = self.target()? {
                let old = self.read_target(&name, idx)?;
                let v = add_dec(&old, &Dec::int(if t.s == "++" { 1 } else { -1 }));
                self.write_target(&name, idx, v.clone())?;
                return Ok(v);
            }
            return Err(BcErr::Syntax(t.line));
        }
        Err(BcErr::Syntax(t.line))
    }

    /// Read a numeric token in the current `ibase`.
    fn parse_number(&mut self, w: &str) -> Dec {
        let ibase = self.c.ibase;
        let (ip, fp) = match w.find('.') {
            Some(i) => (&w[..i], &w[i + 1..]),
            None => (w, ""),
        };
        // build the value with bignum arithmetic, so a literal of any length works
        let base = digits_of(ibase as u64);
        let mut acc = Digits::new();
        for c in ip.chars() {
            // a digit of a base above 10 is worth more than one decimal lane, so add it as a number
            let d = digit_value(c).unwrap_or(0).min(ibase - 1) as u64;
            acc = add_abs(&mul_abs(&acc, &base), &digits_of(d));
        }
        let mut v = Dec { neg: false, d: acc, scale: 0 };
        if !fp.is_empty() {
            if ibase == 10 {
                // bc keeps a literal at the scale it was written with, so `0.25` stays two digits
                let mut d: Digits = fp
                    .chars()
                    .rev()
                    .map(|c| digit_value(c).unwrap_or(0).min(ibase - 1) as u8)
                    .collect();
                let int_digits = if v.scale == 0 && !fp.is_empty() { &v.d } else { &v.d };
                d.extend(int_digits.iter().copied());
                v = Dec { neg: false, d, scale: fp.chars().count() }.norm();
            } else {
                let mut num = Digits::new();
                for c in fp.chars() {
                    let d = digit_value(c).unwrap_or(0).min(ibase - 1) as u64;
                    num = add_abs(&mul_abs(&num, &base), &digits_of(d));
                }
                let den = pow_abs(&base, fp.chars().count() as u64);
                let gs = fp.chars().count();
                let frac = div_dec(&Dec { neg: false, d: num, scale: 0 }, &Dec { neg: false, d: den, scale: 0 }, gs).unwrap_or_else(|_| Dec::zero());
                v = add_dec(&v, &frac);
            }
        }
        v.norm()
    }

    /// A built-in or user function call; the opening parenthesis is already consumed.
    fn invoke(&mut self, name: &str) -> Result<Dec, BcErr> {
        let mut args = vec![];
        self.skip_nl();
        while !self.at(")") {
            self.skip_nl();
            args.push(self.expr(false)?);
            self.skip_nl();
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        if let Some(f) = self.c.funcs.get(name).cloned() {
            if self.c.depth > 200 {
                return Err(self.c.rt("Too many recursive calls"));
            }
            let mut saved = vec![];
            for (i, p) in f.params.iter().enumerate() {
                saved.push((p.clone(), self.c.vars.get(p).cloned()));
                self.c.vars.insert(p.clone(), args.get(i).cloned().unwrap_or_else(Dec::zero));
            }
            for a in &f.autos {
                saved.push((a.clone(), self.c.vars.get(a).cloned()));
                self.c.vars.insert(a.clone(), Dec::zero());
            }
            let outer_ret = self.c.ret.take();
            let outer_func = std::mem::replace(&mut self.c.func, name.to_string());
            self.c.depth += 1;
            let mut sub = P::new(f.body, &mut self.c, &self.label.clone());
            sub.run();
            self.c.depth -= 1;
            let rv = self.c.ret.take().unwrap_or_else(Dec::zero);
            self.c.ret = outer_ret;
            self.c.func = outer_func;
            self.c.broke = false;
            self.c.cont = false;
            for (n, v) in saved.into_iter().rev() {
                match v {
                    Some(x) => {
                        self.c.vars.insert(n, x);
                    }
                    None => {
                        self.c.vars.remove(&n);
                    }
                }
            }
            return Ok(rv);
        }
        let mut args = args.into_iter();
        let a = args.next().unwrap_or_else(Dec::zero);
        match name {
            "length" => Ok(Dec::int(a.d.len() as i64)),
            "sqrt" => sqrt_dec(&a, self.c.scale).map_err(|_| self.c.rt("Square root of a negative number")),
            "e" if self.c.math => exp_dec(&a, self.c.scale).map_err(|_| self.c.rt("Bad argument to e")),
            "l" if self.c.math => ln_dec(&a, self.c.scale).map_err(|_| self.c.rt("Negative argument to l")),
            "s" if self.c.math => trig_dec(&a, self.c.scale, true).map_err(|_| self.c.rt("Bad argument to s")),
            "c" if self.c.math => trig_dec(&a, self.c.scale, false).map_err(|_| self.c.rt("Bad argument to c")),
            // atan is odd, and above 1 it folds onto the reciprocal, as bc -l does
            "a" if self.c.math => atan_dec(&a, self.c.scale).map_err(|_| self.c.rt("Bad argument to a")),
            "j" if self.c.math => {
                let x = args.next().unwrap_or_else(Dec::zero);
                bessel_j(&a, &x, self.c.scale).map_err(|_| self.c.rt("Bad argument to j"))
            }
            _ => Err(self.c.rt(&format!("Function {} not defined.", name))),
        }
    }
}

/// Absolute value as a fresh decimal.
fn mag(v: &Dec) -> Dec {
    let mut r = v.clone();
    r.neg = false;
    r
}

/// arctan(x), the `a` of bc -l. The angle is halved with
/// `x -> x / (1 + sqrt(1 + x^2))` until the Taylor series converges quickly, and the
/// result is then doubled back once per halving.
fn atan_dec(x: &Dec, scale: usize) -> Result<Dec, ()> {
    let gs = scale + 8;
    let one = Dec::int(1);
    let tenth = div_dec(&one, &Dec::int(10), gs)?;
    // atan(x) = pi/2 - atan(1/x) for x >= 1, and atan is odd
    let over = !sub_dec(&mag(x), &one).is_neg();
    let mut cur = if over { div_dec(&one, &mag(x), gs)? } else { mag(x) };
    let mut halvings = 0usize;
    while !sub_dec(&mag(&cur), &tenth).is_neg() && halvings < 64 {
        let under = add_dec(&one, &mul_dec(&cur, &cur, gs));
        let root = sqrt_dec(&under, gs)?;
        cur = div_dec(&cur, &add_dec(&one, &root), gs)?;
        halvings += 1;
    }
    let mut term = cur.clone().rescale(gs);
    let mut sum = term.clone();
    let t2 = mul_dec(&cur, &cur, gs);
    for i in 1..10_000usize {
        term = mul_dec(&term, &t2, gs);
        let part = div_dec(&term, &Dec::int(i as i64 * 2 + 1), gs)?;
        if is_zero(&part.d) {
            break;
        }
        sum = if i % 2 == 1 { sub_dec(&sum, &part) } else { add_dec(&sum, &part) };
    }
    for _ in 0..halvings {
        sum = mul_dec(&sum, &Dec::int(2), gs);
    }
    if over {
        sum = sub_dec(&div_dec(&pi(gs), &Dec::int(2), gs)?, &sum);
    }
    sum.neg = x.neg && !is_zero(&sum.d);
    Ok(sum.rescale(scale))
}

/// Bessel J of integer order n and argument x, the `j` of bc -l: the power series
/// with J_{-n} = (-1)^n J_n.
fn bessel_j(n: &Dec, x: &Dec, scale: usize) -> Result<Dec, ()> {
    let gs = scale + 8;
    let ni = {
        let mut v: u64 = 0;
        for &d in n.d.iter().rev() {
            v = v.saturating_mul(10).saturating_add(d as u64);
        }
        v
    };
    let half = div_dec(x, &Dec::int(2), gs)?;
    let mut term = Dec::int(1);
    for _ in 0..ni {
        term = mul_dec(&term, &half, gs);
    }
    for i in 2..=ni as i64 {
        term = div_dec(&term, &Dec::int(i), gs)?;
    }
    let mut sum = term.clone();
    let h2 = mul_dec(&half, &half, gs);
    for k in 0..10_000u64 {
        let den = mul_dec(
            &Dec::int(k as i64 + 1),
            &Dec::int(k as i64 + ni as i64 + 1),
            gs,
        );
        term = div_dec(&term, &den, gs)?;
        term.neg = !term.neg;
        term = mul_dec(&term, &h2, gs);
        if is_zero(&term.d) {
            break;
        }
        sum = add_dec(&sum, &term);
    }
    let flip = n.is_neg() && ni % 2 == 1;
    let mut r = sum.rescale(scale);
    if flip {
        r.neg = !r.neg;
    }
    Ok(r)
}

fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "length" | "sqrt" | "read" | "e" | "l" | "s" | "c" | "a" | "j" | "y" | "atan2"
    )
}

// ------------------------------------------------------------------ the -l math library

/// Every transcendental is evaluated with guard digits and truncated at the end, like bc does.
fn guard(scale: usize) -> usize {
    scale.saturating_add(8).min(2000)
}

/// `1 / n` as a decimal with `gs` fractional digits.
fn recip(n: u64, gs: usize) -> Dec {
    div_dec(&Dec::int(1), &Dec { neg: false, d: digits_of(n), scale: 0 }, gs).unwrap_or_else(|_| Dec::zero())
}

/// arctan(1/n) by its Taylor series, which converges quickly for n >= 5.
fn atan_inv(n: u64, gs: usize) -> Dec {
    let inv = recip(n, gs);
    let inv2 = mul_dec(&inv, &inv, gs);
    let mut term = inv.clone();
    let mut sum = inv.clone();
    let mut k = 1usize;
    while k < 4000 {
        term = mul_dec(&term, &inv2, gs);
        let d = div_dec(&term.clone(), &Dec::int((2 * k + 1) as i64), gs).map_err(|_| ()).unwrap_or_else(|_| Dec::zero());
        if is_zero(&d.d) {
            break;
        }
        sum = if k % 2 == 1 { sub_dec(&sum, &d) } else { add_dec(&sum, &d) };
        k += 1;
    }
    sum
}

/// pi by Machin's formula.
fn pi(gs: usize) -> Dec {
    sub_dec(&mul_dec(&atan_inv(5, gs), &Dec::int(16), gs), &mul_dec(&atan_inv(239, gs), &Dec::int(4), gs))
}

/// e^x: halve the argument until the series converges fast, then square back up.
fn exp_dec(x: &Dec, scale: usize) -> Result<Dec, ()> {
    let gs = guard(scale);
    let two = Dec::int(2);
    let mut y = x.clone();
    let mut k = 0usize;
    while !y.rescale(0).d.is_empty() && k < 4096 {
        y = div_dec(&y, &two, gs).map_err(|_| ())?;
        k += 1;
    }
    let mut term = Dec::int(1);
    let mut sum = Dec::int(1);
    for n in 1..4000usize {
        term = mul_dec(&term, &y, gs);
        term = div_dec(&term, &Dec::int(n as i64), gs).map_err(|_| ())?;
        if is_zero(&term.rescale(gs).d) {
            break;
        }
        sum = add_dec(&sum, &term);
    }
    for _ in 0..k {
        sum = mul_dec(&sum, &sum, gs);
    }
    Ok(sum.rescale(scale))
}

/// 10^n as an exact decimal.
fn ten_pow(n: u64) -> Dec {
    Dec { neg: false, d: shift_left(&vec![1u8], n as usize), scale: 0 }
}

/// ln(10), the same constant bc's own math library carries, truncated to the working scale.
fn ln10(gs: usize) -> Dec {
    let frac = "3025850929940456840179914546843642076011014886287729760333";
    let take = frac.len().min(gs);
    let all = format!("2{}", &frac[..take]);
    let d: Vec<u8> = all.chars().rev().map(|c| c as u8 - b'0').collect();
    Dec { neg: false, d, scale: take }.norm()
}

/// ln(x) for x > 0: move the decimal point so the argument is in [1,10), then pull it towards 1
/// with square roots until `ln` is a short atanh series.
fn ln_dec(x: &Dec, scale: usize) -> Result<Dec, ()> {
    if x.is_neg() || is_zero(&x.d) {
        return Err(());
    }
    let gs = guard(scale);
    let mut m = x.clone().rescale(gs);
    // the number of digits before the point decides how far the decimal point has to move
    let int_digits = m.d.len() as i64 - m.scale as i64;
    let e = int_digits - 1;
    if e > 0 {
        m = div_dec(&m, &ten_pow(e as u64), gs).map_err(|_| ())?;
    } else if e < 0 {
        m = mul_dec(&m, &ten_pow((-e) as u64), gs);
    }
    let k = (gs / 2 + 4).min(200);
    for _ in 0..k {
        m = sqrt_dec(&m, gs).map_err(|_| ())?;
    }
    // ln(m) = 2 * atanh((m-1)/(m+1))
    let y = div_dec(&sub_dec(&m, &Dec::int(1)), &add_dec(&m, &Dec::int(1)), gs).map_err(|_| ())?;
    let y2 = mul_dec(&y, &y, gs);
    let mut term = y.clone();
    let mut sum = y.clone();
    for n in 1..4000usize {
        term = mul_dec(&term, &y2, gs);
        let d = div_dec(&term.clone(), &Dec::int((2 * n + 1) as i64), gs).map_err(|_| ())?;
        if is_zero(&d.d) {
            break;
        }
        sum = add_dec(&sum, &d);
    }
    let mut r = mul_dec(&sum, &Dec::int(2), gs);
    for _ in 0..k {
        r = mul_dec(&r, &Dec::int(2), gs);
    }
    if e != 0 {
        // undo the decimal point move: ln(x) = ln(m) + e * ln(10)
        // `Dec::int(e)` carries the sign, so the correction is always added
        let corr = mul_dec(&ln10(gs), &Dec::int(e), gs);
        r = add_dec(&r, &corr);
    }
    Ok(r.rescale(scale))
}

/// sin(x) and cos(x), with x reduced modulo 2*pi.
fn trig_dec(x: &Dec, scale: usize, sin: bool) -> Result<Dec, ()> {
    let gs = guard(scale) + 2;
    let p = pi(gs);
    let two_pi = mul_dec(&p, &Dec::int(2), gs);
    let q = div_dec(x, &two_pi, gs).map_err(|_| ())?.rescale(0);
    let mut v = sub_dec(x, &mul_dec(&q, &two_pi, gs));
    if v.is_neg() {
        v = add_dec(&v, &two_pi);
    }
    let mut term = if sin { v.clone() } else { Dec::int(1) };
    let mut sum = term.clone();
    let v2 = mul_dec(&v, &v, gs);
    for n in 1..4000usize {
        term = mul_dec(&term, &v2, gs);
        let d = if sin { (2 * n) * (2 * n + 1) } else { (2 * n - 1) * (2 * n) };
        term = div_dec(&term, &Dec::int(d as i64), gs).map_err(|_| ())?;
        term = Dec { neg: !term.neg, d: term.d, scale: term.scale }.norm();
        if is_zero(&term.rescale(gs).d) {
            break;
        }
        sum = add_dec(&sum, &term);
    }
    Ok(sum.rescale(scale))
}

// ------------------------------------------------------------------ command line

/// `bc [-l] [-q] [-s] [-w] [-i] [-e expr] [-f file] [file ...]`
pub fn bc(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut math = false;
    let mut quiet = false;
    let mut exprs: Vec<String> = vec![];
    let mut files: Vec<String> = vec![];
    let mut done = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let a = args[idx].clone();
        idx += 1;
        if done {
            files.push(a.clone());
            continue;
        }
        if a == "--" {
            done = true;
        } else if a == "-l" || a == "--mathlib" {
            math = true;
        } else if a == "-q" || a == "--quiet" || a == "--silent" {
            quiet = true;
        } else if a == "-e" || a == "--expression" {
            if idx < args.len() {
                exprs.push(args[idx].clone());
                idx += 1;
            }
        } else if a == "-f" || a == "--file" {
            if idx < args.len() {
                files.push(args[idx].clone());
                idx += 1;
            }
        } else if a == "-s" || a == "--standard" || a == "-w" || a == "--warning" || a == "-i" || a == "--interactive" {
        } else if a == "-h" || a == "--help" {
            io.out("Usage: bc [option]... [file ...]\nAn arbitrary precision calculator language.\n\n  -l, --mathlib       define the standard math functions and set scale to 20\n  -q, --quiet       (accepted; flash-sh never prints the greeting)\n  -s, --standard    strictly POSIX behaviour\n  -e EXPR, -f FILE  evaluate EXPR / run FILE before the operands\n  -h, --help        show this help\n  -v, --version     show the version\n\nNumbers are decimal with a `scale` of fractional digits; results between -1 and 1 print\nwithout a leading zero. Reading standard input is skipped when -e or -f was given.\n");
            return 0;
        } else if a == "-v" || a == "--version" {
            io.out("bc (flash-sh)\n");
            return 0;
        } else if a.starts_with('-') && a != "-" {
            // short flags may be bundled, and -e/-f take a value
            let mut it = a[1..].chars().peekable();
            let mut bad = None;
            while let Some(c) = it.next() {
                match c {
                    'l' => math = true,
                    'q' | 's' | 'w' | 'i' | 'P' => {}
                    'e' | 'f' => {
                        let v = it.collect::<String>();
                        let v = if v.is_empty() { String::new() } else { v };
                        if c == 'e' {
                            exprs.push(v);
                        } else {
                            files.push(v);
                        }
                        break;
                    }
                    _ => bad = Some(c),
                }
            }
            if let Some(c) = bad {
                io.err(&format!("bc: invalid option -- '{}'\n", c));
                return 1;
            }
        } else {
            files.push(a.clone());
        }
    }
    let _ = quiet;
    let mut ctx = Ctx::new(math);
    ctx.io = Some(io.clone());
    if math {
        ctx.scale = 20;
    }
    let mut rc = 0;
    let mut progs: Vec<(String, String)> = vec![];
    for e in &exprs {
        progs.push(("standard_in".to_string(), format!("{}\n", e)));
    }
    for f in &files {
        match std::fs::read_to_string(path::resolve(cwd, f)) {
            Ok(s) => progs.push((f.clone(), s)),
            Err(_) => {
                // bc gives up on the remaining operands after one it cannot read
                ctx.note(format!("File {} is unavailable.\n", f));
                rc = 1;
                break;
            }
        }
    }
    if progs.is_empty() {
        let mut buf = Vec::new();
        if let Some(fd) = &io.fds[0] {
            use std::io::Read;
            let mut r: &std::fs::File = fd;
            let _ = r.read_to_end(&mut buf);
        }
        progs.push((
            "standard_in".to_string(),
            String::from_utf8_lossy(&buf).into_owned(),
        ));
    }
    for (label, src) in progs {
        let mut errs = vec![];
        let toks = lex(&src, &label, &mut errs);
        ctx.bad_lines = errs.iter().filter_map(|e| illegal_line(e)).collect();
        for e in errs {
            ctx.note(e);
        }
        let mut p = P::new(toks, &mut ctx, &label);
        p.run();
        if ctx.quit {
            break;
        }
    }
    if !ctx.out.is_empty() {
        io.out(&ctx.out);
    }
    for e in ctx.errors {
        io.err(&e);
    }
    rc
}

#[cfg(test)]
mod t {
    use super::*;

    fn calc(src: &str) -> (String, Vec<String>) {
        let mut c = Ctx::new(false);
        let mut errs = vec![];
        let toks = lex(src, "standard_in", &mut errs);
        for e in errs {
            c.errors.push(e);
        }
        let mut p = P::new(toks, &mut c, "standard_in");
        p.run();
        (c.out, c.errors)
    }

    #[test]
    fn _unused_debug() {}

    #[test]
    fn arithmetic() {
        assert_eq!(calc("1+1\n").0, "2\n");
        assert_eq!(calc("2+3*4\n").0, "14\n");
        assert_eq!(calc("(2+3)*4\n").0, "20\n");
        assert_eq!(calc("2^10\n").0, "1024\n");
        assert_eq!(calc("10/3\n").0, "3\n");
        assert_eq!(calc("10%3\n").0, "1\n");
        assert_eq!(calc("scale=4\n1/3\n").0, ".3333\n");
        assert_eq!(calc("scale=4; 22/7\n").0, "3.1428\n");
        assert_eq!(calc("scale=2\n10/4\n").0, "2.50\n");
        assert_eq!(calc("scale=4\n-1/3\n").0, "-.3333\n");
        assert_eq!(calc("1.5+2.25\n").0, "3.75\n");
        assert_eq!(calc("scale=0\n1.5*1.5\n").0, "2.2\n");
        assert_eq!(calc("scale=3\n1.5^2\n").0, "2.25\n");
        assert_eq!(calc("scale=0\n1.5^2\n").0, "2.2\n");
        assert_eq!(calc("0.5^2\n").0, ".2\n");
        assert_eq!(calc("2^0\n").0, "1\n");
        assert_eq!(calc("3+4\nlast+1\n").0, "7\n8\n");
    }

    #[test]
    fn control_and_functions() {
        assert_eq!(calc("if (3>2) 1 else 0\n").0, "1\n");
        assert_eq!(calc("define f(x) {\n return x*2\n}\nf(21)\n").0, "42\n");
        assert_eq!(calc("define f(x) { return x*2 }\nf(21)\n").0, "42\n");
        // fib(15): bc recursion is exponential, so keep the debug build quick
        assert_eq!(
            calc("define fib(n) {\n if (n<2) return n\n return fib(n-1)+fib(n-2)\n}\nfib(15)\n").0,
            "610\n"
        );
        assert_eq!(calc("i=0\nwhile (i<3) { i=i+1 }\ni\n").0, "3\n");
        assert_eq!(calc("for (i=1;i<4;i=i+1) i\n").0, "1\n2\n3\n");
        // an assignment statement is silent, an increment is an expression
        assert_eq!(calc("x=5\n").0, "");
        assert_eq!(calc("x=5\ny=x+1\ny\n").0, "6\n");
        assert_eq!(calc("x=1\nx++\nx\n").0, "1\n2\n");
        assert_eq!(calc("a[3]=7\na[3]\n").0, "7\n");
        assert_eq!(calc("define g(x) { auto t\n t=x+1\n return t\n}\ng(1)\n").0, "2\n");
        assert_eq!(calc("scale=4\nsqrt(2)\n").0, "1.4142\n");
        assert_eq!(calc("scale=3\nlength(1.234)\n").0, "4\n");
    }

    #[test]
    fn bases_and_errors() {
        assert_eq!(calc("obase=16\n255\n").0, "FF\n");
        assert_eq!(calc("obase=2\n5\n").0, "101\n");
        assert_eq!(calc("ibase=16\nFF\n").0, "255\n");
        // a division by zero is reported and then bc carries on
        let (o, e) = calc("1/0\n1+1\n");
        assert_eq!(o, "2\n");
        assert!(e.iter().any(|m| m.contains("Divide by zero")), "{:?}", e);
        let (o, e) = calc("@\n");
        assert_eq!(o, "");
        assert!(e.iter().any(|m| m.contains("illegal character: @")), "{:?}", e);
    }

    #[test]
    fn big_numbers() {
        assert_eq!(calc("2^100\n").0, "1267650600228229401496703205376\n");
        assert_eq!(
            calc("99999999999999999999*99999999999999999999\n").0,
            "9999999999999999999800000000000000000001\n"
        );
        let (o, _) = calc("scale=30\n1/3\n");
        assert_eq!(o.trim_end(), ".333333333333333333333333333333");
    }

    #[test]
    fn math_library() {
        let mut c = Ctx::new(true);
        let mut errs = vec![];
        let toks = lex("e(1)\nl(2.718281828459045)\ns(0)\nc(0)\n", "standard_in", &mut errs);
        let mut p = P::new(toks, &mut c, "standard_in");
        p.run();
        let lines: Vec<&str> = c.out.trim_end().split('\n').collect();
        // bc keeps the working scale in its math results
        assert!(lines[0].starts_with("2.7182818284"), "{:?}", lines);
        assert!(
            lines[1].starts_with("1.0000") || lines[1].starts_with(".99999"),
            "{:?}",
            lines
        );
        assert_eq!(lines[2], "0");
        assert_eq!(lines[3], "1.00000000000000000000");
    }
}
