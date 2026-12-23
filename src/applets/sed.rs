//! Self-written GNU/POSIX-compatible `sed` applet (replaces `vendor/sed` + `fancy-regex`).
//! Operates directly on raw byte slices (`Vec<u8>`) via `regex::bytes::Regex` so non-UTF-8
//! encodings (such as GBK on Windows) pass through untouched without U+FFFD corruption.
//! Includes a compact zero-dependency backtracking matcher for patterns containing `\1..\9`.
use crate::applets::grep::{bre_to_ere, ere_to_rust};
use crate::path;
use crate::shell::Io;
use regex::bytes::{CaptureLocations, Regex as BytesRegex, RegexBuilder};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

// ===================================================================== regex engine

#[derive(Clone)]
struct FastRegex {
    utf8: BytesRegex,
    raw_pat: String,
    icase: bool,
    multiline: bool,
    bytes_re: OnceLock<Option<BytesRegex>>,
}

impl FastRegex {
    fn new(rust_pat: String, icase: bool, multiline: bool) -> Result<Self, String> {
        let utf8 = RegexBuilder::new(&rust_pat)
            .case_insensitive(icase)
            .multi_line(multiline)
            .dot_matches_new_line(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { utf8, raw_pat: rust_pat, icase, multiline, bytes_re: OnceLock::new() })
    }

    #[inline]
    fn pick(&self, hay: &[u8]) -> &BytesRegex {
        if hay.is_ascii() || std::str::from_utf8(hay).is_ok() {
            &self.utf8
        } else {
            self.bytes_re
                .get_or_init(|| {
                    RegexBuilder::new(&self.raw_pat)
                        .case_insensitive(self.icase)
                        .multi_line(self.multiline)
                        .dot_matches_new_line(true)
                        .unicode(false)
                        .build()
                        .ok()
                })
                .as_ref()
                .unwrap_or(&self.utf8)
        }
    }
}

#[derive(Clone)]
enum SedRegex {
    Fast(Arc<FastRegex>),
    Backref(Arc<BackrefRegex>),
    UnicodeCls(Arc<FastRegex>, Arc<BackrefRegex>),
}

impl SedRegex {
    fn captures_len(&self) -> usize {
        match self {
            SedRegex::Fast(f) | SedRegex::UnicodeCls(f, _) => f.utf8.captures_len(),
            SedRegex::Backref(b) => b.num_groups + 1,
        }
    }

    fn is_match(&self, hay: &[u8]) -> Result<bool, String> {
        match self {
            SedRegex::Fast(f) => Ok(f.pick(hay).is_match(hay)),
            SedRegex::Backref(b) => Ok(b.find_at(hay, 0)?.is_some()),
            SedRegex::UnicodeCls(f, b) => {
                if !hay.is_ascii() && std::str::from_utf8(hay).is_ok() {
                    Ok(b.find_at(hay, 0)?.is_some())
                } else {
                    Ok(f.pick(hay).is_match(hay))
                }
            }
        }
    }

    fn find_captures_at(&self, hay: &[u8], start: usize) -> Result<Option<Vec<Option<(usize, usize)>>>, String> {
        match self {
            SedRegex::Fast(f) => Self::fast_caps(f, hay, start),
            SedRegex::Backref(b) => b.find_at(hay, start),
            SedRegex::UnicodeCls(f, b) => {
                if !hay.is_ascii() && std::str::from_utf8(hay).is_ok() {
                    b.find_at(hay, start)
                } else {
                    Self::fast_caps(f, hay, start)
                }
            }
        }
    }

    fn fast_caps(f: &FastRegex, hay: &[u8], start: usize) -> Result<Option<Vec<Option<(usize, usize)>>>, String> {
        let re = f.pick(hay);
        let mut locs = re.capture_locations();
        if re.captures_read_at(&mut locs, hay, start).is_none() {
            return Ok(None);
        }
        let n = locs.len();
        let mut out = Vec::with_capacity(n);
        for g in 0..n {
            out.push(locs.get(g));
        }
        Ok(Some(out))
    }
}

/// Detect `\1`..`\9` outside bracket expressions `[...]`.
fn has_backref(ere: &str) -> bool {
    let cs: Vec<char> = ere.chars().collect();
    let mut i = 0;
    let mut in_br = false;
    while i < cs.len() {
        let c = cs[i];
        if !in_br {
            if c == '\\' && i + 1 < cs.len() {
                if matches!(cs[i + 1], '1'..='9') {
                    return true;
                }
                i += 2;
                continue;
            }
            if c == '[' {
                in_br = true;
                i += 1;
                if i < cs.len() && (cs[i] == '^' || cs[i] == '!') {
                    i += 1;
                }
                if i < cs.len() && cs[i] == ']' {
                    i += 1;
                }
                continue;
            }
        } else {
            if c == '[' && i + 1 < cs.len() && matches!(cs[i + 1], ':' | '.' | '=') {
                let kind = cs[i + 1];
                i += 2;
                while i + 1 < cs.len() && !(cs[i] == kind && cs[i + 1] == ']') {
                    i += 1;
                }
                i = (i + 2).min(cs.len());
                continue;
            }
            if c == ']' {
                in_br = false;
            }
        }
        i += 1;
    }
    false
}

// ── Compact backtracking matcher for patterns containing \1..\9 ────────────

#[derive(Clone)]
enum PosixCls {
    Alnum, Alpha, Blank, Cntrl, Digit, Graph, Lower, Print, Punct, Space, Upper, Xdigit, Word,
}

impl PosixCls {
    fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "alnum" => Self::Alnum,
            "alpha" => Self::Alpha,
            "blank" => Self::Blank,
            "cntrl" => Self::Cntrl,
            "digit" => Self::Digit,
            "graph" => Self::Graph,
            "lower" => Self::Lower,
            "print" => Self::Print,
            "punct" => Self::Punct,
            "space" => Self::Space,
            "upper" => Self::Upper,
            "xdigit" => Self::Xdigit,
            _ => return None,
        })
    }

    fn matches(&self, c: char) -> bool {
        match self {
            Self::Alnum => c.is_alphanumeric(),
            Self::Alpha => c.is_alphabetic(),
            Self::Blank => c == ' ' || c == '\t',
            Self::Cntrl => c.is_control(),
            Self::Digit => c.is_ascii_digit(),
            Self::Graph => !c.is_whitespace() && !c.is_control(),
            Self::Lower => c.is_lowercase(),
            Self::Print => !c.is_control(),
            Self::Punct => c.is_ascii_punctuation(),
            Self::Space => c.is_whitespace(),
            Self::Upper => c.is_uppercase(),
            Self::Xdigit => c.is_ascii_hexdigit(),
            Self::Word => c.is_alphanumeric() || c == '_',
        }
    }
}

#[derive(Clone)]
enum BrNode {
    Seq(Vec<BrNode>),
    Alt(Vec<BrNode>),
    Lit(char),
    Any,
    Class { neg: bool, ranges: Vec<(char, char)>, classes: Vec<PosixCls> },
    AnchorStart,
    AnchorEnd,
    WordBound(bool), // true = \b, false = \B
    Group(usize, Box<BrNode>),
    Backref(usize),
    Rep { node: Box<BrNode>, min: usize, max: Option<usize> },
}

#[derive(Clone)]
struct BrClass {
    neg: bool,
    ranges: Vec<(char, char)>,
    classes: Vec<PosixCls>,
}

#[derive(Clone)]
enum BrInst {
    Lit(char),
    Any,
    Class(usize),
    AnchorStart,
    AnchorEnd,
    WordBound(bool),
    GroupStart(usize),
    GroupEnd(usize),
    Backref(usize),
    Jump(usize),
    Split(usize, usize),
    RepInit(usize),
    RepStep {
        slot: usize,
        min: usize,
        max: Option<usize>,
        body: usize,
        exit: usize,
    },
    Match,
}

#[derive(Clone)]
struct BackrefRegex {
    prog: Vec<BrInst>,
    classes: Vec<BrClass>,
    num_groups: usize,
    num_reps: usize,
    icase: bool,
    multiline: bool,
}

struct BrCompiler {
    prog: Vec<BrInst>,
    classes: Vec<BrClass>,
    num_reps: usize,
}

impl BrCompiler {
    fn compile(node: BrNode, num_groups: usize, icase: bool, multiline: bool) -> BackrefRegex {
        let mut c = Self { prog: Vec::new(), classes: Vec::new(), num_reps: 0 };
        c.emit(node);
        c.prog.push(BrInst::Match);
        BackrefRegex {
            prog: c.prog,
            classes: c.classes,
            num_groups,
            num_reps: c.num_reps,
            icase,
            multiline,
        }
    }

    fn emit(&mut self, node: BrNode) {
        match node {
            BrNode::Lit(ch) => self.prog.push(BrInst::Lit(ch)),
            BrNode::Any => self.prog.push(BrInst::Any),
            BrNode::Class { neg, ranges, classes } => {
                let id = self.classes.len();
                self.classes.push(BrClass { neg, ranges, classes });
                self.prog.push(BrInst::Class(id));
            }
            BrNode::AnchorStart => self.prog.push(BrInst::AnchorStart),
            BrNode::AnchorEnd => self.prog.push(BrInst::AnchorEnd),
            BrNode::WordBound(w) => self.prog.push(BrInst::WordBound(w)),
            BrNode::Backref(idx) => self.prog.push(BrInst::Backref(idx)),
            BrNode::Group(idx, inner) => {
                self.prog.push(BrInst::GroupStart(idx));
                self.emit(*inner);
                self.prog.push(BrInst::GroupEnd(idx));
            }
            BrNode::Seq(items) => {
                for it in items {
                    self.emit(it);
                }
            }
            BrNode::Alt(branches) => {
                let len = branches.len();
                if len == 0 {
                    return;
                }
                let mut jumps = Vec::with_capacity(len.saturating_sub(1));
                for (i, br) in branches.into_iter().enumerate() {
                    if i + 1 < len {
                        let split_pc = self.prog.len();
                        self.prog.push(BrInst::Split(0, 0));
                        let br_start = self.prog.len();
                        self.emit(br);
                        let jmp_pc = self.prog.len();
                        self.prog.push(BrInst::Jump(0));
                        jumps.push(jmp_pc);
                        let next_pc = self.prog.len();
                        self.prog[split_pc] = BrInst::Split(br_start, next_pc);
                    } else {
                        self.emit(br);
                    }
                }
                let end_pc = self.prog.len();
                for j in jumps {
                    self.prog[j] = BrInst::Jump(end_pc);
                }
            }
            BrNode::Rep { node, min, max } => {
                let slot = self.num_reps;
                self.num_reps += 1;
                self.prog.push(BrInst::RepInit(slot));
                let step_pc = self.prog.len();
                self.prog.push(BrInst::RepStep { slot, min, max, body: 0, exit: 0 });
                let body_pc = self.prog.len();
                self.emit(*node);
                self.prog.push(BrInst::Jump(step_pc));
                let exit_pc = self.prog.len();
                self.prog[step_pc] = BrInst::RepStep { slot, min, max, body: body_pc, exit: exit_pc };
            }
        }
    }
}

struct BrParser {
    cs: Vec<char>,
    pos: usize,
    groups: usize,
    depth: usize,
}

impl BrParser {
    fn parse(ere: &str, icase: bool, multiline: bool) -> Result<BackrefRegex, String> {
        let mut p = Self { cs: ere.chars().collect(), pos: 0, groups: 0, depth: 0 };
        let root = p.parse_alt()?;
        if p.pos < p.cs.len() {
            return Err("unmatched ')'".into());
        }
        Ok(BrCompiler::compile(root, p.groups, icase, multiline))
    }

    fn parse_alt(&mut self) -> Result<BrNode, String> {
        if self.depth >= 128 {
            return Err("regular expression nested too deeply".into());
        }
        self.depth += 1;
        let res = (|| {
            let mut branches = vec![self.parse_seq()?];
            while self.pos < self.cs.len() && self.cs[self.pos] == '|' {
                self.pos += 1;
                branches.push(self.parse_seq()?);
            }
            Ok(if branches.len() == 1 { branches.pop().unwrap() } else { BrNode::Alt(branches) })
        })();
        self.depth -= 1;
        res
    }

