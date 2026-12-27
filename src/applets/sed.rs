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
    posix_alts: Option<(usize, Vec<(FastRegex, Vec<usize>)>)>,
}

impl FastRegex {
    fn new(rust_pat: String, icase: bool, multiline: bool) -> Result<Self, String> {
        Self::new_with_alts(rust_pat, icase, multiline, None)
    }

    fn new_with_alts(
        rust_pat: String,
        icase: bool,
        multiline: bool,
        posix_alts: Option<(usize, Vec<(FastRegex, Vec<usize>)>)>,
    ) -> Result<Self, String> {
        let utf8 = RegexBuilder::new(&rust_pat)
            .case_insensitive(icase)
            .multi_line(multiline)
            .dot_matches_new_line(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { utf8, raw_pat: rust_pat, icase, multiline, bytes_re: OnceLock::new(), posix_alts })
    }

    #[inline]
    fn has_posix_alts(&self) -> bool {
        self.posix_alts.is_some()
    }

    fn caps_posix_at(&self, hay: &[u8], start: usize) -> Option<Vec<Option<(usize, usize)>>> {
        let (total_caps, ref alts) = *self.posix_alts.as_ref()?;
        let mut best: Option<Vec<Option<(usize, usize)>>> = None;
        let mut cand: Vec<Option<(usize, usize)>> = vec![None; total_caps];
        for (b, map) in alts {
            let re = b.pick(hay);
            let mut locs = re.capture_locations();
            let Some(m) = re.captures_read_at(&mut locs, hay, start) else {
                continue;
            };
            cand.fill(None);
            for (li, &gi) in map.iter().enumerate() {
                cand[gi] = locs.get(li);
            }
            let better = match &best {
                None => true,
                Some(bv) => {
                    let (bs, be) = bv[0].unwrap();
                    if m.start() != bs {
                        m.start() < bs
                    } else if m.end() != be {
                        m.end() > be
                    } else {
                        let n = total_caps.min(bv.len());
                        let mut res = false;
                        for g in 1..n {
                            match (cand[g], bv[g]) {
                                (Some((cs, ce)), Some((os, oe))) if ce - cs != oe - os => {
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
        if f.has_posix_alts() {
            return Ok(f.caps_posix_at(hay, start));
        }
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
pub(crate) fn has_backref(ere: &str) -> bool {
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
                if i < cs.len() && cs[i] == '^' {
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

/// Expand PCRE `\Q...\E` literal quoting (and stray `\E`) before handing a `-P` pattern
/// to Rust `regex` or `BackrefRegex`.
pub(crate) fn pcre_preprocess(pat: &str) -> String {
    if !pat.contains("\\Q") && !pat.contains("\\E") {
        return pat.to_string();
    }
    let cs: Vec<char> = pat.chars().collect();
    let mut out = String::with_capacity(pat.len());
    let mut i = 0usize;
    let mut in_br = false;
    while i < cs.len() {
        let c = cs[i];
        if c == '\\' && i + 1 < cs.len() {
            match cs[i + 1] {
                'Q' => {
                    i += 2;
                    while i < cs.len() {
                        if cs[i] == '\\' && i + 1 < cs.len() && cs[i + 1] == 'E' {
                            i += 2;
                            break;
                        }
                        let ch = cs[i];
                        let need_esc = if in_br {
                            matches!(ch, '\\' | ']' | '-' | '^' | '[')
                        } else {
                            matches!(ch, '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$')
                        };
                        if need_esc {
                            out.push('\\');
                        }
                        out.push(ch);
                        i += 1;
                    }
                    continue;
                }
                'E' => {
                    i += 2;
                    continue;
                }
                next => {
                    out.push('\\');
                    out.push(next);
                    i += 2;
                    continue;
                }
            }
        }
        if !in_br && c == '[' {
            in_br = true;
            out.push('[');
            i += 1;
            if i < cs.len() && cs[i] == '^' {
                out.push('^');
                i += 1;
            }
            if i < cs.len() && cs[i] == ']' {
                out.push(']');
                i += 1;
            }
            continue;
        }
        if in_br && c == ']' {
            in_br = false;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Returns `true` if `pat` contains an unescaped PCRE `\K` match-reset outside `[...]`.
pub(crate) fn has_pcre_reset_k(pat: &str) -> bool {
    if !pat.contains("\\K") {
        return false;
    }
    let cs: Vec<char> = pat.chars().collect();
    let mut i = 0usize;
    let mut in_br = false;
    while i < cs.len() {
        let c = cs[i];
        if !in_br {
            if c == '\\' && i + 1 < cs.len() {
                if cs[i + 1] == 'K' {
                    return true;
                }
                i += 2;
                continue;
            }
            if c == '[' {
                in_br = true;
                i += 1;
                if i < cs.len() && cs[i] == '^' { i += 1; }
                if i < cs.len() && cs[i] == ']' { i += 1; }
                continue;
            }
        } else if c == '\\' && i + 1 < cs.len() {
            i += 2;
            continue;
        } else if c == ']' {
            in_br = false;
        }
        i += 1;
    }
    false
}

#[derive(Clone)]
enum BrNode {
    Seq(Vec<BrNode>),
    Alt(Vec<BrNode>),
    Lit(char),
    RawByte(u8),
    Any,
    Class { neg: bool, ranges: Vec<(char, char)>, classes: Vec<PosixCls>, raw_bytes: Vec<u8> },
    AnchorStart,
    AnchorEnd,
    WordBound(bool), // true = \b, false = \B
    ResetStart,      // PCRE \K
    Group(usize, Box<BrNode>),
    Lookahead(bool, Box<BrNode>),
    Lookbehind(bool, Box<BrNode>),
    Backref(usize),
    Rep { node: Box<BrNode>, min: usize, max: Option<usize>, lazy: bool },
}

#[derive(Clone)]
struct BrClass {
    neg: bool,
    ranges: Vec<(char, char)>,
    classes: Vec<PosixCls>,
    /// Precomputed 128-bit ASCII match mask (already accounts for `neg` and `icase`).
    ascii_lo: u64,
    ascii_hi: u64,
    /// Precomputed 128-bit raw non-ASCII byte (`0x80..=0xFF`) membership bitmap (before `neg`).
    raw_lo: u64,
    raw_hi: u64,
}

impl BrClass {
    fn new(neg: bool, ranges: Vec<(char, char)>, classes: Vec<PosixCls>, raw_bytes: Vec<u8>, icase: bool) -> Self {
        let mut ascii_lo = 0u64;
        let mut ascii_hi = 0u64;
        for b in 0u8..128 {
            let ch = b as char;
            let mut hit = ranges.iter().any(|&(lo, hi)| {
                if icase {
                    let cl = ch.to_ascii_lowercase();
                    let lol = lo.to_ascii_lowercase();
                    let hil = hi.to_ascii_lowercase();
                    (cl >= lol && cl <= hil) || (ch >= lo && ch <= hi)
                } else {
                    ch >= lo && ch <= hi
                }
            });
            if !hit {
                hit = classes.iter().any(|c| c.matches(ch));
            }
            if hit != neg {
                if b < 64 {
                    ascii_lo |= 1u64 << b;
                } else {
                    ascii_hi |= 1u64 << (b - 64);
                }
            }
        }
        let mut raw_lo = 0u64;
        let mut raw_hi = 0u64;
        for b in raw_bytes {
            if b >= 128 {
                if b < 192 {
                    raw_lo |= 1u64 << (b - 128);
                } else {
                    raw_hi |= 1u64 << (b - 192);
                }
            }
        }
        Self { neg, ranges, classes, ascii_lo, ascii_hi, raw_lo, raw_hi }
    }

    #[inline]
    fn matches_ascii(&self, b: u8) -> bool {
        if b < 64 {
            ((self.ascii_lo >> b) & 1) != 0
        } else {
            ((self.ascii_hi >> (b - 64)) & 1) != 0
        }
    }

    #[inline]
    fn has_raw(&self) -> bool {
        (self.raw_lo | self.raw_hi) != 0
    }

    #[inline]
    fn matches_raw_byte(&self, b: u8) -> bool {
        if b < 192 {
            ((self.raw_lo >> (b - 128)) & 1) != 0
        } else {
            ((self.raw_hi >> (b - 192)) & 1) != 0
        }
    }
}

#[derive(Clone)]
enum BrInst {
    Lit(char),
    RawByte(u8),
    Any,
    Class(usize),
    AnchorStart,
    AnchorEnd,
    WordBound(bool),
    ResetStart,
    GroupStart(usize),
    GroupEnd(usize),
    Lookahead { want: bool, body: usize, after: usize },
    Lookbehind { want: bool, body: usize, after: usize, fixed_len: Option<usize> },
    Backref(usize),
    Jump(usize),
    Split(usize, usize),
    RepInit(usize),
    RepStep {
        slot: usize,
        min: usize,
        max: Option<usize>,
        lazy: bool,
        body: usize,
        exit: usize,
    },
    Match,
}

#[derive(Clone)]
pub(crate) struct BackrefRegex {
    prog: Vec<BrInst>,
    classes: Vec<BrClass>,
    num_groups: usize,
    num_reps: usize,
    icase: bool,
    multiline: bool,
    pcre: bool,
    anchored_start: bool,
    /// Optional exact literal anchored to the match start (at byte offset `-prefix_offset`,
    /// where `0` is a direct leading literal and `> 0` is a leading fixed-width positive lookbehind).
    prefix_lit: Option<(memchr::memmem::Finder<'static>, usize)>,
    /// Required exact literals that must appear in the haystack (sorted longest-first).
    /// `bool` is `true` if guaranteed at `>= start`, `false` if inside a positive lookbehind.
    req_finders: Vec<(memchr::memmem::Finder<'static>, bool)>,
}

fn br_fixed_byte_len(node: &BrNode, icase: bool) -> Option<usize> {
    match node {
        BrNode::Lit(c) => {
            if !icase || c.is_ascii() {
                Some(c.len_utf8())
            } else {
                None
            }
        }
        BrNode::RawByte(_) => Some(1),
        BrNode::Seq(items) => items.iter().try_fold(0usize, |acc, it| {
            acc.checked_add(br_fixed_byte_len(it, icase)?)
        }),
        BrNode::Alt(branches) => {
            let first = br_fixed_byte_len(branches.first()?, icase)?;
            for b in &branches[1..] {
                if br_fixed_byte_len(b, icase)? != first {
                    return None;
                }
            }
            Some(first)
        }
        BrNode::Group(_, inner) => br_fixed_byte_len(inner, icase),
        BrNode::Rep { node, min, max: Some(m), .. } if *min == *m => {
            br_fixed_byte_len(node, icase)?.checked_mul(*min)
        }
        BrNode::Class { neg: false, ranges, classes, raw_bytes }
            if (!ranges.is_empty() || !classes.is_empty() || !raw_bytes.is_empty())
                && ranges.iter().all(|&(_, hi)| hi <= '\x7f')
                && classes.iter().all(|c| {
                    matches!(c, PosixCls::Blank | PosixCls::Digit | PosixCls::Punct | PosixCls::Xdigit)
                }) =>
        {
            Some(1)
        }
        BrNode::AnchorStart
        | BrNode::AnchorEnd
        | BrNode::WordBound(_)
        | BrNode::ResetStart
        | BrNode::Lookahead(..)
        | BrNode::Lookbehind(..) => Some(0),
        _ => None,
    }
}

fn br_collect_prefix_bytes(node: &BrNode, out: &mut Vec<u8>) -> bool {
    match node {
        BrNode::Lit(c) => {
            let mut tmp = [0u8; 4];
            let s = c.encode_utf8(&mut tmp);
            if s == "\n" || s == "\r" {
                return false;
            }
            out.extend_from_slice(s.as_bytes());
            true
        }
        BrNode::RawByte(b) => {
            out.push(*b);
            true
        }
        BrNode::AnchorStart => out.is_empty(),
        BrNode::Group(_, inner) => br_collect_prefix_bytes(inner, out),
        BrNode::Seq(items) => {
            for it in items {
                if !br_collect_prefix_bytes(it, out) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

fn br_extract_prefix(root: &BrNode, icase: bool) -> Option<(memchr::memmem::Finder<'static>, usize)> {
    if icase {
        return None;
    }
    let mut direct = Vec::new();
    let _ = br_collect_prefix_bytes(root, &mut direct);
    if !direct.is_empty() {
        return Some((memchr::memmem::Finder::new(&direct).into_owned(), 0));
    }
    // Check leading positive fixed-length lookbehind, e.g. `(?<=bar)[0-9]+`.
    let first_non_anchor = match root {
        BrNode::Seq(items) => items.iter().find(|n| !matches!(n, BrNode::AnchorStart)),
        other => Some(other),
    };
    if let Some(BrNode::Lookbehind(true, inner)) = first_non_anchor {
        if let Some(flen) = br_fixed_byte_len(inner, false) {
            if flen > 0 {
                let mut lb_pre = Vec::new();
                let _ = br_collect_prefix_bytes(inner, &mut lb_pre);
                if !lb_pre.is_empty() {
                    return Some((memchr::memmem::Finder::new(&lb_pre).into_owned(), flen));
                }
            }
        }
    }
    None
}

fn br_collect_req_lits(node: &BrNode, in_lb: bool, cur: &mut Vec<u8>, out: &mut Vec<(Vec<u8>, bool)>) {
    let flush = |cur: &mut Vec<u8>, in_lb: bool, out: &mut Vec<(Vec<u8>, bool)>| {
        if !cur.is_empty() {
            out.push((std::mem::take(cur), !in_lb));
        }
    };
    match node {
        BrNode::Lit(c) => {
            let mut tmp = [0u8; 4];
            let s = c.encode_utf8(&mut tmp);
            if s == "\n" || s == "\r" {
                flush(cur, in_lb, out);
            } else {
                cur.extend_from_slice(s.as_bytes());
            }
        }
        BrNode::RawByte(b) => {
            cur.push(*b);
        }
        BrNode::Group(_, inner) => br_collect_req_lits(inner, in_lb, cur, out),
        BrNode::Seq(items) => {
            for it in items {
                br_collect_req_lits(it, in_lb, cur, out);
            }
        }
        BrNode::Lookahead(true, inner) => {
            flush(cur, in_lb, out);
            let mut sub = Vec::new();
            br_collect_req_lits(inner, in_lb, &mut sub, out);
            flush(&mut sub, in_lb, out);
        }
        BrNode::Lookbehind(true, inner) => {
            flush(cur, in_lb, out);
            let mut sub = Vec::new();
            br_collect_req_lits(inner, true, &mut sub, out);
            flush(&mut sub, true, out);
        }
        BrNode::Rep { node, min, .. } if *min >= 1 => {
            flush(cur, in_lb, out);
            let mut sub = Vec::new();
            br_collect_req_lits(node, in_lb, &mut sub, out);
            flush(&mut sub, in_lb, out);
        }
        _ => flush(cur, in_lb, out),
    }
}

fn br_extract_req_finders(root: &BrNode, icase: bool, pcre: bool) -> Vec<(memchr::memmem::Finder<'static>, bool)> {
    if icase {
        return Vec::new();
    }
    let mut cur = Vec::new();
    let mut raw = Vec::new();
    br_collect_req_lits(root, false, &mut cur, &mut raw);
    if !cur.is_empty() {
        raw.push((cur, true));
    }
    if !pcre {
        raw.retain(|(b, _)| b.len() >= 2);
    }
    raw.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    let mut dedup: Vec<(Vec<u8>, bool)> = Vec::new();
    for (bytes, from_start) in raw {
        if let Some(existing) = dedup.iter_mut().find(|(b, _)| *b == bytes) {
            existing.1 &= from_start;
        } else {
            dedup.push((bytes, from_start));
        }
    }
    dedup
        .into_iter()
        .take(4)
        .map(|(b, fs)| (memchr::memmem::Finder::new(&b).into_owned(), fs))
        .collect()
}

struct BrCompiler {
    prog: Vec<BrInst>,
    classes: Vec<BrClass>,
    num_reps: usize,
    icase: bool,
}

impl BrCompiler {
    fn compile(node: BrNode, num_groups: usize, icase: bool, multiline: bool, pcre: bool) -> BackrefRegex {
        let prefix_lit = br_extract_prefix(&node, icase);
        let req_finders = br_extract_req_finders(&node, icase, pcre);
        let mut c = Self { prog: Vec::new(), classes: Vec::new(), num_reps: 0, icase };
        c.emit(node);
        c.prog.push(BrInst::Match);
        let anchored_start = matches!(c.prog.first(), Some(BrInst::AnchorStart));
        BackrefRegex {
            prog: c.prog,
            classes: c.classes,
            num_groups,
            num_reps: c.num_reps,
            icase,
            multiline,
            pcre,
            anchored_start,
            prefix_lit,
            req_finders,
        }
    }

    fn emit(&mut self, node: BrNode) {
        match node {
            BrNode::Lit(ch) => self.prog.push(BrInst::Lit(ch)),
            BrNode::RawByte(b) => self.prog.push(BrInst::RawByte(b)),
            BrNode::Any => self.prog.push(BrInst::Any),
            BrNode::Class { neg, ranges, classes, raw_bytes } => {
                let id = self.classes.len();
                self.classes.push(BrClass::new(neg, ranges, classes, raw_bytes, self.icase));
                self.prog.push(BrInst::Class(id));
            }
            BrNode::AnchorStart => self.prog.push(BrInst::AnchorStart),
            BrNode::AnchorEnd => self.prog.push(BrInst::AnchorEnd),
            BrNode::WordBound(w) => self.prog.push(BrInst::WordBound(w)),
            BrNode::ResetStart => self.prog.push(BrInst::ResetStart),
            BrNode::Backref(idx) => self.prog.push(BrInst::Backref(idx)),
            BrNode::Group(idx, inner) => {
                self.prog.push(BrInst::GroupStart(idx));
                self.emit(*inner);
                self.prog.push(BrInst::GroupEnd(idx));
            }
            BrNode::Lookahead(want, inner) => {
                let la_pc = self.prog.len();
                self.prog.push(BrInst::Lookahead { want, body: 0, after: 0 });
                let body_pc = self.prog.len();
                self.emit(*inner);
                self.prog.push(BrInst::Match);
                let after_pc = self.prog.len();
                self.prog[la_pc] = BrInst::Lookahead { want, body: body_pc, after: after_pc };
            }
            BrNode::Lookbehind(want, inner) => {
                let fixed_len = br_fixed_byte_len(&inner, self.icase);
                let lb_pc = self.prog.len();
                self.prog.push(BrInst::Lookbehind { want, body: 0, after: 0, fixed_len });
                let body_pc = self.prog.len();
                self.emit(*inner);
                self.prog.push(BrInst::Match);
                let after_pc = self.prog.len();
                self.prog[lb_pc] = BrInst::Lookbehind { want, body: body_pc, after: after_pc, fixed_len };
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
            BrNode::Rep { node, min, max, lazy } => {
                let slot = self.num_reps;
                self.num_reps += 1;
                self.prog.push(BrInst::RepInit(slot));
                let step_pc = self.prog.len();
                self.prog.push(BrInst::RepStep { slot, min, max, lazy, body: 0, exit: 0 });
                let body_pc = self.prog.len();
                self.emit(*node);
                self.prog.push(BrInst::Jump(step_pc));
                let exit_pc = self.prog.len();
                self.prog[step_pc] = BrInst::RepStep { slot, min, max, lazy, body: body_pc, exit: exit_pc };
            }
        }
    }
}

struct BrParser {
    cs: Vec<char>,
    pos: usize,
    groups: usize,
    depth: usize,
    pcre: bool,
}

impl BrParser {
    fn parse(ere: &str, mut icase: bool, multiline: bool, pcre: bool) -> Result<BackrefRegex, String> {
        let mut src = ere;
        if pcre {
            while let Some(rest) = src.strip_prefix("(?i)") {
                icase = true;
                src = rest;
            }
        }
        let mut p = Self { cs: src.chars().collect(), pos: 0, groups: 0, depth: 0, pcre };
        let root = p.parse_alt()?;
        if p.pos < p.cs.len() {
            return Err("unmatched ')'".into());
        }
        Ok(BrCompiler::compile(root, p.groups, icase, multiline, pcre))
    }

    fn parse_hex_escape(&mut self) -> Result<char, String> {
        if self.pos < self.cs.len() && self.cs[self.pos] == '{' {
            self.pos += 1;
            let start = self.pos;
            let mut val: u32 = 0;
            while self.pos < self.cs.len() && self.cs[self.pos] != '}' {
                let d = self.cs[self.pos].to_digit(16).ok_or_else(|| "invalid hex escape".to_string())?;
                val = val.checked_mul(16).and_then(|v| v.checked_add(d)).ok_or_else(|| "hex escape out of range".to_string())?;
                self.pos += 1;
            }
            if self.pos == start || self.pos >= self.cs.len() || self.cs[self.pos] != '}' {
                return Err("unterminated \\x{...} escape".into());
            }
            self.pos += 1;
            return char::from_u32(val).ok_or_else(|| "invalid Unicode code point in \\x{...}".into());
        }
        let mut val: u32 = 0;
        let mut k = 0;
        while k < 2 && self.pos < self.cs.len() {
            let Some(d) = self.cs[self.pos].to_digit(16) else { break };
            val = val * 16 + d;
            self.pos += 1;
            k += 1;
        }
        Ok(char::from_u32(val).unwrap_or('\0'))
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
                let (min, max) = match self.cs[self.pos] {
                    '*' => {
                        self.pos += 1;
                        (0, None)
                    }
                    '+' => {
                        self.pos += 1;
                        (1, None)
                    }
                    '?' => {
                        self.pos += 1;
                        (0, Some(1))
                    }
                    '{' => {
                        if let Some((min, max, next_pos)) = self.try_parse_brace() {
                            self.pos = next_pos;
                            (min, max)
                        } else {
                            break;
                        }
                    }
                    _ => break,
                };
                let mut lazy = false;
                if self.pcre && self.pos < self.cs.len() {
                    if self.cs[self.pos] == '?' {
                        lazy = true;
                        self.pos += 1;
                    } else if self.cs[self.pos] == '+' {
                        return Err("possessive quantifiers are not supported".into());
                    }
                }
                atom = BrNode::Rep { node: Box::new(atom), min, max, lazy };
                if self.pcre {
                    break;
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
                if self.pcre && self.pos < self.cs.len() && self.cs[self.pos] == '?' {
                    let kind = self.cs.get(self.pos + 1).copied();
                    match kind {
                        Some(':') => {
                            self.pos += 2;
                            let inner = self.parse_alt()?;
                            if self.pos >= self.cs.len() || self.cs[self.pos] != ')' {
                                return Err("unmatched '('".into());
                            }
                            self.pos += 1;
                            return Ok(inner);
                        }
                        Some('=') | Some('!') => {
                            let want = kind == Some('=');
                            self.pos += 2;
                            let inner = self.parse_alt()?;
                            if self.pos >= self.cs.len() || self.cs[self.pos] != ')' {
                                return Err("unmatched '('".into());
                            }
                            self.pos += 1;
                            return Ok(BrNode::Lookahead(want, Box::new(inner)));
                        }
                        Some('<') => {
                            let lb_kind = self.cs.get(self.pos + 2).copied();
                            if matches!(lb_kind, Some('=') | Some('!')) {
                                let want = lb_kind == Some('=');
                                self.pos += 3;
                                let inner = self.parse_alt()?;
                                if self.pos >= self.cs.len() || self.cs[self.pos] != ')' {
                                    return Err("unmatched '('".into());
                                }
                                self.pos += 1;
                                return Ok(BrNode::Lookbehind(want, Box::new(inner)));
                            }
                            return Err("unsupported PCRE group syntax".into());
                        }
                        _ => return Err("unsupported PCRE group syntax".into()),
                    }
                }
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
                    'd' => if self.pcre {
                        Ok(BrNode::Class { neg: false, ranges: vec![('0', '9')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Digit], raw_bytes: vec![] })
                    },
                    'D' => if self.pcre {
                        Ok(BrNode::Class { neg: true, ranges: vec![('0', '9')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Digit], raw_bytes: vec![] })
                    },
                    'w' => if self.pcre {
                        Ok(BrNode::Class { neg: false, ranges: vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Word], raw_bytes: vec![] })
                    },
                    'W' => if self.pcre {
                        Ok(BrNode::Class { neg: true, ranges: vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Word], raw_bytes: vec![] })
                    },
                    's' => if self.pcre {
                        Ok(BrNode::Class { neg: false, ranges: vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r'), ('\x0c', '\x0c')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: false, ranges: vec![], classes: vec![PosixCls::Space], raw_bytes: vec![] })
                    },
                    'S' => if self.pcre {
                        Ok(BrNode::Class { neg: true, ranges: vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r'), ('\x0c', '\x0c')], classes: vec![], raw_bytes: vec![] })
                    } else {
                        Ok(BrNode::Class { neg: true, ranges: vec![], classes: vec![PosixCls::Space], raw_bytes: vec![] })
                    },
                    't' if self.pcre => Ok(BrNode::Lit('\t')),
                    'n' if self.pcre => Ok(BrNode::Lit('\n')),
                    'r' if self.pcre => Ok(BrNode::Lit('\r')),
                    'x' if self.pcre => Ok(BrNode::Lit(self.parse_hex_escape()?)),
                    'K' if self.pcre => Ok(BrNode::ResetStart),
                    other if other == crate::shell::RAW_BYTE_ESC => {
                        if self.pos < self.cs.len() && (0x10FF7F..=0x10FFFF).contains(&(self.cs[self.pos] as u32)) {
                            let nx = self.cs[self.pos];
                            self.pos += 1;
                            Ok(BrNode::Lit(nx))
                        } else {
                            Ok(BrNode::Lit(other))
                        }
                    }
                    other if (0x10FF80..=0x10FFFF).contains(&(other as u32)) => {
                        Ok(BrNode::RawByte((other as u32 - crate::shell::RAW_BYTE_BASE) as u8))
                    }
                    other => Ok(BrNode::Lit(other)),
                }
            }
            other if other == crate::shell::RAW_BYTE_ESC => {
                if self.pos < self.cs.len() && (0x10FF7F..=0x10FFFF).contains(&(self.cs[self.pos] as u32)) {
                    let nx = self.cs[self.pos];
                    self.pos += 1;
                    Ok(BrNode::Lit(nx))
                } else {
                    Ok(BrNode::Lit(other))
                }
            }
            other if (0x10FF80..=0x10FFFF).contains(&(other as u32)) => {
                Ok(BrNode::RawByte((other as u32 - crate::shell::RAW_BYTE_BASE) as u8))
            }
            other => Ok(BrNode::Lit(other)),
        }
    }

    fn read_bracket_atom(&mut self) -> Result<Result<char, u8>, String> {
        let c = self.cs[self.pos];
        if c == crate::shell::RAW_BYTE_ESC {
            if self.pos + 1 < self.cs.len() && (0x10FF7F..=0x10FFFF).contains(&(self.cs[self.pos + 1] as u32)) {
                let nx = self.cs[self.pos + 1];
                self.pos += 2;
                return Ok(Ok(nx));
            }
            self.pos += 1;
            return Ok(Ok(c));
        }
        if (0x10FF80..=0x10FFFF).contains(&(c as u32)) {
            self.pos += 1;
            return Ok(Err((c as u32 - crate::shell::RAW_BYTE_BASE) as u8));
        }
        if c == '\\' && self.pos + 1 < self.cs.len() {
            let esc = self.cs[self.pos + 1];
            if esc == crate::shell::RAW_BYTE_ESC
                && self.pos + 2 < self.cs.len()
                && (0x10FF7F..=0x10FFFF).contains(&(self.cs[self.pos + 2] as u32))
            {
                let nx = self.cs[self.pos + 2];
                self.pos += 3;
                return Ok(Ok(nx));
            }
            if (0x10FF80..=0x10FFFF).contains(&(esc as u32)) {
                self.pos += 2;
                return Ok(Err((esc as u32 - crate::shell::RAW_BYTE_BASE) as u8));
            }
            self.pos += 2;
            if self.pcre {
                let ch = match esc {
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    'x' => self.parse_hex_escape()?,
                    other => other,
                };
                return Ok(Ok(ch));
            }
            return Ok(Ok(esc));
        }
        self.pos += 1;
        Ok(Ok(c))
    }

    fn parse_bracket(&mut self) -> Result<BrNode, String> {
        let mut neg = false;
        if self.pos < self.cs.len() && self.cs[self.pos] == '^' {
            neg = true;
            self.pos += 1;
        }
        let mut ranges = Vec::new();
        let mut classes = Vec::new();
        let mut raw_bytes = Vec::new();
        let mut first = true;
        while self.pos < self.cs.len() {
            let c = self.cs[self.pos];
            if c == ']' && !first {
                self.pos += 1;
                return Ok(BrNode::Class { neg, ranges, classes, raw_bytes });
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
            let start_atom = self.read_bracket_atom()?;
            if self.pos + 1 < self.cs.len() && self.cs[self.pos] == '-' && self.cs[self.pos + 1] != ']' {
                self.pos += 1;
                let end_atom = self.read_bracket_atom()?;
                match (start_atom, end_atom) {
                    (Ok(lo), Ok(hi)) => ranges.push((lo, hi)),
                    (Err(lo), Err(hi)) => {
                        for b in lo..=hi {
                            raw_bytes.push(b);
                        }
                    }
                    (a, b) => {
                        match a {
                            Ok(ch) => ranges.push((ch, ch)),
                            Err(rb) => raw_bytes.push(rb),
                        }
                        match b {
                            Ok(ch) => ranges.push((ch, ch)),
                            Err(rb) => raw_bytes.push(rb),
                        }
                    }
                }
            } else {
                match start_atom {
                    Ok(ch) => ranges.push((ch, ch)),
                    Err(rb) => raw_bytes.push(rb),
                }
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
fn prev_is_word(hay: &[u8], pos: usize, ascii_only: bool) -> bool {
    if pos == 0 {
        return false;
    }
    let b = hay[pos - 1];
    if b < 0x80 {
        return b.is_ascii_alphanumeric() || b == b'_';
    }
    if ascii_only {
        return false;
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
fn cur_is_word(hay: &[u8], pos: usize, ascii_only: bool) -> bool {
    if ascii_only {
        return hay.get(pos).is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_');
    }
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
    ResetStart(Option<usize>),
}

#[derive(Clone, Copy)]
struct BrChoice {
    pc: usize,
    pos: usize,
    trail_len: usize,
}

#[derive(Default)]
struct BrFrame {
    caps: Vec<Option<(usize, usize)>>,
    cap_starts: Vec<usize>,
    reps: Vec<usize>,
    rep_pos: Vec<usize>,
    trail: Vec<BrUndo>,
    choices: Vec<BrChoice>,
    best_caps: Vec<Option<(usize, usize)>>,
    reset_start: Option<usize>,
    best_reset_start: Option<usize>,
}

struct BrFrameGuard(Option<BrFrame>);

thread_local! {
    static BR_FRAME_POOL: std::cell::Cell<Vec<BrFrame>> = const { std::cell::Cell::new(Vec::new()) };
}

impl BrFrameGuard {
    #[inline]
    fn take(ncaps: usize, nreps: usize) -> Self {
        let mut frame = BR_FRAME_POOL.with(|c| {
            let mut pool = c.take();
            let f = pool.pop();
            c.set(pool);
            f
        }).unwrap_or_default();
        frame.caps.resize(ncaps, None);
        frame.cap_starts.resize(ncaps, 0);
        frame.reps.resize(nreps, 0);
        frame.rep_pos.resize(nreps, usize::MAX);
        Self(Some(frame))
    }
    #[inline]
    fn get_mut(&mut self) -> &mut BrFrame {
        self.0.as_mut().unwrap()
    }
}

impl Drop for BrFrameGuard {
    #[inline]
    fn drop(&mut self) {
        if let Some(frame) = self.0.take() {
            BR_FRAME_POOL.with(|c| {
                let mut pool = c.take();
                if pool.len() < 8 {
                    pool.push(frame);
                }
                c.set(pool);
            });
        }
    }
}

impl BackrefRegex {
    pub(crate) fn compile_ere(ere: &str, icase: bool, multiline: bool, pcre: bool) -> Result<Self, String> {
        BrParser::parse(ere, icase, multiline, pcre)
    }

    #[inline]
    pub(crate) fn best_req_finder(&self) -> Option<&memchr::memmem::Finder<'static>> {
        self.req_finders
            .first()
            .map(|(f, _)| f)
            .or_else(|| self.prefix_lit.as_ref().map(|(f, _)| f))
    }

    #[inline]
    fn check_req_finders(&self, hay: &[u8], start: usize) -> bool {
        for (finder, from_start) in &self.req_finders {
            let slice = if *from_start { &hay[start..] } else { hay };
            if finder.find(slice).is_none() {
                return false;
            }
        }
        true
    }

    pub(crate) fn find_span_at(&self, hay: &[u8], start: usize, word: bool, longest: bool) -> Result<Option<(usize, usize)>, String> {
        if start > hay.len() {
            return Ok(None);
        }
        if self.anchored_start && !self.multiline && start > 0 {
            return Ok(None);
        }
        if !self.check_req_finders(hay, start) {
            return Ok(None);
        }
        let mut steps = 0usize;
        let ncaps = self.num_groups + 1;
        let want_longest = longest && !self.pcre;

        if self.anchored_start && !self.multiline {
            if let Some((ref pf, 0)) = self.prefix_lit {
                if !hay.starts_with(pf.needle()) {
                    return Ok(None);
                }
            }
            if word && prev_is_word(hay, 0, self.pcre) {
                return Ok(None);
            }
            let mut fg = BrFrameGuard::take(ncaps, self.num_reps);
            let f = fg.get_mut();
            return Ok(self.exec_at(hay, 0, 0, None, word, want_longest, false, &mut steps, f)?.map(|end| (f.reset_start.unwrap_or(0), end)));
        }

        let mut fg = BrFrameGuard::take(ncaps, self.num_reps);
        let f = fg.get_mut();

        if let Some((ref pf, off)) = self.prefix_lit {
            let mut search = start.saturating_sub(off);
            while search <= hay.len() {
                let Some(rel) = pf.find(&hay[search..]) else {
                    return Ok(None);
                };
                let hit = search + rel;
                search = hit + 1;
                let pos = hit + off;
                if pos < start {
                    continue;
                }
                if pos > hay.len() {
                    return Ok(None);
                }
                if (!self.anchored_start || pos == 0 || (self.multiline && hay[pos - 1] == b'\n'))
                    && (!word || !prev_is_word(hay, pos, self.pcre))
                {
                    if let Some(end) = self.exec_at(hay, pos, 0, None, word, want_longest, false, &mut steps, f)? {
                        return Ok(Some((f.reset_start.unwrap_or(pos), end)));
                    }
                }
            }
            return Ok(None);
        }

        let mut pos = start;
        loop {
            if (!self.anchored_start || pos == 0 || (self.multiline && hay[pos - 1] == b'\n'))
                && (!word || !prev_is_word(hay, pos, self.pcre))
            {
                if let Some(end) = self.exec_at(hay, pos, 0, None, word, want_longest, false, &mut steps, f)? {
                    return Ok(Some((f.reset_start.unwrap_or(pos), end)));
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

    pub(crate) fn matches_full(&self, hay: &[u8]) -> Result<bool, String> {
        if !self.check_req_finders(hay, 0) {
            return Ok(false);
        }
        if let Some((ref pf, 0)) = self.prefix_lit {
            if !hay.starts_with(pf.needle()) {
                return Ok(false);
            }
        }
        let mut steps = 0usize;
        let ncaps = self.num_groups + 1;
        let mut fg = BrFrameGuard::take(ncaps, self.num_reps);
        let f = fg.get_mut();
        Ok(self.exec_at(hay, 0, 0, Some(hay.len()), false, false, false, &mut steps, f)?.is_some())
    }

    /// Iterative heap-backed backtracking VM for patterns with `\1..\9` or PCRE lookaround.
    /// Uses O(1) native call stack regardless of input line length and reports an explicit
    /// error when the backtracking step budget (2,000,000 steps) is exceeded.
    fn find_at(&self, hay: &[u8], start: usize) -> Result<Option<Vec<Option<(usize, usize)>>>, String> {
        if start > hay.len() {
            return Ok(None);
        }
        if self.anchored_start && !self.multiline && start > 0 {
            return Ok(None);
        }
        if !self.check_req_finders(hay, start) {
            return Ok(None);
        }
        let mut steps = 0usize;
        let ncaps = self.num_groups + 1;
        let mut fg = BrFrameGuard::take(ncaps, self.num_reps);
        let f = fg.get_mut();

        if self.anchored_start && !self.multiline {
            if let Some((ref pf, 0)) = self.prefix_lit {
                if !hay.starts_with(pf.needle()) {
                    return Ok(None);
                }
            }
            if let Some(end) = self.exec_at(hay, 0, 0, None, false, !self.pcre, false, &mut steps, f)? {
                let mut out = f.caps.clone();
                out[0] = Some((0, end));
                return Ok(Some(out));
            }
            return Ok(None);
        }

        if let Some((ref pf, off)) = self.prefix_lit {
            let mut search = start.saturating_sub(off);
            while search <= hay.len() {
                let Some(rel) = pf.find(&hay[search..]) else {
                    return Ok(None);
                };
                let hit = search + rel;
                search = hit + 1;
                let pos = hit + off;
                if pos < start {
                    continue;
                }
                if pos > hay.len() {
                    return Ok(None);
                }
                if !self.anchored_start || pos == 0 || hay[pos - 1] == b'\n' {
                    if let Some(end) = self.exec_at(hay, pos, 0, None, false, !self.pcre, false, &mut steps, f)? {
                        let mut out = f.caps.clone();
                        out[0] = Some((pos, end));
                        return Ok(Some(out));
                    }
                }
            }
            return Ok(None);
        }

        let mut pos = start;
        loop {
            if !self.anchored_start || pos == 0 || hay[pos - 1] == b'\n' {
                if let Some(end) = self.exec_at(hay, pos, 0, None, false, !self.pcre, false, &mut steps, f)? {
                    let mut out = f.caps.clone();
                    out[0] = Some((pos, end));
                    return Ok(Some(out));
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
        start_pc: usize,
        require_end_at: Option<usize>,
        require_word_end: bool,
        longest: bool,
        preserve_caps: bool,
        steps: &mut usize,
        f: &mut BrFrame,
    ) -> Result<Option<usize>, String> {
        if !preserve_caps {
            f.caps.fill(None);
            f.cap_starts.fill(0);
        }
        f.reps.fill(0);
        f.rep_pos.fill(usize::MAX);
        f.trail.clear();
        f.choices.clear();
        f.reset_start = None;
        f.best_reset_start = None;

        let mut pc = start_pc;
        let mut pos = start_pos;
        let mut best_end: Option<usize> = None;
        f.best_caps.clear();

        loop {
            *steps += 1;
            if *steps >= BACKREF_STEP_LIMIT {
                return Err("regular expression backtracking limit exceeded".into());
            }
            let prune = require_end_at.is_some_and(|end| pos > end);
            if !prune {
                match self.prog[pc] {
                    BrInst::Match => {
                        if require_end_at.map_or(true, |end| pos == end)
                            && (!require_word_end || !cur_is_word(hay, pos, self.pcre))
                        {
                            if !longest {
                                return Ok(Some(pos));
                            }
                            if best_end.map_or(true, |be| pos > be) {
                                best_end = Some(pos);
                                f.best_caps.clear();
                                f.best_caps.extend_from_slice(&f.caps);
                                f.best_reset_start = f.reset_start;
                            }
                        }
                    }
                    BrInst::Jump(t) => {
                        pc = t;
                        continue;
                    }
                    BrInst::Split(a, b) => {
                        f.choices.push(BrChoice { pc: b, pos, trail_len: f.trail.len() });
                        pc = a;
                        continue;
                    }
                    BrInst::RepInit(slot) => {
                        f.trail.push(BrUndo::Rep(slot, f.reps[slot], f.rep_pos[slot]));
                        f.reps[slot] = 0;
                        f.rep_pos[slot] = usize::MAX;
                        pc += 1;
                        continue;
                    }
                    BrInst::RepStep { slot, min, max, lazy, body, exit } => {
                        let count = f.reps[slot];
                        // Fast tight loop for terminal greedy ASCII character-class runs (`[0-9]+`, `[a-z]*`, etc.).
                        if count == 0
                            && !lazy
                            && max.is_none()
                            && !require_word_end
                            && require_end_at.is_none()
                            && matches!(self.prog.get(body + 1), Some(BrInst::Jump(j)) if *j == pc)
                            && matches!(self.prog.get(exit), Some(BrInst::Match))
                        {
                            if let Some(&BrInst::Class(cid)) = self.prog.get(body) {
                                let cls = &self.classes[cid];
                                let mut p = pos;
                                let mut n = 0usize;
                                while p < hay.len() {
                                    let b0 = hay[p];
                                    if b0 >= 0x80 {
                                        break;
                                    }
                                    if cls.matches_ascii(b0) {
                                        p += 1;
                                        n += 1;
                                    } else {
                                        break;
                                    }
                                }
                                // Only take the direct jump if the run stopped at EOF or an ASCII non-match
                                // (if a non-ASCII byte was hit, fall through to the general Unicode loop).
                                if p == hay.len() || hay[p] < 0x80 {
                                    if n >= min {
                                        pos = p;
                                        pc = exit;
                                        continue;
                                    } else if let Some(ch) = f.choices.pop() {
                                        while f.trail.len() > ch.trail_len {
                                            match f.trail.pop().unwrap() {
                                                BrUndo::CapStart(i, v) => f.cap_starts[i] = v,
                                                BrUndo::Cap(i, v) => f.caps[i] = v,
                                                BrUndo::Rep(s, c, p) => {
                                                    f.reps[s] = c;
                                                    f.rep_pos[s] = p;
                                                }
                                                BrUndo::ResetStart(v) => f.reset_start = v,
                                            }
                                        }
                                        pc = ch.pc;
                                        pos = ch.pos;
                                        continue;
                                    } else {
                                        if let Some(be) = best_end {
                                            f.caps.copy_from_slice(&f.best_caps);
                                            f.reset_start = f.best_reset_start;
                                            return Ok(Some(be));
                                        }
                                        return Ok(None);
                                    }
                                }
                            }
                        }
                        // SIMD fast-skip/jump for `.*` / `.+` immediately followed by `\1..\9` or ASCII literal.
                        if count == 0
                            && !self.icase
                            && max.is_none()
                            && min <= 1
                            && matches!(self.prog.get(body), Some(BrInst::Any))
                            && matches!(self.prog.get(body + 1), Some(BrInst::Jump(j)) if *j == pc)
                        {
                            let search_start = if min == 0 {
                                Some(pos)
                            } else {
                                next_unit(hay, pos).map(|(_, adv)| pos + adv)
                            };
                            if let Some(ss) = search_start {
                                match self.prog.get(exit) {
                                    Some(&BrInst::Backref(idx)) => {
                                        if let Some(Some((gs, ge))) = f.caps.get(idx).copied() {
                                            let cap = &hay[gs..ge];
                                            if !cap.is_empty() {
                                                let direct_match = matches!(self.prog.get(exit + 1), Some(BrInst::Match))
                                                    && require_end_at.is_none()
                                                    && !require_word_end
                                                    && !longest;
                                                if direct_match {
                                                    let hit = if lazy {
                                                        memchr::memmem::find(&hay[ss..], cap)
                                                    } else {
                                                        memchr::memmem::rfind(&hay[ss..], cap)
                                                    };
                                                    if let Some(rel) = hit {
                                                        pos = ss + rel + cap.len();
                                                        pc = exit + 1;
                                                        continue;
                                                    }
                                                } else if memchr::memmem::find(&hay[ss..], cap).is_some() {
                                                    // exists: fall through to normal loop
                                                } else {
                                                    // impossible to match `\idx` anywhere ahead: prune immediately
                                                    // (fall through to choice pop)
                                                    // jump straight past RepStep block
                                                    if let Some(ch) = f.choices.pop() {
                                                        while f.trail.len() > ch.trail_len {
                                                            match f.trail.pop().unwrap() {
                                                                BrUndo::CapStart(i, v) => f.cap_starts[i] = v,
                                                                BrUndo::Cap(i, v) => f.caps[i] = v,
                                                                BrUndo::Rep(s, c, p) => {
                                                                    f.reps[s] = c;
                                                                    f.rep_pos[s] = p;
                                                                }
                                                                BrUndo::ResetStart(v) => f.reset_start = v,
                                                            }
                                                        }
                                                        pc = ch.pc;
                                                        pos = ch.pos;
                                                        continue;
                                                    } else {
                                                        if let Some(be) = best_end {
                                                            f.caps.copy_from_slice(&f.best_caps);
                                                            f.reset_start = f.best_reset_start;
                                                            return Ok(Some(be));
                                                        }
                                                        return Ok(None);
                                                    }
                                                }
                                                if direct_match {
                                                    // No match found in direct_match mode: fail immediately
                                                    if let Some(ch) = f.choices.pop() {
                                                        while f.trail.len() > ch.trail_len {
                                                            match f.trail.pop().unwrap() {
                                                                BrUndo::CapStart(i, v) => f.cap_starts[i] = v,
                                                                BrUndo::Cap(i, v) => f.caps[i] = v,
                                                                BrUndo::Rep(s, c, p) => {
                                                                    f.reps[s] = c;
                                                                    f.rep_pos[s] = p;
                                                                }
                                                                BrUndo::ResetStart(v) => f.reset_start = v,
                                                            }
                                                        }
                                                        pc = ch.pc;
                                                        pos = ch.pos;
                                                        continue;
                                                    } else {
                                                        if let Some(be) = best_end {
                                                            f.caps.copy_from_slice(&f.best_caps);
                                                            f.reset_start = f.best_reset_start;
                                                            return Ok(Some(be));
                                                        }
                                                        return Ok(None);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Some(&BrInst::Lit(ch)) if ch.is_ascii() => {
                                        if memchr::memchr(ch as u8, &hay[ss..]).is_none() {
                                            if let Some(ch) = f.choices.pop() {
                                                while f.trail.len() > ch.trail_len {
                                                    match f.trail.pop().unwrap() {
                                                        BrUndo::CapStart(i, v) => f.cap_starts[i] = v,
                                                        BrUndo::Cap(i, v) => f.caps[i] = v,
                                                        BrUndo::Rep(s, c, p) => {
                                                            f.reps[s] = c;
                                                            f.rep_pos[s] = p;
                                                        }
                                                        BrUndo::ResetStart(v) => f.reset_start = v,
                                                    }
                                                }
                                                pc = ch.pc;
                                                pos = ch.pos;
                                                continue;
                                            } else {
                                                if let Some(be) = best_end {
                                                    f.caps.copy_from_slice(&f.best_caps);
                                                    f.reset_start = f.best_reset_start;
                                                    return Ok(Some(be));
                                                }
                                                return Ok(None);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if !(count > min && pos == f.rep_pos[slot]) {
                            let can_more = max.map_or(true, |m| count < m);
                            let can_stop = count >= min;
                            if can_more && can_stop {
                                if lazy {
                                    f.trail.push(BrUndo::Rep(slot, count, f.rep_pos[slot]));
                                    f.reps[slot] = count + 1;
                                    f.rep_pos[slot] = pos;
                                    f.choices.push(BrChoice { pc: body, pos, trail_len: f.trail.len() });
                                    pc = exit;
                                } else {
                                    f.choices.push(BrChoice { pc: exit, pos, trail_len: f.trail.len() });
                                    f.trail.push(BrUndo::Rep(slot, count, f.rep_pos[slot]));
                                    f.reps[slot] = count + 1;
                                    f.rep_pos[slot] = pos;
                                    pc = body;
                                }
                                continue;
                            } else if can_more {
                                f.trail.push(BrUndo::Rep(slot, count, f.rep_pos[slot]));
                                f.reps[slot] = count + 1;
                                f.rep_pos[slot] = pos;
                                pc = body;
                                continue;
                            } else if can_stop {
                                pc = exit;
                                continue;
                            }
                        }
                    }
                    BrInst::GroupStart(idx) => {
                        f.trail.push(BrUndo::CapStart(idx, f.cap_starts[idx]));
                        f.cap_starts[idx] = pos;
                        pc += 1;
                        continue;
                    }
                    BrInst::GroupEnd(idx) => {
                        f.trail.push(BrUndo::Cap(idx, f.caps[idx]));
                        f.caps[idx] = Some((f.cap_starts[idx], pos));
                        pc += 1;
                        continue;
                    }
                    BrInst::Lookahead { want, body, after } => {
                        let mut sub_fg = BrFrameGuard::take(f.caps.len(), self.num_reps);
                        let sub = sub_fg.get_mut();
                        if self.num_groups > 0 {
                            sub.caps.copy_from_slice(&f.caps);
                            sub.cap_starts.copy_from_slice(&f.cap_starts);
                        }
                        let matched = self.exec_at(hay, pos, body, None, false, false, true, steps, sub)?.is_some();
                        if matched == want {
                            if want && self.num_groups > 0 {
                                for idx in 1..f.caps.len() {
                                    if sub.caps[idx] != f.caps[idx] {
                                        f.trail.push(BrUndo::Cap(idx, f.caps[idx]));
                                        f.caps[idx] = sub.caps[idx];
                                    }
                                    if sub.cap_starts[idx] != f.cap_starts[idx] {
                                        f.trail.push(BrUndo::CapStart(idx, f.cap_starts[idx]));
                                        f.cap_starts[idx] = sub.cap_starts[idx];
                                    }
                                }
                            }
                            pc = after;
                            continue;
                        }
                    }
                    BrInst::Lookbehind { want, body, after, fixed_len } => {
                        let mut sub_fg = BrFrameGuard::take(f.caps.len(), self.num_reps);
                        let sub = sub_fg.get_mut();
                        let matched = if let Some(flen) = fixed_len {
                            if pos >= flen && (pos - flen == 0 || (hay[pos - flen] & 0xC0) != 0x80) {
                                if self.num_groups > 0 {
                                    sub.caps.copy_from_slice(&f.caps);
                                    sub.cap_starts.copy_from_slice(&f.cap_starts);
                                }
                                self.exec_at(hay, pos - flen, body, Some(pos), false, false, true, steps, sub)?.is_some()
                            } else {
                                false
                            }
                        } else {
                            let mut hit = false;
                            let mut cand = pos;
                            loop {
                                if cand == 0 || cand == hay.len() || (hay[cand] & 0xC0) != 0x80 {
                                    if self.num_groups > 0 {
                                        sub.caps.copy_from_slice(&f.caps);
                                        sub.cap_starts.copy_from_slice(&f.cap_starts);
                                    }
                                    if self.exec_at(hay, cand, body, Some(pos), false, false, true, steps, sub)?.is_some() {
                                        hit = true;
                                        break;
                                    }
                                }
                                if cand == 0 {
                                    break;
                                }
                                cand -= 1;
                            }
                            hit
                        };
                        if matched == want {
                            if want && self.num_groups > 0 {
                                for idx in 1..f.caps.len() {
                                    if sub.caps[idx] != f.caps[idx] {
                                        f.trail.push(BrUndo::Cap(idx, f.caps[idx]));
                                        f.caps[idx] = sub.caps[idx];
                                    }
                                    if sub.cap_starts[idx] != f.cap_starts[idx] {
                                        f.trail.push(BrUndo::CapStart(idx, f.cap_starts[idx]));
                                        f.cap_starts[idx] = sub.cap_starts[idx];
                                    }
                                }
                            }
                            pc = after;
                            continue;
                        }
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
                        let is_b = prev_is_word(hay, pos, self.pcre) != cur_is_word(hay, pos, self.pcre);
                        if is_b == want {
                            pc += 1;
                            continue;
                        }
                    }
                    BrInst::ResetStart => {
                        f.trail.push(BrUndo::ResetStart(f.reset_start));
                        f.reset_start = Some(pos);
                        pc += 1;
                        continue;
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
                    BrInst::RawByte(b) => {
                        if pos < hay.len() && hay[pos] == b {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    BrInst::Class(cid) => {
                        if pos < hay.len() {
                            let b0 = hay[pos];
                            let cls = &self.classes[cid];
                            if b0 < 0x80 {
                                if cls.matches_ascii(b0) {
                                    pos += 1;
                                    pc += 1;
                                    continue;
                                }
                            } else {
                                let raw_hit = cls.has_raw() && cls.matches_raw_byte(b0);
                                if raw_hit && !cls.neg {
                                    pos += 1;
                                    pc += 1;
                                    continue;
                                }
                                if !(raw_hit && cls.neg) {
                                    if let Some((ch, adv)) = next_unit(hay, pos) {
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
                            }
                        }
                    }
                    BrInst::Backref(idx) => {
                        if let Some(Some((gs, ge))) = f.caps.get(idx).copied() {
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
            }
            if let Some(ch) = f.choices.pop() {
                while f.trail.len() > ch.trail_len {
                    match f.trail.pop().unwrap() {
                        BrUndo::CapStart(i, v) => f.cap_starts[i] = v,
                        BrUndo::Cap(i, v) => f.caps[i] = v,
                        BrUndo::Rep(s, c, p) => {
                            f.reps[s] = c;
                            f.rep_pos[s] = p;
                        }
                        BrUndo::ResetStart(v) => f.reset_start = v,
                    }
                }
                pc = ch.pc;
                pos = ch.pos;
            } else {
                if let Some(be) = best_end {
                    f.caps.copy_from_slice(&f.best_caps);
                    f.reset_start = f.best_reset_start;
                    return Ok(Some(be));
                }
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
    exec: bool,
    wfile: Option<String>,
}

struct TransMap {
    ascii_lut: Option<[u8; 256]>,
    pairs: Vec<(char, char)>,
}

impl TransMap {
    fn new(pairs: Vec<(char, char)>) -> Self {
        let ascii_lut = if pairs.iter().all(|(f, t)| (*f as u32) < 0x80 && (*t as u32) < 0x80) {
            let mut lut = [0u8; 256];
            for (i, slot) in lut.iter_mut().enumerate() {
                *slot = i as u8;
            }
            // Last mapping wins on duplicate source characters, matching GNU sed.
            for &(f, t) in pairs.iter() {
                lut[f as usize] = t as u8;
            }
            Some(lut)
        } else {
            None
        };
        Self { ascii_lut, pairs }
    }
}

enum Action {
    Subst(SubstCmd),
    Delete,
    DeleteFirst,
    Print,
    PrintFirst,
    Append(Option<Vec<u8>>),
    Insert(Option<Vec<u8>>),
    Change(Option<Vec<u8>>),
    Quit(i32, bool /* print_pattern */),
    LineNum,
    Filename,
    Trans(TransMap),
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
    WriteFirst(String),
    ReadFile(String),
    ReadLine(String),
    Exec(Option<String>),
    List(Option<usize>),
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
        let br = BrParser::parse(&e, icase, multiline, false).map_err(|err| format!("invalid regex '{}': {}", pat, err))?;
        return Ok(SedRegex::Backref(Arc::new(br)));
    }
    let r = crate::applets::grep::rewrite_raw_tunnel_in_regex(&ere_to_rust(&e));
    let posix_alts = if e.contains('|') {
        crate::applets::grep::expand_posix_alts_caps(&e, 16).and_then(|(total_caps, alts)| {
            let mut v = Vec::with_capacity(alts.len());
            for (a, map) in alts {
                let ar = crate::applets::grep::rewrite_raw_tunnel_in_regex(&ere_to_rust(&a));
                let fr = FastRegex::new(ar, icase, multiline).ok()?;
                if fr.utf8.captures_len() != map.len() {
                    return None;
                }
                v.push((fr, map));
            }
            Some((total_caps, v))
        })
    } else {
        None
    };
    let fast = FastRegex::new_with_alts(r, icase, multiline, posix_alts)
        .map_err(|err| format!("invalid regex '{}': {}", pat, err))?;
    if !c_locale && has_unicode_posix_class(&e) {
        if let Ok(br) = BrParser::parse(&e, icase, multiline, false) {
            return Ok(SedRegex::UnicodeCls(Arc::new(fast), Arc::new(br)));
        }
    }
    Ok(SedRegex::Fast(Arc::new(fast)))
}

/// Decode a GNU sed character escape starting at `chars[i]` (the character immediately after `\`).
/// On match, advances `*i` past the escape and returns the decoded byte.
fn decode_sed_char_escape(chars: &[char], i: &mut usize) -> Option<u8> {
    let esc = *chars.get(*i)?;
    match esc {
        'a' => { *i += 1; Some(0x07) }
        'f' => { *i += 1; Some(0x0c) }
        'n' => { *i += 1; Some(b'\n') }
        'r' => { *i += 1; Some(b'\r') }
        't' => { *i += 1; Some(b'\t') }
        'v' => { *i += 1; Some(0x0b) }
        'x' => {
            *i += 1;
            let mut val = 0u32;
            let mut digits = 0usize;
            while digits < 2 && *i < chars.len() {
                if let Some(d) = chars[*i].to_digit(16) {
                    val = (val << 4) | d;
                    *i += 1;
                    digits += 1;
                } else {
                    break;
                }
            }
            Some(if digits > 0 { val as u8 } else { b'x' })
        }
        'o' => {
            *i += 1;
            let mut val = 0u32;
            let mut digits = 0usize;
            while digits < 3 && *i < chars.len() {
                if let Some(d) = chars[*i].to_digit(8) {
                    val = (val << 3) | d;
                    *i += 1;
                    digits += 1;
                } else {
                    break;
                }
            }
            Some(if digits > 0 { (val & 0xff) as u8 } else { b'o' })
        }
        'd' => {
            *i += 1;
            let mut val = 0u32;
            let mut digits = 0usize;
            while digits < 3 && *i < chars.len() {
                if let Some(d) = chars[*i].to_digit(10) {
                    val = val * 10 + d;
                    *i += 1;
                    digits += 1;
                } else {
                    break;
                }
            }
            Some(if digits > 0 { (val & 0xff) as u8 } else { b'd' })
        }
        'c' => {
            *i += 1;
            if let Some(&ch) = chars.get(*i) {
                *i += 1;
                Some((ch as u32 as u8).to_ascii_uppercase() ^ 0x40)
            } else {
                Some(b'c')
            }
        }
        _ => None,
    }
}

fn unescape_sed_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            if chars[i + 1] == '\\' {
                out.push('\\');
                out.push('\\');
                i += 2;
                continue;
            }
            let mut j = i + 1;
            if let Some(b) = decode_sed_char_escape(&chars, &mut j) {
                if b == b'\\' {
                    out.push('\\');
                    out.push('\\');
                } else if b >= 0x80 {
                    // Tunnel raw non-ASCII bytes through PUA so `rewrite_raw_tunnel_in_regex`
                    // turns them into exact `(?-u:\xHH)` byte matches.
                    out.push(char::from_u32(crate::shell::RAW_BYTE_BASE + b as u32).unwrap());
                } else {
                    out.push(b as char);
                }
                i = j;
                continue;
            }
            out.push('\\');
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn parse_delimited_plain(chars: &[char], pos: &mut usize, delim: char) -> Result<String, String> {
    let mut out = String::new();
    while *pos < chars.len() {
        let c = chars[*pos];
        if c == delim {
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
        out.push(c);
        *pos += 1;
    }
    Err(format!("unterminated delimiter '{}'", delim))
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
            if in_bracket {
                // Inside `[...]`, GNU sed does not escape `]` or the delimiter with `\`;
                // only pair `\\` so `[a\\]` closes cleanly at `]` and `[\\t]` stays literal.
                if nxt == ']' {
                    out.push('\\');
                    *pos += 1;
                    continue;
                }
                out.push('\\');
                out.push(nxt);
                *pos += 2;
                continue;
            }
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
            if *pos < chars.len() && chars[*pos] == '^' {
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
    let mut cur: Vec<u8> = Vec::new();
    let mut simple = true;
    let mut cbuf = [0u8; 4];
    while *pos < chars.len() {
        let c = chars[*pos];
        if c == delim {
            *pos += 1;
            if !cur.is_empty() {
                parts.push(SubstRepl::Lit(cur));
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
                parts.push(SubstRepl::Lit(std::mem::take(&mut cur)));
            }
            parts.push(SubstRepl::Group(0));
            simple = false;
            *pos += 1;
            continue;
        }
        if c == '\\' && *pos + 1 < chars.len() {
            let n = chars[*pos + 1];
            match n {
                '0'..='9' => {
                    *pos += 2;
                    if !cur.is_empty() {
                        parts.push(SubstRepl::Lit(std::mem::take(&mut cur)));
                    }
                    parts.push(SubstRepl::Group((n as u8 - b'0') as usize));
                    simple = false;
                }
                'u' | 'U' | 'l' | 'L' | 'E' => {
                    *pos += 2;
                    if !cur.is_empty() {
                        parts.push(SubstRepl::Lit(std::mem::take(&mut cur)));
                    }
                    parts.push(SubstRepl::Case(n));
                    simple = false;
                }
                _ => {
                    let mut j = *pos + 1;
                    if let Some(b) = decode_sed_char_escape(chars, &mut j) {
                        cur.push(b);
                        *pos = j;
                    } else if n == crate::shell::RAW_BYTE_ESC
                        && *pos + 2 < chars.len()
                        && (0x10FF7F..=0x10FFFF).contains(&(chars[*pos + 2] as u32))
                    {
                        cur.extend_from_slice(chars[*pos + 2].encode_utf8(&mut cbuf).as_bytes());
                        *pos += 3;
                    } else if (0x10FF80..=0x10FFFF).contains(&(n as u32)) {
                        cur.push((n as u32 - crate::shell::RAW_BYTE_BASE) as u8);
                        *pos += 2;
                    } else {
                        *pos += 2;
                        cur.extend_from_slice(n.encode_utf8(&mut cbuf).as_bytes());
                    }
                }
            }
            continue;
        }
        if c == crate::shell::RAW_BYTE_ESC
            && *pos + 1 < chars.len()
            && (0x10FF7F..=0x10FFFF).contains(&(chars[*pos + 1] as u32))
        {
            cur.extend_from_slice(chars[*pos + 1].encode_utf8(&mut cbuf).as_bytes());
            *pos += 2;
        } else if (0x10FF80..=0x10FFFF).contains(&(c as u32)) {
            cur.push((c as u32 - crate::shell::RAW_BYTE_BASE) as u8);
            *pos += 1;
        } else {
            cur.extend_from_slice(c.encode_utf8(&mut cbuf).as_bytes());
            *pos += 1;
        }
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

fn read_text_arg(chars: &[char], pos: &mut usize) -> Option<Vec<u8>> {
    skip_spaces(chars, pos);
    let mut had_bs = false;
    let mut had_nl_after_bs = false;
    if *pos < chars.len() && chars[*pos] == '\\' {
        had_bs = true;
        *pos += 1;
        if *pos < chars.len() && chars[*pos] == '\r' {
            *pos += 1;
        }
        if *pos < chars.len() && chars[*pos] == '\n' {
            had_nl_after_bs = true;
            *pos += 1;
        }
    }
    if *pos >= chars.len() && had_bs && !had_nl_after_bs {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut cbuf = [0u8; 4];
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
        if c == '\\' {
            if *pos + 1 >= chars.len() {
                *pos += 1;
                break;
            }
            let n = chars[*pos + 1];
            if n == '\n' {
                out.push(b'\n');
                *pos += 2;
                continue;
            }
            if n == '\r' && *pos + 2 < chars.len() && chars[*pos + 2] == '\n' {
                out.push(b'\n');
                *pos += 3;
                continue;
            }
            let mut j = *pos + 1;
            if let Some(b) = decode_sed_char_escape(chars, &mut j) {
                out.push(b);
                *pos = j;
                continue;
            }
            if n == crate::shell::RAW_BYTE_ESC
                && *pos + 2 < chars.len()
                && (0x10FF7F..=0x10FFFF).contains(&(chars[*pos + 2] as u32))
            {
                out.extend_from_slice(chars[*pos + 2].encode_utf8(&mut cbuf).as_bytes());
                *pos += 3;
                continue;
            }
            if (0x10FF80..=0x10FFFF).contains(&(n as u32)) {
                out.push((n as u32 - crate::shell::RAW_BYTE_BASE) as u8);
                *pos += 2;
                continue;
            }
            out.extend_from_slice(n.encode_utf8(&mut cbuf).as_bytes());
            *pos += 2;
            continue;
        }
        if c == crate::shell::RAW_BYTE_ESC
            && *pos + 1 < chars.len()
            && (0x10FF7F..=0x10FFFF).contains(&(chars[*pos + 1] as u32))
        {
            out.extend_from_slice(chars[*pos + 1].encode_utf8(&mut cbuf).as_bytes());
            *pos += 2;
        } else if (0x10FF80..=0x10FFFF).contains(&(c as u32)) {
            out.push((c as u32 - crate::shell::RAW_BYTE_BASE) as u8);
            *pos += 1;
        } else {
            out.extend_from_slice(c.encode_utf8(&mut cbuf).as_bytes());
            *pos += 1;
        }
    }
    Some(out)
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

fn read_filename_arg(chars: &[char], pos: &mut usize) -> String {
    skip_spaces(chars, pos);
    let mut s = String::new();
    while *pos < chars.len() && !matches!(chars[*pos], '\n' | '\r') {
        s.push(chars[*pos]);
        *pos += 1;
    }
    s.trim_end_matches(|c| c == ' ' || c == '\t').to_string()
}

fn read_exec_arg(chars: &[char], pos: &mut usize) -> Option<String> {
    skip_spaces(chars, pos);
    if *pos >= chars.len() || matches!(chars[*pos], '\n' | '\r' | ';' | '}') {
        return None;
    }
    let mut s = String::new();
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
            if chars[*pos + 1] == '\n' {
                s.push('\n');
                *pos += 2;
                continue;
            }
            if chars[*pos + 1] == '\r' && *pos + 2 < chars.len() && chars[*pos + 2] == '\n' {
                s.push('\n');
                *pos += 3;
                continue;
            }
        }
        s.push(c);
        *pos += 1;
    }
    let t = s.trim_end().to_string();
    if t.is_empty() { None } else { Some(t) }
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
        if *pos < chars.len() && chars[*pos] == '!' {
            negate = true;
            *pos += 1;
            skip_spaces(chars, pos);
            if *pos < chars.len() && chars[*pos] == '!' {
                return Err("multiple `!'s".into());
            }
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
            'l' => {
                while *pos < chars.len() && matches!(chars[*pos], ' ' | '\t') {
                    *pos += 1;
                }
                let start_num = *pos;
                while *pos < chars.len() && chars[*pos].is_ascii_digit() {
                    *pos += 1;
                }
                let width = if *pos > start_num {
                    chars[start_num..*pos].iter().collect::<String>().parse::<usize>().ok()
                } else {
                    None
                };
                Action::List(width)
            }
            'z' => Action::Zap,
            'v' => {
                let ver = read_word_arg(chars, pos);
                if !ver.is_empty() {
                    let cur: [u64; 3] = [4, 9, 0];
                    let mut parts = [0u64; 3];
                    for (idx, p) in ver.split('.').take(3).enumerate() {
                        let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
                        if !digits.is_empty() {
                            parts[idx] = digits.parse::<u64>().unwrap_or(u64::MAX);
                        }
                    }
                    if parts > cur {
                        return Err(format!("expected newer version of sed ({})", ver));
                    }
                }
                Action::Nop
            }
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
            'w' => Action::WriteFile(read_filename_arg(chars, pos)),
            'W' => Action::WriteFirst(read_filename_arg(chars, pos)),
            'r' => Action::ReadFile(read_filename_arg(chars, pos)),
            'R' => Action::ReadLine(read_filename_arg(chars, pos)),
            'e' => Action::Exec(read_exec_arg(chars, pos)),
            'y' => {
                if *pos >= chars.len() {
                    return Err("unterminated `y' command".into());
                }
                let delim = chars[*pos];
                if matches!(delim, '\n' | '\r' | '\\') {
                    return Err("delimiter character is not a single-byte character".into());
                }
                *pos += 1;
                let from = parse_delimited_plain(chars, pos, delim)?;
                let to = parse_delimited_plain(chars, pos, delim)?;
                let fc: Vec<char> = unescape_y(&from);
                let tc: Vec<char> = unescape_y(&to);
                if fc.len() != tc.len() {
                    return Err("transform strings are not the same length".into());
                }
                Action::Trans(TransMap::new(fc.into_iter().zip(tc).collect()))
            }
            's' => {
                if *pos >= chars.len() {
                    return Err("unterminated `s' command".into());
                }
                let delim = chars[*pos];
                if matches!(delim, '\n' | '\r' | '\\') {
                    return Err("delimiter character is not a single-byte character".into());
                }
                *pos += 1;
                let pat = parse_delimited(chars, pos, delim)?;
                let (repl, simple_repl) = parse_repl(chars, pos, delim)?;
                let (mut global, mut print, mut exec, mut icase, mut multiline, mut nth) = (false, false, false, false, false, 0usize);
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
                        'e' => {
                            exec = true;
                            in_num = false;
                        }
                        'w' => {
                            let f = read_filename_arg(chars, pos);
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
                Action::Subst(SubstCmd { re, repl, simple_repl, global, nth, print, exec, wfile })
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
            let mut j = i + 1;
            if let Some(b) = decode_sed_char_escape(&cs, &mut j) {
                out.push(b as char);
                i = j;
            } else if cs[i + 1] == crate::shell::RAW_BYTE_ESC
                && i + 2 < cs.len()
                && (0x10FF7F..=0x10FFFF).contains(&(cs[i + 2] as u32))
            {
                out.push(cs[i + 2]);
                i += 3;
            } else {
                out.push(cs[i + 1]);
                i += 2;
            }
        } else if cs[i] == crate::shell::RAW_BYTE_ESC
            && i + 1 < cs.len()
            && (0x10FF7F..=0x10FFFF).contains(&(cs[i + 1] as u32))
        {
            out.push(cs[i + 1]);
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
                        AddrEnd::Addr(Addr::Step(first, step))
                            if (*step == 0 && line_no >= *first)
                                || (*step > 0 && line_no >= *first && (line_no - *first) % *step == 0) =>
                        {
                            spec.in_range = false;
                        }
                        AddrEnd::RelLines(n) if line_no >= start_ln.saturating_add(*n) => spec.in_range = false,
                        AddrEnd::MultStep(0) => spec.in_range = false,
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

#[derive(Clone, Copy, Default)]
struct CaseState {
    next: u8,    // 0=none, 1=upper_next, 2=lower_next
    persist: u8, // 0=none, 1=upper_all, 2=lower_all
}

impl CaseState {
    #[inline]
    fn is_plain(self) -> bool {
        self.next == 0 && self.persist == 0
    }
    #[inline]
    fn apply(&mut self, c: char) {
        match c {
            'u' => self.next = 1,
            'l' => self.next = 2,
            'U' => { self.persist = 1; self.next = 0; }
            'L' => { self.persist = 2; self.next = 0; }
            'E' => { self.next = 0; self.persist = 0; }
            _ => {}
        }
    }
}

fn push_styled_bytes(bytes: &[u8], state: &mut CaseState, out: &mut Vec<u8>) {
    if state.is_plain() || bytes.is_empty() {
        out.extend_from_slice(bytes);
        return;
    }
    if bytes.is_ascii() {
        out.reserve(bytes.len());
        let mut slice = bytes;
        if state.next != 0 {
            let (&first, rest) = slice.split_first().unwrap();
            out.push(if state.next == 1 { first.to_ascii_uppercase() } else { first.to_ascii_lowercase() });
            state.next = 0;
            slice = rest;
        }
        match state.persist {
            0 => out.extend_from_slice(slice),
            1 => {
                for &b in slice {
                    out.push(b.to_ascii_uppercase());
                }
            }
            2 => {
                for &b in slice {
                    out.push(b.to_ascii_lowercase());
                }
            }
            _ => out.extend_from_slice(slice),
        }
        return;
    }
    let mut i = 0;
    let mut cbuf = [0u8; 4];
    while i < bytes.len() {
        let b = bytes[i];
        let eff = if state.next != 0 { state.next } else { state.persist };
        if b < 0x80 {
            let c = b as char;
            match eff {
                1 => out.push(c.to_ascii_uppercase() as u8),
                2 => out.push(c.to_ascii_lowercase() as u8),
                _ => out.push(b),
            }
            state.next = 0;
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
            match eff {
                1 => {
                    for u in c.to_uppercase() { out.extend_from_slice(u.encode_utf8(&mut cbuf).as_bytes()); }
                }
                2 => {
                    for l in c.to_lowercase() { out.extend_from_slice(l.encode_utf8(&mut cbuf).as_bytes()); }
                }
                _ => out.extend_from_slice(&bytes[i..i + len]),
            }
            state.next = 0;
            i += len;
        } else {
            out.push(b);
            i += 1;
        }
    }
}

fn expand_subst_repl_slices(parts: &[SubstRepl], caps: &[Option<(usize, usize)>], hay: &[u8], out: &mut Vec<u8>) {
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(b) => push_styled_bytes(b, &mut state, out),
            SubstRepl::Group(g) => {
                if let Some(Some((gs, ge))) = caps.get(*g) {
                    push_styled_bytes(&hay[*gs..*ge], &mut state, out);
                }
            }
            SubstRepl::Case(c) => state.apply(*c),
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
        if !fast.has_posix_alts() {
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

fn translate_bytes(pat: &[u8], tm: &TransMap) -> Vec<u8> {
    if let Some(lut) = tm.ascii_lut {
        let mut out = Vec::with_capacity(pat.len());
        out.extend(pat.iter().map(|&b| lut[b as usize]));
        return out;
    }
    let map = &tm.pairs;
    let mut out = Vec::with_capacity(pat.len());
    let mut cbuf = [0u8; 4];
    let mut i = 0;
    while i < pat.len() {
        let b = pat[i];
        if b < 0x80 {
            let c = b as char;
            if let Some((_, to)) = map.iter().rfind(|(from, _)| *from == c) {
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
            if let Some((_, to)) = map.iter().rfind(|(from, _)| *from == c) {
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
    peeked: Option<(Vec<u8>, bool /* had_sep */, String /* filename */)>,
    io: &'a Io,
    abort_on_read_err: bool,
    had_read_err: bool,
}

impl<'a> LineSource<'a> {
    fn from_bytes(input: Vec<u8>, sep: u8, io: &'a Io) -> Result<Self, String> {
        let mut s = LineSource {
            files: Vec::new(),
            idx: 0,
            cur: Some(Box::new(std::io::Cursor::new(input))),
            cur_name: "-".to_string(),
            sep,
            peeked: None,
            io,
            abort_on_read_err: false,
            had_read_err: false,
        };
        s.fill_peek(None)?;
        Ok(s)
    }

    fn new(files: Vec<(String, Option<PathBuf>)>, sep: u8, stdin: Option<File>, io: &'a Io, abort_on_read_err: bool) -> Result<Self, String> {
        let mut s = LineSource {
            files,
            idx: 0,
            cur: None,
            cur_name: "-".to_string(),
            sep,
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
                Some(p) => {
                    if let Some(fd_num) = sed_dev_fd(&name) {
                        if let Some(fd) = self.io.get_fd(fd_num) {
                            match fd.try_clone() {
                                Ok(f) => {
                                    self.cur_name = name;
                                    self.cur = Some(Box::new(BufReader::with_capacity(64 * 1024, f)));
                                    return Ok(true);
                                }
                                Err(e) => {
                                    let msg = format!("can't read {}: {}", name, crate::shell::io_err_text(&e));
                                    if self.abort_on_read_err {
                                        return Err(msg);
                                    }
                                    self.io.errf(format_args!("sed: {}\n", msg));
                                    self.had_read_err = true;
                                    continue;
                                }
                            }
                        } else if cfg!(windows) || fd_num <= 2 {
                            let msg = format!("can't read {}: Bad file descriptor", name);
                            if self.abort_on_read_err {
                                return Err(msg);
                            }
                            self.io.errf(format_args!("sed: {}\n", msg));
                            self.had_read_err = true;
                            continue;
                        }
                    }
                    match sed_open_file(&p) {
                        Ok(f) => {
                            self.cur_name = name;
                            self.cur = Some(Box::new(BufReader::with_capacity(64 * 1024, f)));
                            return Ok(true);
                        }
                        Err((true, msg)) => return Err(msg),
                        Err((false, msg)) => {
                            if self.abort_on_read_err {
                                return Err(msg);
                            }
                            self.io.errf(format_args!("sed: {}\n", msg));
                            self.had_read_err = true;
                            continue;
                        }
                    }
                }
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
    rfiles: Vec<(String, Option<BufReader<File>>)>,
    out: &'a mut dyn Write,
    src: &'a mut LineSource<'a>,
    io: &'a Io,
    cwd: PathBuf,
    env_override: Option<&'a [(String, String)]>,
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
        } else {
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

    fn ensure_wfile(&mut self, fname: &str) -> Result<usize, String> {
        match self.wfiles.iter().position(|(k, _)| k == fname) {
            Some(i) => Ok(i),
            None => {
                let p = path::resolve(&self.cwd, fname);
                let f = crate::umask::open_create(&p, OpenOptions::new().create(true).write(true).truncate(true))
                    .map_err(|e| format!("couldn't open file {}: {}", fname, crate::shell::io_err_text(&e)))?;
                self.wfiles.push((fname.to_string(), BufWriter::new(f)));
                Ok(self.wfiles.len() - 1)
            }
        }
    }

    fn check_wfile(&mut self, fname: &str) -> Result<(), String> {
        if let Some(fd_num) = sed_dev_fd(fname) {
            if self.io.get_fd(fd_num).is_some() {
                return Ok(());
            }
            if cfg!(windows) || fd_num <= 2 {
                return Err(format!("couldn't open file {}: Bad file descriptor", fname));
            }
        }
        let _ = self.ensure_wfile(fname)?;
        Ok(())
    }

    fn preopen_wfiles(&mut self, cmds: &[Cmd]) -> Result<(), String> {
        for c in cmds {
            match &c.action {
                Action::Block(inner) => self.preopen_wfiles(inner)?,
                Action::WriteFile(f) | Action::WriteFirst(f) if !f.is_empty() => {
                    self.check_wfile(f)?;
                }
                Action::Subst(sc) => {
                    if let Some(ref wf) = sc.wfile {
                        if !wf.is_empty() {
                            self.check_wfile(wf)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn write_to_file(&mut self, fname: &str, text: &[u8]) -> Result<(), String> {
        let sep = self.sep;
        if let Some(fd_num) = sed_dev_fd(fname) {
            if let Some(fd) = self.io.get_fd(fd_num) {
                if fd_num == 1 || fd_num == 2 {
                    let _ = self.out.flush();
                }
                let mut w = &**fd;
                let _ = w.write_all(text);
                let _ = w.write_all(&[sep]);
                return Ok(());
            } else if cfg!(windows) || fd_num <= 2 {
                return Err(format!("couldn't open file {}: Bad file descriptor", fname));
            }
        }
        let idx = self.ensure_wfile(fname)?;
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
                        if sc.exec {
                            let cmd_str = crate::shell::encode_raw_bytes(&self.pat);
                            let mut out_b = self.run_sed_exec(&cmd_str)?;
                            if out_b.last() == Some(&self.sep) {
                                out_b.pop();
                            }
                            self.pat = out_b;
                        }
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
                Action::Append(t) => match t {
                    Some(bytes) => self.appends.push(PendingAppend::Line(bytes.clone())),
                    None => self.appends.push(PendingAppend::Raw(Vec::new())),
                },
                Action::Insert(t) => {
                    if let Some(bytes) = t {
                        let s = bytes.clone();
                        self.write_line(&s, true).map_err(|e| e.to_string())?;
                    }
                }
                Action::Change(t) => {
                    if !cmds[idx].addr.in_range {
                        if let Some(bytes) = t {
                            let s = bytes.clone();
                            self.write_line(&s, true).map_err(|e| e.to_string())?;
                        }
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
                            self.subst_made = false;
                        }
                        None => return Ok(Flow::Quit(0, false)),
                    }
                }
                Action::NextAppend => {
                    match self.src.next_line()? {
                        Some((nl, hs, last, fname)) => {
                            self.flush_appends().map_err(|e| e.to_string())?;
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
                            self.subst_made = false;
                        }
                        None => {
                            if !self.quiet {
                                let p = self.pat.clone();
                                let hs = self.had_sep;
                                self.write_line(&p, hs).map_err(|e| e.to_string())?;
                            }
                            self.flush_appends().map_err(|e| e.to_string())?;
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
                    self.subst_made = false;
                    if cond {
                        return Ok(Flow::Branch(lbl.clone()));
                    }
                }
                Action::WriteFile(f) => {
                    let p = self.pat.clone();
                    self.write_to_file(f, &p)?;
                }
                Action::WriteFirst(f) => {
                    let first = match memchr::memchr(self.sep, &self.pat) {
                        Some(end) => self.pat[..end].to_vec(),
                        None => self.pat.clone(),
                    };
                    self.write_to_file(f, &first)?;
                }
                Action::ReadFile(f) => {
                    if let Some(fd_num) = sed_dev_fd(f) {
                        if let Some(fd) = self.io.get_fd(fd_num) {
                            let mut bytes = Vec::new();
                            let mut r = &**fd;
                            let _ = r.read_to_end(&mut bytes);
                            if !bytes.is_empty() {
                                self.appends.push(PendingAppend::Raw(bytes));
                            }
                        } else if !cfg!(windows) && fd_num > 2 {
                            let p = path::resolve(&self.cwd, f);
                            if let Ok(bytes) = std::fs::read(&p) {
                                self.appends.push(PendingAppend::Raw(bytes));
                            }
                        }
                    } else {
                        let p = path::resolve(&self.cwd, f);
                        if let Ok(bytes) = std::fs::read(&p) {
                            self.appends.push(PendingAppend::Raw(bytes));
                        }
                    }
                }
                Action::ReadLine(f) => {
                    let ridx = match self.rfiles.iter().position(|(k, _)| k == f) {
                        Some(i) => i,
                        None => {
                            let reader = if let Some(fd_num) = sed_dev_fd(f) {
                                if let Some(fd) = self.io.get_fd(fd_num) {
                                    fd.try_clone().ok().map(BufReader::new)
                                } else if !cfg!(windows) && fd_num > 2 {
                                    File::open(path::resolve(&self.cwd, f)).ok().map(BufReader::new)
                                } else {
                                    None
                                }
                            } else {
                                File::open(path::resolve(&self.cwd, f)).ok().map(BufReader::new)
                            };
                            self.rfiles.push((f.clone(), reader));
                            self.rfiles.len() - 1
                        }
                    };
                    if let Some(ref mut br) = self.rfiles[ridx].1 {
                        let mut line = Vec::new();
                        match br.read_until(b'\n', &mut line) {
                            Ok(0) => {
                                self.rfiles[ridx].1 = None;
                            }
                            Ok(_) => {
                                if line.last() == Some(&b'\n') {
                                    line.pop();
                                }
                                self.appends.push(PendingAppend::Line(line));
                            }
                            Err(_) => {
                                self.rfiles[ridx].1 = None;
                            }
                        }
                    }
                }
                Action::Exec(cmd_opt) => {
                    let cmd_str = match cmd_opt {
                        Some(s) => s.clone(),
                        None => crate::shell::encode_raw_bytes(&self.pat),
                    };
                    let out_b = self.run_sed_exec(&cmd_str)?;
                    if cmd_opt.is_some() {
                        if !out_b.is_empty() {
                            if self.unterminated_out {
                                self.out.write_all(&[self.sep]).map_err(|e| e.to_string())?;
                                self.unterminated_out = false;
                            }
                            self.out.write_all(&out_b).map_err(|e| e.to_string())?;
                        }
                    } else {
                        let mut out_b = out_b;
                        if out_b.last() == Some(&self.sep) {
                            out_b.pop();
                        }
                        self.pat = out_b;
                    }
                }
                Action::List(width_opt) => {
                    let width = width_opt.unwrap_or(70);
                    let mut out_s = String::new();
                    let mut col = 0usize;
                    let mut push_tok = |tok: &str| {
                        if width > 0 && col > 0 && col + tok.len() >= width {
                            out_s.push_str("\\\n");
                            col = 0;
                        }
                        out_s.push_str(tok);
                        col += tok.len();
                    };
                    let mut oct_buf = [0u8; 4];
                    for &b in &self.pat {
                        match b {
                            b'\\' => push_tok("\\\\"),
                            b'\n' => push_tok("\\n"),
                            b'\t' => push_tok("\\t"),
                            b'\r' => push_tok("\\r"),
                            0x07 => push_tok("\\a"),
                            0x08 => push_tok("\\b"),
                            0x0c => push_tok("\\f"),
                            0x0b => push_tok("\\v"),
                            0x20..=0x7e => {
                                let ch = [b];
                                push_tok(std::str::from_utf8(&ch).unwrap());
                            }
                            _ => {
                                oct_buf[0] = b'\\';
                                oct_buf[1] = b'0' + ((b >> 6) & 7);
                                oct_buf[2] = b'0' + ((b >> 3) & 7);
                                oct_buf[3] = b'0' + (b & 7);
                                push_tok(std::str::from_utf8(&oct_buf).unwrap());
                            }
                        }
                    }
                    if width > 0 && col >= width {
                        out_s.push_str("\\\n");
                    }
                    out_s.push('$');
                    self.write_line(out_s.as_bytes(), true).map_err(|e| e.to_string())?;
                }
                Action::Zap => self.pat.clear(),
            }
            idx += 1;
        }
        Ok(Flow::Next)
    }

    fn run_sed_exec(&mut self, cmd_str: &str) -> Result<Vec<u8>, String> {
        let _ = self.out.flush();
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut c = crate::proc::inherited_command(exe);
        c.arg("-c").arg(cmd_str).current_dir(&self.cwd);
        crate::umask::apply_to_command(&mut c);
        if let Some(ev) = self.env_override {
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
        let (mut child, mut pipe) =
            crate::shell::spawn_piped(&mut c, self.io, 1).map_err(|e| e.to_string())?;
        let mut output = Vec::new();
        let read = std::io::Read::read_to_end(&mut pipe, &mut output);
        drop(pipe);
        let status = child.wait();
        crate::proc::unregister(child.id());
        read.and(status).map_err(|e| e.to_string())?;
        Ok(output)
    }
}

fn run_stream(
    cmds: &mut [Cmd],
    quiet: bool,
    sep: u8,
    files: Vec<(String, Option<PathBuf>)>,
    stdin: Option<File>,
    out: &mut dyn Write,
    cwd: PathBuf,
    io: &Io,
    abort_on_read_err: bool,
    unterminated_out: &mut bool,
    env_override: Option<&[(String, String)]>,
) -> Result<i32, String> {
    let mut src = LineSource::new(files, sep, stdin, io, abort_on_read_err)?;
    run_stream_src(cmds, quiet, sep, &mut src, out, cwd, io, unterminated_out, env_override)
}

fn run_stream_src<'a>(
    cmds: &mut [Cmd],
    quiet: bool,
    sep: u8,
    src: &'a mut LineSource<'a>,
    out: &'a mut dyn Write,
    cwd: PathBuf,
    io: &'a Io,
    unterminated_out: &mut bool,
    env_override: Option<&'a [(String, String)]>,
) -> Result<i32, String> {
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
        rfiles: Vec::new(),
        out,
        src,
        io,
        cwd,
        env_override,
    };
    st.preopen_wfiles(cmds)?;
    while let Some((line, had_sep, is_last, fname)) = st.src.next_line()? {
        st.pat = line;
        st.had_sep = had_sep;
        st.is_last = is_last;
        st.filename = fname;
        st.line_no += 1;
        st.subst_made = false;
        let mut seek: Option<String> = None;
        let mut guard = 0usize;
        'cycle: loop {
            guard += 1;
            if guard > 100_000 {
                return Err("branch loop limit exceeded".into());
            }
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
                    if print_pat {
                        let _ = st.flush_appends();
                    }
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
    let mut state = CaseState::default();
    let mut styled: Vec<u8> = Vec::new();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() {
                    out.write_all(lit)?;
                } else {
                    styled.clear();
                    push_styled_bytes(lit, &mut state, &mut styled);
                    out.write_all(&styled)?;
                }
            }
            SubstRepl::Group(g) => {
                if let Some((gs, ge)) = locs.get(*g) {
                    if state.is_plain() {
                        out.write_all(&sb[gs..ge])?;
                    } else {
                        styled.clear();
                        push_styled_bytes(&sb[gs..ge], &mut state, &mut styled);
                        out.write_all(&styled)?;
                    }
                }
            }
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
    Ok(())
}

/// Append `repl` parts directly into a byte `Vec` using pre-populated `CaptureLocations`.
#[inline]
fn push_repl_locs(parts: &[SubstRepl], locs: &CaptureLocations, sb: &[u8], dst: &mut Vec<u8>) {
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() {
                    dst.extend_from_slice(lit);
                } else {
                    push_styled_bytes(lit, &mut state, dst);
                }
            }
            SubstRepl::Group(g) => {
                if let Some((gs, ge)) = locs.get(*g) {
                    if state.is_plain() {
                        dst.extend_from_slice(&sb[gs..ge]);
                    } else {
                        push_styled_bytes(&sb[gs..ge], &mut state, dst);
                    }
                }
            }
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
}

#[inline]
fn is_plain_lit_pat(fast: &FastRegex) -> bool {
    !fast.icase
        && !fast.raw_pat.is_empty()
        && !fast.raw_pat.as_bytes().iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b))
}

#[inline]
fn is_plain_ascii_icase_lit_pat(fast: &FastRegex) -> bool {
    fast.icase
        && !fast.raw_pat.is_empty()
        && fast.raw_pat.is_ascii()
        && !fast.raw_pat.as_bytes().iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b))
}

/// If `fast` is case-sensitive and has the shape `PREFIX(INNER)SUFFIX` with plain literal
/// `PREFIX` and `SUFFIX` (fixed byte lengths) and a single capturing group `(INNER)` containing
/// no nested `(` or `(?:...)`, returns `Some((prefix_len, suffix_len))` so group 1 can be sliced
/// directly from a pure-DFA `find` match without invoking the NFA capture engine.
fn single_fixed_capture_offsets(fast: &FastRegex, repl: &[SubstRepl]) -> Option<(usize, usize)> {
    if fast.icase {
        return None;
    }
    if repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > 1)) {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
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
    // Scan inner group to its matching ')' (respecting [...] and \ escapes; reject nested '(').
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
    // Suffix after ')' must be a plain literal (no quantifier on the group, no alternation, no meta).
    let suffix = &bs[close + 1..];
    if suffix.iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    Some((open, suffix.len()))
}

/// If `fast` is case-sensitive and has the shape `PREFIX(CLASS)SUFFIX` where `PREFIX` is a
/// non-empty plain literal, `CLASS` is an ASCII `[...]+` / `[^...]+` class accepted by
/// `parse_sed_ascii_class_plus`, and `SUFFIX` is a plain literal not starting with a byte in
/// `CLASS` (guaranteeing zero backtracking), returns `(prefix, lut, suffix)` so matching runs
/// via SIMD `memmem` + 256-byte LUT completely bypassing the regex engine.
fn parse_sed_prefix_class_cap<'a>(fast: &'a FastRegex, repl: &[SubstRepl]) -> Option<(&'a [u8], Box<[bool; 256]>, &'a [u8])> {
    if fast.icase || repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > 1)) {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
    let open = bs.iter().position(|&b| b == b'(')?;
    if open == 0 {
        return None;
    }
    let prefix = &bs[..open];
    if prefix.iter().any(|&b| b == b'\n' || b"^$.[]|)*+?{}\\".contains(&b)) {
        return None;
    }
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
                    if bs.get(i + 1) == Some(&b'^') { i += 1; }
                    if bs.get(i + 1) == Some(&b']') { i += 1; }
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
    let inner = std::str::from_utf8(&bs[open + 1..close]).ok()?;
    let mut lut = parse_sed_ascii_class_plus(inner, false)?;
    lut[b'\n' as usize] = false;
    let suffix = &bs[close + 1..];
    if suffix.iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    if !suffix.is_empty() && lut[suffix[0] as usize] {
        return None;
    }
    Some((prefix, lut, suffix))
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn subst_prefix_class_cap_chunk(
    src: &[u8],
    finder: &memchr::memmem::Finder<'_>,
    pre_len: usize,
    lut: &[bool; 256],
    suf: &[u8],
    repl: &[SubstRepl],
    global: bool,
    dst: &mut Vec<u8>,
) -> bool {
    let mut changed = false;
    let mut write_pos = 0usize;
    let mut search_pos = 0usize;
    let suf_len = suf.len();
    while search_pos < src.len() {
        let Some(rel) = finder.find(&src[search_pos..]) else { break };
        let ms = search_pos + rel;
        let g_start = ms + pre_len;
        if g_start >= src.len() || !lut[src[g_start] as usize] {
            search_pos = ms + 1;
            continue;
        }
        let mut g_end = g_start + 1;
        while g_end < src.len() && lut[src[g_end] as usize] {
            g_end += 1;
        }
        let me = g_end + suf_len;
        if suf_len > 0 && (me > src.len() || &src[g_end..me] != suf) {
            search_pos = ms + 1;
            continue;
        }
        if !changed {
            dst.clear();
            changed = true;
        }
        dst.extend_from_slice(&src[write_pos..ms]);
        push_repl_fixed_cap(repl, src, ms, me, pre_len, suf_len, dst);
        write_pos = me;
        search_pos = if global {
            me
        } else {
            match memchr::memchr(b'\n', &src[me..]) {
                Some(r) => me + r + 1,
                None => break,
            }
        };
    }
    if changed {
        dst.extend_from_slice(&src[write_pos..]);
    }
    changed
}

/// If `fast` is case-sensitive and has the shape `PRE(G1)MID(G2)SUF` with plain-literal
/// `PRE`/`SUF`, a single ASCII literal byte `MID`, and `G1` being an ASCII bracket class
/// `[...]+` / `[^...]+` / `\d+` guaranteed not to contain `MID` (and `G2` containing no nested `(`),
/// returns `Some((pre_len, mid_byte, suf_len))` so both capture groups can be sliced directly
/// from a pure-DFA `find` match via `memchr(mid_byte)` without invoking the NFA capture engine.
fn two_fixed_delim_captures(fast: &FastRegex, repl: &[SubstRepl]) -> Option<(usize, u8, usize)> {
    if fast.icase {
        return None;
    }
    if repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > 2)) {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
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
    // Find closing ')' of group 1 (no nested '(').
    let mut i = open1 + 1;
    let mut in_class = false;
    let mut close1 = None;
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
                    close1 = Some(i);
                    break;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let close1 = close1?;
    let g1 = &bs[open1 + 1..close1];
    // Expect a single plain ASCII delimiter byte immediately followed by '('.
    let &mid = bs.get(close1 + 1)?;
    if mid >= 0x80 || mid == b'\n' || b"^$.[]|()*+?{}\\".contains(&mid) {
        return None;
    }
    if bs.get(close1 + 2) != Some(&b'(') || bs.get(close1 + 3) == Some(&b'?') {
        return None;
    }
    // Verify g1 is a simple ASCII class (`[...]+` / `[^...]+` / `\d+`) that cannot match `mid`.
    let g1_excludes_mid = if g1 == b"\\d+" || g1 == b"\\d*" {
        !mid.is_ascii_digit()
    } else if g1.len() >= 4 && g1[0] == b'[' && g1[g1.len() - 2] == b']' && matches!(g1[g1.len() - 1], b'+' | b'*') {
        let mut body = &g1[1..g1.len() - 2];
        let neg = if body.first() == Some(&b'^') {
            body = &body[1..];
            true
        } else {
            false
        };
        if body.is_empty() || body.iter().any(|&b| b >= 0x80 || b == b'\\' || b == b']') || body.windows(2).any(|w| w == b"[:") {
            false
        } else {
            let mut in_set = false;
            let mut k = 0usize;
            let mut ok = true;
            while k < body.len() {
                if k + 2 < body.len() && body[k + 1] == b'-' {
                    let (lo, hi) = (body[k], body[k + 2]);
                    if lo > hi {
                        ok = false;
                        break;
                    }
                    if mid >= lo && mid <= hi {
                        in_set = true;
                    }
                    k += 3;
                } else {
                    if body[k] == mid {
                        in_set = true;
                    }
                    k += 1;
                }
            }
            ok && if neg { in_set } else { !in_set }
        }
    } else {
        false
    };
    if !g1_excludes_mid {
        return None;
    }
    // Find closing ')' of group 2 (no nested '(').
    let mut j = close1 + 3;
    in_class = false;
    let mut close2 = None;
    while j < bs.len() {
        let b = bs[j];
        if b == b'\\' {
            j += 2;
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
                    if bs.get(j + 1) == Some(&b'^') {
                        j += 1;
                    }
                    if bs.get(j + 1) == Some(&b']') {
                        j += 1;
                    }
                }
                b'(' => return None,
                b')' => {
                    close2 = Some(j);
                    break;
                }
                _ => {}
            }
        }
        j += 1;
    }
    let close2 = close2?;
    let suffix = &bs[close2 + 1..];
    if suffix.iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b)) {
        return None;
    }
    Some((open1, mid, suffix.len()))
}

/// If `fast` is case-sensitive and has the shape `(CLASS1)MID(CLASS2)` where `CLASS1` and
/// `CLASS2` are ASCII `[...]+` / `[^...]+` / `\d+` classes accepted by
/// `parse_sed_ascii_class_plus`, `MID` is a single plain ASCII delimiter byte excluded from
/// both classes (guaranteeing zero backtracking and exact leftmost-longest matching even when
/// `CLASS1` and `CLASS2` overlap), returns `(lut1, mid, lut2)` so matching runs via SIMD
/// `memchr(mid)` + 256-byte LUT expansion completely bypassing the regex engine.
fn parse_sed_two_class_delim_cap(fast: &FastRegex, repl: &[SubstRepl]) -> Option<(Box<[bool; 256]>, u8, Box<[bool; 256]>)> {
    if fast.icase || repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > 2)) {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
    if bs.first() != Some(&b'(') || bs.get(1) == Some(&b'?') || bs.last() != Some(&b')') {
        return None;
    }
    let mut i = 1usize;
    let mut in_class = false;
    let mut close1 = None;
    while i < bs.len() {
        let b = bs[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b']' { in_class = false; }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    if bs.get(i + 1) == Some(&b'^') { i += 1; }
                    if bs.get(i + 1) == Some(&b']') { i += 1; }
                }
                b'(' => return None,
                b')' => { close1 = Some(i); break; }
                _ => {}
            }
        }
        i += 1;
    }
    let close1 = close1?;
    let &mid = bs.get(close1 + 1)?;
    if mid >= 0x80 || mid == b'\n' || b"^$.[]|()*+?{}\\".contains(&mid) {
        return None;
    }
    if bs.get(close1 + 2) != Some(&b'(') || bs.get(close1 + 3) == Some(&b'?') {
        return None;
    }
    let mut j = close1 + 3;
    in_class = false;
    let mut close2 = None;
    while j < bs.len() {
        let b = bs[j];
        if b == b'\\' {
            j += 2;
            continue;
        }
        if in_class {
            if b == b']' { in_class = false; }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    if bs.get(j + 1) == Some(&b'^') { j += 1; }
                    if bs.get(j + 1) == Some(&b']') { j += 1; }
                }
                b'(' => return None,
                b')' => { close2 = Some(j); break; }
                _ => {}
            }
        }
        j += 1;
    }
    let close2 = close2?;
    if close2 + 1 != bs.len() {
        return None;
    }
    let g1_str = std::str::from_utf8(&bs[1..close1]).ok()?;
    let g2_str = std::str::from_utf8(&bs[close1 + 3..close2]).ok()?;
    let mut lut1 = parse_sed_ascii_class_plus(g1_str, false)?;
    let mut lut2 = parse_sed_ascii_class_plus(g2_str, false)?;
    lut1[b'\n' as usize] = false;
    lut2[b'\n' as usize] = false;
    if lut1[mid as usize] {
        return None;
    }
    Some((lut1, mid, lut2))
}

#[inline]
fn is_neg_single_lut(lut: &[bool; 256], excl: u8) -> bool {
    let mut b = 0usize;
    while b < 256 {
        let want = b != excl as usize && b != b'\n' as usize;
        if lut[b] != want {
            return false;
        }
        b += 1;
    }
    true
}

/// Detects `^(CLASS1)MID(CLASS2)(TAIL_DELIM)?(.*|\(\.\*\))$?` where `CLASS1` and `CLASS2` are
/// ASCII `[...]+` / `[^...]+` classes, `MID` is a plain ASCII byte excluded from `CLASS1`
/// and `CLASS2`, and optional `TAIL_DELIM` is a plain ASCII byte excluded from `CLASS2`.
/// Pinning at `^` eliminates scanning and trailing `.*` / `(.*)` consumes the rest of the line in O(1).
fn parse_sed_anchored_two_class_delim_rest(
    fast: &FastRegex,
    repl: &[SubstRepl],
    nth: usize,
) -> Option<(Box<[bool; 256]>, u8, Box<[bool; 256]>, Option<u8>, bool)> {
    if fast.icase || nth > 1 {
        return None;
    }
    let mut bs = fast.raw_pat.as_bytes();
    if bs.first() != Some(&b'^') {
        return None;
    }
    bs = &bs[1..];
    if bs.last() == Some(&b'$') && bs.get(bs.len().wrapping_sub(2)) != Some(&b'\\') {
        bs = &bs[..bs.len() - 1];
    }
    let (cap_rest, bs) = if bs.len() >= 10 && &bs[bs.len() - 4..] == b"(.*)" {
        (true, &bs[..bs.len() - 4])
    } else if bs.len() >= 8 && &bs[bs.len() - 2..] == b".*" {
        (false, &bs[..bs.len() - 2])
    } else {
        return None;
    };
    let max_g = if cap_rest { 3 } else { 2 };
    if repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > max_g)) {
        return None;
    }
    if bs.first() != Some(&b'(') || bs.get(1) == Some(&b'?') {
        return None;
    }
    let find_close = |slice: &[u8], start: usize| -> Option<usize> {
        let mut idx = start;
        let mut in_class = false;
        while idx < slice.len() {
            let b = slice[idx];
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if in_class {
                if b == b']' { in_class = false; }
            } else {
                match b {
                    b'[' => {
                        in_class = true;
                        if slice.get(idx + 1) == Some(&b'^') { idx += 1; }
                        if slice.get(idx + 1) == Some(&b']') { idx += 1; }
                    }
                    b'(' => return None,
                    b')' => return Some(idx),
                    _ => {}
                }
            }
            idx += 1;
        }
        None
    };
    let close1 = find_close(bs, 1)?;
    let &mid = bs.get(close1 + 1)?;
    if mid >= 0x80 || mid == b'\n' || b"^$.[]|()*+?{}\\".contains(&mid) {
        return None;
    }
    if bs.get(close1 + 2) != Some(&b'(') || bs.get(close1 + 3) == Some(&b'?') {
        return None;
    }
    let close2 = find_close(bs, close1 + 3)?;
    let tail_delim = if close2 + 1 == bs.len() {
        None
    } else if close2 + 2 == bs.len() {
        let d2 = bs[close2 + 1];
        if d2 >= 0x80 || d2 == b'\n' || b"^$.[]|()*+?{}\\".contains(&d2) {
            return None;
        }
        Some(d2)
    } else {
        return None;
    };
    let g1_str = std::str::from_utf8(&bs[1..close1]).ok()?;
    let g2_str = std::str::from_utf8(&bs[close1 + 3..close2]).ok()?;
    let mut lut1 = parse_sed_ascii_class_plus(g1_str, false)?;
    let mut lut2 = parse_sed_ascii_class_plus(g2_str, false)?;
    lut1[b'\n' as usize] = false;
    lut2[b'\n' as usize] = false;
    if lut1[mid as usize] || lut2[mid as usize] {
        return None;
    }
    if let Some(d2) = tail_delim {
        if lut2[d2 as usize] {
            return None;
        }
    }
    Some((lut1, mid, lut2, tail_delim, cap_rest))
}

/// Detects `([CLASS]+)` or bare `[CLASS]+` (with `&`/`\0`/`\1` and optional `\U`/`\L`/`\u`/`\l`/`\E`
/// case escapes in replacement) for whole-chunk 256-byte LUT replacement without regex overhead.
fn parse_sed_single_class_cap(
    fast: &FastRegex,
    repl: &[SubstRepl],
    nth: usize,
) -> Option<Box<[bool; 256]>> {
    if fast.icase || nth > 1 {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
    let (inner, has_group) = if bs.len() >= 3 && bs[0] == b'(' && bs[1] != b'?' && bs[bs.len() - 1] == b')' {
        (&bs[1..bs.len() - 1], true)
    } else {
        (bs, false)
    };
    let max_g = if has_group { 1 } else { 0 };
    if repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > max_g)) {
        return None;
    }
    let pat_str = std::str::from_utf8(inner).ok()?;
    let mut lut = parse_sed_ascii_class_plus(pat_str, false)?;
    lut[b'\n' as usize] = false;
    Some(lut)
}

fn subst_single_class_cap_chunk(
    src: &[u8],
    lut: &[bool; 256],
    repl: &[SubstRepl],
    global: bool,
    dst: &mut Vec<u8>,
) -> bool {
    let mut changed = false;
    let mut write_pos = 0usize;
    let mut i = 0usize;
    let n = src.len();
    while i < n {
        if !lut[src[i] as usize] {
            i += 1;
            continue;
        }
        let ms = i;
        i += 1;
        while i < n && lut[src[i] as usize] {
            i += 1;
        }
        let me = i;
        if !changed {
            dst.clear();
            changed = true;
        }
        dst.extend_from_slice(&src[write_pos..ms]);
        let matched = &src[ms..me];
        let mut state = CaseState::default();
        for part in repl {
            match part {
                SubstRepl::Lit(lit) => {
                    if state.is_plain() {
                        dst.extend_from_slice(lit);
                    } else {
                        push_styled_bytes(lit, &mut state, dst);
                    }
                }
                SubstRepl::Group(0 | 1) => {
                    if state.is_plain() {
                        dst.extend_from_slice(matched);
                    } else {
                        push_styled_bytes(matched, &mut state, dst);
                    }
                }
                SubstRepl::Group(_) => {}
                SubstRepl::Case(c) => state.apply(*c),
            }
        }
        write_pos = me;
        if !global {
            match memchr::memchr(b'\n', &src[me..]) {
                Some(r) => i = me + r + 1,
                None => break,
            }
        }
    }
    if changed {
        dst.extend_from_slice(&src[write_pos..]);
    }
    changed
}

/// Detects `^(CLASS1)D1(CLASS2)D2(CLASS3)(D3)?(.*|\(\.\*\))$?` for 3-column anchored extraction.
fn parse_sed_anchored_three_class_delim_rest(
    fast: &FastRegex,
    repl: &[SubstRepl],
    nth: usize,
) -> Option<(Box<[bool; 256]>, u8, Box<[bool; 256]>, u8, Box<[bool; 256]>, Option<u8>, bool)> {
    if fast.icase || nth > 1 {
        return None;
    }
    let mut bs = fast.raw_pat.as_bytes();
    if bs.first() != Some(&b'^') {
        return None;
    }
    bs = &bs[1..];
    if bs.last() == Some(&b'$') && bs.get(bs.len().wrapping_sub(2)) != Some(&b'\\') {
        bs = &bs[..bs.len() - 1];
    }
    let (cap_rest, bs) = if bs.len() >= 14 && &bs[bs.len() - 4..] == b"(.*)" {
        (true, &bs[..bs.len() - 4])
    } else if bs.len() >= 12 && &bs[bs.len() - 2..] == b".*" {
        (false, &bs[..bs.len() - 2])
    } else {
        return None;
    };
    let max_g = if cap_rest { 4 } else { 3 };
    if repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > max_g)) {
        return None;
    }
    let find_close = |slice: &[u8], start: usize| -> Option<usize> {
        let mut idx = start;
        let mut in_class = false;
        while idx < slice.len() {
            let b = slice[idx];
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if in_class {
                if b == b']' { in_class = false; }
            } else {
                match b {
                    b'[' => {
                        in_class = true;
                        if slice.get(idx + 1) == Some(&b'^') { idx += 1; }
                        if slice.get(idx + 1) == Some(&b']') { idx += 1; }
                    }
                    b'(' => return None,
                    b')' => return Some(idx),
                    _ => {}
                }
            }
            idx += 1;
        }
        None
    };
    let ok_delim = |b: u8| b < 0x80 && b != b'\n' && !b"^$.[]|()*+?{}\\".contains(&b);
    if bs.first() != Some(&b'(') || bs.get(1) == Some(&b'?') { return None; }
    let c1 = find_close(bs, 1)?;
    let d1 = *bs.get(c1 + 1)?;
    if !ok_delim(d1) { return None; }
    if bs.get(c1 + 2) != Some(&b'(') || bs.get(c1 + 3) == Some(&b'?') { return None; }
    let c2 = find_close(bs, c1 + 3)?;
    let d2 = *bs.get(c2 + 1)?;
    if !ok_delim(d2) { return None; }
    if bs.get(c2 + 2) != Some(&b'(') || bs.get(c2 + 3) == Some(&b'?') { return None; }
    let c3 = find_close(bs, c2 + 3)?;
    let tail_delim = if c3 + 1 == bs.len() {
        None
    } else if c3 + 2 == bs.len() {
        let d3 = bs[c3 + 1];
        if !ok_delim(d3) { return None; }
        Some(d3)
    } else {
        return None;
    };
    let mut lut1 = parse_sed_ascii_class_plus(std::str::from_utf8(&bs[1..c1]).ok()?, false)?;
    let mut lut2 = parse_sed_ascii_class_plus(std::str::from_utf8(&bs[c1 + 3..c2]).ok()?, false)?;
    let mut lut3 = parse_sed_ascii_class_plus(std::str::from_utf8(&bs[c2 + 3..c3]).ok()?, false)?;
    lut1[b'\n' as usize] = false;
    lut2[b'\n' as usize] = false;
    lut3[b'\n' as usize] = false;
    if lut1[d1 as usize] || lut2[d1 as usize] || lut2[d2 as usize] || lut3[d2 as usize] {
        return None;
    }
    if let Some(d3) = tail_delim {
        if lut3[d3 as usize] { return None; }
    }
    Some((lut1, d1, lut2, d2, lut3, tail_delim, cap_rest))
}

#[allow(clippy::too_many_arguments)]
fn subst_anchored_three_class_delim_rest_chunk(
    src: &[u8],
    lut1: &[bool; 256],
    d1: u8,
    lut2: &[bool; 256],
    d2: u8,
    lut3: &[bool; 256],
    tail_delim: Option<u8>,
    cap_rest: bool,
    repl: &[SubstRepl],
    dst: &mut Vec<u8>,
) -> bool {
    let plain_repl = !repl.iter().any(|p| matches!(p, SubstRepl::Case(_)));
    let lut1_neg_d1 = is_neg_single_lut(lut1, d1);
    let lut2_neg_d2 = is_neg_single_lut(lut2, d2);
    let lut3_neg_td = tail_delim.is_some_and(|d3| is_neg_single_lut(lut3, d3));
    let mut changed = false;
    let mut ls = 0usize;
    let n = src.len();
    while ls < n {
        let nl_opt = memchr::memchr(b'\n', &src[ls..]);
        let le = nl_opt.map_or(n, |r| ls + r);
        let sb = &src[ls..le];
        let p1_opt = if lut1_neg_d1 {
            memchr::memchr(d1, sb).filter(|&p| p > 0)
        } else {
            let mut p1 = 0usize;
            while p1 < sb.len() && lut1[sb[p1] as usize] { p1 += 1; }
            if p1 > 0 && sb.get(p1) == Some(&d1) { Some(p1) } else { None }
        };
        let matched = if let Some(p1) = p1_opt {
            let p2_opt = if lut2_neg_d2 {
                memchr::memchr(d2, &sb[p1 + 1..]).and_then(|rel| if rel > 0 { Some(p1 + 1 + rel) } else { None })
            } else {
                let mut p2 = p1 + 1;
                while p2 < sb.len() && lut2[sb[p2] as usize] { p2 += 1; }
                if p2 > p1 + 1 && sb.get(p2) == Some(&d2) { Some(p2) } else { None }
            };
            if let Some(p2) = p2_opt {
                let p3_opt = if lut3_neg_td {
                    let d3 = tail_delim.unwrap();
                    memchr::memchr(d3, &sb[p2 + 1..]).and_then(|rel| if rel > 0 { Some(p2 + 1 + rel) } else { None })
                } else {
                    let mut p3 = p2 + 1;
                    while p3 < sb.len() && lut3[sb[p3] as usize] { p3 += 1; }
                    if p3 > p2 + 1 && tail_delim.map_or(true, |d3| sb.get(p3) == Some(&d3)) {
                        Some(p3)
                    } else {
                        None
                    }
                };
                p3_opt.map(|p3| (p1, p2, p3))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((mp1, mp2, end3)) = matched {
            if !changed {
                dst.clear();
                dst.reserve(n);
                dst.extend_from_slice(&src[..ls]);
                changed = true;
            }
            let g1 = &sb[..mp1];
            let g2 = &sb[mp1 + 1..mp2];
            let g3 = &sb[mp2 + 1..end3];
            let g4 = if cap_rest {
                let rest_start = if tail_delim.is_some() { end3 + 1 } else { end3 };
                &sb[rest_start..]
            } else {
                b""
            };
            if plain_repl {
                for part in repl {
                    match part {
                        SubstRepl::Lit(lit) => {
                            if lit.len() == 1 { dst.push(lit[0]); } else { dst.extend_from_slice(lit); }
                        }
                        SubstRepl::Group(0) => dst.extend_from_slice(sb),
                        SubstRepl::Group(1) => dst.extend_from_slice(g1),
                        SubstRepl::Group(2) => dst.extend_from_slice(g2),
                        SubstRepl::Group(3) => dst.extend_from_slice(g3),
                        SubstRepl::Group(4) => dst.extend_from_slice(g4),
                        _ => {}
                    }
                }
            } else {
                let mut state = CaseState::default();
                for part in repl {
                    match part {
                        SubstRepl::Lit(lit) => {
                            if state.is_plain() { dst.extend_from_slice(lit); } else { push_styled_bytes(lit, &mut state, dst); }
                        }
                        SubstRepl::Group(0) => {
                            if state.is_plain() { dst.extend_from_slice(sb); } else { push_styled_bytes(sb, &mut state, dst); }
                        }
                        SubstRepl::Group(1) => {
                            if state.is_plain() { dst.extend_from_slice(g1); } else { push_styled_bytes(g1, &mut state, dst); }
                        }
                        SubstRepl::Group(2) => {
                            if state.is_plain() { dst.extend_from_slice(g2); } else { push_styled_bytes(g2, &mut state, dst); }
                        }
                        SubstRepl::Group(3) => {
                            if state.is_plain() { dst.extend_from_slice(g3); } else { push_styled_bytes(g3, &mut state, dst); }
                        }
                        SubstRepl::Group(4) => {
                            if state.is_plain() { dst.extend_from_slice(g4); } else { push_styled_bytes(g4, &mut state, dst); }
                        }
                        SubstRepl::Group(_) => {}
                        SubstRepl::Case(c) => state.apply(*c),
                    }
                }
            }
            if nl_opt.is_some() { dst.push(b'\n'); }
        } else if changed {
            let line_end_with_nl = if nl_opt.is_some() { le + 1 } else { le };
            dst.extend_from_slice(&src[ls..line_end_with_nl]);
        }
        ls = if nl_opt.is_some() { le + 1 } else { n };
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn subst_anchored_two_class_delim_rest_chunk(
    src: &[u8],
    lut1: &[bool; 256],
    mid: u8,
    lut2: &[bool; 256],
    tail_delim: Option<u8>,
    cap_rest: bool,
    repl: &[SubstRepl],
    dst: &mut Vec<u8>,
) -> bool {
    let plain_repl = !repl.iter().any(|p| matches!(p, SubstRepl::Case(_)));
    let lut1_neg_mid = is_neg_single_lut(lut1, mid);
    let lut2_neg_td = tail_delim.is_some_and(|d2| is_neg_single_lut(lut2, d2));
    let mut changed = false;
    let mut ls = 0usize;
    let n = src.len();
    while ls < n {
        let nl_opt = memchr::memchr(b'\n', &src[ls..]);
        let le = nl_opt.map_or(n, |r| ls + r);
        let sb = &src[ls..le];
        let p_opt = if lut1_neg_mid {
            memchr::memchr(mid, sb).filter(|&p| p > 0)
        } else {
            let mut p = 0usize;
            while p < sb.len() && lut1[sb[p] as usize] {
                p += 1;
            }
            if p > 0 && sb.get(p) == Some(&mid) { Some(p) } else { None }
        };
        let matched = if let Some(p) = p_opt {
            if lut2_neg_td {
                let d2 = tail_delim.unwrap();
                memchr::memchr(d2, &sb[p + 1..])
                    .and_then(|rel| if rel > 0 { Some((p, p + 1 + rel)) } else { None })
            } else {
                let mut q = p + 1;
                while q < sb.len() && lut2[sb[q] as usize] {
                    q += 1;
                }
                if q > p + 1 && tail_delim.map_or(true, |d2| sb.get(q) == Some(&d2)) {
                    Some((p, q))
                } else {
                    None
                }
            }
        } else {
            None
        };
        if let Some((mp, end2)) = matched {
            if !changed {
                dst.clear();
                dst.reserve(n);
                dst.extend_from_slice(&src[..ls]);
                changed = true;
            }
            let g1 = &sb[..mp];
            let g2 = &sb[mp + 1..end2];
            let g3 = if cap_rest {
                let rest_start = if tail_delim.is_some() { end2 + 1 } else { end2 };
                &sb[rest_start..]
            } else {
                b""
            };
            if plain_repl {
                for part in repl {
                    match part {
                        SubstRepl::Lit(lit) => {
                            if lit.len() == 1 { dst.push(lit[0]); } else { dst.extend_from_slice(lit); }
                        }
                        SubstRepl::Group(0) => dst.extend_from_slice(sb),
                        SubstRepl::Group(1) => dst.extend_from_slice(g1),
                        SubstRepl::Group(2) => dst.extend_from_slice(g2),
                        SubstRepl::Group(3) => dst.extend_from_slice(g3),
                        _ => {}
                    }
                }
            } else {
                let mut state = CaseState::default();
                for part in repl {
                    match part {
                        SubstRepl::Lit(lit) => {
                            if state.is_plain() {
                                dst.extend_from_slice(lit);
                            } else {
                                push_styled_bytes(lit, &mut state, dst);
                            }
                        }
                        SubstRepl::Group(0) => {
                            if state.is_plain() {
                                dst.extend_from_slice(sb);
                            } else {
                                push_styled_bytes(sb, &mut state, dst);
                            }
                        }
                        SubstRepl::Group(1) => {
                            if state.is_plain() {
                                dst.extend_from_slice(g1);
                            } else {
                                push_styled_bytes(g1, &mut state, dst);
                            }
                        }
                        SubstRepl::Group(2) => {
                            if state.is_plain() {
                                dst.extend_from_slice(g2);
                            } else {
                                push_styled_bytes(g2, &mut state, dst);
                            }
                        }
                        SubstRepl::Group(3) => {
                            if state.is_plain() {
                                dst.extend_from_slice(g3);
                            } else {
                                push_styled_bytes(g3, &mut state, dst);
                            }
                        }
                        SubstRepl::Group(_) => {}
                        SubstRepl::Case(c) => state.apply(*c),
                    }
                }
            }
            if nl_opt.is_some() {
                dst.push(b'\n');
            }
        } else if changed {
            let line_end_with_nl = if nl_opt.is_some() { le + 1 } else { le };
            dst.extend_from_slice(&src[ls..line_end_with_nl]);
        }
        ls = if nl_opt.is_some() { le + 1 } else { n };
    }
    changed
}

#[inline]
fn push_repl_two_delim_known(
    parts: &[SubstRepl],
    sb: &[u8],
    ms: usize,
    mp: usize,
    me: usize,
    dst: &mut Vec<u8>,
) {
    let g1 = &sb[ms..mp];
    let g2 = &sb[mp + 1..me];
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() {
                    dst.extend_from_slice(lit);
                } else {
                    push_styled_bytes(lit, &mut state, dst);
                }
            }
            SubstRepl::Group(0) => {
                if state.is_plain() {
                    dst.extend_from_slice(&sb[ms..me]);
                } else {
                    push_styled_bytes(&sb[ms..me], &mut state, dst);
                }
            }
            SubstRepl::Group(1) => {
                if state.is_plain() {
                    dst.extend_from_slice(g1);
                } else {
                    push_styled_bytes(g1, &mut state, dst);
                }
            }
            SubstRepl::Group(2) => {
                if state.is_plain() {
                    dst.extend_from_slice(g2);
                } else {
                    push_styled_bytes(g2, &mut state, dst);
                }
            }
            SubstRepl::Group(_) => {}
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn subst_two_class_delim_cap_chunk(
    src: &[u8],
    lut1: &[bool; 256],
    mid: u8,
    lut2: &[bool; 256],
    repl: &[SubstRepl],
    global: bool,
    dst: &mut Vec<u8>,
) -> bool {
    let n = src.len();
    let mut changed = false;
    let mut min_start = 0usize;

    // Fast same-length in-place patch paths for `\2<sep>\1` and `\1<sep>\2` (1-byte sep):
    // copies the entire 256 KiB chunk once via SIMD memcpy on first hit and only patches matched spans.
    enum TwoCapSameLen {
        SwapByte(u8),
        KeepByte(u8),
    }
    let same_len_mode = match repl {
        [SubstRepl::Group(2), SubstRepl::Lit(sep), SubstRepl::Group(1)] if sep.len() == 1 => {
            Some(TwoCapSameLen::SwapByte(sep[0]))
        }
        [SubstRepl::Group(1), SubstRepl::Lit(sep), SubstRepl::Group(2)] if sep.len() == 1 => {
            Some(TwoCapSameLen::KeepByte(sep[0]))
        }
        _ => None,
    };

    if let Some(sl_mode) = same_len_mode {
        match sl_mode {
            TwoCapSameLen::SwapByte(sep) => {
                if global {
                    for mp in memchr::memchr_iter(mid, src) {
                        if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                            continue;
                        }
                        let mut ms = mp - 1;
                        while ms > min_start && lut1[src[ms - 1] as usize] {
                            ms -= 1;
                        }
                        let mut me = mp + 2;
                        while me < n && lut2[src[me] as usize] {
                            me += 1;
                        }
                        if !changed {
                            dst.clear();
                            dst.extend_from_slice(src);
                            changed = true;
                        }
                        let g2_len = me - (mp + 1);
                        dst[ms..ms + g2_len].copy_from_slice(&src[mp + 1..me]);
                        dst[ms + g2_len] = sep;
                        dst[ms + g2_len + 1..me].copy_from_slice(&src[ms..mp]);
                        min_start = me;
                    }
                } else {
                    let mut search_pos = 0usize;
                    while search_pos < n {
                        let Some(rel) = memchr::memchr(mid, &src[search_pos..]) else { break };
                        let mp = search_pos + rel;
                        if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                            search_pos = mp + 1;
                            continue;
                        }
                        let mut ms = mp - 1;
                        while ms > min_start && lut1[src[ms - 1] as usize] {
                            ms -= 1;
                        }
                        let mut me = mp + 2;
                        while me < n && lut2[src[me] as usize] {
                            me += 1;
                        }
                        if !changed {
                            dst.clear();
                            dst.extend_from_slice(src);
                            changed = true;
                        }
                        let g2_len = me - (mp + 1);
                        dst[ms..ms + g2_len].copy_from_slice(&src[mp + 1..me]);
                        dst[ms + g2_len] = sep;
                        dst[ms + g2_len + 1..me].copy_from_slice(&src[ms..mp]);
                        match memchr::memchr(b'\n', &src[me..]) {
                            Some(r) => {
                                let nl_next = me + r + 1;
                                min_start = nl_next;
                                search_pos = nl_next;
                            }
                            None => break,
                        }
                    }
                }
            }
            TwoCapSameLen::KeepByte(sep) => {
                if global {
                    for mp in memchr::memchr_iter(mid, src) {
                        if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                            continue;
                        }
                        let mut me = mp + 2;
                        while me < n && lut2[src[me] as usize] {
                            me += 1;
                        }
                        if !changed {
                            dst.clear();
                            dst.extend_from_slice(src);
                            changed = true;
                        }
                        dst[mp] = sep;
                        min_start = me;
                    }
                } else {
                    let mut search_pos = 0usize;
                    while search_pos < n {
                        let Some(rel) = memchr::memchr(mid, &src[search_pos..]) else { break };
                        let mp = search_pos + rel;
                        if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                            search_pos = mp + 1;
                            continue;
                        }
                        let mut me = mp + 2;
                        while me < n && lut2[src[me] as usize] {
                            me += 1;
                        }
                        if !changed {
                            dst.clear();
                            dst.extend_from_slice(src);
                            changed = true;
                        }
                        dst[mp] = sep;
                        match memchr::memchr(b'\n', &src[me..]) {
                            Some(r) => {
                                let nl_next = me + r + 1;
                                min_start = nl_next;
                                search_pos = nl_next;
                            }
                            None => break,
                        }
                    }
                }
            }
        }
        return changed;
    }

    let plain_repl = !repl.iter().any(|p| matches!(p, SubstRepl::Case(_)));
    let mut write_pos = 0usize;
    let emit_match = |ms: usize, mp: usize, me: usize, dst: &mut Vec<u8>, changed: &mut bool, write_pos: &mut usize| {
        if !*changed {
            dst.clear();
            dst.reserve(n);
            *changed = true;
        }
        dst.extend_from_slice(&src[*write_pos..ms]);
        if plain_repl {
            let g1 = &src[ms..mp];
            let g2 = &src[mp + 1..me];
            for p in repl {
                match p {
                    SubstRepl::Lit(lit) => {
                        if lit.len() == 1 { dst.push(lit[0]); } else { dst.extend_from_slice(lit); }
                    }
                    SubstRepl::Group(0) => dst.extend_from_slice(&src[ms..me]),
                    SubstRepl::Group(1) => dst.extend_from_slice(g1),
                    SubstRepl::Group(2) => dst.extend_from_slice(g2),
                    _ => {}
                }
            }
        } else {
            push_repl_two_delim_known(repl, src, ms, mp, me, dst);
        }
        *write_pos = me;
    };

    if global {
        for mp in memchr::memchr_iter(mid, src) {
            if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                continue;
            }
            let mut ms = mp - 1;
            while ms > min_start && lut1[src[ms - 1] as usize] {
                ms -= 1;
            }
            let mut me = mp + 2;
            while me < n && lut2[src[me] as usize] {
                me += 1;
            }
            emit_match(ms, mp, me, dst, &mut changed, &mut write_pos);
            min_start = me;
        }
    } else {
        let mut search_pos = 0usize;
        while search_pos < n {
            let Some(rel) = memchr::memchr(mid, &src[search_pos..]) else { break };
            let mp = search_pos + rel;
            if mp <= min_start || mp + 1 >= n || !lut1[src[mp - 1] as usize] || !lut2[src[mp + 1] as usize] {
                search_pos = mp + 1;
                continue;
            }
            let mut ms = mp - 1;
            while ms > min_start && lut1[src[ms - 1] as usize] {
                ms -= 1;
            }
            let mut me = mp + 2;
            while me < n && lut2[src[me] as usize] {
                me += 1;
            }
            emit_match(ms, mp, me, dst, &mut changed, &mut write_pos);
            match memchr::memchr(b'\n', &src[me..]) {
                Some(r) => {
                    let nl_next = me + r + 1;
                    min_start = nl_next;
                    search_pos = nl_next;
                }
                None => break,
            }
        }
    }
    if changed {
        dst.extend_from_slice(&src[write_pos..]);
    }
    changed
}

/// Matches `(CLASS1)D1(CLASS2)D2(CLASS3)` where each `CLASS` is an ASCII `[...]+` / `[^...]+` /
/// `\d+` class accepted by `parse_sed_ascii_class_plus`, `D1`/`D2` are single plain ASCII
/// delimiter bytes with `!lut1[D1]` and `!lut2[D2]` (guaranteeing exact greedy leftmost-first
/// matching without regex engine overhead).
fn parse_sed_three_class_delim_cap(
    fast: &FastRegex,
    repl: &[SubstRepl],
) -> Option<(Box<[bool; 256]>, u8, Box<[bool; 256]>, u8, Box<[bool; 256]>)> {
    if fast.icase || repl.iter().any(|p| matches!(p, SubstRepl::Group(g) if *g > 3)) {
        return None;
    }
    let bs = fast.raw_pat.as_bytes();
    let scan_group = |open: usize| -> Option<usize> {
        if bs.get(open) != Some(&b'(') || bs.get(open + 1) == Some(&b'?') {
            return None;
        }
        let mut i = open + 1;
        let mut in_class = false;
        while i < bs.len() {
            let b = bs[i];
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_class {
                if b == b']' { in_class = false; }
            } else {
                match b {
                    b'[' => {
                        in_class = true;
                        if bs.get(i + 1) == Some(&b'^') { i += 1; }
                        if bs.get(i + 1) == Some(&b']') { i += 1; }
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
    let close1 = scan_group(0)?;
    let &d1 = bs.get(close1 + 1)?;
    if d1 >= 0x80 || d1 == b'\n' || b"^$.[]|()*+?{}\\".contains(&d1) {
        return None;
    }
    let close2 = scan_group(close1 + 2)?;
    let &d2 = bs.get(close2 + 1)?;
    if d2 >= 0x80 || d2 == b'\n' || b"^$.[]|()*+?{}\\".contains(&d2) {
        return None;
    }
    let close3 = scan_group(close2 + 2)?;
    if close3 + 1 != bs.len() {
        return None;
    }
    let g1_str = std::str::from_utf8(&bs[1..close1]).ok()?;
    let g2_str = std::str::from_utf8(&bs[close1 + 3..close2]).ok()?;
    let g3_str = std::str::from_utf8(&bs[close2 + 3..close3]).ok()?;
    let mut lut1 = parse_sed_ascii_class_plus(g1_str, false)?;
    let mut lut2 = parse_sed_ascii_class_plus(g2_str, false)?;
    let mut lut3 = parse_sed_ascii_class_plus(g3_str, false)?;
    lut1[b'\n' as usize] = false;
    lut2[b'\n' as usize] = false;
    lut3[b'\n' as usize] = false;
    if lut1[d1 as usize] || lut2[d2 as usize] {
        return None;
    }
    Some((lut1, d1, lut2, d2, lut3))
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn push_repl_three_delim_known(
    parts: &[SubstRepl],
    sb: &[u8],
    ms: usize,
    mp1: usize,
    mp2: usize,
    me: usize,
    dst: &mut Vec<u8>,
) {
    let g1 = &sb[ms..mp1];
    let g2 = &sb[mp1 + 1..mp2];
    let g3 = &sb[mp2 + 1..me];
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() { dst.extend_from_slice(lit); } else { push_styled_bytes(lit, &mut state, dst); }
            }
            SubstRepl::Group(0) => {
                if state.is_plain() { dst.extend_from_slice(&sb[ms..me]); } else { push_styled_bytes(&sb[ms..me], &mut state, dst); }
            }
            SubstRepl::Group(1) => {
                if state.is_plain() { dst.extend_from_slice(g1); } else { push_styled_bytes(g1, &mut state, dst); }
            }
            SubstRepl::Group(2) => {
                if state.is_plain() { dst.extend_from_slice(g2); } else { push_styled_bytes(g2, &mut state, dst); }
            }
            SubstRepl::Group(3) => {
                if state.is_plain() { dst.extend_from_slice(g3); } else { push_styled_bytes(g3, &mut state, dst); }
            }
            SubstRepl::Group(_) => {}
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn subst_three_class_delim_cap_chunk(
    src: &[u8],
    lut1: &[bool; 256],
    d1: u8,
    lut2: &[bool; 256],
    d2: u8,
    lut3: &[bool; 256],
    repl: &[SubstRepl],
    global: bool,
    dst: &mut Vec<u8>,
) -> bool {
    let plain_repl = !repl.iter().any(|p| matches!(p, SubstRepl::Case(_)));
    let mut changed = false;
    let mut write_pos = 0usize;
    let mut min_start = 0usize;
    let n = src.len();
    let emit_match = |ms: usize, mp1: usize, mp2: usize, me: usize, dst: &mut Vec<u8>, changed: &mut bool, write_pos: &mut usize| {
        if !*changed {
            dst.clear();
            dst.reserve(n);
            *changed = true;
        }
        dst.extend_from_slice(&src[*write_pos..ms]);
        if plain_repl {
            let g1 = &src[ms..mp1];
            let g2 = &src[mp1 + 1..mp2];
            let g3 = &src[mp2 + 1..me];
            for p in repl {
                match p {
                    SubstRepl::Lit(lit) => {
                        if lit.len() == 1 { dst.push(lit[0]); } else { dst.extend_from_slice(lit); }
                    }
                    SubstRepl::Group(0) => dst.extend_from_slice(&src[ms..me]),
                    SubstRepl::Group(1) => dst.extend_from_slice(g1),
                    SubstRepl::Group(2) => dst.extend_from_slice(g2),
                    SubstRepl::Group(3) => dst.extend_from_slice(g3),
                    _ => {}
                }
            }
        } else {
            push_repl_three_delim_known(repl, src, ms, mp1, mp2, me, dst);
        }
        *write_pos = me;
    };
    if global {
        for mp1 in memchr::memchr_iter(d1, src) {
            if mp1 <= min_start || mp1 + 3 >= n || !lut1[src[mp1 - 1] as usize] || !lut2[src[mp1 + 1] as usize] {
                continue;
            }
            let mut mp2 = mp1 + 2;
            while mp2 < n && lut2[src[mp2] as usize] {
                mp2 += 1;
            }
            if mp2 + 1 >= n || src[mp2] != d2 || !lut3[src[mp2 + 1] as usize] {
                continue;
            }
            let mut ms = mp1 - 1;
            while ms > min_start && lut1[src[ms - 1] as usize] {
                ms -= 1;
            }
            let mut me = mp2 + 2;
            while me < n && lut3[src[me] as usize] {
                me += 1;
            }
            emit_match(ms, mp1, mp2, me, dst, &mut changed, &mut write_pos);
            min_start = me;
        }
    } else {
        let mut search_pos = 0usize;
        while search_pos < n {
            let Some(rel) = memchr::memchr(d1, &src[search_pos..]) else { break };
            let mp1 = search_pos + rel;
            if mp1 <= min_start || mp1 + 3 >= n || !lut1[src[mp1 - 1] as usize] || !lut2[src[mp1 + 1] as usize] {
                search_pos = mp1 + 1;
                continue;
            }
            let mut mp2 = mp1 + 2;
            while mp2 < n && lut2[src[mp2] as usize] {
                mp2 += 1;
            }
            if mp2 + 1 >= n || src[mp2] != d2 || !lut3[src[mp2 + 1] as usize] {
                search_pos = mp1 + 1;
                continue;
            }
            let mut ms = mp1 - 1;
            while ms > min_start && lut1[src[ms - 1] as usize] {
                ms -= 1;
            }
            let mut me = mp2 + 2;
            while me < n && lut3[src[me] as usize] {
                me += 1;
            }
            emit_match(ms, mp1, mp2, me, dst, &mut changed, &mut write_pos);
            match memchr::memchr(b'\n', &src[me..]) {
                Some(r) => {
                    let nl_next = me + r + 1;
                    min_start = nl_next;
                    search_pos = nl_next;
                }
                None => break,
            }
        }
    }
    if changed {
        dst.extend_from_slice(&src[write_pos..]);
    }
    changed
}

#[inline]
fn push_repl_two_delim_cap(
    parts: &[SubstRepl],
    sb: &[u8],
    ms: usize,
    me: usize,
    pre: usize,
    mid: u8,
    suf: usize,
    dst: &mut Vec<u8>,
) {
    let inner = &sb[ms + pre..me - suf];
    let split = memchr::memchr(mid, inner).unwrap_or(inner.len());
    let g1 = &inner[..split];
    let g2 = if split < inner.len() { &inner[split + 1..] } else { b"" };
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() {
                    dst.extend_from_slice(lit);
                } else {
                    push_styled_bytes(lit, &mut state, dst);
                }
            }
            SubstRepl::Group(0) => {
                if state.is_plain() {
                    dst.extend_from_slice(&sb[ms..me]);
                } else {
                    push_styled_bytes(&sb[ms..me], &mut state, dst);
                }
            }
            SubstRepl::Group(1) => {
                if state.is_plain() {
                    dst.extend_from_slice(g1);
                } else {
                    push_styled_bytes(g1, &mut state, dst);
                }
            }
            SubstRepl::Group(2) => {
                if state.is_plain() {
                    dst.extend_from_slice(g2);
                } else {
                    push_styled_bytes(g2, &mut state, dst);
                }
            }
            SubstRepl::Group(_) => {}
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
}

#[inline]
fn push_repl_fixed_cap(parts: &[SubstRepl], sb: &[u8], ms: usize, me: usize, pre: usize, suf: usize, dst: &mut Vec<u8>) {
    let mut state = CaseState::default();
    for p in parts {
        match p {
            SubstRepl::Lit(lit) => {
                if state.is_plain() {
                    dst.extend_from_slice(lit);
                } else {
                    push_styled_bytes(lit, &mut state, dst);
                }
            }
            SubstRepl::Group(0) => {
                if state.is_plain() {
                    dst.extend_from_slice(&sb[ms..me]);
                } else {
                    push_styled_bytes(&sb[ms..me], &mut state, dst);
                }
            }
            SubstRepl::Group(1) => {
                let slice = &sb[ms + pre..me - suf];
                if state.is_plain() {
                    dst.extend_from_slice(slice);
                } else {
                    push_styled_bytes(slice, &mut state, dst);
                }
            }
            SubstRepl::Group(_) => {}
            SubstRepl::Case(c) => state.apply(*c),
        }
    }
}

/// True when `fast` can safely be searched across a whole 256 KiB multi-line chunk without
/// changing match positions vs per-line execution (cannot match empty or `\n`, has no `.`,
/// no anchors, no negated or POSIX classes, no control bytes `< 0x20`, no inline flags, and
/// only explicitly newline-free escapes).
fn is_re_chunk_safe(fast: &FastRegex) -> bool {
    if fast.raw_pat.is_empty() || fast.utf8.is_match(b"") || fast.utf8.is_match(b"\n") {
        return false;
    }
    let bs = fast.raw_pat.as_bytes();
    let mut i = 0;
    while i < bs.len() {
        let b = bs[i];
        if b < 0x20 || matches!(b, b'^' | b'$' | b'.') {
            return false;
        }
        if (b == b'(' && bs.get(i + 1) == Some(&b'?')) || (b == b'[' && bs.get(i + 1) == Some(&b':')) {
            return false;
        }
        if b == b'\\' {
            i += 1;
            let Some(&next) = bs.get(i) else { return false };
            if !matches!(
                next,
                b'd' | b'w' | b'S' | b'\\' | b'.' | b'+' | b'*' | b'?' | b'(' | b')'
                    | b'[' | b']' | b'{' | b'}' | b'|' | b'^' | b'$' | b'/' | b'-'
                    | b',' | b'=' | b':' | b'_'
            ) {
                return false;
            }
        }
        i += 1;
    }
    true
}

/// Fast 256 KiB chunked streaming path for single unconditional `y/src/dst/`
/// (both ASCII in-place LUT and self-synchronizing UTF-8 lead-byte scan).
#[allow(clippy::too_many_arguments)]
fn try_fast_trans(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if sep != b'\n' || quiet || cmds.len() != 1 {
        return None;
    }
    let c = &cmds[0];
    if c.addr.start.is_some() || c.addr.negate {
        return None;
    }
    let tm = match &c.action {
        Action::Trans(tm) => tm,
        _ => return None,
    };
    if let Some(lut) = tm.ascii_lut {
        if lut[b'\n' as usize] != b'\n' {
            return None;
        }
        let mut stdin = stdin;
        let mut buf = vec![0u8; 256 * 1024];
        let mut had_read_err = false;
        let mut unterminated_out = false;
        for entry in files {
            let mut raw_rd: File = match entry {
                None => match stdin.take() {
                    Some(f) => f,
                    None => continue,
                },
                Some(p) => match sed_open_file(p) {
                    Ok(f) => f,
                    Err((true, msg)) => {
                        let _ = out.flush();
                        return Some(Err(msg));
                    }
                    Err((false, msg)) => {
                        if abort_on_read_err {
                            return Some(Err(msg));
                        }
                        io.errf(format_args!("sed: {}\n", msg));
                        had_read_err = true;
                        continue;
                    }
                },
            };
            let mut last_byte: Option<u8> = None;
            loop {
                let n = match raw_rd.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
                };
                if unterminated_out {
                    if let Err(e) = out.write_all(b"\n") {
                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                    }
                    unterminated_out = false;
                }
                for b in &mut buf[..n] {
                    *b = lut[*b as usize];
                }
                last_byte = Some(buf[n - 1]);
                if let Err(e) = out.write_all(&buf[..n]) {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
            }
            if last_byte.is_some_and(|b| b != b'\n') {
                unterminated_out = true;
            }
        }
        return Some(match out.flush() {
            Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
            Err(e) if is_broken_pipe(&e) => Ok(141),
            Err(e) => Err(e.to_string()),
        });
    }
    // UTF-8 chunked `y///`: UTF-8 is self-synchronizing (lead bytes never appear as continuation
    // bytes), so filtering with `lead_hit[256]` skips non-matching bytes at full memory bandwidth.
    if tm.pairs.iter().any(|&(f, _)| f == '\n') {
        return None;
    }
    let mut lead_hit = [false; 256];
    let mut rules: Vec<([u8; 4], u8, [u8; 4], u8)> = Vec::with_capacity(tm.pairs.len());
    for &(fc, tc) in tm.pairs.iter().rev() {
        let mut fb = [0u8; 4];
        let fl = fc.encode_utf8(&mut fb).len() as u8;
        if rules.iter().any(|&(sb, sl, _, _)| sl == fl && sb[..sl as usize] == fb[..fl as usize]) {
            continue;
        }
        let mut tb = [0u8; 4];
        let tl = tc.encode_utf8(&mut tb).len() as u8;
        lead_hit[fb[0] as usize] = true;
        rules.push((fb, fl, tb, tl));
    }
    let mut stdin = stdin;
    let mut buf = vec![0u8; 256 * 1024];
    let mut out_chunk: Vec<u8> = Vec::with_capacity(256 * 1024 + 4096);
    let mut had_read_err = false;
    let mut unterminated_out = false;
    for entry in files {
        let mut raw_rd: File = match entry {
            None => match stdin.take() {
                Some(f) => f,
                None => continue,
            },
            Some(p) => match sed_open_file(p) {
                Ok(f) => f,
                Err((true, msg)) => {
                    let _ = out.flush();
                    return Some(Err(msg));
                }
                Err((false, msg)) => {
                    if abort_on_read_err {
                        return Some(Err(msg));
                    }
                    io.errf(format_args!("sed: {}\n", msg));
                    had_read_err = true;
                    continue;
                }
            },
        };
        let mut valid = 0usize;
        let mut eof = false;
        let mut last_byte: Option<u8> = None;
        while !eof || valid > 0 {
            while !eof && valid < buf.len() {
                match raw_rd.read(&mut buf[valid..]) {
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
            } else if let Some(nl) = memchr::memrchr(b'\n', &buf[..valid]) {
                nl + 1
            } else {
                // Keep up to 3 trailing bytes in case a multibyte UTF-8 sequence straddles the chunk.
                let mut c = valid.saturating_sub(3);
                while c > 0 && (buf[c] & 0xC0) == 0x80 {
                    c -= 1;
                }
                if c == 0 { valid } else { c }
            };
            if unterminated_out {
                if let Err(e) = out.write_all(b"\n") {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
                unterminated_out = false;
            }
            let chunk = &buf[..cut];
            out_chunk.clear();
            let mut copy_from = 0usize;
            let mut i = 0usize;
            while i < chunk.len() {
                let b = chunk[i];
                if !lead_hit[b as usize] {
                    i += 1;
                    continue;
                }
                let mut matched = false;
                for &(ref sb, sl, ref tb, tl) in &rules {
                    let sl = sl as usize;
                    if sb[0] == b && i + sl <= chunk.len() && chunk[i..i + sl] == sb[..sl] {
                        out_chunk.extend_from_slice(&chunk[copy_from..i]);
                        out_chunk.extend_from_slice(&tb[..tl as usize]);
                        i += sl;
                        copy_from = i;
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    i += 1;
                }
            }
            let wr = if copy_from == 0 {
                out.write_all(chunk)
            } else {
                out_chunk.extend_from_slice(&chunk[copy_from..]);
                out.write_all(&out_chunk)
            };
            if let Err(e) = wr {
                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
            }
            if !chunk.is_empty() {
                last_byte = Some(chunk[chunk.len() - 1]);
            }
            if cut < valid {
                buf.copy_within(cut..valid, 0);
            }
            valid -= cut;
        }
        if last_byte.is_some_and(|b| b != b'\n') {
            unterminated_out = true;
        }
    }
    Some(match out.flush() {
        Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
        Err(e) if is_broken_pipe(&e) => Ok(141),
        Err(e) => Err(e.to_string()),
    })
}

/// Parse a simple ASCII `[...]+` / `[^...]+` ERE/BRE class (e.g. `[0-9]+`, `[a-zA-Z0-9_]+`, `[^,]+`)
/// into a 256-byte LUT for regex-free chunked `sed` substitution.
fn parse_sed_ascii_class_plus(pat: &str, icase: bool) -> Option<Box<[bool; 256]>> {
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
    if body.is_empty() || body.windows(2).any(|w| w == b"[:") || body.iter().any(|&b| b >= 0x80) {
        return None;
    }
    let mut atoms: Vec<(u8, bool)> = Vec::with_capacity(body.len());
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
                b't' => b'\t',
                b'n' => b'\n',
                b'r' => b'\r',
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
    Some(lut)
}

/// Fast byte-safe streaming path for simple `sed [-E] [-n] 's/.../.../[g][N][p]'` scripts
/// and single regex-addressed `/addr/s/pat/rep/[g]`.
#[allow(clippy::too_many_arguments)]
fn try_fast_subst(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if sep != b'\n' || cmds.is_empty() {
        return None;
    }

    // Fast chunked path for single regex-addressed `/addr/s/pat/rep/[g]` (with optional `!`).
    if cmds.len() == 1 && !quiet && cmds[0].addr.end.is_none() {
        if let (
            Some(Addr::Regex(Some(SedRegex::Fast(addr_fast)))),
            Action::Subst(sc),
        ) = (&cmds[0].addr.start, &cmds[0].action)
        {
            if !sc.print && !sc.exec && sc.wfile.is_none() && sc.nth <= 1 {
                if let (Some(SedRegex::Fast(subst_fast)), Some(rep)) = (&sc.re, sc.simple_repl.as_deref()) {
                    if !subst_fast.has_posix_alts() {
                    let addr_lit = if is_plain_lit_pat(addr_fast) {
                        Some(memchr::memmem::Finder::new(addr_fast.raw_pat.as_bytes()))
                    } else {
                        None
                    };
                    let subst_lit = if is_plain_lit_pat(subst_fast) {
                        Some((memchr::memmem::Finder::new(subst_fast.raw_pat.as_bytes()), subst_fast.raw_pat.as_bytes()))
                    } else {
                        None
                    };
                    let negate = cmds[0].addr.negate;
                    let mut stdin = stdin;
                    let mut line_buf = vec![0u8; 256 * 1024];
                    let mut scratch = Vec::with_capacity(256 * 1024);
                    let mut had_read_err = false;
                    let mut unterminated_out = false;
                    let apply_line = |line: &[u8], dst: &mut Vec<u8>| {
                        let hit = if let Some(ref af) = addr_lit {
                            af.find(line).is_some()
                        } else {
                            let is_utf8 = line.is_ascii() || std::str::from_utf8(line).is_ok();
                            let re = if is_utf8 { &addr_fast.utf8 } else { addr_fast.pick(line) };
                            re.is_match(line)
                        };
                        if hit == negate {
                            dst.extend_from_slice(line);
                            return;
                        }
                        if let Some((ref sf, pat_b)) = subst_lit {
                            if sc.global {
                                let mut last = 0usize;
                                for pos in sf.find_iter(line) {
                                    dst.extend_from_slice(&line[last..pos]);
                                    dst.extend_from_slice(rep);
                                    last = pos + pat_b.len();
                                }
                                dst.extend_from_slice(&line[last..]);
                            } else if let Some(pos) = sf.find(line) {
                                dst.extend_from_slice(&line[..pos]);
                                dst.extend_from_slice(rep);
                                dst.extend_from_slice(&line[pos + pat_b.len()..]);
                            } else {
                                dst.extend_from_slice(line);
                            }
                            return;
                        }
                        let is_utf8 = line.is_ascii() || std::str::from_utf8(line).is_ok();
                        let re = if is_utf8 { &subst_fast.utf8 } else { subst_fast.pick(line) };
                        let Some(first_m) = re.find(line) else {
                            dst.extend_from_slice(line);
                            return;
                        };
                        let mut m = first_m;
                        let mut write_pos = 0usize;
                        let mut prev_match_end = 0usize;
                        let mut prev_nonempty = false;
                        loop {
                            let ms = m.start();
                            let me = m.end();
                            let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                            if !skip_empty {
                                dst.extend_from_slice(&line[write_pos..ms]);
                                dst.extend_from_slice(rep);
                                prev_nonempty = me > ms;
                                prev_match_end = me;
                                write_pos = me;
                                if !sc.global {
                                    break;
                                }
                            }
                            let next_pos = if ms == me {
                                match advance_after_empty(line, me, is_utf8) {
                                    Some(np) => np,
                                    None => break,
                                }
                            } else {
                                me
                            };
                            if next_pos > line.len() {
                                break;
                            }
                            match re.find_at(line, next_pos) {
                                Some(nm) => m = nm,
                                None => break,
                            }
                        }
                        dst.extend_from_slice(&line[write_pos..]);
                    };
                    for entry in files {
                        let mut raw_rd: File = match entry {
                            None => match stdin.take() {
                                Some(f) => f,
                                None => continue,
                            },
                            Some(p) => match sed_open_file(p) {
                                Ok(f) => f,
                                Err((true, msg)) => {
                                    let _ = out.flush();
                                    return Some(Err(msg));
                                }
                                Err((false, msg)) => {
                                    if abort_on_read_err {
                                        return Some(Err(msg));
                                    }
                                    io.errf(format_args!("sed: {}\n", msg));
                                    had_read_err = true;
                                    continue;
                                }
                            },
                        };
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
                                0
                            };
                            if cut == 0 {
                                line_buf.resize(line_buf.len() * 2, 0);
                                continue;
                            }
                            scratch.clear();
                            if unterminated_out {
                                scratch.push(b'\n');
                                unterminated_out = false;
                            }
                            let chunk = &line_buf[..cut];
                            let mut start = 0usize;
                            for nl in memchr::memchr_iter(b'\n', chunk) {
                                apply_line(&chunk[start..nl], &mut scratch);
                                scratch.push(b'\n');
                                start = nl + 1;
                            }
                            if start < chunk.len() {
                                apply_line(&chunk[start..], &mut scratch);
                                unterminated_out = true;
                            }
                            if !scratch.is_empty() {
                                if let Err(e) = out.write_all(&scratch) {
                                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                }
                            }
                            if cut < valid {
                                line_buf.copy_within(cut..valid, 0);
                            }
                            valid -= cut;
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
        }
    }

    for c in cmds {
        if c.addr.start.is_some() || c.addr.negate {
            return None;
        }
        match &c.action {
            Action::Subst(sc) if matches!(sc.re, Some(SedRegex::Fast(ref f)) if !f.has_posix_alts()) && sc.wfile.is_none() && !sc.exec => {}
            _ => return None,
        }
    }
    let mut stdin = stdin;
    let mut line_buf = Vec::with_capacity(4096);
    let mut had_read_err = false;

    // Single-pass zero-allocation path for single `s/pat/repl/[g][N][p]` (including \u/\U/\l/\L/\E)
    if cmds.len() == 1 {
        if let Action::Subst(sc) = &cmds[0].action {
            {
                let fast = match sc.re.as_ref().unwrap() {
                    SedRegex::Fast(f) => f,
                    _ => unreachable!(),
                };
                let mut utf8_locs = fast.utf8.capture_locations();
                let mut raw_locs: Option<CaptureLocations> = None;
                let want_nth = if sc.nth > 0 { sc.nth } else { 1 };
                let direct_stream = !sc.print && !quiet && want_nth <= 1;
                // Whole-chunk SIMD `memmem` fast path for unconditional literal `s/pat/rep/g`.
                let lit_subst = if direct_stream && sc.global && is_plain_lit_pat(fast) {
                    sc.simple_repl.as_deref().map(|rep| (memchr::memmem::Finder::new(fast.raw_pat.as_bytes()), fast.raw_pat.as_bytes(), rep))
                } else {
                    None
                };
                let mut scratch: Vec<u8> = if direct_stream { Vec::with_capacity(256 * 1024) } else { Vec::with_capacity(4096) };
                let mut unterminated_out = false;

                struct AnchorDelimSpec {
                    segs: Vec<(u8, bool, bool)>, // (delim_byte, plus_not_star, captured)
                    end_seg: Option<(u8, bool, bool)>, // trailing `([^D]*)$` / `([^D]+)$`
                    tail_kind: u8, // 0=none, 1=.*, 2=.+, 3=$
                }
                fn parse_sed_anchor_delim_cap(fast: &FastRegex, repl: &[SubstRepl]) -> Option<AnchorDelimSpec> {
                    if fast.icase {
                        return None;
                    }
                    let b = fast.raw_pat.as_bytes();
                    if b.first() != Some(&b'^') {
                        return None;
                    }
                    let mut i = 1usize;
                    let mut segs: Vec<(u8, bool, bool)> = Vec::new();
                    let mut end_seg: Option<(u8, bool, bool)> = None;
                    let mut n_groups = 0usize;
                    let parse_class_byte = |b: &[u8], pos: usize| -> Option<(u8, usize)> {
                        let c = *b.get(pos)?;
                        if c == b'\\' {
                            let esc = *b.get(pos + 1)?;
                            if esc < 0x80 && !esc.is_ascii_alphanumeric() && esc != b'\n' {
                                Some((esc, pos + 2))
                            } else {
                                None
                            }
                        } else if c < 0x80 && !matches!(c, b'\n' | b']' | b'^' | b'-') {
                            Some((c, pos + 1))
                        } else {
                            None
                        }
                    };
                    let match_lit_delim = |b: &[u8], pos: usize, d: u8| -> Option<usize> {
                        let c = *b.get(pos)?;
                        if c == b'\\' {
                            let esc = *b.get(pos + 1)?;
                            if esc == d && !esc.is_ascii_alphanumeric() { Some(pos + 2) } else { None }
                        } else if c == d && !matches!(c, b'.' | b'^' | b'$' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'|') {
                            Some(pos + 1)
                        } else {
                            None
                        }
                    };
                    while i < b.len() && segs.len() < 6 {
                        let save = i;
                        let captured = b.get(i) == Some(&b'(');
                        if captured { i += 1; }
                        if b.get(i) != Some(&b'[') || b.get(i + 1) != Some(&b'^') {
                            i = save;
                            break;
                        }
                        let Some((d, next_i)) = parse_class_byte(b, i + 2) else {
                            i = save;
                            break;
                        };
                        if b.get(next_i) != Some(&b']') {
                            i = save;
                            break;
                        }
                        let plus = match b.get(next_i + 1) {
                            Some(&b'*') => false,
                            Some(&b'+') => true,
                            _ => {
                                i = save;
                                break;
                            }
                        };
                        let mut after = next_i + 2;
                        if captured {
                            if b.get(after) != Some(&b')') {
                                i = save;
                                break;
                            }
                            after += 1;
                        }
                        if let Some(after_d) = match_lit_delim(b, after, d) {
                            if captured { n_groups += 1; }
                            segs.push((d, plus, captured));
                            i = after_d;
                        } else if b.get(after) == Some(&b'$') && after + 1 == b.len() {
                            if captured { n_groups += 1; }
                            end_seg = Some((d, plus, captured));
                            i = after + 1;
                            break;
                        } else {
                            i = save;
                            break;
                        }
                    }
                    if segs.is_empty() || n_groups > 6 {
                        return None;
                    }
                    let tail_kind = if end_seg.is_some() {
                        3u8
                    } else {
                        match &b[i..] {
                            b"" => 0u8,
                            b".*" | b".*$" => 1u8,
                            b".+" | b".+$" => 2u8,
                            b"$" => 3u8,
                            _ => return None,
                        }
                    };
                    if !repl.iter().all(|r| match r {
                        SubstRepl::Lit(_) => true,
                        SubstRepl::Group(g) => *g <= n_groups,
                        _ => false,
                    }) {
                        return None;
                    }
                    Some(AnchorDelimSpec { segs, end_seg, tail_kind })
                }

                // Chunked 256 KiB streaming modes for direct_stream single-cmd s///
                enum DirectMode<'a> {
                    AnchorPrefix(&'a [u8]),
                    AnchorSuffix(&'a [u8]),
                    AnchorDelimCap(AnchorDelimSpec),
                    LitFirst(memchr::memmem::Finder<'a>, &'a [u8], &'a [u8]),
                    LitIcase(&'a [u8], u8, u8, &'a [u8]),
                    ChunkAsciiClassPlus(Box<[bool; 256]>, &'a [u8]),
                    ChunkSingleClassCap(Box<[bool; 256]>),
                    ChunkSimpleRegex(&'a [u8]),
                    ChunkPrefixClassCap(memchr::memmem::Finder<'a>, usize, Box<[bool; 256]>, &'a [u8]),
                    ChunkTwoClassDelimCap(Box<[bool; 256]>, u8, Box<[bool; 256]>),
                    ChunkAnchoredTwoClassDelimRest(Box<[bool; 256]>, u8, Box<[bool; 256]>, Option<u8>, bool),
                    ChunkAnchoredThreeClassDelimRest(Box<[bool; 256]>, u8, Box<[bool; 256]>, u8, Box<[bool; 256]>, Option<u8>, bool),
                    ChunkThreeClassDelimCap(Box<[bool; 256]>, u8, Box<[bool; 256]>, u8, Box<[bool; 256]>),
                    ChunkFixedCapRegex(usize, usize),
                    ChunkTwoDelimCapRegex(usize, u8, usize),
                    ChunkCaptureRegex,
                    LineSimpleRegex(&'a [u8]),
                    LineCaptureRegex,
                }
                let direct_mode: Option<DirectMode<'_>> = if direct_stream && lit_subst.is_none() {
                    if let Some(rep) = sc.simple_repl.as_deref() {
                        if !fast.icase && fast.raw_pat == "^" {
                            Some(DirectMode::AnchorPrefix(rep))
                        } else if !fast.icase && fast.raw_pat == "$" {
                            Some(DirectMode::AnchorSuffix(rep))
                        } else if !sc.global && is_plain_lit_pat(fast) {
                            Some(DirectMode::LitFirst(
                                memchr::memmem::Finder::new(fast.raw_pat.as_bytes()),
                                fast.raw_pat.as_bytes(),
                                rep,
                            ))
                        } else if is_plain_ascii_icase_lit_pat(fast) {
                            let pb = fast.raw_pat.as_bytes();
                            Some(DirectMode::LitIcase(
                                pb,
                                pb[0].to_ascii_lowercase(),
                                pb[0].to_ascii_uppercase(),
                                rep,
                            ))
                        } else if is_re_chunk_safe(fast) {
                            if let Some(mut lut) = parse_sed_ascii_class_plus(&fast.raw_pat, fast.icase) {
                                // `sed` matches line-by-line (newline never inside pattern space).
                                lut[b'\n' as usize] = false;
                                Some(DirectMode::ChunkAsciiClassPlus(lut, rep))
                            } else {
                                Some(DirectMode::ChunkSimpleRegex(rep))
                            }
                        } else {
                            Some(DirectMode::LineSimpleRegex(rep))
                        }
                    } else if let Some(lut) = parse_sed_single_class_cap(fast, &sc.repl, sc.nth) {
                        Some(DirectMode::ChunkSingleClassCap(lut))
                    } else if let Some((lut1, mid, lut2)) = parse_sed_two_class_delim_cap(fast, &sc.repl) {
                        Some(DirectMode::ChunkTwoClassDelimCap(lut1, mid, lut2))
                    } else if let Some((lut1, mid, lut2, td, cap_rest)) = parse_sed_anchored_two_class_delim_rest(fast, &sc.repl, sc.nth) {
                        Some(DirectMode::ChunkAnchoredTwoClassDelimRest(lut1, mid, lut2, td, cap_rest))
                    } else if let Some((lut1, d1, lut2, d2, lut3, td, cap_rest)) = parse_sed_anchored_three_class_delim_rest(fast, &sc.repl, sc.nth) {
                        Some(DirectMode::ChunkAnchoredThreeClassDelimRest(lut1, d1, lut2, d2, lut3, td, cap_rest))
                    } else if let Some((lut1, d1, lut2, d2, lut3)) = parse_sed_three_class_delim_cap(fast, &sc.repl) {
                        Some(DirectMode::ChunkThreeClassDelimCap(lut1, d1, lut2, d2, lut3))
                    } else if is_re_chunk_safe(fast) {
                        if let Some((pre, lut, suf)) = parse_sed_prefix_class_cap(fast, &sc.repl) {
                            Some(DirectMode::ChunkPrefixClassCap(
                                memchr::memmem::Finder::new(pre),
                                pre.len(),
                                lut,
                                suf,
                            ))
                        } else if let Some((pre, suf)) = single_fixed_capture_offsets(fast, &sc.repl) {
                            Some(DirectMode::ChunkFixedCapRegex(pre, suf))
                        } else if let Some((pre, mid, suf)) = two_fixed_delim_captures(fast, &sc.repl) {
                            Some(DirectMode::ChunkTwoDelimCapRegex(pre, mid, suf))
                        } else {
                            Some(DirectMode::ChunkCaptureRegex)
                        }
                    } else if let Some(spec) = parse_sed_anchor_delim_cap(fast, &sc.repl) {
                        Some(DirectMode::AnchorDelimCap(spec))
                    } else {
                        Some(DirectMode::LineCaptureRegex)
                    }
                } else {
                    None
                };

                for entry in files {
                    let mut raw_rd: File = match entry {
                        None => match stdin.take() {
                            Some(f) => f,
                            None => continue,
                        },
                        Some(p) => match sed_open_file(p) {
                            Ok(f) => f,
                            Err((true, msg)) => {
                                let _ = out.flush();
                                return Some(Err(msg));
                            }
                            Err((false, msg)) => {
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
                            let wr = if last == 0 {
                                out.write_all(chunk)
                            } else {
                                scratch.extend_from_slice(&chunk[last..]);
                                out.write_all(&scratch)
                            };
                            if let Err(e) = wr {
                                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                            }
                            if eof && cut == valid {
                                unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                            }
                            if cut < valid {
                                line_buf.copy_within(cut..valid, 0);
                            }
                            valid -= cut;
                        }
                        continue;
                    }
                    if let Some(ref mode) = direct_mode {
                        if line_buf.len() < 256 * 1024 {
                            line_buf.resize(256 * 1024, 0);
                        }
                        let mut valid = 0usize;
                        let mut eof = false;
                        let line_simple = |sb: &[u8], rep: &[u8], dst: &mut Vec<u8>| {
                            let is_utf8 = sb.is_ascii() || std::str::from_utf8(sb).is_ok();
                            let re = if is_utf8 { &fast.utf8 } else { fast.pick(sb) };
                            let Some(first_m) = re.find(sb) else {
                                dst.extend_from_slice(sb);
                                return;
                            };
                            let mut m = first_m;
                            let mut write_pos = 0usize;
                            let mut prev_match_end = 0usize;
                            let mut prev_nonempty = false;
                            loop {
                                let ms = m.start();
                                let me = m.end();
                                let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                                if !skip_empty {
                                    dst.extend_from_slice(&sb[write_pos..ms]);
                                    dst.extend_from_slice(rep);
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
                                match re.find_at(sb, next_pos) {
                                    Some(nm) => m = nm,
                                    None => break,
                                }
                            }
                            dst.extend_from_slice(&sb[write_pos..]);
                        };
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
                                0
                            };
                            if cut == 0 {
                                line_buf.resize(line_buf.len() * 2, 0);
                                continue;
                            }
                            let chunk = &line_buf[..cut];
                            match mode {
                                DirectMode::LitFirst(finder, pat, rep) => {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    let mut search_pos = 0usize;
                                    while search_pos < chunk.len() {
                                        let Some(rel) = finder.find(&chunk[search_pos..]) else { break };
                                        let ms = search_pos + rel;
                                        let me = ms + pat.len();
                                        scratch.extend_from_slice(&chunk[write_pos..ms]);
                                        scratch.extend_from_slice(rep);
                                        write_pos = me;
                                        search_pos = match memchr::memchr(b'\n', &chunk[me..]) {
                                            Some(r) => me + r + 1,
                                            None => break,
                                        };
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::LitIcase(pat, lo0, hi0, rep) if chunk.is_ascii() => {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let plen = pat.len();
                                    let mut write_pos = 0usize;
                                    let mut search_pos = 0usize;
                                    while search_pos + plen <= chunk.len() {
                                        let hit = if lo0 == hi0 {
                                            memchr::memchr(*lo0, &chunk[search_pos..chunk.len() - plen + 1])
                                        } else {
                                            memchr::memchr2(*lo0, *hi0, &chunk[search_pos..chunk.len() - plen + 1])
                                        };
                                        let Some(rel) = hit else { break };
                                        let ms = search_pos + rel;
                                        if plen == 1 || chunk[ms + 1..ms + plen].eq_ignore_ascii_case(&pat[1..]) {
                                            scratch.extend_from_slice(&chunk[write_pos..ms]);
                                            scratch.extend_from_slice(rep);
                                            let me = ms + plen;
                                            write_pos = me;
                                            if sc.global {
                                                search_pos = me;
                                            } else {
                                                search_pos = match memchr::memchr(b'\n', &chunk[me..]) {
                                                    Some(r) => me + r + 1,
                                                    None => break,
                                                };
                                            }
                                        } else {
                                            search_pos = ms + 1;
                                        }
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::LitIcase(_, _, _, rep) => {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut pos = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        line_simple(&chunk[pos..nl], rep, &mut scratch);
                                        scratch.push(b'\n');
                                        pos = nl + 1;
                                    }
                                    if pos < chunk.len() {
                                        line_simple(&chunk[pos..], rep, &mut scratch);
                                        unterminated_out = true;
                                    }
                                    if let Err(e) = out.write_all(&scratch) {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                }
                                DirectMode::ChunkAsciiClassPlus(ref lut, rep)
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    let mut i = 0usize;
                                    let len = chunk.len();
                                    if sc.global {
                                        while i < len {
                                            if lut[chunk[i] as usize] {
                                                let ms = i;
                                                i += 1;
                                                while i < len && lut[chunk[i] as usize] {
                                                    i += 1;
                                                }
                                                scratch.extend_from_slice(&chunk[write_pos..ms]);
                                                scratch.extend_from_slice(rep);
                                                write_pos = i;
                                            } else {
                                                i += 1;
                                            }
                                        }
                                    } else {
                                        while i < len {
                                            if lut[chunk[i] as usize] {
                                                let ms = i;
                                                i += 1;
                                                while i < len && lut[chunk[i] as usize] {
                                                    i += 1;
                                                }
                                                scratch.extend_from_slice(&chunk[write_pos..ms]);
                                                scratch.extend_from_slice(rep);
                                                write_pos = i;
                                                i = match memchr::memchr(b'\n', &chunk[i..]) {
                                                    Some(r) => i + r + 1,
                                                    None => break,
                                                };
                                            } else {
                                                i += 1;
                                            }
                                        }
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkSimpleRegex(rep)
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    if sc.global {
                                        for m in fast.utf8.find_iter(chunk) {
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            scratch.extend_from_slice(rep);
                                            write_pos = m.end();
                                        }
                                    } else {
                                        let mut search_pos = 0usize;
                                        while search_pos < chunk.len() {
                                            let Some(m) = fast.utf8.find_at(chunk, search_pos) else { break };
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            scratch.extend_from_slice(rep);
                                            write_pos = m.end();
                                            search_pos = match memchr::memchr(b'\n', &chunk[m.end()..]) {
                                                Some(r) => m.end() + r + 1,
                                                None => break,
                                            };
                                        }
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkPrefixClassCap(finder, pre_len, lut, suf)
                                    if !lut[0x80] || chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_prefix_class_cap_chunk(
                                        chunk, finder, *pre_len, lut, suf, &sc.repl, sc.global, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkTwoClassDelimCap(lut1, mid, lut2)
                                    if (!lut1[0x80] && !lut2[0x80]) || chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_two_class_delim_cap_chunk(
                                        chunk, lut1, *mid, lut2, &sc.repl, sc.global, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkSingleClassCap(lut)
                                    if !lut[0x80] || chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_single_class_cap_chunk(
                                        chunk, lut, &sc.repl, sc.global, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkAnchoredTwoClassDelimRest(lut1, mid, lut2, td, cap_rest)
                                    if (!lut1[0x80] && !lut2[0x80]) || chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_anchored_two_class_delim_rest_chunk(
                                        chunk, lut1, *mid, lut2, *td, *cap_rest, &sc.repl, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkAnchoredThreeClassDelimRest(lut1, d1, lut2, d2, lut3, td, cap_rest)
                                    if (!lut1[0x80] && !lut2[0x80] && !lut3[0x80])
                                        || chunk.is_ascii()
                                        || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_anchored_three_class_delim_rest_chunk(
                                        chunk, lut1, *d1, lut2, *d2, lut3, *td, *cap_rest, &sc.repl, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkThreeClassDelimCap(lut1, d1, lut2, d2, lut3)
                                    if (!lut1[0x80] && !lut2[0x80] && !lut3[0x80])
                                        || chunk.is_ascii()
                                        || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    let changed = subst_three_class_delim_cap_chunk(
                                        chunk, lut1, *d1, lut2, *d2, lut3, &sc.repl, sc.global, &mut scratch,
                                    );
                                    let wr = if changed { out.write_all(&scratch) } else { out.write_all(chunk) };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkFixedCapRegex(pre, suf)
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    if sc.global {
                                        for m in fast.utf8.find_iter(chunk) {
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            push_repl_fixed_cap(&sc.repl, chunk, m.start(), m.end(), *pre, *suf, &mut scratch);
                                            write_pos = m.end();
                                        }
                                    } else {
                                        let mut search_pos = 0usize;
                                        while search_pos < chunk.len() {
                                            let Some(m) = fast.utf8.find_at(chunk, search_pos) else { break };
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            push_repl_fixed_cap(&sc.repl, chunk, m.start(), m.end(), *pre, *suf, &mut scratch);
                                            write_pos = m.end();
                                            search_pos = match memchr::memchr(b'\n', &chunk[m.end()..]) {
                                                Some(r) => m.end() + r + 1,
                                                None => break,
                                            };
                                        }
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkTwoDelimCapRegex(pre, mid, suf)
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    if sc.global {
                                        for m in fast.utf8.find_iter(chunk) {
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            push_repl_two_delim_cap(&sc.repl, chunk, m.start(), m.end(), *pre, *mid, *suf, &mut scratch);
                                            write_pos = m.end();
                                        }
                                    } else {
                                        let mut search_pos = 0usize;
                                        while search_pos < chunk.len() {
                                            let Some(m) = fast.utf8.find_at(chunk, search_pos) else { break };
                                            scratch.extend_from_slice(&chunk[write_pos..m.start()]);
                                            push_repl_two_delim_cap(&sc.repl, chunk, m.start(), m.end(), *pre, *mid, *suf, &mut scratch);
                                            write_pos = m.end();
                                            search_pos = match memchr::memchr(b'\n', &chunk[m.end()..]) {
                                                Some(r) => m.end() + r + 1,
                                                None => break,
                                            };
                                        }
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::ChunkCaptureRegex
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    if unterminated_out {
                                        if let Err(e) = out.write_all(b"\n") {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                        unterminated_out = false;
                                    }
                                    scratch.clear();
                                    let mut write_pos = 0usize;
                                    let mut search_pos = 0usize;
                                    while search_pos < chunk.len() {
                                        let Some(fm) = fast.utf8.find_at(chunk, search_pos) else {
                                            break;
                                        };
                                        let (ms, me) = (fm.start(), fm.end());
                                        let sub = &chunk[ms..me];
                                        scratch.extend_from_slice(&chunk[write_pos..ms]);
                                        if fast.utf8.captures_read(&mut utf8_locs, sub).is_some_and(|cm| cm.start() == 0 && cm.end() == sub.len()) {
                                            push_repl_locs(&sc.repl, &utf8_locs, sub, &mut scratch);
                                        } else if fast.utf8.captures_read_at(&mut utf8_locs, chunk, ms).is_some() {
                                            push_repl_locs(&sc.repl, &utf8_locs, chunk, &mut scratch);
                                        }
                                        write_pos = me;
                                        search_pos = if sc.global {
                                            me
                                        } else {
                                            match memchr::memchr(b'\n', &chunk[me..]) {
                                                Some(r) => me + r + 1,
                                                None => break,
                                            }
                                        };
                                    }
                                    let wr = if write_pos == 0 {
                                        out.write_all(chunk)
                                    } else {
                                        scratch.extend_from_slice(&chunk[write_pos..]);
                                        out.write_all(&scratch)
                                    };
                                    if let Err(e) = wr {
                                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                    }
                                    if eof && cut == valid {
                                        unterminated_out = chunk.last().copied().is_some_and(|b| b != b'\n');
                                    }
                                }
                                DirectMode::AnchorPrefix(rep) => {
                                    scratch.clear();
                                    if unterminated_out {
                                        scratch.push(b'\n');
                                        unterminated_out = false;
                                    }
                                    let mut start = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        scratch.extend_from_slice(rep);
                                        scratch.extend_from_slice(&chunk[start..=nl]);
                                        start = nl + 1;
                                    }
                                    if start < chunk.len() {
                                        scratch.extend_from_slice(rep);
                                        scratch.extend_from_slice(&chunk[start..]);
                                        unterminated_out = true;
                                    }
                                    if !scratch.is_empty() {
                                        if let Err(e) = out.write_all(&scratch) {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                    }
                                }
                                DirectMode::AnchorSuffix(rep) => {
                                    scratch.clear();
                                    if unterminated_out {
                                        scratch.push(b'\n');
                                        unterminated_out = false;
                                    }
                                    let mut start = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        scratch.extend_from_slice(&chunk[start..nl]);
                                        scratch.extend_from_slice(rep);
                                        scratch.push(b'\n');
                                        start = nl + 1;
                                    }
                                    if start < chunk.len() {
                                        scratch.extend_from_slice(&chunk[start..]);
                                        scratch.extend_from_slice(rep);
                                        unterminated_out = true;
                                    }
                                    if !scratch.is_empty() {
                                        if let Err(e) = out.write_all(&scratch) {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                    }
                                }
                                DirectMode::LineSimpleRegex(rep)
                                | DirectMode::ChunkSimpleRegex(rep)
                                | DirectMode::ChunkAsciiClassPlus(_, rep) => {
                                    scratch.clear();
                                    if unterminated_out {
                                        scratch.push(b'\n');
                                        unterminated_out = false;
                                    }
                                    let mut start = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        line_simple(&chunk[start..nl], rep, &mut scratch);
                                        scratch.push(b'\n');
                                        start = nl + 1;
                                    }
                                    if start < chunk.len() {
                                        line_simple(&chunk[start..], rep, &mut scratch);
                                        unterminated_out = true;
                                    }
                                    if !scratch.is_empty() {
                                        if let Err(e) = out.write_all(&scratch) {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                    }
                                }
                                DirectMode::AnchorDelimCap(spec)
                                    if chunk.is_ascii() || std::str::from_utf8(chunk).is_ok() =>
                                {
                                    scratch.clear();
                                    if unterminated_out {
                                        scratch.push(b'\n');
                                        unterminated_out = false;
                                    }
                                    let emit_line = |line: &[u8], dst: &mut Vec<u8>| {
                                        let mut groups = [(0usize, 0usize); 7];
                                        let mut gi = 1usize;
                                        let mut pos = 0usize;
                                        for &(d, plus, cap) in &spec.segs {
                                            let Some(rel) = memchr::memchr(d, &line[pos..]) else {
                                                dst.extend_from_slice(line);
                                                return;
                                            };
                                            if plus && rel == 0 {
                                                dst.extend_from_slice(line);
                                                return;
                                            }
                                            if cap {
                                                groups[gi] = (pos, pos + rel);
                                                gi += 1;
                                            }
                                            pos += rel + 1;
                                        }
                                        let match_end = if let Some((d, plus, cap)) = spec.end_seg {
                                            let tail = &line[pos..];
                                            if (plus && tail.is_empty()) || memchr::memchr(d, tail).is_some() {
                                                dst.extend_from_slice(line);
                                                return;
                                            }
                                            if cap {
                                                groups[gi] = (pos, line.len());
                                            }
                                            line.len()
                                        } else {
                                            match spec.tail_kind {
                                                0 => pos,
                                                1 => line.len(),
                                                2 => {
                                                    if pos >= line.len() {
                                                        dst.extend_from_slice(line);
                                                        return;
                                                    }
                                                    line.len()
                                                }
                                                _ => {
                                                    if pos != line.len() {
                                                        dst.extend_from_slice(line);
                                                        return;
                                                    }
                                                    pos
                                                }
                                            }
                                        };
                                        groups[0] = (0, match_end);
                                        for r in &sc.repl {
                                            match r {
                                                SubstRepl::Lit(lit) => dst.extend_from_slice(lit),
                                                SubstRepl::Group(g) => {
                                                    let (s, e) = groups[*g];
                                                    dst.extend_from_slice(&line[s..e]);
                                                }
                                                SubstRepl::Case(_) => {}
                                            }
                                        }
                                        if match_end < line.len() {
                                            dst.extend_from_slice(&line[match_end..]);
                                        }
                                    };
                                    let mut start = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        emit_line(&chunk[start..nl], &mut scratch);
                                        scratch.push(b'\n');
                                        start = nl + 1;
                                    }
                                    if start < chunk.len() {
                                        emit_line(&chunk[start..], &mut scratch);
                                        unterminated_out = true;
                                    }
                                    if !scratch.is_empty() {
                                        if let Err(e) = out.write_all(&scratch) {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                    }
                                }
                                DirectMode::LineCaptureRegex
                                | DirectMode::AnchorDelimCap(_)
                                | DirectMode::ChunkCaptureRegex
                                | DirectMode::ChunkPrefixClassCap(_, _, _, _)
                                | DirectMode::ChunkSingleClassCap(_)
                                | DirectMode::ChunkTwoClassDelimCap(_, _, _)
                                | DirectMode::ChunkAnchoredTwoClassDelimRest(_, _, _, _, _)
                                | DirectMode::ChunkAnchoredThreeClassDelimRest(_, _, _, _, _, _, _)
                                | DirectMode::ChunkThreeClassDelimCap(_, _, _, _, _)
                                | DirectMode::ChunkFixedCapRegex(_, _)
                                | DirectMode::ChunkTwoDelimCapRegex(_, _, _) => {
                                    scratch.clear();
                                    if unterminated_out {
                                        scratch.push(b'\n');
                                        unterminated_out = false;
                                    }
                                    let mut line_cap = |sb: &[u8], dst: &mut Vec<u8>| {
                                        let is_utf8 = sb.is_ascii() || std::str::from_utf8(sb).is_ok();
                                        let (re, locs) = if is_utf8 {
                                            (&fast.utf8, &mut utf8_locs)
                                        } else {
                                            let r = fast.pick(sb);
                                            let l = raw_locs.get_or_insert_with(|| r.capture_locations());
                                            (r, l)
                                        };
                                        let Some(first_m) = re.captures_read(locs, sb) else {
                                            dst.extend_from_slice(sb);
                                            return;
                                        };
                                        let mut m = first_m;
                                        let mut write_pos = 0usize;
                                        let mut prev_match_end = 0usize;
                                        let mut prev_nonempty = false;
                                        loop {
                                            let ms = m.start();
                                            let me = m.end();
                                            let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                                            if !skip_empty {
                                                dst.extend_from_slice(&sb[write_pos..ms]);
                                                push_repl_locs(&sc.repl, locs, sb, dst);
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
                                        dst.extend_from_slice(&sb[write_pos..]);
                                    };
                                    let mut start = 0usize;
                                    for nl in memchr::memchr_iter(b'\n', chunk) {
                                        line_cap(&chunk[start..nl], &mut scratch);
                                        scratch.push(b'\n');
                                        start = nl + 1;
                                    }
                                    if start < chunk.len() {
                                        line_cap(&chunk[start..], &mut scratch);
                                        unterminated_out = true;
                                    }
                                    if !scratch.is_empty() {
                                        if let Err(e) = out.write_all(&scratch) {
                                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                                        }
                                    }
                                }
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
                                    } else {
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
                                loop {
                                    let ms = m.start();
                                    let me = m.end();
                                    let skip_empty = ms == me && prev_nonempty && ms == prev_match_end;
                                    if !skip_empty {
                                        if ms > write_pos {
                                            out.write_all(&sb[write_pos..ms])?;
                                        }
                                        write_repl_locs(&sc.repl, locs, sb, out)?;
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
                                }
                                if had_nl {
                                    out.write_all(b"\n")?;
                                } else {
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
                                    } else {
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
                                    } else {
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

    // Whole-chunk 256 KiB ping-pong pipeline for chained unconditional `s/.../.../` commands
    // (literal `/g` or first, ASCII `[...]+`, chunk-safe simple regex, and single fixed-capture
    // regex such as `sed -E -e 's/cat_([0-9]+)/C\1/' -e 's/TAG_([0-9]+)/T\1/'`).
    // Cuts strictly on `\n` (or EOF) and requires replacements to contain no `\n` so line
    // boundaries stay invariant across all steps.
    enum MultiChunkStep<'a> {
        LitGlobal(memchr::memmem::Finder<'a>, &'a [u8], &'a [u8]),
        LitFirst(memchr::memmem::Finder<'a>, &'a [u8], &'a [u8]),
        AsciiClassPlus(Box<[bool; 256]>, &'a [u8], bool),
        PrefixClassCap(memchr::memmem::Finder<'a>, usize, Box<[bool; 256]>, &'a [u8], &'a [SubstRepl], bool),
        TwoClassDelimCap(Box<[bool; 256]>, u8, Box<[bool; 256]>, &'a [SubstRepl], bool),
        SimpleRe(&'a FastRegex, &'a [u8], bool),
        FixedCap(&'a FastRegex, &'a [SubstRepl], usize, usize, bool),
    }
    let multi_steps: Option<(Vec<MultiChunkStep<'_>>, bool)> = if !quiet {
        let mut steps = Vec::with_capacity(cmds.len());
        let mut has_re = false;
        let mut ok = true;
        for c in cmds {
            if let Action::Subst(sc) = &c.action {
                let fast = match sc.re.as_ref().unwrap() {
                    SedRegex::Fast(f) => f,
                    _ => unreachable!(),
                };
                if !sc.print && sc.nth <= 1 {
                    if let Some(rep) = sc.simple_repl.as_deref().filter(|r| !r.contains(&b'\n')) {
                        if is_plain_lit_pat(fast) {
                            let f = memchr::memmem::Finder::new(fast.raw_pat.as_bytes());
                            if sc.global {
                                steps.push(MultiChunkStep::LitGlobal(f, fast.raw_pat.as_bytes(), rep));
                            } else {
                                steps.push(MultiChunkStep::LitFirst(f, fast.raw_pat.as_bytes(), rep));
                            }
                            continue;
                        }
                        if is_re_chunk_safe(fast) {
                            if let Some(mut lut) = parse_sed_ascii_class_plus(&fast.raw_pat, fast.icase) {
                                lut[b'\n' as usize] = false;
                                steps.push(MultiChunkStep::AsciiClassPlus(lut, rep, sc.global));
                            } else {
                                has_re = true;
                                steps.push(MultiChunkStep::SimpleRe(fast, rep, sc.global));
                            }
                            continue;
                        }
                    } else if is_re_chunk_safe(fast)
                        && !sc.repl.iter().any(|p| matches!(p, SubstRepl::Lit(b) if b.contains(&b'\n')))
                    {
                        if let Some((pre, lut, suf)) = parse_sed_prefix_class_cap(fast, &sc.repl) {
                            if lut[0x80] {
                                has_re = true;
                            }
                            steps.push(MultiChunkStep::PrefixClassCap(
                                memchr::memmem::Finder::new(pre),
                                pre.len(),
                                lut,
                                suf,
                                &sc.repl,
                                sc.global,
                            ));
                            continue;
                        }
                        if let Some((lut1, mid, lut2)) = parse_sed_two_class_delim_cap(fast, &sc.repl) {
                            if !lut1[0x80] && !lut2[0x80] {
                                steps.push(MultiChunkStep::TwoClassDelimCap(
                                    lut1,
                                    mid,
                                    lut2,
                                    &sc.repl,
                                    sc.global,
                                ));
                                continue;
                            }
                        }
                        if let Some((pre, suf)) = single_fixed_capture_offsets(fast, &sc.repl) {
                            has_re = true;
                            steps.push(MultiChunkStep::FixedCap(fast, &sc.repl, pre, suf, sc.global));
                            continue;
                        }
                    }
                }
            }
            ok = false;
            break;
        }
        if ok { Some((steps, has_re)) } else { None }
    } else {
        None
    };

    if let Some((ref steps, has_re)) = multi_steps {
        if line_buf.len() < 256 * 1024 {
            line_buf.resize(256 * 1024, 0);
        }
        let mut buf_a: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut buf_b: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut unterminated_out = false;
        #[derive(Clone, Copy)]
        enum ChunkBuf { In, A, B }

        for entry in files {
            let mut raw_rd: File = match entry {
                None => match stdin.take() {
                    Some(f) => f,
                    None => continue,
                },
                Some(p) => match sed_open_file(p) {
                    Ok(f) => f,
                    Err((true, msg)) => {
                        let _ = out.flush();
                        return Some(Err(msg));
                    }
                    Err((false, msg)) => {
                        if abort_on_read_err {
                            return Some(Err(msg));
                        }
                        io.errf(format_args!("sed: {}\n", msg));
                        had_read_err = true;
                        continue;
                    }
                },
            };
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
                    0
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
                let mut cur_buf = ChunkBuf::In;
                let mut cur_utf8 = !has_re || line_buf[..cut].is_ascii() || std::str::from_utf8(&line_buf[..cut]).is_ok();
                for step in steps {
                    let (src, dst, next_buf): (&[u8], &mut Vec<u8>, ChunkBuf) = match cur_buf {
                        ChunkBuf::In => (&line_buf[..cut], &mut buf_a, ChunkBuf::A),
                        ChunkBuf::A => (&buf_a, &mut buf_b, ChunkBuf::B),
                        ChunkBuf::B => (&buf_b, &mut buf_a, ChunkBuf::A),
                    };
                    let mut changed = false;
                    match step {
                        MultiChunkStep::LitGlobal(finder, pat_b, rep) => {
                            if let Some(first) = finder.find(src) {
                                dst.clear();
                                dst.extend_from_slice(&src[..first]);
                                dst.extend_from_slice(rep);
                                let base = first + pat_b.len();
                                let mut last = base;
                                for rel in finder.find_iter(&src[base..]) {
                                    let pos = base + rel;
                                    dst.extend_from_slice(&src[last..pos]);
                                    dst.extend_from_slice(rep);
                                    last = pos + pat_b.len();
                                }
                                dst.extend_from_slice(&src[last..]);
                                changed = true;
                            }
                        }
                        MultiChunkStep::LitFirst(finder, pat_b, rep) => {
                            let mut write_pos = 0usize;
                            let mut search_pos = 0usize;
                            while search_pos < src.len() {
                                let Some(rel) = finder.find(&src[search_pos..]) else { break };
                                let pos = search_pos + rel;
                                if !changed {
                                    dst.clear();
                                    changed = true;
                                }
                                dst.extend_from_slice(&src[write_pos..pos]);
                                dst.extend_from_slice(rep);
                                write_pos = pos + pat_b.len();
                                search_pos = match memchr::memchr(b'\n', &src[write_pos..]) {
                                    Some(r) => write_pos + r + 1,
                                    None => break,
                                };
                            }
                            if changed {
                                dst.extend_from_slice(&src[write_pos..]);
                            }
                        }
                        MultiChunkStep::AsciiClassPlus(lut, rep, global) => {
                            let mut write_pos = 0usize;
                            let mut i = 0usize;
                            while i < src.len() {
                                while i < src.len() && !lut[src[i] as usize] {
                                    i += 1;
                                }
                                if i >= src.len() {
                                    break;
                                }
                                let ms = i;
                                i += 1;
                                while i < src.len() && lut[src[i] as usize] {
                                    i += 1;
                                }
                                if !changed {
                                    dst.clear();
                                    changed = true;
                                }
                                dst.extend_from_slice(&src[write_pos..ms]);
                                dst.extend_from_slice(rep);
                                write_pos = i;
                                if !*global {
                                    match memchr::memchr(b'\n', &src[i..]) {
                                        Some(r) => i += r + 1,
                                        None => break,
                                    }
                                }
                            }
                            if changed {
                                dst.extend_from_slice(&src[write_pos..]);
                            }
                        }
                        MultiChunkStep::PrefixClassCap(finder, pre_len, lut, suf, repl, global) => {
                            changed = subst_prefix_class_cap_chunk(
                                src, finder, *pre_len, lut, suf, repl, *global, dst,
                            );
                        }
                        MultiChunkStep::TwoClassDelimCap(lut1, mid, lut2, repl, global) => {
                            changed = subst_two_class_delim_cap_chunk(
                                src, lut1, *mid, lut2, repl, *global, dst,
                            );
                        }
                        MultiChunkStep::SimpleRe(fast, rep, global) => {
                            if cur_utf8 {
                                let mut write_pos = 0usize;
                                let mut search_pos = 0usize;
                                while search_pos < src.len() {
                                    let Some(m) = fast.utf8.find_at(src, search_pos) else { break };
                                    if !changed {
                                        dst.clear();
                                        changed = true;
                                    }
                                    dst.extend_from_slice(&src[write_pos..m.start()]);
                                    dst.extend_from_slice(rep);
                                    write_pos = m.end();
                                    search_pos = if *global {
                                        m.end()
                                    } else {
                                        match memchr::memchr(b'\n', &src[m.end()..]) {
                                            Some(r) => m.end() + r + 1,
                                            None => break,
                                        }
                                    };
                                }
                                if changed {
                                    dst.extend_from_slice(&src[write_pos..]);
                                }
                            } else {
                                dst.clear();
                                let mut start = 0usize;
                                while start < src.len() {
                                    let (line, has_nl, next_start) = match memchr::memchr(b'\n', &src[start..]) {
                                        Some(r) => (&src[start..start + r], true, start + r + 1),
                                        None => (&src[start..], false, src.len()),
                                    };
                                    let re = fast.pick(line);
                                    let mut lp = 0usize;
                                    let mut sp = 0usize;
                                    while sp <= line.len() {
                                        let Some(m) = re.find_at(line, sp) else { break };
                                        dst.extend_from_slice(&line[lp..m.start()]);
                                        dst.extend_from_slice(rep);
                                        lp = m.end();
                                        if !*global {
                                            break;
                                        }
                                        sp = m.end();
                                    }
                                    dst.extend_from_slice(&line[lp..]);
                                    if has_nl {
                                        dst.push(b'\n');
                                    }
                                    start = next_start;
                                }
                                changed = true;
                            }
                        }
                        MultiChunkStep::FixedCap(fast, repl, pre, suf, global) => {
                            if cur_utf8 {
                                let mut write_pos = 0usize;
                                let mut search_pos = 0usize;
                                while search_pos < src.len() {
                                    let Some(m) = fast.utf8.find_at(src, search_pos) else { break };
                                    if !changed {
                                        dst.clear();
                                        changed = true;
                                    }
                                    dst.extend_from_slice(&src[write_pos..m.start()]);
                                    push_repl_fixed_cap(repl, src, m.start(), m.end(), *pre, *suf, dst);
                                    write_pos = m.end();
                                    search_pos = if *global {
                                        m.end()
                                    } else {
                                        match memchr::memchr(b'\n', &src[m.end()..]) {
                                            Some(r) => m.end() + r + 1,
                                            None => break,
                                        }
                                    };
                                }
                                if changed {
                                    dst.extend_from_slice(&src[write_pos..]);
                                }
                            } else {
                                dst.clear();
                                let mut start = 0usize;
                                while start < src.len() {
                                    let (line, has_nl, next_start) = match memchr::memchr(b'\n', &src[start..]) {
                                        Some(r) => (&src[start..start + r], true, start + r + 1),
                                        None => (&src[start..], false, src.len()),
                                    };
                                    let re = fast.pick(line);
                                    let mut lp = 0usize;
                                    let mut sp = 0usize;
                                    while sp <= line.len() {
                                        let Some(m) = re.find_at(line, sp) else { break };
                                        dst.extend_from_slice(&line[lp..m.start()]);
                                        push_repl_fixed_cap(repl, line, m.start(), m.end(), *pre, *suf, dst);
                                        lp = m.end();
                                        if !*global {
                                            break;
                                        }
                                        sp = m.end();
                                    }
                                    dst.extend_from_slice(&line[lp..]);
                                    if has_nl {
                                        dst.push(b'\n');
                                    }
                                    start = next_start;
                                }
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        cur_buf = next_buf;
                        if has_re && cur_utf8 {
                            let check_slice = match cur_buf {
                                ChunkBuf::In => &line_buf[..cut],
                                ChunkBuf::A => &buf_a,
                                ChunkBuf::B => &buf_b,
                            };
                            cur_utf8 = check_slice.is_ascii() || std::str::from_utf8(check_slice).is_ok();
                        }
                    }
                }
                let final_chunk: &[u8] = match cur_buf {
                    ChunkBuf::In => &line_buf[..cut],
                    ChunkBuf::A => &buf_a,
                    ChunkBuf::B => &buf_b,
                };
                if let Err(e) = out.write_all(final_chunk) {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
                if eof && cut == valid {
                    unterminated_out = line_buf[..cut].last().copied().is_some_and(|b| b != b'\n');
                }
                if cut < valid {
                    line_buf.copy_within(cut..valid, 0);
                }
                valid -= cut;
            }
        }
        return Some(match out.flush() {
            Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
            Err(e) if is_broken_pipe(&e) => Ok(141),
            Err(e) => Err(e.to_string()),
        });
    }

    // Zero-allocation line-by-line ping-pong fast path for multi-command `s/.../.../` scripts
    // (covers regexes, `-n`, `p`, `nth`, `!global`, `\1`/`&`, and `\u`/`\U`/`\l`/`\L`/`\E`).
    {
        struct MultiStep<'a> {
            sc: &'a SubstCmd,
            fast: &'a FastRegex,
            lit: Option<(memchr::memmem::Finder<'a>, &'a [u8])>,
            fixed_cap: Option<(usize, usize)>,
            utf8_locs: CaptureLocations,
            raw_locs: Option<CaptureLocations>,
        }
        let mut steps: Vec<MultiStep<'_>> = Vec::with_capacity(cmds.len());
        for c in cmds {
            if let Action::Subst(sc) = &c.action {
                let fast = match sc.re.as_ref().unwrap() {
                    SedRegex::Fast(f) => f,
                    _ => unreachable!(),
                };
                let lit = if !fast.icase
                    && !fast.raw_pat.is_empty()
                    && !fast.raw_pat.as_bytes().iter().any(|&b| b == b'\n' || b"^$.[]|()*+?{}\\".contains(&b))
                {
                    Some((memchr::memmem::Finder::new(fast.raw_pat.as_bytes()), fast.raw_pat.as_bytes()))
                } else {
                    None
                };
                let fixed_cap = if sc.simple_repl.is_none() {
                    single_fixed_capture_offsets(fast, &sc.repl)
                } else {
                    None
                };
                let utf8_locs = fast.utf8.capture_locations();
                steps.push(MultiStep { sc, fast, lit, fixed_cap, utf8_locs, raw_locs: None });
            }
        }
        #[derive(Clone, Copy)]
        enum LineBuf { In, Pat, Scratch }
        if line_buf.len() < 256 * 1024 {
            line_buf.resize(256 * 1024, 0);
        }
        let mut pat = Vec::with_capacity(4096);
        let mut scratch = Vec::with_capacity(4096);
        let mut out_batch = Vec::with_capacity(68 * 1024);
        let mut unterminated = false;

        for entry in files {
            let mut raw_rd: File = match entry {
                None => match stdin.take() {
                    Some(f) => f,
                    None => continue,
                },
                Some(p) => match sed_open_file(p) {
                    Ok(f) => f,
                    Err((true, msg)) => {
                        if !out_batch.is_empty() {
                            let _ = out.write_all(&out_batch);
                        }
                        let _ = out.flush();
                        return Some(Err(msg));
                    }
                    Err((false, msg)) => {
                        if abort_on_read_err {
                            return Some(Err(msg));
                        }
                        io.errf(format_args!("sed: {}\n", msg));
                        had_read_err = true;
                        continue;
                    }
                },
            };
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
                    0
                };
                if cut == 0 {
                    line_buf.resize(line_buf.len() * 2, 0);
                    continue;
                }
                let chunk = &line_buf[..cut];
                let mut lstart = 0usize;
                while lstart < chunk.len() {
                    let (raw_line, had_nl, next_lstart) = match memchr::memchr(b'\n', &chunk[lstart..]) {
                        Some(rel) => (&chunk[lstart..lstart + rel], true, lstart + rel + 1),
                        None => (&chunk[lstart..], false, chunk.len()),
                    };
                    lstart = next_lstart;
                    let mut cur_buf = LineBuf::In;
                    for step in &mut steps {
                        let (src, dst, next_buf): (&[u8], &mut Vec<u8>, LineBuf) = match cur_buf {
                            LineBuf::In => (raw_line, &mut pat, LineBuf::Pat),
                            LineBuf::Pat => (pat.as_slice(), &mut scratch, LineBuf::Scratch),
                            LineBuf::Scratch => (scratch.as_slice(), &mut pat, LineBuf::Pat),
                        };
                        let sc = step.sc;
                        let want_nth = if sc.nth > 0 { sc.nth } else { 1 };
                        let did = if let (Some((ref finder, pat_b)), Some(rep)) = (&step.lit, sc.simple_repl.as_deref()) {
                            let mut idx = 0usize;
                            let mut write_pos = 0usize;
                            let mut search_pos = 0usize;
                            let mut changed = false;
                            while let Some(rel) = finder.find(&src[search_pos..]) {
                                let ms = search_pos + rel;
                                let me = ms + pat_b.len();
                                idx += 1;
                                if idx == want_nth || (sc.global && idx >= want_nth) {
                                    if !changed {
                                        dst.clear();
                                        changed = true;
                                    }
                                    dst.extend_from_slice(&src[write_pos..ms]);
                                    dst.extend_from_slice(rep);
                                    write_pos = me;
                                    if !sc.global {
                                        break;
                                    }
                                }
                                search_pos = me;
                            }
                            if changed {
                                dst.extend_from_slice(&src[write_pos..]);
                            }
                            changed
                        } else if let Some(rep) = sc.simple_repl.as_deref() {
                            let is_utf8 = src.is_ascii() || std::str::from_utf8(src).is_ok();
                            let re = if is_utf8 { &step.fast.utf8 } else { step.fast.pick(src) };
                            if let Some(first_m) = re.find(src) {
                                let mut m = first_m;
                                let mut write_pos = 0usize;
                                let mut prev_match_end = 0usize;
                                let mut idx = 0usize;
                                let mut changed = false;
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
                                            if !changed {
                                                dst.clear();
                                                changed = true;
                                            }
                                            dst.extend_from_slice(&src[write_pos..ms]);
                                            dst.extend_from_slice(rep);
                                            write_pos = me;
                                            if !sc.global {
                                                break;
                                            }
                                        }
                                    }
                                    let next_pos = if ms == me {
                                        match advance_after_empty(src, me, is_utf8) {
                                            Some(np) => np,
                                            None => break,
                                        }
                                    } else {
                                        me
                                    };
                                    if next_pos > src.len() {
                                        break;
                                    }
                                    match re.find_at(src, next_pos) {
                                        Some(nm) => m = nm,
                                        None => break,
                                    }
                                }
                                if changed {
                                    dst.extend_from_slice(&src[write_pos..]);
                                }
                                changed
                            } else {
                                false
                            }
                        } else if let Some((pre, suf)) = step.fixed_cap {
                            let is_utf8 = src.is_ascii() || std::str::from_utf8(src).is_ok();
                            let re = if is_utf8 { &step.fast.utf8 } else { step.fast.pick(src) };
                            if let Some(first_m) = re.find(src) {
                                let mut m = first_m;
                                let mut write_pos = 0usize;
                                let mut prev_match_end = 0usize;
                                let mut idx = 0usize;
                                let mut changed = false;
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
                                            if !changed {
                                                dst.clear();
                                                changed = true;
                                            }
                                            dst.extend_from_slice(&src[write_pos..ms]);
                                            push_repl_fixed_cap(&sc.repl, src, ms, me, pre, suf, dst);
                                            write_pos = me;
                                            if !sc.global {
                                                break;
                                            }
                                        }
                                    }
                                    let next_pos = if ms == me {
                                        match advance_after_empty(src, me, is_utf8) {
                                            Some(np) => np,
                                            None => break,
                                        }
                                    } else {
                                        me
                                    };
                                    if next_pos > src.len() {
                                        break;
                                    }
                                    match re.find_at(src, next_pos) {
                                        Some(nm) => m = nm,
                                        None => break,
                                    }
                                }
                                if changed {
                                    dst.extend_from_slice(&src[write_pos..]);
                                }
                                changed
                            } else {
                                false
                            }
                        } else {
                            let is_utf8 = src.is_ascii() || std::str::from_utf8(src).is_ok();
                            let (re, locs) = if is_utf8 {
                                (&step.fast.utf8, &mut step.utf8_locs)
                            } else {
                                let r = step.fast.pick(src);
                                let l = step.raw_locs.get_or_insert_with(|| r.capture_locations());
                                (r, l)
                            };
                            if let Some(first_m) = re.captures_read(locs, src) {
                                let mut m = first_m;
                                let mut write_pos = 0usize;
                                let mut prev_match_end = 0usize;
                                let mut idx = 0usize;
                                let mut changed = false;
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
                                            if !changed {
                                                dst.clear();
                                                changed = true;
                                            }
                                            dst.extend_from_slice(&src[write_pos..ms]);
                                            push_repl_locs(&sc.repl, locs, src, dst);
                                            write_pos = me;
                                            if !sc.global {
                                                break;
                                            }
                                        }
                                    }
                                    let next_pos = if ms == me {
                                        match advance_after_empty(src, me, is_utf8) {
                                            Some(np) => np,
                                            None => break,
                                        }
                                    } else {
                                        me
                                    };
                                    if next_pos > src.len() {
                                        break;
                                    }
                                    match re.captures_read_at(locs, src, next_pos) {
                                        Some(nm) => m = nm,
                                        None => break,
                                    }
                                }
                                if changed {
                                    dst.extend_from_slice(&src[write_pos..]);
                                }
                                changed
                            } else {
                                false
                            }
                        };
                        if did {
                            cur_buf = next_buf;
                            if sc.print {
                                let out_b: &[u8] = match cur_buf {
                                    LineBuf::In => raw_line,
                                    LineBuf::Pat => pat.as_slice(),
                                    LineBuf::Scratch => scratch.as_slice(),
                                };
                                if unterminated {
                                    out_batch.push(b'\n');
                                    unterminated = false;
                                }
                                out_batch.extend_from_slice(out_b);
                                if had_nl {
                                    out_batch.push(b'\n');
                                } else {
                                    unterminated = true;
                                }
                            }
                        }
                    }
                    if !quiet {
                        let out_b: &[u8] = match cur_buf {
                            LineBuf::In => raw_line,
                            LineBuf::Pat => pat.as_slice(),
                            LineBuf::Scratch => scratch.as_slice(),
                        };
                        if unterminated {
                            out_batch.push(b'\n');
                            unterminated = false;
                        }
                        out_batch.extend_from_slice(out_b);
                        if had_nl {
                            out_batch.push(b'\n');
                        } else {
                            unterminated = true;
                        }
                    }
                    if out_batch.len() >= 64 * 1024 {
                        if let Err(e) = out.write_all(&out_batch) {
                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                        }
                        out_batch.clear();
                    }
                }
                if cut < valid {
                    line_buf.copy_within(cut..valid, 0);
                }
                valid -= cut;
            }
        }
        if !out_batch.is_empty() {
            if let Err(e) = out.write_all(&out_batch) {
                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
            }
        }
        Some(match out.flush() {
            Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
            Err(e) if is_broken_pipe(&e) => Ok(141),
            Err(e) => Err(e.to_string()),
        })
    }
}

/// Fast path for `sed -n 'A,Bp'` / `'Np'` / `'A,+Np'` / `'A,$p'` (single Print command,
/// newline-delimited, no negation). Scans 128 KiB chunks with SIMD `memchr`, writes matching
/// ranges in bulk, and stops reading early after line `end` when reading regular files.
fn try_fast_range_print(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if !quiet || sep != b'\n' || !(cmds.len() == 1 || cmds.len() == 2) {
        return None;
    }
    let c = &cmds[0];
    if c.addr.negate || !matches!(c.action, Action::Print) {
        return None;
    }
    let (start_line, end_line) = match (&c.addr.start, &c.addr.end) {
        (Some(Addr::Line(a)), None) if *a >= 1 => (*a, *a),
        (Some(Addr::Line(a)), Some(AddrEnd::Addr(Addr::Line(b)))) if *a >= 1 => (*a, (*b).max(*a)),
        (Some(Addr::Line(a)), Some(AddrEnd::RelLines(n))) if *a >= 1 => (*a, a.saturating_add(*n)),
        (Some(Addr::Line(a)), Some(AddrEnd::Addr(Addr::Last))) if *a >= 1 => (*a, usize::MAX),
        _ => return None,
    };
    // Optional second command: `sed -n 'A,Bp;Cq'` / `sed -n 'A,Bp;CQ'` early-quit after range.
    let quit_spec: Option<(usize, i32)> = if cmds.len() == 2 {
        let q = &cmds[1];
        if q.addr.negate || q.addr.end.is_some() {
            return None;
        }
        let code = match q.action {
            Action::Quit(code, _) => code,
            _ => return None,
        };
        match q.addr.start {
            Some(Addr::Line(ql)) if ql >= end_line => Some((ql, code)),
            _ => return None,
        }
    } else {
        None
    };

    let mut stdin = stdin;
    let mut buf = vec![0u8; 128 * 1024];
    let mut cur_line: usize = 1;
    let mut unterminated_out = false;
    let mut had_read_err = false;
    let mut quit_exit: Option<i32> = None;

    'all_files: for entry in files {
        let (mut rd, is_file): (File, bool) = match entry {
            None => match stdin.take() {
                Some(f) => (f, false),
                None => continue,
            },
            Some(p) => match sed_open_file(p) {
                Ok(f) => (f, true),
                Err((true, msg)) => {
                    let _ = out.flush();
                    return Some(Err(msg));
                }
                Err((false, msg)) => {
                    if abort_on_read_err {
                        return Some(Err(msg));
                    }
                    io.errf(format_args!("sed: {}\n", msg));
                    had_read_err = true;
                    continue;
                }
            },
        };
        if cur_line > end_line && is_file && quit_spec.map_or(true, |(_, qc)| qc == 0) {
            // Regular file after range end: already verified openable; no need to read it.
            continue;
        }
        let mut line_has_bytes = false;
        'read_file: loop {
            let n = match rd.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
            };
            if cur_line > end_line {
                if let Some((qline, qcode)) = quit_spec {
                    if cur_line >= qline {
                        quit_exit = Some(qcode);
                        break 'all_files;
                    }
                    for rel in memchr::memchr_iter(b'\n', &buf[..n]) {
                        cur_line += 1;
                        if cur_line >= qline && (rel + 1 < n || qline < cur_line) {
                            quit_exit = Some(qcode);
                            break 'all_files;
                        }
                    }
                    line_has_bytes = buf[n - 1] != b'\n';
                    continue;
                }
                // Draining stdin to EOF to match GNU sed without `q`.
                continue;
            }
            let mut pos = 0usize;
            if cur_line < start_line {
                for rel in memchr::memchr_iter(b'\n', &buf[..n]) {
                    cur_line += 1;
                    pos = rel + 1;
                    if cur_line == start_line {
                        break;
                    }
                }
                if cur_line < start_line {
                    line_has_bytes = pos < n;
                    continue;
                }
                if pos >= n {
                    line_has_bytes = false;
                    continue;
                }
            }
            // Now cur_line is in start_line..=end_line and pos < n.
            if unterminated_out {
                if let Err(e) = out.write_all(b"\n") {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
                unterminated_out = false;
            }
            let emit_start = pos;
            let mut hit_end = false;
            let mut emit_end = n;
            for rel in memchr::memchr_iter(b'\n', &buf[emit_start..n]) {
                cur_line += 1;
                if cur_line > end_line {
                    emit_end = emit_start + rel + 1;
                    hit_end = true;
                    break;
                }
            }
            if let Err(e) = out.write_all(&buf[emit_start..emit_end]) {
                return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
            }
            if hit_end {
                line_has_bytes = false;
                if let Some((qline, qcode)) = quit_spec {
                    if qline == end_line {
                        quit_exit = Some(qcode);
                        break 'all_files;
                    }
                    if qcode == 0 && is_file && files.len() == 1 {
                        break 'all_files;
                    }
                    if emit_end < n {
                        if cur_line >= qline {
                            quit_exit = Some(qcode);
                            break 'all_files;
                        }
                        for rel in memchr::memchr_iter(b'\n', &buf[emit_end..n]) {
                            cur_line += 1;
                            if cur_line >= qline && emit_end + rel + 1 < n {
                                quit_exit = Some(qcode);
                                break 'all_files;
                            }
                        }
                        line_has_bytes = buf[n - 1] != b'\n';
                    }
                } else if is_file {
                    break 'read_file;
                }
            } else {
                line_has_bytes = buf[n - 1] != b'\n';
            }
        }
        if line_has_bytes {
            if cur_line >= start_line && cur_line <= end_line {
                unterminated_out = true;
            }
            if let Some((qline, qcode)) = quit_spec {
                if cur_line >= qline {
                    quit_exit = Some(qcode);
                    break 'all_files;
                }
            }
            cur_line += 1;
        }
    }

    Some(match out.flush() {
        Ok(()) => Ok(if let Some(qc) = quit_exit {
            qc
        } else if had_read_err {
            2
        } else {
            0
        }),
        Err(e) if is_broken_pipe(&e) => Ok(141),
        Err(e) => Err(e.to_string()),
    })
}

/// Fast SIMD chunk-skipping path for `sed 'A,Bd'`, `sed 'Nd'`, `sed 'A,+Nd'`, `sed 'A,$d'`.
#[allow(clippy::too_many_arguments)]
fn try_fast_range_delete(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if quiet || sep != b'\n' || cmds.len() != 1 {
        return None;
    }
    let c = &cmds[0];
    if c.addr.negate || !matches!(c.action, Action::Delete) {
        return None;
    }
    let (start_line, end_line) = match (&c.addr.start, &c.addr.end) {
        (Some(Addr::Line(a)), None) if *a >= 1 => (*a, *a),
        (Some(Addr::Line(a)), Some(AddrEnd::Addr(Addr::Line(b)))) if *a >= 1 => (*a, (*b).max(*a)),
        (Some(Addr::Line(a)), Some(AddrEnd::RelLines(n))) if *a >= 1 => (*a, a.saturating_add(*n)),
        (Some(Addr::Line(a)), Some(AddrEnd::Addr(Addr::Last))) if *a >= 1 => (*a, usize::MAX),
        _ => return None,
    };

    let mut stdin = stdin;
    let mut buf = vec![0u8; 256 * 1024];
    let mut cur_line: usize = 1;
    let mut unterminated_out = false;
    let mut had_read_err = false;

    for entry in files {
        let (mut rd, is_file): (File, bool) = match entry {
            None => match stdin.take() {
                Some(f) => (f, false),
                None => continue,
            },
            Some(p) => match sed_open_file(p) {
                Ok(f) => (f, true),
                Err((true, msg)) => {
                    let _ = out.flush();
                    return Some(Err(msg));
                }
                Err((false, msg)) => {
                    if abort_on_read_err {
                        return Some(Err(msg));
                    }
                    io.errf(format_args!("sed: {}\n", msg));
                    had_read_err = true;
                    continue;
                }
            },
        };
        if end_line == usize::MAX && cur_line >= start_line && is_file {
            continue;
        }
        let mut line_has_bytes = false;
        let mut last_emitted_unterm = false;
        loop {
            let n = match rd.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Some(Err(crate::shell::io_err_text(&e))),
            };
            if cur_line > end_line {
                // Past deleted range: copy raw chunks straight to output without scanning newlines.
                if unterminated_out {
                    if let Err(e) = out.write_all(b"\n") {
                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                    }
                    unterminated_out = false;
                }
                if let Err(e) = out.write_all(&buf[..n]) {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
                last_emitted_unterm = buf[n - 1] != b'\n';
                line_has_bytes = last_emitted_unterm;
                continue;
            }
            if end_line == usize::MAX && cur_line >= start_line {
                // Draining stdin for `A,$d`
                continue;
            }
            let mut pos = 0usize;
            if cur_line < start_line {
                let mut emit_end = n;
                for rel in memchr::memchr_iter(b'\n', &buf[..n]) {
                    cur_line += 1;
                    if cur_line == start_line {
                        emit_end = rel + 1;
                        break;
                    }
                }
                if emit_end > 0 {
                    if unterminated_out {
                        if let Err(e) = out.write_all(b"\n") {
                            return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                        }
                        unterminated_out = false;
                    }
                    if let Err(e) = out.write_all(&buf[..emit_end]) {
                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                    }
                    last_emitted_unterm = buf[emit_end - 1] != b'\n';
                }
                pos = emit_end;
                if cur_line < start_line {
                    line_has_bytes = pos < n || last_emitted_unterm;
                    continue;
                }
                if pos >= n {
                    line_has_bytes = false;
                    continue;
                }
            }
            // Now cur_line is in start_line..=end_line and pos < n.
            if end_line == usize::MAX {
                line_has_bytes = false;
                last_emitted_unterm = false;
                if is_file {
                    break;
                }
                continue;
            }
            let mut skip_end = n;
            for rel in memchr::memchr_iter(b'\n', &buf[pos..n]) {
                cur_line += 1;
                if cur_line > end_line {
                    skip_end = pos + rel + 1;
                    break;
                }
            }
            if cur_line <= end_line {
                line_has_bytes = buf[n - 1] != b'\n';
                last_emitted_unterm = false;
                continue;
            }
            pos = skip_end;
            if pos < n {
                if unterminated_out {
                    if let Err(e) = out.write_all(b"\n") {
                        return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                    }
                    unterminated_out = false;
                }
                if let Err(e) = out.write_all(&buf[pos..n]) {
                    return Some(if is_broken_pipe(&e) { Ok(141) } else { Err(e.to_string()) });
                }
                last_emitted_unterm = buf[n - 1] != b'\n';
                line_has_bytes = last_emitted_unterm;
            } else {
                line_has_bytes = false;
                last_emitted_unterm = false;
            }
        }
        if line_has_bytes {
            if last_emitted_unterm && (cur_line < start_line || cur_line > end_line) {
                unterminated_out = true;
            }
            cur_line += 1;
        }
    }

    Some(match out.flush() {
        Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
        Err(e) if is_broken_pipe(&e) => Ok(141),
        Err(e) => Err(e.to_string()),
    })
}

/// Fast path for `sed '/re/d'`, `sed '/re/!d'`, `sed -n '/re/p'`, `sed -n '/re/!p'`
/// (single regex-addressed Delete/Print, newline-delimited). Reuses a single line buffer
/// and uses SIMD `memchr::memmem::Finder` for literal ASCII patterns.
fn try_fast_regex_filter(
    cmds: &[Cmd],
    quiet: bool,
    sep: u8,
    files: &[Option<PathBuf>],
    stdin: Option<File>,
    out: &mut dyn Write,
    io: &Io,
    abort_on_read_err: bool,
) -> Option<Result<i32, String>> {
    if sep != b'\n' || cmds.len() != 1 {
        return None;
    }
    let c = &cmds[0];
    if c.addr.end.is_some() {
        return None;
    }
    let emit_on_match = match (&c.action, quiet) {
        (Action::Delete, false) => c.addr.negate,
        (Action::Print, true) => !c.addr.negate,
        _ => return None,
    };
    let Some(Addr::Regex(Some(SedRegex::Fast(f)))) = &c.addr.start else {
        return None;
    };
    enum FastMatcher<'a> {
        Lit(memchr::memmem::Finder<'a>),
        Re(&'a FastRegex),
    }
    let lit_pat: Option<&str> = if !f.icase && !f.multiline {
        match crate::applets::grep::parse_simple_re(&f.raw_pat) {
            Some(crate::applets::grep::SimpleRe::Contains(s)) if !s.is_empty() && s.is_ascii() => Some(s),
            _ => None,
        }
    } else {
        None
    };
    let matcher = match lit_pat {
        Some(s) => FastMatcher::Lit(memchr::memmem::Finder::new(s.as_bytes())),
        None => FastMatcher::Re(f.as_ref()),
    };

    let mut stdin = stdin;
    let mut line_buf = Vec::with_capacity(4096);
    let mut unterminated_out = false;
    let mut had_read_err = false;

    for entry in files {
        let mut rd: Box<dyn BufRead> = match entry {
            None => match stdin.take() {
                Some(f) => Box::new(BufReader::with_capacity(64 * 1024, f)),
                None => continue,
            },
            Some(p) => match sed_open_file(p) {
                Ok(f) => Box::new(BufReader::with_capacity(64 * 1024, f)),
                Err((true, msg)) => {
                    let _ = out.flush();
                    return Some(Err(msg));
                }
                Err((false, msg)) => {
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
            let sb = if had_nl { &line_buf[..line_buf.len() - 1] } else { &line_buf[..] };
            let matched = match &matcher {
                FastMatcher::Lit(finder) => finder.find(sb).is_some(),
                FastMatcher::Re(re) => re.pick(sb).is_match(sb),
            };
            if matched == emit_on_match {
                let res = (|| -> std::io::Result<()> {
                    if unterminated_out {
                        out.write_all(b"\n")?;
                        unterminated_out = false;
                    }
                    if had_nl {
                        out.write_all(&line_buf)?;
                    } else {
                        out.write_all(sb)?;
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
    Some(match out.flush() {
        Ok(()) => Ok(if had_read_err { 2 } else { 0 }),
        Err(e) if is_broken_pipe(&e) => Ok(141),
        Err(e) => Err(e.to_string()),
    })
}

thread_local! {
    static SED_CMD_CACHE: std::cell::RefCell<Vec<((String, bool, bool), Vec<Cmd>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

enum SedParseErr {
    Syntax(String),
    MissingLabel(String),
}

fn collect_sed_labels<'a>(cmds: &'a [Cmd], labels: &mut std::collections::HashSet<&'a str>) {
    for c in cmds {
        match &c.action {
            Action::Label(l) => {
                labels.insert(l.as_str());
            }
            Action::Block(inner) => collect_sed_labels(inner, labels),
            _ => {}
        }
    }
}

fn check_sed_branch_labels(cmds: &[Cmd], labels: &std::collections::HashSet<&str>) -> Result<(), String> {
    for c in cmds {
        match &c.action {
            Action::Branch(Some(l)) | Action::BranchIf(Some(l), _) => {
                if !labels.contains(l.as_str()) {
                    return Err(l.clone());
                }
            }
            Action::Block(inner) => check_sed_branch_labels(inner, labels)?,
            _ => {}
        }
    }
    Ok(())
}

fn take_cached_sed_cmds(full_script: &str, ere: bool, c_locale: bool) -> Result<Vec<Cmd>, SedParseErr> {
    let hit = SED_CMD_CACHE.with(|c| {
        let mut v = c.borrow_mut();
        if let Some(pos) = v.iter().position(|((s, e, cl), _)| *e == ere && *cl == c_locale && s == full_script) {
            Some(v.swap_remove(pos).1)
        } else {
            None
        }
    });
    if let Some(mut cmds) = hit {
        reset_cmds(&mut cmds);
        return Ok(cmds);
    }
    let chars: Vec<char> = full_script.chars().collect();
    let mut pos = 0;
    let cmds = parse_cmds(&chars, &mut pos, ere, c_locale, false, 0).map_err(SedParseErr::Syntax)?;
    let mut labels = std::collections::HashSet::new();
    collect_sed_labels(&cmds, &mut labels);
    if let Err(missing) = check_sed_branch_labels(&cmds, &labels) {
        return Err(SedParseErr::MissingLabel(missing));
    }
    Ok(cmds)
}

fn return_cached_sed_cmds(full_script: String, ere: bool, c_locale: bool, mut cmds: Vec<Cmd>) {
    if full_script.len() > 4096 {
        return;
    }
    reset_cmds(&mut cmds);
    SED_CMD_CACHE.with(|c| {
        let mut v = c.borrow_mut();
        if v.len() >= 16 {
            v.remove(0);
        }
        v.push(((full_script, ere, c_locale), cmds));
    });
}

fn cmds_has_side_io(cmds: &[Cmd]) -> bool {
    for c in cmds {
        match &c.action {
            Action::WriteFile(_)
            | Action::WriteFirst(_)
            | Action::ReadFile(_)
            | Action::ReadLine(_)
            | Action::Exec(_) => return true,
            Action::Subst(sc) if sc.exec || sc.wfile.is_some() => return true,
            Action::Block(inner) if cmds_has_side_io(inner) => return true,
            _ => {}
        }
    }
    false
}

/// Zero-pipe / zero-thread in-memory `sed` for stdin-only `$(echo/printf ... | sed ...)`,
/// reusing compiled regexes/AST via `SED_CMD_CACHE` and avoiding 256 KiB streaming buffers.
/// Returns `None` on `-i`, `-f`, file operands, script file-I/O (`r`/`w`/`e`), or parse/option errors.
pub fn run_in_mem(args: &[String], input: &[u8], c_locale: bool, io: &Io, cwd: PathBuf) -> Option<(Vec<u8>, i32)> {
    let mut quiet = false;
    let mut ere = false;
    let mut sep = b'\n';
    let mut scripts: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut opts_done = false;
    let mut i = 0usize;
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
        } else if a == "--unbuffered" || a == "-u" || a == "--separate" || a == "-s" {
            // single stdin stream: -s is a no-op
        } else if a == "--expression" {
            i += 1;
            scripts.push(args.get(i)?.clone());
        } else if let Some(s) = a.strip_prefix("--expression=") {
            scripts.push(s.to_string());
        } else if !a.starts_with("--") {
            let bytes = a.as_bytes();
            let mut k = 1;
            while k < bytes.len() {
                match bytes[k] {
                    b'n' => quiet = true,
                    b'E' | b'r' => ere = true,
                    b'z' => sep = 0,
                    b's' | b'u' => {}
                    b'e' => {
                        if k + 1 < bytes.len() {
                            scripts.push(a[k + 1..].to_string());
                        } else {
                            i += 1;
                            scripts.push(args.get(i)?.clone());
                        }
                        break;
                    }
                    _ => return None,
                }
                k += 1;
            }
        } else {
            return None;
        }
        i += 1;
    }
    if scripts.is_empty() {
        if files.is_empty() {
            return None;
        }
        scripts.push(files.remove(0));
    }
    if !(files.is_empty() || (files.len() == 1 && files[0] == "-")) {
        return None;
    }
    if scripts.first().is_some_and(|s| s.starts_with("#n")) {
        quiet = true;
    }
    let full_script = if scripts.len() == 1 {
        scripts.pop().unwrap()
    } else {
        scripts.join("\n")
    };
    let mut cmds = take_cached_sed_cmds(&full_script, ere, c_locale).ok()?;
    if cmds_has_side_io(&cmds) {
        return_cached_sed_cmds(full_script, ere, c_locale, cmds);
        return None;
    }
    let mut out_buf = Vec::with_capacity(input.len() + 16);
    let mut unterminated = false;
    let mut src = match LineSource::from_bytes(input.to_vec(), sep, io) {
        Ok(s) => s,
        Err(_) => {
            return_cached_sed_cmds(full_script, ere, c_locale, cmds);
            return None;
        }
    };
    let res = run_stream_src(&mut cmds, quiet, sep, &mut src, &mut out_buf, cwd, io, &mut unterminated, None);
    return_cached_sed_cmds(full_script, ere, c_locale, cmds);
    match res {
        Ok(code) => Some((out_buf, code)),
        Err(e) => {
            io.errf(format_args!("sed: {}\n", e));
            Some((out_buf, sed_err_code(&e)))
        }
    }
}

#[inline(never)]
pub fn run_with_locale(args: Vec<String>, io: &Io, cwd: PathBuf, c_locale: bool) -> i32 {
    run_with_env(args, io, cwd, c_locale, None)
}

#[inline(never)]
pub fn run_with_env(
    args: Vec<String>,
    io: &Io,
    cwd: PathBuf,
    c_locale: bool,
    env_override: Option<Vec<(String, String)>>,
) -> i32 {
    let mut quiet = false;
    let mut ere = false;
    let mut separate = false;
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
                Some(f) => match read_script_file(&cwd, f, io) {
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
            match read_script_file(&cwd, f, io) {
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
                        match read_script_file(&cwd, &f, io) {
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

    if scripts.first().is_some_and(|s| s.starts_with("#n")) {
        quiet = true;
    }
    let full_script = if scripts.len() == 1 { scripts.pop().unwrap() } else { scripts.join("\n") };
    let mut cmds = match take_cached_sed_cmds(&full_script, ere, c_locale) {
        Ok(c) => c,
        Err(SedParseErr::MissingLabel(lbl)) => {
            io.errf(format_args!("sed: can't find label for jump to `{}'\n", lbl));
            return 4;
        }
        Err(SedParseErr::Syntax(e)) => {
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
            let mut out_buf: Vec<u8> = Vec::new();
            reset_cmds(&mut cmds);
            let mut unterminated = false;
            let r = match try_fast_subst(&cmds, quiet, sep, &[Some(p.clone())], None, &mut out_buf, io, true)
                .or_else(|| try_fast_trans(&cmds, quiet, sep, &[Some(p.clone())], None, &mut out_buf, io, true))
                .or_else(|| try_fast_range_print(&cmds, quiet, sep, &[Some(p.clone())], None, &mut out_buf, io, true))
                .or_else(|| try_fast_range_delete(&cmds, quiet, sep, &[Some(p.clone())], None, &mut out_buf, io, true))
                .or_else(|| try_fast_regex_filter(&cmds, quiet, sep, &[Some(p.clone())], None, &mut out_buf, io, true))
            {
                Some(res) => res,
                None => run_stream(&mut cmds, quiet, sep, vec![(fname.clone(), Some(p.clone()))], None, &mut out_buf, cwd.clone(), io, true, &mut unterminated, env_override.as_deref()),
            };
            match r {
                Ok(_) => {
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
                    exit_code = sed_err_code(&e);
                }
            }
        }
        return exit_code;
    }

    let has_non_stdin_dev_fd = files.iter().any(|f| sed_dev_fd(f).is_some_and(|n| n != 0));
    let inputs: Vec<(String, Option<PathBuf>)> = if files.is_empty() {
        vec![("-".to_string(), None)]
    } else {
        files
            .iter()
            .map(|f| {
                if f == "-" || sed_dev_fd(f) == Some(0) {
                    (f.clone(), None)
                } else {
                    (f.clone(), Some(path::resolve(&cwd, f)))
                }
            })
            .collect()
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
            let r = run_stream(&mut cmds, quiet, sep, vec![inp], this_stdin, &mut out, cwd.clone(), io, false, &mut unterminated_out, env_override.as_deref());
            match r {
                Ok(141) => return 141,
                Ok(c) if c != 0 => exit_code = c,
                Ok(_) => {}
                Err(e) => {
                    io.errf(format_args!("sed: {}\n", e));
                    exit_code = sed_err_code(&e);
                }
            }
        }
        let _ = out.flush();
        return exit_code;
    }

    let mut unterminated_out = false;
    let r = match if has_non_stdin_dev_fd {
        None
    } else {
        try_fast_subst(&cmds, quiet, sep, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false)
            .or_else(|| try_fast_trans(&cmds, quiet, sep, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false))
            .or_else(|| try_fast_range_print(&cmds, quiet, sep, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false))
            .or_else(|| try_fast_range_delete(&cmds, quiet, sep, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false))
            .or_else(|| try_fast_regex_filter(&cmds, quiet, sep, &fast_inputs, stdin_f.as_ref().and_then(|f| f.try_clone().ok()), &mut out, io, false))
    } {
        Some(res) => res,
        None => run_stream(&mut cmds, quiet, sep, inputs, stdin_f, &mut out, cwd, io, false, &mut unterminated_out, env_override.as_deref()),
    };
    let rc = match r {
        Ok(code) => code,
        Err(e) => {
            let _ = out.flush();
            io.errf(format_args!("sed: {}\n", e));
            sed_err_code(&e)
        }
    };
    return_cached_sed_cmds(full_script, ere, c_locale, cmds);
    rc
}

#[inline]
fn sed_err_code(e: &str) -> i32 {
    if e.starts_with("read error on ") {
        4
    } else if e.starts_with("can't read ") {
        2
    } else {
        1
    }
}

fn sed_open_file(p: &std::path::Path) -> Result<File, (bool, String)> {
    match File::open(p) {
        Ok(f) => {
            #[cfg(not(windows))]
            if f.metadata().is_ok_and(|m| m.is_dir()) {
                return Err((true, format!("read error on {}: Is a directory", p.display())));
            }
            Ok(f)
        }
        Err(e) => {
            #[cfg(windows)]
            if e.kind() == std::io::ErrorKind::PermissionDenied && p.is_dir() {
                return Err((true, format!("read error on {}: Is a directory", p.display())));
            }
            Err((false, sed_cant_read(p, &e)))
        }
    }
}

#[cold]
#[inline(never)]
fn sed_cant_read(p: &std::path::Path, e: &std::io::Error) -> String {
    format!("can't read {}: {}", p.display(), crate::shell::io_err_text(e))
}

fn sed_dev_fd(path: &str) -> Option<usize> {
    match path {
        "/dev/stdin" => Some(0),
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => path.strip_prefix("/dev/fd/")?.parse::<usize>().ok(),
    }
}

fn read_script_file(cwd: &PathBuf, f: &str, io: &Io) -> Result<String, String> {
    if let Some(fd_num) = if f == "-" { Some(0) } else { sed_dev_fd(f) } {
        if let Some(fd) = io.get_fd(fd_num) {
            let mut bytes = Vec::new();
            let mut r = &**fd;
            r.read_to_end(&mut bytes)
                .map_err(|e| format!("couldn't open file {}: {}", f, crate::shell::io_err_text(&e)))?;
            return Ok(crate::shell::encode_raw_vec(bytes));
        }
        if cfg!(windows) || fd_num <= 2 {
            return Err(format!("couldn't open file {}: Bad file descriptor", f));
        }
    }
    let p = path::resolve(cwd, f);
    std::fs::read(&p)
        .map(crate::shell::encode_raw_vec)
        .map_err(|e| format!("couldn't open file {}: {}", f, crate::shell::io_err_text(&e)))
}