    fn parse_seq(&mut self) -> Result<BrNode, String> {
        let mut items = Vec::new();
        while self.pos < self.cs.len() && !matches!(self.cs[self.pos], '|' | ')') {
            let mut atom = self.parse_atom()?;
            while self.pos < self.cs.len() {
                match self.cs[self.pos] {
                    '*' => {
                        self.pos += 1;
                        atom = BrNode::Rep { node: Box::new(atom), min: 0, max: None };
                    }
                    '+' => {
                        self.pos += 1;
                        atom = BrNode::Rep { node: Box::new(atom), min: 1, max: None };
                    }
                    '?' => {
                        self.pos += 1;
                        atom = BrNode::Rep { node: Box::new(atom), min: 0, max: Some(1) };
                    }
                    '{' => {
                        if let Some((min, max, next_pos)) = self.try_parse_brace() {
                            self.pos = next_pos;
                            atom = BrNode::Rep { node: Box::new(atom), min, max };
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            items.push(atom);
        }
        Ok(if items.len() == 1 { items.pop().unwrap() } else { BrNode::Seq(items) })
    }

    fn try_parse_brace(&self) -> Option<(usize, Option<usize>, usize)> {
        let mut j = self.pos + 1;
        let s1 = j;
        while j < self.cs.len() && self.cs[j].is_ascii_digit() {
            j += 1;
        }
        if j == s1 || j >= self.cs.len() {
            return None;
        }
        let min: usize = self.cs[s1..j].iter().collect::<String>().parse().ok()?;
        if self.cs[j] == '}' {
            return Some((min, Some(min), j + 1));
        }
        if self.cs[j] != ',' {
            return None;
        }
        j += 1;
        let s2 = j;
        while j < self.cs.len() && self.cs[j].is_ascii_digit() {
            j += 1;
        }
        if j >= self.cs.len() || self.cs[j] != '}' {
            return None;
        }
        let max = if j == s2 {
            None
        } else {
            Some(self.cs[s2..j].iter().collect::<String>().parse().ok()?)
        };
        Some((min, max, j + 1))
    }

    fn parse_atom(&mut self) -> Result<BrNode, String> {
        let c = self.cs[self.pos];
        self.pos += 1;
        match c {
            '^' => Ok(BrNode::AnchorStart),
            '$' => Ok(BrNode::AnchorEnd),
            '.' => Ok(BrNode::Any),
            '(' => {
                self.groups += 1;
                let idx = self.groups;
                let inner = self.parse_alt()?;
                if self.pos >= self.cs.len() || self.cs[self.pos] != ')' {
                    return Err("unmatched '('".into());
                }
                self.pos += 1;
                Ok(BrNode::Group(idx, Box::new(inner)))
            }
            '[' => self.parse_bracket(),
            '\\' => {
                if self.pos >= self.cs.len() {
                    return Err("trailing backslash".into());
                }
                let n = self.cs[self.pos];
                self.pos += 1;
                match n {
                    '1'..='9' => {
                        let idx = (n as u8 - b'0') as usize;
                        if idx > self.groups {
                            return Err(format!("invalid backreference \\{}", idx));
                        }
                        Ok(BrNode::Backref(idx))
                    }
                    'b' | '<' | '>' => Ok(BrNode::WordBound(true)),
                    'B' => Ok(BrNode::WordBound(false)),
                    'd' => Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Digit] }),
                    'D' => Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Digit] }),
                    'w' => Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Word] }),
                    'W' => Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Word] }),
                    's' => Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Space] }),
                    'S' => Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Space] }),
                    other => Ok(BrNode::Lit(other)),
                }
            }
            other => Ok(BrNode::Lit(other)),
        }
    }

    fn parse_bracket(&mut self) -> Result<BrNode, String> {
        let mut neg = false;
        if self.pos < self.cs.len() && (self.cs[self.pos] == '^' || self.cs[self.pos] == '!') {
            neg = true;
            self.pos += 1;
        }
        let mut ranges = Vec::new();
        let mut classes = Vec::new();
        let mut first = true;
        while self.pos < self.cs.len() {
            let c = self.cs[self.pos];
            if c == ']' && !first {
                self.pos += 1;
                return Ok(BrNode::Class { neg, ranges, classes });
            }
            first = false;
            if c == '[' && self.pos + 1 < self.cs.len() && self.cs[self.pos + 1] == ':' {
                let mut k = self.pos + 2;
                while k + 1 < self.cs.len() && !(self.cs[k] == ':' && self.cs[k + 1] == ']') {
                    k += 1;
                }
                if k + 1 < self.cs.len() {
                    let name: String = self.cs[self.pos + 2..k].iter().collect();
                    if let Some(cls) = PosixCls::from_name(&name) {
                        classes.push(cls);
                    }
                    self.pos = k + 2;
                    continue;
                }
            }
            let ch = if c == '\\' && self.pos + 1 < self.cs.len() {
                self.pos += 2;
                self.cs[self.pos - 1]
            } else {
                self.pos += 1;
                c
            };
            if self.pos + 1 < self.cs.len() && self.cs[self.pos] == '-' && self.cs[self.pos + 1] != ']' {
                self.pos += 1;
                let end_ch = if self.cs[self.pos] == '\\' && self.pos + 1 < self.cs.len() {
                    self.pos += 2;
                    self.cs[self.pos - 1]
                } else {
                    let e = self.cs[self.pos];
                    self.pos += 1;
                    e
                };
                ranges.push((ch, end_ch));
            } else {
                ranges.push((ch, ch));
            }
        }
        Err("unmatched '['".into())
    }
}

/// Decode one character (or raw byte fallback) at `pos` in `hay`, returning `(char, byte_len)`.
#[inline]
fn next_unit(hay: &[u8], pos: usize) -> Option<(char, usize)> {
    if pos >= hay.len() {
        return None;
    }
    let b = hay[pos];
    if b < 0x80 {
        return Some((b as char, 1));
    }
    let max_len = (hay.len() - pos).min(4);
    for len in 2..=max_len {
        if let Ok(s) = std::str::from_utf8(&hay[pos..pos + len]) {
            if let Some(ch) = s.chars().next() {
                return Some((ch, ch.len_utf8()));
            }
        }
    }
    Some((b as char, 1))
}

#[inline]
fn prev_is_word(hay: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return false;
    }
    let b = hay[pos - 1];
    if b < 0x80 {
        return b.is_ascii_alphanumeric() || b == b'_';
    }
    let start = pos.saturating_sub(4);
    for s in start..pos {
        if let Ok(st) = std::str::from_utf8(&hay[s..pos]) {
            if let Some(ch) = st.chars().last() {
                return ch.is_alphanumeric() || ch == '_';
            }
        }
    }
    false
}

#[inline]
fn cur_is_word(hay: &[u8], pos: usize) -> bool {
    match next_unit(hay, pos) {
        Some((c, _)) => c.is_alphanumeric() || c == '_',
        None => false,
    }
}

#[inline]
fn chars_eq(a: char, b: char, icase: bool) -> bool {
    if a == b {
        true
    } else if icase {
        a.to_lowercase().eq(b.to_lowercase())
    } else {
        false
    }
}

#[inline]
fn bytes_eq_icase(a: &[u8], b: &[u8], icase: bool) -> bool {
    if !icase {
        return a == b;
    }
    if let (Ok(sa), Ok(sb)) = (std::str::from_utf8(a), std::str::from_utf8(b)) {
        sa.chars().count() == sb.chars().count()
            && sa.chars().zip(sb.chars()).all(|(x, y)| chars_eq(x, y, true))
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

const BACKREF_STEP_LIMIT: usize = 2_000_000;

#[derive(Clone, Copy)]
enum BrUndo {
    CapStart(usize, usize),
    Cap(usize, Option<(usize, usize)>),
    Rep(usize, usize, usize),
}

#[derive(Clone, Copy)]
struct BrChoice {
    pc: usize,
    pos: usize,
    trail_len: usize,
}

impl BackrefRegex {
    /// Iterative heap-backed backtracking VM for patterns with `\1..\9`.
    /// Uses O(1) native call stack regardless of input line length and reports an explicit
    /// error when the backtracking step budget (2,000,000 steps) is exceeded.
    fn find_at(&self, hay: &[u8], start: usize) -> Result<Option<Vec<Option<(usize, usize)>>>, String> {
        let mut pos = start;
        let mut steps = 0usize;
        let ncaps = self.num_groups + 1;
        let mut caps = vec![None; ncaps];
        let mut cap_starts = vec![0usize; ncaps];
        let mut reps = vec![0usize; self.num_reps];
        let mut rep_pos = vec![usize::MAX; self.num_reps];
        let mut trail: Vec<BrUndo> = Vec::new();
        let mut choices: Vec<BrChoice> = Vec::new();
        let anchored_start = matches!(self.prog.first(), Some(BrInst::AnchorStart));

        loop {
            if !anchored_start || pos == 0 || hay[pos - 1] == b'\n' {
                if let Some(end) = self.exec_at(
                    hay,
                    pos,
                    &mut steps,
                    &mut caps,
                    &mut cap_starts,
                    &mut reps,
                    &mut rep_pos,
                    &mut trail,
                    &mut choices,
                )? {
                    caps[0] = Some((pos, end));
                    return Ok(Some(caps));
                }
            }
            if pos >= hay.len() {
                return Ok(None);
            }
            let Some((_, adv)) = next_unit(hay, pos) else {
                return Ok(None);
            };
            pos += adv;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_at(
        &self,
        hay: &[u8],
        start_pos: usize,
        steps: &mut usize,
        caps: &mut [Option<(usize, usize)>],
        cap_starts: &mut [usize],
        reps: &mut [usize],
        rep_pos: &mut [usize],
        trail: &mut Vec<BrUndo>,
        choices: &mut Vec<BrChoice>,
    ) -> Result<Option<usize>, String> {
        caps.fill(None);
        cap_starts.fill(0);
        reps.fill(0);
        rep_pos.fill(usize::MAX);
        trail.clear();
        choices.clear();

        let mut pc = 0usize;
        let mut pos = start_pos;

        loop {
            *steps += 1;
            if *steps >= BACKREF_STEP_LIMIT {
                return Err("regular expression backtracking limit exceeded".into());
            }
            match self.prog[pc] {
                BrInst::Match => return Ok(Some(pos)),
                BrInst::Jump(t) => {
                    pc = t;
                    continue;
                }
                BrInst::Split(a, b) => {
                    choices.push(BrChoice { pc: b, pos, trail_len: trail.len() });
                    pc = a;
                    continue;
                }
                BrInst::RepInit(slot) => {
                    trail.push(BrUndo::Rep(slot, reps[slot], rep_pos[slot]));
                    reps[slot] = 0;
                    rep_pos[slot] = usize::MAX;
                    pc += 1;
                    continue;
                }
                BrInst::RepStep { slot, min, max, body, exit } => {
                    let count = reps[slot];
                    if !(count > min && pos == rep_pos[slot]) {
                        let can_more = max.map_or(true, |m| count < m);
                        let can_stop = count >= min;
                        if can_more && can_stop {
                            choices.push(BrChoice { pc: exit, pos, trail_len: trail.len() });
                            trail.push(BrUndo::Rep(slot, count, rep_pos[slot]));
                            reps[slot] = count + 1;
                            rep_pos[slot] = pos;
                            pc = body;
                            continue;
                        } else if can_more {
                            trail.push(BrUndo::Rep(slot, count, rep_pos[slot]));
                            reps[slot] = count + 1;
                            rep_pos[slot] = pos;
                            pc = body;
                            continue;
                        } else if can_stop {
                            pc = exit;
                            continue;
                        }
                    }
                }
                BrInst::GroupStart(idx) => {
                    trail.push(BrUndo::CapStart(idx, cap_starts[idx]));
                    cap_starts[idx] = pos;
                    pc += 1;
                    continue;
                }
                BrInst::GroupEnd(idx) => {
                    trail.push(BrUndo::Cap(idx, caps[idx]));
                    caps[idx] = Some((cap_starts[idx], pos));
                    pc += 1;
                    continue;
                }
                BrInst::AnchorStart => {
                    if pos == 0 || (self.multiline && hay[pos - 1] == b'\n') {
                        pc += 1;
                        continue;
                    }
                }
                BrInst::AnchorEnd => {
                    if pos == hay.len() || (self.multiline && hay[pos] == b'\n') {
                        pc += 1;
                        continue;
                    }
                }
                BrInst::WordBound(want) => {
                    let is_b = prev_is_word(hay, pos) != cur_is_word(hay, pos);
                    if is_b == want {
                        pc += 1;
                        continue;
                    }
                }
                BrInst::Any => {
                    if let Some((_, adv)) = next_unit(hay, pos) {
                        pos += adv;
                        pc += 1;
                        continue;
                    }
                }
                BrInst::Lit(target) => {
                    if let Some((ch, adv)) = next_unit(hay, pos) {
                        if chars_eq(ch, target, self.icase) {
                            pos += adv;
                            pc += 1;
                            continue;
                        }
                    }
                }
                BrInst::Class(cid) => {
                    if let Some((ch, adv)) = next_unit(hay, pos) {
                        let cls = &self.classes[cid];
                        let mut hit = cls.ranges.iter().any(|&(lo, hi)| {
                            if self.icase {
                                let cl = ch.to_ascii_lowercase();
                                let lol = lo.to_ascii_lowercase();
                                let hil = hi.to_ascii_lowercase();
                                (cl >= lol && cl <= hil) || (ch >= lo && ch <= hi)
                            } else {
                                ch >= lo && ch <= hi
                            }
                        });
                        if !hit {
                            hit = cls.classes.iter().any(|c| c.matches(ch));
                        }
                        if hit != cls.neg {
                            pos += adv;
                            pc += 1;
                            continue;
                        }
                    }
                }
                BrInst::Backref(idx) => {
                    if let Some(Some((gs, ge))) = caps.get(idx).copied() {
                        let slice = &hay[gs..ge];
                        if pos + slice.len() <= hay.len()
                            && bytes_eq_icase(&hay[pos..pos + slice.len()], slice, self.icase)
                        {
                            pos += slice.len();
                            pc += 1;
                            continue;
                        }
                    }
                }
            }
            if let Some(ch) = choices.pop() {
                while trail.len() > ch.trail_len {
                    match trail.pop().unwrap() {
                        BrUndo::CapStart(i, v) => cap_starts[i] = v,
                        BrUndo::Cap(i, v) => caps[i] = v,
                        BrUndo::Rep(s, c, p) => {
                            reps[s] = c;
                            rep_pos[s] = p;
                        }
                    }
                }
                pc = ch.pc;
                pos = ch.pos;
            } else {
                return Ok(None);
            }
        }
    }
}

// ===================================================================== sed AST & parser

enum Addr {
    Line(usize),
    Last,
    Step(usize, usize), // first~step
    Regex(Option<SedRegex>), // None = // (reuse last regex)
}

struct AddrSpec {
    start: Option<Addr>,
    end: Option<AddrEnd>,
    negate: bool,
    in_range: bool,
    start_line: usize,
}

enum AddrEnd {
    Addr(Addr),
    RelLines(usize),   // +N
    MultStep(usize),   // ~N
}

enum SubstRepl {
    Lit(Vec<u8>),
    Group(usize), // 0 = &, 1..9 = \1..\9
    Case(char),   // u, U, l, L, E
}

struct SubstCmd {
    re: Option<SedRegex>, // None = reuse last regex
    repl: Vec<SubstRepl>,
    simple_repl: Option<Vec<u8>>, // fast path when no groups/case transforms
    global: bool,
    nth: usize, // 0 = default (1st unless global), >=1 = specific occurrence
    print: bool,
    wfile: Option<String>,
}

enum Action {
    Subst(SubstCmd),
    Delete,
    DeleteFirst,
    Print,
    PrintFirst,
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
    Quit(i32, bool /* print_pattern */),
    LineNum,
    Filename,
    Trans(Vec<(char, char)>),
    Next,
    NextAppend,
    HoldCopy,
    HoldAppend,
    GetCopy,
    GetAppend,
    Exchange,
    Branch(Option<String>),
    BranchIf(Option<String>, bool /* on_subst */),
    Label(String),
    WriteFile(String),
    ReadFile(String),
    List,
    Zap,
    Block(Vec<Cmd>),
    Nop,
}

struct Cmd {
    addr: AddrSpec,
    action: Action,
}

fn reset_cmds(cmds: &mut [Cmd]) {
    for c in cmds {
        c.addr.in_range = matches!(c.addr.start, Some(Addr::Line(0)));
        c.addr.start_line = 0;
        if let Action::Block(sub) = &mut c.action {
            reset_cmds(sub);
        }
    }
}

fn has_unicode_posix_class(ere: &str) -> bool {
    const CLS: [&str; 8] = [
        "[:alpha:]", "[:alnum:]", "[:lower:]", "[:upper:]",
        "[:space:]", "[:graph:]", "[:print:]", "[:cntrl:]",
    ];
    ere.contains("[:") && CLS.iter().any(|c| ere.contains(c))
}

fn compile_sed_regex(pat: &str, ere: bool, icase: bool, multiline: bool, c_locale: bool) -> Result<SedRegex, String> {
    if pat.is_empty() {
        return Err("empty".into());
    }
    let expanded = unescape_sed_regex(pat);
    let e = if ere { expanded } else { bre_to_ere(&expanded) };
    if has_backref(&e) {
        let br = BrParser::parse(&e, icase, multiline).map_err(|err| format!("invalid regex '{}': {}", pat, err))?;
        return Ok(SedRegex::Backref(Arc::new(br)));
    }
    let r = ere_to_rust(&e);
    let fast = FastRegex::new(r, icase, multiline).map_err(|err| format!("invalid regex '{}': {}", pat, err))?;
    if !c_locale && has_unicode_posix_class(&e) {
        if let Ok(br) = BrParser::parse(&e, icase, multiline) {
            return Ok(SedRegex::UnicodeCls(Arc::new(fast), Arc::new(br)));
        }
    }
    Ok(SedRegex::Fast(Arc::new(fast)))
}

fn unescape_sed_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                'r' => {
                    out.push('\r');
                    i += 2;
                    continue;
                }
                't' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                _ => {
                    out.push('\\');
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn parse_delimited(chars: &[char], pos: &mut usize, delim: char) -> Result<String, String> {
    let mut out = String::new();
    let mut in_bracket = false;
    while *pos < chars.len() {
        let c = chars[*pos];
        if !in_bracket && c == delim {
            *pos += 1;
            return Ok(out);
        }
        if c == '\\' && *pos + 1 < chars.len() {
            let nxt = chars[*pos + 1];
            if nxt == delim {
                out.push(delim);
            } else {
                out.push('\\');
                out.push(nxt);
            }
            *pos += 2;
            continue;
        }
        if c == '[' && !in_bracket {
            in_bracket = true;
            out.push(c);
            *pos += 1;
            if *pos < chars.len() && (chars[*pos] == '^' || chars[*pos] == '!') {
                out.push(chars[*pos]);
                *pos += 1;
            }
            if *pos < chars.len() && chars[*pos] == ']' {
                out.push(']');
                *pos += 1;
            }
            continue;
        }
        if in_bracket {
            if c == '[' && *pos + 1 < chars.len() && matches!(chars[*pos + 1], ':' | '.' | '=') {
                let kind = chars[*pos + 1];
                out.push('[');
                out.push(kind);
                *pos += 2;
                while *pos < chars.len() {
                    let cc = chars[*pos];
                    out.push(cc);
                    *pos += 1;
                    if cc == kind && *pos < chars.len() && chars[*pos] == ']' {
                        out.push(']');
                        *pos += 1;
                        break;
                    }
                }
                continue;
            }
            if c == ']' {
                in_bracket = false;
            }
        }
        out.push(c);
        *pos += 1;
    }
    Err(format!("unterminated delimiter '{}'", delim))
}

fn parse_repl(chars: &[char], pos: &mut usize, delim: char) -> Result<(Vec<SubstRepl>, Option<Vec<u8>>), String> {
    let mut parts: Vec<SubstRepl> = Vec::new();
    let mut cur = String::new();
    let mut simple = true;
    while *pos < chars.len() {
        let c = chars[*pos];
        if c == delim {
            *pos += 1;
            if !cur.is_empty() {
                parts.push(SubstRepl::Lit(cur.into_bytes()));
            }
            let simple_repl = if simple {
                let mut v = Vec::new();
                for p in &parts {
                    if let SubstRepl::Lit(l) = p {
                        v.extend_from_slice(l);
                    }
                }
                Some(v)
            } else {
                None
            };
            return Ok((parts, simple_repl));
        }
        if c == '&' {
            if !cur.is_empty() {
                parts.push(SubstRepl::Lit(std::mem::take(&mut cur).into_bytes()));
            }
            parts.push(SubstRepl::Group(0));
            simple = false;
            *pos += 1;
            continue;
        }
        if c == '\\' && *pos + 1 < chars.len() {
            let n = chars[*pos + 1];
            *pos += 2;
            match n {
                '0'..='9' => {
                    if !cur.is_empty() {
                        parts.push(SubstRepl::Lit(std::mem::take(&mut cur).into_bytes()));
                    }
                    parts.push(SubstRepl::Group((n as u8 - b'0') as usize));
                    simple = false;
                }
                'n' => cur.push('\n'),
                'r' => cur.push('\r'),
                't' => cur.push('\t'),
                'u' | 'U' | 'l' | 'L' | 'E' => {
                    if !cur.is_empty() {
                        parts.push(SubstRepl::Lit(std::mem::take(&mut cur).into_bytes()));
                    }
                    parts.push(SubstRepl::Case(n));
                    simple = false;
                }
                other => cur.push(other),
            }
            continue;
        }
        cur.push(c);
        *pos += 1;
    }
    Err("unterminated `s' command".into())
}

fn parse_addr(chars: &[char], pos: &mut usize, ere: bool, c_locale: bool) -> Result<Option<Addr>, String> {
    skip_spaces(chars, pos);
    if *pos >= chars.len() {
        return Ok(None);
    }
    let c = chars[*pos];
    if c == '$' {
        *pos += 1;
        return Ok(Some(Addr::Last));
    }
    if c.is_ascii_digit() {
        let start = *pos;
        while *pos < chars.len() && chars[*pos].is_ascii_digit() {
            *pos += 1;
        }
        let n: usize = chars[start..*pos].iter().collect::<String>().parse().unwrap_or(0);
        if *pos < chars.len() && chars[*pos] == '~' {
            *pos += 1;
            let s2 = *pos;
            while *pos < chars.len() && chars[*pos].is_ascii_digit() {
                *pos += 1;
            }
            let step: usize = chars[s2..*pos].iter().collect::<String>().parse().unwrap_or(0);
            return Ok(Some(if step == 0 { Addr::Line(n) } else { Addr::Step(n, step) }));
        }
        return Ok(Some(Addr::Line(n)));
    }
    if c == '/' || (c == '\\' && *pos + 1 < chars.len()) {
        let delim = if c == '\\' {
            *pos += 1;
            let d = chars[*pos];
            *pos += 1;
            d
        } else {
            *pos += 1;
            '/'
        };
        let pat = parse_delimited(chars, pos, delim)?;
        let mut icase = false;
        let mut multiline = false;
        // GNU sed regex address flags are uppercase I and M only (lowercase i is the insert command).
        while *pos < chars.len() {
            match chars[*pos] {
                'I' => { icase = true; *pos += 1; }
                'M' => { multiline = true; *pos += 1; }
                _ => break,
            }
        }
        let re = if pat.is_empty() {
            None
        } else {
            Some(compile_sed_regex(&pat, ere, icase, multiline, c_locale)?)
        };
        return Ok(Some(Addr::Regex(re)));
    }
    Ok(None)
}

fn skip_spaces(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && matches!(chars[*pos], ' ' | '\t') {
        *pos += 1;
    }
}

fn skip_sep(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && matches!(chars[*pos], ' ' | '\t' | ';' | '\n' | '\r') {
        *pos += 1;
    }
}

fn read_text_arg(chars: &[char], pos: &mut usize) -> Vec<u8> {
    skip_spaces(chars, pos);
    if *pos < chars.len() && chars[*pos] == '\\' {
        *pos += 1;
        if *pos < chars.len() && chars[*pos] == '\r' {
            *pos += 1;
        }
        if *pos < chars.len() && chars[*pos] == '\n' {
            *pos += 1;
        }
    }
    let mut out = String::new();
    while *pos < chars.len() {
        let c = chars[*pos];
        if c == '\n' {
            *pos += 1;
            break;
        }
        if c == '\r' && *pos + 1 < chars.len() && chars[*pos + 1] == '\n' {
            *pos += 2;
            break;
        }
        if c == '\\' && *pos + 1 < chars.len() {
            let n = chars[*pos + 1];
            if n == '\n' {
                out.push('\n');
                *pos += 2;
                continue;
            }
            if n == '\r' && *pos + 2 < chars.len() && chars[*pos + 2] == '\n' {
                out.push('\n');
                *pos += 3;
                continue;
            }
            match n {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => out.push(other),
            }
            *pos += 2;
            continue;
        }
        out.push(c);
        *pos += 1;
    }
    out.into_bytes()
}

fn read_word_arg(chars: &[char], pos: &mut usize) -> String {
    skip_spaces(chars, pos);
    let mut s = String::new();
    while *pos < chars.len() && !matches!(chars[*pos], '\n' | '\r' | ';' | '}') {
        s.push(chars[*pos]);
        *pos += 1;
    }
    s.trim_end().to_string()
}

fn parse_cmds(chars: &[char], pos: &mut usize, ere: bool, c_locale: bool, in_block: bool, depth: usize) -> Result<Vec<Cmd>, String> {
    if depth >= 128 {
        return Err("too many nested `{' blocks".into());
    }
    let mut cmds = Vec::new();
    loop {
        skip_sep(chars, pos);
        if *pos >= chars.len() {
            if in_block {
                return Err("unmatched `{'".into());
            }
            break;
        }
        if chars[*pos] == '#' {
            while *pos < chars.len() && chars[*pos] != '\n' {
                *pos += 1;
            }
            continue;
        }
        if chars[*pos] == '}' {
            if in_block {
                *pos += 1;
                break;
            } else {
                return Err("unexpected `}'".into());
            }
        }
        let start = parse_addr(chars, pos, ere, c_locale)?;
        skip_spaces(chars, pos);
        let end = if start.is_some() && *pos < chars.len() && chars[*pos] == ',' {
            *pos += 1;
            skip_spaces(chars, pos);
            if *pos < chars.len() && chars[*pos] == '+' {
                *pos += 1;
                let s = *pos;
                while *pos < chars.len() && chars[*pos].is_ascii_digit() {
                    *pos += 1;
                }
                let n: usize = chars[s..*pos].iter().collect::<String>().parse().unwrap_or(0);
                Some(AddrEnd::RelLines(n))
            } else if *pos < chars.len() && chars[*pos] == '~' {
                *pos += 1;
                let s = *pos;
                while *pos < chars.len() && chars[*pos].is_ascii_digit() {
                    *pos += 1;
                }
                let n: usize = chars[s..*pos].iter().collect::<String>().parse().unwrap_or(1);
                Some(AddrEnd::MultStep(n))
            } else {
                Some(AddrEnd::Addr(parse_addr(chars, pos, ere, c_locale)?.ok_or("missing second address")?))
            }
        } else {
            None
        };
        skip_spaces(chars, pos);
        let mut negate = false;
        while *pos < chars.len() && chars[*pos] == '!' {
            negate = !negate;
            *pos += 1;
            skip_spaces(chars, pos);
        }
        if *pos >= chars.len() {
            return Err("missing command".into());
        }
        // GNU's 0,/re/ is already active before line one. Once closed it
        // cannot reopen: no actual input line has the address zero.
        let in_range = matches!(start, Some(Addr::Line(0)));
        if in_range && !matches!(end, Some(AddrEnd::Addr(Addr::Regex(_)))) {
            return Err("invalid usage of line address 0".into());
        }
        let cmd_ch = chars[*pos];
        *pos += 1;
        let action = match cmd_ch {
            '{' => Action::Block(parse_cmds(chars, pos, ere, c_locale, true, depth + 1)?),
            'd' => Action::Delete,
            'D' => Action::DeleteFirst,
            'p' => Action::Print,
            'P' => Action::PrintFirst,
            'n' => Action::Next,
            'N' => Action::NextAppend,
            'h' => Action::HoldCopy,
            'H' => Action::HoldAppend,
            'g' => Action::GetCopy,
            'G' => Action::GetAppend,
            'x' => Action::Exchange,
            '=' => Action::LineNum,
            'F' => Action::Filename,
            'l' => Action::List,
            'z' => Action::Zap,
            'q' | 'Q' => {
                if end.is_some() {
                    return Err("command only uses one address".into());
                }
                let arg = read_word_arg(chars, pos);
                let code = if arg.is_empty() { 0 } else { arg.parse::<i32>().unwrap_or(0) };
                Action::Quit(code, cmd_ch == 'q')
            }
            'a' => Action::Append(read_text_arg(chars, pos)),
            'i' => Action::Insert(read_text_arg(chars, pos)),
            'c' => Action::Change(read_text_arg(chars, pos)),
            ':' => Action::Label(read_word_arg(chars, pos)),
            'b' => {
                let l = read_word_arg(chars, pos);
                Action::Branch(if l.is_empty() { None } else { Some(l) })
            }
            't' | 'T' => {
                let l = read_word_arg(chars, pos);
                Action::BranchIf(if l.is_empty() { None } else { Some(l) }, cmd_ch == 't')
            }
            'w' => Action::WriteFile(read_word_arg(chars, pos)),
            'r' => Action::ReadFile(read_word_arg(chars, pos)),
            'y' => {
                if *pos >= chars.len() {
                    return Err("unterminated `y' command".into());
                }
                let delim = chars[*pos];
                *pos += 1;
                let from = parse_delimited(chars, pos, delim)?;
                let to = parse_delimited(chars, pos, delim)?;
                let fc: Vec<char> = unescape_y(&from);
                let tc: Vec<char> = unescape_y(&to);
                if fc.len() != tc.len() {
                    return Err("transform strings are not the same length".into());
                }
                Action::Trans(fc.into_iter().zip(tc).collect())
            }
            's' => {
                if *pos >= chars.len() {
                    return Err("unterminated `s' command".into());
                }
                let delim = chars[*pos];
                *pos += 1;
                let pat = parse_delimited(chars, pos, delim)?;
                let (repl, simple_repl) = parse_repl(chars, pos, delim)?;
                let (mut global, mut print, mut icase, mut multiline, mut nth) = (false, false, false, false, 0usize);
                let mut saw_num = false;
                let mut in_num = false;
                let mut wfile = None;
                while *pos < chars.len() && !matches!(chars[*pos], ';' | '\n' | '\r' | '}' | '#') {
                    let fc = chars[*pos];
                    *pos += 1;
                    match fc {
                        'g' => {
                            if global {
                                return Err("multiple `g' options to `s' command".into());
                            }
                            global = true;
                            in_num = false;
                        }
                        'p' => {
                            if print {
                                return Err("multiple `p' options to `s' command".into());
                            }
                            print = true;
                            in_num = false;
                        }
                        'i' | 'I' => {
                            icase = true;
                            in_num = false;
                        }
                        'm' | 'M' => {
                            multiline = true;
                            in_num = false;
                        }
                        '0'..='9' => {
                            if saw_num && !in_num {
                                return Err("multiple number options to `s' command".into());
                            }
                            saw_num = true;
                            in_num = true;
                            nth = nth.saturating_mul(10).saturating_add((fc as u8 - b'0') as usize);
                        }
                        'w' => {
                            let f = read_word_arg(chars, pos);
                            if !f.is_empty() {
                                wfile = Some(f);
                            }
                            break;
                        }
                        ' ' | '\t' => {
                            in_num = false;
                        }
                        _ => return Err(format!("unknown option to `s': '{}'", fc)),
                    }
                }
                if saw_num && nth == 0 {
                    return Err("number option to `s' command may not be zero".into());
                }
                let re = if pat.is_empty() {
                    None
                } else {
                    let compiled = compile_sed_regex(&pat, ere, icase, multiline, c_locale)?;
                    validate_subst_backrefs(&repl, &compiled)?;
                    Some(compiled)
                };
                Action::Subst(SubstCmd { re, repl, simple_repl, global, nth, print, wfile })
            }
            ';' | '\n' | '\r' => Action::Nop,
            other => return Err(format!("unknown command: `{}'", other)),
        };
        cmds.push(Cmd {
            addr: AddrSpec { start, end, negate, in_range, start_line: 0 },
            action,
        });
    }
    Ok(cmds)
}

fn unescape_y(s: &str) -> Vec<char> {
    let mut out = Vec::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '\\' && i + 1 < cs.len() {
            match cs[i + 1] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => out.push(other),
            }
            i += 2;
        } else {
            out.push(cs[i]);
            i += 1;
        }
    }
    out
}

// ===================================================================== execution helpers

fn addr_matches(addr: &Addr, line_no: usize, is_last: bool, pat: &[u8], last_re: &mut Option<SedRegex>) -> Result<bool, String> {
    Ok(match addr {
        Addr::Line(n) => line_no == *n,
        Addr::Last => is_last,
        Addr::Step(first, step) => {
            if *step == 0 {
                line_no == *first
            } else {
                line_no >= *first && (line_no - *first) % *step == 0
            }
        }
        Addr::Regex(Some(re)) => {
            *last_re = Some(re.clone());
            re.is_match(pat)?
        }
        Addr::Regex(None) => match last_re.as_ref() {
            Some(re) => re.is_match(pat)?,
            None => return Err("no previous regular expression".into()),
        },
    })
}

fn check_addr(spec: &mut AddrSpec, line_no: usize, is_last: bool, pat: &[u8], last_re: &mut Option<SedRegex>) -> Result<bool, String> {
    let matched = match (&spec.start, &spec.end) {
        (None, _) => true,
        (Some(st), None) => addr_matches(st, line_no, is_last, pat, last_re)?,
        (Some(st), Some(end)) => {
            if !spec.in_range {
                let mut entered = addr_matches(st, line_no, is_last, pat, last_re)?;
                let mut start_ln = line_no;
                if !entered {
                    if let Addr::Line(sn) = st {
                        if line_no > *sn {
                            let within = match end {
                                AddrEnd::Addr(Addr::Line(en)) => line_no <= *en,
                                AddrEnd::RelLines(n) => line_no <= sn.saturating_add(*n),
                                _ => false,
                            };
                            if within {
                                entered = true;
                                start_ln = *sn;
                            }
                        }
                    }
                }
                if entered {
                    spec.in_range = true;
                    spec.start_line = start_ln;
                    match end {
                        AddrEnd::Addr(Addr::Line(en)) if line_no >= *en => spec.in_range = false,
                        AddrEnd::RelLines(n) if line_no >= start_ln.saturating_add(*n) => spec.in_range = false,
                        AddrEnd::Addr(Addr::Last) if is_last => spec.in_range = false,
                        _ => {}
                    }
                    true
                } else {
                    false
                }
            } else {
                match end {
                    AddrEnd::Addr(Addr::Line(en)) if line_no > *en => {
                        spec.in_range = false;
                        false
                    }
                    AddrEnd::RelLines(n) if line_no > spec.start_line.saturating_add(*n) => {
                        spec.in_range = false;
                        false
                    }
                    _ => {
                        let done = match end {
                            AddrEnd::Addr(Addr::Line(en)) => line_no >= *en,
                            AddrEnd::Addr(ea) => addr_matches(ea, line_no, is_last, pat, last_re)?,
                            AddrEnd::RelLines(n) => line_no >= spec.start_line.saturating_add(*n),
                            AddrEnd::MultStep(m) => *m == 0 || line_no % *m == 0,
                        };
                        if done {
                            spec.in_range = false;
                        }
                        true
                    }
                }
            }
        }
    };
    Ok(if spec.negate { !matched } else { matched })
}

#[inline]
fn advance_after_empty(hay: &[u8], pos: usize, is_utf8: bool) -> Option<usize> {
    if pos >= hay.len() {
        return None;
    }
    if !is_utf8 {
        return Some(pos + 1);
    }
    let (_, adv) = next_unit(hay, pos)?;
    Some(pos + adv)
}

fn push_styled_bytes(bytes: &[u8], mode: &mut u8, out: &mut Vec<u8>) {
    if *mode == 0 {
        out.extend_from_slice(bytes);
        return;
    }
    let mut i = 0;
    let mut cbuf = [0u8; 4];
    while i < bytes.len() {
        // Decode valid UTF-8 char if possible, else pass raw byte untouched
        let b = bytes[i];
        if b < 0x80 {
            let c = b as char;
            match *mode {
                1 => { out.push(c.to_ascii_uppercase() as u8); *mode = 0; }
                2 => { out.push(c.to_ascii_lowercase() as u8); *mode = 0; }
                3 => out.push(c.to_ascii_uppercase() as u8),
                4 => out.push(c.to_ascii_lowercase() as u8),
                _ => out.push(b),
            }
            i += 1;
            continue;
        }
        let max_len = (bytes.len() - i).min(4);
        let mut decoded = None;
        for len in 2..=max_len {
            if let Ok(s) = std::str::from_utf8(&bytes[i..i + len]) {
                if let Some(ch) = s.chars().next() {
                    decoded = Some((ch, ch.len_utf8()));
                    break;
                }
            }
        }
        if let Some((c, len)) = decoded {
            match *mode {
                1 => {
                    for u in c.to_uppercase() { out.extend_from_slice(u.encode_utf8(&mut cbuf).as_bytes()); }
                    *mode = 0;
                }
                2 => {
                    for l in c.to_lowercase() { out.extend_from_slice(l.encode_utf8(&mut cbuf).as_bytes()); }
                    *mode = 0;
                }
                3 => {
                    for u in c.to_uppercase() { out.extend_from_slice(u.encode_utf8(&mut cbuf).as_bytes()); }
                }
                4 => {
                    for l in c.to_lowercase() { out.extend_from_slice(l.encode_utf8(&mut cbuf).as_bytes()); }
                }
                _ => out.extend_from_slice(&bytes[i..i + len]),
            }
            i += len;
        } else {
            out.push(b);
            i += 1;
        }
    }
}

fn expand_subst_repl_slices(parts: &[SubstRepl], caps: &[Option<(usize, usize)>], hay: &[u8], out: &mut Vec<u8>) {
    let mut mode = 0u8; // 0=none, 1=upper_next, 2=lower_next, 3=upper_all, 4=lower_all
    for p in parts {
        match p {
            SubstRepl::Lit(b) => push_styled_bytes(b, &mut mode, out),
            SubstRepl::Group(g) => {
                if let Some(Some((gs, ge))) = caps.get(*g) {
                    push_styled_bytes(&hay[*gs..*ge], &mut mode, out);
                }
            }
            SubstRepl::Case('u') => mode = 1,
            SubstRepl::Case('l') => mode = 2,
            SubstRepl::Case('U') => mode = 3,
            SubstRepl::Case('L') => mode = 4,
            SubstRepl::Case('E') => mode = 0,
            _ => {}
        }
    }
}

fn validate_subst_backrefs(repl: &[SubstRepl], re: &SedRegex) -> Result<(), String> {
    let n = re.captures_len();
    for p in repl {
        if let SubstRepl::Group(g) = p {
            if *g > 0 && *g >= n {
                return Err(format!("invalid reference \\{} on `s' command's RHS", g));
            }
        }
    }
    Ok(())
}

fn apply_subst(cmd: &SubstCmd, pat: &mut Vec<u8>, last_re: &mut Option<SedRegex>) -> Result<bool, String> {
    let re_ref = if let Some(ref r) = cmd.re {
        *last_re = Some(r.clone());
        r.clone()
    } else if let Some(ref r) = *last_re {
        validate_subst_backrefs(&cmd.repl, r)?;
        r.clone()
    } else {
        return Err("no previous regular expression".into());
    };
    let want_nth = if cmd.nth > 0 { cmd.nth } else { 1 };

    let mut search_pos = 0usize;
    let mut write_pos = 0usize;
    let mut prev_match_end = 0usize;
    let mut prev_nonempty = false;
    let mut idx = 0usize;
    let mut did = false;
    let mut out = Vec::new();

    // Fast path for `SedRegex::Fast` using reused CaptureLocations
    let is_utf8 = pat.is_ascii() || std::str::from_utf8(pat).is_ok();
    if let SedRegex::Fast(ref fast) = re_ref {
        let re = fast.pick(pat);
        if let Some(ref lit) = cmd.simple_repl {
            let mut m = match re.find_at(pat, 0) {
                Some(m) => m,
                None => return Ok(false),
            };
            loop {
                let ms = m.start();
                let me = m.end();
                let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                if !skip_empty {
                    idx += 1;
                    prev_nonempty = me > ms;
                    prev_match_end = me;
                    if idx == want_nth || (cmd.global && idx >= want_nth) {
                        if !did {
                            out.reserve(pat.len());
                            did = true;
                        }
                        out.extend_from_slice(&pat[write_pos..ms]);
                        out.extend_from_slice(lit);
                        write_pos = me;
                        if !cmd.global {
                            break;
                        }
                    }
                }
                let next_pos = if ms == me {
                    match advance_after_empty(pat, me, is_utf8) {
                        Some(np) => np,
                        None => break,
                    }
                } else {
                    me
                };
                if next_pos > pat.len() {
                    break;
                }
                match re.find_at(pat, next_pos) {
                    Some(nm) => m = nm,
                    None => break,
                }
            }
            if did {
                out.extend_from_slice(&pat[write_pos..]);
                *pat = out;
            }
            return Ok(did);
        }

        let mut locs = re.capture_locations();
        let mut m = match re.captures_read_at(&mut locs, pat, 0) {
            Some(m) => m,
            None => return Ok(false),
        };
        let ncaps = locs.len();
        let mut cap_vec = vec![None; ncaps];
        loop {
            let ms = m.start();
            let me = m.end();
            let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
            if !skip_empty {
                idx += 1;
                prev_nonempty = me > ms;
                prev_match_end = me;
                if idx == want_nth || (cmd.global && idx >= want_nth) {
                    if !did {
                        out.reserve(pat.len());
                        did = true;
                    }
                    out.extend_from_slice(&pat[write_pos..ms]);
                    for g in 0..ncaps {
                        cap_vec[g] = locs.get(g);
                    }
                    expand_subst_repl_slices(&cmd.repl, &cap_vec, pat, &mut out);
                    write_pos = me;
                    if !cmd.global {
                        break;
                    }
                }
            }
            let next_pos = if ms == me {
                match advance_after_empty(pat, me, is_utf8) {
                    Some(np) => np,
                    None => break,
                }
            } else {
                me
            };
            if next_pos > pat.len() {
                break;
            }
            match re.captures_read_at(&mut locs, pat, next_pos) {
                Some(nm) => m = nm,
                None => break,
            }
        }
        if did {
            out.extend_from_slice(&pat[write_pos..]);
            *pat = out;
        }
        return Ok(did);
    }

    // Backref path
    while let Some(caps) = re_ref.find_captures_at(pat, search_pos)? {
        let (ms, me) = caps[0].unwrap();
        let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
        if !skip_empty {
            idx += 1;
            prev_nonempty = me > ms;
            prev_match_end = me;
            if idx == want_nth || (cmd.global && idx >= want_nth) {
                if !did {
                    out.reserve(pat.len());
                    did = true;
                }
                out.extend_from_slice(&pat[write_pos..ms]);
                if let Some(ref lit) = cmd.simple_repl {
                    out.extend_from_slice(lit);
                } else {
                    expand_subst_repl_slices(&cmd.repl, &caps, pat, &mut out);
                }
                write_pos = me;
                if !cmd.global {
                    break;
                }
            }
        }
        search_pos = if ms == me {
            match advance_after_empty(pat, me, is_utf8) {
                Some(np) => np,
                None => break,
            }
        } else {
            me
        };
        if search_pos > pat.len() {
            break;
        }
    }
    if did {
        out.extend_from_slice(&pat[write_pos..]);
        *pat = out;
    }
    Ok(did)
}

fn translate_bytes(pat: &[u8], map: &[(char, char)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pat.len());
    let mut cbuf = [0u8; 4];
    let mut i = 0;
    while i < pat.len() {
        let b = pat[i];
        if b < 0x80 {
            let c = b as char;
            if let Some((_, to)) = map.iter().find(|(from, _)| *from == c) {
                out.extend_from_slice(to.encode_utf8(&mut cbuf).as_bytes());
            } else {
                out.push(b);
            }
            i += 1;
            continue;
        }
        let max_len = (pat.len() - i).min(4);
        let mut decoded = None;
        for len in 2..=max_len {
            if let Ok(s) = std::str::from_utf8(&pat[i..i + len]) {
                if let Some(ch) = s.chars().next() {
                    decoded = Some((ch, ch.len_utf8()));
                    break;
                }
            }
        }
        if let Some((c, len)) = decoded {
            if let Some((_, to)) = map.iter().find(|(from, _)| *from == c) {
                out.extend_from_slice(to.encode_utf8(&mut cbuf).as_bytes());
            } else {
                out.extend_from_slice(&pat[i..i + len]);
            }
            i += len;
        } else {
            // Raw invalid UTF-8 byte: preserve untouched
            out.push(b);
            i += 1;
        }
    }
    out
}

// ===================================================================== stream execution

struct LineSource<'a> {
    files: Vec<(String, Option<PathBuf>)>, // None = stdin
    idx: usize,
    cur: Option<Box<dyn BufRead>>,
    cur_name: String,
    sep: u8,
    binary: bool,
    peeked: Option<(Vec<u8>, bool /* had_sep */, String /* filename */)>,
    io: &'a Io,
    abort_on_read_err: bool,
    had_read_err: bool,
}

impl<'a> LineSource<'a> {
    fn new(files: Vec<(String, Option<PathBuf>)>, sep: u8, binary: bool, stdin: Option<File>, io: &'a Io, abort_on_read_err: bool) -> Result<Self, String> {
        let mut s = LineSource {
            files,
            idx: 0,
            cur: None,
            cur_name: "-".to_string(),
            sep,
            binary,
            peeked: None,
            io,
            abort_on_read_err,
            had_read_err: false,
        };
        s.open_next(stdin)?;
        s.fill_peek(None)?;
        Ok(s)
    }

    fn open_next(&mut self, mut stdin: Option<File>) -> Result<bool, String> {
        while self.idx < self.files.len() {
            let (name, entry) = self.files[self.idx].clone();
            self.idx += 1;
            match entry {
                None => {
                    if let Some(f) = stdin.take() {
                        self.cur_name = name;
                        self.cur = Some(Box::new(BufReader::with_capacity(64 * 1024, f)));
                        return Ok(true);
                    }
                }
                Some(p) => match File::open(&p) {
                    Ok(f) => {
                        self.cur_name = name;
                        self.cur = Some(Box::new(BufReader::with_capacity(64 * 1024, f)));
                        return Ok(true);
                    }
                    Err(e) => {
                        let msg = sed_cant_read(&p, &e);
                        if self.abort_on_read_err {
                            return Err(msg);
                        }
                        self.io.errf(format_args!("sed: {}\n", msg));
                        self.had_read_err = true;
                        continue;
                    }
                },
            }
        }
        self.cur = None;
        Ok(false)
    }

    fn fill_peek(&mut self, stdin: Option<File>) -> Result<(), String> {
        let mut stdin = stdin;
        loop {
            if let Some(ref mut rd) = self.cur {
                let mut buf = Vec::new();
                let n = rd.read_until(self.sep, &mut buf).map_err(|e| crate::shell::io_err_text(&e))?;
                if n > 0 {
                    let had_sep = buf.last() == Some(&self.sep);
                    if had_sep {
                        buf.pop();
                        if cfg!(windows) && !self.binary && self.sep == b'\n' && buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                    }
                    self.peeked = Some((buf, had_sep, self.cur_name.clone()));
                    return Ok(());
                }
            }
            if !self.open_next(stdin.take())? {
                self.peeked = None;
                return Ok(());
            }
        }
    }

    fn next_line(&mut self) -> Result<Option<(Vec<u8>, bool, bool /* is_last */, String /* filename */)>, String> {
        let cur = match self.peeked.take() {
            Some(v) => v,
            None => return Ok(None),
        };
        self.fill_peek(None)?;
        let is_last = self.peeked.is_none();
        Ok(Some((cur.0, cur.1, is_last, cur.2)))
    }
}

enum PendingAppend {
    Line(Vec<u8>),
    Raw(Vec<u8>),
}

enum Flow {
    Next,
    DeleteCycle,
    RestartCycle,
    Branch(Option<String>),
    Quit(i32, bool),
}

struct ExecState<'a> {
    pat: Vec<u8>,
    had_sep: bool,
    unterminated_out: bool,
    hold: Vec<u8>,
    hold_had_sep: bool,
    line_no: usize,
    filename: String,
    is_last: bool,
    subst_made: bool,
    quiet: bool,
    sep: u8,
    last_re: Option<SedRegex>,
    appends: Vec<PendingAppend>,
    wfiles: Vec<(String, BufWriter<File>)>,
    out: &'a mut dyn Write,
    src: &'a mut LineSource<'a>,
    cwd: PathBuf,
}

impl<'a> ExecState<'a> {
    fn write_line(&mut self, s: &[u8], add_sep: bool) -> std::io::Result<()> {
        if self.unterminated_out {
            self.out.write_all(&[self.sep])?;
            self.unterminated_out = false;
        }
        self.out.write_all(s)?;
        if add_sep {
            self.out.write_all(&[self.sep])?;
            self.unterminated_out = false;
        } else if !s.is_empty() {
            self.unterminated_out = true;
        }
        Ok(())
    }

    fn flush_appends(&mut self) -> std::io::Result<()> {
        if self.appends.is_empty() {
            return Ok(());
        }
        if self.unterminated_out {
            self.out.write_all(&[self.sep])?;
            self.unterminated_out = false;
        }
        for a in self.appends.drain(..) {
            match a {
                PendingAppend::Line(bytes) => {
                    self.out.write_all(&bytes)?;
                    self.out.write_all(&[self.sep])?;
                }
                PendingAppend::Raw(bytes) => {
                    self.out.write_all(&bytes)?;
                }
            }
        }
        Ok(())
    }

    fn write_to_file(&mut self, fname: &str, text: &[u8]) -> Result<(), String> {
        let sep = self.sep;
        let idx = match self.wfiles.iter().position(|(k, _)| k == fname) {
            Some(i) => i,
            None => {
                let p = path::resolve(&self.cwd, fname);
                let f = crate::umask::open_create(&p, OpenOptions::new().create(true).write(true).truncate(true))
                    .map_err(|e| format!("couldn't open file {}: {}", fname, crate::shell::io_err_text(&e)))?;
                self.wfiles.push((fname.to_string(), BufWriter::new(f)));
                self.wfiles.len() - 1
            }
        };
        let w = &mut self.wfiles[idx].1;
        let _ = w.write_all(text);
        let _ = w.write_all(&[sep]);
        Ok(())
    }

    fn exec_block(&mut self, cmds: &mut [Cmd], seek_label: &mut Option<String>) -> Result<Flow, String> {
        let mut idx = 0;
        while idx < cmds.len() {
            if let Some(ref target) = *seek_label {
                match &mut cmds[idx].action {
                    Action::Label(l) if l == target => {
                        *seek_label = None;
                        idx += 1;
                        continue;
                    }
                    Action::Block(inner) => {
                        let f = self.exec_block(inner, seek_label)?;
                        if seek_label.is_some() {
                            idx += 1;
                            continue;
                        }
                        match f {
                            Flow::Next => {}
                            other => return Ok(other),
                        }
                        idx += 1;
                        continue;
                    }
                    _ => {
                        idx += 1;
                        continue;
                    }
                }
            }
            if !check_addr(&mut cmds[idx].addr, self.line_no, self.is_last, &self.pat, &mut self.last_re)? {
                idx += 1;
                continue;
            }
            match &mut cmds[idx].action {
                Action::Nop | Action::Label(_) => {}
                Action::Block(inner) => {
                    match self.exec_block(inner, seek_label)? {
                        Flow::Next => {}
                        Flow::Branch(lbl) => return Ok(Flow::Branch(lbl)),
                        other => return Ok(other),
                    }
                }
                Action::Subst(sc) => {
                    if apply_subst(sc, &mut self.pat, &mut self.last_re)? {
                        self.subst_made = true;
                        if sc.print {
                            let p = self.pat.clone();
                            let hs = self.had_sep;
                            self.write_line(&p, hs).map_err(|e| e.to_string())?;
                        }
                        if let Some(ref wf) = sc.wfile {
                            let p = self.pat.clone();
                            self.write_to_file(wf, &p)?;
                        }
                    }
                }
                Action::Delete => return Ok(Flow::DeleteCycle),
                Action::DeleteFirst => {
                    if let Some(nl) = self.pat.iter().position(|&b| b == self.sep) {
                        self.pat.drain(..=nl);
                        return Ok(Flow::RestartCycle);
                    } else {
                        return Ok(Flow::DeleteCycle);
                    }
                }
                Action::Print => {
                    let p = self.pat.clone();
                    let hs = self.had_sep;
                    self.write_line(&p, hs).map_err(|e| e.to_string())?;
                }
                Action::PrintFirst => {
                    let (first, add_sep) = match self.pat.iter().position(|&b| b == self.sep) {
                        Some(end) => (self.pat[..end].to_vec(), true),
                        None => (self.pat.clone(), self.had_sep),
                    };
                    self.write_line(&first, add_sep).map_err(|e| e.to_string())?;
                }
                Action::Append(t) => self.appends.push(PendingAppend::Line(t.clone())),
                Action::Insert(t) => {
                    let s = t.clone();
                    self.write_line(&s, true).map_err(|e| e.to_string())?;
                }
                Action::Change(t) => {
                    if !cmds[idx].addr.in_range {
                        let s = t.clone();
                        self.write_line(&s, true).map_err(|e| e.to_string())?;
                    }
                    return Ok(Flow::DeleteCycle);
                }
                Action::Quit(code, print_pat) => return Ok(Flow::Quit(*code, *print_pat)),
                Action::LineNum => {
                    let s = format!("{}", self.line_no);
                    self.write_line(s.as_bytes(), true).map_err(|e| e.to_string())?;
                }
                Action::Filename => {
                    let s = self.filename.as_bytes().to_vec();
                    self.write_line(&s, true).map_err(|e| e.to_string())?;
                }
                Action::Trans(map) => {
                    self.pat = translate_bytes(&self.pat, map);
                }
                Action::Next => {
                    if !self.quiet {
                        let p = self.pat.clone();
                        let hs = self.had_sep;
                        self.write_line(&p, hs).map_err(|e| e.to_string())?;
                    }
                    self.flush_appends().map_err(|e| e.to_string())?;
                    match self.src.next_line()? {
                        Some((nl, hs, last, fname)) => {
                            self.pat = nl;
                            self.had_sep = hs;
                            self.is_last = last;
                            self.filename = fname;
                            self.line_no += 1;
                        }
                        None => return Ok(Flow::Quit(0, false)),
                    }
                }
                Action::NextAppend => {
                    self.flush_appends().map_err(|e| e.to_string())?;
                    match self.src.next_line()? {
                        Some((nl, hs, last, fname)) => {
                            const MAX_SED_SPACE: usize = 64 * 1024 * 1024;
                            if self.pat.len().saturating_add(1).saturating_add(nl.len()) > MAX_SED_SPACE {
                                return Err("pattern space size limit exceeded".into());
                            }
                            self.pat.push(self.sep);
                            self.pat.extend_from_slice(&nl);
                            self.had_sep = hs;
                            self.is_last = last;
                            self.filename = fname;
                            self.line_no += 1;
                        }
                        None => {
                            if !self.quiet {
                                let p = self.pat.clone();
                                let hs = self.had_sep;
                                self.write_line(&p, hs).map_err(|e| e.to_string())?;
                            }
                            return Ok(Flow::Quit(0, false));
                        }
                    }
                }
                Action::HoldCopy => {
                    self.hold = self.pat.clone();
                    self.hold_had_sep = self.had_sep;
                }
                Action::HoldAppend => {
                    const MAX_SED_SPACE: usize = 64 * 1024 * 1024;
                    if self.hold.len().saturating_add(1).saturating_add(self.pat.len()) > MAX_SED_SPACE {
                        return Err("hold space size limit exceeded".into());
                    }
                    self.hold.push(self.sep);
                    self.hold.extend_from_slice(&self.pat);
                    self.hold_had_sep = self.had_sep;
                }
                Action::GetCopy => {
                    self.pat = self.hold.clone();
                    self.had_sep = self.hold_had_sep;
                }
                Action::GetAppend => {
                    const MAX_SED_SPACE: usize = 64 * 1024 * 1024;
                    if self.pat.len().saturating_add(1).saturating_add(self.hold.len()) > MAX_SED_SPACE {
                        return Err("pattern space size limit exceeded".into());
                    }
                    self.pat.push(self.sep);
                    self.pat.extend_from_slice(&self.hold);
                    self.had_sep = self.hold_had_sep;
                }
                Action::Exchange => {
                    std::mem::swap(&mut self.pat, &mut self.hold);
                    std::mem::swap(&mut self.had_sep, &mut self.hold_had_sep);
                }
                Action::Branch(lbl) => return Ok(Flow::Branch(lbl.clone())),
                Action::BranchIf(lbl, on_subst) => {
                    let cond = if *on_subst { self.subst_made } else { !self.subst_made };
                    if cond {
                        self.subst_made = false;
                        return Ok(Flow::Branch(lbl.clone()));
                    }
                }
                Action::WriteFile(f) => {
                    let p = self.pat.clone();
                    self.write_to_file(f, &p)?;
                }
                Action::ReadFile(f) => {
                    let p = path::resolve(&self.cwd, f);
                    if let Ok(bytes) = std::fs::read(&p) {
                        self.appends.push(PendingAppend::Raw(bytes));
                    }
                }
                Action::List => {
                    let mut s = String::new();
                    for &b in &self.pat {
                        match b {
                            b'\\' => s.push_str("\\\\"),
                            b'\n' => s.push_str("\\n"),
                            b'\t' => s.push_str("\\t"),
                            b'\r' => s.push_str("\\r"),
                            0x07 => s.push_str("\\a"),
                            0x08 => s.push_str("\\b"),
                            0x0c => s.push_str("\\f"),
                            0x0b => s.push_str("\\v"),
                            0x20..=0x7e => s.push(b as char),
                            _ => { use std::fmt::Write as _; let _ = write!(s, "\\{:03o}", b); }
                        }
                    }
                    s.push('$');
                    self.write_line(s.as_bytes(), true).map_err(|e| e.to_string())?;
                }
                Action::Zap => self.pat.clear(),
            }
            idx += 1;
        }
        Ok(Flow::Next)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_stream(
    cmds: &mut [Cmd],
    quiet: bool,
    sep: u8,
    binary: bool,
    files: Vec<(String, Option<PathBuf>)>,
    stdin: Option<File>,
    out: &mut dyn Write,
    cwd: PathBuf,
    io: &Io,
    abort_on_read_err: bool,
    unterminated_out: &mut bool,
) -> Result<i32, String> {
    let mut src = LineSource::new(files, sep, binary, stdin, io, abort_on_read_err)?;
    let mut st = ExecState {
        pat: Vec::new(),
        had_sep: true,
        unterminated_out: *unterminated_out,
        hold: Vec::new(),
        hold_had_sep: true,
        line_no: 0,
        filename: "-".to_string(),
        is_last: false,
        subst_made: false,
        quiet,
        sep,
        last_re: None,
        appends: Vec::new(),
        wfiles: Vec::new(),
        out,
        src: &mut src,
        cwd,
    };
    while let Some((line, had_sep, is_last, fname)) = st.src.next_line()? {
        st.pat = line;
        st.had_sep = had_sep;
        st.is_last = is_last;
        st.filename = fname;
        st.line_no += 1;
        let mut seek: Option<String> = None;
        let mut guard = 0usize;
        'cycle: loop {
            guard += 1;
            if guard > 100_000 {
                return Err("branch loop limit exceeded".into());
            }
            st.subst_made = false;
            match st.exec_block(cmds, &mut seek)? {
                Flow::Next => {
                    if !st.quiet {
                        let p = st.pat.clone();
                        let hs = st.had_sep;
                        if let Err(e) = st.write_line(&p, hs) {
                            if is_broken_pipe(&e) {
                                return Ok(141);
                            }
                            return Err(e.to_string());
                        }
                    }
                    if let Err(e) = st.flush_appends() {
                        if is_broken_pipe(&e) {
                            return Ok(141);
                        }
                        return Err(e.to_string());
                    }
                    break 'cycle;
                }
                Flow::DeleteCycle => {
                    let _ = st.flush_appends();
                    break 'cycle;
                }
                Flow::RestartCycle => {
                    seek = None;
                    continue 'cycle;
                }
                Flow::Branch(None) => {
                    if !st.quiet {
                        let p = st.pat.clone();
                        let hs = st.had_sep;
                        let _ = st.write_line(&p, hs);
                    }
                    let _ = st.flush_appends();
                    break 'cycle;
                }
                Flow::Branch(Some(lbl)) => {
                    seek = Some(lbl);
                    continue 'cycle;
                }
                Flow::Quit(code, print_pat) => {
                    if print_pat && !st.quiet {
                        let p = st.pat.clone();
                        let _ = st.write_line(&p, true);
                    }
                    let _ = st.flush_appends();
                    *unterminated_out = st.unterminated_out;
                    for (_, mut wf) in st.wfiles.drain(..) {
                        let _ = wf.flush();
                    }
                    let _ = st.out.flush();
                    return Ok(if code == 0 && st.src.had_read_err { 2 } else { code });
                }
            }
        }
    }
    *unterminated_out = st.unterminated_out;
    for (_, mut wf) in st.wfiles.drain(..) {
        let _ = wf.flush();
    }
    if let Err(e) = st.out.flush() {
        if is_broken_pipe(&e) {
            return Ok(141);
        }
        return Err(e.to_string());
    }
    Ok(if st.src.had_read_err { 2 } else { 0 })
}

fn is_broken_pipe(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232)
}

/// Write `repl` parts directly into a byte writer using pre-populated `CaptureLocations`.
#[inline]
fn write_repl_locs(
    parts: &[SubstRepl],
    locs: &CaptureLocations,
    sb: &[u8],
    out: &mut dyn Write,
) -> std::io::Result<()> {
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => out.write_all(lit)?,
            SubstRepl::Group(g) => {
                if let Some((gs, ge)) = locs.get(*g) {
                    out.write_all(&sb[gs..ge])?;
                }
            }
            SubstRepl::Case(_) => {}
        }
    }
    Ok(())
}

/// Fast byte-safe streaming path for simple `sed [-E] [-n] 's/.../.../[g][N][p]'` scripts.
#[allow(clippy::too_many_arguments)]
fn try_fast_subst(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    binary: bool,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if sep != b'\n' || cmds.is_empty() {
        return None;
    }
    let strip_cr = cfg!(windows) && !binary;
    for c in cmds {
        if c.addr.start.is_some() || c.addr.negate {
            return None;
        }
        match &c.action {
            Action::Subst(sc) if matches!(sc.re, Some(SedRegex::Fast(_))) && sc.wfile.is_none() => {}
            _ => return None,
        }
    }
    let mut stdin = stdin;
    let mut line_buf = Vec::with_capacity(4096);
    let mut had_read_err = false;

    // Single-pass zero-allocation path for single `s/pat/repl/[g][N][p]` without \u/\U/\l/\L
    if cmds.len() == 1 {
        if let Action::Subst(sc) = &cmds[0].action {
            if !sc.repl.iter().any(|p| matches!(p, SubstRepl::Case(_))) {
                let fast = match sc.re.as_ref().unwrap() {
                    SedRegex::Fast(f) => f,
                    _ => unreachable!(),
                };
                let mut utf8_locs = fast.utf8.capture_locations();
                let mut raw_locs: Option<CaptureLocations> = None;
                let want_nth = if sc.nth > 0 { sc.nth } else { 1 };
                let direct_stream = !sc.print && !quiet && want_nth <= 1;
                // Whole-chunk SIMD `memmem` fast path for unconditional literal `s/pat/rep/g`.
                let lit_subst = if !strip_cr
                    && direct_stream
                    && sc.global
                    && !fast.icase
                    && !fast.raw_pat.is_empty()
                    && !fast.raw_pat.as_bytes().iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b))
                {
                    sc.simple_repl.as_deref().map(|rep| (memchr::memmem::Finder::new(fast.raw_pat.as_bytes()), fast.raw_pat.as_bytes(), rep))
                } else {
                    None
                };
                let mut scratch: Vec<u8> = if direct_stream { Vec::new() } else { Vec::with_capacity(4096) };
                let mut unterminated_out = false;

                for entry in files {
                    let mut raw_rd: File = match entry {
                        None => match stdin.take() {
                            Some(f) => f,
                            None => continue,
                        },
                        Some(p) => match File::open(p) {
                            Ok(f) => f,
                            Err(e) => {
                                let msg = sed_cant_read(p, &e);
                                if abort_on_read_err {
                                    return Some(Err(msg));
                                }
                                io.errf(format_args!("sed: {}\n", msg));
                                had_read_err = true;
                                continue;
                            }
                        },
                    };
                    if let Some((ref finder, pat, rep)) = lit_subst {
                        if line_buf.len() < 256 * 1024 {
                            line_buf.resize(256 * 1024, 0);
                        }
                        let mut valid = 0usize;
                        let mut eof = false;
                        while !eof || valid > 0 {
                            while !eof && valid < line_buf.len() {
                                match raw_rd.read(&mut line_buf[valid..]) {
                                    Ok(0) => eof = true,
                                    Ok(n) => valid += n,
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                    Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
                                }
                            }
                            if valid == 0 {
                                break;
                            }
                            let cut = if eof {
                                valid
                            } else if let Some(nl) = memchr::memrchr(b'\n', &line_buf[..valid]) {
                                nl + 1
                            } else {
                                valid.saturating_sub(pat.len().saturating_sub(1))
                            };
                            if cut == 0 {
                                line_buf.resize(line_buf.len() * 2, 0);
                                continue;
                            }
                            if unterminated_out {
                                if let Err(e) = out.write_all(b"\n") {
                                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                }
                                unterminated_out = false;
                            }
                            let chunk = &line_buf[..cut];
                            scratch.clear();
                            let mut last = 0usize;
                            for pos in finder.find_iter(chunk) {
                                scratch.extend_from_slice(&chunk[last..pos]);
                                scratch.extend_from_slice(rep);
                                last = pos + pat.len();
                            }
                            let (wr, last_written) = if last == 0 {
                                (out.write_all(chunk), chunk.last().copied())
                            } else {
                                scratch.extend_from_slice(&chunk[last..]);
                                (out.write_all(&scratch), scratch.last().copied())
                            };
                            if let Err(e) = wr {
                                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                            }
                            if eof && cut == valid {
                                unterminated_out = last_written.is_some_and(|b| b != b'\n');
                            }
                            if cut < valid {
                                line_buf.copy_within(cut..valid, 0);
                            }
                            valid -= cut;
                        }
                        continue;
                    }
                    let mut rd = BufReader::with_capacity(64 * 1024, raw_rd);
                    loop {
                        line_buf.clear();
                        match rd.read_until(b'\n', &mut line_buf) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
                        }
                        let had_nl = line_buf.last() == Some(&b'\n');
                        if had_nl {
                            line_buf.pop();
                            if strip_cr && line_buf.last() == Some(&b'\r') {
                                line_buf.pop();
                            }
                        }
                        let sb = line_buf.as_slice();
                        let is_utf8 = sb.is_ascii() || std::str::from_utf8(sb).is_ok();
                        let (re, locs) = if is_utf8 {
                            (&fast.utf8, &mut utf8_locs)
                        } else {
                            let r = fast.pick(sb);
                            let l = raw_locs.get_or_insert_with(|| r.capture_locations());
                            (r, l)
                        };
                        let Some(first_m) = re.captures_read(locs, sb) else {
                            if !quiet {
                                let res = (|| -> std::io::Result<()> {
                                    if unterminated_out {
                                        out.write_all(b"\n")?;
                                        unterminated_out = false;
                                    }
                                    out.write_all(sb)?;
                                    if had_nl {
                                        out.write_all(b"\n")?;
                                    } else if !sb.is_empty() {
                                        unterminated_out = true;
                                    }
                                    Ok(())
                                })();
                                if let Err(e) = res {
                                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                }
                            }
                            continue;
                        };
                        if direct_stream {
                            let res: std::io::Result<()> = (|| {
                                if unterminated_out {
                                    out.write_all(b"\n")?;
                                    unterminated_out = false;
                                }
                                let mut m = first_m;
                                let mut write_pos = 0usize;
                                let mut prev_match_end = 0usize;
                                let mut prev_nonempty = false;
                                let mut wrote_any = false;
                                loop {
                                    let ms = m.start();
                                    let me = m.end();
                                    let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                                    if !skip_empty {
                                        if ms > write_pos {
                                            out.write_all(&sb[write_pos..ms])?;
                                            wrote_any = true;
                                        }
                                        let pre_len = sc.repl.len();
                                        write_repl_locs(&sc.repl, locs, sb, out)?;
                                        if pre_len > 0 {
                                            wrote_any = true;
                                        }
                                        prev_nonempty = me > ms;
                                        prev_match_end = me;
                                        write_pos = me;
                                        if !sc.global {
                                            break;
                                        }
                                    }
                                    let next_pos = if ms == me {
                                        match advance_after_empty(sb, me, is_utf8) {
                                            Some(np) => np,
                                            None => break,
                                        }
                                    } else {
                                        me
                                    };
                                    if next_pos > sb.len() {
                                        break;
                                    }
                                    match re.captures_read_at(locs, sb, next_pos) {
                                        Some(nm) => m = nm,
                                        None => break,
                                    }
                                }
                                if write_pos < sb.len() {
                                    out.write_all(&sb[write_pos..])?;
                                    wrote_any = true;
                                }
                                if had_nl {
                                    out.write_all(b"\n")?;
                                } else if wrote_any {
                                    unterminated_out = true;
                                }
                                Ok(())
                            })();
                            if let Err(e) = res {
                                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                            }
                        } else {
                            scratch.clear();
                            let mut m = first_m;
                            let mut write_pos = 0usize;
                            let mut prev_match_end = 0usize;
                            let mut idx = 0usize;
                            let mut did = false;
                            let mut prev_nonempty = false;
                            loop {
                                let ms = m.start();
                                let me = m.end();
                                let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                                if !skip_empty {
                                    idx += 1;
                                    prev_nonempty = me > ms;
                                    prev_match_end = me;
                                    if idx == want_nth || (sc.global && idx >= want_nth) {
                                        did = true;
                                        scratch.extend_from_slice(&sb[write_pos..ms]);
                                        let _ = write_repl_locs(&sc.repl, locs, sb, &mut scratch);
                                        write_pos = me;
                                        if !sc.global {
                                            break;
                                        }
                                    }
                                }
                                let next_pos = if ms == me {
                                    match advance_after_empty(sb, me, is_utf8) {
                                        Some(np) => np,
                                        None => break,
                                    }
                                } else {
                                    me
                                };
                                if next_pos > sb.len() {
                                    break;
                                }
                                match re.captures_read_at(locs, sb, next_pos) {
                                    Some(nm) => m = nm,
                                    None => break,
                                }
                            }
                            let final_bytes = if did {
                                scratch.extend_from_slice(&sb[write_pos..]);
                                scratch.as_slice()
                            } else {
                                sb
                            };
                            if did && sc.print {
                                let res = (|| -> std::io::Result<()> {
                                    if unterminated_out {
                                        out.write_all(b"\n")?;
                                        unterminated_out = false;
                                    }
                                    out.write_all(final_bytes)?;
                                    if had_nl {
                                        out.write_all(b"\n")?;
                                    } else if !final_bytes.is_empty() {
                                        unterminated_out = true;
                                    }
                                    Ok(())
                                })();
                                if let Err(e) = res {
                                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                }
                            }
                            if !quiet {
                                let res = (|| -> std::io::Result<()> {
                                    if unterminated_out {
                                        out.write_all(b"\n")?;
                                        unterminated_out = false;
                                    }
                                    out.write_all(final_bytes)?;
                                    if had_nl {
                                        out.write_all(b"\n")?;
                                    } else if !final_bytes.is_empty() {
                                        unterminated_out = true;
                                    }
                                    Ok(())
                                })();
                                if let Err(e) = res {
                                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                }
                            }
                        }
                    }
                }
                return Some(match out.flush() {
                    Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
                    Err(e) if is_broken_pipe(&e) => Ok(141),
                    Err(e) => Err(e.to_string()),
                });
            }
        }
    }

    let mut last_re: Option<SedRegex> = None;
    let mut pat = Vec::with_capacity(4096);
    let mut unterminated = false;
    for entry in files {
        let mut rd: Box<dyn BufRead> = match entry {
            None => match stdin.take() {
                Some(f) => Box::new(BufReader::with_capacity(64 * 1024, f)),
                None => continue,
            },
            Some(p) => match File::open(p) {
                Ok(f) => Box::new(BufReader::with_capacity(64 * 1024, f)),
                Err(e) => {
                    let msg = sed_cant_read(p, &e);
                    if abort_on_read_err {
                        return Some(Err(msg));
                    }
                    io.errf(format_args!("sed: {}\n", msg));
                    had_read_err = true;
                    continue;
                }
            },
        };
        loop {
            line_buf.clear();
            match rd.read_until(b'\n', &mut line_buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
            }
            let had_nl = line_buf.last() == Some(&b'\n');
            if had_nl {
                line_buf.pop();
                if strip_cr && line_buf.last() == Some(&b'\r') {
                    line_buf.pop();
                }
            }
            let sb = line_buf.as_slice();
            let any_hit = cmds.iter().any(|c| match &c.action {
                Action::Subst(sc) => match sc.re.as_ref().unwrap() {
                    SedRegex::Fast(f) => f.pick(sb).is_match(sb),
                    SedRegex::Backref(_) | SedRegex::UnicodeCls(_, _) => false,
                },
                _ => false,
            });
            if !any_hit {
                if !quiet {
                    let res = (|| -> std::io::Result<()> {
                        if unterminated {
                            out.write_all(b"\n")?;
                            unterminated = false;
                        }
                        out.write_all(sb)?;
                        if had_nl {
                            out.write_all(b"\n")?;
                        } else if !sb.is_empty() {
                            unterminated = true;
                        }
                        Ok(())
                    })();
                    if let Err(e) = res {
                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                    }
                }
                continue;
            }
            pat.clear();
            pat.extend_from_slice(sb);
            for c in cmds {
                if let Action::Subst(sc) = &c.action {
                    match apply_subst(sc, &mut pat, &mut last_re) {
                        Ok(true) if sc.print => {
                            let res = (|| -> std::io::Result<()> {
                                if unterminated {
                                    out.write_all(b"\n")?;
                                    unterminated = false;
                                }
                                out.write_all(&pat)?;
                                if had_nl {
                                    out.write_all(b"\n")?;
                                } else if !pat.is_empty() {
                                    unterminated = true;
                                }
                                Ok(())
                            })();
                            if let Err(e) = res {
                                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                            }
                        }
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
            }
            if !quiet {
                let res = (|| -> std::io::Result<()> {
                    if unterminated {
                        out.write_all(b"\n")?;
                        unterminated = false;
                    }
                    out.write_all(&pat)?;
                    if had_nl {
                        out.write_all(b"\n")?;
                    } else if !pat.is_empty() {
                        unterminated = true;
                    }
                    Ok(())
                })();
                if let Err(e) = res {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
            }
        }
    }
    Some(match out.flush() {
        Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
        Err(e) if is_broken_pipe(&e) => Ok(141),
        Err(e) => Err(e.to_string()),
    })
}

#[allow(dead_code)]
pub fn run(args: Vec<String>, io: &Io, cwd: PathBuf) -> i32 {
    run_with_locale(args, io, cwd, false)
}

#[inline(never)]
/// Re-add the CR of every LF line terminator that lost it while the text-mode read
/// stripped it. `sed -i` on a CRLF file writes CRLF back (lines that already end in
/// `\r\n` are left alone).
fn restore_crlf(buf: &mut Vec<u8>) {
    let mut out = Vec::with_capacity(buf.len() + buf.len() / 8 + 8);
    let mut prev = 0u8;
    for &b in buf.iter() {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    *buf = out;
}

pub fn run_with_locale(args: Vec<String>, io: &Io, cwd: PathBuf, c_locale: bool) -> i32 {
    let mut quiet = false;
    let mut ere = false;
    let mut separate = false;
    let mut binary = false;
    let mut sep = b'\n';
    let mut in_place: Option<String> = None;
    let mut scripts: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut opts_done = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if opts_done || !a.starts_with('-') || a == "-" {
            files.push(a.to_string());
            i += 1;
            continue;
        }
        if a == "--" {
            opts_done = true;
            i += 1;
            continue;
        }
        if a == "--quiet" || a == "--silent" {
            quiet = true;
        } else if a == "--regexp-extended" {
            ere = true;
        } else if a == "--null-data" {
            sep = 0;
        } else if a == "--separate" || a == "-s" {
            separate = true;
        } else if a == "--binary" {
            binary = true;
        } else if a == "--unbuffered" || a == "-u" {
            // accepted
        } else if a == "--in-place" {
            in_place = Some(String::new());
        } else if let Some(suf) = a.strip_prefix("--in-place=") {
            in_place = Some(suf.to_string());
        } else if a == "--expression" {
            i += 1;
            match args.get(i) {
                Some(s) => scripts.push(s.clone()),
                None => {
                    io.err("sed: option '--expression' requires an argument\n");
                    return 1;
                }
            }
        } else if let Some(s) = a.strip_prefix("--expression=") {
            scripts.push(s.to_string());
        } else if a == "--file" {
            i += 1;
            match args.get(i) {
                Some(f) => match read_script_file(&cwd, f) {
                    Ok(s) => scripts.push(s),
                    Err(e) => {
                        io.errf(format_args!("sed: {}\n", e));
                        return 1;
                    }
                },
                None => {
                    io.err("sed: option '--file' requires an argument\n");
                    return 1;
                }
            }
        } else if let Some(f) = a.strip_prefix("--file=") {
            match read_script_file(&cwd, f) {
                Ok(s) => scripts.push(s),
                Err(e) => {
                    io.errf(format_args!("sed: {}\n", e));
                    return 1;
                }
            }
        } else if a == "--version" {
            io.out("sed (flash-sh)\n");
            return 0;
        } else if a == "--help" {
            io.out("Usage: sed [OPTION]... {script} [input-file]...\n");
            return 0;
        } else if !a.starts_with("--") {
            let bytes = a.as_bytes();
            let mut k = 1;
            while k < bytes.len() {
                match bytes[k] {
                    b'n' => quiet = true,
                    b'E' | b'r' => ere = true,
                    b'z' => sep = 0,
                    b's' => separate = true,
                    b'b' => binary = true,
                    b'u' => {}
                    b'i' => {
                        in_place = Some(a[k + 1..].to_string());
                        break;
                    }
                    b'e' => {
                        if k + 1 < bytes.len() {
                            scripts.push(a[k + 1..].to_string());
                        } else {
                            i += 1;
                            match args.get(i) {
                                Some(s) => scripts.push(s.clone()),
                                None => {
                                    io.err("sed: option requires an argument -- 'e'\n");
                                    return 1;
                                }
                            }
                        }
                        break;
                    }
                    b'f' => {
                        let f = if k + 1 < bytes.len() {
                            a[k + 1..].to_string()
                        } else {
                            i += 1;
                            match args.get(i) {
                                Some(s) => s.clone(),
                                None => {
                                    io.err("sed: option requires an argument -- 'f'\n");
                                    return 1;
                                }
                            }
                        };
                        match read_script_file(&cwd, &f) {
                            Ok(s) => scripts.push(s),
                            Err(e) => {
                                io.errf(format_args!("sed: {}\n", e));
                                return 1;
                            }
                        }
                        break;
                    }
                    c => {
                        crate::applets::err_invalid_opt(io, "sed", c as char);
                        return 1;
                    }
                }
                k += 1;
            }
        } else {
            crate::applets::err_unrec_opt(io, "sed", a);
            return 1;
        }
        i += 1;
    }

    if scripts.is_empty() {
        if files.is_empty() {
            io.err("sed: no input script\n");
            return 1;
        }
        scripts.push(files.remove(0));
    }

    let full_script = scripts.join("\n");
    let chars: Vec<char> = full_script.chars().collect();
    let mut pos = 0;
    let mut cmds = match parse_cmds(&chars, &mut pos, ere, c_locale, false, 0) {
        Ok(c) => c,
        Err(e) => {
            io.errf(format_args!("sed: -e expression #1: {}\n", e));
            return 1;
        }
    };

    if let Some(ref suf) = in_place {
        if files.is_empty() {
            io.err("sed: -i requires at least one file\n");
            return 1;
        }
        let mut exit_code = 0;
        for fname in &files {
            let p = path::resolve(&cwd, fname);
            let orig_perms = std::fs::symlink_metadata(&p).ok().map(|m| m.permissions());
            // On Windows the text-mode read strips CR from CRLF lines, so rewriting a file
            // in place would silently turn it into LF. Keep the file's dominant line ending
            // (same policy as the patch applet): detect it now and restore it on write-back.
            let orig_crlf = cfg!(windows)
                && !binary
                && sep == b'\n'
                && std::fs::read(&p).ok().is_some_and(|d| crate::applets::patch::detect_eol(&d) == b"\r\n");
            let mut out_buf: Vec<u8> = Vec::new();
            reset_cmds(&mut cmds);
            let mut unterminated = false;
            let r = match try_fast_subst(&cmds, quiet, sep, binary, &[Some(p.clone())], None, &mut out_buf, io, true) {
                Some(res) => res,
                None => run_stream(&mut cmds, quiet, sep, binary, vec![(fname.clone(), Some(p.clone()))], None, &mut out_buf, cwd.clone(), io, true, &mut unterminated),
            };
            match r {
                Ok(_) => {
                    if orig_crlf {
                        restore_crlf(&mut out_buf);
                    }
                    if !suf.is_empty() {
                        let bak = PathBuf::from(format!("{}{}", p.to_string_lossy(), suf));
                        if let Err(e) = std::fs::copy(&p, &bak) {
                            io.errf(format_args!("sed: couldn't create backup {}: {}\n", bak.display(), crate::shell::io_err_text(&e)));
                            exit_code = 2;
                            continue;
                        }
                    }
                    let parent = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
                    let mut tmp_path = None;
                    let mut tmp_file = None;
                    for _ in 0..64 {
                        let cand = parent.join(format!(".sed-{}-{}.tmp", std::process::id(), crate::shell::random_alnum(10)));
                        match crate::shell::open_private_temp_file(&cand) {
                            Ok(f) => {
                                tmp_path = Some(cand);
                                tmp_file = Some(f);
                                break;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                            Err(e) => {
                                io.errf(format_args!("sed: couldn't write {}: {}\n", fname, crate::shell::io_err_text(&e)));
                                exit_code = 2;
                                break;
                            }
                        }
                    }
                    let (Some(tp), Some(mut tf)) = (tmp_path, tmp_file) else {
                        if exit_code == 0 {
                            io.errf(format_args!("sed: couldn't create temp file for {}\n", fname));
                            exit_code = 2;
                        }
                        continue;
                    };
                    let write_res = tf.write_all(&out_buf).and_then(|_| tf.flush());
                    drop(tf);
                    if let Err(e) = write_res {
                        let _ = std::fs::remove_file(&tp);
                        io.errf(format_args!("sed: couldn't write {}: {}\n", fname, crate::shell::io_err_text(&e)));
                        exit_code = 2;
                        continue;
                    }
                    #[cfg(unix)]
                    if let Some(perms) = orig_perms {
                        let _ = std::fs::set_permissions(&tp, perms);
                    }
                    #[cfg(not(unix))]
                    let _ = orig_perms;
                    if let Err(e) = std::fs::rename(&tp, &p) {
                        let _ = std::fs::remove_file(&tp);
                        io.errf(format_args!("sed: couldn't replace {}: {}\n", fname, crate::shell::io_err_text(&e)));
                        exit_code = 2;
                        continue;
                    }
                }
                Err(e) => {
                    io.errf(format_args!("sed: {}\n", e));
                    exit_code = if e.starts_with("can't read ") { 2 } else { 1 };
                }
            }
        }
        return exit_code;
    }

    let inputs: Vec<(String, Option<PathBuf>)> = if files.is_empty() {
        vec![("-".to_string(), None)]
    } else {
        files.iter().map(|f| if f == "-" { ("-".to_string(), None) } else { (f.clone(), Some(path::resolve(&cwd, f))) }).collect()
    };
    let fast_inputs: Vec<Option<PathBuf>> = inputs.iter().map(|(_, p)| p.clone()).collect();
    let stdin_f = if inputs.iter().any(|(_, x)| x.is_none()) {
        io.fds[0].as_deref().and_then(|f| f.try_clone().ok())
    } else {
        None
    };
    let out_fd = match io.fds[1].as_deref() {
        Some(f) => f,
        None => return 1,
    };
    let mut out = BufWriter::with_capacity(64 * 1024, out_fd);

    // -s / --separate: treat each input file independently (reset line_no, ranges, $ EOF)
    if separate && inputs.len() > 1 {
        let mut stdin_opt = stdin_f;
        let mut exit_code = 0;
        let mut unterminated_out = false;
        for inp in inputs {
            reset_cmds(&mut cmds);
            let this_stdin = if inp.1.is_none() { stdin_opt.take() } else { None };
            let r = run_stream(&mut cmds, quiet, sep, binary, vec![inp], this_stdin, &mut out, cwd.clone(), io, false, &mut unterminated_out);
            match r {
                Ok(141) => return 141,
                Ok(c) if c != 0 => exit_code = c,
                Ok(_) => {}
                Err(e) => {
                    io.errf(format_args!("sed: {}\n", e));
                    exit_code = if e.starts_with("can't read ") { 2 } else { 1 };
                }
            }
        }
        let _ = out.flush();
        return exit_code;
    }

    let mut unterminated_out = false;
    let r = match try_fast_subst(&cmds, quiet, sep, binary, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false) {
        Some(res) => res,
        None => run_stream(&mut cmds, quiet, sep, binary, inputs, stdin_f, &mut out, cwd, io, false, &mut unterminated_out),
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            io.errf(format_args!("sed: {}\n", e));
            if e.starts_with("can't read ") { 2 } else { 1 }
        }
    }
}

#[cold]
#[inline(never)]
fn sed_cant_read(p: &std::path::Path, e: &std::io::Error) -> String {
    format!("can't read {}: {}", p.display(), crate::shell::io_err_text(e))
}

fn read_script_file(cwd: &PathBuf, f: &str) -> Result<String, String> {
    let p = path::resolve(cwd, f);
    std::fs::read_to_string(&p).map_err(|e| format!("couldn't open file {}: {}", f, crate::shell::io_err_text(&e)))
}
