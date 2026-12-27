//! A minimal `jq` (flash-sh's own, used only when no real jq is on PATH).
//!
//! Filters: `.`, `.a.b`, `."a"`, `.[N]`, `.["k"]`, `.[]`, postfix `?`, `|`, `,`, `( )`, literals
//! (numbers, strings, true/false/null), `[ ... ]`, `{k: v, "k": v, k}`, `$name`, comparisons
//! `== != < <= > >=`, `and` `or` `//`, `+ - * / %`, and the functions `keys`, `keys_unsorted`,
//! `length`, `select(f)`, `map(f)`, `not`, `empty`, `type`, `add`, `has(k)`, `to_entries`,
//! `from_entries`, `with_entries(f)`, and the update-assignment operators `|=` `=` `+=` `-=` `*=`
//! `/=` `%=` `//=` on path expressions (`.a`, `.[e]`, `.[]`, `?`, `|`, `,`, `select(f)`, `empty`).
//! Options: -r -j -c -e -n -s, --arg name value, --argjson name json (short flags combine: -rc).
//! Anything else is refused with "jq: error: unsupported ..." and exit status 3.
//!
//! Output follows jq 1.7: 2-space indent, object keys in insertion order, number literals from
//! the input printed as they were written (canonical decimal form), computed numbers in jq's
//! shortest form (1e+17, 1e-05).
use crate::shell::Io;
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;

// ------------------------------------------------------------------ values

const SMALL_OBJ_CAP: usize = 4;

enum JObjRepr {
    Small {
        len: u8,
        entries: [std::mem::MaybeUninit<(Rc<str>, J)>; SMALL_OBJ_CAP],
    },
    Heap {
        pairs: Vec<(Rc<str>, J)>,
        index: Option<Box<crate::shell::HashMap<Rc<str>, usize>>>,
    },
}

impl Drop for JObjRepr {
    fn drop(&mut self) {
        if let JObjRepr::Small { len, entries } = self {
            let n = *len as usize;
            *len = 0;
            for entry in &mut entries[..n] {
                unsafe { entry.assume_init_drop() };
            }
        }
    }
}

impl Clone for JObjRepr {
    fn clone(&self) -> Self {
        match self {
            JObjRepr::Small { len, entries } => {
                let mut out = JObjRepr::Small {
                    len: 0,
                    entries: [const { std::mem::MaybeUninit::uninit() }; SMALL_OBJ_CAP],
                };
                if let JObjRepr::Small { len: out_len, entries: out_entries } = &mut out {
                    for i in 0..(*len as usize) {
                        let cloned = unsafe { entries[i].assume_init_ref() }.clone();
                        out_entries[i].write(cloned);
                        *out_len = (i + 1) as u8;
                    }
                }
                out
            }
            JObjRepr::Heap { pairs, index } => JObjRepr::Heap {
                pairs: pairs.clone(),
                index: index.clone(),
            },
        }
    }
}

pub struct JObj {
    repr: JObjRepr,
}

impl Default for JObj {
    #[inline]
    fn default() -> Self {
        Self {
            repr: JObjRepr::Small {
                len: 0,
                entries: [const { std::mem::MaybeUninit::uninit() }; SMALL_OBJ_CAP],
            },
        }
    }
}

impl Clone for JObj {
    #[inline]
    fn clone(&self) -> Self {
        Self { repr: self.repr.clone() }
    }
}

impl std::fmt::Debug for JObj {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice().iter()).finish()
    }
}

impl std::ops::Deref for JObj {
    type Target = [(Rc<str>, J)];
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl JObj {
    const HASH_THRESHOLD: usize = 32;

    #[inline]
    fn as_slice(&self) -> &[(Rc<str>, J)] {
        match &self.repr {
            JObjRepr::Small { len, entries } => unsafe {
                std::slice::from_raw_parts(entries.as_ptr() as *const (Rc<str>, J), *len as usize)
            },
            JObjRepr::Heap { pairs, .. } => pairs.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [(Rc<str>, J)] {
        match &mut self.repr {
            JObjRepr::Small { len, entries } => unsafe {
                std::slice::from_raw_parts_mut(entries.as_mut_ptr() as *mut (Rc<str>, J), *len as usize)
            },
            JObjRepr::Heap { pairs, .. } => pairs.as_mut_slice(),
        }
    }

    #[inline]
    fn with_capacity(cap: usize) -> Self {
        if cap <= SMALL_OBJ_CAP {
            Self::default()
        } else {
            Self {
                repr: JObjRepr::Heap {
                    pairs: Vec::with_capacity(cap),
                    index: None,
                },
            }
        }
    }

    fn from_vec(pairs: Vec<(Rc<str>, J)>) -> Self {
        let index = if pairs.len() >= Self::HASH_THRESHOLD {
            let mut m: crate::shell::HashMap<Rc<str>, usize> =
                crate::shell::HashMap::with_capacity_and_hasher(pairs.len(), Default::default());
            for (i, (k, _)) in pairs.iter().enumerate() {
                m.insert(k.clone(), i);
            }
            Some(Box::new(m))
        } else {
            None
        };
        Self { repr: JObjRepr::Heap { pairs, index } }
    }

    #[inline]
    fn clear(&mut self) {
        match &mut self.repr {
            JObjRepr::Small { len, entries } => {
                let n = *len as usize;
                *len = 0;
                for entry in &mut entries[..n] {
                    unsafe { entry.assume_init_drop() };
                }
            }
            JObjRepr::Heap { pairs, index } => {
                pairs.clear();
                *index = None;
            }
        }
    }

    #[inline]
    fn get(&self, k: &str) -> Option<&J> {
        match &self.repr {
            JObjRepr::Heap { pairs, index: Some(idx) } => idx.get(k).map(|&i| &pairs[i].1),
            _ => self.as_slice().iter().find(|(x, _)| &**x == k).map(|(_, v)| v),
        }
    }

    #[inline]
    fn get_mut(&mut self, k: &str) -> Option<&mut J> {
        match &mut self.repr {
            JObjRepr::Heap { pairs, index: Some(idx) } => idx.get(k).copied().map(|i| &mut pairs[i].1),
            JObjRepr::Heap { pairs, index: None } => {
                pairs.iter_mut().find(|(x, _)| &**x == k).map(|(_, v)| v)
            }
            JObjRepr::Small { len, entries } => {
                let sl = unsafe {
                    std::slice::from_raw_parts_mut(entries.as_mut_ptr() as *mut (Rc<str>, J), *len as usize)
                };
                sl.iter_mut().find(|(x, _)| &**x == k).map(|(_, v)| v)
            }
        }
    }

    #[inline]
    fn pos(&self, k: &str) -> Option<usize> {
        match &self.repr {
            JObjRepr::Heap { index: Some(idx), .. } => idx.get(k).copied(),
            _ => self.as_slice().iter().position(|(x, _)| &**x == k),
        }
    }

    #[inline]
    fn insert(&mut self, k: Rc<str>, v: J) {
        match &mut self.repr {
            JObjRepr::Small { len, entries } => {
                let n = *len as usize;
                let sl = unsafe {
                    std::slice::from_raw_parts_mut(entries.as_mut_ptr() as *mut (Rc<str>, J), n)
                };
                for e in sl.iter_mut() {
                    if Rc::ptr_eq(&e.0, &k) || e.0 == k {
                        e.1 = v;
                        return;
                    }
                }
                if n < SMALL_OBJ_CAP {
                    entries[n].write((k, v));
                    *len = (n + 1) as u8;
                    return;
                }
                let mut pairs = Vec::with_capacity(SMALL_OBJ_CAP * 2);
                *len = 0;
                for entry in &mut entries[..SMALL_OBJ_CAP] {
                    pairs.push(unsafe { entry.assume_init_read() });
                }
                pairs.push((k, v));
                self.repr = JObjRepr::Heap { pairs, index: None };
            }
            JObjRepr::Heap { pairs, index } => {
                if let Some(ref mut idx) = index {
                    if let Some(&pos) = idx.get(&k) {
                        pairs[pos].1 = v;
                    } else {
                        let pos = pairs.len();
                        idx.insert(k.clone(), pos);
                        pairs.push((k, v));
                    }
                    return;
                }
                if let Some(e) = pairs.iter_mut().find(|(x, _)| Rc::ptr_eq(x, &k) || *x == k) {
                    e.1 = v;
                    return;
                }
                pairs.push((k, v));
                if pairs.len() == Self::HASH_THRESHOLD {
                    let mut m: crate::shell::HashMap<Rc<str>, usize> =
                        crate::shell::HashMap::with_capacity_and_hasher(Self::HASH_THRESHOLD * 2, Default::default());
                    for (i, (ek, _)) in pairs.iter().enumerate() {
                        m.insert(ek.clone(), i);
                    }
                    *index = Some(Box::new(m));
                }
            }
        }
    }

    fn remove_at(&mut self, i: usize) {
        match &mut self.repr {
            JObjRepr::Small { len, entries } => {
                let n = *len as usize;
                assert!(i < n);
                *len = (n - 1) as u8;
                unsafe {
                    entries[i].assume_init_drop();
                    for j in (i + 1)..n {
                        entries[j - 1].write(entries[j].assume_init_read());
                    }
                }
            }
            JObjRepr::Heap { pairs, index } => {
                pairs.remove(i);
                if pairs.len() < Self::HASH_THRESHOLD {
                    *index = None;
                } else if let Some(ref mut idx) = index {
                    idx.clear();
                    for (j, (ek, _)) in pairs.iter().enumerate() {
                        idx.insert(ek.clone(), j);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    /// value, and the literal text as written in the input (dropped by arithmetic)
    Num(f64, Option<Rc<str>>),
    Str(Rc<str>),
    Arr(Rc<Vec<J>>),
    Obj(Rc<JObj>),
}

impl J {
    fn num(x: f64) -> J {
        J::Num(x, None)
    }
    fn truthy(&self) -> bool {
        !matches!(self, J::Null | J::Bool(false))
    }
    fn kind(&self) -> &'static str {
        match self {
            J::Null => "null",
            J::Bool(_) => "boolean",
            J::Num(..) => "number",
            J::Str(_) => "string",
            J::Arr(_) => "array",
            J::Obj(_) => "object",
        }
    }
    fn rank(&self) -> u8 {
        match self {
            J::Null => 0,
            J::Bool(false) => 1,
            J::Bool(true) => 2,
            J::Num(..) => 3,
            J::Str(_) => 4,
            J::Arr(_) => 5,
            J::Obj(_) => 6,
        }
    }
    fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(o) => o.get(k),
            _ => None,
        }
    }
}

fn dec_parts(s: &str) -> Option<(bool, String, i64)> {
    let (neg, t) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(p) => (&t[..p], t[p + 1..].parse::<i64>().ok()?),
        None => (t, 0),
    };
    let (ip, fp) = match mant.find('.') {
        Some(p) => (&mant[..p], &mant[p + 1..]),
        None => (mant, ""),
    };
    let mut all = String::with_capacity(ip.len() + fp.len());
    all.push_str(ip);
    all.push_str(fp);
    let trimmed_lead = all.trim_start_matches('0');
    if trimmed_lead.is_empty() {
        return Some((false, String::new(), 0));
    }
    let e = exp.checked_sub(fp.len() as i64)?;
    let adj = e.checked_add(trimmed_lead.len() as i64 - 1)?;
    let sig = trimmed_lead.trim_end_matches('0').to_string();
    Some((neg, sig, adj))
}

#[cold]
#[inline(never)]
fn cmp_num_dec(x: f64, lx: Option<&str>, y: f64, ly: Option<&str>) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::*;
    if x.is_nan() || y.is_nan() {
        return None;
    }
    let sx = lx.map(|s| s.to_string()).or_else(|| x.is_finite().then(|| format!("{:e}", x)))?;
    let sy = ly.map(|s| s.to_string()).or_else(|| y.is_finite().then(|| format!("{:e}", y)))?;
    let (na, sa, ea) = dec_parts(&sx)?;
    let (nb, sb, eb) = dec_parts(&sy)?;
    if sa.is_empty() && sb.is_empty() {
        return Some(Equal);
    }
    if sa.is_empty() {
        return Some(if nb { Greater } else { Less });
    }
    if sb.is_empty() {
        return Some(if na { Less } else { Greater });
    }
    if na != nb {
        return Some(if na { Less } else { Greater });
    }
    let mag = ea.cmp(&eb).then_with(|| sa.as_bytes().cmp(sb.as_bytes()));
    Some(if na { mag.reverse() } else { mag })
}

fn cmp_num(x: f64, lx: Option<&str>, y: f64, ly: Option<&str>) -> std::cmp::Ordering {
    if x < y {
        return std::cmp::Ordering::Less;
    }
    if x > y {
        return std::cmp::Ordering::Greater;
    }
    if lx != ly && (lx.is_some() || ly.is_some()) {
        if let Some(ord) = cmp_num_dec(x, lx, y, ly) {
            return ord;
        }
    }
    x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
}

/// jq's total order: null < false < true < numbers < strings < arrays < objects.
fn cmp(a: &J, b: &J) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (ra, rb) = (a.rank(), b.rank());
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (J::Num(x, lx), J::Num(y, ly)) => cmp_num(*x, lx.as_deref(), *y, ly.as_deref()),
        (J::Str(x), J::Str(y)) => x.as_bytes().cmp(y.as_bytes()),
        (J::Arr(x), J::Arr(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                let c = cmp(p, q);
                if c != Equal {
                    return c;
                }
            }
            x.len().cmp(&y.len())
        }
        (J::Obj(x), J::Obj(y)) => {
            // keys (sorted) first, then the values in key order
            let kx = sorted_keys(x);
            let ky = sorted_keys(y);
            let c = kx.iter().map(|k| k.as_bytes()).cmp(ky.iter().map(|k| k.as_bytes()));
            if c != Equal {
                return c;
            }
            for k in &kx {
                let c = cmp(a.get(k).unwrap(), b.get(k).unwrap());
                if c != Equal {
                    return c;
                }
            }
            Equal
        }
        _ => Equal,
    }
}

fn sorted_keys(o: &[(Rc<str>, J)]) -> Vec<Rc<str>> {
    let mut v: Vec<Rc<str>> = o.iter().map(|(k, _)| k.clone()).collect();
    crate::applets::sort_cold(&mut v, |a, b| a.cmp(b));
    v
}

// ------------------------------------------------------------------ JSON parsing

/// Nesting limits. JSON input: jq 1.7's MAX_PARSING_DEPTH. Output: jq prints values nested
/// deeper than this as `<skipped: too deep>`. Filter text and evaluation get limits of their own
/// so no input or program can run the recursive code off a 1 MiB (Windows main thread) stack.
const MAX_PARSE_DEPTH: usize = 256;
const MAX_PRINT_DEPTH: usize = 256;
const MAX_FILTER_DEPTH: usize = 256;
const MAX_EVAL_DEPTH: u32 = 512;
/// Longest filter accepted, in tokens: bounds how deep an operator chain (`1+1+1...`, `a|b|c...`)
/// can make the syntax tree, which is walked and dropped recursively.
const MAX_FILTER_TOKENS: usize = 10000;

thread_local! {
    static EVAL_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline]
fn str_cache_slot(b: &[u8], mask: usize) -> usize {
    let len = b.len();
    if len == 0 {
        return 0;
    }
    let h = (b[0] as usize)
        .wrapping_mul(31)
        .wrapping_add(b[len - 1] as usize)
        .wrapping_mul(31)
        .wrapping_add(b[len >> 1] as usize)
        .wrapping_mul(31)
        .wrapping_add(len);
    (h ^ (h >> 8)) & mask
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    valid_utf8: bool,
    keys: crate::shell::HashMap<Rc<str>, ()>,
    key_cache: Box<[Option<Rc<str>>; 64]>,
    val_cache: Box<[Option<Rc<str>>; 256]>,
    free_objs: Vec<Rc<JObj>>,
}

enum FastEqVal<'a> {
    Str(&'a [u8]),
    Bool(bool),
    Null,
    Num(f64),
}

enum FastAtomOp<'a> {
    Eq(FastEqVal<'a>, bool),
    /// Numeric comparison against finite literal: 0=`<`, 1=`<=`, 2=`>`, 3=`>=`
    NumCmp(u8, f64),
    /// Bare truthiness check (`.k` or `.k | not`)
    Truthy(bool),
    /// String prefix/suffix/substring predicate: 0=`startswith`, 1=`endswith`, 2=`contains`
    StrPred(u8, &'a [u8]),
    /// Length comparison against finite literal: 0=`<`, 1=`<=`, 2=`>`, 3=`>=`, 4=`==`, 5=`!=`
    LenCmp(u8, f64),
}

struct FastRawAtom<'a> {
    key: &'a [u8],
    op: FastAtomOp<'a>,
}

struct FastRawPred<'a> {
    atoms: Vec<FastRawAtom<'a>>,
    key_mask: u64,
}

#[inline(always)]
fn fast_key_bit(b: &[u8]) -> u64 {
    let len = b.len();
    let f = b.first().copied().unwrap_or(0) as usize;
    let l = b.last().copied().unwrap_or(0) as usize;
    1u64 << ((len ^ (f << 2) ^ (l << 4)) & 63)
}

enum ExtractEqRes {
    Matched(Rc<JObj>),
    Skipped,
    Fallback(Rc<JObj>),
}

impl FastRawPred<'_> {
    #[inline(always)]
    fn has_str_pred(&self) -> bool {
        self.atoms.iter().any(|a| matches!(a.op, FastAtomOp::StrPred(..)))
    }

    #[inline(always)]
    fn matches_obj(&self, obj: &JObj) -> bool {
        self.atoms.iter().all(|a| {
            let key = std::str::from_utf8(a.key).unwrap_or("");
            let val = obj.get(key).unwrap_or(&J::Null);
            match &a.op {
                FastAtomOp::Eq(ev, neg) => {
                    let hit = match (ev, val) {
                        (FastEqVal::Str(lit), J::Str(st)) => st.as_bytes() == *lit,
                        (FastEqVal::Bool(eb), J::Bool(vb)) => eb == vb,
                        (FastEqVal::Null, J::Null) => true,
                        (FastEqVal::Num(en), J::Num(vn, _)) => en == vn,
                        _ => false,
                    };
                    hit ^ *neg
                }
                FastAtomOp::NumCmp(c, rhs) => match val {
                    J::Num(vn, _) => match *c {
                        0 => *vn < *rhs,
                        1 => *vn <= *rhs,
                        2 => *vn > *rhs,
                        _ => *vn >= *rhs,
                    },
                    J::Null | J::Bool(_) => *c <= 1,
                    J::Str(_) | J::Arr(_) | J::Obj(_) => *c >= 2,
                },
                FastAtomOp::Truthy(neg) => val.truthy() ^ *neg,
                FastAtomOp::StrPred(..) => false,
                FastAtomOp::LenCmp(c, rhs) => match val {
                    J::Null => cmp_len_op(*c, 0.0, *rhs),
                    J::Arr(a) => cmp_len_op(*c, a.len() as f64, *rhs),
                    J::Obj(o) => cmp_len_op(*c, o.len() as f64, *rhs),
                    J::Str(s) => cmp_len_op(*c, s.chars().count() as f64, *rhs),
                    J::Num(n, _) => cmp_len_op(*c, n.abs(), *rhs),
                    J::Bool(_) => false,
                },
            }
        })
    }

    #[inline(always)]
    fn missing_ok(&self) -> bool {
        self.atoms.iter().all(|a| match &a.op {
            FastAtomOp::Eq(FastEqVal::Null, neg) => !*neg,
            FastAtomOp::Eq(_, neg) => *neg,
            FastAtomOp::NumCmp(c, _) => *c <= 1,
            FastAtomOp::Truthy(neg) => *neg,
            FastAtomOp::StrPred(..) => false,
            FastAtomOp::LenCmp(c, rhs) => cmp_len_op(*c, 0.0, *rhs),
        })
    }

    #[inline(always)]
    fn find_atom(&self, raw: &[u8]) -> Option<usize> {
        if (self.key_mask & fast_key_bit(raw)) == 0 {
            return None;
        }
        if self.atoms.len() == 1 {
            return if self.atoms[0].key == raw { Some(0) } else { None };
        }
        self.atoms.iter().position(|a| a.key == raw)
    }
}

#[derive(Clone, Copy)]
enum MapScalarOp {
    AsciiUpcase,
    AsciiDowncase,
    ToString,
    ToNumber,
    Length,
}

#[derive(Clone, Copy)]
enum StrUpdateOp<'a> {
    AsciiUpcase,
    AsciiDowncase,
    LTrimStr(&'a str),
    RTrimStr(&'a str),
    Trim(u8), // 0=trim, 1=ltrim, 2=rtrim
    SubLit { pat: &'a str, flags: &'a str, repl: &'a str, global: bool, plain_lit: bool },
}

enum FastUpdateRhs<'a> {
    Lit(&'a J),
    Field(&'a str),
    FieldLen(&'a str),
    FieldArrIdx(&'a str, i64),
    FieldArith(&'a str, &'static str, f64, bool),
    StrTransform(StrUpdateOp<'a>),
    ArrMap(MapScalarOp),
}

struct FastUpdateStep<'a> {
    op: &'static str,
    key: &'a Rc<str>,
    rhs: FastUpdateRhs<'a>,
}

enum PatchSlot {
    Raw { ks: usize, ke: usize, vs: usize, ve: usize },
    RawArrCase { ks: usize, ke: usize, vs: usize, ve: usize, up: bool },
    Parsed { ks: usize, ke: usize, owned_key: Option<Rc<str>>, val: J },
}

enum NestedOut {
    Scratch,
    Val(J),
    Suppress,
    RuntimeErr(String),
}

#[derive(Clone, Copy)]
enum ArrProjOp {
    Field(usize),
    FieldLen(usize),
    Lit(usize),
}

enum FastObjVal<'a> {
    Identity,
    Lit(&'a J),
    Field(&'a str),
    FieldLen(&'a str),
    FieldArrIdx(&'a str, i64),
    FieldArith(&'a str, &'static str, f64, bool),
}

enum FastInterpPart<'a> {
    Lit(&'a str),
    Field(&'a str),
}

struct ObjProjPlan<'a> {
    uniq_keys: [&'a [u8]; 16],
    nuniq: usize,
    key_mask: u64,
    field_slot: [u8; 16],
    prefixes: Vec<String>,
}

impl<'a> ObjProjPlan<'a> {
    fn build(fields: &[(&'a str, FastObjVal<'a>)]) -> Option<Self> {
        if fields.is_empty() || fields.len() > 16 {
            return None;
        }
        let mut uniq_keys: [&'a [u8]; 16] = [b""; 16];
        let mut nuniq = 0usize;
        let mut key_mask = 0u64;
        let mut field_slot: [u8; 16] = [0; 16];
        let mut prefixes = Vec::with_capacity(fields.len());
        for (fi, (ok, vf)) in fields.iter().enumerate() {
            match vf {
                FastObjVal::Identity => return None,
                FastObjVal::Lit(_) => {}
                FastObjVal::Field(fk)
                | FastObjVal::FieldLen(fk)
                | FastObjVal::FieldArrIdx(fk, _)
                | FastObjVal::FieldArith(fk, ..) => {
                    let kb = fk.as_bytes();
                    let pos = if let Some(p) = uniq_keys[..nuniq].iter().position(|&k| k == kb) {
                        p
                    } else {
                        let p = nuniq;
                        uniq_keys[p] = kb;
                        key_mask |= fast_key_bit(kb);
                        nuniq += 1;
                        p
                    };
                    field_slot[fi] = pos as u8;
                }
            }
            let mut pfx = String::with_capacity(ok.len() + 4);
            pfx.push(if fi == 0 { '{' } else { ',' });
            put_str(&mut pfx, ok);
            pfx.push(':');
            prefixes.push(pfx);
        }
        Some(Self { uniq_keys, nuniq, key_mask, field_slot, prefixes })
    }
}

struct StrInterpPlan<'a> {
    uniq_keys: [&'a [u8]; 16],
    nuniq: usize,
    key_mask: u64,
    part_slot: [u8; 32],
}

impl<'a> StrInterpPlan<'a> {
    fn build(iparts: &[FastInterpPart<'a>]) -> Option<Self> {
        if iparts.len() > 32 {
            return None;
        }
        let mut uniq_keys: [&'a [u8]; 16] = [b""; 16];
        let mut nuniq = 0usize;
        let mut key_mask = 0u64;
        let mut part_slot: [u8; 32] = [0; 32];
        for (pi, part) in iparts.iter().enumerate() {
            if let FastInterpPart::Field(fk) = part {
                let kb = fk.as_bytes();
                let pos = if let Some(p) = uniq_keys[..nuniq].iter().position(|&k| k == kb) {
                    p
                } else {
                    if nuniq >= 16 {
                        return None;
                    }
                    let p = nuniq;
                    uniq_keys[p] = kb;
                    key_mask |= fast_key_bit(kb);
                    nuniq += 1;
                    p
                };
                part_slot[pi] = pos as u8;
            }
        }
        Some(Self { uniq_keys, nuniq, key_mask, part_slot })
    }
}

enum PredKeyRes {
    Skipped,
    MatchedStr,
    MatchedVal(J),
    Fallback,
}

enum ToEntriesPart<'a> {
    Lit(&'a str),
    Key,
    Val,
}

enum PatchOutcome {
    Done,
    Skipped,
    RuntimeErr(String),
    Fallback,
}

#[inline(always)]
fn cmp_len_op(c: u8, lhs: f64, rhs: f64) -> bool {
    match c {
        0 => lhs < rhs,
        1 => lhs <= rhs,
        2 => lhs > rhs,
        3 => lhs >= rhs,
        4 => lhs == rhs,
        _ => lhs != rhs,
    }
}

#[inline(always)]
fn fast_atom_missing_ok(op: &FastAtomOp<'_>) -> Option<bool> {
    match op {
        FastAtomOp::Eq(FastEqVal::Null, neg) => Some(!*neg),
        FastAtomOp::Eq(_, neg) => Some(*neg),
        FastAtomOp::NumCmp(c, _) => Some(*c <= 1),
        FastAtomOp::Truthy(neg) => Some(*neg),
        FastAtomOp::StrPred(..) => None,
        FastAtomOp::LenCmp(c, rhs) => Some(cmp_len_op(*c, 0.0, *rhs)),
    }
}

#[inline(always)]
fn skip_ws_slice(raw: &[u8], i: &mut usize) {
    while *i < raw.len() && matches!(raw[*i], b' ' | b'\t' | b'\n' | b'\r') {
        *i += 1;
    }
}

fn skip_json_val_slice(raw: &[u8], i: &mut usize, depth: usize) -> bool {
    if depth >= MAX_PARSE_DEPTH {
        return false;
    }
    let Some(&c) = raw.get(*i) else { return false };
    match c {
        b'"' => {
            let mut k = *i + 1;
            while k < raw.len() {
                let b = raw[k];
                if b == b'"' {
                    *i = k + 1;
                    return true;
                }
                if b == b'\\' {
                    k += 2;
                    continue;
                }
                k += 1;
            }
            false
        }
        b'[' => {
            *i += 1;
            skip_ws_slice(raw, i);
            if raw.get(*i) == Some(&b']') {
                *i += 1;
                return true;
            }
            loop {
                if !skip_json_val_slice(raw, i, depth + 1) {
                    return false;
                }
                skip_ws_slice(raw, i);
                match raw.get(*i) {
                    Some(b',') => {
                        *i += 1;
                        skip_ws_slice(raw, i);
                    }
                    Some(b']') => {
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        b'{' => {
            *i += 1;
            skip_ws_slice(raw, i);
            if raw.get(*i) == Some(&b'}') {
                *i += 1;
                return true;
            }
            loop {
                if raw.get(*i) != Some(&b'"') || !skip_json_val_slice(raw, i, depth + 1) {
                    return false;
                }
                skip_ws_slice(raw, i);
                if raw.get(*i) != Some(&b':') {
                    return false;
                }
                *i += 1;
                skip_ws_slice(raw, i);
                if !skip_json_val_slice(raw, i, depth + 1) {
                    return false;
                }
                skip_ws_slice(raw, i);
                match raw.get(*i) {
                    Some(b',') => {
                        *i += 1;
                        skip_ws_slice(raw, i);
                    }
                    Some(b'}') => {
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        b't' if raw[*i..].starts_with(b"true") => {
            *i += 4;
            true
        }
        b'f' if raw[*i..].starts_with(b"false") => {
            *i += 5;
            true
        }
        b'n' if raw[*i..].starts_with(b"null") => {
            *i += 4;
            true
        }
        b'-' | b'0'..=b'9' => {
            let mut k = *i;
            while k < raw.len()
                && matches!(raw[k], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
            {
                k += 1;
            }
            *i = k;
            true
        }
        _ => false,
    }
}

#[inline]
fn parse_raw_scalar(raw: &[u8]) -> Option<J> {
    let &first = raw.first()?;
    match first {
        b'"' if raw.len() >= 2 && raw[raw.len() - 1] == b'"' => {
            let inner = &raw[1..raw.len() - 1];
            if memchr::memchr(b'\\', inner).is_some() {
                return None;
            }
            std::str::from_utf8(inner).ok().map(|s| J::Str(Rc::from(s)))
        }
        b't' if raw == b"true" => Some(J::Bool(true)),
        b'f' if raw == b"false" => Some(J::Bool(false)),
        b'n' if raw == b"null" => Some(J::Null),
        b'-' | b'0'..=b'9' => {
            let mut pos = 0usize;
            let neg = first == b'-';
            if neg {
                pos += 1;
            }
            let d0 = pos;
            let mut acc = 0u64;
            while pos < raw.len() && raw[pos].is_ascii_digit() {
                if pos - d0 < 15 {
                    acc = acc * 10 + (raw[pos] - b'0') as u64;
                }
                pos += 1;
            }
            if pos == raw.len()
                && pos > d0
                && pos - d0 <= 15
                && !(pos - d0 > 1 && raw[d0] == b'0')
                && !(neg && acc == 0)
            {
                Some(J::num(if neg { -(acc as f64) } else { acc as f64 }))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[inline]
fn raw_slice_len(raw: &[u8]) -> Option<usize> {
    let &first = raw.first()?;
    match first {
        b'n' if raw == b"null" => Some(0),
        b'"' if raw.len() >= 2 && raw[raw.len() - 1] == b'"' => {
            let inner = &raw[1..raw.len() - 1];
            if inner.iter().all(|&b| b >= 0x20 && b < 0x7f && b != b'\\') {
                Some(inner.len())
            } else {
                None
            }
        }
        b'[' => {
            let mut i = 1usize;
            skip_ws_slice(raw, &mut i);
            if raw.get(i) == Some(&b']') {
                return Some(0);
            }
            let mut cnt = 0usize;
            loop {
                if !skip_json_val_slice(raw, &mut i, 2) {
                    return None;
                }
                cnt += 1;
                skip_ws_slice(raw, &mut i);
                match raw.get(i) {
                    Some(b',') => {
                        i += 1;
                        skip_ws_slice(raw, &mut i);
                    }
                    Some(b']') => return Some(cnt),
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

#[inline]
fn raw_slice_arr_idx(raw: &[u8], idx: i64) -> Option<Option<(usize, usize)>> {
    let &first = raw.first()?;
    if first == b'n' && raw == b"null" {
        return Some(None);
    }
    if first != b'[' {
        return None;
    }
    let mut i = 1usize;
    skip_ws_slice(raw, &mut i);
    if raw.get(i) == Some(&b']') {
        return Some(None);
    }
    if idx >= 0 {
        let target = idx as usize;
        let mut cur = 0usize;
        loop {
            let es = i;
            if !skip_json_val_slice(raw, &mut i, 2) {
                return None;
            }
            let ee = i;
            if cur == target {
                return Some(Some((es, ee)));
            }
            cur += 1;
            skip_ws_slice(raw, &mut i);
            match raw.get(i) {
                Some(b',') => {
                    i += 1;
                    skip_ws_slice(raw, &mut i);
                }
                Some(b']') => return Some(None),
                _ => return None,
            }
        }
    } else {
        let mut spans = [(0usize, 0usize); 64];
        let mut n = 0usize;
        loop {
            if n >= 64 {
                return None;
            }
            let es = i;
            if !skip_json_val_slice(raw, &mut i, 2) {
                return None;
            }
            let ee = i;
            spans[n] = (es, ee);
            n += 1;
            skip_ws_slice(raw, &mut i);
            match raw.get(i) {
                Some(b',') => {
                    i += 1;
                    skip_ws_slice(raw, &mut i);
                }
                Some(b']') => break,
                _ => return None,
            }
        }
        let pos = (n as i64) + idx;
        if pos >= 0 && (pos as usize) < n {
            Some(Some(spans[pos as usize]))
        } else {
            Some(None)
        }
    }
}

#[inline]
fn is_fast_tonumber_canonical(pb: &[u8]) -> bool {
    if pb.is_empty() {
        return false;
    }
    let mut i = 0usize;
    if pb[0] == b'-' {
        i = 1;
        if i >= pb.len() {
            return false;
        }
    }
    let d0 = i;
    while i < pb.len() && pb[i].is_ascii_digit() {
        i += 1;
    }
    let ndig = i - d0;
    if ndig == 0 || (ndig > 1 && pb[d0] == b'0') {
        return false;
    }
    if i == pb.len() {
        return ndig <= 15;
    }
    if pb[i] != b'.' {
        return false;
    }
    i += 1;
    let f0 = i;
    while i < pb.len() && pb[i].is_ascii_digit() {
        i += 1;
    }
    let fdig = i - f0;
    if i != pb.len() || fdig == 0 || ndig + fdig > 14 {
        return false;
    }
    if pb[i - 1] == b'0' {
        ndig > 1 || pb[d0] != b'0' || fdig <= 5
    } else if ndig == 1 && pb[d0] == b'0' {
        let mut lz = 0usize;
        while lz < fdig && pb[f0 + lz] == b'0' {
            lz += 1;
        }
        lz <= 3
    } else {
        true
    }
}

#[inline]
fn can_fast_arr_map(cur: &J, mop: MapScalarOp) -> bool {
    let J::Arr(a) = cur else {
        return false;
    };
    match mop {
        MapScalarOp::AsciiUpcase | MapScalarOp::AsciiDowncase => {
            a.iter().all(|x| matches!(x, J::Str(_)))
        }
        MapScalarOp::ToString => true,
        MapScalarOp::ToNumber => a.iter().all(|x| match x {
            J::Num(..) => true,
            J::Str(s) => is_fast_tonumber_canonical(s.as_bytes()),
            _ => false,
        }),
        MapScalarOp::Length => a.iter().all(|x| !matches!(x, J::Bool(_))),
    }
}

#[inline]
fn apply_arr_map_in_place(cur: &mut J, mop: MapScalarOp) -> bool {
    if !can_fast_arr_map(cur, mop) {
        return false;
    }
    let J::Arr(rc) = cur else {
        return false;
    };
    let arr = Rc::make_mut(rc);
    match mop {
        MapScalarOp::AsciiUpcase => {
            for item in arr.iter_mut() {
                let next = match &*item {
                    J::Str(s) if s.as_bytes().iter().any(|b| b.is_ascii_lowercase()) => {
                        Some(J::Str(s.to_ascii_uppercase().into()))
                    }
                    _ => None,
                };
                if let Some(nv) = next {
                    *item = nv;
                }
            }
        }
        MapScalarOp::AsciiDowncase => {
            for item in arr.iter_mut() {
                let next = match &*item {
                    J::Str(s) if s.as_bytes().iter().any(|b| b.is_ascii_uppercase()) => {
                        Some(J::Str(s.to_ascii_lowercase().into()))
                    }
                    _ => None,
                };
                if let Some(nv) = next {
                    *item = nv;
                }
            }
        }
        MapScalarOp::ToString => {
            let mut buf = String::new();
            for item in arr.iter_mut() {
                if !matches!(item, J::Str(_)) {
                    buf.clear();
                    dump(&mut buf, item, None, 0, false);
                    let nv = J::Str(buf.as_str().into());
                    *item = nv;
                }
            }
        }
        MapScalarOp::ToNumber => {
            for item in arr.iter_mut() {
                let next = match &*item {
                    J::Str(s) => {
                        if let Ok(n) = s.parse::<f64>() {
                            let keep_lit = s.as_bytes().contains(&b'.') && s.as_bytes().last() == Some(&b'0');
                            Some(if keep_lit {
                                J::Num(n, Some(Rc::clone(s)))
                            } else {
                                J::num(n)
                            })
                        } else {
                            return false;
                        }
                    }
                    _ => None,
                };
                if let Some(nv) = next {
                    *item = nv;
                }
            }
        }
        MapScalarOp::Length => {
            for item in arr.iter_mut() {
                let lv = match length(item) {
                    Ok(lv) => lv,
                    Err(_) => return false,
                };
                *item = lv;
            }
        }
    }
    true
}

#[inline]
fn raw_slice_num_arith(raw: &[u8], op: &str, k: f64, lhs_is_lit: bool) -> Option<f64> {
    let &first = raw.first()?;
    if !(first.is_ascii_digit() || first == b'-') {
        return None;
    }
    let mut pos = 0usize;
    let neg = first == b'-';
    if neg {
        pos += 1;
    }
    let d0 = pos;
    let mut acc = 0u64;
    while pos < raw.len() && raw[pos].is_ascii_digit() {
        if pos - d0 < 15 {
            acc = acc * 10 + (raw[pos] - b'0') as u64;
        }
        pos += 1;
    }
    let vn = if pos == raw.len() && pos > d0 && pos - d0 <= 15 && !(pos - d0 > 1 && raw[d0] == b'0') {
        if neg { -(acc as f64) } else { acc as f64 }
    } else {
        let f = std::str::from_utf8(raw).ok()?.parse::<f64>().ok()?;
        if !f.is_finite() {
            return None;
        }
        f
    };
    let (a, b) = if lhs_is_lit { (k, vn) } else { (vn, k) };
    let res = match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => {
            if b == 0.0 {
                return None;
            }
            a / b
        }
        _ => return None,
    };
    if res.is_finite() { Some(res) } else { None }
}

#[inline]
fn push_f64_json(out: &mut String, x: f64) {
    if x.is_finite() && x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        if x == 0.0 {
            out.push_str(if x.is_sign_negative() { "-0" } else { "0" });
        } else {
            push_i64_fast(out, x as i64);
        }
    } else {
        out.push_str(&fmt_num(x));
    }
}

#[inline(always)]
fn push_i64_raw(out: &mut String, n: i64) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 24];
    let neg = n < 0;
    let mut u = n.unsigned_abs();
    let mut pos = buf.len();
    while u > 0 {
        pos -= 1;
        buf[pos] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[pos..]) });
}

fn try_simple_num_binop(f: &F) -> Option<(&'static str, f64, bool)> {
    let F::Bin(op @ ("+" | "-" | "*" | "/"), a, b) = f else {
        return None;
    };
    if matches!(**a, F::Identity) {
        if let F::Lit(J::Num(rhs, _)) = **b {
            if rhs.is_finite() {
                return Some((op, rhs, false));
            }
        }
    } else if matches!(**b, F::Identity) {
        if let F::Lit(J::Num(lhs, _)) = **a {
            if lhs.is_finite() {
                return Some((op, lhs, true));
            }
        }
    }
    None
}

impl<'a> Parser<'a> {
    fn new(s: &'a [u8]) -> Self {
        Self {
            s,
            i: 0,
            valid_utf8: std::str::from_utf8(s).is_ok(),
            keys: crate::shell::HashMap::default(),
            key_cache: Box::new(std::array::from_fn(|_| None)),
            val_cache: Box::new(std::array::from_fn(|_| None)),
            free_objs: Vec::new(),
        }
    }
    #[inline]
    fn alloc_obj(&mut self) -> Rc<JObj> {
        self.free_objs.pop().unwrap_or_else(|| Rc::new(JObj::default()))
    }
    #[inline]
    fn recycle_obj(&mut self, mut rc: Rc<JObj>) {
        if self.free_objs.len() < 16 {
            if let Some(jo) = Rc::get_mut(&mut rc) {
                jo.clear();
                self.free_objs.push(rc);
            }
        }
    }
    #[inline(always)]
    fn ws(&mut self) {
        let s = self.s;
        let mut i = self.i;
        if i < s.len() && s[i] > b' ' {
            return;
        }
        while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        self.i = i;
    }
    fn line(&self) -> usize {
        1 + self.s[..self.i.min(self.s.len())].iter().filter(|&&b| b == b'\n').count()
    }
    fn err<T>(&self, msg: &str) -> Result<T, String> {
        Err(msg.to_string())
    }
    fn value(&mut self, depth: usize) -> Result<J, String> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err("Unfinished JSON term at EOF") };
        // like jq 1.7 (MAX_PARSING_DEPTH 256 on its parser stack, where an array takes 1 slot and
        // an object 2: itself and the key being filled): a `[` / `{` opened with 256 slots in
        // use is refused. Keeps the recursive parser well inside a 1 MiB Windows main stack.
        if depth >= MAX_PARSE_DEPTH && (c == b'[' || c == b'{') {
            self.i += 1;
            return self.err("Exceeds depth limit for parsing");
        }
        match c {
            b'{' => {
                self.i += 1;
                self.ws();
                if self.s.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(J::Obj(self.alloc_obj()));
                }
                let mut rc = self.alloc_obj();
                let v = Rc::get_mut(&mut rc).unwrap();
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return self.err("Object keys must be strings");
                    }
                    let k = self.key()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    // jq's parser stack holds the object and then its pending key: 2 slots
                    let val = self.value(depth + 2)?;
                    // a repeated key keeps its first position and takes the last value (like jq)
                    v.insert(k, val);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(J::Obj(rc));
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = vec![];
                self.ws();
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(J::Arr(Rc::new(v)));
                }
                loop {
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(J::Arr(Rc::new(v)));
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            b'"' => Ok(J::Str(self.string()?)),
            b't' if self.s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(J::Bool(true))
            }
            b'f' if self.s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) => {
                self.i += 5;
                Ok(J::Bool(false))
            }
            b'n' if self.s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(J::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err("Invalid literal"),
        }
    }
    fn is_token_end(&self, pos: usize) -> bool {
        match self.s.get(pos) {
            None => true,
            Some(&b) => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b':' | b'"' | b'[' | b'{'),
        }
    }
    fn number(&mut self) -> Result<J, String> {
        let st = self.i;
        let s = self.s;
        let mut i = self.i;
        let neg = s.get(i) == Some(&b'-');
        if neg {
            i += 1;
        }
        let d0 = i;
        let mut acc: i64 = 0;
        while i < s.len() {
            let d = s[i].wrapping_sub(b'0');
            if d > 9 {
                break;
            }
            if i - d0 < 15 {
                acc = acc * 10 + d as i64;
            }
            i += 1;
        }
        if i == d0 {
            return self.err("Invalid numeric literal");
        }
        let next = s.get(i).copied();
        if next != Some(b'.') && !matches!(next, Some(b'e' | b'E')) {
            if !self.is_token_end(i) {
                return self.err("Invalid numeric literal");
            }
            let ndig = i - d0;
            // Short canonical JSON integer (|n| < 10^15 < 2^53, no leading zero):
            // exact in f64, prints and compares identically with `lit = None` (zero heap alloc).
            if ndig <= 15 && (ndig == 1 || s[d0] != b'0') {
                self.i = i;
                let v = if neg { -(acc as f64) } else { acc as f64 };
                return Ok(J::Num(v, None));
            }
            self.i = i;
            let text = std::str::from_utf8(&s[st..i]).unwrap();
            let v: f64 = text.parse().unwrap_or(f64::NAN);
            return Ok(J::Num(v, Some(canonical_literal(text).into())));
        }
        if next == Some(b'.') {
            i += 1;
            let f0 = i;
            let mut f_acc = acc;
            let mut sig = i - 1 - d0;
            while i < s.len() {
                let d = s[i].wrapping_sub(b'0');
                if d > 9 {
                    break;
                }
                if sig < 16 {
                    f_acc = f_acc * 10 + d as i64;
                    sig += 1;
                }
                i += 1;
            }
            let fdig = i - f0;
            if fdig == 0 {
                return self.err("Invalid numeric literal");
            }
            let ndig = f0 - 1 - d0;
            if !matches!(s.get(i), Some(b'e' | b'E'))
                && self.is_token_end(i)
                && sig <= 15
                && fdig <= 15
                && (ndig == 1 || s[d0] != b'0')
                && s[i - 1] != b'0'
            {
                const POW10: [f64; 16] = [
                    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7,
                    1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
                ];
                self.i = i;
                let v = (f_acc as f64) / POW10[fdig];
                return Ok(J::Num(if neg { -v } else { v }, None));
            }
        }
        if matches!(s.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(s.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            let e0 = i;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if i == e0 {
                return self.err("Invalid numeric literal");
            }
        }
        if !self.is_token_end(i) {
            return self.err("Invalid numeric literal");
        }
        self.i = i;
        let text = std::str::from_utf8(&s[st..i]).unwrap();
        let v: f64 = text.parse().unwrap_or(f64::NAN);
        Ok(J::Num(v, Some(canonical_literal(text).into())))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.i..self.i + 4).ok_or("Invalid escape")?;
        let t = std::str::from_utf8(h).map_err(|_| "Invalid escape")?;
        let v = u32::from_str_radix(t, 16).map_err(|_| "Invalid escape")?;
        self.i += 4;
        Ok(v)
    }
    /// Validate and skip a JSON string starting at `self.s[self.i] == b'"'` with zero allocations.
    #[inline]
    fn skip_string(&mut self) -> Result<(), String> {
        let s = self.s;
        let mut j = self.i + 1;
        while j < s.len() {
            let b = s[j];
            if b == b'"' {
                self.i = j + 1;
                return Ok(());
            }
            if b == b'\\' {
                let _ = self.string()?;
                return Ok(());
            }
            if b < 0x20 {
                return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
            }
            j += 1;
        }
        self.err("Unfinished string at EOF")
    }
    /// Validate and skip a JSON number with zero allocations.
    #[inline]
    fn skip_number(&mut self) -> Result<(), String> {
        let s = self.s;
        let mut i = self.i;
        if s.get(i) == Some(&b'-') {
            i += 1;
        }
        let d0 = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        if i == d0 {
            return self.err("Invalid numeric literal");
        }
        if s.get(i) == Some(&b'.') {
            i += 1;
            let f0 = i;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if i == f0 {
                return self.err("Invalid numeric literal");
            }
        }
        if matches!(s.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(s.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            let e0 = i;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if i == e0 {
                return self.err("Invalid numeric literal");
            }
        }
        if !self.is_token_end(i) {
            return self.err("Invalid numeric literal");
        }
        self.i = i;
        Ok(())
    }
    /// Validate and skip any JSON value at `depth` with zero heap allocations.
    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err("Unfinished JSON term at EOF") };
        if depth >= MAX_PARSE_DEPTH && (c == b'[' || c == b'{') {
            self.i += 1;
            return self.err("Exceeds depth limit for parsing");
        }
        match c {
            b'"' => self.skip_string(),
            b'-' | b'0'..=b'9' => self.skip_number(),
            b't' if self.s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(())
            }
            b'f' if self.s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) => {
                self.i += 5;
                Ok(())
            }
            b'n' if self.s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(())
            }
            b'{' => {
                self.i += 1;
                self.ws();
                if self.s.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(());
                }
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return self.err("Object keys must be strings");
                    }
                    self.skip_string()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    self.skip_value(depth + 2)?;
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(());
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                self.ws();
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(());
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            _ => self.err("Invalid literal"),
        }
    }
    /// Streaming zero-alloc single-field extraction for top-level `{...}` JSON objects
    /// (used by `FastProg::Field` in non-slurp NDJSON mode): skips all non-matching keys/values
    /// while preserving exact JSON syntax validation, depth limits, and duplicate-key last-wins.
    fn extract_top_field(&mut self, target: &str) -> Result<J, String> {
        let tb = target.as_bytes();
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(J::Null);
        }
        let mut found: Option<J> = None;
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            // Fast unescaped key comparison directly against input bytes
            let s = self.s;
            let start = self.i + 1;
            let mut j = start;
            let is_match = loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    self.i = j + 1;
                    break &s[start..j] == tb;
                }
                if b == b'\\' {
                    let ks = self.string()?;
                    break ks.as_bytes() == tb;
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            };
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if is_match {
                found = Some(self.value(2)?);
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(found.unwrap_or(J::Null));
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    /// Streaming zero-alloc single-field extractor that writes an unescaped JSON string value into
    /// `scratch` (returning `Ok(None)`) to avoid `Rc<str>` allocation per NDJSON record; returns
    /// `Ok(Some(val))` for non-string, escaped-string, or missing (`J::Null`) values.
    #[inline(never)]
    fn extract_top_field_str_or_val(&mut self, target: &str, scratch: &mut String) -> Result<Option<J>, String> {
        let tb = target.as_bytes();
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Some(J::Null));
        }
        let mut found_str = false;
        let mut found_val: Option<J> = None;
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let s = self.s;
            let start = self.i + 1;
            let mut j = start;
            let is_match = loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    self.i = j + 1;
                    break &s[start..j] == tb;
                }
                if b == b'\\' {
                    let ks = self.string()?;
                    break ks.as_bytes() == tb;
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            };
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if is_match {
                self.ws();
                if self.s.get(self.i) == Some(&b'"') {
                    let vs = self.i + 1;
                    let mut vj = vs;
                    let mut fast_end: Option<usize> = None;
                    while vj < s.len() {
                        let b = s[vj];
                        if b == b'"' {
                            fast_end = Some(vj);
                            break;
                        }
                        if b == b'\\' {
                            break;
                        }
                        if b < 0x20 {
                            return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                        }
                        vj += 1;
                    }
                    if let Some(ve) = fast_end {
                        match std::str::from_utf8(&s[vs..ve]) {
                            Ok(txt) => {
                                scratch.clear();
                                scratch.push_str(txt);
                                self.i = ve + 1;
                                found_str = true;
                                found_val = None;
                            }
                            Err(_) => return self.err("Invalid UTF-8 in string"),
                        }
                    } else {
                        found_val = Some(J::Str(self.string()?));
                        found_str = false;
                    }
                } else {
                    found_val = Some(self.value(2)?);
                    found_str = false;
                }
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return if found_str { Ok(None) } else { Ok(Some(found_val.unwrap_or(J::Null))) };
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    /// Streaming zero-alloc nested field extraction for `.a.b` / `.a.b.c` on top-level `{...}`
    /// JSON objects: skips all non-matching keys at every level with exact syntax validation and
    /// duplicate-key last-wins semantics. Writes unescaped leaf strings into `scratch` (returning
    /// `Ok(NestedOut::Scratch)`) to avoid per-record `Rc<str>` allocation.
    #[inline(never)]
    fn extract_nested_field_raw(
        &mut self,
        path: &[&str],
        opt: bool,
        depth: usize,
        scratch: &mut String,
    ) -> Result<NestedOut, String> {
        if depth > MAX_PARSE_DEPTH {
            return self.err("Exceeds depth limit for parsing");
        }
        if path.len() == 1 {
            return match self.extract_top_field_str_or_val(path[0], scratch)? {
                None => Ok(NestedOut::Scratch),
                Some(v) => Ok(NestedOut::Val(v)),
            };
        }
        let tb = path[0].as_bytes();
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(NestedOut::Val(J::Null));
        }
        let mut found: Option<NestedOut> = None;
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let s = self.s;
            let start = self.i + 1;
            let mut j = start;
            let is_match = loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    self.i = j + 1;
                    break &s[start..j] == tb;
                }
                if b == b'\\' {
                    let ks = self.string()?;
                    break ks.as_bytes() == tb;
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            };
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if is_match {
                self.ws();
                match self.s.get(self.i) {
                    Some(b'{') => {
                        found = Some(self.extract_nested_field_raw(&path[1..], opt, depth + 1, scratch)?);
                    }
                    Some(b'n') => {
                        self.skip_value(depth + 1)?;
                        found = Some(NestedOut::Val(J::Null));
                    }
                    _ => {
                        let mut cur = self.value(depth + 1)?;
                        let mut res = NestedOut::Val(J::Null);
                        let mut failed = false;
                        for &seg in &path[1..] {
                            match index(&cur, &J::Str(Rc::from(seg))) {
                                Ok(nv) => cur = nv,
                                Err(e) => {
                                    res = if opt { NestedOut::Suppress } else { NestedOut::RuntimeErr(e) };
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if !failed {
                            res = NestedOut::Val(cur);
                        }
                        found = Some(res);
                    }
                }
            } else {
                self.skip_value(depth + 1)?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(found.unwrap_or(NestedOut::Val(J::Null)));
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    /// Skip a JSON value while computing jq's `length` directly without allocating array elements
    /// or object entries.
    #[inline(never)]
    fn skip_value_and_len(
        &mut self,
        depth: usize,
        key_spans: &mut Vec<(usize, usize)>,
    ) -> Result<Result<J, String>, String> {
        if depth > MAX_PARSE_DEPTH {
            return self.err("Exceeds depth limit for parsing");
        }
        self.ws();
        match self.s.get(self.i) {
            Some(b'[') => {
                self.i += 1;
                self.ws();
                let mut cnt = 0usize;
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                } else {
                    loop {
                        self.skip_value(depth + 1)?;
                        cnt += 1;
                        self.ws();
                        match self.s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            None => return self.err("Unfinished JSON term at EOF"),
                            _ => return self.err("Expected separator between values"),
                        }
                    }
                }
                Ok(Ok(J::num(cnt as f64)))
            }
            Some(b'{') => {
                let Some(n) = self.extract_top_keys_compact(false, true, None, key_spans)? else {
                    unreachable!();
                };
                Ok(Ok(n))
            }
            Some(b'"') => {
                let s = self.s;
                let vs = self.i + 1;
                let mut j = vs;
                let mut all_ascii = true;
                let mut fast_end: Option<usize> = None;
                while j < s.len() {
                    let b = s[j];
                    if b == b'"' {
                        fast_end = Some(j);
                        break;
                    }
                    if b == b'\\' {
                        break;
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    if b >= 0x80 {
                        all_ascii = false;
                    }
                    j += 1;
                }
                if let Some(ve) = fast_end {
                    let n = if all_ascii {
                        ve - vs
                    } else {
                        match std::str::from_utf8(&s[vs..ve]) {
                            Ok(txt) => txt.chars().count(),
                            Err(_) => return self.err("Invalid UTF-8 in string"),
                        }
                    };
                    self.i = ve + 1;
                    Ok(Ok(J::num(n as f64)))
                } else {
                    let st = self.string()?;
                    Ok(Ok(J::num(st.chars().count() as f64)))
                }
            }
            Some(b'n') => {
                self.skip_value(depth)?;
                Ok(Ok(J::num(0.0)))
            }
            _ => {
                let v = self.value(depth)?;
                Ok(length(&v))
            }
        }
    }
    /// Streaming zero-alloc compact array projection (`[select(pred) |] [.a, (.tags | length), .score]`):
    /// skips unreferenced keys, evaluates optional `FastRawPred` inline, counts `FieldLen`-only
    /// arrays/objects/strings via `skip_value_and_len` with zero element allocations, and emits
    /// compact JSON directly into `out`.
    #[inline(never)]
    fn extract_arr_proj_compact(
        &mut self,
        keys: &[&[u8]],
        len_only: &[bool],
        items: &[ArrProjOp],
        lits: &[&J],
        pred: Option<&FastRawPred<'_>>,
        key_spans: &mut Vec<(usize, usize)>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        enum SlotVal {
            Empty,
            Raw(usize, usize),
            Val(J),
            LenErr(String),
        }
        let start_i = self.i;
        let mut key_mask = 0u64;
        for &k in keys {
            key_mask |= fast_key_bit(k);
        }
        let mut slots: [SlotVal; 16] = std::array::from_fn(|_| SlotVal::Empty);
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
        } else {
            loop {
                self.ws();
                if self.s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let s = self.s;
                let ks = self.i + 1;
                let mut j = ks;
                let mut escaped_key = false;
                let key_idx = loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        self.i = j + 1;
                        let kb = &s[ks..j];
                        if !rejected && (key_mask & fast_key_bit(kb)) != 0 {
                            break keys.iter().position(|&k| k == kb);
                        }
                        break None;
                    }
                    if b == b'\\' {
                        if pred.is_some() {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                        escaped_key = true;
                        let kst = self.string()?;
                        let kb = kst.as_bytes();
                        break keys.iter().position(|&k| k == kb);
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                };
                let atom_idx = if !escaped_key {
                    pred.and_then(|pr| pr.find_atom(&s[ks..j]))
                } else {
                    None
                };
                self.ws();
                if self.s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                if let Some(ai) = atom_idx {
                    if atom_states[ai].is_some() {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    let pr = pred.unwrap();
                    self.ws();
                    let vs = self.i;
                    match self.eval_fast_atom(&pr.atoms[ai])? {
                        Some((ok, is_canon)) => {
                            atom_states[ai] = Some(ok);
                            if !ok {
                                rejected = true;
                            } else if let Some(ki) = key_idx {
                                let ve = self.i;
                                if len_only[ki] {
                                    self.i = vs;
                                    match self.skip_value_and_len(2, key_spans)? {
                                        Ok(n) => slots[ki] = SlotVal::Val(n),
                                        Err(e) => slots[ki] = SlotVal::LenErr(e),
                                    }
                                } else {
                                    let slice = &self.s[vs..ve];
                                    let first = slice.first().copied();
                                    let safe_raw = is_canon
                                        && self.valid_utf8
                                        && match first {
                                            Some(b't' | b'f' | b'n' | b'"') => true,
                                            Some(b'0'..=b'9' | b'-') => {
                                                slice.len() <= 15
                                                    && !slice.contains(&b'.')
                                                    && !slice.contains(&b'e')
                                                    && !slice.contains(&b'E')
                                                    && slice != b"-0"
                                            }
                                            _ => false,
                                        };
                                    if safe_raw {
                                        slots[ki] = SlotVal::Raw(vs, ve);
                                    } else {
                                        self.i = vs;
                                        slots[ki] = SlotVal::Val(self.value(2)?);
                                    }
                                }
                            }
                        }
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    }
                } else if let Some(ki) = key_idx {
                    if len_only[ki] {
                        match self.skip_value_and_len(2, key_spans)? {
                            Ok(n) => slots[ki] = SlotVal::Val(n),
                            Err(e) => slots[ki] = SlotVal::LenErr(e),
                        }
                    } else {
                        self.ws();
                        let vs = self.i;
                        let first = self.s.get(vs).copied();
                        if self.valid_utf8 && matches!(first, Some(b'0'..=b'9' | b'-' | b't' | b'f' | b'n' | b'"')) {
                            let mut fast_raw = true;
                            if first == Some(b'"') {
                                let mut q = vs + 1;
                                while q < self.s.len() {
                                    let b = self.s[q];
                                    if b == b'"' { break; }
                                    if b == b'\\' || b == 0x7f || b < 0x20 { fast_raw = false; break; }
                                    q += 1;
                                }
                            }
                            if fast_raw {
                                self.skip_value(2)?;
                                let ve = self.i;
                                let slice = &self.s[vs..ve];
                                let safe_raw = if matches!(first, Some(b'0'..=b'9' | b'-')) {
                                    slice.len() <= 15
                                        && !slice.contains(&b'.')
                                        && !slice.contains(&b'e')
                                        && !slice.contains(&b'E')
                                        && slice != b"-0"
                                } else {
                                    true
                                };
                                if safe_raw {
                                    slots[ki] = SlotVal::Raw(vs, ve);
                                } else {
                                    self.i = vs;
                                    slots[ki] = SlotVal::Val(self.value(2)?);
                                }
                            } else {
                                slots[ki] = SlotVal::Val(self.value(2)?);
                            }
                        } else {
                            slots[ki] = SlotVal::Val(self.value(2)?);
                        }
                    }
                } else {
                    self.skip_value(2)?;
                }
                self.ws();
                match self.s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
            if let Some(pr) = pred {
                if rejected {
                    return Ok(PatchOutcome::Skipped);
                }
                let mut final_ok = true;
                for idx in 0..pr.atoms.len() {
                    match atom_states[idx] {
                        Some(b) => final_ok &= b,
                        None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                            Some(b) => final_ok &= b,
                            None => {
                                self.i = start_i;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                    }
                }
                if !final_ok {
                    return Ok(PatchOutcome::Skipped);
                }
            }
        }
        for op in items {
            if let ArrProjOp::FieldLen(ki) = *op {
                match &slots[ki] {
                    SlotVal::LenErr(msg) => return Ok(PatchOutcome::RuntimeErr(msg.clone())),
                    SlotVal::Val(v) if !len_only[ki] => {
                        if let Err(e) = length(v) {
                            return Ok(PatchOutcome::RuntimeErr(e));
                        }
                    }
                    SlotVal::Raw(a, b) => {
                        let b0 = self.s[*a];
                        if b0 == b't' || b0 == b'f' {
                            let lit = unsafe { std::str::from_utf8_unchecked(&self.s[*a..*b]) };
                            return Ok(PatchOutcome::RuntimeErr(format!("boolean ({}) has no length", lit)));
                        }
                    }
                    _ => {}
                }
            }
        }
        out.push('[');
        for (idx, op) in items.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            match *op {
                ArrProjOp::Lit(li) => dump(out, lits[li], None, 0, false),
                ArrProjOp::Field(ki) => match &slots[ki] {
                    SlotVal::Empty => out.push_str("null"),
                    SlotVal::Raw(a, b) => out.push_str(unsafe { std::str::from_utf8_unchecked(&self.s[*a..*b]) }),
                    SlotVal::Val(v) => dump(out, v, None, 0, false),
                    SlotVal::LenErr(_) => unreachable!(),
                },
                ArrProjOp::FieldLen(ki) => match &slots[ki] {
                    SlotVal::Empty => out.push('0'),
                    SlotVal::Val(v) if len_only[ki] => dump(out, v, None, 0, false),
                    SlotVal::Val(v) => {
                        let lv = length(v).unwrap();
                        dump(out, &lv, None, 0, false);
                    }
                    SlotVal::Raw(a, b) => {
                        let sl = &self.s[*a..*b];
                        match sl[0] {
                            b'n' => out.push('0'),
                            b'"' => {
                                let inner = unsafe { std::str::from_utf8_unchecked(&sl[1..sl.len() - 1]) };
                                let n = if inner.is_ascii() { inner.len() } else { inner.chars().count() };
                                push_i64_fast(out, n as i64);
                            }
                            _ => {
                                let txt = unsafe { std::str::from_utf8_unchecked(sl) };
                                if let Some(rest) = txt.strip_prefix('-') {
                                    out.push_str(rest);
                                } else {
                                    out.push_str(txt);
                                }
                            }
                        }
                    }
                    SlotVal::LenErr(_) => unreachable!(),
                },
            }
        }
        out.push(']');
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc raw JSON -> `@csv` / `@tsv` row emitter for `jq -r '[.f1, .f2, ...] | @csv/@tsv'`
    /// and `jq -r 'select(pred) | [.f1, .f2, ...] | @csv/@tsv'`.
    /// Falls back to full parse/eval if any selected field is an array/object (so errors match jq 1.7).
    #[inline(never)]
    fn extract_row_fmt_raw(
        &mut self,
        fields: &[&str],
        is_csv: bool,
        pred: Option<&FastRawPred<'_>>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        let start_i = self.i;
        let mut uniq_keys: [&[u8]; 16] = [b""; 16];
        let mut nuniq = 0usize;
        let mut key_mask = 0u64;
        let mut field_slot: [usize; 16] = [0; 16];
        for (fi, &fk) in fields.iter().enumerate() {
            let kb = fk.as_bytes();
            let pos = if let Some(p) = uniq_keys[..nuniq].iter().position(|&k| k == kb) {
                p
            } else {
                let p = nuniq;
                uniq_keys[p] = kb;
                key_mask |= fast_key_bit(kb);
                nuniq += 1;
                p
            };
            field_slot[fi] = pos;
        }
        enum RowSlot {
            Empty,
            RawNumOrBool(usize, usize),
            RawStr(usize, usize),
            Val(J),
        }
        let mut slots: [RowSlot; 16] = std::array::from_fn(|_| RowSlot::Empty);
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
        } else {
            loop {
                self.ws();
                if self.s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let s = self.s;
                let ks = self.i + 1;
                let mut j = ks;
                let mut escaped_key = false;
                let key_idx = loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        self.i = j + 1;
                        let kb = &s[ks..j];
                        if !rejected && (key_mask & fast_key_bit(kb)) != 0 {
                            break uniq_keys[..nuniq].iter().position(|&k| k == kb);
                        }
                        break None;
                    }
                    if b == b'\\' {
                        if pred.is_some() {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                        escaped_key = true;
                        let kst = self.string()?;
                        let kb = kst.as_bytes();
                        break uniq_keys[..nuniq].iter().position(|&k| k == kb);
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                };
                let atom_idx = if !escaped_key {
                    pred.and_then(|pr| pr.find_atom(&s[ks..j]))
                } else {
                    None
                };
                self.ws();
                if self.s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                if let Some(ai) = atom_idx {
                    if atom_states[ai].is_some() {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    let pr = pred.unwrap();
                    self.ws();
                    let vs = self.i;
                    let first = self.s.get(vs).copied();
                    match self.eval_fast_atom(&pr.atoms[ai])? {
                        Some((ok, is_canon)) => {
                            atom_states[ai] = Some(ok);
                            if !ok {
                                rejected = true;
                            } else if let Some(ki) = key_idx {
                                let ve = self.i;
                                match first {
                                    Some(b'[' | b'{') => {
                                        self.i = start_i;
                                        return Ok(PatchOutcome::Fallback);
                                    }
                                    Some(b'"') if self.valid_utf8 && is_canon => {
                                        slots[ki] = RowSlot::RawStr(vs + 1, ve - 1);
                                    }
                                    Some(b'n') => {
                                        slots[ki] = RowSlot::Empty;
                                    }
                                    Some(b't' | b'f') if self.valid_utf8 => {
                                        slots[ki] = RowSlot::RawNumOrBool(vs, ve);
                                    }
                                    Some(b'0'..=b'9' | b'-') if self.valid_utf8 && is_canon => {
                                        slots[ki] = RowSlot::RawNumOrBool(vs, ve);
                                    }
                                    _ => {
                                        self.i = vs;
                                        slots[ki] = RowSlot::Val(self.value(2)?);
                                    }
                                }
                            }
                        }
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    }
                } else if !rejected {
                    if let Some(ki) = key_idx {
                        self.ws();
                        let vs = self.i;
                        let first = self.s.get(vs).copied();
                        match first {
                            Some(b'[' | b'{') => {
                                self.i = start_i;
                                return Ok(PatchOutcome::Fallback);
                            }
                            Some(b'"') if self.valid_utf8 => {
                                let mut q = vs + 1;
                                let mut plain = true;
                                while q < self.s.len() {
                                    let b = self.s[q];
                                    if b == b'"' {
                                        break;
                                    }
                                    if b == b'\\' || b < 0x20 {
                                        plain = false;
                                        break;
                                    }
                                    q += 1;
                                }
                                if plain && q < self.s.len() {
                                    self.i = q + 1;
                                    slots[ki] = RowSlot::RawStr(vs + 1, q);
                                } else {
                                    slots[ki] = RowSlot::Val(self.value(2)?);
                                }
                            }
                            Some(b'0'..=b'9' | b'-' | b't' | b'f' | b'n') if self.valid_utf8 => {
                                self.skip_value(2)?;
                                let ve = self.i;
                                let sl = &self.s[vs..ve];
                                if first == Some(b'n') {
                                    slots[ki] = RowSlot::Empty;
                                } else if matches!(first, Some(b't' | b'f'))
                                    || (sl.len() <= 15
                                        && !sl.contains(&b'.')
                                        && !sl.contains(&b'e')
                                        && !sl.contains(&b'E')
                                        && sl != b"-0")
                                {
                                    slots[ki] = RowSlot::RawNumOrBool(vs, ve);
                                } else {
                                    self.i = vs;
                                    slots[ki] = RowSlot::Val(self.value(2)?);
                                }
                            }
                            _ => {
                                slots[ki] = RowSlot::Val(self.value(2)?);
                            }
                        }
                    } else {
                        self.skip_value(2)?;
                    }
                } else {
                    self.skip_value(2)?;
                }
                self.ws();
                match self.s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
            if let Some(pr) = pred {
                let mut final_ok = true;
                for idx in 0..pr.atoms.len() {
                    match atom_states[idx] {
                        Some(b) => final_ok &= b,
                        None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                            Some(b) => final_ok &= b,
                            None => {
                                self.i = start_i;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                    }
                }
                if !final_ok {
                    return Ok(PatchOutcome::Skipped);
                }
            }
        }
        let sep = if is_csv { ',' } else { '\t' };
        for idx in 0..fields.len() {
            if idx > 0 {
                out.push(sep);
            }
            match &slots[field_slot[idx]] {
                RowSlot::Empty => {}
                RowSlot::RawNumOrBool(a, b) => {
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&self.s[*a..*b]) });
                }
                RowSlot::RawStr(a, b) => {
                    let st = unsafe { std::str::from_utf8_unchecked(&self.s[*a..*b]) };
                    if is_csv {
                        out.push('"');
                        out.push_str(st);
                        out.push('"');
                    } else {
                        out.push_str(st);
                    }
                }
                RowSlot::Val(vr) => match vr {
                    J::Null => {}
                    J::Bool(_) | J::Num(..) => dump(out, vr, None, 0, false),
                    J::Str(st) if is_csv => {
                        out.push('"');
                        if memchr::memchr(b'"', st.as_bytes()).is_none() {
                            out.push_str(st);
                        } else {
                            for ch in st.chars() {
                                if ch == '"' { out.push_str("\"\""); } else { out.push(ch); }
                            }
                        }
                        out.push('"');
                    }
                    J::Str(st) => {
                        if !st.as_bytes().iter().any(|&b| matches!(b, b'\\' | b'\t' | b'\r' | b'\n')) {
                            out.push_str(st);
                        } else {
                            for ch in st.chars() {
                                match ch {
                                    '\\' => out.push_str("\\\\"),
                                    '\t' => out.push_str("\\t"),
                                    '\r' => out.push_str("\\r"),
                                    '\n' => out.push_str("\\n"),
                                    _ => out.push(ch),
                                }
                            }
                        }
                    }
                    J::Arr(_) | J::Obj(_) => unreachable!(),
                },
            }
        }
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc raw streaming array-field iterator for `.field[]` / `.field[]?`.
    /// Returns `Ok(Some(last_truthy))` when emitted directly into `out` (with per-item newlines
    /// unless `join`), or `Ok(None)` after rewinding and truncating `out` to fall back.
    #[inline(never)]
    fn extract_field_iter_raw(
        &mut self,
        target: &[u8],
        raw: bool,
        join: bool,
        compact_nosort: bool,
        out: &mut String,
    ) -> Result<Option<Option<bool>>, String> {
        if !self.valid_utf8 {
            return Ok(None);
        }
        let start_i = self.i;
        let out_mark = out.len();
        let s = self.s;
        let tlen = target.len();
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            self.i = start_i;
            return Ok(None);
        }
        let mut found = false;
        let mut last_truthy: Option<bool> = None;
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                out.truncate(out_mark);
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    out.truncate(out_mark);
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(None);
                }
                if b < 0x20 {
                    out.truncate(out_mark);
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                out.truncate(out_mark);
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if raw_key.len() == tlen && raw_key == target {
                if found {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(None);
                }
                self.ws();
                if s.get(self.i) != Some(&b'[') {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(None);
                }
                self.i += 1; // skip '['
                self.ws();
                if s.get(self.i) == Some(&b']') {
                    self.i += 1;
                } else {
                    loop {
                        self.ws();
                        let vs = self.i;
                        match s.get(vs).copied() {
                            Some(b'"') => {
                                let mut q = vs + 1;
                                let mut plain = true;
                                while q < s.len() {
                                    let b = s[q];
                                    if b == b'"' {
                                        break;
                                    }
                                    if b == b'\\' || b == 0x7f || b < 0x20 {
                                        plain = false;
                                        break;
                                    }
                                    q += 1;
                                }
                                if plain && q < s.len() {
                                    self.i = q + 1;
                                    let slice = if raw { &s[vs + 1..q] } else { &s[vs..q + 1] };
                                    out.push_str(unsafe { std::str::from_utf8_unchecked(slice) });
                                } else {
                                    let st = match self.string() {
                                        Ok(st) => st,
                                        Err(e) => {
                                            out.truncate(out_mark);
                                            return Err(e);
                                        }
                                    };
                                    if raw {
                                        out.push_str(&st);
                                    } else {
                                        put_str(out, &st);
                                    }
                                }
                                last_truthy = Some(true);
                            }
                            Some(first @ (b'0'..=b'9' | b'-' | b't' | b'f' | b'n')) => {
                                if let Err(e) = self.skip_value(3) {
                                    out.truncate(out_mark);
                                    return Err(e);
                                }
                                let ve = self.i;
                                let sl = &s[vs..ve];
                                if matches!(first, b't' | b'f' | b'n')
                                    || (sl.len() <= 15
                                        && !sl.contains(&b'.')
                                        && !sl.contains(&b'e')
                                        && !sl.contains(&b'E')
                                        && sl != b"-0")
                                {
                                    out.push_str(unsafe { std::str::from_utf8_unchecked(sl) });
                                    last_truthy = Some(first != b'f' && first != b'n');
                                } else {
                                    self.i = vs;
                                    let v = match self.value(3) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            out.truncate(out_mark);
                                            return Err(e);
                                        }
                                    };
                                    last_truthy = Some(v.truthy());
                                    dump(out, &v, None, 0, false);
                                }
                            }
                            Some(b'[' | b'{') if compact_nosort => {
                                let v = match self.value(3) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        out.truncate(out_mark);
                                        return Err(e);
                                    }
                                };
                                last_truthy = Some(true);
                                dump(out, &v, None, 0, false);
                            }
                            _ => {
                                out.truncate(out_mark);
                                self.i = start_i;
                                return Ok(None);
                            }
                        }
                        if !join {
                            out.push('\n');
                        }
                        self.ws();
                        match s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            None => {
                                out.truncate(out_mark);
                                return self.err("Unfinished JSON term at EOF");
                            }
                            _ => {
                                out.truncate(out_mark);
                                return self.err("Expected separator between values");
                            }
                        }
                    }
                }
                found = true;
            } else if let Err(e) = self.skip_value(2) {
                out.truncate(out_mark);
                return Err(e);
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => {
                    out.truncate(out_mark);
                    return self.err("Unfinished JSON term at EOF");
                }
                _ => {
                    out.truncate(out_mark);
                    return self.err("Expected separator between values");
                }
            }
        }
        if !found {
            out.truncate(out_mark);
            self.i = start_i;
            return Ok(None);
        }
        Ok(Some(last_truthy))
    }
    /// Zero-alloc raw streaming array-field join for `.field | join("sep")`.
    /// Writes directly into `out` when `raw`, or via `scratch` + `put_str` when `!raw`.
    /// Rewinds & truncates `out` to fall back on missing/duplicate/non-array/nested elements.
    #[inline(never)]
    fn extract_field_join_raw(
        &mut self,
        target: &[u8],
        sep: &str,
        raw: bool,
        scratch: &mut String,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        if !self.valid_utf8 {
            return Ok(PatchOutcome::Fallback);
        }
        let start_i = self.i;
        let out_mark = out.len();
        let s = self.s;
        let tlen = target.len();
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            self.i = start_i;
            return Ok(PatchOutcome::Fallback);
        }
        let mut found = false;
        if !raw {
            scratch.clear();
        }
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                out.truncate(out_mark);
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    out.truncate(out_mark);
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                if b < 0x20 {
                    out.truncate(out_mark);
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                out.truncate(out_mark);
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if raw_key.len() == tlen && raw_key == target {
                if found {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.ws();
                if s.get(self.i) != Some(&b'[') {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1; // skip '['
                self.ws();
                let dst: &mut String = if raw { out } else { scratch };
                if s.get(self.i) == Some(&b']') {
                    self.i += 1;
                } else {
                    let mut idx = 0usize;
                    loop {
                        self.ws();
                        if idx > 0 {
                            dst.push_str(sep);
                        }
                        let vs = self.i;
                        match s.get(vs).copied() {
                            Some(b'"') => {
                                let mut q = vs + 1;
                                let mut plain = true;
                                while q < s.len() {
                                    let b = s[q];
                                    if b == b'"' {
                                        break;
                                    }
                                    if b == b'\\' || b < 0x20 {
                                        plain = false;
                                        break;
                                    }
                                    q += 1;
                                }
                                if plain && q < s.len() {
                                    self.i = q + 1;
                                    dst.push_str(unsafe { std::str::from_utf8_unchecked(&s[vs + 1..q]) });
                                } else {
                                    let st = match self.string() {
                                        Ok(st) => st,
                                        Err(e) => {
                                            out.truncate(out_mark);
                                            return Err(e);
                                        }
                                    };
                                    dst.push_str(&st);
                                }
                            }
                            Some(b'n') => {
                                if let Err(e) = self.skip_value(3) {
                                    out.truncate(out_mark);
                                    return Err(e);
                                }
                                // null contributes "" in jq join()
                            }
                            Some(first @ (b'0'..=b'9' | b'-' | b't' | b'f')) => {
                                if let Err(e) = self.skip_value(3) {
                                    out.truncate(out_mark);
                                    return Err(e);
                                }
                                let ve = self.i;
                                let sl = &s[vs..ve];
                                if matches!(first, b't' | b'f')
                                    || (sl.len() <= 15
                                        && !sl.contains(&b'.')
                                        && !sl.contains(&b'e')
                                        && !sl.contains(&b'E')
                                        && sl != b"-0")
                                {
                                    dst.push_str(unsafe { std::str::from_utf8_unchecked(sl) });
                                } else {
                                    self.i = vs;
                                    let v = match self.value(3) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            out.truncate(out_mark);
                                            return Err(e);
                                        }
                                    };
                                    dump(dst, &v, None, 0, false);
                                }
                            }
                            _ => {
                                out.truncate(out_mark);
                                self.i = start_i;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                        idx += 1;
                        self.ws();
                        match s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            None => {
                                out.truncate(out_mark);
                                return self.err("Unfinished JSON term at EOF");
                            }
                            _ => {
                                out.truncate(out_mark);
                                return self.err("Expected separator between values");
                            }
                        }
                    }
                }
                found = true;
            } else if let Err(e) = self.skip_value(2) {
                out.truncate(out_mark);
                return Err(e);
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => {
                    out.truncate(out_mark);
                    return self.err("Unfinished JSON term at EOF");
                }
                _ => {
                    out.truncate(out_mark);
                    return self.err("Expected separator between values");
                }
            }
        }
        if !found {
            out.truncate(out_mark);
            self.i = start_i;
            return Ok(PatchOutcome::Fallback);
        }
        if !raw {
            put_str(out, scratch);
        }
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc compact JSON pass-through filter for `jq -c 'select(pred)'`.
    /// Rejected objects return `PatchOutcome::Skipped` with zero allocation (even if pretty-printed);
    /// matched canonical compact objects are memcpy'd straight from `&self.s[obj_start..self.i]`.
    #[inline(never)]
    fn extract_select_only_compact(
        &mut self,
        pred: &FastRawPred<'_>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        let obj_start = self.i;
        let s = self.s;
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        let mut can_copy_raw = true;
        let mut seen_mask = 0u64;
        let mut raw_keys: [(usize, usize); 16] = [(0, 0); 16];
        let mut nkeys = 0usize;
        self.i += 1; // skip '{'
        let p0 = self.i;
        self.ws();
        if self.i != p0 {
            can_copy_raw = false;
        }
        if s.get(self.i) == Some(&b'}') {
            if pred.has_str_pred() {
                self.i = obj_start;
                return Ok(PatchOutcome::Fallback);
            }
            self.i += 1;
            if !pred.missing_ok() {
                return Ok(PatchOutcome::Skipped);
            }
            out.push_str("{}");
            return Ok(PatchOutcome::Done);
        }
        loop {
            let p1 = self.i;
            self.ws();
            if self.i != p1 {
                can_copy_raw = false;
            }
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' || b == 0x7f {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            let atom_idx = pred.find_atom(raw_key);
            if let Some(ai) = atom_idx {
                if atom_states[ai].is_some() {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
            }
            if !rejected && can_copy_raw {
                let kb = fast_key_bit(raw_key);
                if (seen_mask & kb) != 0 {
                    for &(pks, pke) in &raw_keys[..nkeys] {
                        if pke - pks == raw_key.len() && &s[pks..pke] == raw_key {
                            can_copy_raw = false;
                            break;
                        }
                    }
                }
                seen_mask |= kb;
                if nkeys < 16 {
                    raw_keys[nkeys] = (ks, j);
                    nkeys += 1;
                } else {
                    can_copy_raw = false;
                }
            }
            let p2 = self.i;
            self.ws();
            if self.i != p2 {
                can_copy_raw = false;
            }
            if s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            let p3 = self.i;
            self.ws();
            if self.i != p3 {
                can_copy_raw = false;
            }
            if let Some(ai) = atom_idx {
                match self.eval_fast_atom(&pred.atoms[ai])? {
                    Some((ok, is_canon)) => {
                        atom_states[ai] = Some(ok);
                        if !ok {
                            rejected = true;
                        } else if !is_canon {
                            can_copy_raw = false;
                        }
                    }
                    None => {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
            } else if rejected || !can_copy_raw {
                self.skip_value(2)?;
            } else {
                let vs = self.i;
                if !self.skip_canonical_value(2)? {
                    can_copy_raw = false;
                    self.i = vs;
                    self.skip_value(2)?;
                }
            }
            let p4 = self.i;
            self.ws();
            if self.i != p4 {
                can_copy_raw = false;
            }
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
        if rejected {
            return Ok(PatchOutcome::Skipped);
        }
        let mut final_ok = true;
        for idx in 0..pred.atoms.len() {
            match atom_states[idx] {
                Some(b) => final_ok &= b,
                None => match fast_atom_missing_ok(&pred.atoms[idx].op) {
                    Some(b) => final_ok &= b,
                    None => {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                },
            }
        }
        if !final_ok {
            return Ok(PatchOutcome::Skipped);
        }
        if can_copy_raw {
            out.push_str(unsafe { std::str::from_utf8_unchecked(&s[obj_start..self.i]) });
            Ok(PatchOutcome::Done)
        } else {
            self.i = obj_start;
            Ok(PatchOutcome::Fallback)
        }
    }
    /// Single-pass raw object scanner evaluating `pred` and extracting top-level field `target`
    /// into `scratch` (for plain strings) or `J`. Used by filtered `SlurpFast` pipelines
    /// (`map(select(pred)) | sort_by(.k) | ...`, `max_by`, `group_by`).
    #[inline(never)]
    fn extract_top_field_str_or_val_with_pred(
        &mut self,
        target: &[u8],
        pred: &FastRawPred<'_>,
        scratch: &mut String,
    ) -> Result<PredKeyRes, String> {
        enum TgtSlot {
            Missing,
            RawStr(usize, usize),
            Val(J),
        }
        let start_i = self.i;
        let s = self.s;
        let tlen = target.len();
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        let mut tgt = TgtSlot::Missing;
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            if pred.has_str_pred() {
                self.i = start_i;
                return Ok(PredKeyRes::Fallback);
            }
            self.i += 1;
            return Ok(if pred.missing_ok() {
                PredKeyRes::MatchedVal(J::Null)
            } else {
                PredKeyRes::Skipped
            });
        }
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    self.i = start_i;
                    return Ok(PredKeyRes::Fallback);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let atom_idx = pred.find_atom(raw_key);
            let is_tgt = !rejected && raw_key.len() == tlen && raw_key == target;
            if let Some(ai) = atom_idx {
                if atom_states[ai].is_some() {
                    self.i = start_i;
                    return Ok(PredKeyRes::Fallback);
                }
                let vs = self.i;
                match self.eval_fast_atom(&pred.atoms[ai])? {
                    Some((ok, is_canon)) => {
                        atom_states[ai] = Some(ok);
                        if !ok {
                            rejected = true;
                        } else if is_tgt {
                            let ve = self.i;
                            if self.valid_utf8 && s.get(vs) == Some(&b'"') && is_canon {
                                tgt = TgtSlot::RawStr(vs + 1, ve - 1);
                            } else {
                                self.i = vs;
                                tgt = TgtSlot::Val(self.value(2)?);
                            }
                        }
                    }
                    None => {
                        self.i = start_i;
                        return Ok(PredKeyRes::Fallback);
                    }
                }
            } else if is_tgt {
                let vs = self.i;
                if self.valid_utf8 && s.get(vs) == Some(&b'"') {
                    let mut q = vs + 1;
                    let mut plain = true;
                    while q < s.len() {
                        let b = s[q];
                        if b == b'"' {
                            break;
                        }
                        if b == b'\\' || b < 0x20 {
                            plain = false;
                            break;
                        }
                        q += 1;
                    }
                    if plain && q < s.len() {
                        self.i = q + 1;
                        tgt = TgtSlot::RawStr(vs + 1, q);
                    } else {
                        tgt = TgtSlot::Val(self.value(2)?);
                    }
                } else {
                    tgt = TgtSlot::Val(self.value(2)?);
                }
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
        if rejected {
            return Ok(PredKeyRes::Skipped);
        }
        let mut final_ok = true;
        for idx in 0..pred.atoms.len() {
            match atom_states[idx] {
                Some(b) => final_ok &= b,
                None => match fast_atom_missing_ok(&pred.atoms[idx].op) {
                    Some(b) => final_ok &= b,
                    None => {
                        self.i = start_i;
                        return Ok(PredKeyRes::Fallback);
                    }
                },
            }
        }
        if !final_ok {
            return Ok(PredKeyRes::Skipped);
        }
        match tgt {
            TgtSlot::Missing => Ok(PredKeyRes::MatchedVal(J::Null)),
            TgtSlot::RawStr(a, b) => {
                scratch.clear();
                scratch.push_str(unsafe { std::str::from_utf8_unchecked(&s[a..b]) });
                Ok(PredKeyRes::MatchedStr)
            }
            TgtSlot::Val(v) => Ok(PredKeyRes::MatchedVal(v)),
        }
    }
    /// Zero-alloc streaming emitter for `to_entries[] | "\(.key)=\(.value)"` on top-level objects.
    /// Returns `Ok(Some(last_truthy))` when emitted directly into `out`, or `Ok(None)` after
    /// rewinding & truncating `out` on escaped/duplicate keys or >64 keys.
    #[inline(never)]
    fn extract_to_entries_interp_raw(
        &mut self,
        parts: &[ToEntriesPart<'_>],
        raw: bool,
        join: bool,
        scratch: &mut String,
        out: &mut String,
    ) -> Result<Option<Option<bool>>, String> {
        if !self.valid_utf8 {
            return Ok(None);
        }
        let start_i = self.i;
        let out_mark = out.len();
        let s = self.s;
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Some(None));
        }
        let mut seen_mask = 0u64;
        let mut raw_keys: [(usize, usize); 64] = [(0, 0); 64];
        let mut nkeys = 0usize;
        let mut val_buf = String::new();
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                out.truncate(out_mark);
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    out.truncate(out_mark);
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(None);
                }
                if b < 0x20 {
                    out.truncate(out_mark);
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            let kb = fast_key_bit(raw_key);
            if (seen_mask & kb) != 0 {
                for &(pks, pke) in &raw_keys[..nkeys] {
                    if pke - pks == raw_key.len() && &s[pks..pke] == raw_key {
                        out.truncate(out_mark);
                        self.i = start_i;
                        return Ok(None);
                    }
                }
            }
            if nkeys >= 64 {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(None);
            }
            seen_mask |= kb;
            raw_keys[nkeys] = (ks, j);
            nkeys += 1;
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                out.truncate(out_mark);
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let vs = self.i;
            let val_slice: Option<&str> = match s.get(vs).copied() {
                Some(b'"') => {
                    let mut q = vs + 1;
                    let mut plain = true;
                    while q < s.len() {
                        let b = s[q];
                        if b == b'"' {
                            break;
                        }
                        if b == b'\\' || b < 0x20 {
                            plain = false;
                            break;
                        }
                        q += 1;
                    }
                    if plain && q < s.len() {
                        self.i = q + 1;
                        Some(unsafe { std::str::from_utf8_unchecked(&s[vs + 1..q]) })
                    } else {
                        val_buf.clear();
                        match self.string() {
                            Ok(st) => {
                                val_buf.push_str(&st);
                                None
                            }
                            Err(e) => {
                                out.truncate(out_mark);
                                return Err(e);
                            }
                        }
                    }
                }
                Some(first @ (b'0'..=b'9' | b'-' | b't' | b'f' | b'n')) => {
                    if let Err(e) = self.skip_value(2) {
                        out.truncate(out_mark);
                        return Err(e);
                    }
                    let ve = self.i;
                    let sl = &s[vs..ve];
                    if matches!(first, b't' | b'f' | b'n')
                        || (sl.len() <= 15
                            && !sl.contains(&b'.')
                            && !sl.contains(&b'e')
                            && !sl.contains(&b'E')
                            && sl != b"-0")
                    {
                        Some(unsafe { std::str::from_utf8_unchecked(sl) })
                    } else {
                        self.i = vs;
                        let v = match self.value(2) {
                            Ok(v) => v,
                            Err(e) => {
                                out.truncate(out_mark);
                                return Err(e);
                            }
                        };
                        val_buf.clear();
                        dump(&mut val_buf, &v, None, 0, false);
                        None
                    }
                }
                _ => {
                    let v = match self.value(2) {
                        Ok(v) => v,
                        Err(e) => {
                            out.truncate(out_mark);
                            return Err(e);
                        }
                    };
                    val_buf.clear();
                    dump(&mut val_buf, &v, None, 0, false);
                    None
                }
            };
            let key_str = unsafe { std::str::from_utf8_unchecked(raw_key) };
            let vstr = val_slice.unwrap_or(val_buf.as_str());
            if raw {
                for p in parts {
                    match p {
                        ToEntriesPart::Lit(t) => out.push_str(t),
                        ToEntriesPart::Key => out.push_str(key_str),
                        ToEntriesPart::Val => out.push_str(vstr),
                    }
                }
            } else {
                scratch.clear();
                for p in parts {
                    match p {
                        ToEntriesPart::Lit(t) => scratch.push_str(t),
                        ToEntriesPart::Key => scratch.push_str(key_str),
                        ToEntriesPart::Val => scratch.push_str(vstr),
                    }
                }
                put_str(out, scratch);
            }
            if !join {
                out.push('\n');
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => {
                    out.truncate(out_mark);
                    return self.err("Unfinished JSON term at EOF");
                }
                _ => {
                    out.truncate(out_mark);
                    return self.err("Expected separator between values");
                }
            }
        }
        Ok(Some(Some(true)))
    }
    /// Zero-alloc raw compact `to_entries` emitter for top-level `{...}` JSON objects.
    /// Streams `[{"key":...,"value":...},...]` directly from validated raw slices when all keys
    /// are distinct and all values are already compact JSON (scalars or compact scalar arrays);
    /// rewinds and returns `Fallback` on duplicate keys or non-compact nested values.
    #[inline(never)]
    fn extract_to_entries_compact(&mut self, out: &mut String) -> Result<PatchOutcome, String> {
        let start_i = self.i;
        let s = self.s;
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            out.push_str("[]");
            return Ok(PatchOutcome::Done);
        }
        let mut pairs: [(usize, usize, usize, usize); 32] = [(0, 0, 0, 0); 32];
        let mut npairs = 0usize;
        let is_plain_str = |s: &[u8], start: usize| -> Option<usize> {
            let mut q = start + 1;
            while q < s.len() {
                let b = s[q];
                if b == b'"' {
                    return Some(q + 1);
                }
                if b == b'\\' || b < 0x20 {
                    return None;
                }
                q += 1;
            }
            None
        };
        let is_compact_scalar = |p: &mut Parser<'_>| -> Result<Option<(usize, usize)>, String> {
            let vs = p.i;
            match p.s.get(vs).copied() {
                Some(b'"') => {
                    if let Some(ve) = is_plain_str(p.s, vs) {
                        p.i = ve;
                        Ok(Some((vs, ve)))
                    } else {
                        Ok(None)
                    }
                }
                Some(b't' | b'f' | b'n') => {
                    p.skip_value(2)?;
                    Ok(Some((vs, p.i)))
                }
                Some(b'0'..=b'9' | b'-') => {
                    p.skip_value(2)?;
                    let ve = p.i;
                    let sl = &p.s[vs..ve];
                    if sl.len() <= 15
                        && !sl.contains(&b'.')
                        && !sl.contains(&b'e')
                        && !sl.contains(&b'E')
                        && sl != b"-0"
                    {
                        Ok(Some((vs, ve)))
                    } else {
                        Ok(None)
                    }
                }
                _ => Ok(None),
            }
        };
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            if npairs >= 32 {
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            }
            let ks = self.i;
            let Some(ke) = is_plain_str(s, ks) else {
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            };
            self.i = ke;
            let kb = &s[ks..ke];
            for idx in 0..npairs {
                if &s[pairs[idx].0..pairs[idx].1] == kb {
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
            }
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let vs = self.i;
            let ve = if self.s.get(vs) == Some(&b'[') {
                self.i += 1;
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    self.i
                } else {
                    let mut ok_arr = true;
                    loop {
                        match is_compact_scalar(self)? {
                            Some(_) => {}
                            None => {
                                ok_arr = false;
                                break;
                            }
                        }
                        match self.s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            _ => {
                                ok_arr = false;
                                break;
                            }
                        }
                    }
                    if !ok_arr {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    self.i
                }
            } else {
                match is_compact_scalar(self)? {
                    Some((_, end)) => end,
                    None => {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
            };
            pairs[npairs] = (ks, ke, vs, ve);
            npairs += 1;
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
        out.push('[');
        for idx in 0..npairs {
            if idx > 0 {
                out.push(',');
            }
            let (ks, ke, vs, ve) = pairs[idx];
            out.push_str("{\"key\":");
            out.push_str(unsafe { std::str::from_utf8_unchecked(&s[ks..ke]) });
            out.push_str(",\"value\":");
            out.push_str(unsafe { std::str::from_utf8_unchecked(&s[vs..ve]) });
            out.push('}');
        }
        out.push(']');
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc raw-slice streaming emitter for compact `{k1: .f1, k2: .f2, ...}` projections
    /// (`FastProg::ObjProj(None, fields)` when `indent.is_none() && !sort_keys && valid_utf8`).
    /// Scans the top-level object once, capturing canonical slices for referenced fields and
    /// skipping all other values; rewinds and returns `Fallback` on escaped keys or non-canonical values.
    /// Evaluate a single `FastRawAtom` directly at `self.i` without allocating `J`.
    /// Returns `Ok(Some((matched, is_canon)))` on fast evaluation (advancing `self.i` past the
    /// value), `Ok(None)` if caller should rewind and fall back, or `Err(e)` on JSON syntax error.
    #[inline]
    fn eval_fast_atom(&mut self, atom: &FastRawAtom<'_>) -> Result<Option<(bool, bool)>, String> {
        let s = self.s;
        let Some(&c) = s.get(self.i) else { return Ok(None) };
        match (&atom.op, c) {
            (FastAtomOp::Eq(FastEqVal::Str(lit), neg), b'"') => {
                let st0 = self.i + 1;
                let mut k = st0;
                while k < s.len() {
                    let b = s[k];
                    if b == b'"' {
                        self.i = k + 1;
                        return Ok(Some(((&s[st0..k] == *lit) ^ *neg, true)));
                    }
                    if b == b'\\' || b == 0x7f || b < 0x20 {
                        return Ok(None);
                    }
                    k += 1;
                }
                self.err("Unfinished string at EOF")
            }
            (FastAtomOp::Eq(FastEqVal::Bool(eb), neg), b't')
                if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some(((*eb) ^ *neg, true)))
            }
            (FastAtomOp::Eq(FastEqVal::Bool(eb), neg), b'f')
                if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
            {
                self.i += 5;
                Ok(Some(((!*eb) ^ *neg, true)))
            }
            (FastAtomOp::Eq(FastEqVal::Null, neg), b'n')
                if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((!*neg, true)))
            }
            (FastAtomOp::Truthy(neg), b't')
                if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((!*neg, true)))
            }
            (FastAtomOp::Truthy(neg), b'f')
                if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
            {
                self.i += 5;
                Ok(Some((*neg, true)))
            }
            (FastAtomOp::Truthy(neg), b'n')
                if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((*neg, true)))
            }
            (FastAtomOp::NumCmp(_, rhs), b'-' | b'0'..=b'9')
            | (FastAtomOp::Eq(FastEqVal::Num(rhs), _), b'-' | b'0'..=b'9') => {
                let mut k = self.i;
                let is_neg = s[k] == b'-';
                if is_neg { k += 1; }
                let d0 = k;
                let mut acc = 0u64;
                while k < s.len() && s[k].is_ascii_digit() {
                    if k - d0 < 15 {
                        acc = acc * 10 + (s[k] - b'0') as u64;
                    }
                    k += 1;
                }
                let ndig = k - d0;
                if ndig > 0
                    && ndig <= 15
                    && !(ndig > 1 && s[d0] == b'0')
                    && !(is_neg && acc == 0)
                    && !matches!(s.get(k), Some(b'.' | b'e' | b'E'))
                    && self.is_token_end(k)
                {
                    self.i = k;
                    let vn = if is_neg { -(acc as f64) } else { acc as f64 };
                    let ok = match &atom.op {
                        FastAtomOp::NumCmp(c, _) => match *c {
                            0 => vn < *rhs,
                            1 => vn <= *rhs,
                            2 => vn > *rhs,
                            _ => vn >= *rhs,
                        },
                        FastAtomOp::Eq(FastEqVal::Num(_), neg) => (vn == *rhs) ^ *neg,
                        _ => unreachable!(),
                    };
                    Ok(Some((ok, true)))
                } else {
                    Ok(None)
                }
            }
            (FastAtomOp::NumCmp(c, _), b't')
                if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((*c <= 1, true)))
            }
            (FastAtomOp::NumCmp(c, _), b'f')
                if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
            {
                self.i += 5;
                Ok(Some((*c <= 1, true)))
            }
            (FastAtomOp::NumCmp(c, _), b'n')
                if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((*c <= 1, true)))
            }
            (FastAtomOp::StrPred(kind, lit), b'"') => {
                let st0 = self.i + 1;
                let mut k = st0;
                while k < s.len() {
                    let b = s[k];
                    if b == b'"' {
                        self.i = k + 1;
                        let raw_v = &s[st0..k];
                        let ok = match *kind {
                            0 => raw_v.starts_with(lit),
                            1 => raw_v.ends_with(lit),
                            _ => lit.is_empty() || memchr::memmem::find(raw_v, lit).is_some(),
                        };
                        return Ok(Some((ok, true)));
                    }
                    if b == b'\\' || b == 0x7f || b < 0x20 {
                        return Ok(None);
                    }
                    k += 1;
                }
                self.err("Unfinished string at EOF")
            }
            (FastAtomOp::LenCmp(c, rhs), b'[') => {
                self.i += 1;
                let pre0 = self.i;
                self.ws();
                let mut is_canon = self.i == pre0;
                let mut cnt = 0usize;
                if s.get(self.i) == Some(&b']') {
                    self.i += 1;
                } else {
                    loop {
                        let es = self.i;
                        if is_canon {
                            if !self.skip_canonical_value(3)? {
                                self.i = es;
                                self.skip_value(3)?;
                                is_canon = false;
                            }
                        } else {
                            self.skip_value(3)?;
                        }
                        cnt += 1;
                        let pre_ws = self.i;
                        self.ws();
                        if self.i != pre_ws {
                            is_canon = false;
                        }
                        match s.get(self.i) {
                            Some(b',') => {
                                self.i += 1;
                                let pre_ws2 = self.i;
                                self.ws();
                                if self.i != pre_ws2 {
                                    is_canon = false;
                                }
                            }
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            None => return self.err("Unfinished array at EOF"),
                            _ => return self.err("Expected separator between values"),
                        }
                    }
                }
                Ok(Some((cmp_len_op(*c, cnt as f64, *rhs), is_canon)))
            }
            (FastAtomOp::LenCmp(c, rhs), b'"') => {
                let st0 = self.i + 1;
                let mut k = st0;
                while k < s.len() {
                    let b = s[k];
                    if b == b'"' {
                        self.i = k + 1;
                        return Ok(Some((cmp_len_op(*c, (k - st0) as f64, *rhs), true)));
                    }
                    if b == b'\\' || b >= 0x7f || b < 0x20 {
                        return Ok(None);
                    }
                    k += 1;
                }
                self.err("Unfinished string at EOF")
            }
            (FastAtomOp::LenCmp(c, rhs), b'n')
                if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
            {
                self.i += 4;
                Ok(Some((cmp_len_op(*c, 0.0, *rhs), true)))
            }
            _ => Ok(None),
        }
    }
    /// Zero-alloc predicate-only raw scanner for `SlurpFast::SelectCount`
    /// (`map(select(pred)) | length` / `[.[] | select(pred)] | length`).
    /// Returns `Ok(Some(matched))` when evaluated raw, or `Ok(None)` after rewinding to fall back.
    #[inline(never)]
    fn eval_raw_pred_only(&mut self, pred: &FastRawPred<'_>) -> Result<Option<bool>, String> {
        let start_i = self.i;
        let s = self.s;
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            if pred.has_str_pred() {
                self.i = start_i;
                return Ok(None);
            }
            self.i += 1;
            return Ok(Some(pred.missing_ok()));
        }
        let natoms = pred.atoms.len();
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' { break; }
                if b == b'\\' {
                    self.i = start_i;
                    return Ok(None);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            if let Some(ai) = pred.find_atom(raw_key) {
                match self.eval_fast_atom(&pred.atoms[ai])? {
                    Some((ok, _)) => atom_states[ai] = Some(ok),
                    None => {
                        self.i = start_i;
                        return Ok(None);
                    }
                }
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    let mut final_ok = true;
                    for idx in 0..natoms {
                        match atom_states[idx] {
                            Some(b) => final_ok &= b,
                            None => match fast_atom_missing_ok(&pred.atoms[idx].op) {
                                Some(b) => final_ok &= b,
                                None => {
                                    self.i = start_i;
                                    return Ok(None);
                                }
                            },
                        }
                    }
                    return Ok(Some(final_ok));
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    #[inline(never)]
    fn extract_obj_proj_raw(
        &mut self,
        fields: &[(&str, FastObjVal<'_>)],
        plan: &ObjProjPlan<'_>,
        pred: Option<&FastRawPred<'_>>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        let uniq_keys = &plan.uniq_keys[..plan.nuniq];
        let key_mask = plan.key_mask;
        let start_i = self.i;
        let s = self.s;
        let mut slots: [Option<(usize, usize)>; 16] = [None; 16];
        let mut non_canon: [bool; 16] = [false; 16];
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
        } else {
            loop {
                self.ws();
                if s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let ks = self.i + 1;
                let mut j = ks;
                loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        break;
                    }
                    if b == b'\\' {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                }
                let raw_key = &s[ks..j];
                self.i = j + 1;
                self.ws();
                if s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                self.ws();
                let atom_idx = pred.and_then(|pr| pr.find_atom(raw_key));
                let proj_idx = if (key_mask & fast_key_bit(raw_key)) != 0 {
                    uniq_keys.iter().position(|&k| k == raw_key)
                } else {
                    None
                };
                if let Some(ai) = atom_idx {
                    let vs = self.i;
                    let pr = pred.unwrap();
                    match self.eval_fast_atom(&pr.atoms[ai])? {
                        Some((ok, is_canon)) => {
                            atom_states[ai] = Some(ok);
                            if let Some(ki) = proj_idx {
                                if is_canon {
                                    slots[ki] = Some((vs, self.i));
                                    non_canon[ki] = false;
                                } else {
                                    non_canon[ki] = true;
                                }
                            }
                        }
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    }
                } else if let Some(ki) = proj_idx {
                    let vs = self.i;
                    if self.skip_canonical_value(2)? {
                        slots[ki] = Some((vs, self.i));
                        non_canon[ki] = false;
                    } else {
                        self.i = vs;
                        self.skip_value(2)?;
                        non_canon[ki] = true;
                    }
                } else {
                    self.skip_value(2)?;
                }
                self.ws();
                match s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
        }
        if let Some(pr) = pred {
            let mut final_ok = true;
            for idx in 0..pr.atoms.len() {
                match atom_states[idx] {
                    Some(b) => final_ok &= b,
                    None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                        Some(b) => final_ok &= b,
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                }
            }
            if !final_ok {
                return Ok(PatchOutcome::Skipped);
            }
        }
        if non_canon[..plan.nuniq].iter().any(|&b| b) {
            self.i = start_i;
            return Ok(PatchOutcome::Fallback);
        }
        let out_mark = out.len();
        for (idx, (_, vf)) in fields.iter().enumerate() {
            out.push_str(&plan.prefixes[idx]);
            match vf {
                FastObjVal::Lit(j) => dump(out, j, None, 0, false),
                FastObjVal::Field(_) => match slots[plan.field_slot[idx] as usize] {
                    Some((a, b)) => {
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[a..b]) });
                    }
                    None => out.push_str("null"),
                },
                FastObjVal::FieldLen(_) => match slots[plan.field_slot[idx] as usize] {
                    Some((a, b)) => match raw_slice_len(&s[a..b]) {
                        Some(n) => push_i64_fast(out, n as i64),
                        None => {
                            out.truncate(out_mark);
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                    None => out.push('0'),
                },
                FastObjVal::FieldArrIdx(_, aidx) => match slots[plan.field_slot[idx] as usize] {
                    Some((a, b)) => match raw_slice_arr_idx(&s[a..b], *aidx) {
                        Some(Some((es, ee))) => {
                            out.push_str(unsafe { std::str::from_utf8_unchecked(&s[a + es..a + ee]) });
                        }
                        Some(None) => out.push_str("null"),
                        None => {
                            out.truncate(out_mark);
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                    None => out.push_str("null"),
                },
                FastObjVal::FieldArith(_, op, k, lhs_is_lit) => {
                    match slots[plan.field_slot[idx] as usize] {
                        Some((a, b)) => match raw_slice_num_arith(&s[a..b], op, *k, *lhs_is_lit) {
                            Some(res) => push_f64_json(out, res),
                            None => {
                                out.truncate(out_mark);
                                self.i = start_i;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                        None => {
                            out.truncate(out_mark);
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    }
                }
                FastObjVal::Identity => unreachable!(),
            }
        }
        out.push('}');
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc raw-slice streaming emitter for `-r` string interpolation
    /// (`FastProg::StrInterp(None|Some(pred), iparts)` when `o.raw && valid_utf8`).
    /// Rewinds and falls back on escaped keys, escaped string values, or non-canonical values.
    #[inline(never)]
    fn extract_str_interp_raw(
        &mut self,
        iparts: &[FastInterpPart<'_>],
        plan: &StrInterpPlan<'_>,
        pred: Option<&FastRawPred<'_>>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        let uniq_keys = &plan.uniq_keys[..plan.nuniq];
        let key_mask = plan.key_mask;
        let start_i = self.i;
        let s = self.s;
        let mut slots: [Option<(usize, usize)>; 16] = [None; 16];
        let mut non_canon: [bool; 16] = [false; 16];
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
        } else {
            loop {
                self.ws();
                if s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let ks = self.i + 1;
                let mut j = ks;
                loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        break;
                    }
                    if b == b'\\' {
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                }
                let raw_key = &s[ks..j];
                self.i = j + 1;
                self.ws();
                if s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                self.ws();
                let atom_idx = pred.and_then(|pr| pr.find_atom(raw_key));
                let proj_idx = if (key_mask & fast_key_bit(raw_key)) != 0 {
                    uniq_keys.iter().position(|&k| k == raw_key)
                } else {
                    None
                };
                if let Some(ai) = atom_idx {
                    let vs = self.i;
                    let pr = pred.unwrap();
                    match self.eval_fast_atom(&pr.atoms[ai])? {
                        Some((ok, is_canon)) => {
                            atom_states[ai] = Some(ok);
                            if let Some(ki) = proj_idx {
                                if is_canon {
                                    slots[ki] = Some((vs, self.i));
                                    non_canon[ki] = false;
                                } else {
                                    non_canon[ki] = true;
                                }
                            }
                        }
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    }
                } else if let Some(ki) = proj_idx {
                    let vs = self.i;
                    if self.skip_canonical_value(2)? {
                        slots[ki] = Some((vs, self.i));
                        non_canon[ki] = false;
                    } else {
                        self.i = vs;
                        self.skip_value(2)?;
                        non_canon[ki] = true;
                    }
                } else {
                    self.skip_value(2)?;
                }
                self.ws();
                match s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
        }
        if let Some(pr) = pred {
            let mut final_ok = true;
            for idx in 0..pr.atoms.len() {
                match atom_states[idx] {
                    Some(b) => final_ok &= b,
                    None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                        Some(b) => final_ok &= b,
                        None => {
                            self.i = start_i;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                }
            }
            if !final_ok {
                return Ok(PatchOutcome::Skipped);
            }
        }
        if non_canon[..plan.nuniq].iter().any(|&b| b) {
            self.i = start_i;
            return Ok(PatchOutcome::Fallback);
        }
        for (pi, part) in iparts.iter().enumerate() {
            match part {
                FastInterpPart::Lit(lit) => out.push_str(lit),
                FastInterpPart::Field(_) => match slots[plan.part_slot[pi] as usize] {
                    None => out.push_str("null"),
                    Some((a, b)) => {
                        let sl = &s[a..b];
                        let emit = if sl.len() >= 2 && sl[0] == b'"' {
                            &sl[1..sl.len() - 1]
                        } else {
                            sl
                        };
                        out.push_str(unsafe { std::str::from_utf8_unchecked(emit) });
                    }
                },
            }
        }
        Ok(PatchOutcome::Done)
    }
    /// Zero-alloc raw-slice streaming patcher for compact `map_values(. op K)` / `map_values(K op .)`
    /// on numeric JSON objects (`indent.is_none() && !sort_keys && valid_utf8`).
    /// Rewinds and falls back on duplicate/escaped keys, >64 keys, non-numeric values, or division by zero.
    #[inline(never)]
    fn patch_map_values_num_raw(
        &mut self,
        op: &str,
        k: f64,
        lhs_is_lit: bool,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        let start_i = self.i;
        let out_mark = out.len();
        let s = self.s;
        let k_int_opt = if k.fract() == 0.0
            && k.abs() < 9_007_199_254_740_992.0
            && !(k == 0.0 && k.is_sign_negative())
        {
            Some(k as i64)
        } else {
            None
        };
        self.i += 1; // skip '{'
        self.ws();
        if s.get(self.i) == Some(&b'}') {
            self.i += 1;
            out.push_str("{}");
            return Ok(PatchOutcome::Done);
        }
        out.push('{');
        let mut seen_keys: [(usize, usize); 64] = [(0, 0); 64];
        let mut nkeys = 0usize;
        let mut seen_mask = 0u64;
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                out.truncate(out_mark);
                return self.err("Object keys must be strings");
            }
            if nkeys >= 64 {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    out.truncate(out_mark);
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' || b == 0x7f {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                if b < 0x20 {
                    out.truncate(out_mark);
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            let kb = fast_key_bit(raw_key);
            if (seen_mask & kb) != 0 && seen_keys[..nkeys].iter().any(|&(a, b)| &s[a..b] == raw_key) {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            }
            seen_mask |= kb;
            seen_keys[nkeys] = (ks, j);
            self.ws();
            if s.get(self.i) != Some(&b':') {
                out.truncate(out_mark);
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let vs = self.i;
            let Some(&first) = s.get(vs) else {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            };
            if !matches!(first, b'-' | b'0'..=b'9') {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            }
            let mut p = vs;
            let is_neg = s[p] == b'-';
            if is_neg {
                p += 1;
            }
            let d0 = p;
            let mut acc = 0u64;
            while p < s.len() && s[p].is_ascii_digit() {
                if p - d0 < 15 {
                    acc = acc * 10 + (s[p] - b'0') as u64;
                }
                p += 1;
            }
            let ndig = p - d0;
            if ndig == 0 || (ndig > 1 && s[d0] == b'0') {
                out.truncate(out_mark);
                self.i = start_i;
                return Ok(PatchOutcome::Fallback);
            }
            if nkeys > 0 {
                out.push(',');
            }
            out.push_str(unsafe { std::str::from_utf8_unchecked(&s[ks - 1..j + 1]) });
            out.push(':');
            if ndig <= 15
                && !(is_neg && acc == 0)
                && !matches!(s.get(p), Some(b'.' | b'e' | b'E'))
                && self.is_token_end(p)
            {
                self.i = p;
                let vi = if is_neg { -(acc as i64) } else { acc as i64 };
                if op != "/" {
                    if let Some(ki) = k_int_opt {
                        let (a, b) = if lhs_is_lit { (ki, vi) } else { (vi, ki) };
                        let r128 = match op {
                            "+" => (a as i128) + (b as i128),
                            "-" => (a as i128) - (b as i128),
                            _ => (a as i128) * (b as i128),
                        };
                        if r128.unsigned_abs() < 9_007_199_254_740_992 {
                            if op == "*" && r128 == 0 && ((a == 0 && b < 0) || (b == 0 && a < 0)) {
                                out.push_str("-0");
                            } else {
                                push_i64_raw(out, r128 as i64);
                            }
                        } else {
                            let (af, bf) = (a as f64, b as f64);
                            let rf = match op {
                                "+" => af + bf,
                                "-" => af - bf,
                                _ => af * bf,
                            };
                            out.push_str(&fmt_num(rf));
                        }
                    } else {
                        let vf = vi as f64;
                        let (af, bf) = if lhs_is_lit { (k, vf) } else { (vf, k) };
                        let rf = match op {
                            "+" => af + bf,
                            "-" => af - bf,
                            _ => af * bf,
                        };
                        out.push_str(&fmt_num(rf));
                    }
                } else {
                    let vf = vi as f64;
                    let (af, bf) = if lhs_is_lit { (k, vf) } else { (vf, k) };
                    if bf == 0.0 {
                        out.truncate(out_mark);
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                    out.push_str(&fmt_num(af / bf));
                }
            } else {
                if s.get(p) == Some(&b'.') {
                    p += 1;
                    let f0 = p;
                    while p < s.len() && s[p].is_ascii_digit() {
                        p += 1;
                    }
                    if p == f0 {
                        out.truncate(out_mark);
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
                if matches!(s.get(p), Some(b'e' | b'E')) {
                    p += 1;
                    if matches!(s.get(p), Some(b'+' | b'-')) {
                        p += 1;
                    }
                    let e0 = p;
                    while p < s.len() && s[p].is_ascii_digit() {
                        p += 1;
                    }
                    if p == e0 {
                        out.truncate(out_mark);
                        self.i = start_i;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
                if !self.is_token_end(p) {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                let Ok(vf) = unsafe { std::str::from_utf8_unchecked(&s[vs..p]) }.parse::<f64>() else {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                };
                if !vf.is_finite() {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i = p;
                let (af, bf) = if lhs_is_lit { (k, vf) } else { (vf, k) };
                if op == "/" && bf == 0.0 {
                    out.truncate(out_mark);
                    self.i = start_i;
                    return Ok(PatchOutcome::Fallback);
                }
                let rf = match op {
                    "+" => af + bf,
                    "-" => af - bf,
                    "*" => af * bf,
                    _ => af / bf,
                };
                out.push_str(&fmt_num(rf));
            }
            nkeys += 1;
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    out.push('}');
                    return Ok(PatchOutcome::Done);
                }
                None => {
                    out.truncate(out_mark);
                    return self.err("Unfinished JSON term at EOF");
                }
                _ => {
                    out.truncate(out_mark);
                    return self.err("Expected separator between values");
                }
            }
        }
    }
    /// Streaming zero-alloc multi-field extraction for top-level `{...}` JSON objects
    /// (used by `FastProg::ObjProj`, `FastProg::SelectField`, `FastProg::StrInterp` in non-slurp
    /// NDJSON mode): skips all unreferenced keys/values with exact JSON syntax validation while
    /// reusing `self.alloc_obj()` and pre-interned `wanted` `Rc<str>` keys.
    #[inline(never)]
    fn extract_top_fields(&mut self, wanted: &[Rc<str>]) -> Result<Rc<JObj>, String> {
        self.i += 1; // skip '{'
        self.ws();
        let mut rc = self.alloc_obj();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(rc);
        }
        let obj = Rc::get_mut(&mut rc).unwrap();
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let s = self.s;
            let start = self.i + 1;
            let mut j = start;
            let matched_key: Option<Rc<str>> = loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    self.i = j + 1;
                    let raw = &s[start..j];
                    break wanted.iter().find(|w| w.as_bytes() == raw).cloned();
                }
                if b == b'\\' {
                    let ks = self.string()?;
                    break wanted.iter().find(|w| w.as_bytes() == ks.as_bytes()).cloned();
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            };
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if let Some(k) = matched_key {
                let val = self.value(2)?;
                obj.insert(k, val);
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(rc);
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }

    /// Zero-allocation raw-slice streaming fast path for `select(pred) | .field` (`FastProg::SelectField`
    /// with `FastRawPred`): evaluates all predicate atoms and captures the canonical raw bytes of
    /// `target_key` without constructing any `JObj` or `J` values.
    /// Returns `Ok(Some(Some(truthy)))` when matched & emitted to `out`,
    /// `Ok(Some(None))` when filtered out (no output), or `Ok(None)` after rewinding to fall back.
    #[inline(never)]
    fn extract_select_field_raw(
        &mut self,
        target_key: &[u8],
        pred: &FastRawPred<'_>,
        raw_out: bool,
        out: &mut String,
    ) -> Result<Option<Option<bool>>, String> {
        #[inline(always)]
        fn atom_missing_ok(op: &FastAtomOp<'_>) -> Option<bool> {
            fast_atom_missing_ok(op)
        }
        let obj_start = self.i;
        self.i += 1; // skip '{'
        self.ws();
        let s = self.s;
        if s.get(self.i) == Some(&b'}') {
            if pred.has_str_pred() {
                self.i = obj_start;
                return Ok(None);
            }
            self.i += 1;
            if pred.missing_ok() {
                out.push_str("null");
                return Ok(Some(Some(false)));
            }
            return Ok(Some(None));
        }
        let natoms = pred.atoms.len();
        let tbit = fast_key_bit(target_key);
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut target_span: Option<(usize, usize)> = None;
        let mut target_non_canon = false;
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    self.i = obj_start;
                    return Ok(None);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let atom_idx = pred.find_atom(raw_key);
            let is_target = (tbit & fast_key_bit(raw_key)) != 0 && raw_key == target_key;
            if let Some(ai) = atom_idx {
                let vs = self.i;
                let atom = &pred.atoms[ai];
                let Some((ok, is_canon)) = self.eval_fast_atom(atom)? else {
                    self.i = obj_start;
                    return Ok(None);
                };
                atom_states[ai] = Some(ok);
                if is_target {
                    if is_canon {
                        target_span = Some((vs, self.i));
                        target_non_canon = false;
                    } else {
                        target_non_canon = true;
                    }
                }
            } else if is_target {
                let vs = self.i;
                if self.skip_canonical_value(2)? {
                    target_span = Some((vs, self.i));
                    target_non_canon = false;
                } else {
                    self.i = vs;
                    self.skip_value(2)?;
                    target_non_canon = true;
                }
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    let mut final_ok = true;
                    for idx in 0..natoms {
                        match atom_states[idx] {
                            Some(b) => final_ok &= b,
                            None => match atom_missing_ok(&pred.atoms[idx].op) {
                                Some(b) => final_ok &= b,
                                None => {
                                    self.i = obj_start;
                                    return Ok(None);
                                }
                            },
                        }
                    }
                    if !final_ok {
                        return Ok(Some(None));
                    }
                    if target_non_canon {
                        self.i = obj_start;
                        return Ok(None);
                    }
                    match target_span {
                        None => {
                            out.push_str("null");
                            return Ok(Some(Some(false)));
                        }
                        Some((vs, ve)) => {
                            let slice = &s[vs..ve];
                            let truthy = slice != b"null" && slice != b"false";
                            let emit = if raw_out && slice.len() >= 2 && slice[0] == b'"' {
                                &slice[1..slice.len() - 1]
                            } else {
                                slice
                            };
                            out.push_str(unsafe { std::str::from_utf8_unchecked(emit) });
                            return Ok(Some(Some(truthy)));
                        }
                    }
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    /// Streaming zero-alloc early-reject extractor for `select(.key == lit) | ...` on top-level
    /// `{...}` NDJSON objects. Evaluates `eq` inline on raw bytes without allocating `JObj` or
    /// `Rc<str>` when the predicate fails, skipping all remaining fields (even `wanted` ones).
    /// Handles duplicate keys with exact last-wins semantics via a cold rewind guard.
    fn extract_top_fields_eq(
        &mut self,
        wanted: &[Rc<str>],
        pred: &FastRawPred<'_>,
    ) -> Result<ExtractEqRes, String> {
        #[inline(always)]
        fn atom_missing_ok(op: &FastAtomOp<'_>) -> Option<bool> {
            fast_atom_missing_ok(op)
        }
        #[inline(always)]
        fn atom_val_ok(op: &FastAtomOp<'_>, val: &J) -> Option<bool> {
            match op {
                FastAtomOp::Eq(ev, neg) => {
                    let hit = match (ev, val) {
                        (FastEqVal::Str(lit), J::Str(st)) => st.as_bytes() == *lit,
                        (FastEqVal::Bool(eb), J::Bool(vb)) => eb == vb,
                        (FastEqVal::Null, J::Null) => true,
                        (FastEqVal::Num(en), J::Num(vn, _)) => en == vn,
                        _ => false,
                    };
                    Some(hit ^ *neg)
                }
                FastAtomOp::NumCmp(c, rhs) => Some(match val {
                    J::Num(vn, _) => match *c {
                        0 => *vn < *rhs,
                        1 => *vn <= *rhs,
                        2 => *vn > *rhs,
                        _ => *vn >= *rhs,
                    },
                    J::Null | J::Bool(_) => *c <= 1,
                    J::Str(_) | J::Arr(_) | J::Obj(_) => *c >= 2,
                }),
                FastAtomOp::Truthy(neg) => Some(val.truthy() ^ *neg),
                FastAtomOp::StrPred(kind, lit) => match val {
                    J::Str(st) => {
                        let sb = st.as_bytes();
                        Some(match *kind {
                            0 => sb.starts_with(lit),
                            1 => sb.ends_with(lit),
                            _ => lit.is_empty() || memchr::memmem::find(sb, lit).is_some(),
                        })
                    }
                    _ => None,
                },
                FastAtomOp::LenCmp(c, rhs) => match val {
                    J::Null => Some(cmp_len_op(*c, 0.0, *rhs)),
                    J::Arr(a) => Some(cmp_len_op(*c, a.len() as f64, *rhs)),
                    J::Obj(o) => Some(cmp_len_op(*c, o.len() as f64, *rhs)),
                    J::Str(s) => Some(cmp_len_op(*c, s.chars().count() as f64, *rhs)),
                    J::Num(n, _) => Some(cmp_len_op(*c, n.abs(), *rhs)),
                    J::Bool(_) => None,
                },
            }
        }
        let obj_start = self.i;
        self.i += 1; // skip '{'
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            if pred.has_str_pred() {
                self.i = obj_start;
                return self.extract_top_fields(wanted).map(ExtractEqRes::Fallback);
            }
            self.i += 1;
            let matched = pred.missing_ok();
            return Ok(if matched { ExtractEqRes::Matched(self.alloc_obj()) } else { ExtractEqRes::Skipped });
        }
        let natoms = pred.atoms.len();
        let mut rc: Option<Rc<JObj>> = None;
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut any_false = false;
        let mut skipped_wanted = false;
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let s = self.s;
            let start = self.i + 1;
            let mut j = start;
            let atom_idx: Option<usize>;
            let mut matched_key: Option<Rc<str>> = None;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    self.i = j + 1;
                    let raw = &s[start..j];
                    atom_idx = pred.find_atom(raw);
                    if !any_false {
                        matched_key = wanted.iter().find(|w| w.as_bytes() == raw).cloned();
                    } else if atom_idx.is_none() && !skipped_wanted && wanted.iter().any(|w| w.as_bytes() == raw) {
                        skipped_wanted = true;
                    }
                    break;
                }
                if b == b'\\' {
                    let ks = self.string()?;
                    let kb = ks.as_bytes();
                    atom_idx = pred.find_atom(kb);
                    if !any_false {
                        matched_key = wanted.iter().find(|w| w.as_bytes() == kb).cloned();
                    } else if atom_idx.is_none() && !skipped_wanted && wanted.iter().any(|w| w.as_bytes() == kb) {
                        skipped_wanted = true;
                    }
                    break;
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            if let Some(ai) = atom_idx {
                self.ws();
                let prev_false = atom_states[ai] == Some(false);
                let atom = &pred.atoms[ai];
                let mut inline_done: Option<(bool, Option<J>)> = None;
                let s = self.s;
                if let Some(&c) = s.get(self.i) {
                    match (&atom.op, c) {
                        (FastAtomOp::Eq(FastEqVal::Str(lit), neg), b'"') => {
                            let vs = self.i + 1;
                            let mut k = vs;
                            let mut clean = true;
                            while k < s.len() {
                                let b = s[k];
                                if b == b'"' {
                                    self.i = k + 1;
                                    let eq_hit = &s[vs..k] == *lit;
                                    let ok = eq_hit ^ *neg;
                                    let vopt = if ok && !any_false && matched_key.is_some() {
                                        let st = if self.valid_utf8 {
                                            unsafe { std::str::from_utf8_unchecked(&s[vs..k]) }
                                        } else {
                                            std::str::from_utf8(&s[vs..k]).unwrap_or("")
                                        };
                                        Some(J::Str(Rc::from(st)))
                                    } else {
                                        None
                                    };
                                    inline_done = Some((ok, vopt));
                                    clean = false;
                                    break;
                                }
                                if b == b'\\' || b < 0x20 {
                                    clean = false;
                                    break;
                                }
                                k += 1;
                            }
                            if clean {
                                return self.err("Unfinished string at EOF");
                            }
                        }
                        (FastAtomOp::Eq(FastEqVal::Bool(eb), neg), b't')
                            if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some(((*eb) ^ *neg, Some(J::Bool(true))));
                        }
                        (FastAtomOp::Eq(FastEqVal::Bool(eb), neg), b'f')
                            if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
                        {
                            self.i += 5;
                            inline_done = Some(((!*eb) ^ *neg, Some(J::Bool(false))));
                        }
                        (FastAtomOp::Eq(FastEqVal::Null, neg), b'n')
                            if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some((!*neg, Some(J::Null)));
                        }
                        (FastAtomOp::Truthy(neg), b't')
                            if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some((!*neg, Some(J::Bool(true))));
                        }
                        (FastAtomOp::Truthy(neg), b'f')
                            if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
                        {
                            self.i += 5;
                            inline_done = Some((*neg, Some(J::Bool(false))));
                        }
                        (FastAtomOp::Truthy(neg), b'n')
                            if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some((*neg, Some(J::Null)));
                        }
                        (FastAtomOp::NumCmp(_, rhs), b'-' | b'0'..=b'9')
                        | (FastAtomOp::Eq(FastEqVal::Num(rhs), _), b'-' | b'0'..=b'9') => {
                            let mut k = self.i;
                            let is_neg = s[k] == b'-';
                            if is_neg { k += 1; }
                            let d0 = k;
                            let mut acc = 0u64;
                            while k < s.len() && s[k].is_ascii_digit() {
                                if k - d0 < 15 {
                                    acc = acc * 10 + (s[k] - b'0') as u64;
                                }
                                k += 1;
                            }
                            let ndig = k - d0;
                            if ndig > 0
                                && ndig <= 15
                                && !(ndig > 1 && s[d0] == b'0')
                                && !(is_neg && acc == 0)
                                && !matches!(s.get(k), Some(b'.' | b'e' | b'E'))
                                && self.is_token_end(k)
                            {
                                self.i = k;
                                let vn = if is_neg { -(acc as f64) } else { acc as f64 };
                                let ok = match &atom.op {
                                    FastAtomOp::NumCmp(c, _) => match *c {
                                        0 => vn < *rhs,
                                        1 => vn <= *rhs,
                                        2 => vn > *rhs,
                                        _ => vn >= *rhs,
                                    },
                                    FastAtomOp::Eq(FastEqVal::Num(_), neg) => (vn == *rhs) ^ *neg,
                                    _ => unreachable!(),
                                };
                                let vopt = if ok && !any_false && matched_key.is_some() {
                                    Some(J::num(vn))
                                } else {
                                    None
                                };
                                inline_done = Some((ok, vopt));
                            }
                        }
                        (FastAtomOp::NumCmp(cmp_op, _), b't')
                            if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some((*cmp_op <= 1, Some(J::Bool(true))));
                        }
                        (FastAtomOp::NumCmp(cmp_op, _), b'f')
                            if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) =>
                        {
                            self.i += 5;
                            inline_done = Some((*cmp_op <= 1, Some(J::Bool(false))));
                        }
                        (FastAtomOp::NumCmp(cmp_op, _), b'n')
                            if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) =>
                        {
                            self.i += 4;
                            inline_done = Some((*cmp_op <= 1, Some(J::Null)));
                        }
                        (FastAtomOp::StrPred(kind, lit), b'"') => {
                            let vs = self.i + 1;
                            let mut k = vs;
                            let mut clean = true;
                            while k < s.len() {
                                let b = s[k];
                                if b == b'"' {
                                    self.i = k + 1;
                                    let raw_v = &s[vs..k];
                                    let ok = match *kind {
                                        0 => raw_v.starts_with(lit),
                                        1 => raw_v.ends_with(lit),
                                        _ => lit.is_empty() || memchr::memmem::find(raw_v, lit).is_some(),
                                    };
                                    let vopt = if ok && !any_false && matched_key.is_some() {
                                        let st = if self.valid_utf8 {
                                            unsafe { std::str::from_utf8_unchecked(raw_v) }
                                        } else {
                                            std::str::from_utf8(raw_v).unwrap_or("")
                                        };
                                        Some(J::Str(Rc::from(st)))
                                    } else {
                                        None
                                    };
                                    inline_done = Some((ok, vopt));
                                    clean = false;
                                    break;
                                }
                                if b == b'\\' || b < 0x20 {
                                    clean = false;
                                    break;
                                }
                                k += 1;
                            }
                            if clean {
                                return self.err("Unfinished string at EOF");
                            }
                        }
                        _ => {}
                    }
                }
                let (ok_atom, val_opt) = match inline_done {
                    Some((b, v)) => (b, v),
                    None => {
                        let val = self.value(2)?;
                        let Some(ok) = atom_val_ok(&atom.op, &val) else {
                            if let Some(old) = rc.take() {
                                self.recycle_obj(old);
                            }
                            self.i = obj_start;
                            return self.extract_top_fields(wanted).map(ExtractEqRes::Fallback);
                        };
                        (ok, Some(val))
                    }
                };
                atom_states[ai] = Some(ok_atom);
                if prev_false && ok_atom && skipped_wanted {
                    // Cold duplicate-key rewind: an earlier wanted key was skipped while an atom was false.
                    if let Some(old) = rc.take() {
                        self.recycle_obj(old);
                    }
                    self.i = obj_start;
                    return self.extract_top_fields(wanted).map(ExtractEqRes::Fallback);
                }
                any_false = (0..natoms).any(|idx| atom_states[idx] == Some(false));
                if !any_false {
                    if let Some(k) = matched_key {
                        let val = match val_opt {
                            Some(v) => v,
                            None => match &atom.op {
                                FastAtomOp::Eq(FastEqVal::Str(lit), _) => {
                                    J::Str(std::str::from_utf8(lit).unwrap_or("").into())
                                }
                                FastAtomOp::Eq(FastEqVal::Bool(b), _) => J::Bool(*b),
                                FastAtomOp::Eq(FastEqVal::Null, _) => J::Null,
                                FastAtomOp::Eq(FastEqVal::Num(n), _) => J::num(*n),
                                _ => {
                                    if let Some(old) = rc.take() {
                                        self.recycle_obj(old);
                                    }
                                    self.i = obj_start;
                                    return self.extract_top_fields(wanted).map(ExtractEqRes::Fallback);
                                }
                            },
                        };
                        let obj_rc = rc.get_or_insert_with(|| self.alloc_obj());
                        Rc::get_mut(obj_rc).unwrap().insert(k, val);
                    }
                }
            } else if let Some(k) = matched_key {
                let val = self.value(2)?;
                let obj_rc = rc.get_or_insert_with(|| self.alloc_obj());
                Rc::get_mut(obj_rc).unwrap().insert(k, val);
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    let mut final_ok = true;
                    for idx in 0..natoms {
                        match atom_states[idx] {
                            Some(b) => final_ok &= b,
                            None => match atom_missing_ok(&pred.atoms[idx].op) {
                                Some(b) => final_ok &= b,
                                None => {
                                    if let Some(old) = rc.take() {
                                        self.recycle_obj(old);
                                    }
                                    self.i = obj_start;
                                    return self.extract_top_fields(wanted).map(ExtractEqRes::Fallback);
                                }
                            },
                        }
                    }
                    if final_ok {
                        return Ok(ExtractEqRes::Matched(rc.unwrap_or_else(|| self.alloc_obj())));
                    } else {
                        if let Some(old) = rc {
                            self.recycle_obj(old);
                        }
                        return Ok(ExtractEqRes::Skipped);
                    }
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }
    /// Zero-allocation raw-slice length extraction for `.field | length` (`FastProg::FieldLen`):
    /// skips all other keys and counts array elements / string chars / object keys / null (0)
    /// directly on the input slice without constructing any `J` values.
    /// Returns `Ok(Some(len))` on fast path, or `Ok(None)` after rewinding to fall back.
    #[inline(never)]
    fn extract_field_len_raw(&mut self, target_key: &[u8]) -> Result<Option<usize>, String> {
        let obj_start = self.i;
        self.i += 1; // skip '{'
        self.ws();
        let s = self.s;
        if s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Some(0));
        }
        let tbit = fast_key_bit(target_key);
        let mut found_len: Option<usize> = None;
        let mut need_fallback = false;
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' {
                    self.i = obj_start;
                    return Ok(None);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let raw_key = &s[ks..j];
            self.i = j + 1;
            self.ws();
            if s.get(self.i) != Some(&b':') {
                return self.err("Objects must consist of key:value pairs");
            }
            self.i += 1;
            self.ws();
            let is_target = (tbit & fast_key_bit(raw_key)) != 0 && raw_key == target_key;
            if is_target {
                match s.get(self.i) {
                    Some(b'[') => {
                        self.i += 1;
                        self.ws();
                        let mut cnt = 0usize;
                        if s.get(self.i) == Some(&b']') {
                            self.i += 1;
                        } else {
                            loop {
                                self.skip_value(3)?;
                                cnt += 1;
                                self.ws();
                                match s.get(self.i) {
                                    Some(b',') => {
                                        self.i += 1;
                                        self.ws();
                                    }
                                    Some(b']') => {
                                        self.i += 1;
                                        break;
                                    }
                                    None => return self.err("Unfinished JSON term at EOF"),
                                    _ => return self.err("Expected separator between values"),
                                }
                            }
                        }
                        found_len = Some(cnt);
                        need_fallback = false;
                    }
                    Some(b'"') => {
                        let vs = self.i + 1;
                        let mut k = vs;
                        let mut ascii_only = true;
                        let mut has_esc = false;
                        loop {
                            if k >= s.len() {
                                return self.err("Unfinished string at EOF");
                            }
                            let b = s[k];
                            if b == b'"' {
                                break;
                            }
                            if b == b'\\' {
                                has_esc = true;
                                break;
                            }
                            if b < 0x20 {
                                return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                            }
                            if b >= 0x80 {
                                ascii_only = false;
                            }
                            k += 1;
                        }
                        if has_esc {
                            self.skip_value(2)?;
                            need_fallback = true;
                        } else {
                            self.i = k + 1;
                            let sl = &s[vs..k];
                            let clen = if ascii_only {
                                sl.len()
                            } else if self.valid_utf8 {
                                unsafe { std::str::from_utf8_unchecked(sl) }.chars().count()
                            } else {
                                std::str::from_utf8(sl).map_or(sl.len(), |st| st.chars().count())
                            };
                            found_len = Some(clen);
                            need_fallback = false;
                        }
                    }
                    Some(b'n') if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) => {
                        self.i += 4;
                        found_len = Some(0);
                        need_fallback = false;
                    }
                    _ => {
                        self.skip_value(2)?;
                        need_fallback = true;
                    }
                }
            } else {
                self.skip_value(2)?;
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    if need_fallback {
                        self.i = obj_start;
                        return Ok(None);
                    }
                    return Ok(Some(found_len.unwrap_or(0)));
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
    }

    /// Validate and skip a JSON value if and only if its raw bytes are already
    /// 100% byte-identical to compact `jq -c` (`dump(..., indent=None)`) output.
    /// Does NOT skip leading whitespace (caller calls `self.ws()` at top level).
    /// Returns `Ok(true)` when canonical (advancing `self.i`), `Ok(false)` when
    /// valid-or-invalid non-canonical input should fall back to `self.value()`.
    fn skip_canonical_value(&mut self, depth: usize) -> Result<bool, String> {
        let s = self.s;
        let Some(&c) = s.get(self.i) else { return Ok(false) };
        match c {
            b'"' => {
                let mut j = self.i + 1;
                while j < s.len() {
                    let b = s[j];
                    if b == b'"' {
                        self.i = j + 1;
                        return Ok(true);
                    }
                    if b == b'\\' || b == 0x7f || b < 0x20 {
                        return Ok(false);
                    }
                    j += 1;
                }
                Ok(false)
            }
            b't' if s[self.i..].starts_with(b"true") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(true)
            }
            b'f' if s[self.i..].starts_with(b"false") && self.is_token_end(self.i + 5) => {
                self.i += 5;
                Ok(true)
            }
            b'n' if s[self.i..].starts_with(b"null") && self.is_token_end(self.i + 4) => {
                self.i += 4;
                Ok(true)
            }
            b'-' | b'0'..=b'9' => {
                let mut i = self.i;
                if s[i] == b'-' {
                    i += 1;
                }
                let d0 = i;
                while i < s.len() && s[i].is_ascii_digit() {
                    i += 1;
                }
                let ndig = i - d0;
                if ndig == 0 || (ndig > 1 && s[d0] == b'0') {
                    return Ok(false);
                }
                if s.get(i) == Some(&b'.') {
                    i += 1;
                    let f0 = i;
                    while i < s.len() && s[i].is_ascii_digit() {
                        i += 1;
                    }
                    let fdig = i - f0;
                    if fdig == 0
                        || matches!(s.get(i), Some(b'e' | b'E'))
                        || !self.is_token_end(i)
                        || s[i - 1] == b'0'
                        || ndig + fdig > 14
                    {
                        return Ok(false);
                    }
                    if ndig == 1 && s[d0] == b'0' {
                        // `fmt_num` switches to scientific notation at `decpt <= -4` (e.g. `0.00005` -> `5e-05`).
                        let mut lz = 0usize;
                        while lz < fdig && s[f0 + lz] == b'0' {
                            lz += 1;
                        }
                        if lz > 3 {
                            return Ok(false);
                        }
                    }
                    self.i = i;
                    Ok(true)
                } else if matches!(s.get(i), Some(b'e' | b'E')) || !self.is_token_end(i) || ndig > 15 {
                    Ok(false)
                } else {
                    self.i = i;
                    Ok(true)
                }
            }
            b'[' => {
                if depth >= MAX_PARSE_DEPTH {
                    return Ok(false);
                }
                self.i += 1;
                if s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(true);
                }
                loop {
                    if !self.skip_canonical_value(depth + 1)? {
                        return Ok(false);
                    }
                    match s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(true);
                        }
                        _ => return Ok(false),
                    }
                }
            }
            b'{' => {
                if depth >= MAX_PARSE_DEPTH {
                    return Ok(false);
                }
                if s.get(self.i + 1) == Some(&b'}') {
                    self.i += 2;
                    return Ok(true);
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }
    /// Evaluate a `FastRawAtom` directly against an already-parsed `J` value.
    #[inline]
    fn eval_fast_atom_val(atom: &FastRawAtom<'_>, val: &J) -> Option<bool> {
        match &atom.op {
            FastAtomOp::Truthy(neg) => Some(val.truthy() ^ *neg),
            FastAtomOp::Eq(ev, neg) => {
                let eq = match (ev, val) {
                    (FastEqVal::Str(sb), J::Str(s)) => s.as_bytes() == *sb,
                    (FastEqVal::Bool(b), J::Bool(vb)) => *vb == *b,
                    (FastEqVal::Null, J::Null) => true,
                    (FastEqVal::Num(n), J::Num(vn, _)) => *vn == *n,
                    _ => false,
                };
                Some(eq ^ *neg)
            }
            FastAtomOp::NumCmp(c, rhs) => {
                let ord = cmp(val, &J::num(*rhs));
                Some(match *c {
                    0 => ord == std::cmp::Ordering::Less,
                    1 => ord != std::cmp::Ordering::Greater,
                    2 => ord == std::cmp::Ordering::Greater,
                    _ => ord != std::cmp::Ordering::Less,
                })
            }
            FastAtomOp::StrPred(kind, lit) => match val {
                J::Str(s) => {
                    let sb = s.as_bytes();
                    Some(match *kind {
                        0 => sb.starts_with(lit),
                        1 => sb.ends_with(lit),
                        _ => lit.is_empty() || memchr::memmem::find(sb, lit).is_some(),
                    })
                }
                _ => None,
            },
            FastAtomOp::LenCmp(c, rhs) => match val {
                J::Null => Some(cmp_len_op(*c, 0.0, *rhs)),
                J::Arr(a) => Some(cmp_len_op(*c, a.len() as f64, *rhs)),
                J::Obj(o) => Some(cmp_len_op(*c, o.len() as f64, *rhs)),
                J::Str(s) => Some(cmp_len_op(*c, s.chars().count() as f64, *rhs)),
                J::Num(n, _) => Some(cmp_len_op(*c, n.abs(), *rhs)),
                J::Bool(_) => None,
            },
        }
    }
    /// Streaming zero-alloc compact object patcher for `FastProg::UpdateChain` under `jq -c`
    /// (`indent == None && !sort_keys`), with optional inline `select(pred)` filtering.
    /// Untouched canonical fields are copied straight from raw JSON slices into `out`,
    /// parsing only keys referenced by `steps` (and any non-canonical field).
    /// Escaped keys or duplicate keys transparently rewind and return `PatchOutcome::Fallback`.
    #[inline(never)]
    fn patch_top_object(
        &mut self,
        touched: &[&[u8]],
        touched_mask: u64,
        steps: &[FastUpdateStep<'_>],
        pred: Option<&FastRawPred<'_>>,
        slots: &mut Vec<PatchSlot>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        #[inline(always)]
        fn key_bit(b: &[u8]) -> u64 {
            let len = b.len();
            let f = b.first().copied().unwrap_or(0) as usize;
            let l = b.last().copied().unwrap_or(0) as usize;
            1u64 << ((len ^ (f << 2) ^ (l << 4)) & 63)
        }
        let obj_start = self.i;
        slots.clear();
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        let single_arr_case: Option<(&[u8], bool)> = if steps.len() == 1 {
            match steps[0].rhs {
                FastUpdateRhs::ArrMap(MapScalarOp::AsciiUpcase) => Some((steps[0].key.as_bytes(), true)),
                FastUpdateRhs::ArrMap(MapScalarOp::AsciiDowncase) => Some((steps[0].key.as_bytes(), false)),
                _ => None,
            }
        } else {
            None
        };
        self.i += 1; // skip '{'
        self.ws();
        let s = self.s;
        if s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
        } else {
            let mut seen_mask = 0u64;
            loop {
                self.ws();
                if s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let ks = self.i + 1;
                let mut j = ks;
                loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        break;
                    }
                    if b == b'\\' || b == 0x7f {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                }
                let ke = j;
                self.i = j + 1;
                let raw_key = &s[ks..ke];
                let rlen = raw_key.len();
                let kb = key_bit(raw_key);
                let atom_idx = pred.and_then(|pr| pr.find_atom(raw_key));
                if let Some(ai) = atom_idx {
                    if atom_states[ai].is_some() {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
                if !rejected {
                    // Guard against duplicate keys using 64-bit Bloom filter (0 inner-loop iterations on miss).
                    if (seen_mask & kb) != 0 {
                        for prev in slots.iter() {
                            let (pks, pke) = match prev {
                                PatchSlot::Raw { ks, ke, .. }
                                | PatchSlot::RawArrCase { ks, ke, .. }
                                | PatchSlot::Parsed { ks, ke, .. } => (*ks, *ke),
                            };
                            if pke - pks == rlen && &s[pks..pke] == raw_key {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                    }
                    seen_mask |= kb;
                }
                self.ws();
                if s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                self.ws();
                if rejected {
                    self.skip_value(2)?;
                } else {
                    let is_touched = (touched_mask & kb) != 0
                        && touched.iter().any(|tk| tk.len() == rlen && *tk == raw_key);
                    if let Some(ai) = atom_idx {
                        let pr = pred.unwrap();
                        if is_touched {
                            let val = self.value(2)?;
                            match Self::eval_fast_atom_val(&pr.atoms[ai], &val) {
                                Some(ok) => {
                                    atom_states[ai] = Some(ok);
                                    if ok {
                                        slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                                    } else {
                                        rejected = true;
                                    }
                                }
                                None => {
                                    self.i = obj_start;
                                    return Ok(PatchOutcome::Fallback);
                                }
                            }
                        } else {
                            let vs = self.i;
                            match self.eval_fast_atom(&pr.atoms[ai])? {
                                Some((ok, is_canon)) => {
                                    atom_states[ai] = Some(ok);
                                    if !ok {
                                        rejected = true;
                                    } else if is_canon {
                                        let ve = self.i;
                                        slots.push(PatchSlot::Raw { ks, ke, vs, ve });
                                    } else {
                                        self.i = vs;
                                        let val = self.value(2)?;
                                        slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                                    }
                                }
                                None => {
                                    self.i = obj_start;
                                    return Ok(PatchOutcome::Fallback);
                                }
                            }
                        }
                    } else if is_touched {
                        let mut pushed_raw_case = false;
                        if let Some((ckey, up)) = single_arr_case {
                            if ckey.len() == rlen && ckey == raw_key && s.get(self.i) == Some(&b'[') {
                                let vs = self.i;
                                let mut p = vs + 1;
                                let mut ok_arr = false;
                                if s.get(p) == Some(&b']') {
                                    p += 1;
                                    ok_arr = true;
                                } else {
                                    loop {
                                        if s.get(p) != Some(&b'"') {
                                            break;
                                        }
                                        p += 1;
                                        let mut closed = false;
                                        while p < s.len() {
                                            let b = s[p];
                                            if b == b'"' {
                                                p += 1;
                                                closed = true;
                                                break;
                                            }
                                            if b == b'\\' || b == 0x7f || b < 0x20 {
                                                break;
                                            }
                                            p += 1;
                                        }
                                        if !closed {
                                            break;
                                        }
                                        match s.get(p) {
                                            Some(b',') => p += 1,
                                            Some(b']') => {
                                                p += 1;
                                                ok_arr = true;
                                                break;
                                            }
                                            _ => break,
                                        }
                                    }
                                }
                                if ok_arr {
                                    self.i = p;
                                    slots.push(PatchSlot::RawArrCase { ks, ke, vs, ve: p, up });
                                    pushed_raw_case = true;
                                }
                            }
                        }
                        if !pushed_raw_case {
                            let val = self.value(2)?;
                            slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                        }
                    } else {
                        let vs = self.i;
                        if self.skip_canonical_value(2)? {
                            let ve = self.i;
                            slots.push(PatchSlot::Raw { ks, ke, vs, ve });
                        } else {
                            self.i = vs;
                            let val = self.value(2)?;
                            slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                        }
                    }
                }
                self.ws();
                match s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
            if let Some(pr) = pred {
                if rejected {
                    return Ok(PatchOutcome::Skipped);
                }
                let mut final_ok = true;
                for idx in 0..pr.atoms.len() {
                    match atom_states[idx] {
                        Some(b) => final_ok &= b,
                        None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                            Some(b) => final_ok &= b,
                            None => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                    }
                }
                if !final_ok {
                    return Ok(PatchOutcome::Skipped);
                }
            }
        }
        // Apply update steps in order (all referenced keys are guaranteed Parsed if present).
        let find_slot = |slots: &[PatchSlot], key: &[u8]| -> Option<usize> {
            let klen = key.len();
            for (idx, sl) in slots.iter().enumerate() {
                match sl {
                    PatchSlot::Parsed { owned_key: Some(ok), .. } => {
                        if ok.len() == klen && ok.as_bytes() == key {
                            return Some(idx);
                        }
                    }
                    PatchSlot::Parsed { ks, ke, owned_key: None, .. }
                    | PatchSlot::Raw { ks, ke, .. }
                    | PatchSlot::RawArrCase { ks, ke, .. } => {
                        if ke - ks == klen && &s[*ks..*ke] == key {
                            return Some(idx);
                        }
                    }
                }
            }
            None
        };
        for step in steps {
            if let FastUpdateRhs::ArrMap(mop) = step.rhs {
                match find_slot(slots, step.key.as_bytes()) {
                    Some(idx) => match &mut slots[idx] {
                        PatchSlot::RawArrCase { .. } => {}
                        PatchSlot::Parsed { val: cur, .. } => {
                            if !apply_arr_map_in_place(cur, mop) {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                        PatchSlot::Raw { .. } => {
                            self.i = obj_start;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                    None => {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                }
                continue;
            }
            if let FastUpdateRhs::StrTransform(sop) = step.rhs {
                match find_slot(slots, step.key.as_bytes()) {
                    Some(idx) => {
                        if let PatchSlot::Parsed { val: cur, .. } = &mut slots[idx] {
                            match apply_str_update(cur, sop) {
                                Ok(nv) => *cur = nv,
                                Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                            }
                        }
                    }
                    None => match apply_str_update(&J::Null, sop) {
                        Ok(nv) => {
                            slots.push(PatchSlot::Parsed {
                                ks: 0,
                                ke: 0,
                                owned_key: Some(Rc::clone(step.key)),
                                val: nv,
                            });
                        }
                        Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                    },
                }
                continue;
            }
            let rhs_val = match step.rhs {
                FastUpdateRhs::Lit(j) => j.clone(),
                FastUpdateRhs::Field(rk) => match find_slot(slots, rk.as_bytes()) {
                    Some(idx) => match &slots[idx] {
                        PatchSlot::Parsed { val, .. } => val.clone(),
                        PatchSlot::Raw { .. } | PatchSlot::RawArrCase { .. } => J::Null,
                    },
                    None => J::Null,
                },
                FastUpdateRhs::FieldLen(rk) => match find_slot(slots, rk.as_bytes()) {
                    Some(idx) => match &slots[idx] {
                        PatchSlot::Parsed { val, .. } => match length(val) {
                            Ok(v) => v,
                            Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                        },
                        PatchSlot::Raw { vs, ve, .. } => match raw_slice_len(&s[*vs..*ve]) {
                            Some(n) => J::num(n as f64),
                            None => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                        PatchSlot::RawArrCase { .. } => unreachable!(),
                    },
                    None => J::num(0.0),
                },
                FastUpdateRhs::FieldArrIdx(rk, aidx) => match find_slot(slots, rk.as_bytes()) {
                    Some(idx) => match &slots[idx] {
                        PatchSlot::Parsed { val, .. } => match val {
                            J::Null => J::Null,
                            J::Arr(a) => {
                                let pos = if aidx < 0 { a.len() as i64 + aidx } else { aidx };
                                if pos >= 0 && (pos as usize) < a.len() {
                                    a[pos as usize].clone()
                                } else {
                                    J::Null
                                }
                            }
                            _ => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                        PatchSlot::Raw { vs, ve, .. } => match raw_slice_arr_idx(&s[*vs..*ve], aidx) {
                            Some(Some((es, ee))) => {
                                let elem = &s[*vs + es..*vs + ee];
                                if let Some(v) = parse_raw_scalar(elem) {
                                    v
                                } else {
                                    let mut ep = Parser::new(elem);
                                    match ep.value(0) {
                                        Ok(v) => v,
                                        Err(_) => {
                                            self.i = obj_start;
                                            return Ok(PatchOutcome::Fallback);
                                        }
                                    }
                                }
                            }
                            Some(None) => J::Null,
                            None => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        },
                        PatchSlot::RawArrCase { .. } => unreachable!(),
                    },
                    None => J::Null,
                },
                FastUpdateRhs::FieldArith(rk, op, k, lhs_is_lit) => {
                    match find_slot(slots, rk.as_bytes()) {
                        Some(idx) => match &slots[idx] {
                            PatchSlot::Parsed { val, .. } => {
                                let kv = J::num(k);
                                let res = if lhs_is_lit {
                                    arith(op, &kv, val)
                                } else {
                                    arith(op, val, &kv)
                                };
                                match res {
                                    Ok(v) => v,
                                    Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                                }
                            }
                            PatchSlot::Raw { vs, ve, .. } => {
                                match raw_slice_num_arith(&s[*vs..*ve], op, k, lhs_is_lit) {
                                    Some(res) => J::num(res),
                                    None => {
                                        self.i = obj_start;
                                        return Ok(PatchOutcome::Fallback);
                                    }
                                }
                            }
                            PatchSlot::RawArrCase { .. } => unreachable!(),
                        },
                        None => {
                            let kv = J::num(k);
                            let res = if lhs_is_lit {
                                arith(op, &kv, &J::Null)
                            } else {
                                arith(op, &J::Null, &kv)
                            };
                            match res {
                                Ok(v) => v,
                                Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                            }
                        }
                    }
                }
                FastUpdateRhs::StrTransform(_) | FastUpdateRhs::ArrMap(_) => unreachable!(),
            };
            match find_slot(slots, step.key.as_bytes()) {
                Some(idx) => {
                    if let PatchSlot::Parsed { val: cur, .. } = &mut slots[idx] {
                        match step.op {
                            "=" => *cur = rhs_val,
                            "//=" => {
                                if !cur.truthy() {
                                    *cur = rhs_val;
                                }
                            }
                            _ => match arith(&step.op[..step.op.len() - 1], cur, &rhs_val) {
                                Ok(nv) => *cur = nv,
                                Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                            },
                        }
                    }
                }
                None => {
                    let nv = match step.op {
                        "=" | "//=" => rhs_val,
                        _ => match arith(&step.op[..step.op.len() - 1], &J::Null, &rhs_val) {
                            Ok(nv) => nv,
                            Err(e) => return Ok(PatchOutcome::RuntimeErr(e)),
                        },
                    };
                    slots.push(PatchSlot::Parsed {
                        ks: 0,
                        ke: 0,
                        owned_key: Some(Rc::clone(step.key)),
                        val: nv,
                    });
                }
            }
        }
        // Emit compact JSON directly into `out`, coalescing runs of contiguous Raw fields into one memcpy.
        // Soundness of `from_utf8_unchecked`: caller verified `self.valid_utf8 == true`,
        // and `ks - 1`, `ks`, `ke`, `vs`, `ve` all land on ASCII boundaries.
        out.push('{');
        let nslots = slots.len();
        let mut idx = 0usize;
        while idx < nslots {
            if idx > 0 {
                out.push(',');
            }
            match &slots[idx] {
                PatchSlot::Raw { ks, ke, vs, ve } => {
                    if *vs == *ke + 2 && s[*ke + 1] == b':' {
                        let run_start = *ks - 1;
                        let mut run_end = *ve;
                        while idx + 1 < nslots {
                            if let PatchSlot::Raw { ks: nks, ke: nke, vs: nvs, ve: nve } = &slots[idx + 1] {
                                if *nks == run_end + 2
                                    && s[run_end] == b','
                                    && *nvs == *nke + 2
                                    && s[*nke + 1] == b':'
                                {
                                    run_end = *nve;
                                    idx += 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[run_start..run_end]) });
                    } else {
                        out.push('"');
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*ks..*ke]) });
                        out.push_str("\":");
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*vs..*ve]) });
                    }
                }
                PatchSlot::RawArrCase { ks, ke, vs, ve, up } => {
                    out.push('"');
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*ks..*ke]) });
                    out.push_str("\":");
                    let mark = out.len();
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*vs..*ve]) });
                    let dst = unsafe { &mut out.as_bytes_mut()[mark..] };
                    if *up {
                        dst.make_ascii_uppercase();
                    } else {
                        dst.make_ascii_lowercase();
                    }
                }
                PatchSlot::Parsed { ks, ke, owned_key, val } => {
                    if let Some(ok) = owned_key {
                        put_str(out, ok);
                        out.push(':');
                    } else {
                        out.push('"');
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*ks..*ke]) });
                        out.push_str("\":");
                    }
                    dump(out, val, None, 1, false);
                }
            }
            idx += 1;
        }
        out.push('}');
        Ok(PatchOutcome::Done)
    }
    /// Streaming top-level key extraction (`keys`, `keys_unsorted`, `length`) skipping all field
    /// values via `skip_value` with zero `J` value allocations. Reuses `raw_spans` on the common
    /// unescaped-key path to eliminate per-record `Vec` allocations.
    #[inline(never)]
    fn extract_top_keys_compact(
        &mut self,
        sorted: bool,
        count_only: bool,
        compact_out: Option<&mut String>,
        raw_spans: &mut Vec<(usize, usize)>,
    ) -> Result<Option<J>, String> {
        #[inline(always)]
        fn key_bit(b: &[u8]) -> u64 {
            let len = b.len();
            let f = b.first().copied().unwrap_or(0) as usize;
            let l = b.last().copied().unwrap_or(0) as usize;
            1u64 << ((len ^ (f << 2) ^ (l << 4)) & 63)
        }
        let obj_start = self.i;
        self.i += 1; // skip '{'
        self.ws();
        let s = self.s;
        if self.valid_utf8 {
            raw_spans.clear();
            let mut hit_escape = false;
            if s.get(self.i) == Some(&b'}') {
                self.i += 1;
            } else {
                let mut seen_mask = 0u64;
                loop {
                    self.ws();
                    if s.get(self.i) != Some(&b'"') {
                        return self.err("Object keys must be strings");
                    }
                    let ks = self.i + 1;
                    let mut j = ks;
                    loop {
                        if j >= s.len() {
                            return self.err("Unfinished string at EOF");
                        }
                        let b = s[j];
                        if b == b'"' {
                            break;
                        }
                        if b == b'\\' {
                            hit_escape = true;
                            break;
                        }
                        if b < 0x20 {
                            return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                        }
                        j += 1;
                    }
                    if hit_escape {
                        break;
                    }
                    self.i = j + 1;
                    let kb_bytes = &s[ks..j];
                    let kb = key_bit(kb_bytes);
                    let mut dup = false;
                    if (seen_mask & kb) != 0 {
                        if raw_spans.iter().any(|&(a, b)| &s[a..b] == kb_bytes) {
                            dup = true;
                        }
                    }
                    if !dup {
                        seen_mask |= kb;
                        raw_spans.push((ks, j));
                    }
                    self.ws();
                    if s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    self.skip_value(2)?;
                    self.ws();
                    match s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            break;
                        }
                        None => return self.err("Unfinished JSON term at EOF"),
                        _ => return self.err("Expected separator between values"),
                    }
                }
            }
            if !hit_escape {
                if count_only {
                    return Ok(Some(J::num(raw_spans.len() as f64)));
                }
                if sorted {
                    raw_spans.sort_unstable_by(|a, b| s[a.0..a.1].cmp(&s[b.0..b.1]));
                }
                if let Some(out) = compact_out {
                    out.push('[');
                    for (idx, &(a, b)) in raw_spans.iter().enumerate() {
                        if idx > 0 {
                            out.push(',');
                        }
                        // `s[a - 1]` and `s[b]` are both `b'"'`, and `s[a..b]` has no `< 0x20`, `"`, or `\`.
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[a - 1..b + 1]) });
                    }
                    out.push(']');
                    return Ok(None);
                } else {
                    let arr: Vec<J> = raw_spans
                        .iter()
                        .map(|&(a, b)| J::Str(Rc::from(unsafe { std::str::from_utf8_unchecked(&s[a..b]) })))
                        .collect();
                    return Ok(Some(J::Arr(Rc::new(arr))));
                }
            }
            self.i = obj_start + 1;
            self.ws();
        }
        enum KeySlice {
            Raw(usize, usize),
            Owned(String),
        }
        impl KeySlice {
            #[inline]
            fn as_str<'a>(&'a self, s: &'a [u8]) -> &'a str {
                match self {
                    KeySlice::Raw(a, b) => unsafe { std::str::from_utf8_unchecked(&s[*a..*b]) },
                    KeySlice::Owned(st) => st.as_str(),
                }
            }
        }
        let mut keys: Vec<KeySlice> = Vec::new();
        if s.get(self.i) == Some(&b'}') {
            self.i += 1;
        } else {
            let mut seen_mask = 0u64;
            loop {
                self.ws();
                if s.get(self.i) != Some(&b'"') {
                    return self.err("Object keys must be strings");
                }
                let ks = self.i + 1;
                let mut j = ks;
                let mut escaped = false;
                loop {
                    if j >= s.len() {
                        return self.err("Unfinished string at EOF");
                    }
                    let b = s[j];
                    if b == b'"' {
                        break;
                    }
                    if b == b'\\' {
                        escaped = true;
                        break;
                    }
                    if b < 0x20 {
                        return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                    }
                    j += 1;
                }
                let kitem = if !escaped && self.valid_utf8 {
                    self.i = j + 1;
                    KeySlice::Raw(ks, j)
                } else {
                    KeySlice::Owned(self.string()?.to_string())
                };
                let kb_bytes = match &kitem {
                    KeySlice::Raw(a, b) => &s[*a..*b],
                    KeySlice::Owned(st) => st.as_bytes(),
                };
                let kb = key_bit(kb_bytes);
                let mut dup = false;
                if (seen_mask & kb) != 0 {
                    let kstr = kitem.as_str(s);
                    if keys.iter().any(|prev| prev.as_str(s) == kstr) {
                        dup = true;
                    }
                }
                if !dup {
                    seen_mask |= kb;
                    keys.push(kitem);
                }
                self.ws();
                if s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                self.skip_value(2)?;
                self.ws();
                match s.get(self.i) {
                    Some(b',') => self.i += 1,
                    Some(b'}') => {
                        self.i += 1;
                        break;
                    }
                    None => return self.err("Unfinished JSON term at EOF"),
                    _ => return self.err("Expected separator between values"),
                }
            }
        }
        if count_only {
            return Ok(Some(J::num(keys.len() as f64)));
        }
        if sorted {
            keys.sort_unstable_by(|a, b| a.as_str(s).cmp(b.as_str(s)));
        }
        if let Some(out) = compact_out {
            out.push('[');
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                match k {
                    KeySlice::Raw(a, b) => {
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*a - 1..*b + 1]) });
                    }
                    KeySlice::Owned(st) => put_str(out, st),
                }
            }
            out.push(']');
            Ok(None)
        } else {
            let arr: Vec<J> = keys.into_iter().map(|k| match k {
                KeySlice::Raw(a, b) => J::Str(Rc::from(unsafe { std::str::from_utf8_unchecked(&s[a..b]) })),
                KeySlice::Owned(st) => J::Str(Rc::from(st)),
            }).collect();
            Ok(Some(J::Arr(Rc::new(arr))))
        }
    }
    /// Streaming compact JSON top-object field deletion for `del(.k1, .k2, ...)` and
    /// `select(pred) | del(.k1, .k2, ...)` when `indent == None && !sort_keys`.
    /// Untouched canonical fields are copied straight from raw JSON slices; deleted fields are
    /// skipped via `skip_value`. Escaped or duplicate keys rewind and return `PatchOutcome::Fallback`.
    #[inline(never)]
    fn patch_top_object_del(
        &mut self,
        del_keys: &[&[u8]],
        del_mask: u64,
        pred: Option<&FastRawPred<'_>>,
        slots: &mut Vec<PatchSlot>,
        out: &mut String,
    ) -> Result<PatchOutcome, String> {
        #[inline(always)]
        fn key_bit(b: &[u8]) -> u64 {
            let len = b.len();
            let f = b.first().copied().unwrap_or(0) as usize;
            let l = b.last().copied().unwrap_or(0) as usize;
            1u64 << ((len ^ (f << 2) ^ (l << 4)) & 63)
        }
        let obj_start = self.i;
        slots.clear();
        let mut atom_states: [Option<bool>; 4] = [None; 4];
        let mut rejected = false;
        self.i += 1; // skip '{'
        self.ws();
        let s = self.s;
        if s.get(self.i) == Some(&b'}') {
            if let Some(pr) = pred {
                if pr.has_str_pred() {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
                self.i += 1;
                if !pr.missing_ok() {
                    return Ok(PatchOutcome::Skipped);
                }
            } else {
                self.i += 1;
            }
            out.push_str("{}");
            return Ok(PatchOutcome::Done);
        }
        let mut seen_mask = 0u64;
        let mut del_seen_mask = 0u64;
        loop {
            self.ws();
            if s.get(self.i) != Some(&b'"') {
                return self.err("Object keys must be strings");
            }
            let ks = self.i + 1;
            let mut j = ks;
            loop {
                if j >= s.len() {
                    return self.err("Unfinished string at EOF");
                }
                let b = s[j];
                if b == b'"' {
                    break;
                }
                if b == b'\\' || b == 0x7f {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
                if b < 0x20 {
                    return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                j += 1;
            }
            let ke = j;
            self.i = j + 1;
            let raw_key = &s[ks..ke];
            let rlen = raw_key.len();
            let kb = key_bit(raw_key);
            let atom_idx = pred.and_then(|pr| pr.find_atom(raw_key));
            if let Some(ai) = atom_idx {
                if atom_states[ai].is_some() {
                    self.i = obj_start;
                    return Ok(PatchOutcome::Fallback);
                }
            }
            if rejected {
                self.ws();
                if s.get(self.i) != Some(&b':') {
                    return self.err("Objects must consist of key:value pairs");
                }
                self.i += 1;
                self.skip_value(2)?;
            } else {
                let is_del = (del_mask & kb) != 0 && del_keys.iter().any(|dk| dk.len() == rlen && *dk == raw_key);
                if is_del {
                    if (del_seen_mask & kb) != 0 {
                        self.i = obj_start;
                        return Ok(PatchOutcome::Fallback);
                    }
                    del_seen_mask |= kb;
                    self.ws();
                    if s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    if let Some(ai) = atom_idx {
                        self.ws();
                        let pr = pred.unwrap();
                        match self.eval_fast_atom(&pr.atoms[ai])? {
                            Some((ok, _)) => {
                                atom_states[ai] = Some(ok);
                                if !ok {
                                    rejected = true;
                                }
                            }
                            None => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                    } else {
                        self.skip_value(2)?;
                    }
                } else {
                    if (seen_mask & kb) != 0 {
                        for prev in slots.iter() {
                            let (pks, pke) = match prev {
                                PatchSlot::Raw { ks, ke, .. }
                                | PatchSlot::RawArrCase { ks, ke, .. }
                                | PatchSlot::Parsed { ks, ke, .. } => (*ks, *ke),
                            };
                            if pke - pks == rlen && &s[pks..pke] == raw_key {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                    }
                    seen_mask |= kb;
                    self.ws();
                    if s.get(self.i) != Some(&b':') {
                        return self.err("Objects must consist of key:value pairs");
                    }
                    self.i += 1;
                    self.ws();
                    if let Some(ai) = atom_idx {
                        let pr = pred.unwrap();
                        let vs = self.i;
                        match self.eval_fast_atom(&pr.atoms[ai])? {
                            Some((ok, is_canon)) => {
                                atom_states[ai] = Some(ok);
                                if !ok {
                                    rejected = true;
                                } else if is_canon {
                                    let ve = self.i;
                                    slots.push(PatchSlot::Raw { ks, ke, vs, ve });
                                } else {
                                    self.i = vs;
                                    let val = self.value(2)?;
                                    slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                                }
                            }
                            None => {
                                self.i = obj_start;
                                return Ok(PatchOutcome::Fallback);
                            }
                        }
                    } else {
                        let vs = self.i;
                        if self.skip_canonical_value(2)? {
                            let ve = self.i;
                            slots.push(PatchSlot::Raw { ks, ke, vs, ve });
                        } else {
                            self.i = vs;
                            let val = self.value(2)?;
                            slots.push(PatchSlot::Parsed { ks, ke, owned_key: None, val });
                        }
                    }
                }
            }
            self.ws();
            match s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                None => return self.err("Unfinished JSON term at EOF"),
                _ => return self.err("Expected separator between values"),
            }
        }
        if let Some(pr) = pred {
            if rejected {
                return Ok(PatchOutcome::Skipped);
            }
            let mut final_ok = true;
            for idx in 0..pr.atoms.len() {
                match atom_states[idx] {
                    Some(b) => final_ok &= b,
                    None => match fast_atom_missing_ok(&pr.atoms[idx].op) {
                        Some(b) => final_ok &= b,
                        None => {
                            self.i = obj_start;
                            return Ok(PatchOutcome::Fallback);
                        }
                    },
                }
            }
            if !final_ok {
                return Ok(PatchOutcome::Skipped);
            }
        }
        out.push('{');
        let nslots = slots.len();
        let mut idx = 0usize;
        while idx < nslots {
            if idx > 0 {
                out.push(',');
            }
            match &slots[idx] {
                PatchSlot::Raw { ks, ke, vs, ve } => {
                    if *vs == *ke + 2 && s[*ke + 1] == b':' {
                        let run_start = *ks - 1;
                        let mut run_end = *ve;
                        while idx + 1 < nslots {
                            if let PatchSlot::Raw { ks: nks, ke: nke, vs: nvs, ve: nve } = &slots[idx + 1] {
                                if *nks == run_end + 2
                                    && s[run_end] == b','
                                    && *nvs == *nke + 2
                                    && s[*nke + 1] == b':'
                                {
                                    run_end = *nve;
                                    idx += 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[run_start..run_end]) });
                    } else {
                        out.push('"');
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*ks..*ke]) });
                        out.push_str("\":");
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*vs..*ve]) });
                    }
                }
                PatchSlot::RawArrCase { .. } => unreachable!(),
                PatchSlot::Parsed { ks, ke, owned_key, val } => {
                    if let Some(ok) = owned_key {
                        put_str(out, ok);
                        out.push(':');
                    } else {
                        out.push('"');
                        out.push_str(unsafe { std::str::from_utf8_unchecked(&s[*ks..*ke]) });
                        out.push_str("\":");
                    }
                    dump(out, val, None, 1, false);
                }
            }
            idx += 1;
        }
        out.push('}');
        Ok(PatchOutcome::Done)
    }
    fn key(&mut self) -> Result<Rc<str>, String> {
        let s = self.s;
        let start = self.i + 1;
        let mut j = start;
        while j < s.len() {
            let b = s[j];
            if b == b'"' {
                let raw = &s[start..j];
                let slot = str_cache_slot(raw, 63);
                if let Some(ref cached) = self.key_cache[slot] {
                    if cached.as_bytes() == raw {
                        self.i = j + 1;
                        return Ok(Rc::clone(cached));
                    }
                }
                let kstr_opt = if self.valid_utf8 {
                    // Sound: `self.s` passed `from_utf8` in `Parser::new`, and both `start - 1`
                    // and `j` are ASCII `b'"'` (guaranteed UTF-8 char boundaries).
                    Some(unsafe { std::str::from_utf8_unchecked(raw) })
                } else {
                    std::str::from_utf8(raw).ok()
                };
                if let Some(kstr) = kstr_opt {
                    self.i = j + 1;
                    let rc = if let Some((existing, _)) = self.keys.get_key_value(kstr) {
                        Rc::clone(existing)
                    } else {
                        let rc: Rc<str> = Rc::from(kstr);
                        if self.keys.len() < 2048 {
                            self.keys.insert(Rc::clone(&rc), ());
                        }
                        rc
                    };
                    self.key_cache[slot] = Some(Rc::clone(&rc));
                    return Ok(rc);
                }
                break;
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            j += 1;
        }
        let rc = self.string()?;
        if let Some((existing, _)) = self.keys.get_key_value(&rc) {
            return Ok(Rc::clone(existing));
        }
        if self.keys.len() < 2048 {
            self.keys.insert(Rc::clone(&rc), ());
        }
        Ok(rc)
    }
    fn string(&mut self) -> Result<Rc<str>, String> {
        let s = self.s;
        let start = self.i + 1; // after opening quote
        let mut j = start;
        while j < s.len() {
            let b = s[j];
            if b == b'"' {
                self.i = j + 1;
                let raw = &s[start..j];
                if raw.len() <= 24 {
                    let slot = str_cache_slot(raw, 255);
                    if let Some(ref cached) = self.val_cache[slot] {
                        if cached.as_bytes() == raw {
                            return Ok(Rc::clone(cached));
                        }
                    }
                    let t_opt = if self.valid_utf8 {
                        Some(unsafe { std::str::from_utf8_unchecked(raw) })
                    } else {
                        std::str::from_utf8(raw).ok()
                    };
                    if let Some(t) = t_opt {
                        let rc: Rc<str> = Rc::from(t);
                        self.val_cache[slot] = Some(Rc::clone(&rc));
                        return Ok(rc);
                    }
                }
                if self.valid_utf8 {
                    return Ok(Rc::from(unsafe { std::str::from_utf8_unchecked(raw) }));
                }
                return Ok(match std::str::from_utf8(raw) {
                    Ok(t) => Rc::from(t),
                    Err(_) => String::from_utf8_lossy(raw).into(),
                });
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            j += 1;
        }
        self.i = j;
        let mut out: Vec<u8> = Vec::with_capacity((j - start) + 16);
        out.extend_from_slice(&s[start..j]);
        loop {
            let Some(&c) = self.s.get(self.i) else { return self.err("Unfinished string at EOF") };
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let Some(&e) = self.s.get(self.i) else { return self.err("Unfinished string at EOF") };
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                                }
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            } else if (0xDC00..0xE000).contains(&cp) {
                                return self.err("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut b = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                        }
                        _ => return self.err("Invalid escape"),
                    }
                }
                c if c < 0x20 => return self.err("Invalid string: control characters from U+0000 through U+001F must be escaped"),
                _ => out.push(c),
            }
        }
        Ok(String::from_utf8_lossy(&out).into())
    }
}

/// decNumber's to-scientific-string for a JSON number literal (what jq 1.7 prints for numbers
/// it read and did not change): `1.50` -> `1.50`, `1e2` -> `1E+2`, `12e-1` -> `1.2`.
fn canonical_literal(t: &str) -> String {
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(p) => (&t[..p], t[p + 1..].parse::<i64>().unwrap_or(0)),
        None => (t, 0),
    };
    let (ip, fp) = match mant.find('.') {
        Some(p) => (&mant[..p], &mant[p + 1..]),
        None => (mant, ""),
    };
    let mut c: String = format!("{}{}", ip, fp).trim_start_matches('0').to_string();
    if c.is_empty() {
        c.push('0');
    }
    let e = exp - fp.len() as i64;
    let adj = e + c.len() as i64 - 1;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if e <= 0 && adj >= -6 {
        if e == 0 {
            out.push_str(&c);
        } else {
            let p = c.len() as i64 + e;
            if p > 0 {
                out.push_str(&c[..p as usize]);
                out.push('.');
                out.push_str(&c[p as usize..]);
            } else {
                out.push_str("0.");
                for _ in 0..(-p) {
                    out.push('0');
                }
                out.push_str(&c);
            }
        }
    } else {
        out.push_str(&c[..1]);
        if c.len() > 1 {
            out.push('.');
            out.push_str(&c[1..]);
        }
        out.push('E');
        out.push(if adj >= 0 { '+' } else { '-' });
        out.push_str(&adj.unsigned_abs().to_string());
    }
    out
}

/// jq 1.7's format for a computed number (jvp_dtoa_fmt: shortest digits, exponent form when the
/// decimal point is far away, exponent with at least two digits).
fn fmt_num(x: f64) -> String {
    if x.is_nan() {
        return "null".into();
    }
    let x = if x.is_infinite() { f64::MAX.copysign(x) } else { x };
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        return (x as i64).to_string();
    }
    let s = format!("{:e}", x.abs()); // shortest round-trip: "1.5e16"
    let (m, e) = s.split_once('e').unwrap();
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    let e: i64 = e.parse().unwrap();
    let nd = digits.len() as i64;
    let decpt = e + 1;
    let mut out = String::new();
    if x < 0.0 {
        out.push('-');
    }
    if decpt <= -4 || decpt > nd + 15 {
        out.push_str(&digits[..1]);
        if nd > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let ex = decpt - 1;
        out.push(if ex < 0 { '-' } else { '+' });
        use std::fmt::Write as _;
        let _ = write!(out, "{:02}", ex.unsigned_abs());
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decpt >= nd {
        out.push_str(&digits);
        for _ in 0..(decpt - nd) {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

// ------------------------------------------------------------------ output

const JSON_ESC_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 0x20 {
        t[i] = 1;
        i += 1;
    }
    t[b'"' as usize] = 1;
    t[b'\\' as usize] = 1;
    t[0x7f] = 1;
    t
};

fn put_str(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if JSON_ESC_LUT[b as usize] != 0 {
            if i > start {
                out.push_str(&s[start..i]);
            }
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\t' => out.push_str("\\t"),
                b'\r' => out.push_str("\\r"),
                0x08 => out.push_str("\\b"),
                0x0c => out.push_str("\\f"),
                _ => {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{:04x}", b);
                }
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

#[inline]
fn push_i64_fast(out: &mut String, n: i64) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let neg = n < 0;
    let mut u = if neg { n.wrapping_neg() as u64 } else { n as u64 };
    while u > 0 {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}

fn append_json_ascii(dst: &mut String, json: &str) {
    if json.is_ascii() {
        dst.push_str(json);
        return;
    }
    let mut start = 0usize;
    for (idx, ch) in json.char_indices() {
        let cp = ch as u32;
        if cp >= 0x80 {
            if idx > start {
                dst.push_str(&json[start..idx]);
            }
            use std::fmt::Write as _;
            if cp <= 0xFFFF {
                let _ = write!(dst, "\\u{:04x}", cp);
            } else {
                let u = cp - 0x10000;
                let hi = 0xD800 + (u >> 10);
                let lo = 0xDC00 + (u & 0x3FF);
                let _ = write!(dst, "\\u{:04x}\\u{:04x}", hi, lo);
            }
            start = idx + ch.len_utf8();
        }
    }
    if start < json.len() {
        dst.push_str(&json[start..]);
    }
}

fn dump(out: &mut String, v: &J, indent: Option<usize>, level: usize, sort_keys: bool) {
    if level > MAX_PRINT_DEPTH {
        out.push_str("<skipped: too deep>");
        return;
    }
    match v {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Num(x, lit) => match lit {
            Some(l) if !x.is_nan() => out.push_str(l),
            _ if x.is_finite() && x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 => {
                if *x == 0.0 {
                    out.push_str(if x.is_sign_negative() { "-0" } else { "0" });
                } else {
                    push_i64_fast(out, *x as i64);
                }
            }
            _ => out.push_str(&fmt_num(*x)),
        },
        J::Str(s) => put_str(out, s),
        J::Arr(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, indent, level + 1);
                dump(out, x, indent, level + 1, sort_keys);
            }
            newline(out, indent, level);
            out.push(']');
        }
        J::Obj(o) => dump_obj(out, o, indent, level, sort_keys),
    }
}

fn dump_obj(out: &mut String, o: &JObj, indent: Option<usize>, level: usize, sort_keys: bool) {
    if o.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push('{');
    if sort_keys && o.len() > 1 {
        let sl = o.as_slice();
        let mut order: Vec<usize> = (0..sl.len()).collect();
        order.sort_by(|&a, &b| sl[a].0.as_bytes().cmp(sl[b].0.as_bytes()));
        for (i, idx) in order.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            newline(out, indent, level + 1);
            let (k, x) = &sl[idx];
            put_str(out, k);
            out.push(':');
            if indent.is_some() {
                out.push(' ');
            }
            dump(out, x, indent, level + 1, sort_keys);
        }
    } else {
        for (i, (k, x)) in o.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            newline(out, indent, level + 1);
            put_str(out, k);
            out.push(':');
            if indent.is_some() {
                out.push(' ');
            }
            dump(out, x, indent, level + 1, sort_keys);
        }
    }
    newline(out, indent, level);
    out.push('}');
}

const INDENT_TAB: usize = usize::MAX;

fn newline(out: &mut String, indent: Option<usize>, level: usize) {
    const SPACES: &str = "                                                                ";
    const TABS: &str = "\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t";
    if let Some(n) = indent {
        if n == INDENT_TAB {
            out.push('\n');
            let mut rem = level;
            while rem > 0 {
                let take = rem.min(TABS.len());
                out.push_str(&TABS[..take]);
                rem -= take;
            }
            return;
        }
        if n == 2 && level == 1 {
            out.push_str("\n  ");
            return;
        }
        out.push('\n');
        let mut rem = n * level;
        while rem > 0 {
            let take = rem.min(SPACES.len());
            out.push_str(&SPACES[..take]);
            rem -= take;
        }
    }
}

fn put_str_ascii_case(out: &mut String, s: &str, up: bool) {
    out.push('"');
    let bs = s.as_bytes();
    let mut need_esc = false;
    for &b in bs {
        if b < 0x20 || b == b'"' || b == b'\\' {
            need_esc = true;
            break;
        }
    }
    if !need_esc && s.is_ascii() {
        out.reserve(bs.len() + 1);
        for &b in bs {
            let c = if up { b.to_ascii_uppercase() } else { b.to_ascii_lowercase() };
            out.push(c as char);
        }
        out.push('"');
        return;
    }
    let converted = if up { s.to_ascii_uppercase() } else { s.to_ascii_lowercase() };
    // strip opening '"' we already pushed by calling put_str on a clean state:
    out.pop();
    put_str(out, &converted);
}

// ------------------------------------------------------------------ filter language

#[derive(Debug, Clone)]
enum StrPart {
    Lit(Rc<str>),
    Expr(F),
}

const JQ_BREAK_PASS: u32 = (1 << 30) + 1;
const JQ_HALT_PASS: u32 = (1 << 30) + 2;

#[derive(Debug, Clone)]
struct ObjBindEntry {
    key: String,
    bind_key_var: Option<String>,
    pat: BindPat,
}

#[derive(Debug, Clone)]
enum BindPat {
    Var(String),
    Arr(Vec<BindPat>),
    Obj(Vec<ObjBindEntry>),
}

impl BindPat {
    fn as_simple_var(&self) -> Option<&str> {
        match self {
            BindPat::Var(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn binds_var(&self, name: &str) -> bool {
        match self {
            BindPat::Var(s) => s == name,
            BindPat::Arr(ps) => ps.iter().any(|p| p.binds_var(name)),
            BindPat::Obj(es) => es.iter().any(|e| {
                e.bind_key_var.as_deref() == Some(name) || e.pat.binds_var(name)
            }),
        }
    }
}

#[derive(Debug, Clone)]
enum F {
    Identity,
    /// `..`: recursive descent
    Recurse,
    /// `.a`, `."a"`, `.["a"]`, `.[n]`: (target, key expression, optional `?`)
    Index(Box<F>, Box<F>, bool),
    /// `.[a:b]` / `.[:b]` / `.[a:]`: (target, start, end, optional `?`)
    Slice(Box<F>, Option<Box<F>>, Option<Box<F>>, bool),
    Iterate(Box<F>, bool),
    Try(Box<F>),
    /// `try expr [catch handler]`
    TryCatch(Box<F>, Option<Box<F>>),
    If(Box<F>, Box<F>, Box<F>),
    /// `expr as $var | body` (supports array/object destructuring)
    Bind(Box<(F, BindPat, F)>),
    /// `reduce expr as $var (init; update)`
    Reduce(Box<(F, BindPat, F, F)>),
    /// `foreach expr as $var (init; update [; extract])`
    Foreach(Box<(F, BindPat, F, F, Option<F>)>),
    /// `label $name | body`
    Label(String, Box<F>),
    /// `break $name`
    Break(String),
    /// `@csv`, `@tsv`, `@json`, `@text`, `@sh`, `@uri`, `@html`, `@base64`, `@base64d`
    Format(&'static str),
    Lit(J),
    StrInterp(Vec<StrPart>),
    Var(String),
    Pipe(Box<F>, Box<F>),
    /// `a, b, c`: kept flat, so a long list neither recurses when run nor when dropped
    Comma(Vec<F>),
    Bin(&'static str, Box<F>, Box<F>),
    And(Box<F>, Box<F>),
    Or(Box<F>, Box<F>),
    Alt(Box<F>, Box<F>),
    Neg(Box<F>),
    Collect(Option<Box<F>>),
    /// `{k: v, ...}`: key expression and value expression
    Object(Vec<(F, F)>),
    Call(&'static str, Vec<F>),
    /// `lhs |= f`, `lhs = rhs`, `lhs += rhs` (and `-= *= /= %= //=`): operator, paths, value
    Update(&'static str, Box<F>, Box<F>),
}

#[derive(Debug, Clone, PartialEq)]
enum StrPartTok {
    Lit(String),
    Expr(Vec<Tok>),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Dot,
    Recurse,
    Field(String),
    Format(String),
    Num(f64, String),
    Str(String),
    Interp(Vec<StrPartTok>),
    Ident(String),
    Var(String),
    Op(&'static str),
}

impl std::fmt::Display for Tok {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Dot => f.write_str("'.'"),
            Tok::Recurse => f.write_str("'..'"),
            Tok::Field(s) => write!(f, "'.{}'", s),
            Tok::Format(s) => write!(f, "'@{}'", s),
            Tok::Num(_, raw) => write!(f, "'{}'", raw),
            Tok::Str(s) => write!(f, "\"{}\"", s),
            Tok::Interp(_) => f.write_str("\"...\\(...)...\""),
            Tok::Ident(s) => write!(f, "'{}'", s),
            Tok::Var(s) => write!(f, "'${}'", s),
            Tok::Op(o) => write!(f, "'{}'", o),
        }
    }
}

#[cold]
#[inline(never)]
fn unsupported_err(what: &str) -> String {
    format!("unsupported: {}", what)
}

#[cold]
#[inline(never)]
fn unsupported_tok(what: &str) -> String {
    format!("unsupported: `{}`", what)
}

fn unsupported<T>(what: &str) -> Result<T, String> {
    Err(unsupported_err(what))
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = vec![];
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '.' {
            if i + 1 < cs.len() && cs[i + 1] == '.' {
                out.push(Tok::Recurse);
                i += 2;
                continue;
            }
            if i + 1 < cs.len() && (cs[i + 1].is_alphabetic() || cs[i + 1] == '_') {
                let mut j = i + 1;
                while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                    j += 1;
                }
                out.push(Tok::Field(cs[i + 1..j].iter().collect()));
                i = j;
                continue;
            }
            if i + 1 < cs.len() && cs[i + 1].is_ascii_digit() {
                // `.5` number
            } else {
                out.push(Tok::Dot);
                i += 1;
                continue;
            }
        }
        if c.is_ascii_digit() || c == '.' {
            let mut j = i;
            while j < cs.len() && (cs[j].is_ascii_digit() || cs[j] == '.') {
                j += 1;
            }
            if j < cs.len() && (cs[j] == 'e' || cs[j] == 'E') {
                let mut k = j + 1;
                if k < cs.len() && (cs[k] == '+' || cs[k] == '-') {
                    k += 1;
                }
                if k < cs.len() && cs[k].is_ascii_digit() {
                    j = k;
                    while j < cs.len() && cs[j].is_ascii_digit() {
                        j += 1;
                    }
                }
            }
            let t: String = cs[i..j].iter().collect();
            let v: f64 = t.parse().map_err(|_| format!("syntax error: bad number {}", t))?;
            out.push(Tok::Num(v, t));
            i = j;
            continue;
        }
        if c == '"' {
            let mut j = i + 1;
            let mut s = String::new();
            let mut parts: Option<Vec<StrPartTok>> = None;
            loop {
                if j >= cs.len() {
                    return Err("syntax error: unterminated string".into());
                }
                let d = cs[j];
                if d == '"' {
                    j += 1;
                    break;
                }
                if d == '\\' {
                    j += 1;
                    let e = *cs.get(j).ok_or("syntax error: unterminated string")?;
                    match e {
                        '"' => s.push('"'),
                        '\\' => s.push('\\'),
                        '/' => s.push('/'),
                        'b' => s.push('\u{8}'),
                        'f' => s.push('\u{c}'),
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        'u' => {
                            let h: String = cs.get(j + 1..j + 5).ok_or("syntax error: bad \\u escape")?.iter().collect();
                            let cp = u32::from_str_radix(&h, 16).map_err(|_| "syntax error: bad \\u escape")?;
                            s.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                            j += 4;
                        }
                        '(' => {
                            let pv = parts.get_or_insert_with(Vec::new);
                            if !s.is_empty() {
                                pv.push(StrPartTok::Lit(std::mem::take(&mut s)));
                            }
                            j += 1; // move past '('
                            let expr_start = j;
                            // 0 = inside inner "...", >0 = paren depth inside expression
                            let mut stack: Vec<usize> = vec![1];
                            while j < cs.len() && !stack.is_empty() {
                                let ch = cs[j];
                                if *stack.last().unwrap() == 0 {
                                    if ch == '\\' {
                                        if cs.get(j + 1) == Some(&'(') {
                                            stack.push(1);
                                            j += 2;
                                            continue;
                                        }
                                        j += 2;
                                        continue;
                                    }
                                    if ch == '"' {
                                        stack.pop();
                                    }
                                    j += 1;
                                } else {
                                    match ch {
                                        '"' => {
                                            stack.push(0);
                                            j += 1;
                                        }
                                        '(' => {
                                            *stack.last_mut().unwrap() += 1;
                                            j += 1;
                                        }
                                        ')' => {
                                            let top = stack.last_mut().unwrap();
                                            *top -= 1;
                                            if *top == 0 {
                                                stack.pop();
                                                if stack.is_empty() {
                                                    break;
                                                }
                                            }
                                            j += 1;
                                        }
                                        _ => j += 1,
                                    }
                                }
                            }
                            if !stack.is_empty() {
                                return Err("syntax error: unterminated string interpolation".into());
                            }
                            let inner: String = cs[expr_start..j].iter().collect();
                            let inner_toks = lex(&inner)?;
                            pv.push(StrPartTok::Expr(inner_toks));
                            j += 1; // move past ')'
                            continue;
                        }
                        _ => return Err(format!("syntax error: invalid escape \\{}", e)),
                    }
                    j += 1;
                    continue;
                }
                s.push(d);
                j += 1;
            }
            if let Some(mut pv) = parts {
                if !s.is_empty() {
                    pv.push(StrPartTok::Lit(s));
                }
                out.push(Tok::Interp(pv));
            } else {
                out.push(Tok::Str(s));
            }
            i = j;
            continue;
        }
        if c == '$' {
            let mut j = i + 1;
            while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                j += 1;
            }
            if j == i + 1 {
                return Err("syntax error: `$` without a name".into());
            }
            out.push(Tok::Var(cs[i + 1..j].iter().collect()));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                j += 1;
            }
            if j < cs.len() && cs[j] == ':' && j + 1 < cs.len() && cs[j + 1] == ':' {
                return unsupported("module syntax");
            }
            out.push(Tok::Ident(cs[i..j].iter().collect()));
            i = j;
            continue;
        }
        if c == '@' {
            if i + 1 < cs.len() && (cs[i + 1].is_alphabetic() || cs[i + 1] == '_') {
                let mut j = i + 1;
                while j < cs.len() && (cs[j].is_alphanumeric() || cs[j] == '_') {
                    j += 1;
                }
                out.push(Tok::Format(cs[i + 1..j].iter().collect()));
                i = j;
                continue;
            }
            return Err(unsupported_tok("@"));
        }
        const OPS: &[&str] = &["//=", "|=", "+=", "-=", "*=", "/=", "%=", "==", "!=", "<=", ">=", "//", "?//", "|", ",", "(", ")", "[", "]", "{", "}", ":", "?", "<", ">", "+", "-", "*", "/", "%", "=", ";", "@"];
        let rest: String = cs[i..(i + 3).min(cs.len())].iter().collect();
        match OPS.iter().find(|o| rest.starts_with(**o)) {
            Some(o) => {
                if matches!(*o, "@" | "?//") {
                    return Err(unsupported_tok(o));
                }
                out.push(Tok::Op(o));
                i += o.chars().count();
            }
            None => return Err(format!("syntax error: unexpected character '{}'", c)),
        }
    }
    Ok(out)
}

struct P {
    t: Vec<Tok>,
    i: usize,
    /// how many terms (parentheses, arrays, objects ...) are open around the current one
    depth: usize,
}

impl P {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(x)) if *x == o)
    }
    fn is_ident(&self, o: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(x)) if x == o)
    }
    fn expect(&mut self, o: &str) -> Result<(), String> {
        if self.is_op(o) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("syntax error: expected `{}`", o))
        }
    }
    fn expect_ident(&mut self, kw: &str) -> Result<(), String> {
        if self.is_ident(kw) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("syntax error: expected `{}`", kw))
        }
    }
    fn pipe(&mut self) -> Result<F, String> {
        // `a | b | c ...` is read in a loop (a long chain must not recurse while parsing)
        let mut parts = vec![];
        loop {
            if self.is_ident("def") || self.is_ident("import") || self.is_ident("include") {
                if let Some(Tok::Ident(x)) = self.peek() {
                    return Err(unsupported_tok(x));
                }
            }
            if self.is_ident("label") {
                self.i += 1;
                let lname = match self.peek().cloned() {
                    Some(Tok::Var(vn)) => {
                        self.i += 1;
                        vn
                    }
                    _ => return Err("syntax error: expected $label after `label`".into()),
                };
                self.expect("|")?;
                let body = self.pipe()?;
                let lbl = F::Label(lname, Box::new(body));
                if parts.is_empty() {
                    return Ok(lbl);
                }
                parts.push(lbl);
                break;
            }
            let l = self.comma()?;
            if self.is_ident("as") {
                self.i += 1;
                let pat = self.bind_pat()?;
                self.expect("|")?;
                let body = self.pipe()?;
                parts.push(F::Bind(Box::new((l, pat, body))));
                break;
            }
            parts.push(l);
            if self.is_op("|") {
                self.i += 1;
                continue;
            }
            break;
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Pipe(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
    fn comma(&mut self) -> Result<F, String> {
        let l = self.alt()?;
        if !self.is_op(",") {
            return Ok(l);
        }
        let mut items = vec![l];
        while self.is_op(",") {
            self.i += 1;
            items.push(self.alt()?);
        }
        Ok(F::Comma(items))
    }
    fn alt(&mut self) -> Result<F, String> {
        // right-associative, read in a loop (a long `a // b // c ...` must not recurse)
        let mut parts = vec![self.assign()?];
        while self.is_op("//") {
            self.i += 1;
            parts.push(self.assign()?);
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Alt(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
    /// jq's update-assignment operators: tighter than `//`, looser than `or`, not chained.
    fn assign(&mut self) -> Result<F, String> {
        let l = self.or()?;
        for o in ["|=", "=", "+=", "-=", "*=", "/=", "%=", "//="] {
            if self.is_op(o) {
                self.i += 1;
                let r = self.or()?;
                if ["|=", "=", "+=", "-=", "*=", "/=", "%=", "//="].iter().any(|x| self.is_op(x)) {
                    return Err("syntax error: assignment operators do not chain".into());
                }
                return Ok(F::Update(o_static(o), Box::new(l), Box::new(r)));
            }
        }
        Ok(l)
    }
    fn or(&mut self) -> Result<F, String> {
        let mut l = self.and()?;
        while self.is_ident("or") {
            self.i += 1;
            let r = self.and()?;
            l = F::Or(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<F, String> {
        let mut l = self.cmp()?;
        while self.is_ident("and") {
            self.i += 1;
            let r = self.cmp()?;
            l = F::And(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn cmp(&mut self) -> Result<F, String> {
        let l = self.add()?;
        for o in ["==", "!=", "<=", ">=", "<", ">"] {
            if self.is_op(o) {
                self.i += 1;
                let r = self.add()?;
                if ["==", "!=", "<=", ">=", "<", ">"].iter().any(|x| self.is_op(x)) {
                    return Err("syntax error: comparison operators do not chain".into());
                }
                return Ok(F::Bin(o_static(o), Box::new(l), Box::new(r)));
            }
        }
        Ok(l)
    }
    fn add(&mut self) -> Result<F, String> {
        let mut l = self.mul()?;
        loop {
            let o = if self.is_op("+") {
                "+"
            } else if self.is_op("-") {
                "-"
            } else {
                break;
            };
            self.i += 1;
            let r = self.mul()?;
            l = F::Bin(o, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn mul(&mut self) -> Result<F, String> {
        let mut l = self.unary()?;
        loop {
            let o = if self.is_op("*") {
                "*"
            } else if self.is_op("/") {
                "/"
            } else if self.is_op("%") {
                "%"
            } else {
                break;
            };
            self.i += 1;
            let r = self.unary()?;
            l = F::Bin(o, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn unary(&mut self) -> Result<F, String> {
        let mut negs = 0usize;
        while self.is_op("-") {
            self.i += 1;
            negs += 1;
        }
        let mut e = self.postfix()?;
        for _ in 0..negs {
            e = F::Neg(Box::new(e));
        }
        Ok(e)
    }
    fn postfix(&mut self) -> Result<F, String> {
        let is_paren = self.is_op("(");
        let mut e = self.term()?;
        // `?` immediately after an unparenthesized postfix step (`.a?`, `.[0]?`, `[]?`) suppresses
        // only that step's indexing/iteration error, never errors from an earlier target (e.g.
        // `.a[]?` on `5` fails on `.a`). A parenthesized expression like `(.a.b)?` wraps the entire
        // grouped expression in `F::Try` (equivalent to `try (.a.b)`).
        let mut step_opt = !is_paren && matches!(e, F::Index(_, _, false));
        loop {
            match self.peek() {
                Some(Tok::Field(name)) => {
                    let k = F::Lit(J::Str(name.as_str().into()));
                    self.i += 1;
                    e = F::Index(Box::new(e), Box::new(k), false);
                    step_opt = true;
                }
                Some(Tok::Dot) if matches!(self.t.get(self.i + 1), Some(Tok::Str(_)) | Some(Tok::Op("["))) => {
                    self.i += 1;
                    if let Some(Tok::Str(s)) = self.peek().cloned() {
                        self.i += 1;
                        e = F::Index(Box::new(e), Box::new(F::Lit(J::Str(s.into()))), false);
                        step_opt = true;
                    }
                }
                Some(Tok::Op("[")) => {
                    self.i += 1;
                    if self.is_op("]") {
                        self.i += 1;
                        e = F::Iterate(Box::new(e), false);
                    } else if self.is_op(":") {
                        self.i += 1;
                        let end = if self.is_op("]") { None } else { Some(Box::new(self.pipe()?)) };
                        self.expect("]")?;
                        e = F::Slice(Box::new(e), None, end, false);
                    } else {
                        let k = self.pipe()?;
                        if self.is_op(":") {
                            self.i += 1;
                            let end = if self.is_op("]") { None } else { Some(Box::new(self.pipe()?)) };
                            self.expect("]")?;
                            e = F::Slice(Box::new(e), Some(Box::new(k)), end, false);
                        } else {
                            self.expect("]")?;
                            e = F::Index(Box::new(e), Box::new(k), false);
                        }
                    }
                    step_opt = true;
                }
                Some(Tok::Op("?")) => {
                    self.i += 1;
                    if step_opt {
                        match &mut e {
                            F::Index(_, _, opt) | F::Iterate(_, opt) | F::Slice(_, _, _, opt) => *opt = true,
                            _ => e = F::Try(Box::new(e)),
                        }
                    } else {
                        e = F::Try(Box::new(e));
                    }
                    step_opt = false;
                }
                _ => break,
            }
        }
        Ok(e)
    }
    fn term(&mut self) -> Result<F, String> {
        if self.depth >= MAX_FILTER_DEPTH {
            return Err(format!("syntax error: filter nested too deeply (more than {} levels)", MAX_FILTER_DEPTH));
        }
        self.depth += 1;
        let r = self.term_inner();
        self.depth -= 1;
        r
    }
    fn parse_interp(&self, parts: Vec<StrPartTok>) -> Result<F, String> {
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            match p {
                StrPartTok::Lit(s) => out.push(StrPart::Lit(s.into())),
                StrPartTok::Expr(toks) => {
                    if toks.is_empty() {
                        return Err("syntax error: empty string interpolation".into());
                    }
                    let mut sub = P { t: toks, i: 0, depth: self.depth + 1 };
                    let f = sub.pipe()?;
                    if sub.peek().is_some() {
                        return Err(format!("syntax error: unexpected {}", sub.peek().unwrap()));
                    }
                    out.push(StrPart::Expr(f));
                }
            }
        }
        Ok(F::StrInterp(out))
    }
    fn term_inner(&mut self) -> Result<F, String> {
        let Some(t) = self.peek().cloned() else { return Err("syntax error: unexpected end of filter".into()) };
        self.i += 1;
        Ok(match t {
            Tok::Dot => {
                // `.` followed directly by a string: `."a"` or `."\(.a)"`
                if let Some(Tok::Str(s)) = self.peek().cloned() {
                    self.i += 1;
                    F::Index(Box::new(F::Identity), Box::new(F::Lit(J::Str(s.into()))), false)
                } else if let Some(Tok::Interp(parts)) = self.peek().cloned() {
                    self.i += 1;
                    let ke = self.parse_interp(parts)?;
                    F::Index(Box::new(F::Identity), Box::new(ke), false)
                } else {
                    F::Identity
                }
            }
            Tok::Recurse => F::Recurse,
            Tok::Field(name) => F::Index(Box::new(F::Identity), Box::new(F::Lit(J::Str(name.into()))), false),
            Tok::Format(name) => {
                if matches!(self.peek(), Some(Tok::Str(_) | Tok::Interp(_))) {
                    return unsupported(&format!("@{} string interpolation", name));
                }
                let fm = match name.as_str() {
                    "csv" => "csv",
                    "tsv" => "tsv",
                    "json" => "json",
                    "text" => "text",
                    "sh" => "sh",
                    "uri" => "uri",
                    "urid" => "urid",
                    "html" => "html",
                    "base64" => "base64",
                    "base64d" => "base64d",
                    _ => return unsupported(&format!("@{}", name)),
                };
                F::Format(fm)
            }
            Tok::Num(v, raw) => F::Lit(J::Num(v, Some(canonical_literal(&raw).into()))),
            Tok::Str(s) => F::Lit(J::Str(s.into())),
            Tok::Interp(parts) => self.parse_interp(parts)?,
            Tok::Var(v) => F::Var(v),
            Tok::Op("(") => {
                let e = self.pipe()?;
                self.expect(")")?;
                e
            }
            Tok::Op("[") => {
                if self.is_op("]") {
                    self.i += 1;
                    F::Collect(None)
                } else {
                    let e = self.pipe()?;
                    self.expect("]")?;
                    F::Collect(Some(Box::new(e)))
                }
            }
            Tok::Op("{") => {
                let mut items = vec![];
                if !self.is_op("}") {
                    loop {
                        let (k, short) = match self.peek().cloned() {
                            Some(Tok::Ident(n)) => {
                                self.i += 1;
                                (F::Lit(J::Str(n.into())), true)
                            }
                            Some(Tok::Str(s)) => {
                                self.i += 1;
                                (F::Lit(J::Str(s.into())), true)
                            }
                            Some(Tok::Interp(parts)) => {
                                self.i += 1;
                                (self.parse_interp(parts)?, false)
                            }
                            Some(Tok::Var(v)) => {
                                self.i += 1;
                                if self.is_op(":") {
                                    return unsupported("`$name: value` object keys");
                                }
                                items.push((F::Lit(J::Str(v.as_str().into())), F::Var(v)));
                                if self.is_op(",") {
                                    self.i += 1;
                                    continue;
                                }
                                break;
                            }
                            Some(Tok::Op("(")) => {
                                self.i += 1;
                                let e = self.pipe()?;
                                self.expect(")")?;
                                (e, false)
                            }
                            _ => return unsupported("this object key"),
                        };
                        let v = if self.is_op(":") {
                            self.i += 1;
                            self.objval()?
                        } else if short {
                            // `{a}` = `{a: .a}`
                            F::Index(Box::new(F::Identity), Box::new(k.clone()), false)
                        } else {
                            return Err("syntax error: expected `:`".into());
                        };
                        items.push((k, v));
                        if self.is_op(",") {
                            self.i += 1;
                            continue;
                        }
                        break;
                    }
                }
                self.expect("}")?;
                F::Object(items)
            }
            Tok::Ident(name) => match name.as_str() {
                "true" => F::Lit(J::Bool(true)),
                "false" => F::Lit(J::Bool(false)),
                "null" => F::Lit(J::Null),
                "if" => {
                    let mut branches: Vec<(F, F)> = Vec::new();
                    let cond = self.pipe()?;
                    self.expect_ident("then")?;
                    let th = self.pipe()?;
                    branches.push((cond, th));
                    while self.is_ident("elif") {
                        self.i += 1;
                        let ec = self.pipe()?;
                        self.expect_ident("then")?;
                        let et = self.pipe()?;
                        branches.push((ec, et));
                    }
                    let mut acc = if self.is_ident("else") {
                        self.i += 1;
                        self.pipe()?
                    } else {
                        F::Identity
                    };
                    self.expect_ident("end")?;
                    while let Some((c, t)) = branches.pop() {
                        acc = F::If(Box::new(c), Box::new(t), Box::new(acc));
                    }
                    acc
                }
                "reduce" => {
                    let expr = self.comma()?;
                    self.expect_ident("as")?;
                    let pat = self.bind_pat()?;
                    self.expect("(")?;
                    let init = self.pipe()?;
                    self.expect(";")?;
                    let upd = self.pipe()?;
                    self.expect(")")?;
                    F::Reduce(Box::new((expr, pat, init, upd)))
                }
                "foreach" => {
                    let expr = self.comma()?;
                    self.expect_ident("as")?;
                    let pat = self.bind_pat()?;
                    self.expect("(")?;
                    let init = self.pipe()?;
                    self.expect(";")?;
                    let upd = self.pipe()?;
                    let ext = if self.is_op(";") {
                        self.i += 1;
                        Some(self.pipe()?)
                    } else {
                        None
                    };
                    self.expect(")")?;
                    F::Foreach(Box::new((expr, pat, init, upd, ext)))
                }
                "break" => {
                    let lname = match self.peek().cloned() {
                        Some(Tok::Var(vn)) => {
                            self.i += 1;
                            vn
                        }
                        _ => return Err("syntax error: expected $label after `break`".into()),
                    };
                    F::Break(lname)
                }
                "try" => {
                    let body = self.alt()?;
                    let handler = if self.is_ident("catch") {
                        self.i += 1;
                        Some(Box::new(self.alt()?))
                    } else {
                        None
                    };
                    F::TryCatch(Box::new(body), handler)
                }
                "keys" | "keys_unsorted" | "length" | "not" | "empty" | "type" | "to_entries" | "from_entries"
                | "sort" | "unique" | "reverse" | "min" | "max"
                | "ascii_downcase" | "ascii_upcase" | "tonumber" | "tostring" | "toboolean" | "tojson" | "fromjson" | "values"
                | "numbers" | "strings" | "booleans" | "nulls" | "arrays" | "objects" | "iterables" | "scalars"
                | "floor" | "ceil" | "round" | "sqrt" | "cbrt" | "fabs" | "abs" | "trunc"
                | "log" | "log10" | "log2" | "exp" | "exp2" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan"
                | "isnan" | "isinfinite" | "isfinite" | "isnormal" | "nan" | "infinite"
                | "utf8bytelength" | "explode" | "implode" | "transpose" | "leaf_paths"
                | "ltrim" | "rtrim" | "trim"
                | "now" | "gmtime" | "mktime" | "todate" | "todateiso8601" | "fromdate" | "fromdateiso8601"
                | "halt" | "env" | "stderr" | "input" | "inputs" | "tostream" | "builtins" => {
                    if self.is_op("(") {
                        return Err(format!("unsupported: `{}` with arguments", name));
                    }
                    F::Call(o_static(&name), vec![])
                }
                "add" | "flatten" | "first" | "last" | "paths" | "error" | "combinations" | "halt_error" | "debug" => {
                    if self.is_op("(") {
                        self.i += 1;
                        let a = self.pipe()?;
                        if self.is_op(";") {
                            return unsupported("extra arguments");
                        }
                        self.expect(")")?;
                        F::Call(o_static(&name), vec![a])
                    } else {
                        F::Call(o_static(&name), vec![])
                    }
                }
                "any" | "all" | "recurse" => {
                    if self.is_op("(") {
                        self.i += 1;
                        let mut cargs = vec![self.pipe()?];
                        if self.is_op(";") {
                            self.i += 1;
                            cargs.push(self.pipe()?);
                        }
                        if self.is_op(";") {
                            return unsupported("extra arguments");
                        }
                        self.expect(")")?;
                        F::Call(o_static(&name), cargs)
                    } else {
                        F::Call(o_static(&name), vec![])
                    }
                }
                "select" | "map" | "map_values" | "has" | "in" | "del" | "with_entries"
                | "sort_by" | "group_by" | "unique_by" | "min_by" | "max_by"
                | "startswith" | "endswith" | "ltrimstr" | "rtrimstr" | "trimstr"
                | "join" | "contains" | "inside"
                | "index" | "rindex" | "indices"
                | "getpath" | "delpaths" | "path" | "walk" | "isempty" | "bsearch" | "repeat"
                | "pick" | "strftime" | "strptime" | "fromstream" => {
                    self.expect("(")?;
                    let a = self.pipe()?;
                    if self.is_op(";") {
                        return unsupported("extra arguments");
                    }
                    self.expect(")")?;
                    F::Call(o_static(&name), vec![a])
                }
                "nth" | "split" | "test" | "match" | "capture" | "scan" | "splits" | "IN" | "INDEX" => {
                    self.expect("(")?;
                    let mut cargs = vec![self.pipe()?];
                    if self.is_op(";") {
                        self.i += 1;
                        cargs.push(self.pipe()?);
                    }
                    if self.is_op(";") {
                        return unsupported("extra arguments");
                    }
                    self.expect(")")?;
                    F::Call(o_static(&name), cargs)
                }
                "setpath" | "limit" | "skip" | "while" | "until"
                | "pow" | "atan2" | "hypot" | "fmin" | "fmax" | "fmod" | "remainder" => {
                    self.expect("(")?;
                    let a = self.pipe()?;
                    self.expect(";")?;
                    let b = self.pipe()?;
                    if self.is_op(";") {
                        return unsupported("extra arguments");
                    }
                    self.expect(")")?;
                    F::Call(o_static(&name), vec![a, b])
                }
                "JOIN" => {
                    self.expect("(")?;
                    let mut cargs = vec![self.pipe()?];
                    while self.is_op(";") {
                        self.i += 1;
                        cargs.push(self.pipe()?);
                    }
                    self.expect(")")?;
                    if !(3..=4).contains(&cargs.len()) {
                        return Err("syntax error: `JOIN` expects 3 or 4 arguments".into());
                    }
                    F::Call("JOIN", cargs)
                }
                "sub" | "gsub" | "range" => {
                    self.expect("(")?;
                    let a = self.pipe()?;
                    let mut cargs = vec![a];
                    if self.is_op(";") {
                        self.i += 1;
                        cargs.push(self.pipe()?);
                    }
                    if self.is_op(";") {
                        self.i += 1;
                        cargs.push(self.pipe()?);
                    }
                    if self.is_op(";") {
                        return unsupported("extra arguments");
                    }
                    self.expect(")")?;
                    if (name == "sub" || name == "gsub") && cargs.len() < 2 {
                        return Err(format!("syntax error: `{}` expects at least 2 arguments", name));
                    }
                    F::Call(o_static(&name), cargs)
                }
                other => return Err(unsupported_tok(other)),
            },
            Tok::Op(o) => return Err(format!("syntax error: unexpected `{}`", o)),
        })
    }
    fn bind_pat(&mut self) -> Result<BindPat, String> {
        match self.peek().cloned() {
            Some(Tok::Var(vn)) => {
                self.i += 1;
                Ok(BindPat::Var(vn))
            }
            Some(Tok::Op(o)) if o == "[" => {
                self.i += 1;
                let mut pats = Vec::new();
                if !self.is_op("]") {
                    loop {
                        pats.push(self.bind_pat()?);
                        if self.is_op(",") {
                            self.i += 1;
                        } else {
                            break;
                        }
                    }
                }
                self.expect("]")?;
                Ok(BindPat::Arr(pats))
            }
            Some(Tok::Op(o)) if o == "{" => {
                self.i += 1;
                let mut entries = Vec::new();
                if !self.is_op("}") {
                    loop {
                        match self.peek().cloned() {
                            Some(Tok::Var(vn)) => {
                                self.i += 1;
                                if self.is_op(":") {
                                    self.i += 1;
                                    let sub = self.bind_pat()?;
                                    entries.push(ObjBindEntry {
                                        key: vn.clone(),
                                        bind_key_var: Some(vn),
                                        pat: sub,
                                    });
                                } else {
                                    entries.push(ObjBindEntry {
                                        key: vn.clone(),
                                        bind_key_var: None,
                                        pat: BindPat::Var(vn),
                                    });
                                }
                            }
                            Some(Tok::Ident(k)) | Some(Tok::Str(k)) => {
                                self.i += 1;
                                self.expect(":")?;
                                let sub = self.bind_pat()?;
                                entries.push(ObjBindEntry { key: k, bind_key_var: None, pat: sub });
                            }
                            _ => return unsupported("destructuring `as` pattern"),
                        }
                        if self.is_op(",") {
                            self.i += 1;
                        } else {
                            break;
                        }
                    }
                }
                self.expect("}")?;
                Ok(BindPat::Obj(entries))
            }
            _ => unsupported("destructuring `as` pattern"),
        }
    }
    /// An object value: like jq, `{a: 1, b: 2}` stops at `,`, so values are "alt" expressions
    /// (pipes need parentheses).
    fn objval(&mut self) -> Result<F, String> {
        let mut parts = vec![self.alt()?];
        while self.is_op("|") {
            self.i += 1;
            parts.push(self.alt()?);
        }
        let mut f = parts.pop().expect("one part");
        while let Some(l) = parts.pop() {
            f = F::Pipe(Box::new(l), Box::new(f));
        }
        Ok(f)
    }
}

fn o_static(s: &str) -> &'static str {
    const ALL: &[&str] = &[
        "|=", "=", "+=", "-=", "*=", "/=", "%=", "//=", "==", "!=", "<=", ">=", "<", ">",
        "keys", "keys_unsorted", "length", "not", "empty", "type", "add", "select", "map", "map_values", "has", "in", "del",
        "to_entries", "from_entries", "with_entries",
        "sort", "sort_by", "group_by", "unique", "unique_by", "reverse", "min", "max", "min_by", "max_by",
        "flatten", "any", "all", "first", "last", "nth", "values",
        "numbers", "strings", "booleans", "nulls", "arrays", "objects", "iterables", "scalars",
        "ascii_downcase", "ascii_upcase", "tonumber", "tostring", "toboolean", "tojson", "fromjson",
        "startswith", "endswith", "ltrimstr", "rtrimstr", "trimstr", "split", "join", "contains", "inside",
        "index", "rindex", "indices", "floor", "ceil", "round", "sqrt", "cbrt", "fabs", "abs", "trunc",
        "log", "log10", "log2", "exp", "exp2", "sin", "cos", "tan", "asin", "acos", "atan",
        "pow", "atan2", "hypot", "fmin", "fmax", "fmod", "remainder",
        "isnan", "isinfinite", "isfinite", "isnormal", "nan", "infinite",
        "utf8bytelength", "explode", "implode", "transpose", "ltrim", "rtrim", "trim",
        "path", "paths", "leaf_paths", "getpath", "setpath", "delpaths", "walk",
        "limit", "skip", "isempty", "while", "until", "error", "range",
        "bsearch", "combinations", "repeat", "recurse", "pick",
        "now", "gmtime", "mktime", "todate", "todateiso8601", "fromdate", "fromdateiso8601", "strftime", "strptime",
        "halt", "halt_error", "IN", "INDEX", "JOIN", "env", "debug", "stderr", "input", "inputs",
        "tostream", "fromstream", "builtins",
        "test", "match", "capture", "sub", "gsub", "scan", "splits",
    ];
    ALL.iter().find(|x| **x == s).copied().unwrap_or("?")
}

fn compile(src: &str) -> Result<F, String> {
    let toks = lex(src)?;
    if toks.len() > MAX_FILTER_TOKENS {
        return Err(format!("syntax error: filter too long (more than {} tokens)", MAX_FILTER_TOKENS));
    }
    if toks.is_empty() {
        return Ok(F::Identity);
    }
    let mut p = P { t: toks, i: 0, depth: 0 };
    let f = p.pipe()?;
    if p.i < p.t.len() {
        return Err(format!("syntax error: unexpected {}", p.t[p.i]));
    }
    Ok(f)
}

// ------------------------------------------------------------------ evaluation

struct Env {
    vars: Vec<(String, J)>,
    env_vars: Option<Rc<Vec<(String, String)>>>,
    stderr_fd: Option<std::sync::Arc<std::fs::File>>,
    inputs: Option<Rc<std::cell::RefCell<std::collections::VecDeque<J>>>>,
}

impl Env {
    fn child(&self) -> Self {
        Env {
            vars: self.vars.clone(),
            env_vars: self.env_vars.clone(),
            stderr_fd: self.stderr_fd.clone(),
            inputs: self.inputs.clone(),
        }
    }
    fn write_err(&self, bytes: &[u8]) {
        use std::io::Write;
        if let Some(f) = &self.stderr_fd {
            let _ = (&**f).write_all(bytes);
        } else {
            let _ = std::io::stderr().write_all(bytes);
        }
    }
    fn env_obj(&self) -> J {
        let o: Vec<(Rc<str>, J)> = match &self.env_vars {
            Some(ev) => ev
                .iter()
                .map(|(k, v)| (Rc::from(k.as_str()), J::Str(v.as_str().into())))
                .collect(),
            None => std::env::vars()
                .map(|(k, v)| (Rc::from(k.as_str()), J::Str(v.into())))
                .collect(),
        };
        J::Obj(Rc::new(JObj::from_vec(o)))
    }
}

fn index(v: &J, k: &J) -> Result<J, String> {
    match (v, k) {
        (J::Obj(_), J::Str(s)) => Ok(v.get(s).cloned().unwrap_or(J::Null)),
        (J::Null, J::Str(_)) | (J::Null, J::Num(..)) | (J::Null, J::Null) => Ok(J::Null),
        (J::Arr(a), J::Num(n, _)) => {
            if n.is_nan() {
                return Ok(J::Null);
            }
            let n = n.floor();
            let i = if n < 0.0 { a.len() as f64 + n } else { n };
            if i < 0.0 || i >= a.len() as f64 {
                Ok(J::Null)
            } else {
                Ok(a[i as usize].clone())
            }
        }
        (_, J::Str(s)) => Err(format!("Cannot index {} with string \"{}\"", v.kind(), s)),
        _ => Err(format!("Cannot index {} with {}", v.kind(), k.kind())),
    }
}

fn merge_obj_recursive(a: &JObj, b: &JObj, depth: usize) -> Result<JObj, String> {
    if depth > MAX_EVAL_DEPTH as usize {
        return Err(format!("filter nested too deeply when evaluated (more than {} levels)", MAX_EVAL_DEPTH));
    }
    let mut m = a.clone();
    for (k, v) in b.iter() {
        let merged = match (m.get(k), v) {
            (Some(J::Obj(ax)), J::Obj(by)) => J::Obj(Rc::new(merge_obj_recursive(ax, by, depth + 1)?)),
            _ => v.clone(),
        };
        m.insert(k.clone(), merged);
    }
    Ok(m)
}

fn arith(o: &str, a: &J, b: &J) -> Result<J, String> {
    let bad = |verb: &str| -> Result<J, String> {
        Err(format!("{} ({}) and {} ({}) cannot be {}", a.kind(), short(a), b.kind(), short(b), verb))
    };
    match o {
        "+" => match (a, b) {
            (J::Null, x) | (x, J::Null) => Ok(x.clone()),
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x + y)),
            (J::Str(x), J::Str(y)) => {
                let mut s = String::with_capacity(x.len() + y.len());
                s.push_str(x);
                s.push_str(y);
                Ok(J::Str(s.into()))
            }
            (J::Arr(x), J::Arr(y)) => Ok(J::Arr(Rc::new(x.iter().chain(y.iter()).cloned().collect()))),
            (J::Obj(x), J::Obj(y)) => {
                let mut m = (**x).clone();
                for (k, v) in y.iter() {
                    m.insert(k.clone(), v.clone());
                }
                Ok(J::Obj(Rc::new(m)))
            }
            _ => bad("added"),
        },
        "-" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x - y)),
            (J::Arr(x), J::Arr(y)) => Ok(J::Arr(Rc::new(x.iter().filter(|e| !y.iter().any(|f| cmp(e, f).is_eq())).cloned().collect()))),
            _ => bad("subtracted"),
        },
        "*" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => Ok(J::num(x * y)),
            (J::Obj(x), J::Obj(y)) => Ok(J::Obj(Rc::new(merge_obj_recursive(x, y, 0)?))),
            (J::Str(s), J::Num(n, _)) | (J::Num(n, _), J::Str(s)) => {
                const MAX_STR_MUL_BYTES: usize = 64 * 1024 * 1024;
                if *n <= 0.0 || n.is_nan() {
                    Ok(J::Null)
                } else if !n.is_finite() || *n > MAX_STR_MUL_BYTES as f64 {
                    Err("String repeat result too large".into())
                } else {
                    let k = if *n < 1.0 { 1 } else { *n as usize };
                    if s.len().saturating_mul(k) > MAX_STR_MUL_BYTES {
                        return Err("String repeat result too large".into());
                    }
                    Ok(J::Str(s.repeat(k).into()))
                }
            }
            _ => bad("multiplied"),
        },
        "/" => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => {
                if *y == 0.0 {
                    return bad("divided because the divisor is zero");
                }
                Ok(J::num(x / y))
            }
            (J::Str(x), J::Str(y)) => {
                let parts: Vec<J> = if x.is_empty() {
                    vec![]
                } else if y.is_empty() {
                    x.chars().map(|c| J::Str(c.to_string().into())).collect()
                } else {
                    x.split(&**y).map(|p| J::Str(p.into())).collect()
                };
                Ok(J::Arr(Rc::new(parts)))
            }
            _ => bad("divided"),
        },
        _ => match (a, b) {
            (J::Num(x, _), J::Num(y, _)) => {
                if x.is_nan() || y.is_nan() {
                    return Ok(J::num(f64::NAN));
                }
                let yi = y.trunc();
                if yi == 0.0 {
                    return bad("divided because the divisor is zero");
                }
                let xi = x.trunc();
                let r = if xi.is_finite() && yi.is_finite() && xi.abs() < 1e38 && yi.abs() < 1e38 {
                    ((xi as i128) % (yi as i128)) as f64
                } else {
                    xi % yi
                };
                Ok(J::num(r))
            }
            _ => bad("divided"),
        },
    }
}

/// Short rendering of a value for error messages (jq truncates long ones).
fn short(v: &J) -> String {
    let mut s = String::new();
    dump(&mut s, v, None, 0, false);
    if s.len() > 11 {
        let mut end = 10;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("...");
    }
    s
}

fn length(v: &J) -> Result<J, String> {
    Ok(match v {
        J::Null => J::num(0.0),
        J::Bool(_) => return Err(format!("boolean ({}) has no length", short(v))),
        J::Num(x, l) => {
            if *x < 0.0 {
                J::num(-x)
            } else {
                J::Num(*x, l.clone())
            }
        }
        J::Str(s) => J::num(s.chars().count() as f64),
        J::Arr(a) => J::num(a.len() as f64),
        J::Obj(o) => J::num(o.len() as f64),
    })
}

/// A runtime error. `pass` counts the `?` / try layers it has to go through untouched: an error
/// raised *after* a `?` in the pipeline (by a later filter) is not that `?`'s business.
struct JE {
    msg: String,
    pass: u32,
    val: Option<J>,
}

impl From<String> for JE {
    fn from(msg: String) -> JE {
        JE { msg, pass: 0, val: None }
    }
}

type R = Result<(), JE>;

fn collect(f: &F, v: &J, env: &Env) -> Result<Vec<J>, JE> {
    let mut acc = vec![];
    eval(f, v, env, &mut |x| {
        acc.push(x);
        Ok(())
    })?;
    Ok(acc)
}

thread_local! {
    static ENTRY_KEYS: (Rc<str>, Rc<str>) = (Rc::from("key"), Rc::from("value"));
}

/// jq 1.7: `[keys_unsorted[] as $k | {key: $k, value: .[$k]}]`
fn to_entries(v: &J) -> Result<J, JE> {
    let (kk, kv) = ENTRY_KEYS.with(|p| (Rc::clone(&p.0), Rc::clone(&p.1)));
    let ent = |k: J, val: J| {
        J::Obj(Rc::new(JObj::from_vec(vec![(Rc::clone(&kk), k), (Rc::clone(&kv), val)])))
    };
    match v {
        J::Obj(o) => {
            let mut out = Vec::with_capacity(o.len());
            for (k, x) in o.iter() {
                out.push(ent(J::Str(Rc::clone(k)), x.clone()));
            }
            Ok(J::Arr(Rc::new(out)))
        }
        J::Arr(a) => {
            let mut out = Vec::with_capacity(a.len());
            for (i, x) in a.iter().enumerate() {
                out.push(ent(J::num(i as f64), x.clone()));
            }
            Ok(J::Arr(Rc::new(out)))
        }
        _ => Err(format!("{} ({}) has no keys", v.kind(), short(v)).into()),
    }
}

/// jq 1.7 (`src/builtin.jq`): each entry becomes `{(.key // .Key // .name // .Name): (if has("value") then .value else .Value end)}`,
/// later keys win; the key must be a string ("Cannot use number (1) as object key").
fn from_entries_slice(items: &[J]) -> Result<J, JE> {
    let mut m = JObj::with_capacity(items.len());
    for x in items {
        let (ks, val): (Rc<str>, J) = match x {
            J::Obj(o) => {
                let mut key_ref: Option<&J> = None;
                for k in ["key", "Key", "name", "Name"] {
                    if let Some(kv) = o.get(k) {
                        key_ref = Some(kv);
                        if kv.truthy() {
                            break;
                        }
                    } else {
                        key_ref = None;
                    }
                }
                let ks = match key_ref {
                    Some(J::Str(s)) => Rc::clone(s),
                    Some(other) => return Err(format!("Cannot use {} ({}) as object key", other.kind(), short(other)).into()),
                    None => return Err("Cannot use null (null) as object key".to_string().into()),
                };
                let val = o.get("value").or_else(|| o.get("Value")).cloned().unwrap_or(J::Null);
                (ks, val)
            }
            J::Null => return Err("Cannot use null (null) as object key".to_string().into()),
            _ => return Err(format!("Cannot index {} with string \"key\"", x.kind()).into()),
        };
        m.insert(ks, val);
    }
    Ok(J::Obj(Rc::new(m)))
}

fn from_entries(v: &J) -> Result<J, JE> {
    match v {
        J::Arr(a) => from_entries_slice(a),
        _ => {
            let owned = iter_items(v)?;
            from_entries_slice(&owned)
        }
    }
}

fn cmp_key_vecs(a: &[J], b: &[J]) -> std::cmp::Ordering {
    for (p, q) in a.iter().zip(b.iter()) {
        let c = cmp(p, q);
        if !c.is_eq() {
            return c;
        }
    }
    a.len().cmp(&b.len())
}

fn jq_flatten(items: &[J], depth: Option<usize>, guard: usize, out: &mut Vec<J>) -> Result<(), JE> {
    if guard > MAX_EVAL_DEPTH as usize {
        return Err("flatten nested too deeply".to_string().into());
    }
    if depth == Some(0) {
        out.extend_from_slice(items);
        return Ok(());
    }
    for x in items {
        if let J::Arr(sub) = x {
            jq_flatten(sub, depth.map(|d| d - 1), guard + 1, out)?;
        } else {
            out.push(x.clone());
        }
    }
    Ok(())
}

fn jq_contains_rec(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Str(sa), J::Str(sb)) => sa.contains(sb.as_ref()),
        (J::Arr(aa), J::Arr(ab)) => ab.iter().all(|y| aa.iter().any(|x| jq_contains_rec(x, y))),
        (J::Obj(oa), J::Obj(ob)) => ob.iter().all(|(k, vb)| oa.get(k).is_some_and(|va| jq_contains_rec(va, vb))),
        _ if a.rank() == b.rank() => cmp(a, b).is_eq(),
        _ => false,
    }
}

fn jq_contains(a: &J, b: &J) -> Result<bool, JE> {
    if a.rank() != b.rank() {
        return Err(format!("{} ({}) and {} ({}) cannot have their containment checked", a.kind(), short(a), b.kind(), short(b)).into());
    }
    Ok(jq_contains_rec(a, b))
}

fn iter_items(v: &J) -> Result<Vec<J>, JE> {
    match v {
        J::Arr(a) => Ok(a.to_vec()),
        J::Obj(o) => Ok(o.iter().map(|(_, x)| x.clone()).collect()),
        _ => Err(format!("Cannot iterate over {}{}", v.kind(), if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }).into()),
    }
}

/// Run filter `f` on input `v`, handing each output to `out` as it is produced (so outputs made
/// before an error are still printed, like jq's generators).
#[inline]
fn eval_leaf_ref<'a>(f: &'a F, v: &'a J) -> Option<&'a J> {
    const J_NULL: &J = &J::Null;
    match f {
        F::Identity => Some(v),
        F::Lit(j) => Some(j),
        F::Index(t, k, _opt) if matches!(**t, F::Identity) => {
            if let F::Lit(J::Str(ks)) = &**k {
                match v {
                    J::Obj(o) => Some(o.get(ks).unwrap_or(J_NULL)),
                    J::Null => Some(J_NULL),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

#[inline]
fn eval_bin_fast(o: &'static str, a: &F, b: &F, v: &J) -> Option<Result<J, JE>> {
    let l = eval_leaf_ref(a, v)?;
    let r = eval_leaf_ref(b, v)?;
    Some(match o {
        "==" => Ok(J::Bool(cmp(l, r).is_eq())),
        "!=" => Ok(J::Bool(!cmp(l, r).is_eq())),
        "<" => Ok(J::Bool(cmp(l, r).is_lt())),
        "<=" => Ok(J::Bool(cmp(l, r).is_le())),
        ">" => Ok(J::Bool(cmp(l, r).is_gt())),
        ">=" => Ok(J::Bool(cmp(l, r).is_ge())),
        _ => arith(o, l, r).map_err(JE::from),
    })
}

#[inline]
fn eval_pred_fast(f: &F, v: &J) -> Option<Result<bool, JE>> {
    match f {
        F::And(a, b) => match eval_pred_fast(a, v)? {
            Ok(false) => Some(Ok(false)),
            Ok(true) => eval_pred_fast(b, v),
            Err(e) => Some(Err(e)),
        },
        F::Or(a, b) => match eval_pred_fast(a, v)? {
            Ok(true) => Some(Ok(true)),
            Ok(false) => eval_pred_fast(b, v),
            Err(e) => Some(Err(e)),
        },
        F::Pipe(a, b) if matches!(&**b, F::Call("not", args) if args.is_empty()) => {
            match eval_pred_fast(a, v)? {
                Ok(r) => Some(Ok(!r)),
                Err(e) => Some(Err(e)),
            }
        }
        F::Bin(o, a, b) => Some(eval_bin_fast(o, a, b, v)?.map(|j| j.truthy())),
        _ => eval_leaf_ref(f, v).map(|j| Ok(j.truthy())),
    }
}

fn eval(f: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    // Leaf and simple single-output filters cannot recurse: short-circuit before TLS depth tracking and Vec allocation.
    match f {
        F::Identity => return out(v.clone()),
        F::Lit(j) => return out(j.clone()),
        F::Index(t, k, opt) if matches!(**t, F::Identity) => {
            if let F::Lit(kv) = &**k {
                return match index(v, kv) {
                    Ok(val) => out(val),
                    Err(_) if *opt => Ok(()),
                    Err(e) => Err(e.into()),
                };
            }
        }
        F::Bin(o, a, b) => {
            if let Some(res) = eval_bin_fast(o, a, b, v) {
                return out(res?);
            }
        }
        F::Call("select", args) if args.len() == 1 => {
            if let Some(res) = eval_pred_fast(&args[0], v) {
                return if res? { out(v.clone()) } else { Ok(()) };
            }
        }
        F::Pipe(a, b) => {
            if let F::Call("select", args) = &**a {
                if args.len() == 1 {
                    if let Some(res) = eval_pred_fast(&args[0], v) {
                        return if res? { eval(b, v, env, out) } else { Ok(()) };
                    }
                }
            }
            // Fused `map(f) | add` and `[src[] | select(pred) | proj] | add` on arrays:
            // accumulates numbers directly without allocating a temporary `Vec<J>` / `Rc<Vec<J>>`.
            if let F::Call("add", aargs) = &**b {
                if aargs.is_empty() {
                    let fused_plan: Option<(&J, Option<&F>, &F)> = match &**a {
                        F::Call("map", margs) if margs.len() == 1 => {
                            if matches!(v, J::Arr(_)) {
                                let (pred_opt, proj): (Option<&F>, &F) = match &margs[0] {
                                    F::Pipe(pa, pb) => match &**pa {
                                        F::Call("select", sargs) if sargs.len() == 1 => (Some(&sargs[0]), &**pb),
                                        _ => (None, &margs[0]),
                                    },
                                    other => (None, other),
                                };
                                Some((v, pred_opt, proj))
                            } else {
                                None
                            }
                        }
                        F::Collect(Some(inner)) => match &**inner {
                            F::Iterate(src, false) => eval_leaf_ref(src, v)
                                .filter(|t| matches!(t, J::Arr(_)))
                                .map(|t| (t, None, &F::Identity)),
                            F::Pipe(iter_f, body) => {
                                if let F::Iterate(src, false) = &**iter_f {
                                    eval_leaf_ref(src, v).filter(|t| matches!(t, J::Arr(_))).map(|t| {
                                        let (pred_opt, proj): (Option<&F>, &F) = match &**body {
                                            F::Pipe(pa, pb) => match &**pa {
                                                F::Call("select", sargs) if sargs.len() == 1 => (Some(&sargs[0]), &**pb),
                                                _ => (None, &**body),
                                            },
                                            other => (None, other),
                                        };
                                        (t, pred_opt, proj)
                                    })
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some((J::Arr(arr), pred_opt, proj)) = fused_plan {
                        let mut sum = 0.0f64;
                        let mut any_num = false;
                        let mut acc: Option<J> = None;
                        let mut fast_ok = true;
                        for x in arr.iter() {
                            if let Some(pred) = pred_opt {
                                match eval_pred_fast(pred, x) {
                                    Some(Ok(true)) => {}
                                    Some(Ok(false)) => continue,
                                    Some(Err(e)) => return Err(e),
                                    None => {
                                        fast_ok = false;
                                        break;
                                    }
                                }
                            }
                            let Some(val) = eval_leaf_ref(proj, x) else {
                                fast_ok = false;
                                break;
                            };
                            match val {
                                J::Null => {}
                                J::Num(n, _) if acc.is_none() => {
                                    sum += *n;
                                    any_num = true;
                                }
                                other => {
                                    let base = acc.take().unwrap_or_else(|| if any_num { J::num(sum) } else { J::Null });
                                    acc = Some(arith("+", &base, other)?);
                                    any_num = false;
                                }
                            }
                        }
                        if fast_ok {
                            let res = match acc {
                                Some(j) => j,
                                None if any_num => J::num(sum),
                                None => J::Null,
                            };
                            return out(res);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    // every nested filter (and every stage of a pipe, which runs inside the one before it) is a
    // native stack frame: cap them so a long pipeline cannot overflow the stack
    let d = EVAL_DEPTH.with(|c| {
        let d = c.get() + 1;
        c.set(d);
        d
    });
    let r = if d > MAX_EVAL_DEPTH {
        Err(JE::from(format!("filter nested too deeply when evaluated (more than {} levels)", MAX_EVAL_DEPTH)))
    } else {
        eval_inner(f, v, env, out)
    };
    EVAL_DEPTH.with(|c| c.set(d - 1));
    r
}

fn extract_entry_key_allowlist(f: &F, keys: &mut Vec<Rc<str>>) -> bool {
    match f {
        F::Bin("==", a, b) => {
            fn eq_key<'a>(x: &'a F, y: &'a F) -> Option<&'a Rc<str>> {
                if let F::Index(t, k, false) = x {
                    if matches!(**t, F::Identity) && matches!(&**k, F::Lit(J::Str(ks)) if ks.as_ref() == "key") {
                        if let F::Lit(J::Str(val)) = y {
                            return Some(val);
                        }
                    }
                }
                None
            }
            let Some(ks) = eq_key(a, b).or_else(|| eq_key(b, a)) else {
                return false;
            };
            if !keys.iter().any(|p| p.as_ref() == ks.as_ref()) {
                if keys.len() >= 16 {
                    return false;
                }
                keys.push(Rc::clone(ks));
            }
            true
        }
        F::Or(a, b) => extract_entry_key_allowlist(a, keys) && extract_entry_key_allowlist(b, keys),
        _ => false,
    }
}

#[inline(never)]
fn try_eval_entries_select(v: &J, pred: &F, env: &Env, out: &mut dyn FnMut(J) -> R) -> Option<R> {
    let J::Obj(o) = v else {
        return None;
    };
    let mut allow = Vec::new();
    if extract_entry_key_allowlist(pred, &mut allow) {
        let mut kept = JObj::with_capacity(allow.len().min(o.len()));
        for (k, val) in o.iter() {
            if allow.iter().any(|a| a.as_ref() == k.as_ref()) {
                kept.insert(Rc::clone(k), val.clone());
            }
        }
        return Some(out(J::Obj(Rc::new(kept))));
    }
    let key_rc: Rc<str> = Rc::from("key");
    let val_rc: Rc<str> = Rc::from("value");
    let mut kept = JObj::default();
    for (k, val) in o.iter() {
        let mut entry = JObj::with_capacity(2);
        entry.insert(Rc::clone(&key_rc), J::Str(Rc::clone(k)));
        entry.insert(Rc::clone(&val_rc), val.clone());
        let ej = J::Obj(Rc::new(entry));
        let mut keep = false;
        if let Err(e) = eval(pred, &ej, env, &mut |c| {
            if c.truthy() {
                keep = true;
            }
            Ok(())
        }) {
            return Some(Err(e));
        }
        if keep {
            kept.insert(Rc::clone(k), val.clone());
        }
    }
    Some(out(J::Obj(Rc::new(kept))))
}

#[inline(never)]
fn eval_reduce_fast(
    expr: &F,
    var: &str,
    init: &F,
    upd: &F,
    v: &J,
    out: &mut dyn FnMut(J) -> R,
) -> Option<R> {
    let J::Arr(arr) = v else {
        return None;
    };
    let pred_opt: Option<&F> = match expr {
        F::Iterate(b, false) if matches!(**b, F::Identity) => None,
        F::Pipe(a, b) if matches!(&**a, F::Iterate(ib, false) if matches!(**ib, F::Identity)) => {
            match &**b {
                F::Call("select", sargs) if sargs.len() == 1 => Some(&sargs[0]),
                _ => return None,
            }
        }
        _ => return None,
    };
    fn extract_var_field<'a>(f: &'a F, var: &str) -> Option<&'a str> {
        if let F::Index(t, k, _) = f {
            if matches!(&**t, F::Var(vn) if vn == var) {
                if let F::Lit(J::Str(ks)) = &**k {
                    return Some(ks.as_ref());
                }
            }
        }
        None
    }
    enum RhsNum<'a> {
        Const(f64),
        Field(&'a str),
    }
    fn parse_rhs_num<'a>(f: &'a F, var: &str) -> Option<RhsNum<'a>> {
        match f {
            F::Lit(J::Num(c, _)) => Some(RhsNum::Const(*c)),
            other => extract_var_field(other, var).map(RhsNum::Field),
        }
    }
    // Pattern 1: scalar numeric accumulation (`0; . + $x.ms` or `0; . + 1` or `100; . - $x.ms`)
    if let F::Lit(init_j @ J::Num(init_n, _)) = init {
        if let F::Bin(op @ ("+" | "-"), lhs, rhs) = upd {
            if matches!(**lhs, F::Identity) {
                if let Some(rhs_num) = parse_rhs_num(rhs, var) {
                    let mut acc = *init_n;
                    let mut touched = false;
                    for item in arr.iter() {
                        if let Some(pred) = pred_opt {
                            match eval_pred_fast(pred, item) {
                                Some(Ok(true)) => {}
                                Some(Ok(false)) => continue,
                                _ => return None,
                            }
                        }
                        let d = match rhs_num {
                            RhsNum::Const(c) => c,
                            RhsNum::Field(fk) => match item {
                                J::Obj(o) => match o.get(fk) {
                                    Some(J::Num(n, _)) => *n,
                                    None | Some(J::Null) if *op == "+" => 0.0,
                                    _ => return None,
                                },
                                J::Null if *op == "+" => 0.0,
                                _ => return None,
                            },
                        };
                        if *op == "+" {
                            acc += d;
                        } else {
                            acc -= d;
                        }
                        touched = true;
                    }
                    return Some(out(if touched { J::num(acc) } else { init_j.clone() }));
                }
            }
        }
    }
    // Pattern 2: object tally / group-sum (`{}; .[$x.svc] += 1` or `{}; .[$x.svc] += $x.ms`)
    if let F::Object(items) = init {
        if items.is_empty() {
            if let F::Update("+=", lhs, rhs) = upd {
                if let F::Index(base, key_expr, false) = &**lhs {
                    if matches!(**base, F::Identity) {
                        if let (Some(key_field), Some(rhs_num)) =
                            (extract_var_field(key_expr, var), parse_rhs_num(rhs, var))
                        {
                            let mut obj = JObj::default();
                            for item in arr.iter() {
                                if let Some(pred) = pred_opt {
                                    match eval_pred_fast(pred, item) {
                                        Some(Ok(true)) => {}
                                        Some(Ok(false)) => continue,
                                        _ => return None,
                                    }
                                }
                                let J::Obj(o) = item else {
                                    return None;
                                };
                                let Some(J::Str(ks)) = o.get(key_field) else {
                                    return None;
                                };
                                let delta = match rhs_num {
                                    RhsNum::Const(c) => c,
                                    RhsNum::Field(vf) => match o.get(vf) {
                                        Some(J::Num(n, _)) => *n,
                                        _ => return None,
                                    },
                                };
                                if let Some(slot) = obj.get_mut(ks.as_ref()) {
                                    if let J::Num(cur, raw) = slot {
                                        *cur += delta;
                                        *raw = None;
                                    } else {
                                        return None;
                                    }
                                } else {
                                    obj.insert(Rc::clone(ks), J::Num(delta, None));
                                }
                            }
                            return Some(out(J::Obj(Rc::new(obj))));
                        }
                    }
                }
            }
        }
    }
    None
}

fn set_env_var(env: &mut Env, name: &str, val: J) {
    if let Some(slot) = env.vars.iter_mut().find(|(k, _)| k == name) {
        slot.1 = val;
    } else {
        env.vars.push((name.to_string(), val));
    }
}

fn bind_pat_into(pat: &BindPat, val: &J, env: &mut Env) -> Result<(), JE> {
    match pat {
        BindPat::Var(n) => {
            set_env_var(env, n, val.clone());
            Ok(())
        }
        BindPat::Arr(ps) => match val {
            J::Arr(a) => {
                for (idx, sub) in ps.iter().enumerate() {
                    let elem = a.get(idx).unwrap_or(&J::Null);
                    bind_pat_into(sub, elem, env)?;
                }
                Ok(())
            }
            J::Null => {
                for sub in ps {
                    bind_pat_into(sub, &J::Null, env)?;
                }
                Ok(())
            }
            _ => Err(format!("Cannot index {} with number", val.kind()).into()),
        },
        BindPat::Obj(entries) => match val {
            J::Obj(_) => {
                for e in entries {
                    let elem = val.get(&e.key).unwrap_or(&J::Null);
                    if let Some(kv) = &e.bind_key_var {
                        set_env_var(env, kv, elem.clone());
                    }
                    bind_pat_into(&e.pat, elem, env)?;
                }
                Ok(())
            }
            J::Null => {
                for e in entries {
                    if let Some(kv) = &e.bind_key_var {
                        set_env_var(env, kv, J::Null);
                    }
                    bind_pat_into(&e.pat, &J::Null, env)?;
                }
                Ok(())
            }
            _ => Err(format!("Cannot index {} with string", val.kind()).into()),
        },
    }
}

fn eval_inner(f: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    match f {
        F::Identity => out(v.clone()),
        F::Recurse => eval_recurse(v, 0, out),
        F::Bind(bx) => {
            let (expr, pat, body) = &**bx;
            eval(expr, v, env, &mut |bv| {
                let mut child = env.child();
                bind_pat_into(pat, &bv, &mut child)?;
                eval(body, v, &child, out)
            })
        }
        F::Reduce(bx) => {
            let (expr, pat, init, upd) = &**bx;
            if let Some(var) = pat.as_simple_var() {
                if let Some(res) = eval_reduce_fast(expr, var, init, upd, v, out) {
                    return res;
                }
            }
            eval(init, v, env, &mut |mut acc| {
                let mut child = env.child();
                let simple_slot = pat.as_simple_var().map(|var| {
                    match child.vars.iter().position(|(k, _)| k == var) {
                        Some(idx) => idx,
                        None => {
                            child.vars.push((var.to_string(), J::Null));
                            child.vars.len() - 1
                        }
                    }
                });
                eval(expr, v, env, &mut |item| {
                    if let Some(slot_idx) = simple_slot {
                        child.vars[slot_idx].1 = item;
                    } else {
                        bind_pat_into(pat, &item, &mut child)?;
                    }
                    let mut next_acc: Option<J> = None;
                    eval(upd, &acc, &child, &mut |u| {
                        next_acc = Some(u);
                        Ok(())
                    })?;
                    if let Some(na) = next_acc {
                        acc = na;
                    }
                    Ok(())
                })?;
                out(acc)
            })
        }
        F::Foreach(bx) => {
            let (expr, pat, init, upd, ext) = &**bx;
            eval(init, v, env, &mut |mut acc| {
                let mut child = env.child();
                let simple_slot = pat.as_simple_var().map(|var| {
                    match child.vars.iter().position(|(k, _)| k == var) {
                        Some(idx) => idx,
                        None => {
                            child.vars.push((var.to_string(), J::Null));
                            child.vars.len() - 1
                        }
                    }
                });
                eval(expr, v, env, &mut |bv| {
                    if let Some(slot_idx) = simple_slot {
                        child.vars[slot_idx].1 = bv;
                    } else {
                        bind_pat_into(pat, &bv, &mut child)?;
                    }
                    let nexts = collect(upd, &acc, &child)?;
                    for nv in nexts {
                        acc = nv;
                        if let Some(ex) = ext {
                            eval(ex, &acc, &child, out)?;
                        } else {
                            out(acc.clone())?;
                        }
                    }
                    Ok(())
                })
            })
        }
        F::Label(lname, body) => {
            match eval(body, v, env, out) {
                Ok(()) => Ok(()),
                Err(e) if e.pass == JQ_BREAK_PASS && e.msg == *lname => Ok(()),
                Err(e) => Err(e),
            }
        }
        F::Break(lname) => {
            Err(JE { msg: lname.clone(), pass: JQ_BREAK_PASS, val: None })
        }
        F::Format(fmt_name) => eval_format(fmt_name, v, out),
        F::Lit(j) => out(j.clone()),
        F::StrInterp(parts) => {
            fn push_j_tostring(buf: &mut String, val: &J) {
                match val {
                    J::Str(s) => buf.push_str(s),
                    other => dump(buf, other, None, 0, false),
                }
            }
            fn emit_interp(
                parts: &[StrPart],
                idx: usize,
                v: &J,
                env: &Env,
                buf: &mut String,
                out: &mut dyn FnMut(J) -> R,
            ) -> R {
                if idx >= parts.len() {
                    return out(J::Str(buf.as_str().into()));
                }
                match &parts[idx] {
                    StrPart::Lit(s) => {
                        let mark = buf.len();
                        buf.push_str(s);
                        let r = emit_interp(parts, idx + 1, v, env, buf, out);
                        buf.truncate(mark);
                        r
                    }
                    StrPart::Expr(e) => {
                        if let Some(val) = eval_leaf_ref(e, v) {
                            let mark = buf.len();
                            push_j_tostring(buf, val);
                            let r = emit_interp(parts, idx + 1, v, env, buf, out);
                            buf.truncate(mark);
                            return r;
                        }
                        let vals = collect(e, v, env)?;
                        let mark = buf.len();
                        for val in &vals {
                            buf.truncate(mark);
                            push_j_tostring(buf, val);
                            emit_interp(parts, idx + 1, v, env, buf, out)?;
                        }
                        buf.truncate(mark);
                        Ok(())
                    }
                }
            }
            let mut buf = String::with_capacity(64);
            emit_interp(parts, 0, v, env, &mut buf, out)
        }
        F::Var(n) => match env.vars.iter().find(|(k, _)| k == n) {
            Some((_, j)) => out(j.clone()),
            None if n == "ENV" => out(env.env_obj()),
            None => Err(format!("${} is not defined", n).into()),
        },
        F::Index(t, k, opt) => {
            if let F::Lit(kv) = &**k {
                return eval(t, v, env, &mut |tv| match index(&tv, kv) {
                    Ok(val) => out(val),
                    Err(_) if *opt => Ok(()),
                    Err(e) => Err(e.into()),
                });
            }
            let ks = collect(k, v, env)?;
            eval(t, v, env, &mut |tv| {
                for kv in &ks {
                    match index(&tv, kv) {
                        Ok(val) => out(val)?,
                        Err(_) if *opt => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })
        }
        F::Slice(t, sf, ef, opt) => {
            let starts = match sf {
                Some(f) => collect(f, v, env)?,
                None => vec![J::Null],
            };
            let ends = match ef {
                Some(f) => collect(f, v, env)?,
                None => vec![J::Null],
            };
            let slice_one = |tv: &J, sv: &J, ev: &J| -> Result<J, String> {
                let norm = |idx: &J, len: usize, is_end: bool| -> Result<usize, String> {
                    match idx {
                        J::Null => Ok(if is_end { len } else { 0 }),
                        J::Num(n, _) => {
                            if n.is_nan() {
                                return Ok(if is_end { len } else { 0 });
                            }
                            let x = if is_end { n.ceil() } else { n.floor() };
                            let adj = if x < 0.0 { len as f64 + x } else { x };
                            if adj <= 0.0 {
                                Ok(0)
                            } else if adj >= len as f64 {
                                Ok(len)
                            } else {
                                Ok(adj as usize)
                            }
                        }
                        _ => Err("Start and end indices of an array slice must be numbers".into()),
                    }
                };
                match tv {
                    J::Null => Ok(J::Null),
                    J::Arr(a) => {
                        let s = norm(sv, a.len(), false)?;
                        let e = norm(ev, a.len(), true)?;
                        if s >= e {
                            Ok(J::Arr(Rc::new(Vec::new())))
                        } else {
                            Ok(J::Arr(Rc::new(a[s..e].to_vec())))
                        }
                    }
                    J::Str(st) => {
                        if st.is_ascii() {
                            let s = norm(sv, st.len(), false)?;
                            let e = norm(ev, st.len(), true)?;
                            if s >= e {
                                Ok(J::Str(Rc::from("")))
                            } else {
                                Ok(J::Str(Rc::from(&st[s..e])))
                            }
                        } else {
                            let nchars = st.chars().count();
                            let s = norm(sv, nchars, false)?;
                            let e = norm(ev, nchars, true)?;
                            if s >= e {
                                Ok(J::Str(Rc::from("")))
                            } else {
                                let sub: String = st.chars().skip(s).take(e - s).collect();
                                Ok(J::Str(sub.into()))
                            }
                        }
                    }
                    _ => Err(format!("Cannot slice {} ({})", tv.kind(), short(tv))),
                }
            };
            eval(t, v, env, &mut |tv| {
                for sv in &starts {
                    for ev in &ends {
                        match slice_one(&tv, sv, ev) {
                            Ok(val) => out(val)?,
                            Err(_) if *opt => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                Ok(())
            })
        }
        F::If(cond, th, el) => eval(cond, v, env, &mut |cv| {
            if cv.truthy() {
                eval(th, v, env, out)
            } else {
                eval(el, v, env, out)
            }
        }),
        F::Iterate(t, opt) => {
            if matches!(**t, F::Identity) {
                return match v {
                    J::Arr(a) => {
                        for x in a.iter() {
                            out(x.clone())?;
                        }
                        Ok(())
                    }
                    J::Obj(o) => {
                        for (_, x) in o.iter() {
                            out(x.clone())?;
                        }
                        Ok(())
                    }
                    _ if *opt => Ok(()),
                    _ => Err(format!(
                        "Cannot iterate over {}{}",
                        v.kind(),
                        if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }
                    )
                    .into()),
                };
            }
            eval(t, v, env, &mut |tv| match &tv {
                J::Arr(a) => {
                    for x in a.iter() {
                        out(x.clone())?;
                    }
                    Ok(())
                }
                J::Obj(o) => {
                    for (_, x) in o.iter() {
                        out(x.clone())?;
                    }
                    Ok(())
                }
                _ if *opt => Ok(()),
                _ => Err(format!(
                    "Cannot iterate over {}{}",
                    tv.kind(),
                    if matches!(tv, J::Null) { String::new() } else { format!(" ({})", short(&tv)) }
                )
                .into()),
            })
        }
        F::Try(e) => {
            let r = eval(e, v, env, &mut |x| {
                out(x).map_err(|mut e| {
                    if e.pass != JQ_BREAK_PASS && e.pass != JQ_HALT_PASS {
                        e.pass += 1;
                    }
                    e
                })
            });
            match r {
                Err(e) if e.pass == JQ_BREAK_PASS || e.pass == JQ_HALT_PASS => Err(e),
                Err(mut e) if e.pass > 0 => {
                    e.pass -= 1;
                    Err(e)
                }
                _ => Ok(()),
            }
        }
        F::TryCatch(body, handler) => {
            let r = eval(body, v, env, &mut |x| {
                out(x).map_err(|mut e| {
                    if e.pass != JQ_BREAK_PASS && e.pass != JQ_HALT_PASS {
                        e.pass += 1;
                    }
                    e
                })
            });
            match r {
                Ok(()) => Ok(()),
                Err(e) if e.pass == JQ_BREAK_PASS || e.pass == JQ_HALT_PASS => Err(e),
                Err(mut e) if e.pass > 0 => {
                    e.pass -= 1;
                    Err(e)
                }
                Err(e) => {
                    if let Some(h) = handler {
                        let ev = e.val.unwrap_or_else(|| J::Str(e.msg.into()));
                        eval(h, &ev, env, out)
                    } else {
                        Ok(())
                    }
                }
            }
        }
        F::Pipe(a, b) => {
            if let (F::Call("split", sargs), F::Call("join", jargs)) = (&**a, &**b) {
                if sargs.len() == 1 && jargs.len() == 1 {
                    if let (F::Lit(J::Str(sep)), F::Lit(J::Str(rep)), J::Str(s)) = (&sargs[0], &jargs[0], v) {
                        if !sep.is_empty() {
                            return out(J::Str(s.replace(sep.as_ref(), rep.as_ref()).into()));
                        }
                    }
                }
            }
            if matches!(&**a, F::Call("to_entries", ta) if ta.is_empty()) {
                if let F::Pipe(m, fe) = &**b {
                    if matches!(&**fe, F::Call("from_entries", fa) if fa.is_empty()) {
                        if let F::Call("map", margs) = &**m {
                            if margs.len() == 1 {
                                if let F::Call("select", sargs) = &margs[0] {
                                    if sargs.len() == 1 {
                                        if let Some(res) = try_eval_entries_select(v, &sargs[0], env, out) {
                                            return res;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            eval(a, v, env, &mut |x| eval(b, &x, env, out))
        }
        F::Update(o, lhs, rhs) => update(o, lhs, rhs, v, env, out),
        F::Comma(items) => {
            for x in items {
                eval(x, v, env, out)?;
            }
            Ok(())
        }
        F::Bin(o, a, b) => {
            let rs = collect(b, v, env)?;
            let ls = collect(a, v, env)?;
            for r in &rs {
                for l in &ls {
                    out(match *o {
                        "==" => J::Bool(cmp(l, r).is_eq()),
                        "!=" => J::Bool(!cmp(l, r).is_eq()),
                        "<" => J::Bool(cmp(l, r).is_lt()),
                        "<=" => J::Bool(cmp(l, r).is_le()),
                        ">" => J::Bool(cmp(l, r).is_gt()),
                        ">=" => J::Bool(cmp(l, r).is_ge()),
                        _ => arith(o, l, r)?,
                    })?;
                }
            }
            Ok(())
        }
        F::And(a, b) => eval(a, v, env, &mut |l| {
            if !l.truthy() {
                return out(J::Bool(false));
            }
            eval(b, v, env, &mut |r| out(J::Bool(r.truthy())))
        }),
        F::Or(a, b) => eval(a, v, env, &mut |l| {
            if l.truthy() {
                return out(J::Bool(true));
            }
            eval(b, v, env, &mut |r| out(J::Bool(r.truthy())))
        }),
        F::Alt(a, b) => {
            let mut good = vec![];
            eval(a, v, env, &mut |x| {
                if x.truthy() {
                    good.push(x);
                }
                Ok(())
            })?;
            if good.is_empty() {
                eval(b, v, env, out)
            } else {
                for x in good {
                    out(x)?;
                }
                Ok(())
            }
        }
        F::Neg(e) => eval(e, v, env, &mut |x| match x {
            J::Num(n, lit) => {
                let nlit = lit.map(|l| {
                    l.strip_prefix('-')
                        .map(|r| Rc::from(r))
                        .unwrap_or_else(|| Rc::from(format!("-{}", l)))
                });
                out(J::Num(-n, nlit))
            }
            other => Err(format!("{} ({}) cannot be negated", other.kind(), short(&other)).into()),
        }),
        F::Collect(e) => {
            let items = match e {
                Some(e) => collect(e, v, env)?,
                None => vec![],
            };
            out(J::Arr(Rc::new(items)))
        }
        F::Object(items) => {
            // Ultra-fast path for `{id, name, score}` / `{k: .f, k2: lit}` where every key is a
            // literal string and every value is a single-output leaf (Identity / Lit / `.field`).
            let all_simple = items.iter().all(|(kf, vf)| {
                matches!(kf, F::Lit(J::Str(_)))
                    && match vf {
                        F::Identity | F::Lit(_) => true,
                        F::Index(t, k, _) => matches!(**t, F::Identity) && matches!(**k, F::Lit(_)),
                        _ => false,
                    }
            });
            if all_simple {
                let mut obj = JObj::with_capacity(items.len());
                for (kf, vf) in items {
                    let F::Lit(J::Str(ks)) = kf else { unreachable!() };
                    let val = match vf {
                        F::Identity => v.clone(),
                        F::Lit(j) => j.clone(),
                        F::Index(_, k, opt) => {
                            let F::Lit(kv) = &**k else { unreachable!() };
                            match index(v, kv) {
                                Ok(val) => val,
                                Err(_) if *opt => return Ok(()),
                                Err(e) => return Err(e.into()),
                            }
                        }
                        _ => unreachable!(),
                    };
                    obj.insert(ks.clone(), val);
                }
                return out(J::Obj(Rc::new(obj)));
            }
            // Fast path: most object constructors emit exactly one key & one value per entry.
            // Build one JObj in-place and only materialize Cartesian Vec<JObj> if any entry yields >1 output.
            let mut single: Option<JObj> = Some(JObj::with_capacity(items.len()));
            let mut acc: Vec<JObj> = Vec::new();
            for (kf, vf) in items {
                let mut k_first: Option<Rc<str>> = None;
                let mut k_extra: Vec<Rc<str>> = Vec::new();
                if let F::Lit(J::Str(ks)) = kf {
                    k_first = Some(ks.clone());
                } else {
                    eval(kf, v, env, &mut |k| {
                        let J::Str(ks) = k else {
                            return Err("Object keys must be strings".to_string().into());
                        };
                        if k_first.is_none() {
                            k_first = Some(ks);
                        } else {
                            k_extra.push(ks);
                        }
                        Ok(())
                    })?;
                }
                let mut v_first: Option<J> = None;
                let mut v_extra: Vec<J> = Vec::new();
                eval(vf, v, env, &mut |val| {
                    if v_first.is_none() {
                        v_first = Some(val);
                    } else {
                        v_extra.push(val);
                    }
                    Ok(())
                })?;
                let (Some(k0), Some(v0)) = (k_first, v_first) else {
                    return Ok(());
                };
                if k_extra.is_empty() && v_extra.is_empty() {
                    if let Some(ref mut obj) = single {
                        obj.insert(k0, v0);
                    } else {
                        for m in &mut acc {
                            m.insert(k0.clone(), v0.clone());
                        }
                    }
                } else {
                    if let Some(obj) = single.take() {
                        acc.push(obj);
                    }
                    let mut next = Vec::with_capacity(acc.len() * (1 + k_extra.len()) * (1 + v_extra.len()));
                    for base in &acc {
                        for k in std::iter::once(&k0).chain(k_extra.iter()) {
                            for val in std::iter::once(&v0).chain(v_extra.iter()) {
                                let mut m = base.clone();
                                m.insert(k.clone(), val.clone());
                                next.push(m);
                            }
                        }
                    }
                    acc = next;
                }
            }
            if let Some(obj) = single {
                out(J::Obj(Rc::new(obj)))?;
            } else {
                for m in acc {
                    out(J::Obj(Rc::new(m)))?;
                }
            }
            Ok(())
        }
        F::Call(name, args) => match *name {
            "empty" => Ok(()),
            "not" => out(J::Bool(!v.truthy())),
            "del" => {
                let ps = all_paths(&args[0], v, env)?;
                let res = delpaths(v, ps)?;
                out(res)
            }
            "length" => out(length(v)?),
            "type" => out(J::Str(v.kind().into())),
            "keys" | "keys_unsorted" => match v {
                J::Obj(o) => {
                    let ks: Vec<Rc<str>> = if *name == "keys" { sorted_keys(o) } else { o.iter().map(|(k, _)| k.clone()).collect() };
                    out(J::Arr(Rc::new(ks.into_iter().map(J::Str).collect())))
                }
                J::Arr(a) => out(J::Arr(Rc::new((0..a.len()).map(|i| J::num(i as f64)).collect()))),
                _ => Err(format!("{} ({}) has no keys", v.kind(), short(v)).into()),
            },
            "add" => {
                if args.len() == 1 {
                    let mut acc: Option<J> = None;
                    eval(&args[0], v, env, &mut |x| {
                        if matches!(x, J::Null) {
                            return Ok(());
                        }
                        acc = Some(match acc.take() {
                            None => x,
                            Some(cur) => arith("+", &cur, &x)?,
                        });
                        Ok(())
                    })?;
                    return out(acc.unwrap_or(J::Null));
                }
                let fold_slice = |items: &[J]| -> Result<J, JE> {
                    let mut idx = 0;
                    while idx < items.len() && matches!(items[idx], J::Null) {
                        idx += 1;
                    }
                    if idx >= items.len() {
                        return Ok(J::Null);
                    }
                    if let J::Num(first, _) = items[idx] {
                        let mut sum = first;
                        let mut k = idx + 1;
                        while k < items.len() {
                            match items[k] {
                                J::Num(x, _) => sum += x,
                                J::Null => {}
                                _ => {
                                    let mut acc = J::num(sum);
                                    for x in &items[k..] {
                                        acc = arith("+", &acc, x)?;
                                    }
                                    return Ok(acc);
                                }
                            }
                            k += 1;
                        }
                        return Ok(J::num(sum));
                    }
                    let mut acc = items[idx].clone();
                    for x in &items[idx + 1..] {
                        acc = arith("+", &acc, x)?;
                    }
                    Ok(acc)
                };
                match v {
                    J::Arr(a) => out(fold_slice(a)?),
                    J::Obj(o) => {
                        let mut acc = J::Null;
                        for (_, x) in o.iter() {
                            acc = arith("+", &acc, x)?;
                        }
                        out(acc)
                    }
                    _ => Err(format!(
                        "Cannot iterate over {}{}",
                        v.kind(),
                        if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }
                    )
                    .into()),
                }
            }
            "has" => eval(&args[0], v, env, &mut |k| {
                let b = match (v, &k) {
                    (J::Null, J::Str(_)) | (J::Null, J::Num(..)) => false,
                    (J::Obj(_), J::Str(s)) => v.get(s).is_some(),
                    (J::Arr(a), J::Num(n, _)) => *n >= 0.0 && (*n as usize) < a.len(),
                    _ => return Err(format!("Cannot check whether {} has a {} key", v.kind(), k.kind()).into()),
                };
                out(J::Bool(b))
            }),
            "select" => eval(&args[0], v, env, &mut |c| if c.truthy() { out(v.clone()) } else { Ok(()) }),
            "to_entries" => out(to_entries(v)?),
            "from_entries" => out(from_entries(v)?),
            "with_entries" => {
                if let F::Call("select", sargs) = &args[0] {
                    if sargs.len() == 1 {
                        if let Some(res) = try_eval_entries_select(v, &sargs[0], env, out) {
                            return res;
                        }
                    }
                }
                // to_entries | map(f) | from_entries
                let entries = to_entries(v)?;
                let mut res = Vec::new();
                if let J::Arr(a) = &entries {
                    res.reserve(a.len());
                    for x in a.iter() {
                        eval(&args[0], x, env, &mut |y| {
                            res.push(y);
                            Ok(())
                        })?;
                    }
                }
                out(from_entries_slice(&res)?)
            }
            "map" => match v {
                J::Arr(a) => {
                    let (pred_opt, proj): (Option<&F>, &F) = match &args[0] {
                        F::Pipe(pa, pb) => match &**pa {
                            F::Call("select", sargs) if sargs.len() == 1 => (Some(&sargs[0]), &**pb),
                            _ => (None, &args[0]),
                        },
                        other => (None, other),
                    };
                    let mut res = Vec::with_capacity(if pred_opt.is_some() { a.len() / 2 } else { a.len() });
                    let mut idx = 0usize;
                    while idx < a.len() {
                        let x = &a[idx];
                        if let Some(pred) = pred_opt {
                            match eval_pred_fast(pred, x) {
                                Some(Ok(true)) => {}
                                Some(Ok(false)) => {
                                    idx += 1;
                                    continue;
                                }
                                Some(Err(e)) => return Err(e),
                                None => break,
                            }
                        }
                        if let Some(val) = eval_leaf_ref(proj, x) {
                            res.push(val.clone());
                            idx += 1;
                        } else {
                            break;
                        }
                    }
                    for x in &a[idx..] {
                        eval(&args[0], x, env, &mut |y| {
                            res.push(y);
                            Ok(())
                        })?;
                    }
                    out(J::Arr(Rc::new(res)))
                }
                J::Obj(o) => {
                    let mut res = Vec::with_capacity(o.len());
                    for (_, x) in o.iter() {
                        eval(&args[0], x, env, &mut |y| {
                            res.push(y);
                            Ok(())
                        })?;
                    }
                    out(J::Arr(Rc::new(res)))
                }
                _ => Err(format!(
                    "Cannot iterate over {}{}",
                    v.kind(),
                    if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }
                )
                .into()),
            },
            "values" => if matches!(v, J::Null) { Ok(()) } else { out(v.clone()) },
            "sort" => match v {
                J::Arr(a) => {
                    let mut res = a.to_vec();
                    res.sort_by(cmp);
                    out(J::Arr(Rc::new(res)))
                }
                _ => Err(format!("{} ({}) cannot be sorted, as it is not an array", v.kind(), short(v)).into()),
            },
            "unique" => match v {
                J::Arr(a) => {
                    let mut res = a.to_vec();
                    res.sort_by(cmp);
                    res.dedup_by(|x, y| cmp(x, y).is_eq());
                    out(J::Arr(Rc::new(res)))
                }
                _ => Err(format!("{} ({}) cannot be sorted, as it is not an array", v.kind(), short(v)).into()),
            },
            "reverse" => match v {
                J::Arr(a) => {
                    let mut res = a.to_vec();
                    res.reverse();
                    out(J::Arr(Rc::new(res)))
                }
                _ => Err(format!("Cannot reverse {} ({})", v.kind(), short(v)).into()),
            },
            "min" | "max" => match v {
                J::Arr(a) => {
                    let best = if *name == "min" {
                        a.iter().min_by(|x, y| cmp(x, y))
                    } else {
                        a.iter().max_by(|x, y| cmp(x, y))
                    };
                    out(best.cloned().unwrap_or(J::Null))
                }
                _ => Err(format!("{} ({}) cannot be iterated over", v.kind(), short(v)).into()),
            },
            "sort_by" | "group_by" | "unique_by" => match v {
                J::Arr(a) => {
                    // Zero-clone borrowed-key fast path for `sort_by(.field)` / `group_by(.field)` / `unique_by(.field)`
                    // on arrays of JSON objects/nulls (avoids cloning 50k+ key strings and invoking `eval` per item).
                    let simple_field: Option<&str> = match &args[0] {
                        F::Index(base, kf, _) if matches!(**base, F::Identity) => match &**kf {
                            F::Lit(J::Str(k)) => Some(k.as_ref()),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(fk) = simple_field {
                        if a.iter().all(|x| matches!(x, J::Obj(_) | J::Null)) {
                            let first_k = a.first().and_then(|x| x.get(fk));
                            // Fast path 1: all keys are finite canonical numbers (inline f64 sort, zero pointer chase).
                            if matches!(first_k, Some(J::Num(f, None)) if !f.is_nan()) {
                                let mut num_keys: Vec<(f64, usize)> = Vec::with_capacity(a.len());
                                let mut all_num = true;
                                for (idx, x) in a.iter().enumerate() {
                                    match x.get(fk) {
                                        Some(J::Num(f, None)) if !f.is_nan() => {
                                            num_keys.push((if *f == 0.0 { 0.0 } else { *f }, idx));
                                        }
                                        _ => {
                                            all_num = false;
                                            break;
                                        }
                                    }
                                }
                                if all_num {
                                    num_keys.sort_by(|(ka, _), (kb, _)| ka.total_cmp(kb));
                                    return match *name {
                                        "sort_by" => {
                                            let res = num_keys.into_iter().map(|(_, i)| a[i].clone()).collect();
                                            out(J::Arr(Rc::new(res)))
                                        }
                                        "unique_by" => {
                                            let mut res = Vec::new();
                                            let mut prev: Option<f64> = None;
                                            for (k, i) in num_keys {
                                                if prev.is_none_or(|p| p != k) {
                                                    res.push(a[i].clone());
                                                    prev = Some(k);
                                                }
                                            }
                                            out(J::Arr(Rc::new(res)))
                                        }
                                        _ => {
                                            let mut groups: Vec<J> = Vec::new();
                                            let mut cur: Vec<J> = Vec::new();
                                            let mut prev: Option<f64> = None;
                                            for (k, i) in num_keys {
                                                if let Some(p) = prev {
                                                    if p != k {
                                                        groups.push(J::Arr(Rc::new(std::mem::take(&mut cur))));
                                                        prev = Some(k);
                                                    }
                                                } else {
                                                    prev = Some(k);
                                                }
                                                cur.push(a[i].clone());
                                            }
                                            if !cur.is_empty() {
                                                groups.push(J::Arr(Rc::new(cur)));
                                            }
                                            out(J::Arr(Rc::new(groups)))
                                        }
                                    };
                                }
                            }
                            // Fast path 2: all keys are strings (inline &str sort, zero J::rank/cmp dispatch).
                            if matches!(first_k, Some(J::Str(_))) {
                                let mut str_keys: Vec<(&str, usize)> = Vec::with_capacity(a.len());
                                let mut all_str = true;
                                for (idx, x) in a.iter().enumerate() {
                                    match x.get(fk) {
                                        Some(J::Str(s)) => str_keys.push((s.as_ref(), idx)),
                                        _ => {
                                            all_str = false;
                                            break;
                                        }
                                    }
                                }
                                if all_str {
                                    str_keys.sort_by(|(ka, _), (kb, _)| ka.as_bytes().cmp(kb.as_bytes()));
                                    return match *name {
                                        "sort_by" => {
                                            let res = str_keys.into_iter().map(|(_, i)| a[i].clone()).collect();
                                            out(J::Arr(Rc::new(res)))
                                        }
                                        "unique_by" => {
                                            let mut res = Vec::new();
                                            let mut prev: Option<&str> = None;
                                            for (k, i) in str_keys {
                                                if prev.is_none_or(|p| p.as_bytes() != k.as_bytes()) {
                                                    res.push(a[i].clone());
                                                    prev = Some(k);
                                                }
                                            }
                                            out(J::Arr(Rc::new(res)))
                                        }
                                        _ => {
                                            let mut groups: Vec<J> = Vec::new();
                                            let mut cur: Vec<J> = Vec::new();
                                            let mut prev: Option<&str> = None;
                                            for (k, i) in str_keys {
                                                if let Some(p) = prev {
                                                    if p.as_bytes() != k.as_bytes() {
                                                        groups.push(J::Arr(Rc::new(std::mem::take(&mut cur))));
                                                        prev = Some(k);
                                                    }
                                                } else {
                                                    prev = Some(k);
                                                }
                                                cur.push(a[i].clone());
                                            }
                                            if !cur.is_empty() {
                                                groups.push(J::Arr(Rc::new(cur)));
                                            }
                                            out(J::Arr(Rc::new(groups)))
                                        }
                                    };
                                }
                            }
                            #[inline]
                            fn cmp_opt_j(a: Option<&J>, b: Option<&J>) -> std::cmp::Ordering {
                                match (a, b) {
                                    (Some(x), Some(y)) => cmp(x, y),
                                    (None, None) => std::cmp::Ordering::Equal,
                                    (None, Some(y)) => cmp(&J::Null, y),
                                    (Some(x), None) => cmp(x, &J::Null),
                                }
                            }
                            let mut keyed: Vec<(Option<&J>, usize)> = Vec::with_capacity(a.len());
                            for (idx, x) in a.iter().enumerate() {
                                keyed.push((x.get(fk), idx));
                            }
                            keyed.sort_by(|(ka, _), (kb, _)| cmp_opt_j(*ka, *kb));
                            return match *name {
                                "sort_by" => {
                                    let res = keyed.into_iter().map(|(_, i)| a[i].clone()).collect();
                                    out(J::Arr(Rc::new(res)))
                                }
                                "unique_by" => {
                                    let mut res = Vec::new();
                                    let mut prev: Option<Option<&J>> = None;
                                    for (k, i) in keyed {
                                        if prev.is_none_or(|p| !cmp_opt_j(p, k).is_eq()) {
                                            res.push(a[i].clone());
                                            prev = Some(k);
                                        }
                                    }
                                    out(J::Arr(Rc::new(res)))
                                }
                                _ => {
                                    let mut groups: Vec<J> = Vec::new();
                                    let mut cur: Vec<J> = Vec::new();
                                    let mut prev: Option<Option<&J>> = None;
                                    for (k, i) in keyed {
                                        if let Some(p) = prev {
                                            if !cmp_opt_j(p, k).is_eq() {
                                                groups.push(J::Arr(Rc::new(std::mem::take(&mut cur))));
                                                prev = Some(k);
                                            }
                                        } else {
                                            prev = Some(k);
                                        }
                                        cur.push(a[i].clone());
                                    }
                                    if !cur.is_empty() {
                                        groups.push(J::Arr(Rc::new(cur)));
                                    }
                                    out(J::Arr(Rc::new(groups)))
                                }
                            };
                        }
                    }
                    enum SortKey {
                        One(J),
                        Many(Vec<J>),
                    }
                    #[inline]
                    fn cmp_sort_key(a: &SortKey, b: &SortKey) -> std::cmp::Ordering {
                        match (a, b) {
                            (SortKey::One(x), SortKey::One(y)) => cmp(x, y),
                            (SortKey::One(x), SortKey::Many(ys)) => cmp_key_vecs(std::slice::from_ref(x), ys),
                            (SortKey::Many(xs), SortKey::One(y)) => cmp_key_vecs(xs, std::slice::from_ref(y)),
                            (SortKey::Many(xs), SortKey::Many(ys)) => cmp_key_vecs(xs, ys),
                        }
                    }
                    let mut keyed: Vec<(SortKey, usize)> = Vec::with_capacity(a.len());
                    for (idx, x) in a.iter().enumerate() {
                        let mut first: Option<J> = None;
                        let mut many: Option<Vec<J>> = None;
                        eval(&args[0], x, env, &mut |y| {
                            if let Some(ref mut v) = many {
                                v.push(y);
                            } else if let Some(f0) = first.take() {
                                many = Some(vec![f0, y]);
                            } else {
                                first = Some(y);
                            }
                            Ok(())
                        })?;
                        let key = if let Some(v) = many {
                            SortKey::Many(v)
                        } else if let Some(f0) = first {
                            SortKey::One(f0)
                        } else {
                            SortKey::Many(Vec::new())
                        };
                        keyed.push((key, idx));
                    }
                    keyed.sort_by(|(ka, _), (kb, _)| cmp_sort_key(ka, kb));
                    match *name {
                        "sort_by" => {
                            let res = keyed.into_iter().map(|(_, i)| a[i].clone()).collect();
                            out(J::Arr(Rc::new(res)))
                        }
                        "unique_by" => {
                            let mut res = Vec::new();
                            let mut prev: Option<SortKey> = None;
                            for (k, i) in keyed {
                                if prev.as_ref().is_none_or(|p| !cmp_sort_key(p, &k).is_eq()) {
                                    res.push(a[i].clone());
                                    prev = Some(k);
                                }
                            }
                            out(J::Arr(Rc::new(res)))
                        }
                        _ => {
                            // group_by
                            let mut groups: Vec<J> = Vec::new();
                            let mut cur: Vec<J> = Vec::new();
                            let mut prev: Option<SortKey> = None;
                            for (k, i) in keyed {
                                if let Some(ref p) = prev {
                                    if !cmp_sort_key(p, &k).is_eq() {
                                        groups.push(J::Arr(Rc::new(std::mem::take(&mut cur))));
                                        prev = Some(k);
                                    }
                                } else {
                                    prev = Some(k);
                                }
                                cur.push(a[i].clone());
                            }
                            if !cur.is_empty() {
                                groups.push(J::Arr(Rc::new(cur)));
                            }
                            out(J::Arr(Rc::new(groups)))
                        }
                    }
                }
                _ => Err(format!("{} ({}) cannot be sorted, as it is not an array", v.kind(), short(v)).into()),
            },
            "min_by" | "max_by" => match v {
                J::Arr(a) => {
                    if a.is_empty() {
                        return out(J::Null);
                    }
                    let want_max = *name == "max_by";
                    let mut best_idx = 0usize;
                    let mut best_k = collect(&args[0], &a[0], env)?;
                    for (idx, x) in a.iter().enumerate().skip(1) {
                        let k = collect(&args[0], x, env)?;
                        let ord = cmp_key_vecs(&k, &best_k);
                        if (want_max && !ord.is_lt()) || (!want_max && ord.is_lt()) {
                            best_idx = idx;
                            best_k = k;
                        }
                    }
                    out(a[best_idx].clone())
                }
                _ => Err(format!("{} ({}) cannot be iterated over", v.kind(), short(v)).into()),
            },
            "flatten" => match v {
                J::Arr(a) => {
                    if args.is_empty() {
                        let mut res = Vec::with_capacity(a.len());
                        jq_flatten(a, None, 0, &mut res)?;
                        out(J::Arr(Rc::new(res)))
                    } else {
                        eval(&args[0], v, env, &mut |d| {
                            let J::Num(n, _) = d else {
                                return Err("Flatten depth must be a number".to_string().into());
                            };
                            if n < 0.0 {
                                return Err("Flatten depth must not be negative".to_string().into());
                            }
                            let depth = if n.is_finite() { n.trunc().min(1024.0) as usize } else { 1024 };
                            let mut res = Vec::with_capacity(a.len());
                            jq_flatten(a, Some(depth), 0, &mut res)?;
                            out(J::Arr(Rc::new(res)))
                        })
                    }
                }
                _ => Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into()),
            },
            "any" | "all" => {
                const SHORT_CIRCUIT: u32 = 1 << 30;
                let is_any = *name == "any";
                if args.len() == 2 {
                    let mut res = !is_any;
                    let r = eval(&args[0], v, env, &mut |x| {
                        eval(&args[1], &x, env, &mut |y| {
                            if is_any && y.truthy() {
                                res = true;
                                return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                            }
                            if !is_any && !y.truthy() {
                                res = false;
                                return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                            }
                            Ok(())
                        })
                    });
                    match r {
                        Ok(()) => {}
                        Err(e) if e.pass == SHORT_CIRCUIT => {}
                        Err(e) => return Err(e),
                    }
                    return out(J::Bool(res));
                }
                let items = iter_items(v)?;
                if args.is_empty() {
                    let b = if is_any {
                        items.iter().any(J::truthy)
                    } else {
                        items.iter().all(J::truthy)
                    };
                    out(J::Bool(b))
                } else {
                    let mut res = !is_any;
                    for x in &items {
                        let r = eval(&args[0], x, env, &mut |y| {
                            if is_any && y.truthy() {
                                res = true;
                                return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                            }
                            if !is_any && !y.truthy() {
                                res = false;
                                return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                            }
                            Ok(())
                        });
                        match r {
                            Ok(()) => {}
                            Err(e) if e.pass == SHORT_CIRCUIT => break,
                            Err(e) => return Err(e),
                        }
                    }
                    out(J::Bool(res))
                }
            }
            "first" => {
                if args.is_empty() {
                    match v {
                        J::Arr(a) => out(a.first().cloned().unwrap_or(J::Null)),
                        _ => Err(format!("Cannot index {} with number", v.kind()).into()),
                    }
                } else {
                    const SHORT_CIRCUIT: u32 = 1 << 30;
                    let mut found: Option<J> = None;
                    let r = eval(&args[0], v, env, &mut |y| {
                        found = Some(y);
                        Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None })
                    });
                    match r {
                        Ok(()) => {}
                        Err(e) if e.pass == SHORT_CIRCUIT => {}
                        Err(e) => return Err(e),
                    }
                    if let Some(y) = found {
                        out(y)?;
                    }
                    Ok(())
                }
            }
            "last" => {
                if args.is_empty() {
                    match v {
                        J::Arr(a) => out(a.last().cloned().unwrap_or(J::Null)),
                        _ => Err(format!("Cannot index {} with number", v.kind()).into()),
                    }
                } else {
                    let mut found: Option<J> = None;
                    eval(&args[0], v, env, &mut |y| {
                        found = Some(y);
                        Ok(())
                    })?;
                    if let Some(y) = found {
                        out(y)?;
                    }
                    Ok(())
                }
            }
            "nth" => {
                if args.len() == 1 {
                    eval(&args[0], v, env, &mut |n| {
                        let J::Num(..) = n else {
                            return Err(format!("Cannot index {} with {}", v.kind(), n.kind()).into());
                        };
                        match v {
                            J::Arr(_) => out(index(v, &n).map_err(JE::from)?),
                            _ => Err(format!("Cannot index {} with number", v.kind()).into()),
                        }
                    })
                } else {
                    const SHORT_CIRCUIT: u32 = 1 << 30;
                    eval(&args[0], v, env, &mut |n| {
                        let J::Num(nf, _) = n else {
                            return Err(format!("Cannot index stream with {}", n.kind()).into());
                        };
                        if nf < 0.0 {
                            return Err("nth doesn't support negative indices".to_string().into());
                        }
                        let target = nf.trunc() as u64;
                        let mut idx = 0u64;
                        let mut found: Option<J> = None;
                        let r = eval(&args[1], v, env, &mut |y| {
                            if idx == target {
                                found = Some(y);
                                return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                            }
                            idx += 1;
                            Ok(())
                        });
                        match r {
                            Ok(()) => {}
                            Err(e) if e.pass == SHORT_CIRCUIT => {}
                            Err(e) => return Err(e),
                        }
                        if let Some(y) = found {
                            out(y)?;
                        }
                        Ok(())
                    })
                }
            }
            "limit" => {
                const SHORT_CIRCUIT: u32 = 1 << 30;
                eval(&args[0], v, env, &mut |n| {
                    let J::Num(nf, _) = n else {
                        return Err(format!("limit() count must be a number, not {}", n.kind()).into());
                    };
                    if nf < 0.0 {
                        return Err("limit doesn't support negative count".to_string().into());
                    }
                    let lim = nf.trunc() as u64;
                    if lim == 0 {
                        return Ok(());
                    }
                    let mut cnt = 0u64;
                    let r = eval(&args[1], v, env, &mut |y| {
                        out(y)?;
                        cnt += 1;
                        if cnt >= lim {
                            return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                        }
                        Ok(())
                    });
                    match r {
                        Ok(()) => Ok(()),
                        Err(e) if e.pass == SHORT_CIRCUIT => Ok(()),
                        Err(e) => Err(e),
                    }
                })
            }
            "skip" => eval(&args[0], v, env, &mut |n| {
                let J::Num(nf, _) = n else {
                    return Err(format!("skip() count must be a number, not {}", n.kind()).into());
                };
                if nf < 0.0 {
                    return Err("skip doesn't support negative count".to_string().into());
                }
                let mut rem = nf.trunc() as u64;
                eval(&args[1], v, env, &mut |y| {
                    if rem > 0 {
                        rem -= 1;
                        Ok(())
                    } else {
                        out(y)
                    }
                })
            }),
            "repeat" => {
                let mut stack = vec![v.clone()];
                let mut steps = 0usize;
                while let Some(cur) = stack.pop() {
                    let mut nexts = Vec::new();
                    let r = eval(&args[0], &cur, env, &mut |y| {
                        nexts.push(y);
                        Ok(())
                    });
                    match r {
                        Ok(()) => {
                            for y in &nexts {
                                out(y.clone())?;
                            }
                            steps += 1;
                            if steps > 1_000_000 {
                                return Err("repeat exceeded maximum iterations".to_string().into());
                            }
                            for y in nexts.into_iter().rev() {
                                stack.push(y);
                            }
                        }
                        Err(e) if e.pass == 0 => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
            "bsearch" => eval(&args[0], v, env, &mut |target| {
                let J::Arr(a) = v else {
                    return Err(format!("{} ({}) cannot be searched from", v.kind(), short(v)).into());
                };
                let (mut lo, mut hi) = (0usize, a.len());
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    match cmp(&a[mid], &target) {
                        std::cmp::Ordering::Equal => return out(J::num(mid as f64)),
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                    }
                }
                out(J::num(-1.0 - (lo as f64)))
            }),
            "combinations" => {
                let emit_combos = |lists: &[Vec<J>], out: &mut dyn FnMut(J) -> R| -> R {
                    if lists.is_empty() {
                        return out(J::Arr(Rc::new(Vec::new())));
                    }
                    if lists.iter().any(|l| l.is_empty()) {
                        return Ok(());
                    }
                    let mut idxs = vec![0usize; lists.len()];
                    loop {
                        let mut row = Vec::with_capacity(lists.len());
                        for (li, &idx) in idxs.iter().enumerate() {
                            row.push(lists[li][idx].clone());
                        }
                        out(J::Arr(Rc::new(row)))?;
                        let mut k = lists.len();
                        while k > 0 {
                            k -= 1;
                            idxs[k] += 1;
                            if idxs[k] < lists[k].len() {
                                break;
                            }
                            idxs[k] = 0;
                            if k == 0 {
                                return Ok(());
                            }
                        }
                    }
                };
                if args.is_empty() {
                    let J::Arr(a) = v else {
                        return Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into());
                    };
                    let mut lists = Vec::with_capacity(a.len());
                    for item in a.iter() {
                        let J::Arr(sub) = item else {
                            return Err(format!("Cannot iterate over {} ({})", item.kind(), short(item)).into());
                        };
                        lists.push((**sub).clone());
                    }
                    emit_combos(&lists, out)
                } else {
                    let J::Arr(a) = v else {
                        return Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into());
                    };
                    eval(&args[0], v, env, &mut |nv| {
                        let J::Num(nf, _) = nv else {
                            return Err("combinations count must be a number".to_string().into());
                        };
                        let n = if nf <= 0.0 { 0 } else { (nf.trunc() as usize).min(64) };
                        let lists = vec![(**a).clone(); n];
                        emit_combos(&lists, out)
                    })
                }
            }
            "isempty" => {
                const SHORT_CIRCUIT: u32 = 1 << 30;
                let mut empty = true;
                let r = eval(&args[0], v, env, &mut |_| {
                    empty = false;
                    Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None })
                });
                match r {
                    Ok(()) => {}
                    Err(e) if e.pass == SHORT_CIRCUIT => {}
                    Err(e) => return Err(e),
                }
                out(J::Bool(empty))
            }
            "range" => {
                let emit_range = |from: f64, to: f64, by: f64, out: &mut dyn FnMut(J) -> R| -> R {
                    if by == 0.0 || from.is_nan() || to.is_nan() || by.is_nan() {
                        return Ok(());
                    }
                    let mut cur = from;
                    let mut guard = 0usize;
                    while (by > 0.0 && cur < to) || (by < 0.0 && cur > to) {
                        out(J::num(cur))?;
                        cur += by;
                        guard += 1;
                        if guard > 10_000_000 {
                            return Err("range exceeded maximum iterations".to_string().into());
                        }
                    }
                    Ok(())
                };
                if args.len() == 1 {
                    eval(&args[0], v, env, &mut |to| {
                        let J::Num(t, _) = to else {
                            return Err("Range bounds must be numeric".to_string().into());
                        };
                        emit_range(0.0, t, 1.0, out)
                    })
                } else if args.len() == 2 {
                    eval(&args[0], v, env, &mut |fr| {
                        let J::Num(f, _) = fr else {
                            return Err("Range bounds must be numeric".to_string().into());
                        };
                        eval(&args[1], v, env, &mut |to| {
                            let J::Num(t, _) = to else {
                                return Err("Range bounds must be numeric".to_string().into());
                            };
                            emit_range(f, t, 1.0, out)
                        })
                    })
                } else {
                    eval(&args[0], v, env, &mut |fr| {
                        let J::Num(f, _) = fr else {
                            return Err("Range bounds must be numeric".to_string().into());
                        };
                        eval(&args[1], v, env, &mut |to| {
                            let J::Num(t, _) = to else {
                                return Err("Range bounds must be numeric".to_string().into());
                            };
                            eval(&args[2], v, env, &mut |byv| {
                                let J::Num(b, _) = byv else {
                                    return Err("Range bounds must be numeric".to_string().into());
                                };
                                emit_range(f, t, b, out)
                            })
                        })
                    })
                }
            }
            "while" => {
                let mut stack = vec![v.clone()];
                let mut steps = 0usize;
                while let Some(cur) = stack.pop() {
                    let conds = collect(&args[0], &cur, env)?;
                    for c in conds {
                        if c.truthy() {
                            out(cur.clone())?;
                            steps += 1;
                            if steps > 1_000_000 {
                                return Err("while exceeded maximum iterations".to_string().into());
                            }
                            let nexts = collect(&args[1], &cur, env)?;
                            for nx in nexts.into_iter().rev() {
                                stack.push(nx);
                            }
                        }
                    }
                }
                Ok(())
            }
            "until" => {
                let mut stack = vec![v.clone()];
                let mut steps = 0usize;
                while let Some(cur) = stack.pop() {
                    let conds = collect(&args[0], &cur, env)?;
                    for c in conds {
                        if c.truthy() {
                            out(cur.clone())?;
                        } else {
                            steps += 1;
                            if steps > 1_000_000 {
                                return Err("until exceeded maximum iterations".to_string().into());
                            }
                            let nexts = collect(&args[1], &cur, env)?;
                            for nx in nexts.into_iter().rev() {
                                stack.push(nx);
                            }
                        }
                    }
                }
                Ok(())
            }
            "error" => {
                let throw_val = |ev: J| -> R {
                    if matches!(ev, J::Null) {
                        return Ok(());
                    }
                    let msg = match &ev {
                        J::Str(s) => s.to_string(),
                        other => {
                            let mut buf = String::new();
                            dump(&mut buf, other, None, 0, false);
                            buf
                        }
                    };
                    Err(JE { msg, pass: 0, val: Some(ev) })
                };
                if args.is_empty() {
                    throw_val(v.clone())
                } else {
                    eval(&args[0], v, env, &mut |ev| throw_val(ev))
                }
            }
            "in" => eval(&args[0], v, env, &mut |container| {
                let b = match (&container, v) {
                    (J::Null, J::Str(_)) | (J::Null, J::Num(..)) => false,
                    (J::Obj(_), J::Str(s)) => container.get(s).is_some(),
                    (J::Arr(a), J::Num(n, _)) => *n >= 0.0 && (*n as usize) < a.len(),
                    _ => return Err(format!("Cannot check whether {} has a {} key", container.kind(), v.kind()).into()),
                };
                out(J::Bool(b))
            }),
            "tojson" => {
                let mut buf = String::new();
                dump(&mut buf, v, None, 0, false);
                out(J::Str(buf.into()))
            }
            "fromjson" => match v {
                J::Str(s) => {
                    let mut p = Parser::new(s.as_bytes());
                    p.ws();
                    let parsed = p.value(0).map_err(JE::from)?;
                    p.ws();
                    if p.i < p.s.len() {
                        return Err("parse error: trailing data in fromjson".to_string().into());
                    }
                    out(parsed)
                }
                _ => Err(format!("{} ({}) only strings can be parsed", v.kind(), short(v)).into()),
            },
            "floor" | "ceil" | "round" | "sqrt" | "fabs" | "abs" | "trunc" => match v {
                J::Num(n, _) => {
                    let res = match *name {
                        "floor" => n.floor(),
                        "ceil" => n.ceil(),
                        "round" => n.round(),
                        "sqrt" => n.sqrt(),
                        "fabs" | "abs" => n.abs(),
                        _ => n.trunc(),
                    };
                    out(J::num(res))
                }
                _ => Err(format!("{} ({}) number required", v.kind(), short(v)).into()),
            },
            "ltrim" | "rtrim" | "trim" => match v {
                J::Str(s) => {
                    let t = match *name {
                        "ltrim" => s.trim_start(),
                        "rtrim" => s.trim_end(),
                        _ => s.trim(),
                    };
                    out(J::Str(t.into()))
                }
                _ => Err(format!("{} ({}) only strings can be trimmed", v.kind(), short(v)).into()),
            },
            "nan" => out(J::num(f64::NAN)),
            "infinite" => out(J::num(f64::INFINITY)),
            "isnan" => out(J::Bool(matches!(v, J::Num(n, _) if n.is_nan()))),
            "isinfinite" => out(J::Bool(matches!(v, J::Num(n, _) if n.is_infinite()))),
            "isfinite" => out(J::Bool(matches!(v, J::Num(n, _) if n.is_finite()))),
            "isnormal" => out(J::Bool(matches!(v, J::Num(n, _) if n.is_normal()))),
            "utf8bytelength" => match v {
                J::Str(s) => out(J::num(s.len() as f64)),
                _ => Err(format!("{} ({}) only strings have UTF-8 byte length", v.kind(), short(v)).into()),
            },
            "explode" => match v {
                J::Str(s) => out(J::Arr(Rc::new(s.chars().map(|c| J::num(c as u32 as f64)).collect()))),
                _ => Err("explode input must be a string".to_string().into()),
            },
            "implode" => match v {
                J::Arr(a) => {
                    let mut buf = String::with_capacity(a.len());
                    for item in a.iter() {
                        match item {
                            J::Num(n, _) if n.is_finite() => {
                                let cp = n.trunc() as i64;
                                let ch = if (0..=0x10FFFF).contains(&cp) {
                                    char::from_u32(cp as u32).unwrap_or('\u{FFFD}')
                                } else {
                                    '\u{FFFD}'
                                };
                                buf.push(ch);
                            }
                            other => {
                                return Err(format!("{} ({}) can't be imploded, unicode codepoint needs to be numeric", other.kind(), short(other)).into());
                            }
                        }
                    }
                    out(J::Str(buf.into()))
                }
                _ => Err("implode input must be an array".to_string().into()),
            },
            "transpose" => match v {
                J::Arr(rows) => {
                    let mut max_len = 0usize;
                    for r in rows.iter() {
                        match r {
                            J::Arr(a) => max_len = max_len.max(a.len()),
                            other => return Err(format!("Cannot index {} with number", other.kind()).into()),
                        }
                    }
                    let mut res = Vec::with_capacity(max_len);
                    for col in 0..max_len {
                        let mut out_row = Vec::with_capacity(rows.len());
                        for r in rows.iter() {
                            if let J::Arr(a) = r {
                                out_row.push(a.get(col).cloned().unwrap_or(J::Null));
                            }
                        }
                        res.push(J::Arr(Rc::new(out_row)));
                    }
                    out(J::Arr(Rc::new(res)))
                }
                _ => Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into()),
            },
            "index" | "rindex" | "indices" => eval(&args[0], v, env, &mut |needle| {
                let positions = jq_index_positions(v, &needle)?;
                match *name {
                    "index" => out(positions.first().map_or(J::Null, |&i| J::num(i as f64))),
                    "rindex" => out(positions.last().map_or(J::Null, |&i| J::num(i as f64))),
                    _ => out(J::Arr(Rc::new(positions.into_iter().map(|i| J::num(i as f64)).collect()))),
                }
            }),
            "path" => paths(&args[0], v, &Vec::new(), env, &mut |p, _| {
                let mut arr = Vec::with_capacity(p.len());
                for seg in p {
                    match seg {
                        PathSeg::Key(k) => arr.push(k),
                        PathSeg::Slice(s, e) => {
                            let mut jo = JObj::with_capacity(2);
                            jo.insert(Rc::from("start"), J::num(s as f64));
                            jo.insert(Rc::from("end"), J::num(e as f64));
                            arr.push(J::Obj(Rc::new(jo)));
                        }
                    }
                }
                out(J::Arr(Rc::new(arr)))
            }),
            "paths" => {
                let pred = args.first();
                let mut cur_path = Vec::new();
                jq_emit_paths(v, &mut cur_path, pred, env, out)
            }
            "leaf_paths" => {
                let pred = F::Call("scalars", vec![]);
                let mut cur_path = Vec::new();
                jq_emit_paths(v, &mut cur_path, Some(&pred), env, out)
            }
            "getpath" => eval(&args[0], v, env, &mut |pv| {
                let segs = jq_val_to_path_segs(&pv)?;
                out(getpath(v, &segs)?)
            }),
            "setpath" => eval(&args[0], v, env, &mut |pv| {
                let segs = jq_val_to_path_segs(&pv)?;
                eval(&args[1], v, env, &mut |nv| out(setpath_owned(v.clone(), &segs, nv)?))
            }),
            "delpaths" => eval(&args[0], v, env, &mut |psv| {
                let J::Arr(arr) = psv else {
                    return Err("Paths must be specified as an array".to_string().into());
                };
                let mut ps = Vec::with_capacity(arr.len());
                for item in arr.iter() {
                    ps.push(jq_val_to_path_segs(item)?);
                }
                out(delpaths(v, ps)?)
            }),
            "map_values" => {
                if let Some((op, k, lhs_is_lit)) = try_simple_num_binop(&args[0]) {
                    let k_j = J::num(k);
                    let apply_one = |val: &J| -> Result<J, JE> {
                        if let J::Num(n, _) = val {
                            let (a, b) = if lhs_is_lit { (k, *n) } else { (*n, k) };
                            if op == "/" && b == 0.0 {
                                let (la, lb) = if lhs_is_lit { (&k_j, val) } else { (val, &k_j) };
                                return arith(op, la, lb).map_err(Into::into);
                            }
                            let r = match op {
                                "+" => a + b,
                                "-" => a - b,
                                "*" => a * b,
                                _ => a / b,
                            };
                            return Ok(J::num(r));
                        }
                        let (la, lb) = if lhs_is_lit { (&k_j, val) } else { (val, &k_j) };
                        arith(op, la, lb).map_err(Into::into)
                    };
                    return match v {
                        J::Obj(o) => {
                            let mut no = JObj::with_capacity(o.len());
                            for (key, val) in o.iter() {
                                no.insert(key.clone(), apply_one(val)?);
                            }
                            out(J::Obj(Rc::new(no)))
                        }
                        J::Arr(a) => {
                            let mut na = Vec::with_capacity(a.len());
                            for val in a.iter() {
                                na.push(apply_one(val)?);
                            }
                            out(J::Arr(Rc::new(na)))
                        }
                        _ => Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into()),
                    };
                }
                const FIRST_ONLY: u32 = (1 << 30) + 3;
                let eval_first = |elem: &J| -> Result<Option<J>, JE> {
                    let mut first = None;
                    let r = eval(&args[0], elem, env, &mut |y| {
                        first = Some(y);
                        Err(JE { msg: String::new(), pass: FIRST_ONLY, val: None })
                    });
                    match r {
                        Ok(()) => Ok(first),
                        Err(e) if e.pass == FIRST_ONLY => Ok(first),
                        Err(e) => Err(e),
                    }
                };
                match v {
                    J::Obj(o) => {
                        let mut no = JObj::with_capacity(o.len());
                        for (k, val) in o.iter() {
                            if let Some(nv) = eval_first(val)? {
                                no.insert(k.clone(), nv);
                            }
                        }
                        out(J::Obj(Rc::new(no)))
                    }
                    J::Arr(a) => {
                        let mut na = Vec::with_capacity(a.len());
                        for val in a.iter() {
                            if let Some(nv) = eval_first(val)? {
                                na.push(nv);
                            }
                        }
                        out(J::Arr(Rc::new(na)))
                    }
                    _ => Err(format!("Cannot iterate over {} ({})", v.kind(), short(v)).into()),
                }
            }
            "IN" => {
                const SHORT_CIRCUIT: u32 = 1 << 30;
                if args.len() == 1 {
                    let mut found = false;
                    let r = eval(&args[0], v, env, &mut |cand| {
                        if cmp(v, &cand) == std::cmp::Ordering::Equal {
                            found = true;
                            return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                        }
                        Ok(())
                    });
                    match r {
                        Ok(()) => {}
                        Err(e) if e.pass == SHORT_CIRCUIT => {}
                        Err(e) => return Err(e),
                    }
                    out(J::Bool(found))
                } else {
                    let targets = collect(&args[1], v, env)?;
                    let mut found = false;
                    let r = eval(&args[0], v, env, &mut |src_val| {
                        if targets.iter().any(|t| cmp(&src_val, t) == std::cmp::Ordering::Equal) {
                            found = true;
                            return Err(JE { msg: String::new(), pass: SHORT_CIRCUIT, val: None });
                        }
                        Ok(())
                    });
                    match r {
                        Ok(()) => {}
                        Err(e) if e.pass == SHORT_CIRCUIT => {}
                        Err(e) => return Err(e),
                    }
                    out(J::Bool(found))
                }
            }
            "INDEX" => {
                let mut map = JObj::default();
                let to_key = |kv: &J| -> Rc<str> {
                    match kv {
                        J::Str(s) => s.clone(),
                        other => {
                            let mut buf = String::new();
                            dump(&mut buf, other, None, 0, false);
                            Rc::from(buf)
                        }
                    }
                };
                if args.len() == 1 {
                    let items = iter_items(v)?;
                    for item in items {
                        eval(&args[0], &item, env, &mut |kv| {
                            map.insert(to_key(&kv), item.clone());
                            Ok(())
                        })?;
                    }
                } else {
                    eval(&args[0], v, env, &mut |item| {
                        eval(&args[1], &item, env, &mut |kv| {
                            map.insert(to_key(&kv), item.clone());
                            Ok(())
                        })
                    })?;
                }
                out(J::Obj(Rc::new(map)))
            }
            "JOIN" => {
                let idxs = collect(&args[0], v, env)?;
                let idx_obj = idxs.into_iter().last().unwrap_or(J::Null);
                let to_key = |kv: &J| -> String {
                    match kv {
                        J::Str(s) => s.to_string(),
                        other => {
                            let mut buf = String::new();
                            dump(&mut buf, other, None, 0, false);
                            buf
                        }
                    }
                };
                eval(&args[1], v, env, &mut |item| {
                    eval(&args[2], &item, env, &mut |kv| {
                        let k = to_key(&kv);
                        let matched = match &idx_obj {
                            J::Obj(_) => idx_obj.get(&k).cloned().unwrap_or(J::Null),
                            J::Null => J::Null,
                            _ => return Err(format!("Cannot index {} with string \"{}\"", idx_obj.kind(), k).into()),
                        };
                        let pair = J::Arr(Rc::new(vec![item.clone(), matched]));
                        if args.len() == 4 {
                            eval(&args[3], &pair, env, out)
                        } else {
                            out(pair)
                        }
                    })
                })
            }
            "env" => out(env.env_obj()),
            "debug" => {
                let emit_dbg = |val: &J| {
                    let mut buf = String::from("[\"DEBUG:\",");
                    dump(&mut buf, val, None, 0, false);
                    buf.push_str("]\n");
                    env.write_err(buf.as_bytes());
                };
                if args.is_empty() {
                    emit_dbg(v);
                } else {
                    eval(&args[0], v, env, &mut |mv| {
                        emit_dbg(&mv);
                        Ok(())
                    })?;
                }
                out(v.clone())
            }
            "stderr" => {
                match v {
                    J::Str(s) => env.write_err(s.as_bytes()),
                    other => {
                        let mut buf = String::new();
                        dump(&mut buf, other, None, 0, false);
                        env.write_err(buf.as_bytes());
                    }
                }
                out(v.clone())
            }
            "input" => {
                let next = env.inputs.as_ref().and_then(|q| q.borrow_mut().pop_front());
                match next {
                    Some(jv) => out(jv),
                    None => Err("break".to_string().into()),
                }
            }
            "inputs" => {
                if let Some(q) = &env.inputs {
                    loop {
                        let next = q.borrow_mut().pop_front();
                        match next {
                            Some(jv) => out(jv)?,
                            None => break,
                        }
                    }
                }
                Ok(())
            }
            "tostream" => jq_tostream(v, &mut Vec::new(), out),
            "fromstream" => jq_fromstream(&args[0], v, env, out),
            "builtins" => {
                const BUILTIN_LIST: &[&str] = &[
                    "add/0", "add/1", "all/0", "all/1", "all/2", "any/0", "any/1", "any/2",
                    "arrays/0", "ascii_downcase/0", "ascii_upcase/0", "abs/0", "acos/0", "asin/0", "atan/0", "atan2/2",
                    "booleans/0", "bsearch/1", "builtins/0", "capture/1", "capture/2", "cbrt/0", "ceil/0",
                    "combinations/0", "combinations/1", "contains/1", "cos/0", "debug/0", "debug/1", "del/1", "delpaths/1",
                    "empty/0", "endswith/1", "env/0", "error/0", "error/1", "exp/0", "exp2/0", "explode/0",
                    "fabs/0", "first/0", "first/1", "flatten/0", "flatten/1", "floor/0", "fmax/2", "fmin/2", "fmod/2",
                    "from_entries/0", "fromdate/0", "fromdateiso8601/0", "fromjson/0", "fromstream/1",
                    "getpath/1", "gmtime/0", "group_by/1", "gsub/2", "gsub/3", "halt/0", "halt_error/0", "halt_error/1",
                    "has/1", "hypot/2", "implode/0", "in/1", "IN/1", "IN/2", "INDEX/1", "INDEX/2",
                    "index/1", "indices/1", "infinite/0", "input/0", "inputs/0", "inside/1", "isempty/1",
                    "isfinite/0", "isinfinite/0", "isnan/0", "isnormal/0", "iterables/0",
                    "JOIN/3", "JOIN/4", "join/1", "keys/0", "keys_unsorted/0", "last/0", "last/1", "leaf_paths/0",
                    "length/0", "limit/2", "log/0", "log10/0", "log2/0", "ltrim/0", "ltrimstr/1",
                    "map/1", "map_values/1", "match/1", "match/2", "max/0", "max_by/1", "min/0", "min_by/1", "mktime/0",
                    "nan/0", "not/0", "now/0", "nth/1", "nth/2", "nulls/0", "numbers/0", "objects/0",
                    "path/1", "paths/0", "paths/1", "pick/1", "pow/2", "range/1", "range/2", "range/3",
                    "recurse/0", "recurse/1", "recurse/2", "remainder/2", "repeat/1", "reverse/0", "rindex/1",
                    "round/0", "rtrim/0", "rtrimstr/1", "scalars/0", "scan/1", "scan/2", "select/1", "setpath/2",
                    "sin/0", "skip/2", "sort/0", "sort_by/1", "split/1", "split/2", "splits/1", "splits/2", "sqrt/0",
                    "startswith/1", "stderr/0", "strftime/1", "strings/0", "strptime/1", "sub/2", "sub/3",
                    "tan/0", "test/1", "test/2", "to_entries/0", "toboolean/0", "todate/0", "todateiso8601/0", "tojson/0", "tonumber/0",
                    "tostream/0", "tostring/0", "transpose/0", "trim/0", "trimstr/1", "trunc/0", "type/0",
                    "unique/0", "unique_by/1", "until/2", "utf8bytelength/0", "values/0", "walk/1", "while/2", "with_entries/1",
                ];
                out(J::Arr(Rc::new(BUILTIN_LIST.iter().map(|&s| J::Str(Rc::from(s))).collect())))
            }
            "cbrt" | "log" | "log10" | "log2" | "exp" | "exp2" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" => match v {
                J::Num(n, _) => {
                    let r = match *name {
                        "cbrt" => n.cbrt(),
                        "log" => n.ln(),
                        "log10" => n.log10(),
                        "log2" => n.log2(),
                        "exp" => n.exp(),
                        "exp2" => n.exp2(),
                        "sin" => n.sin(),
                        "cos" => n.cos(),
                        "tan" => n.tan(),
                        "asin" => n.asin(),
                        "acos" => n.acos(),
                        _ => n.atan(),
                    };
                    out(J::num(r))
                }
                _ => Err(format!("{} ({}) number required", v.kind(), short(v)).into()),
            },
            "pow" | "atan2" | "hypot" | "fmin" | "fmax" | "fmod" | "remainder" => {
                eval(&args[0], v, env, &mut |a| {
                    let J::Num(x, _) = a else {
                        return Err(format!("{}() requires numeric arguments", name).into());
                    };
                    eval(&args[1], v, env, &mut |b| {
                        let J::Num(y, _) = b else {
                            return Err(format!("{}() requires numeric arguments", name).into());
                        };
                        let r = match *name {
                            "pow" => x.powf(y),
                            "atan2" => x.atan2(y),
                            "hypot" => x.hypot(y),
                            "fmin" => x.min(y),
                            "fmax" => x.max(y),
                            "fmod" => x % y,
                            _ => x - (x / y).round_ties_even() * y,
                        };
                        out(J::num(r))
                    })
                })
            }
            "walk" => jq_walk(v, &args[0], env, 0, out),
            "recurse" => {
                if args.is_empty() {
                    eval_recurse(v, 0, out)
                } else if args.len() == 1 {
                    jq_recurse_fn(&args[0], None, v, env, 0, out)
                } else {
                    jq_recurse_fn(&args[0], Some(&args[1]), v, env, 0, out)
                }
            }
            "pick" => {
                let ps = all_paths(&args[0], v, env)?;
                let mut acc = J::Null;
                for p in ps {
                    let val = getpath(v, &p)?;
                    acc = setpath_owned(acc, &p, val)?;
                }
                out(acc)
            }
            "now" => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64());
                out(J::num(secs))
            }
            "gmtime" => match v {
                J::Num(n, _) if n.is_finite() => out(jq_epoch_to_tm_j(*n)),
                _ => Err("gmtime requires a numeric input".to_string().into()),
            },
            "mktime" => match v {
                J::Arr(a) => out(J::num(jq_tm_to_epoch(a)?)),
                _ => Err("mktime requires parsed datetime inputs".to_string().into()),
            },
            "todate" | "todateiso8601" => match v {
                J::Num(n, _) if n.is_finite() => out(J::Str(jq_format_iso8601(*n).into())),
                _ => Err(format!("{} requires a numeric input", name).into()),
            },
            "fromdate" | "fromdateiso8601" => match v {
                J::Str(s) => out(J::num(jq_parse_iso8601(s)?)),
                _ => Err(format!("{} requires a string input", name).into()),
            },
            "strftime" => eval(&args[0], v, env, &mut |fv| {
                let J::Str(fmt) = fv else {
                    return Err("strftime/1 requires a string format".to_string().into());
                };
                let tm = match v {
                    J::Num(n, _) if n.is_finite() => jq_epoch_to_tm_arr(*n),
                    J::Arr(a) => jq_jarr_to_tm(a)?,
                    _ => return Err("strftime/1 requires parsed datetime inputs".to_string().into()),
                };
                out(J::Str(jq_strftime(&fmt, &tm).into()))
            }),
            "strptime" => eval(&args[0], v, env, &mut |fv| {
                let J::Str(fmt) = fv else {
                    return Err("strptime/1 requires a string format".to_string().into());
                };
                let J::Str(s) = v else {
                    return Err("strptime/1 requires string inputs and arguments".to_string().into());
                };
                out(jq_strptime(s, &fmt)?)
            }),
            "halt" => Err(JE { msg: String::new(), pass: JQ_HALT_PASS, val: Some(J::num(0.0)) }),
            "halt_error" => {
                let code = if args.is_empty() {
                    5.0
                } else {
                    let mut cval = None;
                    eval(&args[0], v, env, &mut |cv| {
                        if cval.is_none() {
                            cval = Some(cv);
                        }
                        Ok(())
                    })?;
                    match cval {
                        Some(J::Num(n, _)) if n.is_finite() => n,
                        _ => return Err("halt_error/1: number required".to_string().into()),
                    }
                };
                let msg = match v {
                    J::Null => String::new(),
                    J::Str(s) => s.to_string(),
                    other => {
                        let mut buf = String::new();
                        dump(&mut buf, other, None, 0, false);
                        buf
                    }
                };
                Err(JE { msg, pass: JQ_HALT_PASS, val: Some(J::num(code)) })
            }
            "test" | "match" | "capture" | "scan" | "splits" => {
                let J::Str(s) = v else {
                    return Err(format!("{} ({}) cannot be matched, as it is not a string", v.kind(), short(v)).into());
                };
                let run_rx = |pat: &str, flags: &str, out: &mut dyn FnMut(J) -> R| -> R {
                    let (rx, global) = jq_compile_regex(pat, flags)?;
                    match *name {
                        "test" => out(J::Bool(rx.is_match(s))),
                        "match" => {
                            if global {
                                for caps in rx.captures_iter(s) {
                                    out(jq_match_obj(s, &rx, &caps))?;
                                }
                                Ok(())
                            } else if let Some(caps) = rx.captures(s) {
                                out(jq_match_obj(s, &rx, &caps))
                            } else {
                                Ok(())
                            }
                        }
                        "capture" => {
                            if global {
                                for caps in rx.captures_iter(s) {
                                    out(jq_capture_obj(&rx, &caps))?;
                                }
                                Ok(())
                            } else if let Some(caps) = rx.captures(s) {
                                out(jq_capture_obj(&rx, &caps))
                            } else {
                                Ok(())
                            }
                        }
                        "scan" => {
                            let ncap = rx.captures_len();
                            for caps in rx.captures_iter(s) {
                                if ncap <= 1 {
                                    let m = caps.get(0).unwrap();
                                    out(J::Str(m.as_str().into()))?;
                                } else {
                                    let mut arr = Vec::with_capacity(ncap - 1);
                                    for gi in 1..ncap {
                                        arr.push(match caps.get(gi) {
                                            Some(m) => J::Str(m.as_str().into()),
                                            None => J::Null,
                                        });
                                    }
                                    out(J::Arr(Rc::new(arr)))?;
                                }
                            }
                            Ok(())
                        }
                        "splits" => {
                            for piece in rx.split(s) {
                                out(J::Str(piece.into()))?;
                            }
                            Ok(())
                        }
                        _ => unreachable!(),
                    }
                };
                if args.len() == 1 {
                    eval(&args[0], v, env, &mut |pv| match &pv {
                        J::Str(pat) => run_rx(pat, "", out),
                        J::Arr(a) if !a.is_empty() && a.len() <= 2 => {
                            let J::Str(pat) = &a[0] else {
                                return Err("regex pattern must be a string".to_string().into());
                            };
                            let flags = match a.get(1) {
                                None | Some(J::Null) => "",
                                Some(J::Str(fl)) => fl.as_ref(),
                                _ => return Err("regex flags must be a string".to_string().into()),
                            };
                            run_rx(pat, flags, out)
                        }
                        _ => Err("regex pattern must be a string".to_string().into()),
                    })
                } else {
                    eval(&args[0], v, env, &mut |pv| {
                        let J::Str(pat) = pv else {
                            return Err("regex pattern must be a string".to_string().into());
                        };
                        eval(&args[1], v, env, &mut |fv| {
                            let flags = match &fv {
                                J::Str(fl) => fl.as_ref(),
                                J::Null => "",
                                _ => return Err("regex flags must be a string".to_string().into()),
                            };
                            run_rx(&pat, flags, out)
                        })
                    })
                }
            }
            "sub" | "gsub" => {
                let J::Str(s) = v else {
                    return Err(format!("{} ({}) cannot be matched, as it is not a string", v.kind(), short(v)).into());
                };
                let is_global = *name == "gsub";
                let run_sub = |pat: &str, flags: &str, out: &mut dyn FnMut(J) -> R| -> R {
                    let (rx, _) = jq_compile_regex(pat, flags)?;
                    jq_sub_str(s, &rx, &args[1], is_global, env, out)
                };
                if args.len() == 2 {
                    eval(&args[0], v, env, &mut |pv| {
                        let J::Str(pat) = pv else {
                            return Err("regex pattern must be a string".to_string().into());
                        };
                        run_sub(&pat, "", out)
                    })
                } else {
                    eval(&args[0], v, env, &mut |pv| {
                        let J::Str(pat) = pv else {
                            return Err("regex pattern must be a string".to_string().into());
                        };
                        eval(&args[2], v, env, &mut |fv| {
                            let flags = match &fv {
                                J::Str(fl) => fl.as_ref(),
                                J::Null => "",
                                _ => return Err("regex flags must be a string".to_string().into()),
                            };
                            run_sub(&pat, flags, out)
                        })
                    })
                }
            }
            "ascii_downcase" => match v {
                J::Str(s) => out(J::Str(s.to_ascii_lowercase().into())),
                _ => Err(format!("{} ({}) is not a string", v.kind(), short(v)).into()),
            },
            "ascii_upcase" => match v {
                J::Str(s) => out(J::Str(s.to_ascii_uppercase().into())),
                _ => Err(format!("{} ({}) is not a string", v.kind(), short(v)).into()),
            },
            "tostring" => match v {
                J::Str(_) => out(v.clone()),
                other => {
                    let mut buf = String::new();
                    dump(&mut buf, other, None, 0, false);
                    out(J::Str(buf.into()))
                }
            },
            "toboolean" => match v {
                J::Bool(b) => out(J::Bool(*b)),
                J::Str(s) if s.as_ref() == "true" => out(J::Bool(true)),
                J::Str(s) if s.as_ref() == "false" => out(J::Bool(false)),
                _ => Err(format!("{} ({}) cannot be parsed as a boolean", v.kind(), short(v)).into()),
            },
            "tonumber" => match v {
                J::Num(..) => out(v.clone()),
                J::Str(s) => {
                    let mut p = Parser::new(s.as_bytes());
                    match p.value(0) {
                        Ok(num @ J::Num(..)) if p.i == s.len() => out(num),
                        _ => Err(format!("string ({}) cannot be parsed as a number", short(v)).into()),
                    }
                }
                _ => Err(format!("{} ({}) cannot be parsed as a number", v.kind(), short(v)).into()),
            },
            "startswith" | "endswith" => {
                let is_start = *name == "startswith";
                eval(&args[0], v, env, &mut |arg| match (v, &arg) {
                    (J::Str(s), J::Str(p)) => {
                        let b = if is_start { s.starts_with(p.as_ref()) } else { s.ends_with(p.as_ref()) };
                        out(J::Bool(b))
                    }
                    _ => Err(format!("{}() requires string inputs", name).into()),
                })
            }
            "ltrimstr" | "rtrimstr" | "trimstr" => {
                let kind = *name;
                eval(&args[0], v, env, &mut |arg| match (v, &arg) {
                    (J::Str(s), J::Str(p)) => {
                        let trimmed = match kind {
                            "ltrimstr" => s.strip_prefix(p.as_ref()).unwrap_or(s),
                            "rtrimstr" => s.strip_suffix(p.as_ref()).unwrap_or(s),
                            _ => {
                                let t = s.strip_prefix(p.as_ref()).unwrap_or(s);
                                t.strip_suffix(p.as_ref()).unwrap_or(t)
                            }
                        };
                        out(J::Str(trimmed.into()))
                    }
                    _ => out(v.clone()),
                })
            }
            "split" => {
                if args.len() == 1 {
                    eval(&args[0], v, env, &mut |sep| match (v, &sep) {
                        (J::Str(s), J::Str(d)) => {
                            let parts: Vec<J> = if d.is_empty() {
                                s.chars().map(|c| J::Str(c.to_string().into())).collect()
                            } else if s.is_empty() {
                                Vec::new()
                            } else {
                                s.split(d.as_ref()).map(|p| J::Str(p.into())).collect()
                            };
                            out(J::Arr(Rc::new(parts)))
                        }
                        _ => Err("split input and separator must be strings".to_string().into()),
                    })
                } else {
                    let J::Str(s) = v else {
                        return Err("split input and separator must be strings".to_string().into());
                    };
                    eval(&args[0], v, env, &mut |pv| {
                        let J::Str(pat) = pv else {
                            return Err("split input and separator must be strings".to_string().into());
                        };
                        eval(&args[1], v, env, &mut |fv| {
                            let flags = match &fv {
                                J::Str(fl) => fl.as_ref(),
                                J::Null => "",
                                _ => return Err("regex flags must be a string".to_string().into()),
                            };
                            let (rx, _) = jq_compile_regex(&pat, flags)?;
                            let parts: Vec<J> = rx.split(s).map(|p| J::Str(p.into())).collect();
                            out(J::Arr(Rc::new(parts)))
                        })
                    })
                }
            }
            "join" => eval(&args[0], v, env, &mut |sep| {
                let J::Str(d) = sep else {
                    return Err("join separator must be a string".to_string().into());
                };
                let push_item = |buf: &mut String, item: &J| -> Result<(), JE> {
                    match item {
                        J::Null => {}
                        J::Bool(b) => buf.push_str(if *b { "true" } else { "false" }),
                        J::Str(s) => buf.push_str(s),
                        J::Num(x, lit) => match lit {
                            Some(l) => buf.push_str(l),
                            None if x.is_finite() && x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 => {
                                if *x == 0.0 {
                                    buf.push_str(if x.is_sign_negative() { "-0" } else { "0" });
                                } else {
                                    push_i64_fast(buf, *x as i64);
                                }
                            }
                            None => buf.push_str(&fmt_num(*x)),
                        },
                        other => {
                            return Err(format!("string ({}) and {} ({}) cannot be added", short(&J::Str(d.clone())), other.kind(), short(other)).into());
                        }
                    }
                    Ok(())
                };
                let mut buf = String::new();
                match v {
                    J::Arr(a) => {
                        buf.reserve(a.len() * 8);
                        for (i, item) in a.iter().enumerate() {
                            if i > 0 {
                                buf.push_str(&d);
                            }
                            push_item(&mut buf, item)?;
                        }
                    }
                    J::Obj(o) => {
                        buf.reserve(o.len() * 8);
                        for (i, (_, item)) in o.iter().enumerate() {
                            if i > 0 {
                                buf.push_str(&d);
                            }
                            push_item(&mut buf, item)?;
                        }
                    }
                    _ => {
                        return Err(format!(
                            "Cannot iterate over {}{}",
                            v.kind(),
                            if matches!(v, J::Null) { String::new() } else { format!(" ({})", short(v)) }
                        )
                        .into());
                    }
                }
                out(J::Str(buf.into()))
            }),
            "contains" => eval(&args[0], v, env, &mut |arg| out(J::Bool(jq_contains(v, &arg)?))),
            "inside" => eval(&args[0], v, env, &mut |arg| out(J::Bool(jq_contains(&arg, v)?))),
            "numbers" => if matches!(v, J::Num(..)) { out(v.clone()) } else { Ok(()) },
            "strings" => if matches!(v, J::Str(..)) { out(v.clone()) } else { Ok(()) },
            "booleans" => if matches!(v, J::Bool(..)) { out(v.clone()) } else { Ok(()) },
            "nulls" => if matches!(v, J::Null) { out(v.clone()) } else { Ok(()) },
            "arrays" => if matches!(v, J::Arr(..)) { out(v.clone()) } else { Ok(()) },
            "objects" => if matches!(v, J::Obj(..)) { out(v.clone()) } else { Ok(()) },
            "iterables" => if matches!(v, J::Arr(..) | J::Obj(..)) { out(v.clone()) } else { Ok(()) },
            "scalars" => if !matches!(v, J::Arr(..) | J::Obj(..)) { out(v.clone()) } else { Ok(()) },
            _ => Err(format!("unsupported: {}", name).into()),
        },
    }
}

#[inline(never)]
fn jq_index_positions(hay: &J, needle: &J) -> Result<Vec<usize>, JE> {
    match (hay, needle) {
        (J::Str(s), J::Str(pat)) => {
            if pat.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            let pbytes = pat.as_bytes();
            let sbytes = s.as_bytes();
            let mut char_idx = 0usize;
            for (bi, _) in s.char_indices() {
                if bi + pbytes.len() <= sbytes.len() && &sbytes[bi..bi + pbytes.len()] == pbytes {
                    out.push(char_idx);
                }
                char_idx += 1;
            }
            Ok(out)
        }
        (J::Arr(a), J::Arr(sub)) => {
            if sub.is_empty() || sub.len() > a.len() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for i in 0..=a.len() - sub.len() {
                if a[i..i + sub.len()].iter().zip(sub.iter()).all(|(x, y)| cmp(x, y).is_eq()) {
                    out.push(i);
                }
            }
            Ok(out)
        }
        (J::Arr(a), item) => {
            let mut out = Vec::new();
            for (i, x) in a.iter().enumerate() {
                if cmp(x, item).is_eq() {
                    out.push(i);
                }
            }
            Ok(out)
        }
        (J::Null, _) => Ok(Vec::new()),
        _ => Err(format!("Cannot index {} with {}", hay.kind(), needle.kind()).into()),
    }
}

fn jq_val_to_path_segs(pv: &J) -> Result<Path, JE> {
    let J::Arr(a) = pv else {
        return Err("Path must be specified as an array".to_string().into());
    };
    let mut segs = Vec::with_capacity(a.len());
    for item in a.iter() {
        match item {
            J::Str(_) | J::Num(..) => segs.push(PathSeg::Key(item.clone())),
            other => return Err(format!("Cannot index with {}", other.kind()).into()),
        }
    }
    Ok(segs)
}

fn jq_emit_paths(
    v: &J,
    cur: &mut Vec<J>,
    pred: Option<&F>,
    env: &Env,
    out: &mut dyn FnMut(J) -> R,
) -> R {
    if cur.len() > MAX_EVAL_DEPTH as usize {
        return Err(JE::from(format!(
            "filter nested too deeply when evaluated (more than {} levels)",
            MAX_EVAL_DEPTH
        )));
    }
    match v {
        J::Arr(a) => {
            for (i, x) in a.iter().enumerate() {
                cur.push(J::num(i as f64));
                let emit = match pred {
                    None => true,
                    Some(f) => collect(f, x, env)?.iter().any(J::truthy),
                };
                if emit {
                    out(J::Arr(Rc::new(cur.clone())))?;
                }
                jq_emit_paths(x, cur, pred, env, out)?;
                cur.pop();
            }
        }
        J::Obj(o) => {
            for (k, x) in o.iter() {
                cur.push(J::Str(k.clone()));
                let emit = match pred {
                    None => true,
                    Some(f) => collect(f, x, env)?.iter().any(J::truthy),
                };
                if emit {
                    out(J::Arr(Rc::new(cur.clone())))?;
                }
                jq_emit_paths(x, cur, pred, env, out)?;
                cur.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

fn jq_walk(v: &J, f: &F, env: &Env, depth: usize, out: &mut dyn FnMut(J) -> R) -> R {
    if depth > MAX_EVAL_DEPTH as usize {
        return Err(JE::from(format!(
            "filter nested too deeply when evaluated (more than {} levels)",
            MAX_EVAL_DEPTH
        )));
    }
    let transformed = match v {
        J::Arr(a) => {
            let mut items = Vec::with_capacity(a.len());
            for x in a.iter() {
                jq_walk(x, f, env, depth + 1, &mut |y| {
                    items.push(y);
                    Ok(())
                })?;
            }
            J::Arr(Rc::new(items))
        }
        J::Obj(o) => {
            let mut obj = JObj::with_capacity(o.len());
            for (k, x) in o.iter() {
                let mut val = None;
                jq_walk(x, f, env, depth + 1, &mut |y| {
                    if val.is_none() {
                        val = Some(y);
                    }
                    Ok(())
                })?;
                if let Some(yv) = val {
                    obj.insert(k.clone(), yv);
                }
            }
            J::Obj(Rc::new(obj))
        }
        other => other.clone(),
    };
    eval(f, &transformed, env, out)
}

fn jq_tostream(v: &J, path: &mut Vec<J>, out: &mut dyn FnMut(J) -> R) -> R {
    match v {
        J::Arr(a) if !a.is_empty() => {
            for (idx, item) in a.iter().enumerate() {
                path.push(J::num(idx as f64));
                jq_tostream(item, path, out)?;
                path.pop();
            }
            path.push(J::num((a.len() - 1) as f64));
            let close = J::Arr(Rc::new(vec![J::Arr(Rc::new(path.clone()))]));
            path.pop();
            out(close)
        }
        J::Obj(o) if !o.is_empty() => {
            let mut last_k: Option<Rc<str>> = None;
            for (k, val) in o.iter() {
                last_k = Some(k.clone());
                path.push(J::Str(k.clone()));
                jq_tostream(val, path, out)?;
                path.pop();
            }
            if let Some(lk) = last_k {
                path.push(J::Str(lk));
                let close = J::Arr(Rc::new(vec![J::Arr(Rc::new(path.clone()))]));
                path.pop();
                out(close)?;
            }
            Ok(())
        }
        _ => out(J::Arr(Rc::new(vec![J::Arr(Rc::new(path.clone())), v.clone()]))),
    }
}

fn jq_fromstream(stream: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    let mut acc: Option<J> = None;
    eval(stream, v, env, &mut |ev| {
        let J::Arr(a) = &ev else {
            return Err("fromstream expects stream array items".to_string().into());
        };
        if a.is_empty() || a.len() > 2 {
            return Err("fromstream expects [path, value] or [path]".to_string().into());
        }
        let J::Arr(p_arr) = &a[0] else {
            return Err("fromstream path must be an array".to_string().into());
        };
        if a.len() == 2 {
            if p_arr.is_empty() {
                return out(a[1].clone());
            }
            let segs = jq_val_to_path_segs(&a[0])?;
            let cur = acc.take().unwrap_or(J::Null);
            acc = Some(setpath_owned(cur, &segs, a[1].clone())?);
        } else if p_arr.len() == 1 {
            if let Some(done) = acc.take() {
                out(done)?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

fn jq_uses_input(f: &F) -> bool {
    match f {
        F::Call("input" | "inputs", a) if a.is_empty() => true,
        F::Call(_, args) => args.iter().any(jq_uses_input),
        F::Pipe(a, b) | F::Bin(_, a, b) | F::And(a, b) | F::Or(a, b) | F::Alt(a, b) | F::Update(_, a, b) => {
            jq_uses_input(a) || jq_uses_input(b)
        }
        F::Index(a, b, _) => jq_uses_input(a) || jq_uses_input(b),
        F::Slice(t, a, b, _) => {
            jq_uses_input(t) || a.as_deref().is_some_and(jq_uses_input) || b.as_deref().is_some_and(jq_uses_input)
        }
        F::Iterate(a, _) | F::Try(a) | F::Neg(a) | F::Label(_, a) => jq_uses_input(a),
        F::TryCatch(a, b) => jq_uses_input(a) || b.as_deref().is_some_and(jq_uses_input),
        F::If(c, t, e) => jq_uses_input(c) || jq_uses_input(t) || jq_uses_input(e),
        F::Bind(bx) => jq_uses_input(&bx.0) || jq_uses_input(&bx.2),
        F::Reduce(bx) => jq_uses_input(&bx.0) || jq_uses_input(&bx.2) || jq_uses_input(&bx.3),
        F::Foreach(bx) => {
            jq_uses_input(&bx.0)
                || jq_uses_input(&bx.2)
                || jq_uses_input(&bx.3)
                || bx.4.as_ref().is_some_and(jq_uses_input)
        }
        F::Collect(opt) => opt.as_deref().is_some_and(jq_uses_input),
        F::Comma(xs) => xs.iter().any(jq_uses_input),
        F::Object(ps) => ps.iter().any(|(k, v)| jq_uses_input(k) || jq_uses_input(v)),
        F::StrInterp(ps) => ps.iter().any(|p| matches!(p, StrPart::Expr(e) if jq_uses_input(e))),
        _ => false,
    }
}

fn jq_recurse_fn(
    f: &F,
    cond: Option<&F>,
    v: &J,
    env: &Env,
    depth: usize,
    out: &mut dyn FnMut(J) -> R,
) -> R {
    if depth > 256 {
        return Err("recursion depth limit exceeded".to_string().into());
    }
    out(v.clone())?;
    eval(f, v, env, &mut |next| {
        if let Some(cf) = cond {
            let mut keep = false;
            eval(cf, &next, env, &mut |cv| {
                if cv.truthy() {
                    keep = true;
                }
                Ok(())
            })?;
            if keep {
                jq_recurse_fn(f, cond, &next, env, depth + 1, out)?;
            }
            Ok(())
        } else {
            jq_recurse_fn(f, None, &next, env, depth + 1, out)
        }
    })
}

fn jq_civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

fn jq_days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m64 = m as u64;
    let doy = (153 * (if m64 > 2 { m64 - 3 } else { m64 + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

fn jq_epoch_to_tm_arr(secs: f64) -> [i64; 8] {
    let total = secs.floor() as i64;
    let days = total.div_euclid(86400);
    let rem = total.rem_euclid(86400);
    let (y, m, d) = jq_civil_from_days(days);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let wday = (days + 4).rem_euclid(7);
    let yday = days - jq_days_from_civil(y, 1, 1);
    [y, (m - 1) as i64, d as i64, hour, min, sec, wday, yday]
}

fn jq_epoch_to_tm_j(secs: f64) -> J {
    let tm = jq_epoch_to_tm_arr(secs);
    J::Arr(Rc::new(tm.iter().map(|&x| J::num(x as f64)).collect()))
}

fn jq_jarr_to_tm(a: &[J]) -> Result<[i64; 8], JE> {
    if a.len() < 6 {
        return Err("datetime array must have at least 6 elements".to_string().into());
    }
    let mut tm = [0i64; 8];
    for (i, slot) in tm.iter_mut().enumerate().take(a.len().min(8)) {
        match a[i] {
            J::Num(n, _) if n.is_finite() => *slot = n.trunc() as i64,
            _ => return Err("datetime elements must be numbers".to_string().into()),
        }
    }
    let days = jq_days_from_civil(tm[0], (tm[1] + 1).clamp(1, 12) as u32, tm[2].clamp(1, 31) as u32);
    if a.len() < 7 {
        tm[6] = (days + 4).rem_euclid(7);
    }
    if a.len() < 8 {
        tm[7] = days - jq_days_from_civil(tm[0], 1, 1);
    }
    Ok(tm)
}

fn jq_tm_to_epoch(a: &[J]) -> Result<f64, JE> {
    if a.len() < 6 {
        return Err("mktime requires parsed datetime inputs".to_string().into());
    }
    let get = |idx: usize| -> Result<i64, JE> {
        match a.get(idx) {
            Some(J::Num(n, _)) if n.is_finite() => Ok(n.trunc() as i64),
            _ => Err("mktime requires parsed datetime inputs".to_string().into()),
        }
    };
    let y0 = get(0)?;
    let m0 = get(1)?;
    let d0 = get(2)?;
    let h = get(3)?;
    let min = get(4)?;
    let sec = get(5)?;
    let y = y0 + m0.div_euclid(12);
    let m = (m0.rem_euclid(12) + 1) as u32;
    let base_days = jq_days_from_civil(y, m, 1) + (d0 - 1);
    let total = base_days * 86400 + h * 3600 + min * 60 + sec;
    Ok(total as f64)
}

fn jq_format_iso8601(secs: f64) -> String {
    let tm = jq_epoch_to_tm_arr(secs);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", tm[0], tm[1] + 1, tm[2], tm[3], tm[4], tm[5])
}

fn jq_parse_iso8601(s: &str) -> Result<f64, JE> {
    let b = s.as_bytes();
    let parse_u = |sl: &[u8]| -> Option<i64> {
        if sl.is_empty() || !sl.iter().all(u8::is_ascii_digit) { return None; }
        std::str::from_utf8(sl).ok()?.parse::<i64>().ok()
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':' {
        return Err(format!("date \"{}\" does not match format \"%Y-%m-%dT%H:%M:%SZ\"", s).into());
    }
    let (Some(y), Some(m), Some(d), Some(h), Some(mi), Some(se)) = (
        parse_u(&b[0..4]), parse_u(&b[5..7]), parse_u(&b[8..10]),
        parse_u(&b[11..13]), parse_u(&b[14..16]), parse_u(&b[17..19]),
    ) else {
        return Err(format!("date \"{}\" does not match format \"%Y-%m-%dT%H:%M:%SZ\"", s).into());
    };
    let mut rest = &b[19..];
    let mut frac = 0.0f64;
    if rest.first() == Some(&b'.') {
        rest = &rest[1..];
        let mut k = 0usize;
        while k < rest.len() && rest[k].is_ascii_digit() { k += 1; }
        if k == 0 {
            return Err(format!("date \"{}\" does not match format \"%Y-%m-%dT%H:%M:%SZ\"", s).into());
        }
        if let Ok(fs) = std::str::from_utf8(&rest[..k]) {
            frac = format!("0.{}", fs).parse::<f64>().unwrap_or(0.0);
        }
        rest = &rest[k..];
    }
    if rest != b"Z" && rest != b"z" {
        return Err(format!("date \"{}\" does not match format \"%Y-%m-%dT%H:%M:%SZ\"", s).into());
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return Err(format!("date \"{}\" out of range", s).into());
    }
    let days = jq_days_from_civil(y, m as u32, d as u32);
    Ok((days * 86400 + h * 3600 + mi * 60 + se) as f64 + frac)
}

fn jq_strftime(fmt: &str, tm: &[i64; 8]) -> String {
    const WDAY_S: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const WDAY_L: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MON_S: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const MON_L: [&str; 12] = [
        "January", "February", "March", "April", "May", "June",
        "July", "August", "September", "October", "November", "December",
    ];
    let mut out = String::with_capacity(fmt.len() + 16);
    let bs = fmt.as_bytes();
    let mut i = 0usize;
    while i < bs.len() {
        if bs[i] == b'%' && i + 1 < bs.len() {
            i += 1;
            match bs[i] {
                b'%' => out.push('%'),
                b'Y' => out.push_str(&format!("{:04}", tm[0])),
                b'm' => out.push_str(&format!("{:02}", tm[1] + 1)),
                b'd' => out.push_str(&format!("{:02}", tm[2])),
                b'e' => out.push_str(&format!("{:2}", tm[2])),
                b'H' => out.push_str(&format!("{:02}", tm[3])),
                b'I' => {
                    let h12 = match tm[3] % 12 { 0 => 12, x => x };
                    out.push_str(&format!("{:02}", h12));
                }
                b'M' => out.push_str(&format!("{:02}", tm[4])),
                b'S' => out.push_str(&format!("{:02}", tm[5])),
                b'F' => out.push_str(&format!("{:04}-{:02}-{:02}", tm[0], tm[1] + 1, tm[2])),
                b'T' => out.push_str(&format!("{:02}:{:02}:{:02}", tm[3], tm[4], tm[5])),
                b'a' => out.push_str(WDAY_S[(tm[6].rem_euclid(7)) as usize]),
                b'A' => out.push_str(WDAY_L[(tm[6].rem_euclid(7)) as usize]),
                b'b' | b'h' => out.push_str(MON_S[(tm[1].rem_euclid(12)) as usize]),
                b'B' => out.push_str(MON_L[(tm[1].rem_euclid(12)) as usize]),
                b'p' => out.push_str(if tm[3] < 12 { "AM" } else { "PM" }),
                b'w' => out.push_str(&format!("{}", tm[6].rem_euclid(7))),
                b'u' => out.push_str(&format!("{}", match tm[6].rem_euclid(7) { 0 => 7, x => x })),
                b'j' => out.push_str(&format!("{:03}", tm[7] + 1)),
                b's' => {
                    let days = jq_days_from_civil(tm[0], (tm[1] + 1).clamp(1, 12) as u32, tm[2].clamp(1, 31) as u32);
                    out.push_str(&format!("{}", days * 86400 + tm[3] * 3600 + tm[4] * 60 + tm[5]));
                }
                b'Z' => out.push_str("UTC"),
                b'z' => out.push_str("+0000"),
                b'n' => out.push('\n'),
                b't' => out.push('\t'),
                other => {
                    out.push('%');
                    out.push(other as char);
                }
            }
            i += 1;
        } else {
            let ch = fmt[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn jq_strptime(s: &str, fmt: &str) -> Result<J, JE> {
    let sb = s.as_bytes();
    let fb = fmt.as_bytes();
    let (mut si, mut fi) = (0usize, 0usize);
    let (mut year, mut mon, mut mday, mut hour, mut min, mut sec) = (1970i64, 1i64, 1i64, 0i64, 0i64, 0i64);
    let take_digits = |sb: &[u8], si: &mut usize, max_n: usize| -> Option<i64> {
        let start = *si;
        while *si < sb.len() && (*si - start) < max_n && sb[*si].is_ascii_digit() {
            *si += 1;
        }
        if *si == start { return None; }
        std::str::from_utf8(&sb[start..*si]).ok()?.parse::<i64>().ok()
    };
    let fail = || JE::from(format!("date \"{}\" does not match format \"{}\"", s, fmt));
    while fi < fb.len() {
        if fb[fi] == b'%' && fi + 1 < fb.len() {
            fi += 1;
            let spec = fb[fi];
            fi += 1;
            match spec {
                b'%' => {
                    if sb.get(si) != Some(&b'%') { return Err(fail()); }
                    si += 1;
                }
                b'Y' => year = take_digits(sb, &mut si, 4).ok_or_else(fail)?,
                b'm' => mon = take_digits(sb, &mut si, 2).ok_or_else(fail)?,
                b'd' => mday = take_digits(sb, &mut si, 2).ok_or_else(fail)?,
                b'H' => hour = take_digits(sb, &mut si, 2).ok_or_else(fail)?,
                b'M' => min = take_digits(sb, &mut si, 2).ok_or_else(fail)?,
                b'S' => sec = take_digits(sb, &mut si, 2).ok_or_else(fail)?,
                b'F' => {
                    year = take_digits(sb, &mut si, 4).ok_or_else(fail)?;
                    if sb.get(si) != Some(&b'-') { return Err(fail()); }
                    si += 1;
                    mon = take_digits(sb, &mut si, 2).ok_or_else(fail)?;
                    if sb.get(si) != Some(&b'-') { return Err(fail()); }
                    si += 1;
                    mday = take_digits(sb, &mut si, 2).ok_or_else(fail)?;
                }
                b'T' => {
                    hour = take_digits(sb, &mut si, 2).ok_or_else(fail)?;
                    if sb.get(si) != Some(&b':') { return Err(fail()); }
                    si += 1;
                    min = take_digits(sb, &mut si, 2).ok_or_else(fail)?;
                    if sb.get(si) != Some(&b':') { return Err(fail()); }
                    si += 1;
                    sec = take_digits(sb, &mut si, 2).ok_or_else(fail)?;
                }
                b'Z' => {
                    if sb[si..].starts_with(b"UTC") || sb[si..].starts_with(b"GMT") {
                        si += 3;
                    } else if sb.get(si) == Some(&b'Z') {
                        si += 1;
                    } else {
                        return Err(fail());
                    }
                }
                _ => return Err(fail()),
            }
        } else {
            if sb.get(si) != Some(&fb[fi]) {
                return Err(fail());
            }
            si += 1;
            fi += 1;
        }
    }
    if !(1..=12).contains(&mon) || !(1..=31).contains(&mday) {
        return Err(fail());
    }
    let days = jq_days_from_civil(year, mon as u32, mday as u32);
    let wday = (days + 4).rem_euclid(7);
    let yday = days - jq_days_from_civil(year, 1, 1);
    Ok(J::Arr(Rc::new(vec![
        J::num(year as f64), J::num((mon - 1) as f64), J::num(mday as f64),
        J::num(hour as f64), J::num(min as f64), J::num(sec as f64),
        J::num(wday as f64), J::num(yday as f64),
    ])))
}

fn apply_str_update(cur: &J, op: StrUpdateOp<'_>) -> Result<J, String> {
    match op {
        StrUpdateOp::AsciiUpcase => match cur {
            J::Str(s) => Ok(J::Str(s.to_ascii_uppercase().into())),
            _ => Err(format!("{} ({}) is not a string", cur.kind(), short(cur))),
        },
        StrUpdateOp::AsciiDowncase => match cur {
            J::Str(s) => Ok(J::Str(s.to_ascii_lowercase().into())),
            _ => Err(format!("{} ({}) is not a string", cur.kind(), short(cur))),
        },
        StrUpdateOp::LTrimStr(p) => match cur {
            J::Str(s) => Ok(J::Str(s.strip_prefix(p).unwrap_or(s).into())),
            _ => Ok(cur.clone()),
        },
        StrUpdateOp::RTrimStr(p) => match cur {
            J::Str(s) => Ok(J::Str(s.strip_suffix(p).unwrap_or(s).into())),
            _ => Ok(cur.clone()),
        },
        StrUpdateOp::Trim(mode) => match cur {
            J::Str(s) => {
                let res = match mode {
                    1 => s.trim_start(),
                    2 => s.trim_end(),
                    _ => s.trim(),
                };
                Ok(J::Str(res.into()))
            }
            _ => Err("trim input must be a string".into()),
        },
        StrUpdateOp::SubLit { pat, flags, repl, global, plain_lit } => {
            let J::Str(s) = cur else {
                return Err(format!("{} ({}) cannot be matched, as it is not a string", cur.kind(), short(cur)));
            };
            if plain_lit {
                let sb = s.as_bytes();
                let pb = pat.as_bytes();
                let plen = pb.len();
                if sb.len() < plen {
                    return Ok(cur.clone());
                }
                let b0 = pb[0];
                let find_from = |start: usize| -> Option<usize> {
                    let mut p = start;
                    let lim = sb.len() - plen + 1;
                    while p < lim {
                        let rel = memchr::memchr(b0, &sb[p..lim])?;
                        let hit = p + rel;
                        if plen == 1 || sb[hit..hit + plen] == *pb {
                            return Some(hit);
                        }
                        p = hit + 1;
                    }
                    None
                };
                let Some(first) = find_from(0) else {
                    return Ok(cur.clone());
                };
                if !global {
                    let mut buf = String::with_capacity(s.len() - plen + repl.len());
                    buf.push_str(&s[..first]);
                    buf.push_str(repl);
                    buf.push_str(&s[first + plen..]);
                    return Ok(J::Str(buf.into()));
                }
                let mut buf = String::with_capacity(s.len());
                buf.push_str(&s[..first]);
                buf.push_str(repl);
                let mut last = first + plen;
                while let Some(pos) = find_from(last) {
                    buf.push_str(&s[last..pos]);
                    buf.push_str(repl);
                    last = pos + plen;
                }
                buf.push_str(&s[last..]);
                return Ok(J::Str(buf.into()));
            }
            let (rx, _) = jq_compile_regex(pat, flags).map_err(|e| e.msg)?;
            if global {
                let mut it = rx.find_iter(s);
                let Some(first) = it.next() else {
                    return Ok(cur.clone());
                };
                let mut buf = String::with_capacity(s.len());
                buf.push_str(&s[..first.start()]);
                buf.push_str(repl);
                let mut last = first.end();
                for m in it {
                    buf.push_str(&s[last..m.start()]);
                    buf.push_str(repl);
                    last = m.end();
                }
                buf.push_str(&s[last..]);
                Ok(J::Str(buf.into()))
            } else {
                let Some(m) = rx.find(s) else {
                    return Ok(cur.clone());
                };
                let mut buf = String::with_capacity(s.len() - (m.end() - m.start()) + repl.len());
                buf.push_str(&s[..m.start()]);
                buf.push_str(repl);
                buf.push_str(&s[m.end()..]);
                Ok(J::Str(buf.into()))
            }
        }
    }
}

fn jq_compile_regex(pat: &str, flags: &str) -> Result<(Rc<regex::Regex>, bool), JE> {
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<(String, String), (Rc<regex::Regex>, bool)>> =
            std::cell::RefCell::new(rustc_hash::FxHashMap::default());
    }
    if let Some(hit) = CACHE.with(|c| {
        let m = c.borrow();
        m.iter()
            .find(|((p, f), _)| p == pat && f == flags)
            .map(|(_, (rx, g))| (Rc::clone(rx), *g))
    }) {
        return Ok(hit);
    }
    let mut b = regex::RegexBuilder::new(pat);
    let mut global = false;
    for ch in flags.chars() {
        match ch {
            'g' => global = true,
            'i' => { b.case_insensitive(true); }
            'm' => { b.multi_line(true); }
            's' => { b.dot_matches_new_line(true); }
            'x' => { b.ignore_whitespace(true); }
            'p' => { b.multi_line(true); b.dot_matches_new_line(true); }
            'n' | 'l' => {}
            other => return Err(format!("{} is not a valid regex flag", other).into()),
        }
    }
    let rx = Rc::new(b.build().map_err(|e| JE::from(format!("Regex failure: {}", e)))?);
    CACHE.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() >= 64 {
            m.clear();
        }
        m.insert((pat.to_string(), flags.to_string()), (Rc::clone(&rx), global));
    });
    Ok((rx, global))
}

fn jq_byte_to_char_offset(s: &str, byte_off: usize) -> usize {
    if s.is_ascii() { byte_off } else { s[..byte_off].chars().count() }
}

fn jq_match_obj(s: &str, rx: &regex::Regex, caps: &regex::Captures<'_>) -> J {
    let m0 = caps.get(0).unwrap();
    let off0 = jq_byte_to_char_offset(s, m0.start());
    let len0 = if s.is_ascii() { m0.end() - m0.start() } else { m0.as_str().chars().count() };
    let mut cap_arr = Vec::with_capacity(rx.captures_len().saturating_sub(1));
    let names: Vec<Option<&str>> = rx.capture_names().collect();
    for gi in 1..rx.captures_len() {
        let mut co = JObj::with_capacity(4);
        match caps.get(gi) {
            Some(m) => {
                let off = jq_byte_to_char_offset(s, m.start());
                let clen = if s.is_ascii() { m.end() - m.start() } else { m.as_str().chars().count() };
                co.insert(Rc::from("offset"), J::num(off as f64));
                co.insert(Rc::from("length"), J::num(clen as f64));
                co.insert(Rc::from("string"), J::Str(m.as_str().into()));
            }
            None => {
                co.insert(Rc::from("offset"), J::num(-1.0));
                co.insert(Rc::from("length"), J::num(0.0));
                co.insert(Rc::from("string"), J::Null);
            }
        }
        let nm = names.get(gi).copied().flatten().map_or(J::Null, |n| J::Str(n.into()));
        co.insert(Rc::from("name"), nm);
        cap_arr.push(J::Obj(Rc::new(co)));
    }
    let mut obj = JObj::with_capacity(4);
    obj.insert(Rc::from("offset"), J::num(off0 as f64));
    obj.insert(Rc::from("length"), J::num(len0 as f64));
    obj.insert(Rc::from("string"), J::Str(m0.as_str().into()));
    obj.insert(Rc::from("captures"), J::Arr(Rc::new(cap_arr)));
    J::Obj(Rc::new(obj))
}

fn jq_capture_obj(rx: &regex::Regex, caps: &regex::Captures<'_>) -> J {
    let mut obj = JObj::with_capacity(0);
    for (gi, name_opt) in rx.capture_names().enumerate().skip(1) {
        if let Some(name) = name_opt {
            let val = match caps.get(gi) {
                Some(m) => J::Str(m.as_str().into()),
                None => J::Null,
            };
            obj.insert(Rc::from(name), val);
        }
    }
    J::Obj(Rc::new(obj))
}

fn jq_sub_str(
    s: &str,
    rx: &regex::Regex,
    repl_expr: &F,
    global: bool,
    env: &Env,
    out: &mut dyn FnMut(J) -> R,
) -> R {
    // Fast path: plain string literal replacement (avoid captures engine & per-match JObj alloc).
    if let F::Lit(J::Str(lit)) = repl_expr {
        if global {
            let mut it = rx.find_iter(s);
            let Some(first) = it.next() else {
                return out(J::Str(s.into()));
            };
            let mut buf = String::with_capacity(s.len());
            buf.push_str(&s[..first.start()]);
            buf.push_str(lit);
            let mut last = first.end();
            for m in it {
                buf.push_str(&s[last..m.start()]);
                buf.push_str(lit);
                last = m.end();
            }
            buf.push_str(&s[last..]);
            return out(J::Str(buf.into()));
        } else {
            let Some(m) = rx.find(s) else {
                return out(J::Str(s.into()));
            };
            let mut buf = String::with_capacity(s.len() - (m.end() - m.start()) + lit.len());
            buf.push_str(&s[..m.start()]);
            buf.push_str(lit);
            buf.push_str(&s[m.end()..]);
            return out(J::Str(buf.into()));
        }
    }
    let mut matches: Vec<(usize, usize, J)> = Vec::new();
    if global {
        for caps in rx.captures_iter(s) {
            let m0 = caps.get(0).unwrap();
            matches.push((m0.start(), m0.end(), jq_capture_obj(rx, &caps)));
        }
    } else if let Some(caps) = rx.captures(s) {
        let m0 = caps.get(0).unwrap();
        matches.push((m0.start(), m0.end(), jq_capture_obj(rx, &caps)));
    }
    if matches.is_empty() {
        return out(J::Str(s.into()));
    }
    let mut acc: Vec<String> = vec![String::new()];
    let mut last = 0usize;
    for (ms, me, cap_obj) in matches {
        let prefix = &s[last..ms];
        let reps = collect(repl_expr, &cap_obj, env)?;
        let mut next = Vec::with_capacity(acc.len() * reps.len().max(1));
        for base in &acc {
            for r in &reps {
                let J::Str(rs) = r else {
                    return Err(format!("string and {} ({}) cannot be added", r.kind(), short(r)).into());
                };
                let mut ns = String::with_capacity(base.len() + prefix.len() + rs.len());
                ns.push_str(base);
                ns.push_str(prefix);
                ns.push_str(rs);
                next.push(ns);
            }
        }
        acc = next;
        last = me;
    }
    let tail = &s[last..];
    for mut res in acc {
        res.push_str(tail);
        out(J::Str(res.into()))?;
    }
    Ok(())
}

#[inline(never)]
fn eval_recurse(v: &J, depth: usize, out: &mut dyn FnMut(J) -> R) -> R {
    if depth > MAX_EVAL_DEPTH as usize {
        return Err(JE::from(format!(
            "filter nested too deeply when evaluated (more than {} levels)",
            MAX_EVAL_DEPTH
        )));
    }
    out(v.clone())?;
    match v {
        J::Arr(a) => {
            for x in a.iter() {
                eval_recurse(x, depth + 1, out)?;
            }
        }
        J::Obj(o) => {
            for (_, x) in o.iter() {
                eval_recurse(x, depth + 1, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[inline(never)]
fn eval_format(fmt_name: &str, v: &J, out: &mut dyn FnMut(J) -> R) -> R {
    let to_text = |val: &J| -> String {
        match val {
            J::Str(s) => s.to_string(),
            other => {
                let mut b = String::new();
                dump(&mut b, other, None, 0, false);
                b
            }
        }
    };
    let s = match fmt_name {
        "text" => to_text(v),
        "json" => {
            let mut b = String::new();
            dump(&mut b, v, None, 0, false);
            b
        }
        "csv" => match v {
            J::Arr(a) => {
                let mut b = String::new();
                for (idx, item) in a.iter().enumerate() {
                    if idx > 0 { b.push(','); }
                    match item {
                        J::Null => {}
                        J::Bool(_) | J::Num(..) => dump(&mut b, item, None, 0, false),
                        J::Str(st) => {
                            b.push('"');
                            for ch in st.chars() {
                                if ch == '"' { b.push_str("\"\""); } else { b.push(ch); }
                            }
                            b.push('"');
                        }
                        other => {
                            return Err(format!("{} ({}) is not valid in a csv row", other.kind(), short(other)).into());
                        }
                    }
                }
                b
            }
            other => return Err(format!("{} ({}) cannot be csv-formatted, only array", other.kind(), short(other)).into()),
        },
        "tsv" => match v {
            J::Arr(a) => {
                let mut b = String::new();
                for (idx, item) in a.iter().enumerate() {
                    if idx > 0 { b.push('\t'); }
                    match item {
                        J::Null => {}
                        J::Bool(_) | J::Num(..) => dump(&mut b, item, None, 0, false),
                        J::Str(st) => {
                            for ch in st.chars() {
                                match ch {
                                    '\\' => b.push_str("\\\\"),
                                    '\t' => b.push_str("\\t"),
                                    '\r' => b.push_str("\\r"),
                                    '\n' => b.push_str("\\n"),
                                    _ => b.push(ch),
                                }
                            }
                        }
                        other => {
                            return Err(format!("{} ({}) is not valid in a tsv row", other.kind(), short(other)).into());
                        }
                    }
                }
                b
            }
            other => return Err(format!("{} ({}) cannot be tsv-formatted, only array", other.kind(), short(other)).into()),
        },
        "sh" => {
            let sh_one = |item: &J, b: &mut String| -> Result<(), JE> {
                match item {
                    J::Null => b.push_str("null"),
                    J::Bool(_) | J::Num(..) => dump(b, item, None, 0, false),
                    J::Str(st) => {
                        b.push('\'');
                        for ch in st.chars() {
                            if ch == '\'' { b.push_str("'\\''"); } else { b.push(ch); }
                        }
                        b.push('\'');
                    }
                    other => {
                        return Err(format!("{} ({}) cannot be escaped for shell", other.kind(), short(other)).into());
                    }
                }
                Ok(())
            };
            let mut b = String::new();
            match v {
                J::Arr(a) => {
                    for (idx, item) in a.iter().enumerate() {
                        if idx > 0 { b.push(' '); }
                        sh_one(item, &mut b)?;
                    }
                }
                other => sh_one(other, &mut b)?,
            }
            b
        }
        "uri" => {
            let raw = to_text(v);
            let mut b = String::with_capacity(raw.len());
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            for &byte in raw.as_bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                    b.push(byte as char);
                } else {
                    b.push('%');
                    b.push(HEX[(byte >> 4) as usize] as char);
                    b.push(HEX[(byte & 0x0f) as usize] as char);
                }
            }
            b
        }
        "urid" => match v {
            J::Str(st) => {
                let hex_val = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                let bytes = st.as_bytes();
                let mut raw_out = Vec::with_capacity(bytes.len());
                let mut idx = 0usize;
                while idx < bytes.len() {
                    if bytes[idx] == b'%' {
                        if idx + 2 >= bytes.len() {
                            return Err(format!("string ({}) is not valid uri encoding", short(v)).into());
                        }
                        let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2])) else {
                            return Err(format!("string ({}) is not valid uri encoding", short(v)).into());
                        };
                        raw_out.push((hi << 4) | lo);
                        idx += 3;
                    } else {
                        raw_out.push(bytes[idx]);
                        idx += 1;
                    }
                }
                String::from_utf8(raw_out)
                    .map_err(|_| JE::from(format!("string ({}) is not valid UTF-8", short(v))))?
            }
            _ => return Err(format!("{} ({}) cannot be uri-decoded", v.kind(), short(v)).into()),
        },
        "html" => {
            let raw = to_text(v);
            let mut b = String::with_capacity(raw.len());
            for ch in raw.chars() {
                match ch {
                    '&' => b.push_str("&amp;"),
                    '<' => b.push_str("&lt;"),
                    '>' => b.push_str("&gt;"),
                    '\'' => b.push_str("&apos;"),
                    '"' => b.push_str("&quot;"),
                    _ => b.push(ch),
                }
            }
            b
        }
        "base64" => {
            const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let raw = to_text(v);
            let bytes = raw.as_bytes();
            let mut b = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = *chunk.get(1).unwrap_or(&0) as u32;
                let b2 = *chunk.get(2).unwrap_or(&0) as u32;
                let n = (b0 << 16) | (b1 << 8) | b2;
                b.push(TBL[((n >> 18) & 63) as usize] as char);
                b.push(TBL[((n >> 12) & 63) as usize] as char);
                b.push(if chunk.len() > 1 { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
                b.push(if chunk.len() > 2 { TBL[(n & 63) as usize] as char } else { '=' });
            }
            b
        }
        "base64d" => match v {
            J::Str(st) => {
                let dec_val = |c: u8| -> Option<u8> {
                    match c {
                        b'A'..=b'Z' => Some(c - b'A'),
                        b'a'..=b'z' => Some(c - b'a' + 26),
                        b'0'..=b'9' => Some(c - b'0' + 52),
                        b'+' => Some(62),
                        b'/' => Some(63),
                        _ => None,
                    }
                };
                let bytes = st.as_bytes();
                let mut raw_out = Vec::with_capacity(bytes.len() * 3 / 4);
                let mut quad = [0u8; 4];
                let mut qlen = 0usize;
                let mut pad = 0usize;
                let mut seen_pad = false;
                for &c in bytes {
                    if seen_pad {
                        return Err(format!("string ({}) is not valid base64 data", short(v)).into());
                    }
                    if c == b'=' {
                        if qlen < 2 {
                            return Err(format!("string ({}) is not valid base64 data", short(v)).into());
                        }
                        pad += 1;
                        quad[qlen] = 0;
                        qlen += 1;
                    } else if let Some(val) = dec_val(c) {
                        if pad > 0 {
                            return Err(format!("string ({}) is not valid base64 data", short(v)).into());
                        }
                        quad[qlen] = val;
                        qlen += 1;
                    } else {
                        return Err(format!("string ({}) is not valid base64 data", short(v)).into());
                    }
                    if qlen == 4 {
                        raw_out.push((quad[0] << 2) | (quad[1] >> 4));
                        if pad < 2 { raw_out.push((quad[1] << 4) | (quad[2] >> 2)); }
                        if pad == 0 { raw_out.push((quad[2] << 6) | quad[3]); }
                        if pad > 0 {
                            seen_pad = true;
                        }
                        qlen = 0;
                        pad = 0;
                    }
                }
                if qlen != 0 {
                    return Err(format!("string ({}) is not valid base64 data", short(v)).into());
                }
                String::from_utf8(raw_out)
                    .map_err(|_| JE::from(format!("string ({}) is not valid base64 data", short(v))))?
            }
            other => return Err(format!("{} ({}) cannot be base64-decoded", other.kind(), short(other)).into()),
        },
        _ => return Err(format!("unsupported: @{}", fmt_name).into()),
    };
    out(J::Str(s.into()))
}

// ------------------------------------------------------------------ the command

struct Opts {
    raw: bool,
    /// --raw-output0: like -r, NUL-delimited (errors if string contains NUL)
    raw0: bool,
    /// -j / --join-output: like -r, and no newline after each output
    join: bool,
    compact: bool,
    indent: Option<usize>,
    exit_status: bool,
    null_input: bool,
    slurp: bool,
    raw_input: bool,
    sort_keys: bool,
    ascii_output: bool,
    unbuffered: bool,
}

pub fn run(args: Vec<String>, io: &Io, cwd: PathBuf) -> i32 {
    run_with_env(args, io, cwd, None)
}

pub fn run_with_env(args: Vec<String>, io: &Io, cwd: PathBuf, env_override: Option<Vec<(String, String)>>) -> i32 {
    run_core(&args, io, cwd, env_override, None, None)
}

fn is_dev_stdin(p: &str) -> bool {
    matches!(p, "-" | "/dev/stdin" | "/dev/fd/0")
}

/// Zero-pipe / zero-thread in-memory `jq` for stdin-only `$(echo/printf ... | jq ...)` pipelines.
/// Returns `None` if files, `--rawfile`, `--slurpfile`, or `ENV` appear (caller falls back to `run`).
pub fn run_in_mem(args: &[String], input: &[u8], io: &Io, cwd: PathBuf) -> Option<(Vec<u8>, i32)> {
    // Reject file arguments, --rawfile/--slurpfile, or ENV references up front so side-effects stay intact.
    let mut filter_seen = false;
    let mut opts_done = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if opts_done || !a.starts_with('-') || a == "-" {
            if !filter_seen {
                if a.contains("ENV") {
                    return None;
                }
                filter_seen = true;
            } else if !is_dev_stdin(a) {
                return None;
            }
            continue;
        }
        match a {
            "--" => opts_done = true,
            "--rawfile" | "--slurpfile" | "--args" | "--jsonargs" | "--from-file" | "-f" => return None,
            "--arg" | "--argjson" => {
                if i + 1 >= args.len() {
                    return None;
                }
                i += 2;
            }
            s if !s.starts_with("--") && s[1..].contains('f') => return None,
            _ => {}
        }
    }
    if !filter_seen {
        return None;
    }
    let mut out_bytes = Vec::new();
    let st = run_core(args, io, cwd, None, Some(input), Some(&mut out_bytes));
    Some((out_bytes, st))
}

fn run_core(
    args: &[String],
    io: &Io,
    cwd: PathBuf,
    env_override: Option<Vec<(String, String)>>,
    mem_in: Option<&[u8]>,
    mut mem_out: Option<&mut Vec<u8>>,
) -> i32 {
    let errw = |s: &str| io.write(2, s.as_bytes());
    let mut o = Opts {
        raw: false,
        raw0: false,
        join: false,
        compact: false,
        indent: Some(2),
        exit_status: false,
        null_input: false,
        slurp: false,
        raw_input: false,
        sort_keys: false,
        ascii_output: false,
        unbuffered: false,
    };
    let mut vars: Vec<(String, J)> = vec![];
    let mut named_args = JObj::default();
    let mut pos_args: Vec<J> = vec![];
    let mut filter: Option<String> = None;
    let mut files: Vec<String> = vec![];
    let mut i = 0;
    let mut opts_done = false;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if opts_done || !a.starts_with('-') || a == "-" {
            if filter.is_none() {
                filter = Some(a.clone());
            } else {
                files.push(a.clone());
            }
            continue;
        }
        match a.as_str() {
            "--" => opts_done = true,
            "--args" | "--jsonargs" => {
                let is_json = a == "--jsonargs";
                while i < args.len() {
                    let arg = &args[i];
                    i += 1;
                    if filter.is_none() {
                        filter = Some(arg.clone());
                    } else if is_json {
                        let mut p = Parser::new(arg.as_bytes());
                        match p.value(0).and_then(|v| {
                            p.ws();
                            if p.i < p.s.len() { Err("trailing data".into()) } else { Ok(v) }
                        }) {
                            Ok(v) => pos_args.push(v),
                            Err(_) => {
                                io.err("jq: Invalid JSON text passed to --jsonargs\n");
                                return 2;
                            }
                        }
                    } else {
                        pos_args.push(J::Str(arg.as_str().into()));
                    }
                }
                break;
            }
            "--raw-output" => o.raw = true,
            "--raw-output0" => {
                o.raw = true;
                o.raw0 = true;
                o.join = false;
            }
            "--join-output" => {
                o.raw = true;
                o.join = true;
                o.raw0 = false;
            }
            "--compact-output" => o.compact = true,
            "--exit-status" => o.exit_status = true,
            "--null-input" => o.null_input = true,
            "--slurp" => o.slurp = true,
            "--raw-input" => o.raw_input = true,
            "--sort-keys" => o.sort_keys = true,
            "--ascii-output" => o.ascii_output = true,
            "--monochrome-output" => {}
            "--unbuffered" => o.unbuffered = true,
            "--from-file" => {
                if i >= args.len() {
                    io.err("jq: --from-file takes one parameter\n");
                    return 2;
                }
                let fname = &args[i];
                i += 1;
                let data = if is_dev_stdin(fname) {
                    if let Some(mi) = mem_in {
                        mi.to_vec()
                    } else {
                        let mut d = Vec::new();
                        if let Some(mut h) = io.fds[0].as_deref() {
                            let _ = h.read_to_end(&mut d);
                        }
                        d
                    }
                } else {
                    let p = crate::path::resolve(&cwd, fname);
                    match std::fs::read(&p) {
                        Ok(d) => d,
                        Err(e) => {
                            io.errf(format_args!(
                                "jq: error: Could not open file {}: {}\n",
                                fname,
                                crate::shell::io_err_text(&e)
                            ));
                            return 2;
                        }
                    }
                };
                filter = Some(String::from_utf8_lossy(&data).into_owned());
            }
            "--tab" => o.indent = Some(INDENT_TAB),
            "--indent" => {
                if i >= args.len() {
                    io.err("jq: --indent takes one parameter\n");
                    return 2;
                }
                let raw_n = &args[i];
                i += 1;
                match raw_n.parse::<isize>() {
                    Ok(n) if (0..=7).contains(&n) => o.indent = Some(n as usize),
                    Ok(n) if n < 0 => {
                        io.err("jq: --indent takes a number between -1 and 7\n");
                        return 2;
                    }
                    _ => {
                        io.err("jq: --indent takes a number between -1 and 7\n");
                        return 2;
                    }
                }
            }
            "--rawfile" | "--slurpfile" => {
                if i + 1 >= args.len() {
                    io.errf(format_args!("jq: {} takes two parameters (e.g. {} varname filename)\n", a, a));
                    return 2;
                }
                let name = args[i].clone();
                let fname = &args[i + 1];
                i += 2;
                let data = if matches!(fname.as_str(), "/dev/stdin" | "/dev/fd/0") {
                    let mut d = Vec::new();
                    if let Some(mut h) = io.fds[0].as_deref() {
                        let _ = h.read_to_end(&mut d);
                    }
                    d
                } else {
                    let p = crate::path::resolve(&cwd, fname);
                    match std::fs::read(&p) {
                        Ok(d) => d,
                        Err(e) => {
                            io.errf(format_args!("jq: error: Could not open file {}: {}\n", fname, crate::shell::io_err_text(&e)));
                            return 2;
                        }
                    }
                };
                if a == "--rawfile" {
                    let s = String::from_utf8_lossy(&data);
                    let jv = J::Str(s.as_ref().into());
                    named_args.insert(Rc::from(name.as_str()), jv.clone());
                    vars.push((name, jv));
                } else {
                    let mut parser = Parser::new(&data);
                    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                        parser.i = 3;
                    }
                    let mut vals = Vec::new();
                    loop {
                        parser.ws();
                        if parser.i >= parser.s.len() {
                            break;
                        }
                        match parser.value(0) {
                            Ok(v) => vals.push(v),
                            Err(e) => {
                                io.errf(format_args!("jq: parse error: {} in --slurpfile {}\n", e, fname));
                                return 2;
                            }
                        }
                    }
                    let jv = J::Arr(Rc::new(vals));
                    named_args.insert(Rc::from(name.as_str()), jv.clone());
                    vars.push((name, jv));
                }
            }
            "--arg" | "--argjson" => {
                if i + 1 >= args.len() {
                    io.errf(format_args!("jq: {} takes two parameters (e.g. {} varname value)\n", a, a));
                    return 2;
                }
                let name = args[i].clone();
                let val = &args[i + 1];
                i += 2;
                let j = if a == "--arg" {
                    J::Str(val.as_str().into())
                } else {
                    let mut p = Parser::new(val.as_bytes());
                    match p.value(0).and_then(|v| {
                        p.ws();
                        if p.i < p.s.len() {
                            Err("trailing data".into())
                        } else {
                            Ok(v)
                        }
                    }) {
                        Ok(v) => v,
                        Err(_) => {
                            io.err("jq: Invalid JSON text passed to --argjson\n");
                            return 2;
                        }
                    }
                };
                named_args.insert(Rc::from(name.as_str()), j.clone());
                vars.push((name, j));
            }
            s if !s.starts_with("--") => {
                for (byte_idx, c) in s[1..].char_indices() {
                    match c {
                        'r' => o.raw = true,
                        'j' => {
                            o.raw = true;
                            o.join = true;
                            o.raw0 = false;
                        }
                        'c' => o.compact = true,
                        'e' => o.exit_status = true,
                        'n' => o.null_input = true,
                        's' => o.slurp = true,
                        'R' => o.raw_input = true,
                        'S' => o.sort_keys = true,
                        'a' => o.ascii_output = true,
                        'M' => {}
                        'f' => {
                            let rest = &s[1 + byte_idx + 1..];
                            let fname = if !rest.is_empty() {
                                rest
                            } else {
                                if i >= args.len() {
                                    io.err("jq: -f takes one parameter\n");
                                    return 2;
                                }
                                let f = args[i].as_str();
                                i += 1;
                                f
                            };
                            let data = if is_dev_stdin(fname) {
                                if let Some(mi) = mem_in {
                                    mi.to_vec()
                                } else {
                                    let mut d = Vec::new();
                                    if let Some(mut h) = io.fds[0].as_deref() {
                                        let _ = h.read_to_end(&mut d);
                                    }
                                    d
                                }
                            } else {
                                let p = crate::path::resolve(&cwd, fname);
                                match std::fs::read(&p) {
                                    Ok(d) => d,
                                    Err(e) => {
                                        io.errf(format_args!(
                                            "jq: error: Could not open file {}: {}\n",
                                            fname,
                                            crate::shell::io_err_text(&e)
                                        ));
                                        return 2;
                                    }
                                }
                            };
                            filter = Some(String::from_utf8_lossy(&data).into_owned());
                            break;
                        }
                        _ => {
                            io.errf(format_args!("jq: error: unsupported option -{}\n", c));
                            return 2;
                        }
                    }
                }
            }
            _ => {
                io.errf(format_args!("jq: error: unsupported option {}\n", a));
                return 2;
            }
        }
    }
    let Some(filter) = filter else {
        errw("Usage:\tjq [OPTIONS] FILTER [FILES...]\n");
        return 2;
    };
    let prog = match compile(&filter) {
        Ok(p) => p,
        Err(e) => {
            if e.starts_with("unsupported") {
                io.errf(format_args!("jq: error: {}\n", e));
            } else {
                io.errf(format_args!("jq: error: {}\njq: 1 compile error\n", e));
            }
            return 3;
        }
    };
    if !vars.iter().any(|(k, _)| k == "ARGS") {
        let mut aobj = JObj::with_capacity(2);
        aobj.insert(Rc::from("positional"), J::Arr(Rc::new(pos_args)));
        aobj.insert(Rc::from("named"), J::Obj(Rc::new(named_args)));
        vars.push(("ARGS".into(), J::Obj(Rc::new(aobj))));
    }
    let env = Env {
        vars,
        env_vars: env_override.map(Rc::new),
        stderr_fd: io.fds[2].clone(),
        inputs: None,
    };
    let mut out = if let Some(mi) = mem_in {
        String::with_capacity(mi.len().clamp(64, 64 * 1024))
    } else {
        String::with_capacity(64 * 1024)
    };
    let is_mem_out = mem_out.is_some();
    // jq 1.7: the exit status is that of the last input (5 if it hit an error); with -e, an input
    // without errors leaves it to the last value printed so far (none: 4, false/null: 1).
    let mut last_err = false;
    let mut open_err = false;
    let mut last: Option<bool> = None; // truthiness of the last output
    let mut broken = false;
    let mut halt_code: Option<i32> = None;
    // Pre-analyze simple streaming filter shapes for zero-allocation NDJSON execution:
    // 1. Single field `.field` (direct-by-ref lookup + dump)
    // 2. `[select(pred) |] {k1: leaf1, ...}` with distinct static keys (direct-to-out dump)
    // 3. Chain of simple single-field updates (`.val += 1 | .cat = "x"`) mutated in-place on owned JObj
    enum FastProg<'a> {
        None,
        Identity,
        ToEntries,
        ToEntriesInterp(Vec<ToEntriesPart<'a>>),
        MapValuesNum(&'static str, f64, bool),
        Field(&'a str, bool),
        FieldPath(Vec<&'a str>, bool),
        FieldIter(&'a str, bool, bool),
        FieldJoin(&'a str, bool, &'a str),
        FieldMapScalar(&'a str, bool, MapScalarOp),
        FieldLen(&'a str, bool),
        TopKeys { sorted: bool },
        TopLen,
        SelectOnly(&'a F),
        DelFields(Option<&'a F>, Vec<&'a [u8]>),
        SelectField(&'a F, &'a str, bool),
        StrInterp(Option<&'a F>, Vec<FastInterpPart<'a>>),
        RowFmt(Option<&'a F>, Vec<&'a str>, bool), // (select_pred, field_keys, is_csv)
        ObjProj(Option<&'a F>, Vec<(&'a str, FastObjVal<'a>)>),
        ArrProj {
            pred: Option<&'a F>,
            keys: Vec<&'a [u8]>,
            len_only: Vec<bool>,
            ops: Vec<ArrProjOp>,
            lits: Vec<&'a J>,
        },
        UpdateChain(Option<&'a F>, Vec<FastUpdateStep<'a>>),
    }
    fn try_nested_field_path<'a>(f: &'a F) -> Option<(Vec<&'a str>, bool)> {
        let mut rev: Vec<&'a str> = Vec::new();
        let mut cur = f;
        let mut any_opt = false;
        let mut all_opt = true;
        while let F::Index(t, k, opt) = cur {
            let F::Lit(J::Str(ks)) = &**k else { return None };
            if rev.len() >= 8 {
                return None;
            }
            any_opt |= *opt;
            all_opt &= *opt;
            rev.push(ks.as_ref());
            cur = t;
        }
        if !matches!(cur, F::Identity) || rev.len() < 2 {
            return None;
        }
        if any_opt != all_opt {
            return None;
        }
        rev.reverse();
        Some((rev, all_opt))
    }
    fn try_simple_arr_proj<'a>(f: &'a F) -> Option<(Vec<&'a [u8]>, Vec<bool>, Vec<ArrProjOp>, Vec<&'a J>)> {
        let F::Collect(Some(inner)) = f else { return None };
        let mut keys: Vec<&'a [u8]> = Vec::new();
        let mut len_only: Vec<bool> = Vec::new();
        let mut ops: Vec<ArrProjOp> = Vec::new();
        let mut lits: Vec<&'a J> = Vec::new();
        let mut has_len_or_multi = false;
        fn push_key<'a>(
            k: &'a [u8],
            is_len: bool,
            keys: &mut Vec<&'a [u8]>,
            len_only: &mut Vec<bool>,
        ) -> Option<usize> {
            if let Some(pos) = keys.iter().position(|&x| x == k) {
                if !is_len {
                    len_only[pos] = false;
                }
                return Some(pos);
            }
            if keys.len() >= 16 {
                return None;
            }
            let pos = keys.len();
            keys.push(k);
            len_only.push(is_len);
            Some(pos)
        }
        fn collect_arr_ops<'a>(
            e: &'a F,
            keys: &mut Vec<&'a [u8]>,
            len_only: &mut Vec<bool>,
            ops: &mut Vec<ArrProjOp>,
            lits: &mut Vec<&'a J>,
            has_len: &mut bool,
        ) -> bool {
            match e {
                F::Comma(items) => items.iter().all(|it| collect_arr_ops(it, keys, len_only, ops, lits, has_len)),
                F::Lit(j) => {
                    if ops.len() >= 16 { return false; }
                    let li = lits.len();
                    lits.push(j);
                    ops.push(ArrProjOp::Lit(li));
                    true
                }
                F::Index(t, k, false) if matches!(**t, F::Identity) => {
                    if ops.len() >= 16 { return false; }
                    let F::Lit(J::Str(ks)) = &**k else { return false };
                    let Some(ki) = push_key(ks.as_bytes(), false, keys, len_only) else { return false };
                    ops.push(ArrProjOp::Field(ki));
                    true
                }
                F::Pipe(a, b) if matches!(&**b, F::Call("length", args) if args.is_empty()) => {
                    if ops.len() >= 16 { return false; }
                    let F::Index(t, k, false) = &**a else { return false };
                    if !matches!(**t, F::Identity) { return false; }
                    let F::Lit(J::Str(ks)) = &**k else { return false };
                    let Some(ki) = push_key(ks.as_bytes(), true, keys, len_only) else { return false };
                    *has_len = true;
                    ops.push(ArrProjOp::FieldLen(ki));
                    true
                }
                _ => false,
            }
        }
        if !collect_arr_ops(inner, &mut keys, &mut len_only, &mut ops, &mut lits, &mut has_len_or_multi) {
            return None;
        }
        if ops.is_empty() || keys.is_empty() {
            return None;
        }
        if !has_len_or_multi && ops.len() < 2 {
            return None;
        }
        Some((keys, len_only, ops, lits))
    }
    fn try_simple_row_fmt<'a>(f: &'a F) -> Option<(Vec<&'a str>, bool)> {
        let F::Pipe(a, b) = f else { return None };
        let is_csv = match **b {
            F::Format("csv") => true,
            F::Format("tsv") => false,
            _ => return None,
        };
        let F::Collect(Some(inner)) = &**a else { return None };
        fn push_fields<'a>(e: &'a F, out: &mut Vec<&'a str>) -> bool {
            match e {
                F::Comma(items) => items.iter().all(|it| push_fields(it, out)),
                F::Index(t, k, false) if matches!(**t, F::Identity) => {
                    if let F::Lit(J::Str(ks)) = &**k {
                        if out.len() >= 16 {
                            return false;
                        }
                        out.push(ks.as_ref());
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }
        let mut fields = Vec::new();
        if push_fields(inner, &mut fields) && !fields.is_empty() {
            Some((fields, is_csv))
        } else {
            None
        }
    }
    fn collect_del_fields<'a>(f: &'a F, out: &mut Vec<&'a [u8]>) -> bool {
        match f {
            F::Index(t, k, false) if matches!(**t, F::Identity) => {
                if let F::Lit(J::Str(ks)) = &**k {
                    let kb = ks.as_bytes();
                    if !out.contains(&kb) {
                        out.push(kb);
                    }
                    true
                } else {
                    false
                }
            }
            F::Comma(items) if !items.is_empty() => items.iter().all(|x| collect_del_fields(x, out)),
            _ => false,
        }
    }
    fn collect_root_fields(f: &F, keys: &mut Vec<Rc<str>>) -> bool {
        fn push_k(k: &Rc<str>, keys: &mut Vec<Rc<str>>) -> bool {
            if !keys.iter().any(|p| p.as_ref() == k.as_ref()) {
                if keys.len() >= 16 {
                    return false;
                }
                keys.push(Rc::clone(k));
            }
            true
        }
        match f {
            F::Lit(_) | F::Var(_) => true,
            F::Index(t, k, _) => {
                if matches!(**t, F::Identity) {
                    if let F::Lit(J::Str(ks)) = &**k {
                        push_k(ks, keys)
                    } else {
                        false
                    }
                } else {
                    collect_root_fields(t, keys) && collect_root_fields(k, keys)
                }
            }
            F::Slice(t, a, b, _) => {
                collect_root_fields(t, keys)
                    && a.as_ref().map_or(true, |x| collect_root_fields(x, keys))
                    && b.as_ref().map_or(true, |x| collect_root_fields(x, keys))
            }
            F::Iterate(t, _) => collect_root_fields(t, keys),
            F::Try(a) | F::Neg(a) => collect_root_fields(a, keys),
            F::TryCatch(a, b) => collect_root_fields(a, keys) && b.as_deref().map_or(true, |h| collect_root_fields(h, keys)),
            F::Collect(opt) => opt.as_ref().map_or(true, |x| collect_root_fields(x, keys)),
            F::If(c, t, e) => {
                collect_root_fields(c, keys)
                    && collect_root_fields(t, keys)
                    && collect_root_fields(e, keys)
            }
            F::Bind(b) => collect_root_fields(&b.0, keys) && collect_root_fields(&b.2, keys),
            F::StrInterp(parts) => parts.iter().all(|p| match p {
                StrPart::Lit(_) => true,
                StrPart::Expr(e) => collect_root_fields(e, keys),
            }),
            F::Comma(items) => items.iter().all(|x| collect_root_fields(x, keys)),
            F::Bin(_, a, b) | F::And(a, b) | F::Or(a, b) | F::Alt(a, b) => {
                collect_root_fields(a, keys) && collect_root_fields(b, keys)
            }
            F::Object(pairs) => pairs
                .iter()
                .all(|(k, v)| collect_root_fields(k, keys) && collect_root_fields(v, keys)),
            F::Call("empty", args) if args.is_empty() => true,
            F::Call("has", args) if args.len() == 1 => {
                if let F::Lit(J::Str(ks)) = &args[0] {
                    push_k(ks, keys)
                } else {
                    false
                }
            }
            F::Call("with_entries", args) if args.len() == 1 => {
                if let F::Call("select", sargs) = &args[0] {
                    sargs.len() == 1 && extract_entry_key_allowlist(&sargs[0], keys)
                } else {
                    false
                }
            }
            F::Pipe(a, b) => {
                if matches!(&**a, F::Call("to_entries", ta) if ta.is_empty()) {
                    if let F::Pipe(m, fe) = &**b {
                        if matches!(&**fe, F::Call("from_entries", fa) if fa.is_empty()) {
                            if let F::Call("map", margs) = &**m {
                                if margs.len() == 1 {
                                    if let F::Call("select", sargs) = &margs[0] {
                                        if sargs.len() == 1 {
                                            return extract_entry_key_allowlist(&sargs[0], keys);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    false
                } else if let F::Call("select", args) = &**a {
                    args.len() == 1
                        && collect_root_fields(&args[0], keys)
                        && collect_root_fields(b, keys)
                } else {
                    collect_root_fields(a, keys)
                }
            }
            _ => false,
        }
    }
    fn try_simple_interp<'a>(f: &'a F) -> Option<Vec<FastInterpPart<'a>>> {
        let F::StrInterp(parts) = f else { return None };
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            match p {
                StrPart::Lit(s) => out.push(FastInterpPart::Lit(s.as_ref())),
                StrPart::Expr(F::Index(t, k, false)) if matches!(**t, F::Identity) => {
                    if let F::Lit(J::Str(ks)) = &**k {
                        out.push(FastInterpPart::Field(ks.as_ref()));
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(out)
    }
    fn as_top_field<'a>(f: &'a F) -> Option<&'a str> {
        let F::Index(t, k, false) = f else { return None };
        if !matches!(**t, F::Identity) {
            return None;
        }
        match &**k {
            F::Lit(J::Str(ks)) => Some(ks.as_ref()),
            _ => None,
        }
    }
    fn as_const_i64(f: &F) -> Option<i64> {
        match f {
            F::Lit(J::Num(n, _))
                if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 =>
            {
                Some(*n as i64)
            }
            F::Neg(inner) => match &**inner {
                F::Lit(J::Num(n, _))
                    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 =>
                {
                    Some(-(*n as i64))
                }
                _ => None,
            },
            _ => None,
        }
    }
    fn as_finite_num(f: &F) -> Option<f64> {
        match f {
            F::Lit(J::Num(n, _)) if n.is_finite() => Some(*n),
            F::Neg(inner) => match &**inner {
                F::Lit(J::Num(n, _)) if n.is_finite() => Some(-*n),
                _ => None,
            },
            _ => None,
        }
    }
    fn parse_fast_field_expr<'a>(f: &'a F) -> Option<FastUpdateRhs<'a>> {
        match f {
            F::Lit(j) => Some(FastUpdateRhs::Lit(j)),
            F::Index(t, k, false) => {
                if matches!(**t, F::Identity) {
                    if let F::Lit(J::Str(ks)) = &**k {
                        return Some(FastUpdateRhs::Field(ks.as_ref()));
                    }
                    return None;
                }
                let fk = as_top_field(t)?;
                let idx = as_const_i64(k)?;
                Some(FastUpdateRhs::FieldArrIdx(fk, idx))
            }
            F::Pipe(a, b) if matches!(&**b, F::Call("length", args) if args.is_empty()) => {
                let fk = as_top_field(a)?;
                Some(FastUpdateRhs::FieldLen(fk))
            }
            F::Bin(op @ ("+" | "-" | "*" | "/"), a, b) => {
                if let Some(fk) = as_top_field(a) {
                    let n = as_finite_num(b)?;
                    return Some(FastUpdateRhs::FieldArith(fk, op, n, false));
                }
                if let Some(fk) = as_top_field(b) {
                    let n = as_finite_num(a)?;
                    return Some(FastUpdateRhs::FieldArith(fk, op, n, true));
                }
                None
            }
            _ => None,
        }
    }
    fn collect_fast_updates<'a>(f: &'a F, out: &mut Vec<FastUpdateStep<'a>>) -> bool {
        match f {
            F::Pipe(a, b) => collect_fast_updates(a, out) && collect_fast_updates(b, out),
            F::Update("|=", lhs, rhs) => {
                let F::Index(t, k, false) = &**lhs else { return false };
                if !matches!(**t, F::Identity) {
                    return false;
                }
                let F::Lit(J::Str(key)) = &**k else { return false };
                if let F::Call("map", margs) = &**rhs {
                    if margs.len() == 1 {
                        let mop = match &margs[0] {
                            F::Call("ascii_upcase", a) if a.is_empty() => MapScalarOp::AsciiUpcase,
                            F::Call("ascii_downcase", a) if a.is_empty() => MapScalarOp::AsciiDowncase,
                            F::Call("tostring", a) if a.is_empty() => MapScalarOp::ToString,
                            F::Call("tonumber", a) if a.is_empty() => MapScalarOp::ToNumber,
                            F::Call("length", a) if a.is_empty() => MapScalarOp::Length,
                            _ => return false,
                        };
                        out.push(FastUpdateStep { op: "|=", key, rhs: FastUpdateRhs::ArrMap(mop) });
                        return true;
                    }
                    return false;
                }
                let sop = match &**rhs {
                    F::Call("ascii_upcase", a) if a.is_empty() => StrUpdateOp::AsciiUpcase,
                    F::Call("ascii_downcase", a) if a.is_empty() => StrUpdateOp::AsciiDowncase,
                    F::Call("trim", a) if a.is_empty() => StrUpdateOp::Trim(0),
                    F::Call("ltrim", a) if a.is_empty() => StrUpdateOp::Trim(1),
                    F::Call("rtrim", a) if a.is_empty() => StrUpdateOp::Trim(2),
                    F::Call("ltrimstr", a) if a.len() == 1 => match &a[0] {
                        F::Lit(J::Str(p)) => StrUpdateOp::LTrimStr(p.as_ref()),
                        _ => return false,
                    },
                    F::Call("rtrimstr", a) if a.len() == 1 => match &a[0] {
                        F::Lit(J::Str(p)) => StrUpdateOp::RTrimStr(p.as_ref()),
                        _ => return false,
                    },
                    F::Call(cn @ ("sub" | "gsub"), a) if a.len() == 2 || a.len() == 3 => {
                        let (F::Lit(J::Str(pat)), F::Lit(J::Str(repl))) = (&a[0], &a[1]) else {
                            return false;
                        };
                        let flags = match a.get(2) {
                            None | Some(F::Lit(J::Null)) => "",
                            Some(F::Lit(J::Str(fl))) => fl.as_ref(),
                            _ => return false,
                        };
                        let plain_lit = flags.is_empty()
                            && !pat.is_empty()
                            && !pat.as_bytes().iter().any(|&b| {
                                matches!(
                                    b,
                                    b'.' | b'^' | b'$' | b'*' | b'+' | b'?' | b'(' | b')'
                                        | b'[' | b']' | b'{' | b'}' | b'|' | b'\\'
                                )
                            });
                        StrUpdateOp::SubLit {
                            pat: pat.as_ref(),
                            flags,
                            repl: repl.as_ref(),
                            global: *cn == "gsub",
                            plain_lit,
                        }
                    }
                    _ => return false,
                };
                out.push(FastUpdateStep { op: "|=", key, rhs: FastUpdateRhs::StrTransform(sop) });
                true
            }
            F::Update(op, lhs, rhs) if *op != "|=" => {
                let F::Index(t, k, false) = &**lhs else { return false };
                if !matches!(**t, F::Identity) {
                    return false;
                }
                let F::Lit(J::Str(key)) = &**k else { return false };
                let Some(r) = parse_fast_field_expr(rhs) else { return false };
                out.push(FastUpdateStep { op: *op, key, rhs: r });
                true
            }
            F::Bin("+", lhs, rhs) if matches!(**lhs, F::Identity) => {
                let F::Object(pairs) = &**rhs else { return false };
                if pairs.is_empty() {
                    return false;
                }
                let mut seen_keys: Vec<&str> = Vec::with_capacity(pairs.len());
                let mut steps: Vec<FastUpdateStep<'a>> = Vec::with_capacity(pairs.len());
                for (kf, vf) in pairs {
                    let F::Lit(J::Str(key)) = kf else { return false };
                    if seen_keys.contains(&key.as_ref()) {
                        return false;
                    }
                    let Some(r) = parse_fast_field_expr(vf) else { return false };
                    let ref_k = match r {
                        FastUpdateRhs::Field(rk)
                        | FastUpdateRhs::FieldLen(rk)
                        | FastUpdateRhs::FieldArrIdx(rk, _)
                        | FastUpdateRhs::FieldArith(rk, ..) => Some(rk),
                        FastUpdateRhs::Lit(_) | FastUpdateRhs::StrTransform(_) | FastUpdateRhs::ArrMap(_) => None,
                    };
                    if let Some(rk) = ref_k {
                        if seen_keys.contains(&rk) {
                            return false;
                        }
                    }
                    seen_keys.push(key.as_ref());
                    steps.push(FastUpdateStep { op: "=", key, rhs: r });
                }
                out.extend(steps);
                true
            }
            _ => false,
        }
    }
    fn try_simple_obj_proj<'a>(f: &'a F) -> Option<Vec<(&'a str, FastObjVal<'a>)>> {
        let F::Object(items) = f else { return None };
        let mut fields: Vec<(&'a str, FastObjVal<'a>)> = Vec::with_capacity(items.len());
        for (kf, vf) in items {
            let F::Lit(J::Str(ks)) = kf else { return None };
            if fields.iter().any(|(prev, _)| *prev == &**ks) {
                return None;
            }
            let val = match vf {
                F::Identity => FastObjVal::Identity,
                _ => match parse_fast_field_expr(vf)? {
                    FastUpdateRhs::Lit(j) => FastObjVal::Lit(j),
                    FastUpdateRhs::Field(fk) => FastObjVal::Field(fk),
                    FastUpdateRhs::FieldLen(fk) => FastObjVal::FieldLen(fk),
                    FastUpdateRhs::FieldArrIdx(fk, idx) => FastObjVal::FieldArrIdx(fk, idx),
                    FastUpdateRhs::FieldArith(fk, op, n, lhs_is_lit) => {
                        FastObjVal::FieldArith(fk, op, n, lhs_is_lit)
                    }
                    FastUpdateRhs::StrTransform(_) | FastUpdateRhs::ArrMap(_) => return None,
                },
            };
            fields.push((ks, val));
        }
        Some(fields)
    }
    fn try_field_map_scalar<'a>(f: &'a F) -> Option<(&'a str, bool, MapScalarOp)> {
        let F::Pipe(a, b) = f else { return None };
        let F::Index(t, k, opt) = &**a else { return None };
        if !matches!(**t, F::Identity) {
            return None;
        }
        let F::Lit(J::Str(ks)) = &**k else { return None };
        let F::Call("map", margs) = &**b else { return None };
        if margs.len() != 1 {
            return None;
        }
        let op = match &margs[0] {
            F::Call("ascii_upcase", a) if a.is_empty() => MapScalarOp::AsciiUpcase,
            F::Call("ascii_downcase", a) if a.is_empty() => MapScalarOp::AsciiDowncase,
            F::Call("tostring", a) if a.is_empty() => MapScalarOp::ToString,
            F::Call("tonumber", a) if a.is_empty() => MapScalarOp::ToNumber,
            F::Call("length", a) if a.is_empty() => MapScalarOp::Length,
            _ => return None,
        };
        Some((ks.as_ref(), *opt, op))
    }
    fn try_field_len<'a>(f: &'a F) -> Option<(&'a str, bool)> {
        let F::Pipe(a, b) = f else { return None };
        if !matches!(&**b, F::Call("length", args) if args.is_empty()) {
            return None;
        }
        let F::Index(t, k, opt) = &**a else { return None };
        if !matches!(**t, F::Identity) {
            return None;
        }
        let F::Lit(J::Str(ks)) = &**k else { return None };
        Some((ks.as_ref(), *opt))
    }
    fn try_to_entries_interp<'a>(f: &'a F) -> Option<Vec<ToEntriesPart<'a>>> {
        let F::Pipe(a, b) = f else { return None };
        let F::Iterate(inner, false) = &**a else { return None };
        if !matches!(&**inner, F::Call("to_entries", args) if args.is_empty()) {
            return None;
        }
        let F::StrInterp(parts) = &**b else { return None };
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            match p {
                StrPart::Lit(s) => {
                    if !s.is_empty() {
                        out.push(ToEntriesPart::Lit(s.as_ref()));
                    }
                }
                StrPart::Expr(e) => {
                    let F::Index(base, kf, false) = e else { return None };
                    if !matches!(**base, F::Identity) {
                        return None;
                    }
                    match &**kf {
                        F::Lit(J::Str(ks)) if ks.as_ref() == "key" => out.push(ToEntriesPart::Key),
                        F::Lit(J::Str(ks)) if ks.as_ref() == "value" => out.push(ToEntriesPart::Val),
                        _ => return None,
                    }
                }
            }
        }
        Some(out)
    }
    fn try_field_join<'a>(f: &'a F) -> Option<(&'a str, bool, &'a str)> {
        let F::Pipe(a, b) = f else { return None };
        let F::Call("join", jargs) = &**b else { return None };
        if jargs.len() != 1 {
            return None;
        }
        let F::Lit(J::Str(sep)) = &jargs[0] else { return None };
        let F::Index(t, k, opt) = &**a else { return None };
        if !matches!(**t, F::Identity) {
            return None;
        }
        let F::Lit(J::Str(ks)) = &**k else { return None };
        Some((ks.as_ref(), *opt, sep.as_ref()))
    }
    fn flatten_pipes<'a>(f: &'a F, out: &mut Vec<&'a F>) {
        if let F::Pipe(a, b) = f {
            flatten_pipes(a, out);
            flatten_pipes(b, out);
        } else {
            out.push(f);
        }
    }
    enum RawSplitVal<'a> {
        Field(i64),
        FieldToNum(i64),
        Lit(&'a J),
    }
    enum RawSplitBody<'a> {
        Obj(Vec<(String, RawSplitVal<'a>)>),
        RowFmt { cols: Vec<RawSplitVal<'a>>, is_csv: bool },
    }
    struct RawSplitPlan<'a> {
        sep: &'a str,
        pred: Option<(i64, &'a str, bool)>,
        body: RawSplitBody<'a>,
        max_pos: usize,
        needs_all: bool,
    }
    fn parse_split_idx(f: &F) -> Option<i64> {
        let F::Index(base, idx_e, _) = f else { return None };
        if !matches!(**base, F::Identity) {
            return None;
        }
        as_const_i64(idx_e)
    }
    fn parse_split_sep<'a>(f: &'a F) -> Option<&'a str> {
        let F::Call("split", sargs) = f else { return None };
        if sargs.len() != 1 {
            return None;
        }
        match &sargs[0] {
            F::Lit(J::Str(sep)) if !sep.is_empty() => Some(sep.as_ref()),
            _ => None,
        }
    }
    fn parse_split_pred<'a>(f: &'a F) -> Option<(i64, &'a str, bool)> {
        let F::Call("select", sargs) = f else { return None };
        if sargs.len() != 1 {
            return None;
        }
        let F::Bin(op @ ("==" | "!="), x, y) = &sargs[0] else { return None };
        let negate = *op == "!=";
        if let Some(idx) = parse_split_idx(x) {
            if let F::Lit(J::Str(lit)) = &**y {
                return Some((idx, lit.as_ref(), negate));
            }
        }
        if let Some(idx) = parse_split_idx(y) {
            if let F::Lit(J::Str(lit)) = &**x {
                return Some((idx, lit.as_ref(), negate));
            }
        }
        None
    }
    fn parse_split_val<'a>(
        vf: &'a F,
        allow_nonscalar_lit: bool,
        max_pos: &mut usize,
        needs_all: &mut bool,
    ) -> Option<RawSplitVal<'a>> {
        if let Some(idx) = parse_split_idx(vf) {
            if idx < 0 {
                *needs_all = true;
            } else if (idx as usize) > *max_pos {
                *max_pos = idx as usize;
            }
            Some(RawSplitVal::Field(idx))
        } else if let F::Pipe(lhs, rhs) = vf {
            if matches!(&**rhs, F::Call("tonumber", args) if args.is_empty()) {
                let idx = parse_split_idx(lhs)?;
                if idx < 0 {
                    *needs_all = true;
                } else if (idx as usize) > *max_pos {
                    *max_pos = idx as usize;
                }
                Some(RawSplitVal::FieldToNum(idx))
            } else {
                None
            }
        } else if let F::Lit(j) = vf {
            if allow_nonscalar_lit || !matches!(j, J::Arr(_) | J::Obj(_)) {
                Some(RawSplitVal::Lit(j))
            } else {
                None
            }
        } else {
            None
        }
    }
    fn collect_split_row_cols<'a>(
        e: &'a F,
        cols: &mut Vec<RawSplitVal<'a>>,
        max_pos: &mut usize,
        needs_all: &mut bool,
    ) -> bool {
        match e {
            F::Comma(items) => items.iter().all(|it| collect_split_row_cols(it, cols, max_pos, needs_all)),
            other => {
                if cols.len() >= 16 {
                    return false;
                }
                let Some(rv) = parse_split_val(other, false, max_pos, needs_all) else {
                    return false;
                };
                cols.push(rv);
                true
            }
        }
    }
    let raw_split_plan: Option<RawSplitPlan<'_>> =
        if o.raw_input && !o.slurp && !o.null_input && !o.raw0 && !o.ascii_output {
            let mut stages = Vec::with_capacity(4);
            flatten_pipes(&prog, &mut stages);
            if stages.len() >= 2 {
                if let Some(sep) = parse_split_sep(stages[0]) {
                    let (pred, rest) = if stages.len() >= 3 {
                        if let Some(p) = parse_split_pred(stages[1]) {
                            (Some(p), &stages[2..])
                        } else {
                            (None, &stages[1..])
                        }
                    } else {
                        (None, &stages[1..])
                    };
                    let mut max_pos = 0usize;
                    let mut needs_all = false;
                    if let Some((pidx, _, _)) = pred {
                        if pidx < 0 {
                            needs_all = true;
                        } else if (pidx as usize) > max_pos {
                            max_pos = pidx as usize;
                        }
                    }
                    match rest {
                        [F::Object(pairs)] if o.compact && !o.sort_keys => {
                            let mut fields = Vec::with_capacity(pairs.len());
                            let mut seen_ks: Vec<&str> = Vec::with_capacity(pairs.len());
                            let mut ok = true;
                            for (pi, (kf, vf)) in pairs.iter().enumerate() {
                                let F::Lit(J::Str(ks)) = kf else { ok = false; break };
                                if seen_ks.contains(&ks.as_ref()) {
                                    ok = false;
                                    break;
                                }
                                seen_ks.push(ks.as_ref());
                                let mut kprefix = String::with_capacity(ks.len() + 4);
                                kprefix.push(if pi == 0 { '{' } else { ',' });
                                put_str(&mut kprefix, ks);
                                kprefix.push(':');
                                let Some(rval) = parse_split_val(vf, true, &mut max_pos, &mut needs_all) else {
                                    ok = false;
                                    break;
                                };
                                fields.push((kprefix, rval));
                            }
                            if ok && !fields.is_empty() && (needs_all || max_pos < 16) {
                                Some(RawSplitPlan {
                                    sep,
                                    pred,
                                    body: RawSplitBody::Obj(fields),
                                    max_pos,
                                    needs_all,
                                })
                            } else {
                                None
                            }
                        }
                        [F::Collect(Some(inner)), F::Format(fm @ ("csv" | "tsv"))] if o.raw => {
                            let mut cols = Vec::with_capacity(8);
                            if collect_split_row_cols(inner, &mut cols, &mut max_pos, &mut needs_all)
                                && !cols.is_empty()
                                && (needs_all || max_pos < 16)
                            {
                                Some(RawSplitPlan {
                                    sep,
                                    pred,
                                    body: RawSplitBody::RowFmt { cols, is_csv: *fm == "csv" },
                                    max_pos,
                                    needs_all,
                                })
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
    let fast_prog: FastProg<'_> = if o.raw0 || o.ascii_output {
        FastProg::None
    } else if matches!(prog, F::Identity) {
        FastProg::Identity
    } else if matches!(prog, F::Call("to_entries", ref args) if args.is_empty()) {
        FastProg::ToEntries
    } else if let Some(te_parts) = try_to_entries_interp(&prog) {
        FastProg::ToEntriesInterp(te_parts)
    } else if let F::Call("map_values", ref args) = prog {
        if args.len() == 1 {
            if let Some((op, k, lhs_is_lit)) = try_simple_num_binop(&args[0]) {
                FastProg::MapValuesNum(op, k, lhs_is_lit)
            } else {
                FastProg::None
            }
        } else {
            FastProg::None
        }
    } else if matches!(prog, F::Call("keys", ref args) if args.is_empty()) {
        FastProg::TopKeys { sorted: true }
    } else if matches!(prog, F::Call("keys_unsorted", ref args) if args.is_empty()) {
        FastProg::TopKeys { sorted: false }
    } else if matches!(prog, F::Call("length", ref args) if args.is_empty()) {
        FastProg::TopLen
    } else if let Some((ks, opt, op)) = try_field_map_scalar(&prog) {
        FastProg::FieldMapScalar(ks, opt, op)
    } else if let Some((ks, opt)) = try_field_len(&prog) {
        FastProg::FieldLen(ks, opt)
    } else if let Some((ks, opt, sep)) = try_field_join(&prog) {
        FastProg::FieldJoin(ks, opt, sep)
    } else if let F::Call("select", ref args) = prog {
        if args.len() == 1 {
            FastProg::SelectOnly(&args[0])
        } else {
            FastProg::None
        }
    } else if let F::Call("del", ref args) = prog {
        let mut dks = Vec::new();
        if args.len() == 1 && collect_del_fields(&args[0], &mut dks) && !dks.is_empty() {
            FastProg::DelFields(None, dks)
        } else {
            FastProg::None
        }
    } else if let F::Iterate(ref inner, iter_opt) = prog {
        if let F::Index(ref t, ref k, idx_opt) = **inner {
            if matches!(**t, F::Identity) {
                if let F::Lit(J::Str(ref ks)) = **k {
                    FastProg::FieldIter(ks, idx_opt, iter_opt)
                } else {
                    FastProg::None
                }
            } else {
                FastProg::None
            }
        } else {
            FastProg::None
        }
    } else if let F::Index(ref t, ref k, opt) = prog {
        if matches!(**t, F::Identity) {
            if let F::Lit(J::Str(ref ks)) = **k {
                FastProg::Field(ks, opt)
            } else {
                FastProg::None
            }
        } else if let Some((path, popt)) = try_nested_field_path(&prog) {
            FastProg::FieldPath(path, popt)
        } else {
            FastProg::None
        }
    } else if let Some((keys, len_only, ops, lits)) = try_simple_arr_proj(&prog) {
        FastProg::ArrProj { pred: None, keys, len_only, ops, lits }
    } else if let Some(iparts) = try_simple_interp(&prog) {
        FastProg::StrInterp(None, iparts)
    } else if let Some((rfields, is_csv)) = try_simple_row_fmt(&prog) {
        FastProg::RowFmt(None, rfields, is_csv)
    } else if !o.sort_keys {
        let mut upds = Vec::new();
        if collect_fast_updates(&prog, &mut upds) && !upds.is_empty() {
            FastProg::UpdateChain(None, upds)
        } else if let Some(fields) = try_simple_obj_proj(&prog) {
            FastProg::ObjProj(None, fields)
        } else if let F::Pipe(ref a, ref b) = prog {
            if let F::Call("select", ref args) = **a {
                if args.len() == 1 {
                    let mut sel_upds = Vec::new();
                    let mut sel_dks = Vec::new();
                    if let Some(fields) = try_simple_obj_proj(b) {
                        FastProg::ObjProj(Some(&args[0]), fields)
                    } else if let Some((keys, len_only, ops, lits)) = try_simple_arr_proj(b) {
                        FastProg::ArrProj { pred: Some(&args[0]), keys, len_only, ops, lits }
                    } else if let F::Index(ref t, ref k, opt) = **b {
                        if matches!(**t, F::Identity) {
                            if let F::Lit(J::Str(ref ks)) = **k {
                                FastProg::SelectField(&args[0], ks, opt)
                            } else {
                                FastProg::None
                            }
                        } else {
                            FastProg::None
                        }
                    } else if let Some(iparts) = try_simple_interp(b) {
                        FastProg::StrInterp(Some(&args[0]), iparts)
                    } else if let Some((rfields, is_csv)) = try_simple_row_fmt(b) {
                        FastProg::RowFmt(Some(&args[0]), rfields, is_csv)
                    } else if collect_fast_updates(b, &mut sel_upds) && !sel_upds.is_empty() {
                        FastProg::UpdateChain(Some(&args[0]), sel_upds)
                    } else if matches!(&**b, F::Call("del", dargs) if dargs.len() == 1 && collect_del_fields(&dargs[0], &mut sel_dks) && !sel_dks.is_empty()) {
                        FastProg::DelFields(Some(&args[0]), sel_dks)
                    } else {
                        FastProg::None
                    }
                } else {
                    FastProg::None
                }
            } else {
                FastProg::None
            }
        } else {
            FastProg::None
        }
    } else {
        let mut upds = Vec::new();
        if collect_fast_updates(&prog, &mut upds) && !upds.is_empty() {
            FastProg::UpdateChain(None, upds)
        } else if let F::Pipe(ref a, ref b) = prog {
            if let F::Call("select", ref args) = **a {
                if args.len() == 1 {
                    let mut sel_upds = Vec::new();
                    if let Some((keys, len_only, ops, lits)) = try_simple_arr_proj(b) {
                        FastProg::ArrProj { pred: Some(&args[0]), keys, len_only, ops, lits }
                    } else if let F::Index(ref t, ref k, opt) = **b {
                        if matches!(**t, F::Identity) {
                            if let F::Lit(J::Str(ref ks)) = **k {
                                FastProg::SelectField(&args[0], ks, opt)
                            } else {
                                FastProg::None
                            }
                        } else {
                            FastProg::None
                        }
                    } else if let Some(iparts) = try_simple_interp(b) {
                        FastProg::StrInterp(Some(&args[0]), iparts)
                    } else if let Some((rfields, is_csv)) = try_simple_row_fmt(b) {
                        FastProg::RowFmt(Some(&args[0]), rfields, is_csv)
                    } else if collect_fast_updates(b, &mut sel_upds) && !sel_upds.is_empty() {
                        FastProg::UpdateChain(Some(&args[0]), sel_upds)
                    } else {
                        FastProg::None
                    }
                } else {
                    FastProg::None
                }
            } else {
                FastProg::None
            }
        } else {
            FastProg::None
        }
    };
    fn extract_fast_eq_pred<'a>(pred: &'a F) -> Option<FastRawPred<'a>> {
        fn len_cmp_code(op: &str) -> Option<(u8, u8)> {
            match op {
                "<" => Some((0, 2)),
                "<=" => Some((1, 3)),
                ">" => Some((2, 0)),
                ">=" => Some((3, 1)),
                "==" => Some((4, 4)),
                "!=" => Some((5, 5)),
                _ => None,
            }
        }
        fn extract_atom<'a>(p: &'a F) -> Option<FastRawAtom<'a>> {
            match p {
                F::Index(t, k, false) if matches!(**t, F::Identity) => {
                    if let F::Lit(J::Str(ks)) = &**k {
                        return Some(FastRawAtom { key: ks.as_bytes(), op: FastAtomOp::Truthy(false) });
                    }
                    None
                }
                F::Pipe(a, b) => {
                    if let F::Index(t, k, false) = &**a {
                        if matches!(**t, F::Identity) {
                            if let F::Lit(J::Str(ks)) = &**k {
                                match &**b {
                                    F::Call("not", args) if args.is_empty() => {
                                        return Some(FastRawAtom { key: ks.as_bytes(), op: FastAtomOp::Truthy(true) });
                                    }
                                    F::Call(cn @ ("startswith" | "endswith" | "contains"), args) if args.len() == 1 => {
                                        if let F::Lit(J::Str(lit)) = &args[0] {
                                            let kind = match *cn {
                                                "startswith" => 0u8,
                                                "endswith" => 1u8,
                                                _ => 2u8,
                                            };
                                            return Some(FastRawAtom {
                                                key: ks.as_bytes(),
                                                op: FastAtomOp::StrPred(kind, lit.as_bytes()),
                                            });
                                        }
                                    }
                                    F::Bin(op, ba, bb) => {
                                        if let Some((code, flipped)) = len_cmp_code(op) {
                                            let is_len = |x: &F| matches!(x, F::Call("length", args) if args.is_empty());
                                            if is_len(ba) {
                                                if let Some(n) = as_finite_num(bb) {
                                                    return Some(FastRawAtom {
                                                        key: ks.as_bytes(),
                                                        op: FastAtomOp::LenCmp(code, n),
                                                    });
                                                }
                                            } else if is_len(bb) {
                                                if let Some(n) = as_finite_num(ba) {
                                                    return Some(FastRawAtom {
                                                        key: ks.as_bytes(),
                                                        op: FastAtomOp::LenCmp(flipped, n),
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    None
                }
                F::Bin(op, a, b) => {
                    if matches!(*op, "==" | "!=") {
                        let negate = *op == "!=";
                        let as_eq = |x: &'a F, y: &'a F| -> Option<FastRawAtom<'a>> {
                            let F::Index(t, k, false) = x else { return None };
                            if !matches!(**t, F::Identity) { return None; }
                            let F::Lit(J::Str(ks)) = &**k else { return None };
                            let F::Lit(j) = y else { return None };
                            let val = match j {
                                J::Str(s) => FastEqVal::Str(s.as_bytes()),
                                J::Bool(b) => FastEqVal::Bool(*b),
                                J::Null => FastEqVal::Null,
                                J::Num(n, _) if !n.is_nan() => FastEqVal::Num(*n),
                                _ => return None,
                            };
                            Some(FastRawAtom { key: ks.as_bytes(), op: FastAtomOp::Eq(val, negate) })
                        };
                        if let Some(atom) = as_eq(a, b).or_else(|| as_eq(b, a)) {
                            return Some(atom);
                        }
                    } else if let Some(cmp_code) = match *op {
                        "<" => Some(0u8),
                        "<=" => Some(1u8),
                        ">" => Some(2u8),
                        ">=" => Some(3u8),
                        _ => None,
                    } {
                        let as_cmp = |x: &'a F, y: &'a F, code: u8| -> Option<FastRawAtom<'a>> {
                            let F::Index(t, k, false) = x else { return None };
                            if !matches!(**t, F::Identity) { return None; }
                            let F::Lit(J::Str(ks)) = &**k else { return None };
                            let F::Lit(J::Num(n, _)) = y else { return None };
                            if !n.is_finite() { return None; }
                            Some(FastRawAtom { key: ks.as_bytes(), op: FastAtomOp::NumCmp(code, *n) })
                        };
                        let flipped = match cmp_code { 0 => 2, 1 => 3, 2 => 0, _ => 1 };
                        if let Some(atom) = as_cmp(a, b, cmp_code).or_else(|| as_cmp(b, a, flipped)) {
                            return Some(atom);
                        }
                    }
                    if let Some((code, flipped)) = len_cmp_code(op) {
                        let as_len_cmp = |x: &'a F, y: &'a F, c: u8| -> Option<FastRawAtom<'a>> {
                            let F::Pipe(pa, pb) = x else { return None };
                            if !matches!(&**pb, F::Call("length", args) if args.is_empty()) {
                                return None;
                            }
                            let fk = as_top_field(pa)?;
                            let n = as_finite_num(y)?;
                            Some(FastRawAtom { key: fk.as_bytes(), op: FastAtomOp::LenCmp(c, n) })
                        };
                        return as_len_cmp(a, b, code).or_else(|| as_len_cmp(b, a, flipped));
                    }
                    None
                }
                _ => None,
            }
        }
        fn collect_atoms<'a>(p: &'a F, out: &mut Vec<FastRawAtom<'a>>) -> bool {
            if let F::And(a, b) = p {
                return collect_atoms(a, out) && collect_atoms(b, out);
            }
            if out.len() >= 4 {
                return false;
            }
            let Some(atom) = extract_atom(p) else { return false };
            if out.iter().any(|prev| prev.key == atom.key) {
                return false;
            }
            out.push(atom);
            true
        }
        let mut atoms = Vec::with_capacity(4);
        if collect_atoms(pred, &mut atoms) && !atoms.is_empty() {
            let mut key_mask = 0u64;
            for a in &atoms {
                key_mask |= fast_key_bit(a.key);
            }
            Some(FastRawPred { atoms, key_mask })
        } else {
            None
        }
    }
    let pruned_keys: Option<Vec<Rc<str>>> = match &fast_prog {
        FastProg::SelectField(pred, ks, _) => {
            let mut keys = Vec::new();
            if collect_root_fields(pred, &mut keys) {
                if !keys.iter().any(|p| p.as_ref() == *ks) {
                    keys.push(Rc::from(*ks));
                }
                if keys.len() <= 16 { Some(keys) } else { None }
            } else {
                None
            }
        }
        FastProg::ObjProj(pred_opt, fields) => {
            let mut keys = Vec::new();
            let pred_ok = pred_opt.map_or(true, |p| collect_root_fields(p, &mut keys));
            let mut all_ok = pred_ok;
            if all_ok {
                for (_, vf) in fields {
                    match vf {
                        FastObjVal::Identity => {
                            all_ok = false;
                            break;
                        }
                        FastObjVal::Lit(_) => {}
                        FastObjVal::Field(fk)
                        | FastObjVal::FieldLen(fk)
                        | FastObjVal::FieldArrIdx(fk, _)
                        | FastObjVal::FieldArith(fk, ..) => {
                            if !keys.iter().any(|p| p.as_ref() == *fk) {
                                if keys.len() >= 16 {
                                    all_ok = false;
                                    break;
                                }
                                keys.push(Rc::from(*fk));
                            }
                        }
                    }
                }
            }
            if all_ok { Some(keys) } else { None }
        }
        FastProg::StrInterp(pred_opt, iparts) => {
            let mut keys = Vec::new();
            let pred_ok = pred_opt.map_or(true, |p| collect_root_fields(p, &mut keys));
            let mut all_ok = pred_ok;
            if all_ok {
                for p in iparts {
                    if let FastInterpPart::Field(fk) = p {
                        if !keys.iter().any(|k| k.as_ref() == *fk) {
                            if keys.len() >= 16 {
                                all_ok = false;
                                break;
                            }
                            keys.push(Rc::from(*fk));
                        }
                    }
                }
            }
            if all_ok { Some(keys) } else { None }
        }
        FastProg::RowFmt(pred_opt, rfields, _) => {
            let mut keys = Vec::new();
            let mut all_ok = pred_opt.map_or(true, |p| collect_root_fields(p, &mut keys));
            if all_ok {
                for &fk in rfields {
                    if !keys.iter().any(|k| k.as_ref() == fk) {
                        if keys.len() >= 16 {
                            all_ok = false;
                            break;
                        }
                        keys.push(Rc::from(fk));
                    }
                }
            }
            if all_ok { Some(keys) } else { None }
        }
        FastProg::ArrProj { .. } if !o.slurp && !o.raw_input => {
            let mut keys = Vec::new();
            if collect_root_fields(&prog, &mut keys) {
                Some(keys)
            } else {
                None
            }
        }
        FastProg::None if !o.slurp && !o.raw_input => {
            let mut keys = Vec::new();
            if collect_root_fields(&prog, &mut keys) {
                Some(keys)
            } else {
                None
            }
        }
        _ => None,
    };
    let fast_eq_pred: Option<FastRawPred<'_>> = match &fast_prog {
        FastProg::SelectField(pred, _, _) | FastProg::SelectOnly(pred) => extract_fast_eq_pred(pred),
        FastProg::ObjProj(Some(pred), _)
        | FastProg::ArrProj { pred: Some(pred), .. }
        | FastProg::StrInterp(Some(pred), _)
        | FastProg::RowFmt(Some(pred), _, _)
        | FastProg::UpdateChain(Some(pred), _)
        | FastProg::DelFields(Some(pred), _) => extract_fast_eq_pred(pred),
        FastProg::None if pruned_keys.is_some() => {
            if let F::Pipe(ref a, _) = prog {
                if let F::Call("select", ref args) = **a {
                    if args.len() == 1 { extract_fast_eq_pred(&args[0]) } else { None }
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let obj_proj_plan: Option<ObjProjPlan<'_>> = match &fast_prog {
        FastProg::ObjProj(None, fields) => ObjProjPlan::build(fields),
        FastProg::ObjProj(Some(_), fields) if fast_eq_pred.is_some() => ObjProjPlan::build(fields),
        _ => None,
    };
    let str_interp_plan: Option<StrInterpPlan<'_>> = match &fast_prog {
        FastProg::StrInterp(None, iparts) => StrInterpPlan::build(iparts),
        FastProg::StrInterp(Some(_), iparts) if fast_eq_pred.is_some() => StrInterpPlan::build(iparts),
        _ => None,
    };
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RunMode {
        Normal,
        Extracted,
        PreFiltered,
        Skipped,
        Patched,
        RawEmitted,
        RawMulti,
        PatchErr,
    }
    let (patch_touched, patch_touched_mask): (Vec<&[u8]>, u64) =
        if let FastProg::UpdateChain(_, ref steps) = fast_prog {
            let mut t: Vec<&[u8]> = Vec::with_capacity(steps.len() * 2);
            let mut m = 0u64;
            for st in steps {
                let kb = st.key.as_bytes();
                if !t.contains(&kb) {
                    t.push(kb);
                    let f = kb.first().copied().unwrap_or(0) as usize;
                    let l = kb.last().copied().unwrap_or(0) as usize;
                    m |= 1u64 << ((kb.len() ^ (f << 2) ^ (l << 4)) & 63);
                }
                if let FastUpdateRhs::Field(rk) = st.rhs {
                    let rb = rk.as_bytes();
                    if !t.contains(&rb) {
                        t.push(rb);
                        let f = rb.first().copied().unwrap_or(0) as usize;
                        let l = rb.last().copied().unwrap_or(0) as usize;
                        m |= 1u64 << ((rb.len() ^ (f << 2) ^ (l << 4)) & 63);
                    }
                }
            }
            (t, m)
        } else if let FastProg::DelFields(_, ref dks) = fast_prog {
            let mut m = 0u64;
            for &kb in dks {
                let f = kb.first().copied().unwrap_or(0) as usize;
                let l = kb.last().copied().unwrap_or(0) as usize;
                m |= 1u64 << ((kb.len() ^ (f << 2) ^ (l << 4)) & 63);
            }
            (dks.clone(), m)
        } else {
            (Vec::new(), 0)
        };
    let mut patch_slots: Vec<PatchSlot> = Vec::new();
    let mut key_spans: Vec<(usize, usize)> = Vec::new();
    // Slurp-mode streaming field pruning: when `-s` is active and the top-level program
    // only accesses a small static set of top-level keys on each slurped object element
    // (e.g. `map(.ms) | add`, `[.[] | select(.lvl=="err") | .ms] | add`,
    // `group_by(.svc) | map({svc:.[0].svc, n:length})`, `sort_by(.id) | map(.id)`),
    // extract only those keys per NDJSON object while skipping all other fields.
    fn collect_elem_keys(f: &F, keys: &mut Vec<Rc<str>>) -> bool {
        fn push_k(k: &Rc<str>, keys: &mut Vec<Rc<str>>) -> bool {
            if !keys.iter().any(|p| p.as_ref() == k.as_ref()) {
                if keys.len() >= 16 {
                    return false;
                }
                keys.push(Rc::clone(k));
            }
            true
        }
        match f {
            F::Lit(_) | F::Var(_) => true,
            F::Index(t, k, _) => {
                if matches!(**t, F::Identity) {
                    if let F::Lit(J::Str(ks)) = &**k {
                        push_k(ks, keys)
                    } else {
                        false
                    }
                } else {
                    collect_elem_keys(t, keys) && collect_elem_keys(k, keys)
                }
            }
            F::Bin(_, a, b) | F::And(a, b) | F::Or(a, b) | F::Alt(a, b) => {
                collect_elem_keys(a, keys) && collect_elem_keys(b, keys)
            }
            F::Comma(items) => items.iter().all(|it| collect_elem_keys(it, keys)),
            F::Neg(a) | F::Try(a) => collect_elem_keys(a, keys),
            F::TryCatch(a, b) => collect_elem_keys(a, keys) && b.as_deref().map_or(true, |h| collect_elem_keys(h, keys)),
            F::If(c, t, e) => {
                collect_elem_keys(c, keys) && collect_elem_keys(t, keys) && collect_elem_keys(e, keys)
            }
            F::Collect(Some(a)) => collect_elem_keys(a, keys),
            F::Collect(None) => true,
            F::Object(items) => items
                .iter()
                .all(|(kf, vf)| collect_elem_keys(kf, keys) && collect_elem_keys(vf, keys)),
            F::StrInterp(parts) => parts.iter().all(|p| match p {
                StrPart::Lit(_) => true,
                StrPart::Expr(e) => collect_elem_keys(e, keys),
            }),
            F::Pipe(a, b) => {
                if let F::Call("select", args) = &**a {
                    args.len() == 1 && collect_elem_keys(&args[0], keys) && collect_elem_keys(b, keys)
                } else {
                    // `a` transforms `.` without exposing pruned fields, so `b` can be anything.
                    collect_elem_keys(a, keys)
                }
            }
            _ => false,
        }
    }
    fn collect_group_keys(f: &F, keys: &mut Vec<Rc<str>>) -> bool {
        match f {
            F::Lit(_) | F::Var(_) => true,
            F::Call("length", args) if args.is_empty() => true,
            F::Call("map", args) if args.len() == 1 => collect_elem_keys(&args[0], keys),
            F::Index(t, _k, _) => {
                if matches!(**t, F::Identity) {
                    false // `.[0]` alone returns whole object!
                } else if let F::Index(base, idx_k, _) = &**t {
                    // `.[0].field` / `.[-1].field`
                    matches!(**base, F::Identity)
                        && matches!(**idx_k, F::Lit(J::Num(..)))
                        && matches!(_k.as_ref(), F::Lit(J::Str(ks)) if {
                            if !keys.iter().any(|p| p.as_ref() == ks.as_ref()) {
                                if keys.len() >= 16 { false } else { keys.push(Rc::clone(ks)); true }
                            } else { true }
                        })
                } else {
                    collect_group_keys(t, keys)
                }
            }
            F::Bin(_, a, b) | F::And(a, b) | F::Or(a, b) | F::Alt(a, b) => {
                collect_group_keys(a, keys) && collect_group_keys(b, keys)
            }
            F::Object(items) => items
                .iter()
                .all(|(kf, vf)| matches!(kf, F::Lit(_)) && collect_group_keys(vf, keys)),
            F::Pipe(a, _b) => collect_group_keys(a, keys),
            _ => false,
        }
    }
    fn init_ignores_dot(f: &F) -> bool {
        match f {
            F::Lit(_) | F::Var(_) | F::Collect(None) => true,
            F::Object(items) => items.iter().all(|(k, v)| init_ignores_dot(k) && init_ignores_dot(v)),
            F::Collect(Some(a)) => init_ignores_dot(a),
            F::Comma(items) => items.iter().all(init_ignores_dot),
            _ => false,
        }
    }
    fn collect_var_keys(f: &F, var: &str, keys: &mut Vec<Rc<str>>) -> bool {
        fn push_k(k: &Rc<str>, keys: &mut Vec<Rc<str>>) -> bool {
            if !keys.iter().any(|p| p.as_ref() == k.as_ref()) {
                if keys.len() >= 16 {
                    return false;
                }
                keys.push(Rc::clone(k));
            }
            true
        }
        match f {
            F::Identity | F::Lit(_) | F::Format(_) | F::Collect(None) => true,
            F::Var(v) => v != var,
            F::Index(t, k, _) => {
                if let F::Var(v) = &**t {
                    if v == var {
                        return matches!(&**k, F::Lit(J::Str(ks)) if push_k(ks, keys));
                    }
                }
                collect_var_keys(t, var, keys) && collect_var_keys(k, var, keys)
            }
            F::Bin(_, a, b) | F::And(a, b) | F::Or(a, b) | F::Alt(a, b) | F::Pipe(a, b) | F::Update(_, a, b) => {
                collect_var_keys(a, var, keys) && collect_var_keys(b, var, keys)
            }
            F::Comma(items) => items.iter().all(|it| collect_var_keys(it, var, keys)),
            F::Neg(a) | F::Try(a) | F::Collect(Some(a)) | F::Iterate(a, _) => collect_var_keys(a, var, keys),
            F::TryCatch(a, b) => collect_var_keys(a, var, keys) && b.as_deref().map_or(true, |h| collect_var_keys(h, var, keys)),
            F::If(c, t, e) => {
                collect_var_keys(c, var, keys) && collect_var_keys(t, var, keys) && collect_var_keys(e, var, keys)
            }
            F::Object(items) => items
                .iter()
                .all(|(kf, vf)| collect_var_keys(kf, var, keys) && collect_var_keys(vf, var, keys)),
            F::StrInterp(parts) => parts.iter().all(|p| match p {
                StrPart::Lit(_) => true,
                StrPart::Expr(e) => collect_var_keys(e, var, keys),
            }),
            F::Call(_, args) => args.iter().all(|a| collect_var_keys(a, var, keys)),
            F::Bind(bx) => {
                let (e, bpat, body) = &**bx;
                collect_var_keys(e, var, keys) && (bpat.binds_var(var) || collect_var_keys(body, var, keys))
            }
            F::Reduce(bx) => {
                let (e, rpat, init, upd) = &**bx;
                collect_var_keys(e, var, keys)
                    && collect_var_keys(init, var, keys)
                    && (rpat.binds_var(var) || collect_var_keys(upd, var, keys))
            }
            _ => false,
        }
    }
    fn collect_slurp_array_keys(f: &F, keys: &mut Vec<Rc<str>>) -> bool {
        match f {
            F::Call("map", args) if args.len() == 1 => collect_elem_keys(&args[0], keys),
            F::Collect(Some(inner)) => match &**inner {
                F::Pipe(iter_f, rest) if matches!(&**iter_f, F::Iterate(b, false) if matches!(**b, F::Identity)) => {
                    collect_elem_keys(rest, keys)
                }
                _ => false,
            },
            F::Reduce(bx) => {
                let (expr, pat, init, upd) = &**bx;
                let Some(var) = pat.as_simple_var() else { return false };
                if !init_ignores_dot(init) {
                    return false;
                }
                let expr_ok = match expr {
                    F::Iterate(b, false) if matches!(**b, F::Identity) => true,
                    F::Pipe(a, b) if matches!(&**a, F::Iterate(ib, false) if matches!(**ib, F::Identity)) => {
                        matches!(&**b, F::Call("select", sargs) if sargs.len() == 1 && collect_elem_keys(&sargs[0], keys))
                    }
                    _ => false,
                };
                expr_ok && collect_var_keys(upd, var, keys)
            }
            F::Pipe(a, b) => {
                if let F::Call("sort_by" | "unique_by", args) = &**a {
                    args.len() == 1 && collect_elem_keys(&args[0], keys) && collect_slurp_array_keys(b, keys)
                } else if let F::Call("min_by" | "max_by", args) = &**a {
                    args.len() == 1 && collect_elem_keys(&args[0], keys) && collect_elem_keys(b, keys)
                } else if let F::Call("group_by", args) = &**a {
                    if args.len() == 1 && collect_elem_keys(&args[0], keys) {
                        match &**b {
                            F::Call("map", margs) if margs.len() == 1 => collect_group_keys(&margs[0], keys),
                            F::Pipe(m, _) => matches!(&**m, F::Call("map", margs) if margs.len() == 1 && collect_group_keys(&margs[0], keys)),
                            _ => false,
                        }
                    } else {
                        false
                    }
                } else {
                    collect_slurp_array_keys(a, keys)
                }
            }
            _ => false,
        }
    }
    const MAX_GROUP_AGGS: usize = 6;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GroupAggOp<'a> {
        MapAdd(&'a str),
        MapMax(&'a str),
        MapMin(&'a str),
    }
    impl<'a> GroupAggOp<'a> {
        fn field(self) -> &'a str {
            match self {
                GroupAggOp::MapAdd(f) | GroupAggOp::MapMax(f) | GroupAggOp::MapMin(f) => f,
            }
        }
    }
    enum SlurpFast<'a> {
        None,
        /// `length` (counts slurped JSON values without allocating `Vec<J>`)
        Count,
        /// `.[0]`, `.[-1]`, or `.[k]` (k >= 0) without materializing all slurped values
        Index(i64),
        /// `[map(select(pred)) |] map(.k) | add` or `[.[] | .k] | add`
        MapFieldAdd { key: &'a str, opt: bool, pred: Option<(FastRawPred<'a>, &'a F)> },
        /// `[map(select(pred)) |] map(.k) | add / length` or `[.[] | .k] | add / length`
        MapFieldAvg { key: &'a str, opt: bool, pred: Option<(FastRawPred<'a>, &'a F)> },
        /// `[map(select(pred)) |] map(.k) | min` or `max`
        MapFieldMinMax {
            key: &'a str,
            opt: bool,
            is_max: bool,
            pred: Option<(FastRawPred<'a>, &'a F)>,
        },
        /// `[map(select(pred)) |] min_by(.k)` or `max_by(.k)`
        MinMaxByField {
            key: &'a str,
            opt: bool,
            is_max: bool,
            pred: Option<(FastRawPred<'a>, &'a F)>,
        },
        /// `map(select(.p == LIT) | .k) | add` or `[.[] | select(.p == LIT) | .k] | add`
        SelectEqFieldAdd(&'a str, bool, FastRawPred<'a>, Vec<Rc<str>>),
        /// `[map(select(pred)) |] map(.k) | unique` or `[.[] | .k] | unique`
        MapFieldUnique { key: &'a str, opt: bool, pred: Option<(FastRawPred<'a>, &'a F)> },
        /// `[map(select(pred)) |] unique_by(.k) | length` or `map(.k) | unique | length`
        MapFieldUniqueLen { key: &'a str, opt: bool, pred: Option<(FastRawPred<'a>, &'a F)> },
        /// `[map(select(pred)) |] unique_by(.k)`
        UniqueByField { key: &'a str, opt: bool, pred: Option<(FastRawPred<'a>, &'a F)> },
        /// `map(select(pred)) | length` or `[.[] | select(pred)] | length`
        SelectCount(FastRawPred<'a>, &'a F),
        /// `sort_by(.k) | .[-K:]`, `sort_by(.k) | .[:K]`, `sort_by(.k) | reverse | .[:K]`, or `sort_by(.k) | reverse | .[-K:]` (with optional leading `map(select(pred)) |`)
        SortByFieldSlice {
            key: &'a str,
            opt: bool,
            take_last: bool,
            reverse_out: bool,
            limit: usize,
            pred: Option<(FastRawPred<'a>, &'a F)>,
        },
        /// `group_by(.k) | map(body)` (with optional leading `map(select(pred)) |`)
        GroupByAgg {
            key: &'a str,
            body: &'a F,
            aggs: Vec<GroupAggOp<'a>>,
            wanted: Vec<Rc<str>>,
            pred: Option<(FastRawPred<'a>, &'a F)>,
        },
    }
    fn extract_group_agg_op<'a>(f: &'a F) -> Option<GroupAggOp<'a>> {
        let F::Pipe(lhs, rhs) = f else { return None };
        let kind: u8 = match &**rhs {
            F::Call("add", args) if args.is_empty() => 0,
            F::Call("max", args) if args.is_empty() => 1,
            F::Call("min", args) if args.is_empty() => 2,
            _ => return None,
        };
        let field = match &**lhs {
            F::Call("map", args) if args.len() == 1 => match &args[0] {
                F::Index(base, kf, false) if matches!(**base, F::Identity) => match &**kf {
                    F::Lit(J::Str(ks)) => ks.as_ref(),
                    _ => return None,
                },
                _ => return None,
            },
            F::Collect(Some(inner)) => match &**inner {
                F::Pipe(it, proj) if matches!(&**it, F::Iterate(b, false) if matches!(**b, F::Identity)) => {
                    match &**proj {
                        F::Index(base, kf, false) if matches!(**base, F::Identity) => match &**kf {
                            F::Lit(J::Str(ks)) => ks.as_ref(),
                            _ => return None,
                        },
                        _ => return None,
                    }
                }
                _ => return None,
            },
            _ => return None,
        };
        Some(match kind {
            0 => GroupAggOp::MapAdd(field),
            1 => GroupAggOp::MapMax(field),
            _ => GroupAggOp::MapMin(field),
        })
    }
    fn collect_group_agg_body<'a>(f: &'a F, key: &str, aggs: &mut Vec<GroupAggOp<'a>>) -> bool {
        if let Some(op) = extract_group_agg_op(f) {
            if !aggs.contains(&op) {
                if aggs.len() >= MAX_GROUP_AGGS {
                    return false;
                }
                aggs.push(op);
            }
            return true;
        }
        match f {
            F::Lit(_) => true,
            F::Call("length", args) if args.is_empty() => true,
            F::Index(base, idx, false) => {
                let key_ok = matches!(&**idx, F::Lit(J::Str(k)) if k.as_ref() == key);
                let base_ok = matches!(&**base, F::Index(t, i, false)
                    if matches!(**t, F::Identity) && matches!(&**i, F::Lit(J::Num(n, _)) if *n == 0.0))
                    || matches!(&**base, F::Call("first", args) if args.is_empty());
                key_ok && base_ok
            }
            F::Bin(op, a, b) if matches!(*op, "+" | "-" | "*" | "/") => {
                collect_group_agg_body(a, key, aggs) && collect_group_agg_body(b, key, aggs)
            }
            F::Object(pairs) => pairs
                .iter()
                .all(|(kf, vf)| matches!(kf, F::Lit(J::Str(_))) && collect_group_agg_body(vf, key, aggs)),
            F::Collect(None) => true,
            F::Collect(Some(inner)) => match &**inner {
                F::Comma(items) => items.iter().all(|it| collect_group_agg_body(it, key, aggs)),
                other => collect_group_agg_body(other, key, aggs),
            },
            F::StrInterp(parts) => parts.iter().all(|p| match p {
                StrPart::Lit(_) => true,
                StrPart::Expr(e) => collect_group_agg_body(e, key, aggs),
            }),
            _ => false,
        }
    }
    fn eval_group_agg_body(
        f: &F,
        key: &str,
        kval: &J,
        count: usize,
        aggs: &[GroupAggOp<'_>],
        agg_vals: &[J],
    ) -> Result<J, String> {
        if let Some(op) = extract_group_agg_op(f) {
            let idx = aggs.iter().position(|&x| x == op).unwrap_or(0);
            return Ok(agg_vals.get(idx).cloned().unwrap_or(J::Null));
        }
        match f {
            F::Lit(j) => Ok(j.clone()),
            F::Call("length", _) => Ok(J::num(count as f64)),
            F::Index(..) => Ok(kval.clone()),
            F::Bin(op, a, b) => {
                let va = eval_group_agg_body(a, key, kval, count, aggs, agg_vals)?;
                let vb = eval_group_agg_body(b, key, kval, count, aggs, agg_vals)?;
                arith(op, &va, &vb)
            }
            F::Object(pairs) => {
                let mut jo = JObj::with_capacity(pairs.len());
                for (kf, vf) in pairs {
                    if let F::Lit(J::Str(ks)) = kf {
                        jo.insert(ks.clone(), eval_group_agg_body(vf, key, kval, count, aggs, agg_vals)?);
                    }
                }
                Ok(J::Obj(Rc::new(jo)))
            }
            F::Collect(None) => Ok(J::Arr(Rc::new(Vec::new()))),
            F::Collect(Some(inner)) => match &**inner {
                F::Comma(items) => {
                    let mut v = Vec::with_capacity(items.len());
                    for it in items {
                        v.push(eval_group_agg_body(it, key, kval, count, aggs, agg_vals)?);
                    }
                    Ok(J::Arr(Rc::new(v)))
                }
                other => Ok(J::Arr(Rc::new(vec![eval_group_agg_body(other, key, kval, count, aggs, agg_vals)?]))),
            },
            F::StrInterp(parts) => {
                let mut s = String::new();
                for p in parts {
                    match p {
                        StrPart::Lit(t) => s.push_str(t),
                        StrPart::Expr(e) => {
                            let val = eval_group_agg_body(e, key, kval, count, aggs, agg_vals)?;
                            match val {
                                J::Str(st) => s.push_str(&st),
                                other => dump(&mut s, &other, None, 0, false),
                            }
                        }
                    }
                }
                Ok(J::Str(s.into()))
            }
            _ => Ok(J::Null),
        }
    }
    fn extract_map_field<'a>(lhs: &'a F) -> Option<(&'a str, bool)> {
        match lhs {
            F::Call("map", args) if args.len() == 1 => match &args[0] {
                F::Index(base, kf, opt) if matches!(**base, F::Identity) => match &**kf {
                    F::Lit(J::Str(ks)) => Some((ks.as_ref(), *opt)),
                    _ => None,
                },
                _ => None,
            },
            F::Collect(Some(inner)) => match &**inner {
                F::Pipe(it, proj) if matches!(&**it, F::Iterate(b, false) if matches!(**b, F::Identity)) => {
                    match &**proj {
                        F::Index(base, kf, opt) if matches!(**base, F::Identity) => match &**kf {
                            F::Lit(J::Str(ks)) => Some((ks.as_ref(), *opt)),
                            _ => None,
                        },
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }
    fn extract_select_eq_field<'a>(
        lhs: &'a F,
        extract_eq: &dyn Fn(&'a F) -> Option<FastRawPred<'a>>,
    ) -> Option<(&'a str, bool, FastRawPred<'a>, Vec<Rc<str>>)> {
        let body: &F = match lhs {
            F::Call("map", args) if args.len() == 1 => &args[0],
            F::Collect(Some(inner)) => match &**inner {
                F::Pipe(it, rest) if matches!(&**it, F::Iterate(b, false) if matches!(**b, F::Identity)) => rest,
                _ => return None,
            },
            _ => return None,
        };
        let F::Pipe(sel, proj) = body else { return None };
        let F::Call("select", sargs) = &**sel else { return None };
        if sargs.len() != 1 {
            return None;
        }
        let eq_pred = extract_eq(&sargs[0])?;
        if eq_pred.has_str_pred() {
            return None;
        }
        let F::Index(base, kf, opt) = &**proj else { return None };
        if !matches!(**base, F::Identity) {
            return None;
        }
        let F::Lit(J::Str(ks)) = &**kf else { return None };
        let mut wanted = Vec::with_capacity(eq_pred.atoms.len() + 1);
        for a in &eq_pred.atoms {
            let pk = std::str::from_utf8(a.key).ok()?;
            if !wanted.iter().any(|w: &Rc<str>| w.as_ref() == pk) {
                wanted.push(Rc::from(pk));
            }
        }
        if !wanted.iter().any(|w: &Rc<str>| w.as_ref() == ks.as_ref()) {
            wanted.push(Rc::clone(ks));
        }
        Some((ks.as_ref(), *opt, eq_pred, wanted))
    }
    fn slice_const_i64(f: &F) -> Option<i64> {
        match f {
            F::Lit(J::Num(n, _)) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
            F::Neg(inner) => slice_const_i64(inner).and_then(|v| v.checked_neg()),
            _ => None,
        }
    }
    fn extract_single_field_arg<'a>(f: &'a F, name: &str) -> Option<(&'a str, bool)> {
        let F::Call(cname, args) = f else { return None };
        if *cname != name || args.len() != 1 {
            return None;
        }
        let F::Index(base, kf, opt) = &args[0] else { return None };
        if !matches!(**base, F::Identity) {
            return None;
        }
        let F::Lit(J::Str(ks)) = &**kf else { return None };
        Some((ks.as_ref(), *opt))
    }
    fn extract_map_select<'a>(
        f: &'a F,
        extract_eq: &dyn Fn(&'a F) -> Option<FastRawPred<'a>>,
    ) -> Option<(FastRawPred<'a>, &'a F)> {
        let pf: &F = match f {
            F::Call("map", args) if args.len() == 1 => match &args[0] {
                F::Call("select", sargs) if sargs.len() == 1 => &sargs[0],
                _ => return None,
            },
            F::Collect(Some(inner)) => match &**inner {
                F::Pipe(it, sel) if matches!(&**it, F::Iterate(b, false) if matches!(**b, F::Identity)) => {
                    match &**sel {
                        F::Call("select", sargs) if sargs.len() == 1 => &sargs[0],
                        _ => return None,
                    }
                }
                _ => return None,
            },
            _ => return None,
        };
        extract_eq(pf).map(|rp| (rp, pf))
    }
    fn match_slurp_stages<'a>(
        stages: &[&'a F],
        pred: Option<(FastRawPred<'a>, &'a F)>,
        extract_eq: &dyn Fn(&'a F) -> Option<FastRawPred<'a>>,
    ) -> SlurpFast<'a> {
        let parse_slice = |sl: &F| -> Option<(bool, usize)> {
            if let F::Slice(base, st, en, false) = sl {
                if matches!(**base, F::Identity) {
                    return match (
                        st.as_deref().and_then(slice_const_i64),
                        en.as_deref().and_then(slice_const_i64),
                        st.is_some(),
                        en.is_some(),
                    ) {
                        (Some(s), None, true, false) if s < 0 && (-s) <= 1024 => Some((true, (-s) as usize)),
                        (None, Some(e), false, true) if (0..=1024).contains(&e) => Some((false, e as usize)),
                        (Some(0), Some(e), true, true) if (0..=1024).contains(&e) => Some((false, e as usize)),
                        _ => None,
                    };
                }
            }
            None
        };
        match stages {
            [s0] => match s0 {
                F::Call("length", args) if args.is_empty() => match pred {
                    None => SlurpFast::Count,
                    Some((rp, pf)) => SlurpFast::SelectCount(rp, pf),
                },
                F::Index(base, idx_e, _) if pred.is_none() && matches!(**base, F::Identity) => {
                    match slice_const_i64(idx_e) {
                        Some(k) if k >= 0 || k == -1 => SlurpFast::Index(k),
                        _ => SlurpFast::None,
                    }
                }
                F::Call(cn @ ("min_by" | "max_by"), args) if args.len() == 1 => {
                    match extract_single_field_arg(s0, cn) {
                        Some((ks, opt)) => SlurpFast::MinMaxByField {
                            key: ks,
                            opt,
                            is_max: *cn == "max_by",
                            pred,
                        },
                        None => SlurpFast::None,
                    }
                }
                F::Call("unique_by", args) if args.len() == 1 => {
                    match extract_single_field_arg(s0, "unique_by") {
                        Some((ks, opt)) => SlurpFast::UniqueByField { key: ks, opt, pred },
                        None => SlurpFast::None,
                    }
                }
                _ => SlurpFast::None,
            },
            [s0, s1] => {
                if matches!(s1, F::Call("add", args) if args.is_empty()) {
                    if let Some((ks, opt)) = extract_map_field(s0) {
                        return SlurpFast::MapFieldAdd { key: ks, opt, pred };
                    }
                    if pred.is_none() {
                        if let Some((ks, opt, eq_pred, wanted)) = extract_select_eq_field(s0, extract_eq) {
                            return SlurpFast::SelectEqFieldAdd(ks, opt, eq_pred, wanted);
                        }
                    }
                }
                if matches!(
                    s1,
                    F::Bin("/", a, b)
                        if matches!(&**a, F::Call("add", aargs) if aargs.is_empty())
                        && matches!(&**b, F::Call("length", bargs) if bargs.is_empty())
                ) {
                    if let Some((ks, opt)) = extract_map_field(s0) {
                        return SlurpFast::MapFieldAvg { key: ks, opt, pred };
                    }
                }
                if matches!(s1, F::Call("min" | "max", args) if args.is_empty()) {
                    let is_max = matches!(s1, F::Call("max", _));
                    if let Some((ks, opt)) = extract_map_field(s0) {
                        return SlurpFast::MapFieldMinMax { key: ks, opt, is_max, pred };
                    }
                }
                if matches!(s1, F::Call("unique", args) if args.is_empty()) {
                    if let Some((ks, opt)) = extract_map_field(s0) {
                        return SlurpFast::MapFieldUnique { key: ks, opt, pred };
                    }
                }
                if matches!(s1, F::Call("length", args) if args.is_empty()) {
                    if let Some((ks, opt)) = extract_single_field_arg(s0, "unique_by") {
                        return SlurpFast::MapFieldUniqueLen { key: ks, opt, pred };
                    }
                }
                if let Some((ks, opt)) = extract_single_field_arg(s0, "sort_by") {
                    if let Some((take_last, limit)) = parse_slice(s1) {
                        return SlurpFast::SortByFieldSlice {
                            key: ks,
                            opt,
                            take_last,
                            reverse_out: false,
                            limit,
                            pred,
                        };
                    }
                }
                let gkey = match s0 {
                    F::Call("group_by", args) if args.len() == 1 => match &args[0] {
                        F::Index(base, kf, false) if matches!(**base, F::Identity) => match &**kf {
                            F::Lit(J::Str(ks)) => Some(ks.as_ref()),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                };
                let mbody = match s1 {
                    F::Call("map", args) if args.len() == 1 => Some(&args[0]),
                    _ => None,
                };
                if let (Some(ks), Some(body)) = (gkey, mbody) {
                    let mut aggs = Vec::new();
                    if collect_group_agg_body(body, ks, &mut aggs) {
                        let mut wanted = Vec::with_capacity(aggs.len() + 1);
                        wanted.push(Rc::from(ks));
                        for agg in &aggs {
                            let f = agg.field();
                            if !wanted.iter().any(|w: &Rc<str>| w.as_ref() == f) {
                                wanted.push(Rc::from(f));
                            }
                        }
                        return SlurpFast::GroupByAgg { key: ks, body, aggs, wanted, pred };
                    }
                }
                SlurpFast::None
            }
            [s0, s1, s2] => {
                if matches!(s1, F::Call("unique", args) if args.is_empty())
                    && matches!(s2, F::Call("length", args) if args.is_empty())
                {
                    if let Some((ks, opt)) = extract_map_field(s0) {
                        return SlurpFast::MapFieldUniqueLen { key: ks, opt, pred };
                    }
                }
                if matches!(s1, F::Call("reverse", args) if args.is_empty()) {
                    if let Some((ks, opt)) = extract_single_field_arg(s0, "sort_by") {
                        if let Some((tl, limit)) = parse_slice(s2) {
                            return SlurpFast::SortByFieldSlice {
                                key: ks,
                                opt,
                                take_last: !tl,
                                reverse_out: true,
                                limit,
                                pred,
                            };
                        }
                    }
                }
                SlurpFast::None
            }
            _ => SlurpFast::None,
        }
    }
    let slurp_fast: SlurpFast<'_> =
        if o.slurp && !o.raw_input && !o.null_input && !o.raw0 && !o.ascii_output {
            let mut stages = Vec::with_capacity(4);
            flatten_pipes(&prog, &mut stages);
            if stages.len() >= 2 {
                if let Some((rp, pf)) = extract_map_select(stages[0], &extract_fast_eq_pred) {
                    match_slurp_stages(&stages[1..], Some((rp, pf)), &extract_fast_eq_pred)
                } else {
                    match_slurp_stages(&stages, None, &extract_fast_eq_pred)
                }
            } else {
                match_slurp_stages(&stages, None, &extract_fast_eq_pred)
            }
        } else {
            SlurpFast::None
        };
    let slurp_pruned_keys: Option<Vec<Rc<str>>> = if o.slurp && matches!(slurp_fast, SlurpFast::None) {
        let mut keys = Vec::new();
        if collect_slurp_array_keys(&prog, &mut keys) && !keys.is_empty() {
            Some(keys)
        } else {
            None
        }
    } else {
        None
    };
    let indent = if o.compact { None } else { o.indent };
    let emit_val = |r: &J, out: &mut String| -> Result<(), JE> {
        if o.raw0 {
            if let J::Str(s) = r {
                if s.as_bytes().contains(&0) {
                    return Err(JE::from(
                        "Cannot dump a string containing NUL with --raw-output0 option".to_string(),
                    ));
                }
                out.push_str(s);
            } else {
                let mark = out.len();
                dump(out, r, indent, 0, o.sort_keys);
                if o.ascii_output && !out[mark..].is_ascii() {
                    let raw_json = out.split_off(mark);
                    append_json_ascii(out, &raw_json);
                }
            }
            out.push('\0');
        } else {
            match (r, o.raw) {
                (J::Str(s), true) => out.push_str(s),
                _ => {
                    let mark = out.len();
                    dump(out, r, indent, 0, o.sort_keys);
                    if o.ascii_output && !out[mark..].is_ascii() {
                        let raw_json = out.split_off(mark);
                        append_json_ascii(out, &raw_json);
                    }
                }
            }
            if !o.join {
                out.push('\n');
            }
        }
        Ok(())
    };
    let mut run_one = |v: J, loc_fn: &dyn Fn() -> String, out: &mut String, mode: RunMode| -> (bool, Option<Rc<JObj>>) {
        const J_NULL: &J = &J::Null;
        let unwrap_obj = |val: J| -> Option<Rc<JObj>> {
            match val {
                J::Obj(rc) if Rc::strong_count(&rc) == 1 => Some(rc),
                _ => None,
            }
        };
        if mode == RunMode::Skipped {
            last_err = false;
            return (true, None);
        }
        if mode == RunMode::RawMulti {
            last = Some(v.truthy());
            last_err = false;
            if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                if !io.write(1, out.as_bytes()) {
                    return (false, None);
                }
                out.clear();
                if o.unbuffered {
                    crate::shell::flush_out();
                }
            }
            return (true, None);
        }
        if mode == RunMode::Patched || mode == RunMode::RawEmitted {
            last = Some(if mode == RunMode::Patched { true } else { v.truthy() });
            last_err = false;
            if !o.join {
                out.push('\n');
            }
            if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                if !io.write(1, out.as_bytes()) {
                    return (false, None);
                }
                out.clear();
                if o.unbuffered {
                    crate::shell::flush_out();
                }
            }
            return (true, None);
        }
        if mode == RunMode::PatchErr {
            errw_flush(io, out);
            let loc = loc_fn();
            if let J::Str(msg) = v {
                io.errf(format_args!("jq: error (at {}): {}\n", loc, msg));
            }
            last_err = true;
            return (true, None);
        }
        if mode == RunMode::Extracted {
            last = Some(v.truthy());
            match (&v, o.raw) {
                (J::Str(s), true) => out.push_str(s),
                _ => dump(out, &v, indent, 0, o.sort_keys),
            }
            if !o.join {
                out.push('\n');
            }
            if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                if !io.write(1, out.as_bytes()) {
                    return (false, None);
                }
                out.clear();
                if o.unbuffered {
                    crate::shell::flush_out();
                }
            }
            last_err = false;
            return (true, None);
        }
        if let FastProg::UpdateChain(pred_opt, ref steps) = fast_prog {
            let mut run_fast_upd = matches!(v, J::Obj(_));
            if run_fast_upd {
                if let Some(pred) = pred_opt {
                    match eval_pred_fast(pred, &v) {
                        Some(Ok(true)) => {}
                        Some(Ok(false)) => {
                            last_err = false;
                            return (true, unwrap_obj(v));
                        }
                        Some(Err(e)) => {
                            errw_flush(io, out);
                            let loc = loc_fn();
                            io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                            last_err = true;
                            return (true, unwrap_obj(v));
                        }
                        None => run_fast_upd = false,
                    }
                }
            }
            if run_fast_upd {
                for (si, st) in steps.iter().enumerate() {
                    if let FastUpdateRhs::ArrMap(mop) = st.rhs {
                        let earlier_writes = steps[..si].iter().any(|prev| prev.key == st.key);
                        if earlier_writes {
                            run_fast_upd = false;
                            break;
                        }
                        if let J::Obj(ref oref) = v {
                            if !oref.get(st.key).is_some_and(|fv| can_fast_arr_map(fv, mop)) {
                                run_fast_upd = false;
                                break;
                            }
                        }
                    }
                }
            }
            if run_fast_upd {
              if let J::Obj(mut rc) = v {
                let jo = Rc::make_mut(&mut rc);
                let mut err_msg: Option<String> = None;
                for step in steps {
                    if let FastUpdateRhs::ArrMap(mop) = step.rhs {
                        if let Some(idx) = jo.pos(step.key) {
                            let _ = apply_arr_map_in_place(&mut jo.as_mut_slice()[idx].1, mop);
                        }
                        continue;
                    }
                    if let FastUpdateRhs::StrTransform(sop) = step.rhs {
                        match jo.pos(step.key) {
                            Some(idx) => {
                                let cur = &jo.as_slice()[idx].1;
                                match apply_str_update(cur, sop) {
                                    Ok(nv) => jo.as_mut_slice()[idx].1 = nv,
                                    Err(e) => {
                                        err_msg = Some(e);
                                        break;
                                    }
                                }
                            }
                            None => match apply_str_update(&J::Null, sop) {
                                Ok(nv) => jo.insert(step.key.clone(), nv),
                                Err(e) => {
                                    err_msg = Some(e);
                                    break;
                                }
                            },
                        }
                        continue;
                    }
                    let rhs_val = match step.rhs {
                        FastUpdateRhs::Lit(j) => j.clone(),
                        FastUpdateRhs::Field(rk) => jo.get(rk).cloned().unwrap_or(J::Null),
                        FastUpdateRhs::FieldLen(rk) => {
                            let src = jo.get(rk).unwrap_or(J_NULL);
                            match length(src) {
                                Ok(lv) => lv,
                                Err(e) => {
                                    err_msg = Some(e);
                                    break;
                                }
                            }
                        }
                        FastUpdateRhs::FieldArrIdx(rk, aidx) => {
                            let src = jo.get(rk).unwrap_or(J_NULL);
                            match src {
                                J::Null => J::Null,
                                J::Arr(a) => {
                                    let pos = if aidx < 0 { a.len() as i64 + aidx } else { aidx };
                                    if pos >= 0 && (pos as usize) < a.len() {
                                        a[pos as usize].clone()
                                    } else {
                                        J::Null
                                    }
                                }
                                other => {
                                    err_msg = Some(format!("Cannot index {} with number", other.kind()));
                                    break;
                                }
                            }
                        }
                        FastUpdateRhs::FieldArith(rk, op, k, lhs_is_lit) => {
                            let src = jo.get(rk).unwrap_or(J_NULL);
                            let kv = J::num(k);
                            let res = if lhs_is_lit {
                                arith(op, &kv, src)
                            } else {
                                arith(op, src, &kv)
                            };
                            match res {
                                Ok(av) => av,
                                Err(e) => {
                                    err_msg = Some(e);
                                    break;
                                }
                            }
                        }
                        FastUpdateRhs::StrTransform(_) | FastUpdateRhs::ArrMap(_) => unreachable!(),
                    };
                    match jo.pos(step.key) {
                        Some(idx) => {
                            let cur = &jo.as_slice()[idx].1;
                            let new_res = match step.op {
                                "=" => Ok(rhs_val),
                                "//=" => Ok(if cur.truthy() {
                                    cur.clone()
                                } else {
                                    rhs_val
                                }),
                                _ => arith(&step.op[..step.op.len() - 1], cur, &rhs_val),
                            };
                            match new_res {
                                Ok(nv) => jo.as_mut_slice()[idx].1 = nv,
                                Err(e) => {
                                    err_msg = Some(e);
                                    break;
                                }
                            }
                        }
                        None => {
                            let new_res = match step.op {
                                "=" | "//=" => Ok(rhs_val),
                                _ => arith(&step.op[..step.op.len() - 1], &J::Null, &rhs_val),
                            };
                            match new_res {
                                Ok(nv) => jo.insert(step.key.clone(), nv),
                                Err(e) => {
                                    err_msg = Some(e);
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(msg) = err_msg {
                    errw_flush(io, out);
                    let loc = loc_fn();
                    io.errf(format_args!("jq: error (at {}): {}\n", loc, msg));
                    last_err = true;
                    return (true, Some(rc));
                }
                last = Some(true);
                dump_obj(out, &rc, indent, 0, o.sort_keys);
                if !o.join {
                    out.push('\n');
                }
                last_err = false;
                if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                    if !io.write(1, out.as_bytes()) {
                        return (false, Some(rc));
                    }
                    out.clear();
                    if o.unbuffered {
                        crate::shell::flush_out();
                    }
                }
                return (true, Some(rc));
              }
            }
            // Non-object input (e.g. null, array, number): fall through to normal eval.
            let r = eval(&prog, &v, &env, &mut |r| {
                emit_val(&r, out)?;
                last = Some(r.truthy());
                if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                    if !io.write(1, out.as_bytes()) {
                        return Err(JE { msg: String::new(), pass: u32::MAX, val: None });
                    }
                    out.clear();
                    if o.unbuffered {
                        crate::shell::flush_out();
                    }
                }
                Ok(())
            });
            return match r {
                Ok(()) => {
                    last_err = false;
                    (true, None)
                }
                Err(e) if e.pass == u32::MAX => (false, None),
                Err(e) if e.pass == JQ_HALT_PASS => {
                    if !e.msg.is_empty() {
                        if !is_mem_out { errw_flush(io, out); }
                        io.write(2, e.msg.as_bytes());
                    }
                    let code = match e.val { Some(J::Num(n, _)) => n as i32, _ => 0 };
                    halt_code = Some(code);
                    (false, None)
                }
                Err(e) => {
                    if !is_mem_out { errw_flush(io, out); }
                    let loc = loc_fn();
                    io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                    last_err = true;
                    (true, None)
                }
            };
        }
        match &fast_prog {
            FastProg::Identity => {
                last = Some(v.truthy());
                match (&v, o.raw) {
                    (J::Str(s), true) => out.push_str(s),
                    _ => dump(out, &v, indent, 0, o.sort_keys),
                }
                if !o.join {
                    out.push('\n');
                }
                if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                    if !io.write(1, out.as_bytes()) {
                        return (false, unwrap_obj(v));
                    }
                    out.clear();
                    if o.unbuffered {
                        crate::shell::flush_out();
                    }
                }
                last_err = false;
                return (true, unwrap_obj(v));
            }
            FastProg::ToEntries if matches!(v, J::Obj(_) | J::Arr(_)) => {
                last = Some(true);
                match &v {
                    J::Obj(obj) => {
                        if obj.is_empty() {
                            out.push_str("[]");
                        } else {
                            out.push('[');
                            for (idx, (k, val)) in obj.iter().enumerate() {
                                if idx > 0 {
                                    out.push(',');
                                }
                                newline(out, indent, 1);
                                out.push('{');
                                newline(out, indent, 2);
                                out.push_str(if indent.is_some() { "\"key\": " } else { "\"key\":" });
                                put_str(out, k);
                                out.push(',');
                                newline(out, indent, 2);
                                out.push_str(if indent.is_some() { "\"value\": " } else { "\"value\":" });
                                dump(out, val, indent, 2, o.sort_keys);
                                newline(out, indent, 1);
                                out.push('}');
                            }
                            newline(out, indent, 0);
                            out.push(']');
                        }
                    }
                    J::Arr(arr) => {
                        if arr.is_empty() {
                            out.push_str("[]");
                        } else {
                            out.push('[');
                            for (idx, val) in arr.iter().enumerate() {
                                if idx > 0 {
                                    out.push(',');
                                }
                                newline(out, indent, 1);
                                out.push('{');
                                newline(out, indent, 2);
                                out.push_str(if indent.is_some() { "\"key\": " } else { "\"key\":" });
                                push_i64_fast(out, idx as i64);
                                out.push(',');
                                newline(out, indent, 2);
                                out.push_str(if indent.is_some() { "\"value\": " } else { "\"value\":" });
                                dump(out, val, indent, 2, o.sort_keys);
                                newline(out, indent, 1);
                                out.push('}');
                            }
                            newline(out, indent, 0);
                            out.push(']');
                        }
                    }
                    _ => unreachable!(),
                }
                if !o.join {
                    out.push('\n');
                }
                if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                    if !io.write(1, out.as_bytes()) {
                        return (false, unwrap_obj(v));
                    }
                    out.clear();
                    if o.unbuffered {
                        crate::shell::flush_out();
                    }
                }
                last_err = false;
                return (true, unwrap_obj(v));
            }
            FastProg::Field(ks, _opt) if matches!(v, J::Obj(_) | J::Null) => {
                let r = match &v {
                    J::Obj(obj) => obj.get(ks).unwrap_or(J_NULL),
                    J::Null => J_NULL,
                    _ => unreachable!(),
                };
                last = Some(r.truthy());
                match (r, o.raw) {
                    (J::Str(s), true) => out.push_str(s),
                    _ => dump(out, r, indent, 0, o.sort_keys),
                }
                if !o.join {
                    out.push('\n');
                }
                if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                    if !io.write(1, out.as_bytes()) {
                        return (false, unwrap_obj(v));
                    }
                    out.clear();
                    if o.unbuffered {
                        crate::shell::flush_out();
                    }
                }
                last_err = false;
                return (true, unwrap_obj(v));
            }
            FastProg::SelectField(pred, ks, _opt) if matches!(v, J::Obj(_) | J::Null) => {
                let pred_res = if mode == RunMode::PreFiltered {
                    Some(Ok(true))
                } else {
                    eval_pred_fast(pred, &v)
                };
                match pred_res {
                    Some(Ok(true)) => {
                        let r = match &v {
                            J::Obj(obj) => obj.get(ks).unwrap_or(J_NULL),
                            J::Null => J_NULL,
                            _ => unreachable!(),
                        };
                        last = Some(r.truthy());
                        match (r, o.raw) {
                            (J::Str(s), true) => out.push_str(s),
                            _ => dump(out, r, indent, 0, o.sort_keys),
                        }
                        if !o.join {
                            out.push('\n');
                        }
                        if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                            if !io.write(1, out.as_bytes()) {
                                return (false, unwrap_obj(v));
                            }
                            out.clear();
                            if o.unbuffered {
                                crate::shell::flush_out();
                            }
                        }
                        last_err = false;
                        return (true, unwrap_obj(v));
                    }
                    Some(Ok(false)) => {
                        last_err = false;
                        return (true, unwrap_obj(v));
                    }
                    Some(Err(e)) => {
                        errw_flush(io, out);
                        let loc = loc_fn();
                        io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                        last_err = true;
                        return (true, unwrap_obj(v));
                    }
                    None => {}
                }
            }
            FastProg::StrInterp(pred_opt, iparts) if matches!(v, J::Obj(_) | J::Null) => {
                let mut ok_pred = true;
                if mode != RunMode::PreFiltered {
                    if let Some(pred) = pred_opt {
                        match eval_pred_fast(pred, &v) {
                            Some(Ok(true)) => {}
                            Some(Ok(false)) => {
                                last_err = false;
                                return (true, unwrap_obj(v));
                            }
                            Some(Err(e)) => {
                                errw_flush(io, out);
                                let loc = loc_fn();
                                io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                                last_err = true;
                                return (true, unwrap_obj(v));
                            }
                            None => ok_pred = false,
                        }
                    }
                }
                if ok_pred {
                    last = Some(true);
                    if o.raw {
                        for p in iparts {
                            match p {
                                FastInterpPart::Lit(s) => out.push_str(s),
                                FastInterpPart::Field(fk) => {
                                    let val_ref = match &v {
                                        J::Obj(obj) => obj.get(fk).unwrap_or(J_NULL),
                                        J::Null => J_NULL,
                                        _ => unreachable!(),
                                    };
                                    match val_ref {
                                        J::Str(s) => out.push_str(s),
                                        other => dump(out, other, None, 0, false),
                                    }
                                }
                            }
                        }
                    } else {
                        let mut tmp = String::with_capacity(64);
                        for p in iparts {
                            match p {
                                FastInterpPart::Lit(s) => tmp.push_str(s),
                                FastInterpPart::Field(fk) => {
                                    let val_ref = match &v {
                                        J::Obj(obj) => obj.get(fk).unwrap_or(J_NULL),
                                        J::Null => J_NULL,
                                        _ => unreachable!(),
                                    };
                                    match val_ref {
                                        J::Str(s) => tmp.push_str(s),
                                        other => dump(&mut tmp, other, None, 0, false),
                                    }
                                }
                            }
                        }
                        put_str(out, &tmp);
                    }
                    if !o.join {
                        out.push('\n');
                    }
                    if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                        if !io.write(1, out.as_bytes()) {
                            return (false, unwrap_obj(v));
                        }
                        out.clear();
                        if o.unbuffered {
                            crate::shell::flush_out();
                        }
                    }
                    last_err = false;
                    return (true, unwrap_obj(v));
                }
            }
            FastProg::RowFmt(pred_opt, ref rfields, is_csv) if matches!(v, J::Obj(_) | J::Null) => {
                let is_csv = *is_csv;
                let mut ok_pred = true;
                if mode != RunMode::PreFiltered {
                    if let Some(pred) = pred_opt {
                        match eval_pred_fast(pred, &v) {
                            Some(Ok(true)) => {}
                            Some(Ok(false)) => {
                                last_err = false;
                                return (true, unwrap_obj(v));
                            }
                            Some(Err(e)) => {
                                errw_flush(io, out);
                                let loc = loc_fn();
                                io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                                last_err = true;
                                return (true, unwrap_obj(v));
                            }
                            None => ok_pred = false,
                        }
                    }
                }
                if ok_pred {
                    let all_scalar = rfields.iter().all(|&fk| {
                        let vr = match &v {
                            J::Obj(obj) => obj.get(fk).unwrap_or(J_NULL),
                            J::Null => J_NULL,
                            _ => unreachable!(),
                        };
                        !matches!(vr, J::Arr(_) | J::Obj(_))
                    });
                    if all_scalar {
                        last = Some(true);
                        let write_row = |dst: &mut String| {
                            let sep = if is_csv { ',' } else { '\t' };
                            for (idx, &fk) in rfields.iter().enumerate() {
                                if idx > 0 {
                                    dst.push(sep);
                                }
                                let vr = match &v {
                                    J::Obj(obj) => obj.get(fk).unwrap_or(J_NULL),
                                    J::Null => J_NULL,
                                    _ => unreachable!(),
                                };
                                match vr {
                                    J::Null => {}
                                    J::Bool(_) | J::Num(..) => dump(dst, vr, None, 0, false),
                                    J::Str(st) if is_csv => {
                                        dst.push('"');
                                        if memchr::memchr(b'"', st.as_bytes()).is_none() {
                                            dst.push_str(st);
                                        } else {
                                            for ch in st.chars() {
                                                if ch == '"' { dst.push_str("\"\""); } else { dst.push(ch); }
                                            }
                                        }
                                        dst.push('"');
                                    }
                                    J::Str(st) => {
                                        if !st.as_bytes().iter().any(|&b| matches!(b, b'\\' | b'\t' | b'\r' | b'\n')) {
                                            dst.push_str(st);
                                        } else {
                                            for ch in st.chars() {
                                                match ch {
                                                    '\\' => dst.push_str("\\\\"),
                                                    '\t' => dst.push_str("\\t"),
                                                    '\r' => dst.push_str("\\r"),
                                                    '\n' => dst.push_str("\\n"),
                                                    _ => dst.push(ch),
                                                }
                                            }
                                        }
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        };
                        if o.raw {
                            write_row(out);
                        } else {
                            let mut tmp = String::with_capacity(64);
                            write_row(&mut tmp);
                            put_str(out, &tmp);
                        }
                        if !o.join {
                            out.push('\n');
                        }
                        if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                            if !io.write(1, out.as_bytes()) {
                                return (false, unwrap_obj(v));
                            }
                            out.clear();
                            if o.unbuffered {
                                crate::shell::flush_out();
                            }
                        }
                        last_err = false;
                        return (true, unwrap_obj(v));
                    }
                }
            }
            FastProg::ObjProj(pred_opt, fields)
                if matches!(v, J::Obj(_) | J::Null)
                    && fields.iter().all(|(_, vf)| {
                        matches!(vf, FastObjVal::Identity | FastObjVal::Lit(_) | FastObjVal::Field(_))
                    }) =>
            {
                let mut ok_pred = true;
                if mode != RunMode::PreFiltered {
                    if let Some(pred) = pred_opt {
                        match eval_pred_fast(pred, &v) {
                            Some(Ok(true)) => {}
                            Some(Ok(false)) => {
                                last_err = false;
                                return (true, unwrap_obj(v));
                            }
                            Some(Err(e)) => {
                                errw_flush(io, out);
                                let loc = loc_fn();
                                io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                                last_err = true;
                                return (true, unwrap_obj(v));
                            }
                            None => ok_pred = false,
                        }
                    }
                }
                if ok_pred {
                    last = Some(true);
                    if fields.is_empty() {
                        out.push_str("{}");
                    } else {
                        out.push('{');
                        for (idx, (k, vf)) in fields.iter().enumerate() {
                            if idx > 0 {
                                out.push(',');
                            }
                            newline(out, indent, 1);
                            put_str(out, k);
                            out.push(':');
                            if indent.is_some() {
                                out.push(' ');
                            }
                            let val_ref: &J = match vf {
                                FastObjVal::Identity => &v,
                                FastObjVal::Lit(j) => j,
                                FastObjVal::Field(fk) => match &v {
                                    J::Obj(obj) => obj.get(fk).unwrap_or(J_NULL),
                                    J::Null => J_NULL,
                                    _ => unreachable!(),
                                },
                                _ => unreachable!(),
                            };
                            dump(out, val_ref, indent, 1, false);
                        }
                        newline(out, indent, 0);
                        out.push('}');
                    }
                    if !o.join {
                        out.push('\n');
                    }
                    if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                        if !io.write(1, out.as_bytes()) {
                            return (false, unwrap_obj(v));
                        }
                        out.clear();
                        if o.unbuffered {
                            crate::shell::flush_out();
                        }
                    }
                    last_err = false;
                    return (true, unwrap_obj(v));
                }
            }
            _ => {}
        }
        let r = eval(&prog, &v, &env, &mut |r| {
            emit_val(&r, out)?;
            last = Some(r.truthy());
            if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                if !io.write(1, out.as_bytes()) {
                    return Err(JE { msg: String::new(), pass: u32::MAX, val: None });
                }
                out.clear();
                if o.unbuffered {
                    crate::shell::flush_out();
                }
            }
            Ok(())
        });
        match r {
            Ok(()) => {
                last_err = false;
                (true, unwrap_obj(v))
            }
            Err(e) if e.pass == u32::MAX => (false, unwrap_obj(v)),
            Err(e) if e.pass == JQ_HALT_PASS => {
                if !e.msg.is_empty() {
                    if !is_mem_out { errw_flush(io, out); }
                    io.write(2, e.msg.as_bytes());
                }
                let code = match e.val { Some(J::Num(n, _)) => n as i32, _ => 0 };
                halt_code = Some(code);
                (false, unwrap_obj(v))
            }
            Err(e) => {
                if !is_mem_out { errw_flush(io, out); }
                let loc = loc_fn();
                io.errf(format_args!("jq: error (at {}): {}\n", loc, e.msg));
                last_err = true;
                (true, unwrap_obj(v))
            }
        }
    };
    let mut parse_failed = false;
    if jq_uses_input(&prog) && !o.slurp {
        let mut q = std::collections::VecDeque::new();
        let in_files: Vec<String> = if files.is_empty() { vec!["-".into()] } else { files.clone() };
        for f in &in_files {
            let owned_data: Vec<u8>;
            let data: &[u8] = if is_dev_stdin(f) {
                if let Some(mi) = mem_in {
                    mi
                } else {
                    let mut d = vec![];
                    if let Some(mut h) = io.fds[0].as_deref() {
                        let _ = h.read_to_end(&mut d);
                    }
                    owned_data = d;
                    &owned_data
                }
            } else {
                let p = crate::path::resolve(&cwd, f);
                match std::fs::read(&p) {
                    Ok(d) => {
                        owned_data = d;
                        &owned_data
                    }
                    Err(e) => {
                        if !is_mem_out { errw_flush(io, &mut out); }
                        io.errf(format_args!("jq: error: Could not open file {}: {}\n", f, crate::shell::io_err_text(&e)));
                        open_err = true;
                        continue;
                    }
                }
            };
            if o.raw_input {
                for line in String::from_utf8_lossy(data).split('\n') {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    q.push_back(J::Str(line.into()));
                }
            } else {
                let mut p = Parser::new(data);
                if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                    p.i = 3;
                }
                loop {
                    p.ws();
                    if p.i >= p.s.len() {
                        break;
                    }
                    match p.value(0) {
                        Ok(v) => q.push_back(v),
                        Err(e) => {
                            errw_flush(io, &mut out);
                            let line = p.line();
                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                            parse_failed = true;
                            break;
                        }
                    }
                }
            }
            if parse_failed {
                break;
            }
        }
        if !parse_failed {
            let first_val = if o.null_input { Some(J::Null) } else { q.pop_front() };
            let mut env_inp = env.child();
            env_inp.inputs = Some(Rc::new(std::cell::RefCell::new(q)));
            if let Some(fv) = first_val {
                let r = eval(&prog, &fv, &env_inp, &mut |r| {
                    emit_val(&r, &mut out)?;
                    last = Some(r.truthy());
                    if !is_mem_out && (o.unbuffered || out.len() > 64 * 1024) {
                        if !io.write(1, out.as_bytes()) {
                            return Err(JE { msg: String::new(), pass: u32::MAX, val: None });
                        }
                        out.clear();
                        if o.unbuffered {
                            crate::shell::flush_out();
                        }
                    }
                    Ok(())
                });
                match r {
                    Ok(()) => last_err = false,
                    Err(e) if e.pass == u32::MAX => broken = true,
                    Err(e) if e.pass == JQ_HALT_PASS => {
                        if !e.msg.is_empty() {
                            if !is_mem_out { errw_flush(io, &mut out); }
                            io.write(2, e.msg.as_bytes());
                        }
                        halt_code = Some(match e.val { Some(J::Num(n, _)) => n as i32, _ => 0 });
                    }
                    Err(e) => {
                        if !is_mem_out { errw_flush(io, &mut out); }
                        io.errf(format_args!("jq: error (at <stdin>): {}\n", e.msg));
                        last_err = true;
                    }
                }
            }
        }
    } else if o.null_input {
        broken = !run_one(J::Null, &|| "<unknown>".to_string(), &mut out, RunMode::Normal).0;
    } else {
        let stdin_only = files.is_empty();
        if stdin_only {
            files.push("-".into());
        }
        let mut all = vec![];
        // Streaming accumulators for `SlurpFast` (zero per-record `JObj` / `Vec<J>` allocation).
        let mut sf_add_num_sum = 0.0f64;
        let mut sf_add_has_num = false;
        let mut sf_add_gen: Option<J> = None;
        let mut sf_gb_str: rustc_hash::FxHashMap<Rc<str>, usize> = rustc_hash::FxHashMap::default();
        let mut sf_gb_other: Vec<(J, usize)> = Vec::new();
        struct GroupAggSlot {
            count: usize,
            num_acc: [f64; MAX_GROUP_AGGS],
            has_num: [bool; MAX_GROUP_AGGS],
            gen: [Option<J>; MAX_GROUP_AGGS],
        }
        impl GroupAggSlot {
            fn new() -> Self {
                Self {
                    count: 0,
                    num_acc: [0.0; MAX_GROUP_AGGS],
                    has_num: [false; MAX_GROUP_AGGS],
                    gen: [const { None }; MAX_GROUP_AGGS],
                }
            }
            fn add_val_at(&mut self, si: usize, op: GroupAggOp<'_>, val_opt: Option<&J>, err_out: &mut Option<String>) {
                match op {
                    GroupAggOp::MapAdd(_) => match val_opt {
                        None | Some(J::Null) => {}
                        Some(J::Num(n, _)) if self.gen[si].is_none() => {
                            self.num_acc[si] += *n;
                            self.has_num[si] = true;
                        }
                        Some(other) => {
                            let cur = match self.gen[si].take() {
                                Some(g) => g,
                                None if self.has_num[si] => J::num(self.num_acc[si]),
                                None => J::Null,
                            };
                            match arith("+", &cur, other) {
                                Ok(nv) => self.gen[si] = Some(nv),
                                Err(e) => *err_out = Some(e),
                            }
                        }
                    },
                    GroupAggOp::MapMax(_) | GroupAggOp::MapMin(_) => {
                        let is_max = matches!(op, GroupAggOp::MapMax(_));
                        if self.gen[si].is_none() {
                            if let Some(J::Num(n, None)) = val_opt {
                                if !n.is_nan() {
                                    if !self.has_num[si] {
                                        self.num_acc[si] = *n;
                                        self.has_num[si] = true;
                                    } else if (is_max && *n >= self.num_acc[si])
                                        || (!is_max && *n < self.num_acc[si])
                                    {
                                        self.num_acc[si] = *n;
                                    }
                                    return;
                                }
                            }
                            if self.has_num[si] {
                                self.gen[si] = Some(J::num(self.num_acc[si]));
                            }
                        }
                        let val = val_opt.unwrap_or(&J::Null);
                        match &mut self.gen[si] {
                            None => self.gen[si] = Some(val.clone()),
                            Some(best) => {
                                let ord = cmp(val, best);
                                if (is_max && !ord.is_lt()) || (!is_max && ord.is_lt()) {
                                    *best = val.clone();
                                }
                            }
                        }
                    }
                }
            }
            fn add_vals(&mut self, obj: &JObj, aggs: &[GroupAggOp<'_>], err_out: &mut Option<String>) {
                self.count += 1;
                for (si, &op) in aggs.iter().enumerate() {
                    if err_out.is_some() {
                        break;
                    }
                    self.add_val_at(si, op, obj.get(op.field()), err_out);
                }
            }
            fn add_null_rec(&mut self, aggs: &[GroupAggOp<'_>], err_out: &mut Option<String>) {
                self.count += 1;
                for (si, &op) in aggs.iter().enumerate() {
                    if err_out.is_some() {
                        break;
                    }
                    self.add_val_at(si, op, None, err_out);
                }
            }
            fn into_vals(self, nfields: usize) -> (usize, Vec<J>) {
                let mut vs = Vec::with_capacity(nfields);
                for si in 0..nfields {
                    let v = match self.gen[si].as_ref() {
                        Some(g) => g.clone(),
                        None if self.has_num[si] => J::num(self.num_acc[si]),
                        None => J::Null,
                    };
                    vs.push(v);
                }
                (self.count, vs)
            }
        }
        let mut sf_gba_str: rustc_hash::FxHashMap<Rc<str>, GroupAggSlot> = rustc_hash::FxHashMap::default();
        let mut sf_gba_other: Vec<(J, GroupAggSlot)> = Vec::new();
        let mut sf_ub_num: rustc_hash::FxHashMap<u64, usize> = rustc_hash::FxHashMap::default();
        let mut sf_ub_num_degraded = false;
        let mut sf_ub_null: Option<usize> = None;
        let mut sf_ub_false: Option<usize> = None;
        let mut sf_ub_true: Option<usize> = None;
        let mut sf_ub_arena: Vec<u8> = Vec::new();
        let mut sf_ub_spans: Vec<(usize, usize)> = Vec::new();
        let mut sf_topk: Vec<(J, usize, Vec<u8>)> = Vec::new();
        let mut sf_topk_worst: usize = 0;
        let mut sf_topk_seq: usize = 0;
        let mut sf_sel_count: usize = 0;
        let mut sf_add_count: usize = 0;
        let mut sf_idx_raw: Option<Vec<u8>> = None;
        let mut sf_mm_best: Option<(J, Vec<u8>)> = None;
        let mut sf_mm_val: Option<J> = None;
        let mut sf_scratch = String::new();
        let mut sf_runtime_err: Option<String> = None;
        'files: for f in &files {
            let owned_data: Vec<u8>;
            let (name, data): (&str, &[u8]) = if is_dev_stdin(f) {
                let disp = if f == "-" { "<stdin>" } else { f.as_str() };
                if let Some(mi) = mem_in {
                    (disp, mi)
                } else {
                    let mut d = vec![];
                    if let Some(mut h) = io.fds[0].as_deref() {
                        let _ = h.read_to_end(&mut d);
                    }
                    owned_data = d;
                    (disp, &owned_data)
                }
            } else {
                let p = crate::path::resolve(&cwd, f);
                match std::fs::read(&p) {
                    Ok(d) => {
                        owned_data = d;
                        (f.as_str(), &owned_data)
                    }
                    Err(e) => {
                        if !is_mem_out { errw_flush(io, &mut out); }
                        io.errf(format_args!("jq: error: Could not open file {}: {}\n", f, crate::shell::io_err_text(&e)));
                        open_err = true;
                        continue;
                    }
                }
            };
            let loc_fn = || format!("{}:{}", name, memchr::memchr_iter(b'\n', data).count());
            if o.raw_input {
                let text = String::from_utf8_lossy(data);
                if o.slurp {
                    all.push(J::Str(text.as_ref().into()));
                } else if let Some(ref plan) = raw_split_plan {
                    let s = text.as_ref();
                    let bytes = s.as_bytes();
                    let sep_b = plan.sep.as_bytes();
                    let single_sep = if sep_b.len() == 1 && sep_b[0] < 0x80 { Some(sep_b[0]) } else { None };
                    let sep_finder = if single_sep.is_none() {
                        Some(memchr::memmem::Finder::new(sep_b))
                    } else {
                        None
                    };
                    let mut spans_arr = [(0usize, 0usize); 16];
                    let mut spans_vec: Vec<(usize, usize)> = Vec::new();
                    let mut pos = 0usize;
                    while pos < bytes.len() {
                        let end = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |r| pos + r);
                        let line_end = if end > pos && bytes[end - 1] == b'\r' { end - 1 } else { end };
                        let lb = &bytes[pos..line_end];
                        let n_parts: usize;
                        if plan.needs_all {
                            spans_vec.clear();
                            if !lb.is_empty() {
                                let mut sp = 0usize;
                                if let Some(sb) = single_sep {
                                    loop {
                                        match memchr::memchr(sb, &lb[sp..]) {
                                            Some(rel) => {
                                                spans_vec.push((pos + sp, pos + sp + rel));
                                                sp += rel + 1;
                                            }
                                            None => {
                                                spans_vec.push((pos + sp, line_end));
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    let fnd = sep_finder.as_ref().unwrap();
                                    loop {
                                        match fnd.find(&lb[sp..]) {
                                            Some(rel) => {
                                                spans_vec.push((pos + sp, pos + sp + rel));
                                                sp += rel + sep_b.len();
                                            }
                                            None => {
                                                spans_vec.push((pos + sp, line_end));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            n_parts = spans_vec.len();
                        } else {
                            let lim = plan.max_pos + 1;
                            let mut c = 0usize;
                            if !lb.is_empty() {
                                let mut sp = 0usize;
                                if let Some(sb) = single_sep {
                                    while c < lim {
                                        match memchr::memchr(sb, &lb[sp..]) {
                                            Some(rel) => {
                                                spans_arr[c] = (pos + sp, pos + sp + rel);
                                                c += 1;
                                                sp += rel + 1;
                                            }
                                            None => {
                                                spans_arr[c] = (pos + sp, line_end);
                                                c += 1;
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    let fnd = sep_finder.as_ref().unwrap();
                                    while c < lim {
                                        match fnd.find(&lb[sp..]) {
                                            Some(rel) => {
                                                spans_arr[c] = (pos + sp, pos + sp + rel);
                                                c += 1;
                                                sp += rel + sep_b.len();
                                            }
                                            None => {
                                                spans_arr[c] = (pos + sp, line_end);
                                                c += 1;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            n_parts = c;
                        }
                        let spans: &[(usize, usize)] = if plan.needs_all { &spans_vec } else { &spans_arr[..n_parts] };
                        if let Some((pidx, lit, negate)) = plan.pred {
                            let resolved = if pidx < 0 { (n_parts as i64) + pidx } else { pidx };
                            let eq = if resolved < 0 || (resolved as usize) >= n_parts {
                                false
                            } else {
                                let (a, b) = spans[resolved as usize];
                                &bytes[a..b] == lit.as_bytes()
                            };
                            if !(eq ^ negate) {
                                let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                pos = if end < bytes.len() { end + 1 } else { bytes.len() };
                                continue;
                            }
                        }
                        let out_mark = out.len();
                        let mut fallback = false;
                        match &plan.body {
                            RawSplitBody::Obj(fields) => {
                                for (kprefix, rval) in fields {
                                    out.push_str(kprefix);
                                    match rval {
                                        RawSplitVal::Lit(j) => dump(&mut out, j, None, 0, false),
                                        RawSplitVal::Field(idx) => {
                                            let resolved = if *idx < 0 {
                                                (n_parts as i64) + *idx
                                            } else {
                                                *idx
                                            };
                                            if resolved < 0 || (resolved as usize) >= n_parts {
                                                out.push_str("null");
                                            } else {
                                                let (a, b) = spans[resolved as usize];
                                                let part = &s[a..b];
                                                if !part.as_bytes().iter().any(|&c| c == b'"' || c == b'\\' || c == 0x7f || c < 0x20) {
                                                    out.push('"');
                                                    out.push_str(part);
                                                    out.push('"');
                                                } else {
                                                    put_str(&mut out, part);
                                                }
                                            }
                                        }
                                        RawSplitVal::FieldToNum(idx) => {
                                            let resolved = if *idx < 0 {
                                                (n_parts as i64) + *idx
                                            } else {
                                                *idx
                                            };
                                            if resolved < 0 || (resolved as usize) >= n_parts {
                                                fallback = true;
                                                break;
                                            }
                                            let (a, b) = spans[resolved as usize];
                                            if is_fast_tonumber_canonical(&bytes[a..b]) {
                                                out.push_str(&s[a..b]);
                                            } else {
                                                fallback = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                                if !fallback {
                                    out.push('}');
                                }
                            }
                            RawSplitBody::RowFmt { cols, is_csv } => {
                                let is_csv = *is_csv;
                                let col_sep = if is_csv { ',' } else { '\t' };
                                for (ci, rval) in cols.iter().enumerate() {
                                    if ci > 0 {
                                        out.push(col_sep);
                                    }
                                    match rval {
                                        RawSplitVal::Lit(j) => match j {
                                            J::Null => {}
                                            J::Bool(_) | J::Num(..) => dump(&mut out, j, None, 0, false),
                                            J::Str(st) if is_csv => {
                                                out.push('"');
                                                if memchr::memchr(b'"', st.as_bytes()).is_none() {
                                                    out.push_str(st);
                                                } else {
                                                    for ch in st.chars() {
                                                        if ch == '"' { out.push_str("\"\""); } else { out.push(ch); }
                                                    }
                                                }
                                                out.push('"');
                                            }
                                            J::Str(st) => {
                                                if !st.as_bytes().iter().any(|&c| matches!(c, b'\\' | b'\t' | b'\r' | b'\n')) {
                                                    out.push_str(st);
                                                } else {
                                                    for ch in st.chars() {
                                                        match ch {
                                                            '\\' => out.push_str("\\\\"),
                                                            '\t' => out.push_str("\\t"),
                                                            '\r' => out.push_str("\\r"),
                                                            '\n' => out.push_str("\\n"),
                                                            _ => out.push(ch),
                                                        }
                                                    }
                                                }
                                            }
                                            J::Arr(_) | J::Obj(_) => unreachable!(),
                                        },
                                        RawSplitVal::Field(idx) => {
                                            let resolved = if *idx < 0 {
                                                (n_parts as i64) + *idx
                                            } else {
                                                *idx
                                            };
                                            if resolved >= 0 && (resolved as usize) < n_parts {
                                                let (a, b) = spans[resolved as usize];
                                                let part = &s[a..b];
                                                if is_csv {
                                                    out.push('"');
                                                    if memchr::memchr(b'"', part.as_bytes()).is_none() {
                                                        out.push_str(part);
                                                    } else {
                                                        for ch in part.chars() {
                                                            if ch == '"' { out.push_str("\"\""); } else { out.push(ch); }
                                                        }
                                                    }
                                                    out.push('"');
                                                } else if !part.as_bytes().iter().any(|&c| matches!(c, b'\\' | b'\t' | b'\r' | b'\n')) {
                                                    out.push_str(part);
                                                } else {
                                                    for ch in part.chars() {
                                                        match ch {
                                                            '\\' => out.push_str("\\\\"),
                                                            '\t' => out.push_str("\\t"),
                                                            '\r' => out.push_str("\\r"),
                                                            '\n' => out.push_str("\\n"),
                                                            _ => out.push(ch),
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        RawSplitVal::FieldToNum(idx) => {
                                            let resolved = if *idx < 0 {
                                                (n_parts as i64) + *idx
                                            } else {
                                                *idx
                                            };
                                            if resolved < 0 || (resolved as usize) >= n_parts {
                                                fallback = true;
                                                break;
                                            }
                                            let (a, b) = spans[resolved as usize];
                                            if is_fast_tonumber_canonical(&bytes[a..b]) {
                                                out.push_str(&s[a..b]);
                                            } else {
                                                fallback = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if fallback {
                            out.truncate(out_mark);
                            let v = J::Str(s[pos..line_end].into());
                            if !run_one(v, &loc_fn, &mut out, RunMode::Normal).0 {
                                broken = true;
                                break 'files;
                            }
                        } else if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                            broken = true;
                            break 'files;
                        }
                        pos = if end < bytes.len() { end + 1 } else { bytes.len() };
                    }
                } else {
                    let s = text.as_ref();
                    let mut pos = 0usize;
                    let bytes = s.as_bytes();
                    while pos < bytes.len() {
                        let end = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |r| pos + r);
                        let line_end = if end > pos && bytes[end - 1] == b'\r' { end - 1 } else { end };
                        let v = J::Str(s[pos..line_end].into());
                        if !run_one(v, &loc_fn, &mut out, RunMode::Normal).0 {
                            broken = true;
                            break 'files;
                        }
                        pos = if end < bytes.len() { end + 1 } else { bytes.len() };
                    }
                }
                continue;
            }
            let mut p = Parser::new(data);
            // a UTF-8 byte order mark is skipped
            if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
                p.i = 3;
            }
            let mut file_last_span: Option<(usize, usize)> = None;
            loop {
                p.ws();
                if p.i >= p.s.len() {
                    if let Some((ls, le)) = file_last_span {
                        sf_idx_raw = Some(data[ls..le].to_vec());
                    }
                    break;
                }
                match &slurp_fast {
                    SlurpFast::Count => {
                        if let Err(e) = p.skip_value(0) {
                            errw_flush(io, &mut out);
                            let line = p.line();
                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                            parse_failed = true;
                            break 'files;
                        }
                        sf_sel_count += 1;
                        continue;
                    }
                    SlurpFast::Index(target_idx) => {
                        let rec_start = p.i;
                        if let Err(e) = p.skip_value(0) {
                            errw_flush(io, &mut out);
                            let line = p.line();
                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                            parse_failed = true;
                            break 'files;
                        }
                        let rec_end = p.i;
                        if *target_idx == -1 {
                            file_last_span = Some((rec_start, rec_end));
                        } else if sf_add_count == (*target_idx as usize) {
                            sf_idx_raw = Some(data[rec_start..rec_end].to_vec());
                        }
                        sf_add_count += 1;
                        continue;
                    }
                    SlurpFast::MapFieldAdd { key: ks, opt, pred }
                    | SlurpFast::MapFieldAvg { key: ks, opt, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let val_res: Result<Option<J>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(J::Str(Rc::<str>::from(sf_scratch.as_str())))),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(kv)),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(kv)
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field(ks).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => J::Null,
                                _ if opt => J::Null,
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    J::Null
                                }
                            }))
                        };
                        match val_res {
                            Ok(None) => continue,
                            Ok(Some(v)) => {
                                sf_add_count += 1;
                                if sf_runtime_err.is_none() {
                                    match v {
                                        J::Null => {}
                                        J::Num(n, _) if sf_add_gen.is_none() => {
                                            sf_add_num_sum += n;
                                            sf_add_has_num = true;
                                        }
                                        other => {
                                            let cur = match sf_add_gen.take() {
                                                Some(g) => g,
                                                None if sf_add_has_num => J::num(sf_add_num_sum),
                                                None => J::Null,
                                            };
                                            match arith("+", &cur, &other) {
                                                Ok(nv) => sf_add_gen = Some(nv),
                                                Err(e) => sf_runtime_err = Some(e),
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::SelectEqFieldAdd(ks, opt, eq_pred, wanted) => {
                        let ks = *ks;
                        let opt = *opt;
                        let val_res = if p.s.get(p.i) == Some(&b'{') {
                            match p.extract_top_fields_eq(wanted, eq_pred) {
                                Ok(ExtractEqRes::Matched(rc)) => {
                                    let fv = rc.get(ks).cloned().unwrap_or(J::Null);
                                    p.recycle_obj(rc);
                                    Ok(Some(fv))
                                }
                                Ok(ExtractEqRes::Fallback(rc)) => {
                                    let res = if eq_pred.matches_obj(&rc) {
                                        Some(rc.get(ks).cloned().unwrap_or(J::Null))
                                    } else {
                                        None
                                    };
                                    p.recycle_obj(rc);
                                    Ok(res)
                                }
                                Ok(ExtractEqRes::Skipped) => Ok(None),
                                Err(e) => Err(e),
                            }
                        } else {
                            p.value(0).map(|v| match v {
                                J::Null => {
                                    if eq_pred.missing_ok() { Some(J::Null) } else { None }
                                }
                                other => {
                                    if sf_runtime_err.is_none() && !opt {
                                        let pk = eq_pred.atoms.first().and_then(|a| std::str::from_utf8(a.key).ok()).unwrap_or("");
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            pk
                                        ));
                                    }
                                    None
                                }
                            })
                        };
                        match val_res {
                            Ok(None) => continue,
                            Ok(Some(v)) => {
                                if sf_runtime_err.is_none() {
                                    match v {
                                        J::Null => {}
                                        J::Num(n, _) if sf_add_gen.is_none() => {
                                            sf_add_num_sum += n;
                                            sf_add_has_num = true;
                                        }
                                        other => {
                                            let cur = match sf_add_gen.take() {
                                                Some(g) => g,
                                                None if sf_add_has_num => J::num(sf_add_num_sum),
                                                None => J::Null,
                                            };
                                            match arith("+", &cur, &other) {
                                                Ok(nv) => sf_add_gen = Some(nv),
                                                Err(e) => sf_runtime_err = Some(e),
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::GroupByAgg { key: ks, aggs, wanted, pred, .. } if !aggs.is_empty() => {
                        let ks = *ks;
                        let rec_start = p.i;
                        if let Some((raw_pred, pred_f)) = pred {
                            let matched_opt = if p.s.get(p.i) == Some(&b'{') {
                                match p.eval_raw_pred_only(raw_pred) {
                                    Ok(m) => m,
                                    Err(e) => {
                                        errw_flush(io, &mut out);
                                        let line = p.line();
                                        let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                        errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                        parse_failed = true;
                                        break 'files;
                                    }
                                }
                            } else {
                                None
                            };
                            match matched_opt {
                                Some(false) => continue,
                                Some(true) => {
                                    p.i = rec_start;
                                }
                                None => {
                                    match p.value(0) {
                                        Ok(v) => {
                                            let mut keep = false;
                                            if sf_runtime_err.is_none() {
                                                if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                                    if cond.truthy() { keep = true; }
                                                    Ok(())
                                                }) {
                                                    sf_runtime_err = Some(e.msg);
                                                }
                                            }
                                            if !keep || sf_runtime_err.is_some() {
                                                continue;
                                            }
                                            match v {
                                                J::Obj(rc) => {
                                                    let kv = rc.get(ks).cloned().unwrap_or(J::Null);
                                                    if let J::Str(s) = kv {
                                                        if let Some(slot) = sf_gba_str.get_mut(s.as_ref()) {
                                                            slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                                        } else {
                                                            let mut slot = GroupAggSlot::new();
                                                            slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                                            sf_gba_str.insert(s, slot);
                                                        }
                                                    } else if let Some((_, slot)) = sf_gba_other.iter_mut().find(|(k, _)| cmp(k, &kv) == std::cmp::Ordering::Equal) {
                                                        slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                                    } else {
                                                        let mut slot = GroupAggSlot::new();
                                                        slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                                        sf_gba_other.push((kv, slot));
                                                    }
                                                }
                                                J::Null => {
                                                    if let Some((_, slot)) = sf_gba_other.iter_mut().find(|(k, _)| matches!(k, J::Null)) {
                                                        slot.add_null_rec(aggs, &mut sf_runtime_err);
                                                    } else {
                                                        let mut slot = GroupAggSlot::new();
                                                        slot.add_null_rec(aggs, &mut sf_runtime_err);
                                                        sf_gba_other.push((J::Null, slot));
                                                    }
                                                }
                                                other => {
                                                    sf_runtime_err = Some(format!(
                                                        "Cannot index {} with string \"{}\"",
                                                        other.kind(),
                                                        ks
                                                    ));
                                                }
                                            }
                                            continue;
                                        }
                                        Err(e) => {
                                            errw_flush(io, &mut out);
                                            let line = p.line();
                                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            }
                        }
                        let rec_res = if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_fields(wanted).map(Ok)
                        } else {
                            p.value(0).map(Err)
                        };
                        match rec_res {
                            Ok(Ok(rc)) => {
                                if sf_runtime_err.is_none() {
                                    let kv = rc.get(ks).cloned().unwrap_or(J::Null);
                                    if let J::Str(s) = kv {
                                        if let Some(slot) = sf_gba_str.get_mut(s.as_ref()) {
                                            slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                        } else {
                                            let mut slot = GroupAggSlot::new();
                                            slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                            sf_gba_str.insert(s, slot);
                                        }
                                    } else if let Some((_, slot)) = sf_gba_other.iter_mut().find(|(k, _)| cmp(k, &kv) == std::cmp::Ordering::Equal) {
                                        slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                    } else {
                                        let mut slot = GroupAggSlot::new();
                                        slot.add_vals(&rc, aggs, &mut sf_runtime_err);
                                        sf_gba_other.push((kv, slot));
                                    }
                                }
                                p.recycle_obj(rc);
                                continue;
                            }
                            Ok(Err(other)) => {
                                if sf_runtime_err.is_none() {
                                    if matches!(other, J::Null) {
                                        if let Some((_, slot)) = sf_gba_other.iter_mut().find(|(k, _)| matches!(k, J::Null)) {
                                            slot.add_null_rec(aggs, &mut sf_runtime_err);
                                        } else {
                                            let mut slot = GroupAggSlot::new();
                                            slot.add_null_rec(aggs, &mut sf_runtime_err);
                                            sf_gba_other.push((J::Null, slot));
                                        }
                                    } else {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::GroupByAgg { key: ks, pred, .. } => {
                        let ks = *ks;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(None)) => {
                                if sf_runtime_err.is_none() {
                                    if let Some(c) = sf_gb_str.get_mut(sf_scratch.as_str()) {
                                        *c += 1;
                                    } else {
                                        sf_gb_str.insert(Rc::<str>::from(sf_scratch.as_str()), 1);
                                    }
                                }
                                continue;
                            }
                            Ok(Some(Some(kv))) => {
                                if sf_runtime_err.is_none() {
                                    if let J::Str(s) = kv {
                                        if let Some(c) = sf_gb_str.get_mut(s.as_ref()) {
                                            *c += 1;
                                        } else {
                                            sf_gb_str.insert(s, 1);
                                        }
                                    } else if let Some((_, c)) = sf_gb_other.iter_mut().find(|(k, _)| cmp(k, &kv) == std::cmp::Ordering::Equal) {
                                        *c += 1;
                                    } else {
                                        sf_gb_other.push((kv, 1));
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::MapFieldUnique { key: ks, opt, pred }
                    | SlurpFast::MapFieldUniqueLen { key: ks, opt, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                _ if opt => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(None)) => {
                                if sf_runtime_err.is_none() {
                                    if !sf_gb_str.contains_key(sf_scratch.as_str()) {
                                        sf_gb_str.insert(Rc::<str>::from(sf_scratch.as_str()), 1);
                                    }
                                }
                                continue;
                            }
                            Ok(Some(Some(kv))) => {
                                if sf_runtime_err.is_none() {
                                    match kv {
                                        J::Str(s) => {
                                            if !sf_gb_str.contains_key(s.as_ref()) {
                                                sf_gb_str.insert(s, 1);
                                            }
                                        }
                                        J::Num(f, None) if f.is_finite() && !sf_ub_num_degraded => {
                                            let bits = (if f == 0.0 { 0.0 } else { f }).to_bits();
                                            sf_ub_num.entry(bits).or_insert(1);
                                        }
                                        other => {
                                            if matches!(other, J::Num(..)) && !sf_ub_num_degraded {
                                                for (bits, c) in sf_ub_num.drain() {
                                                    sf_gb_other.push((J::num(f64::from_bits(bits)), c));
                                                }
                                                sf_ub_num_degraded = true;
                                            }
                                            if !sf_gb_other.iter().any(|(k, _)| cmp(k, &other) == std::cmp::Ordering::Equal) {
                                                sf_gb_other.push((other, 1));
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::UniqueByField { key: ks, opt, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let rec_start = p.i;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                _ if opt => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        let rec_end = p.i;
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(k_opt)) => {
                                if sf_runtime_err.is_none() {
                                    let push_rec = |arena: &mut Vec<u8>, spans: &mut Vec<(usize, usize)>| -> usize {
                                        let ridx = spans.len();
                                        let a0 = arena.len();
                                        arena.extend_from_slice(&data[rec_start..rec_end]);
                                        spans.push((a0, arena.len()));
                                        ridx
                                    };
                                    match k_opt {
                                        None => {
                                            if !sf_gb_str.contains_key(sf_scratch.as_str()) {
                                                let ridx = push_rec(&mut sf_ub_arena, &mut sf_ub_spans);
                                                sf_gb_str.insert(Rc::<str>::from(sf_scratch.as_str()), ridx);
                                            }
                                        }
                                        Some(J::Str(s)) => {
                                            if !sf_gb_str.contains_key(s.as_ref()) {
                                                let ridx = push_rec(&mut sf_ub_arena, &mut sf_ub_spans);
                                                sf_gb_str.insert(s, ridx);
                                            }
                                        }
                                        Some(J::Null) => {
                                            if sf_ub_null.is_none() {
                                                sf_ub_null = Some(push_rec(&mut sf_ub_arena, &mut sf_ub_spans));
                                            }
                                        }
                                        Some(J::Bool(false)) => {
                                            if sf_ub_false.is_none() {
                                                sf_ub_false = Some(push_rec(&mut sf_ub_arena, &mut sf_ub_spans));
                                            }
                                        }
                                        Some(J::Bool(true)) => {
                                            if sf_ub_true.is_none() {
                                                sf_ub_true = Some(push_rec(&mut sf_ub_arena, &mut sf_ub_spans));
                                            }
                                        }
                                        Some(J::Num(f, None)) if f.is_finite() && !sf_ub_num_degraded => {
                                            let bits = (if f == 0.0 { 0.0 } else { f }).to_bits();
                                            if !sf_ub_num.contains_key(&bits) {
                                                let ridx = push_rec(&mut sf_ub_arena, &mut sf_ub_spans);
                                                sf_ub_num.insert(bits, ridx);
                                            }
                                        }
                                        Some(other) => {
                                            if matches!(other, J::Num(..)) && !sf_ub_num_degraded {
                                                for (bits, ridx) in sf_ub_num.drain() {
                                                    sf_gb_other.push((J::num(f64::from_bits(bits)), ridx));
                                                }
                                                sf_ub_num_degraded = true;
                                            }
                                            if !sf_gb_other.iter().any(|(k, _)| cmp(k, &other) == std::cmp::Ordering::Equal) {
                                                let ridx = push_rec(&mut sf_ub_arena, &mut sf_ub_spans);
                                                sf_gb_other.push((other, ridx));
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::SortByFieldSlice { key: ks, opt, take_last, reverse_out: _, limit, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let take_last = *take_last;
                        let limit = *limit;
                        let rec_start = p.i;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                _ if opt => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        let rec_end = p.i;
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(k_opt)) => {
                                if sf_runtime_err.is_none() && limit > 0 {
                                    let seq = sf_topk_seq;
                                    sf_topk_seq += 1;
                                    let cmp_rec = |a: &(J, usize, Vec<u8>), b: &(J, usize, Vec<u8>)| {
                                        cmp(&a.0, &b.0).then_with(|| a.1.cmp(&b.1))
                                    };
                                    if sf_topk.len() < limit {
                                        let kv = match k_opt {
                                            Some(v) => v,
                                            None => J::Str(Rc::<str>::from(sf_scratch.as_str())),
                                        };
                                        sf_topk.push((kv, seq, data[rec_start..rec_end].to_vec()));
                                        if sf_topk.len() == limit {
                                            let mut wi = 0usize;
                                            for idx in 1..sf_topk.len() {
                                                let ord = cmp_rec(&sf_topk[idx], &sf_topk[wi]);
                                                if (take_last && ord == std::cmp::Ordering::Less)
                                                    || (!take_last && ord == std::cmp::Ordering::Greater)
                                                {
                                                    wi = idx;
                                                }
                                            }
                                            sf_topk_worst = wi;
                                        }
                                    } else {
                                        let w = &sf_topk[sf_topk_worst];
                                        let ord = match &k_opt {
                                            Some(kv) => cmp(kv, &w.0).then_with(|| seq.cmp(&w.1)),
                                            None => {
                                                let o = match &w.0 {
                                                    J::Str(ws) => sf_scratch.as_bytes().cmp(ws.as_bytes()),
                                                    J::Null | J::Bool(_) | J::Num(..) => std::cmp::Ordering::Greater,
                                                    J::Arr(_) | J::Obj(_) => std::cmp::Ordering::Less,
                                                };
                                                o.then_with(|| seq.cmp(&w.1))
                                            }
                                        };
                                        let better = if take_last {
                                            ord == std::cmp::Ordering::Greater
                                        } else {
                                            ord == std::cmp::Ordering::Less
                                        };
                                        if better {
                                            let kv = match k_opt {
                                                Some(v) => v,
                                                None => J::Str(Rc::<str>::from(sf_scratch.as_str())),
                                            };
                                            sf_topk[sf_topk_worst] = (kv, seq, data[rec_start..rec_end].to_vec());
                                            let mut wi = 0usize;
                                            for idx in 1..sf_topk.len() {
                                                let o2 = cmp_rec(&sf_topk[idx], &sf_topk[wi]);
                                                if (take_last && o2 == std::cmp::Ordering::Less)
                                                    || (!take_last && o2 == std::cmp::Ordering::Greater)
                                                {
                                                    wi = idx;
                                                }
                                            }
                                            sf_topk_worst = wi;
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::MinMaxByField { key: ks, opt, is_max, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let is_max = *is_max;
                        let rec_start = p.i;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                _ if opt => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        let rec_end = p.i;
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(k_opt)) => {
                                if sf_runtime_err.is_none() {
                                    let replace = match &sf_mm_best {
                                        None => true,
                                        Some((best_k, _)) => {
                                            let ord = match &k_opt {
                                                Some(kv) => cmp(kv, best_k),
                                                None => match best_k {
                                                    J::Str(bs) => sf_scratch.as_bytes().cmp(bs.as_bytes()),
                                                    J::Null | J::Bool(_) | J::Num(..) => std::cmp::Ordering::Greater,
                                                    J::Arr(_) | J::Obj(_) => std::cmp::Ordering::Less,
                                                },
                                            };
                                            (is_max && !ord.is_lt()) || (!is_max && ord.is_lt())
                                        }
                                    };
                                    if replace {
                                        let kv = match k_opt {
                                            Some(v) => v,
                                            None => J::Str(Rc::<str>::from(sf_scratch.as_str())),
                                        };
                                        sf_mm_best = Some((kv, data[rec_start..rec_end].to_vec()));
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::MapFieldMinMax { key: ks, opt, is_max, pred } => {
                        let ks = *ks;
                        let opt = *opt;
                        let is_max = *is_max;
                        let key_res: Result<Option<Option<J>>, String> = if let Some((raw_pred, pred_f)) = pred {
                            let fast_res = if p.s.get(p.i) == Some(&b'{') {
                                p.extract_top_field_str_or_val_with_pred(ks.as_bytes(), raw_pred, &mut sf_scratch)
                            } else {
                                Ok(PredKeyRes::Fallback)
                            };
                            match fast_res {
                                Ok(PredKeyRes::Skipped) => Ok(None),
                                Ok(PredKeyRes::MatchedStr) => Ok(Some(None)),
                                Ok(PredKeyRes::MatchedVal(kv)) => Ok(Some(Some(kv))),
                                Ok(PredKeyRes::Fallback) => p.value(0).map(|v| {
                                    let mut keep = false;
                                    if sf_runtime_err.is_none() {
                                        if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                            if cond.truthy() { keep = true; }
                                            Ok(())
                                        }) {
                                            sf_runtime_err = Some(e.msg);
                                        }
                                    }
                                    if !keep {
                                        return None;
                                    }
                                    let kv = match v {
                                        J::Obj(rc) => rc.get(ks).cloned().unwrap_or(J::Null),
                                        J::Null => J::Null,
                                        _ if opt => J::Null,
                                        other => {
                                            if sf_runtime_err.is_none() {
                                                sf_runtime_err = Some(format!(
                                                    "Cannot index {} with string \"{}\"",
                                                    other.kind(),
                                                    ks
                                                ));
                                            }
                                            J::Null
                                        }
                                    };
                                    Some(Some(kv))
                                }),
                                Err(e) => Err(e),
                            }
                        } else if p.s.get(p.i) == Some(&b'{') {
                            p.extract_top_field_str_or_val(ks, &mut sf_scratch).map(Some)
                        } else {
                            p.value(0).map(|v| Some(match v {
                                J::Null => Some(J::Null),
                                _ if opt => Some(J::Null),
                                other => {
                                    if sf_runtime_err.is_none() {
                                        sf_runtime_err = Some(format!(
                                            "Cannot index {} with string \"{}\"",
                                            other.kind(),
                                            ks
                                        ));
                                    }
                                    Some(J::Null)
                                }
                            }))
                        };
                        match key_res {
                            Ok(None) => continue,
                            Ok(Some(k_opt)) => {
                                if sf_runtime_err.is_none() {
                                    let replace = match &sf_mm_val {
                                        None => true,
                                        Some(best_k) => {
                                            let ord = match &k_opt {
                                                Some(kv) => cmp(kv, best_k),
                                                None => match best_k {
                                                    J::Str(bs) => sf_scratch.as_bytes().cmp(bs.as_bytes()),
                                                    J::Null | J::Bool(_) | J::Num(..) => std::cmp::Ordering::Greater,
                                                    J::Arr(_) | J::Obj(_) => std::cmp::Ordering::Less,
                                                },
                                            };
                                            (is_max && !ord.is_lt()) || (!is_max && ord.is_lt())
                                        }
                                    };
                                    if replace {
                                        let kv = match k_opt {
                                            Some(v) => v,
                                            None => J::Str(Rc::<str>::from(sf_scratch.as_str())),
                                        };
                                        sf_mm_val = Some(kv);
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::SelectCount(raw_pred, pred_f) => {
                        if p.s.get(p.i) == Some(&b'{') {
                            match p.eval_raw_pred_only(raw_pred) {
                                Ok(Some(true)) => {
                                    if sf_runtime_err.is_none() {
                                        sf_sel_count += 1;
                                    }
                                    continue;
                                }
                                Ok(Some(false)) => continue,
                                Ok(None) => {}
                                Err(e) => {
                                    errw_flush(io, &mut out);
                                    let line = p.line();
                                    let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                    errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        match p.value(0) {
                            Ok(v) => {
                                if sf_runtime_err.is_none() {
                                    if let Err(e) = eval(pred_f, &v, &env, &mut |cond| {
                                        if cond.truthy() {
                                            sf_sel_count += 1;
                                        }
                                        Ok(())
                                    }) {
                                        sf_runtime_err = Some(e.msg);
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                    SlurpFast::None => {}
                }
                if p.s.get(p.i) == Some(&b'{') {
                    if !o.slurp {
                        if let FastProg::Field(ks, _opt) = fast_prog {
                            match p.extract_top_field_str_or_val(ks, &mut sf_scratch) {
                                Ok(None) => {
                                    if o.raw {
                                        out.push_str(&sf_scratch);
                                    } else {
                                        put_str(&mut out, &sf_scratch);
                                    }
                                    if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(Some(r)) => {
                                    if !run_one(r, &loc_fn, &mut out, RunMode::Extracted).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::FieldPath(ref path, opt) = fast_prog {
                            match p.extract_nested_field_raw(path, opt, 1, &mut sf_scratch) {
                                Ok(NestedOut::Scratch) => {
                                    if o.raw {
                                        out.push_str(&sf_scratch);
                                    } else {
                                        put_str(&mut out, &sf_scratch);
                                    }
                                    if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(NestedOut::Val(r)) => {
                                    if !run_one(r, &loc_fn, &mut out, RunMode::Extracted).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(NestedOut::Suppress) => {
                                    let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                    continue;
                                }
                                Ok(NestedOut::RuntimeErr(msg)) => {
                                    let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                    continue;
                                }
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::ToEntriesInterp(ref te_parts) = fast_prog {
                            match p.extract_to_entries_interp_raw(te_parts, o.raw, o.join, &mut sf_scratch, &mut out) {
                                Ok(Some(last_t)) => {
                                    let ok = match last_t {
                                        Some(t) => run_one(J::Bool(t), &loc_fn, &mut out, RunMode::RawMulti).0,
                                        None => run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped).0,
                                    };
                                    if !ok {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::FieldIter(ks, _idx_opt, _iter_opt) = fast_prog {
                            match p.extract_field_iter_raw(
                                ks.as_bytes(),
                                o.raw,
                                o.join,
                                indent.is_none() && !o.sort_keys,
                                &mut out,
                            ) {
                                Ok(Some(last_t)) => {
                                    let ok = match last_t {
                                        Some(t) => run_one(J::Bool(t), &loc_fn, &mut out, RunMode::RawMulti).0,
                                        None => run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped).0,
                                    };
                                    if !ok {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::FieldJoin(ks, _opt, sep) = fast_prog {
                            match p.extract_field_join_raw(ks.as_bytes(), sep, o.raw, &mut sf_scratch, &mut out) {
                                Ok(PatchOutcome::Done) => {
                                    if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(PatchOutcome::Fallback) | Ok(PatchOutcome::Skipped) | Ok(PatchOutcome::RuntimeErr(_)) => {}
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::FieldLen(ks, _opt) = fast_prog {
                            match p.extract_field_len_raw(ks.as_bytes()) {
                                Ok(Some(len)) => {
                                    let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{}", len));
                                    if !run_one(J::Bool(true), &loc_fn, &mut out, RunMode::RawEmitted).0 {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    errw_flush(io, &mut out);
                                    let line = p.line();
                                    let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                    errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if let FastProg::FieldMapScalar(ks, _opt, op) = fast_prog {
                            let saved_i = p.i;
                            match p.extract_top_field_str_or_val(ks, &mut sf_scratch) {
                                Ok(Some(J::Arr(ref arr))) => {
                                    let can_fast = match op {
                                        MapScalarOp::AsciiUpcase | MapScalarOp::AsciiDowncase => {
                                            arr.iter().all(|x| matches!(x, J::Str(_)))
                                        }
                                        MapScalarOp::ToString => true,
                                        MapScalarOp::ToNumber => {
                                            arr.iter().all(|x| matches!(x, J::Num(..)))
                                        }
                                        MapScalarOp::Length => {
                                            arr.iter().all(|x| !matches!(x, J::Bool(_)))
                                        }
                                    };
                                    if can_fast {
                                        if arr.is_empty() {
                                            out.push_str("[]");
                                        } else {
                                            out.push('[');
                                            for (idx, item) in arr.iter().enumerate() {
                                                if idx > 0 {
                                                    out.push(',');
                                                }
                                                newline(&mut out, indent, 1);
                                                match op {
                                                    MapScalarOp::AsciiUpcase => {
                                                        if let J::Str(s) = item {
                                                            put_str_ascii_case(&mut out, s, true);
                                                        }
                                                    }
                                                    MapScalarOp::AsciiDowncase => {
                                                        if let J::Str(s) = item {
                                                            put_str_ascii_case(&mut out, s, false);
                                                        }
                                                    }
                                                    MapScalarOp::ToString => match item {
                                                        J::Str(s) => put_str(&mut out, s),
                                                        other => {
                                                            let mut tmp = String::new();
                                                            dump(&mut tmp, other, None, 0, false);
                                                            put_str(&mut out, &tmp);
                                                        }
                                                    },
                                                    MapScalarOp::ToNumber => {
                                                        dump(&mut out, item, indent, 1, o.sort_keys);
                                                    }
                                                    MapScalarOp::Length => {
                                                        let lv = length(item).unwrap();
                                                        dump(&mut out, &lv, indent, 1, o.sort_keys);
                                                    }
                                                }
                                            }
                                            newline(&mut out, indent, 0);
                                            out.push(']');
                                        }
                                        if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    // Non-fast item (e.g. error or string tonumber): rewind and let general eval handle.
                                    p.i = saved_i;
                                }
                                Ok(_) => {
                                    p.i = saved_i;
                                }
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                        if o.raw {
                            if let FastProg::RowFmt(pred_opt, ref rfields, is_csv) = fast_prog {
                                let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                if pred_opt.is_none() || pr.is_some() {
                                    match p.extract_row_fmt_raw(rfields, is_csv, pr, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::Skipped) => {
                                            let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(msg)) => {
                                            let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) => {}
                                        Err(e) => {
                                            if !is_mem_out { errw_flush(io, &mut out); }
                                            io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            } else if p.valid_utf8 {
                                if let (FastProg::StrInterp(pred_opt, ref iparts), Some(ref plan)) =
                                    (&fast_prog, &str_interp_plan)
                                {
                                    let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                    if pred_opt.is_none() || pr.is_some() {
                                        match p.extract_str_interp_raw(iparts, plan, pr, &mut out) {
                                            Ok(PatchOutcome::Done) => {
                                                if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                    broken = true;
                                                    break 'files;
                                                }
                                                continue;
                                            }
                                            Ok(PatchOutcome::Skipped) => {
                                                let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                                continue;
                                            }
                                            Ok(PatchOutcome::RuntimeErr(msg)) => {
                                                let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                                continue;
                                            }
                                            Ok(PatchOutcome::Fallback) => {}
                                            Err(e) => {
                                                if !is_mem_out { errw_flush(io, &mut out); }
                                                io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                                parse_failed = true;
                                                break 'files;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if indent.is_none() && !o.sort_keys && p.valid_utf8 {
                            match &fast_prog {
                                FastProg::ToEntries => {
                                    match p.extract_to_entries_compact(&mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(msg)) => {
                                            let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) | Ok(PatchOutcome::Skipped) => {}
                                        Err(e) => {
                                            if !is_mem_out { errw_flush(io, &mut out); }
                                            io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                                FastProg::ObjProj(pred_opt, ref fields) => {
                                    if let Some(ref plan) = obj_proj_plan {
                                        let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                        if pred_opt.is_none() || pr.is_some() {
                                            match p.extract_obj_proj_raw(fields, plan, pr, &mut out) {
                                                Ok(PatchOutcome::Done) => {
                                                    if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                        broken = true;
                                                        break 'files;
                                                    }
                                                    continue;
                                                }
                                                Ok(PatchOutcome::Skipped) => {
                                                    let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                                    continue;
                                                }
                                                Ok(PatchOutcome::RuntimeErr(msg)) => {
                                                    let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                                    continue;
                                                }
                                                Ok(PatchOutcome::Fallback) => {}
                                                Err(e) => {
                                                    if !is_mem_out { errw_flush(io, &mut out); }
                                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                                    parse_failed = true;
                                                    break 'files;
                                                }
                                            }
                                        }
                                    }
                                }
                                FastProg::MapValuesNum(op, k, lhs_is_lit) => {
                                    match p.patch_map_values_num_raw(op, *k, *lhs_is_lit, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(msg)) => {
                                            let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) | Ok(PatchOutcome::Skipped) => {}
                                        Err(e) => {
                                            if !is_mem_out { errw_flush(io, &mut out); }
                                            io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if indent.is_none() && !o.sort_keys {
                            if let FastProg::ArrProj { pred: pred_opt, ref keys, ref len_only, ref ops, ref lits } = fast_prog {
                                let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                if pred_opt.is_none() || pr.is_some() {
                                    match p.extract_arr_proj_compact(keys, len_only, ops, lits, pr, &mut key_spans, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::Skipped) => {
                                            let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(msg)) => {
                                            let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) => {}
                                        Err(e) => {
                                            if !is_mem_out { errw_flush(io, &mut out); }
                                            io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            }
                        }
                        match fast_prog {
                            FastProg::TopKeys { sorted } => {
                                let compact_target = if indent.is_none() { Some(&mut out) } else { None };
                                match p.extract_top_keys_compact(sorted, false, compact_target, &mut key_spans) {
                                    Ok(None) => {
                                        if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    Ok(Some(r)) => {
                                        if !run_one(r, &loc_fn, &mut out, RunMode::Extracted).0 {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    Err(e) => {
                                        if !is_mem_out { errw_flush(io, &mut out); }
                                        io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                        parse_failed = true;
                                        break 'files;
                                    }
                                }
                            }
                            FastProg::TopLen => {
                                match p.extract_top_keys_compact(false, true, None, &mut key_spans) {
                                    Ok(Some(r)) => {
                                        if !run_one(r, &loc_fn, &mut out, RunMode::Extracted).0 {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    Ok(None) => unreachable!(),
                                    Err(e) => {
                                        if !is_mem_out { errw_flush(io, &mut out); }
                                        io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                        parse_failed = true;
                                        break 'files;
                                    }
                                }
                            }
                            _ => {}
                        }
                        if indent.is_none() && !o.sort_keys && p.valid_utf8 {
                            if let FastProg::SelectOnly(_) = fast_prog {
                                if let Some(ref pr) = fast_eq_pred {
                                    match p.extract_select_only_compact(pr, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::Skipped) => {
                                            let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) | Ok(PatchOutcome::RuntimeErr(_)) => {}
                                        Err(e) => {
                                            errw_flush(io, &mut out);
                                            let line = p.line();
                                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            }
                            if let FastProg::UpdateChain(pred_opt, ref steps) = fast_prog {
                                let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                if pred_opt.is_none() || pr.is_some() {
                                    match p.patch_top_object(&patch_touched, patch_touched_mask, steps, pr, &mut patch_slots, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::Skipped) => {
                                            let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(msg)) => {
                                            let _ = run_one(J::Str(msg.into()), &loc_fn, &mut out, RunMode::PatchErr);
                                            continue;
                                        }
                                        Ok(PatchOutcome::Fallback) => {}
                                        Err(e) => {
                                            errw_flush(io, &mut out);
                                            let line = p.line();
                                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            } else if let FastProg::DelFields(pred_opt, _) = fast_prog {
                                let pr = if pred_opt.is_some() { fast_eq_pred.as_ref() } else { None };
                                if pred_opt.is_none() || pr.is_some() {
                                    match p.patch_top_object_del(&patch_touched, patch_touched_mask, pr, &mut patch_slots, &mut out) {
                                        Ok(PatchOutcome::Done) => {
                                            if !run_one(J::Null, &loc_fn, &mut out, RunMode::Patched).0 {
                                                broken = true;
                                                break 'files;
                                            }
                                            continue;
                                        }
                                        Ok(PatchOutcome::Skipped) => {
                                            let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                            continue;
                                        }
                                        Ok(PatchOutcome::RuntimeErr(_)) | Ok(PatchOutcome::Fallback) => {}
                                        Err(e) => {
                                            errw_flush(io, &mut out);
                                            let line = p.line();
                                            let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                            errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                            parse_failed = true;
                                            break 'files;
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(ref wanted) = pruned_keys {
                            if let Some(ref eq_pred) = fast_eq_pred {
                                if indent.is_none() && !o.sort_keys && p.valid_utf8 {
                                    if let FastProg::SelectField(_, ks, _) = fast_prog {
                                        let out_mark = out.len();
                                        match p.extract_select_field_raw(ks.as_bytes(), eq_pred, o.raw, &mut out) {
                                            Ok(Some(Some(truthy))) => {
                                                if !run_one(J::Bool(truthy), &loc_fn, &mut out, RunMode::RawEmitted).0 {
                                                    broken = true;
                                                    break 'files;
                                                }
                                                continue;
                                            }
                                            Ok(Some(None)) => {
                                                let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                                continue;
                                            }
                                            Ok(None) => {
                                                out.truncate(out_mark);
                                            }
                                            Err(e) => {
                                                out.truncate(out_mark);
                                                if !is_mem_out { errw_flush(io, &mut out); }
                                                io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                                parse_failed = true;
                                                break 'files;
                                            }
                                        }
                                    }
                                }
                                match p.extract_top_fields_eq(wanted, eq_pred) {
                                    Ok(ExtractEqRes::Matched(rc)) => {
                                        let (ok, rec) = run_one(J::Obj(rc), &loc_fn, &mut out, RunMode::PreFiltered);
                                        if let Some(jo) = rec {
                                            p.recycle_obj(jo);
                                        }
                                        if !ok {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    Ok(ExtractEqRes::Fallback(rc)) => {
                                        let (ok, rec) = run_one(J::Obj(rc), &loc_fn, &mut out, RunMode::Normal);
                                        if let Some(jo) = rec {
                                            p.recycle_obj(jo);
                                        }
                                        if !ok {
                                            broken = true;
                                            break 'files;
                                        }
                                        continue;
                                    }
                                    Ok(ExtractEqRes::Skipped) => {
                                        let _ = run_one(J::Null, &loc_fn, &mut out, RunMode::Skipped);
                                        continue;
                                    }
                                    Err(e) => {
                                        if !is_mem_out { errw_flush(io, &mut out); }
                                        io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                        parse_failed = true;
                                        break 'files;
                                    }
                                }
                            }
                            match p.extract_top_fields(wanted) {
                                Ok(rc) => {
                                    let (ok, rec) = run_one(J::Obj(rc), &loc_fn, &mut out, RunMode::Normal);
                                    if let Some(jo) = rec {
                                        p.recycle_obj(jo);
                                    }
                                    if !ok {
                                        broken = true;
                                        break 'files;
                                    }
                                    continue;
                                }
                                Err(e) => {
                                    if !is_mem_out { errw_flush(io, &mut out); }
                                    io.errf(format_args!("jq: parse error: {} at line {}\n", e, p.line()));
                                    parse_failed = true;
                                    break 'files;
                                }
                            }
                        }
                    } else if let Some(ref wanted) = slurp_pruned_keys {
                        match p.extract_top_fields(wanted) {
                            Ok(rc) => {
                                all.push(J::Obj(rc));
                                continue;
                            }
                            Err(e) => {
                                errw_flush(io, &mut out);
                                let line = p.line();
                                let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                                errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                                parse_failed = true;
                                break 'files;
                            }
                        }
                    }
                }
                match p.value(0) {
                    Ok(v) => {
                        if o.slurp {
                            all.push(v);
                        } else {
                            let (ok, rec) = run_one(v, &loc_fn, &mut out, RunMode::Normal);
                            if let Some(jo) = rec {
                                p.recycle_obj(jo);
                            }
                            if !ok {
                                broken = true;
                                break 'files;
                            }
                        }
                    }
                    Err(e) => {
                        errw_flush(io, &mut out);
                        let line = p.line();
                        let col = p.i - p.s[..p.i.min(p.s.len())].iter().rposition(|&b| b == b'\n').map_or(0, |x| x + 1);
                        errw(&format!("jq: parse error: {} at line {}, column {}\n", e, line, col));
                        parse_failed = true;
                        break 'files;
                    }
                }
            }
        }
        if o.slurp && !parse_failed {
            match &slurp_fast {
                SlurpFast::MapFieldAdd { .. } | SlurpFast::SelectEqFieldAdd(_, _, _, _) => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let res = match sf_add_gen {
                            Some(g) => g,
                            None if sf_add_has_num => J::num(sf_add_num_sum),
                            None => J::Null,
                        };
                        last = Some(res.truthy());
                        match (&res, o.raw) {
                            (J::Str(s), true) => out.push_str(s),
                            _ => dump(&mut out, &res, indent, 0, o.sort_keys),
                        }
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::MapFieldUnique { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let mut uniq: Vec<J> =
                            Vec::with_capacity(sf_gb_str.len() + sf_ub_num.len() + sf_gb_other.len());
                        for (k, _) in sf_gb_str {
                            uniq.push(J::Str(k));
                        }
                        for (bits, _) in sf_ub_num {
                            uniq.push(J::num(f64::from_bits(bits)));
                        }
                        for (k, _) in sf_gb_other {
                            uniq.push(k);
                        }
                        uniq.sort_by(cmp);
                        let res = J::Arr(Rc::new(uniq));
                        last = Some(true);
                        dump(&mut out, &res, indent, 0, o.sort_keys);
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::MapFieldUniqueLen { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let res = J::num((sf_gb_str.len() + sf_ub_num.len() + sf_gb_other.len()) as f64);
                        last = Some(true);
                        dump(&mut out, &res, indent, 0, o.sort_keys);
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::UniqueByField { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let mut ordered_ridxs: Vec<usize> = Vec::with_capacity(sf_ub_spans.len());
                        if let Some(r) = sf_ub_null {
                            ordered_ridxs.push(r);
                        }
                        if let Some(r) = sf_ub_false {
                            ordered_ridxs.push(r);
                        }
                        if let Some(r) = sf_ub_true {
                            ordered_ridxs.push(r);
                        }
                        let mut other_nums: Vec<(J, usize)> = Vec::new();
                        let mut other_high: Vec<(J, usize)> = Vec::new();
                        for (k, r) in sf_gb_other {
                            if k.rank() == 3 {
                                other_nums.push((k, r));
                            } else {
                                other_high.push((k, r));
                            }
                        }
                        if !sf_ub_num_degraded {
                            let mut nums: Vec<(f64, usize)> =
                                sf_ub_num.into_iter().map(|(b, r)| (f64::from_bits(b), r)).collect();
                            nums.sort_by(|a, b| a.0.total_cmp(&b.0));
                            ordered_ridxs.extend(nums.into_iter().map(|(_, r)| r));
                        } else if !other_nums.is_empty() {
                            other_nums.sort_by(|a, b| cmp(&a.0, &b.0));
                            ordered_ridxs.extend(other_nums.into_iter().map(|(_, r)| r));
                        }
                        if !sf_gb_str.is_empty() {
                            let mut strs: Vec<(Rc<str>, usize)> = sf_gb_str.into_iter().collect();
                            strs.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                            ordered_ridxs.extend(strs.into_iter().map(|(_, r)| r));
                        }
                        if !other_high.is_empty() {
                            other_high.sort_by(|a, b| cmp(&a.0, &b.0));
                            ordered_ridxs.extend(other_high.into_iter().map(|(_, r)| r));
                        }
                        let mut items = Vec::with_capacity(ordered_ridxs.len());
                        if !ordered_ridxs.is_empty() {
                            let mut parse_buf = Vec::with_capacity(sf_ub_arena.len() + ordered_ridxs.len());
                            for ridx in ordered_ridxs {
                                let (a0, a1) = sf_ub_spans[ridx];
                                parse_buf.extend_from_slice(&sf_ub_arena[a0..a1]);
                                parse_buf.push(b'\n');
                            }
                            let mut wp = Parser::new(&parse_buf);
                            loop {
                                wp.ws();
                                if wp.i >= wp.s.len() {
                                    break;
                                }
                                if let Ok(v) = wp.value(0) {
                                    items.push(v);
                                } else {
                                    break;
                                }
                            }
                        }
                        let res = J::Arr(Rc::new(items));
                        last = Some(true);
                        dump(&mut out, &res, indent, 0, o.sort_keys);
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::SortByFieldSlice { reverse_out, .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        sf_topk.sort_by(|a, b| cmp(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)));
                        if *reverse_out {
                            sf_topk.reverse();
                        }
                        let mut items = Vec::with_capacity(sf_topk.len());
                        for (_, _, raw) in sf_topk {
                            if let Ok(v) = Parser::new(&raw).value(0) {
                                items.push(v);
                            }
                        }
                        let res = J::Arr(Rc::new(items));
                        last = Some(true);
                        dump(&mut out, &res, indent, 0, o.sort_keys);
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::GroupByAgg { key: ks, body, aggs, .. } => {
                    let ks = *ks;
                    let body = *body;
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else if aggs.is_empty() {
                        let mut groups: Vec<(J, usize)> = Vec::with_capacity(sf_gb_str.len() + sf_gb_other.len());
                        for (k, c) in sf_gb_str {
                            groups.push((J::Str(k), c));
                        }
                        groups.extend(sf_gb_other);
                        groups.sort_by(|(a, _), (b, _)| cmp(a, b));
                        let mut mapped = Vec::with_capacity(groups.len());
                        let mut body_err: Option<String> = None;
                        for (k, c) in &groups {
                            match eval_group_agg_body(body, ks, k, *c, &[], &[]) {
                                Ok(v) => mapped.push(v),
                                Err(e) => { body_err = Some(e); break; }
                            }
                        }
                        if let Some(msg) = body_err {
                            errw_flush(io, &mut out);
                            io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                            last_err = true;
                        } else {
                            let res = J::Arr(Rc::new(mapped));
                            last = Some(true);
                            dump(&mut out, &res, indent, 0, o.sort_keys);
                            if !o.join {
                                out.push('\n');
                            }
                            last_err = false;
                        }
                    } else {
                        let nf = aggs.len();
                        let mut groups: Vec<(J, usize, Vec<J>)> = Vec::with_capacity(sf_gba_str.len() + sf_gba_other.len());
                        for (k, slot) in sf_gba_str {
                            let (c, vs) = slot.into_vals(nf);
                            groups.push((J::Str(k), c, vs));
                        }
                        for (k, slot) in sf_gba_other {
                            let (c, vs) = slot.into_vals(nf);
                            groups.push((k, c, vs));
                        }
                        groups.sort_by(|(a, _, _), (b, _, _)| cmp(a, b));
                        let mut mapped = Vec::with_capacity(groups.len());
                        let mut body_err: Option<String> = None;
                        for (k, c, vs) in &groups {
                            match eval_group_agg_body(body, ks, k, *c, aggs, vs) {
                                Ok(v) => mapped.push(v),
                                Err(e) => { body_err = Some(e); break; }
                            }
                        }
                        if let Some(msg) = body_err {
                            errw_flush(io, &mut out);
                            io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                            last_err = true;
                        } else {
                            let res = J::Arr(Rc::new(mapped));
                            last = Some(true);
                            dump(&mut out, &res, indent, 0, o.sort_keys);
                            if !o.join {
                                out.push('\n');
                            }
                            last_err = false;
                        }
                    }
                }
                SlurpFast::MapFieldAvg { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let sum_v = match sf_add_gen {
                            Some(g) => g,
                            None if sf_add_has_num => J::num(sf_add_num_sum),
                            None => J::Null,
                        };
                        match arith("/", &sum_v, &J::num(sf_add_count as f64)) {
                            Ok(res) => {
                                last = Some(res.truthy());
                                match (&res, o.raw) {
                                    (J::Str(s), true) => out.push_str(s),
                                    _ => dump(&mut out, &res, indent, 0, o.sort_keys),
                                }
                                if !o.join {
                                    out.push('\n');
                                }
                                last_err = false;
                            }
                            Err(msg) => {
                                errw_flush(io, &mut out);
                                io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                                last_err = true;
                            }
                        }
                    }
                }
                SlurpFast::MinMaxByField { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let res = match sf_mm_best {
                            Some((_, raw)) => Parser::new(&raw).value(0).unwrap_or(J::Null),
                            None => J::Null,
                        };
                        last = Some(res.truthy());
                        match (&res, o.raw) {
                            (J::Str(s), true) => out.push_str(s),
                            _ => dump(&mut out, &res, indent, 0, o.sort_keys),
                        }
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::MapFieldMinMax { .. } => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let res = sf_mm_val.unwrap_or(J::Null);
                        last = Some(res.truthy());
                        match (&res, o.raw) {
                            (J::Str(s), true) => out.push_str(s),
                            _ => dump(&mut out, &res, indent, 0, o.sort_keys),
                        }
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::Count | SlurpFast::SelectCount(_, _) => {
                    if let Some(msg) = sf_runtime_err {
                        errw_flush(io, &mut out);
                        io.errf(format_args!("jq: error (at <unknown>): {}\n", msg));
                        last_err = true;
                    } else {
                        let res = J::num(sf_sel_count as f64);
                        last = Some(true);
                        dump(&mut out, &res, indent, 0, o.sort_keys);
                        if !o.join {
                            out.push('\n');
                        }
                        last_err = false;
                    }
                }
                SlurpFast::Index(_) => {
                    let res = match sf_idx_raw {
                        Some(raw) => Parser::new(&raw).value(0).unwrap_or(J::Null),
                        None => J::Null,
                    };
                    last = Some(res.truthy());
                    match (&res, o.raw) {
                        (J::Str(s), true) => out.push_str(s),
                        _ => dump(&mut out, &res, indent, 0, o.sort_keys),
                    }
                    if !o.join {
                        out.push('\n');
                    }
                    last_err = false;
                }
                SlurpFast::None => {
                    let v = if o.raw_input {
                        let mut joined = String::new();
                        for item in all {
                            if let J::Str(s) = item {
                                joined.push_str(&s);
                            }
                        }
                        J::Str(joined.into())
                    } else {
                        J::Arr(Rc::new(all))
                    };
                    broken = !run_one(v, &|| "<unknown>".to_string(), &mut out, RunMode::Normal).0;
                }
            }
        }
    }
    if let Some(hc) = halt_code {
        if let Some(dst) = mem_out.as_deref_mut() {
            *dst = out.into_bytes();
        } else if !out.is_empty() {
            let _ = io.write(1, out.as_bytes());
        }
        return hc;
    }
    if broken {
        return 141;
    }
    if let Some(dst) = mem_out.as_deref_mut() {
        *dst = out.into_bytes();
    } else if !out.is_empty() && !io.write(1, out.as_bytes()) {
        return 141;
    }
    if parse_failed || last_err {
        return 5;
    }
    if open_err {
        return 2;
    }
    if o.exit_status {
        return match last {
            None => 4,
            Some(true) => 0,
            Some(false) => 1,
        };
    }
    0
}

/// Write pending stdout before an error message, so the two interleave like jq's.
fn errw_flush(io: &Io, out: &mut String) {
    if !out.is_empty() {
        io.write(1, out.as_bytes());
        out.clear();
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let io = Io::from_std();
    let r = run(args, &io, std::env::current_dir().unwrap_or_default());
    crate::shell::flush_out();
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literals_and_numbers() {
        assert_eq!(canonical_literal("1.50"), "1.50");
        assert_eq!(canonical_literal("1e2"), "1E+2");
        assert_eq!(canonical_literal("12e-1"), "1.2");
        assert_eq!(canonical_literal("0.0000001"), "1E-7");
        assert_eq!(canonical_literal("123e-8"), "0.00000123");
        assert_eq!(canonical_literal("-0"), "-0");
        assert_eq!(canonical_literal("100000000000000000000"), "100000000000000000000");
        assert_eq!(fmt_num(1e17), "1e+17");
        assert_eq!(fmt_num(1e16), "1e+16");
        assert_eq!(fmt_num(1.5e16), "15000000000000000");
        assert_eq!(fmt_num(0.00001), "1e-05");
        assert_eq!(fmt_num(0.0001), "0.0001");
        assert_eq!(fmt_num(1.0 / 3.0), "0.3333333333333333");
        assert_eq!(fmt_num(12345678901234567890.0), "12345678901234567000");
    }

    fn parse(src: &str) -> Result<J, String> {
        Parser::new(src.as_bytes()).value(0)
    }

    #[test]
    fn nesting_limits() {
        // JSON input: 256 levels like jq 1.7, the 257th is refused (no stack overflow at any depth)
        assert!(parse(&format!("{}{}", "[".repeat(256), "]".repeat(256))).is_ok());
        assert_eq!(parse(&format!("{}{}", "[".repeat(257), "]".repeat(257))).unwrap_err(), "Exceeds depth limit for parsing");
        assert!(parse(&"[".repeat(1_000_000)).is_err());
        assert!(parse(&format!("{}1{}", "{\"a\":".repeat(128), "}".repeat(128))).is_ok());
        assert!(parse(&format!("{}1{}", "{\"a\":".repeat(129), "}".repeat(129))).is_err());
        assert!(parse(&format!("{}[[]]{}", "{\"a\":".repeat(127), "}".repeat(127))).is_ok());
        assert!(parse(&format!("{}[[[]]]{}", "{\"a\":".repeat(127), "}".repeat(127))).is_err());
        // output deeper than 256 levels is elided like jq
        let mut v = J::Null;
        for _ in 0..300 {
            v = J::Arr(Rc::new(vec![v]));
        }
        let mut s = String::new();
        dump(&mut s, &v, None, 0, false);
        assert_eq!(s, format!("{}<skipped: too deep>{}", "[".repeat(257), "]".repeat(257)));
        // filter text: nesting capped, long flat chains fine, very long filters refused
        assert!(compile(&format!("{}.{}", "(".repeat(255), ")".repeat(255))).is_ok());
        assert!(compile(&format!("{}.{}", "(".repeat(300), ")".repeat(300))).unwrap_err().contains("nested too deeply"));
        assert!(compile(&format!("{}.{}", "[".repeat(100_000), "]".repeat(100_000))).is_err());
        assert!(compile(&vec!["1"; 4000].join(",")).is_ok());
        assert!(compile(&vec!["."; 4000].join("|")).is_ok());
        assert!(compile(&vec!["null"; 4000].join(" // ")).is_ok());
        assert!(compile(&vec!["1"; 6000].join("+")).unwrap_err().contains("too long"));
        // evaluation: a pipeline deeper than the limit is an error, not a stack overflow
        let env = Env { vars: vec![], env_vars: None, stderr_fd: None, inputs: None };
        let deep = compile(&format!("{}length", "[.]|".repeat(600))).unwrap();
        let r = collect(&deep, &J::Null, &env);
        assert!(r.err().unwrap().msg.contains("nested too deeply"));
        let ok = compile(&format!("{}length", "[.]|".repeat(200))).unwrap();
        assert_eq!(collect(&ok, &J::Null, &env).ok().unwrap().len(), 1);
        assert_eq!(collect(&compile(&vec!["1"; 3000].join(",")).unwrap(), &J::Null, &env).ok().unwrap().len(), 3000);
    }
}

// ------------------------------------------------------------------ update-assignment

/// One step of a path: an object key, an array index, or an array slice.
#[derive(Clone)]
enum PathSeg {
    Key(J),
    Slice(usize, usize),
}

type Path = Vec<PathSeg>;

/// The paths `f` refers to (jq's `path(f)`), each with the value found there. Only path
/// expressions: `.`, `.a`, `.[e]`, `.[]`, `?`, `|`, `,`, `select(f)`, `empty`.
fn paths(f: &F, v: &J, cur: &Path, env: &Env, out: &mut dyn FnMut(Path, J) -> R) -> R {
    let d = EVAL_DEPTH.with(|c| {
        let d = c.get() + 1;
        c.set(d);
        d
    });
    let r = if d > MAX_EVAL_DEPTH {
        Err(JE::from(format!("filter nested too deeply when evaluated (more than {} levels)", MAX_EVAL_DEPTH)))
    } else {
        paths_inner(f, v, cur, env, out)
    };
    EVAL_DEPTH.with(|c| c.set(d - 1));
    r
}

fn paths_recurse(v: &J, cur: &Path, depth: usize, out: &mut dyn FnMut(Path, J) -> R) -> R {
    if depth > MAX_EVAL_DEPTH as usize {
        return Err(JE::from(format!(
            "filter nested too deeply when evaluated (more than {} levels)",
            MAX_EVAL_DEPTH
        )));
    }
    out(cur.clone(), v.clone())?;
    match v {
        J::Arr(a) => {
            for (i, x) in a.iter().enumerate() {
                let mut q = cur.clone();
                q.push(PathSeg::Key(J::num(i as f64)));
                paths_recurse(x, &q, depth + 1, out)?;
            }
        }
        J::Obj(o) => {
            for (k, x) in o.iter() {
                let mut q = cur.clone();
                q.push(PathSeg::Key(J::Str(k.clone())));
                paths_recurse(x, &q, depth + 1, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn paths_inner(f: &F, v: &J, cur: &Path, env: &Env, out: &mut dyn FnMut(Path, J) -> R) -> R {
    match f {
        F::Identity => out(cur.clone(), v.clone()),
        F::Index(t, k, opt) => {
            let ks = collect(k, v, env)?;
            paths(t, v, cur, env, &mut |p, tv| {
                for kv in &ks {
                    match index(&tv, kv) {
                        Ok(x) => {
                            let mut q = p.clone();
                            q.push(PathSeg::Key(kv.clone()));
                            out(q, x)?;
                        }
                        Err(_) if *opt => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })
        }
        F::Slice(t, start, end, opt) => {
            let starts = match start {
                Some(s) => collect(s, v, env)?,
                None => vec![J::Null],
            };
            let ends = match end {
                Some(e) => collect(e, v, env)?,
                None => vec![J::Null],
            };
            let norm = |val: &J, len: usize, is_end: bool| -> Result<usize, String> {
                match val {
                    J::Null => Ok(if is_end { len } else { 0 }),
                    J::Num(n, _) => {
                        if n.is_nan() {
                            return Ok(if is_end { len } else { 0 });
                        }
                        let f = if is_end { n.ceil() } else { n.floor() };
                        let adj = if f < 0.0 { len as f64 + f } else { f };
                        if adj <= 0.0 {
                            Ok(0)
                        } else if adj >= len as f64 {
                            Ok(len)
                        } else {
                            Ok(adj as usize)
                        }
                    }
                    _ => Err("Start and end indices of an array slice must be numbers".into()),
                }
            };
            paths(t, v, cur, env, &mut |p, tv| {
                for sv in &starts {
                    for ev in &ends {
                        match &tv {
                            J::Null => {}
                            J::Arr(a) => {
                                match (norm(sv, a.len(), false), norm(ev, a.len(), true)) {
                                    (Ok(s), Ok(e)) => {
                                        let hi = e.max(s);
                                        let mut q = p.clone();
                                        q.push(PathSeg::Slice(s, hi));
                                        out(q, J::Arr(Rc::new(a[s..hi].to_vec())))?;
                                    }
                                    _ if *opt => {}
                                    (Err(e), _) | (_, Err(e)) => return Err(e.into()),
                                }
                            }
                            _ if *opt => {}
                            _ => return Err(format!("Cannot slice {} ({})", tv.kind(), short(&tv)).into()),
                        }
                    }
                }
                Ok(())
            })
        }
        F::Iterate(t, opt) => paths(t, v, cur, env, &mut |p, tv| {
            match &tv {
                J::Arr(a) => {
                    for (i, x) in a.iter().enumerate() {
                        let mut q = p.clone();
                        q.push(PathSeg::Key(J::num(i as f64)));
                        out(q, x.clone())?;
                    }
                }
                J::Obj(o) => {
                    for (k, x) in o.iter() {
                        let mut q = p.clone();
                        q.push(PathSeg::Key(J::Str(k.clone())));
                        out(q, x.clone())?;
                    }
                }
                _ if *opt => {}
                _ => {
                    iter_items(&tv)?;
                }
            }
            Ok(())
        }),
        F::Try(e) => {
            let r = paths(e, v, cur, env, &mut |p, x| {
                out(p, x).map_err(|mut e| {
                    e.pass += 1;
                    e
                })
            });
            match r {
                Err(mut e) if e.pass > 0 => {
                    e.pass -= 1;
                    Err(e)
                }
                _ => Ok(()),
            }
        }
        F::Pipe(a, b) => paths(a, v, cur, env, &mut |p, x| paths(b, &x, &p, env, out)),
        F::Comma(items) => {
            for x in items {
                paths(x, v, cur, env, out)?;
            }
            Ok(())
        }
        F::Recurse => paths_recurse(v, cur, 0, out),
        F::Call("recurse", args) if args.is_empty() => paths_recurse(v, cur, 0, out),
        F::If(c, t, e) => {
            eval(c, v, env, &mut |cv| {
                if cv.truthy() {
                    paths(t, v, cur, env, out)
                } else {
                    paths(e, v, cur, env, out)
                }
            })
        }
        F::Call("select", args) if args.len() == 1 => eval(&args[0], v, env, &mut |c| if c.truthy() { out(cur.clone(), v.clone()) } else { Ok(()) }),
        F::Call("empty", args) if args.is_empty() => Ok(()),
        F::Call(
            name @ (
                "nulls" | "booleans" | "numbers" | "strings" | "arrays" | "objects"
                | "iterables" | "scalars" | "values" | "normals" | "finites"
            ),
            args,
        ) if args.is_empty() => {
            let keep = match *name {
                "nulls" => matches!(v, J::Null),
                "booleans" => matches!(v, J::Bool(_)),
                "numbers" => matches!(v, J::Num(..)),
                "strings" => matches!(v, J::Str(_)),
                "arrays" => matches!(v, J::Arr(_)),
                "objects" => matches!(v, J::Obj(_)),
                "iterables" => matches!(v, J::Arr(_) | J::Obj(_)),
                "scalars" => !matches!(v, J::Arr(_) | J::Obj(_)),
                "values" => !matches!(v, J::Null),
                "normals" => matches!(v, J::Num(n, _) if n.is_normal()),
                "finites" => matches!(v, J::Num(n, _) if n.is_finite()),
                _ => false,
            };
            if keep {
                out(cur.clone(), v.clone())
            } else {
                Ok(())
            }
        }
        _ => {
            // jq evaluates the expression and complains about its first result
            let mut first = None;
            let _ = eval(f, v, env, &mut |x| {
                if first.is_none() {
                    first = Some(x);
                }
                Ok(())
            });
            match first {
                Some(x) => Err(format!("Invalid path expression with result {}", short(&x)).into()),
                None => Ok(()),
            }
        }
    }
}

fn getpath(v: &J, p: &[PathSeg]) -> Result<J, JE> {
    let mut cur = v.clone();
    for seg in p {
        if matches!(cur, J::Null) {
            return Ok(J::Null);
        }
        match seg {
            PathSeg::Key(k) => cur = index(&cur, k)?,
            PathSeg::Slice(s, e) => match &cur {
                J::Arr(a) => {
                    let lo = (*s).min(a.len());
                    let hi = (*e).min(a.len()).max(lo);
                    cur = J::Arr(Rc::new(a[lo..hi].to_vec()));
                }
                _ => return Err(format!("Cannot slice {} ({})", cur.kind(), short(&cur)).into()),
            },
        }
    }
    Ok(cur)
}

/// Expand any `PathSeg::Slice(s, e)` segments into concrete element indices for `delpaths`,
/// then normalize negative indices so overlapping deletions (e.g. `del(.[1:3], .[2:4])`) dedup cleanly.
fn expand_del_path(v: &J, p: &[PathSeg], prefix: &mut Vec<J>, out: &mut Vec<Vec<J>>) {
    let Some((seg, rest)) = p.split_first() else {
        out.push(prefix.clone());
        return;
    };
    match seg {
        PathSeg::Key(k) => match (v, k) {
            (J::Arr(a), J::Num(n, _)) if n.is_finite() => {
                let nf = n.floor();
                let idx = if nf < 0.0 { a.len() as f64 + nf } else { nf };
                prefix.push(J::num(idx));
                let next_v = if idx >= 0.0 && (idx as usize) < a.len() { &a[idx as usize] } else { &J::Null };
                expand_del_path(next_v, rest, prefix, out);
                prefix.pop();
            }
            (J::Obj(_), J::Str(s)) => {
                prefix.push(k.clone());
                expand_del_path(v.get(s).unwrap_or(&J::Null), rest, prefix, out);
                prefix.pop();
            }
            _ => {
                prefix.push(k.clone());
                expand_del_path(&J::Null, rest, prefix, out);
                prefix.pop();
            }
        },
        PathSeg::Slice(s, e) => {
            if let J::Arr(a) = v {
                let lo = (*s).min(a.len());
                let hi = (*e).min(a.len()).max(lo);
                for idx in lo..hi {
                    prefix.push(J::num(idx as f64));
                    expand_del_path(&a[idx], rest, prefix, out);
                    prefix.pop();
                }
            }
        }
    }
}

/// jq's `delpaths`: longest / last paths first, so earlier indices stay valid.
fn delpaths(v: &J, ps: Vec<Path>) -> Result<J, JE> {
    let mut flat: Vec<Vec<J>> = Vec::with_capacity(ps.len());
    let mut scratch = Vec::new();
    for p in ps {
        scratch.clear();
        expand_del_path(v, &p, &mut scratch, &mut flat);
    }
    crate::applets::sort_cold(&mut flat, |a, b| {
        for (x, y) in a.iter().zip(b.iter()) {
            let c = cmp(x, y);
            if !c.is_eq() {
                return c;
            }
        }
        a.len().cmp(&b.len())
    });
    flat.dedup_by(|a, b| a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| cmp(x, y).is_eq()));
    let mut cur = v.clone();
    for p in flat.iter().rev() {
        cur = delpath(&cur, p)?;
    }
    Ok(cur)
}

fn delpath(v: &J, p: &[J]) -> Result<J, JE> {
    let Some((k, rest)) = p.split_first() else { return Ok(J::Null) };
    match (v, k) {
        (J::Null, _) => Ok(J::Null),
        (J::Obj(o), J::Str(s)) => {
            let mut m = (**o).clone();
            if let Some(i) = m.pos(s) {
                if rest.is_empty() {
                    m.remove_at(i);
                } else {
                    let x = delpath(&m.as_slice()[i].1, rest)?;
                    m.as_mut_slice()[i].1 = x;
                }
            }
            Ok(J::Obj(Rc::new(m)))
        }
        (J::Arr(a), J::Num(n, _)) => {
            let mut a: Vec<J> = (**a).clone();
            let n = n.floor();
            let i = if n < 0.0 { a.len() as f64 + n } else { n };
            if i < 0.0 || i as usize >= a.len() {
                return Ok(J::Arr(Rc::new(a)));
            }
            let i = i as usize;
            if rest.is_empty() {
                a.remove(i);
            } else {
                let x = delpath(&a[i], rest)?;
                a[i] = x;
            }
            Ok(J::Arr(Rc::new(a)))
        }
        _ => Err(JE::from(index(v, k).err().unwrap_or_else(|| format!("Cannot delete field at index of {}", v.kind())))),
    }
}

fn all_paths(lhs: &F, v: &J, env: &Env) -> Result<Vec<Path>, JE> {
    let mut ps = vec![];
    paths(lhs, v, &vec![], env, &mut |p, _| {
        ps.push(p);
        Ok(())
    })?;
    Ok(ps)
}

fn setpath_owned(v: J, p: &[PathSeg], new: J) -> Result<J, JE> {
    let Some((seg, rest)) = p.split_first() else { return Ok(new) };
    match seg {
        PathSeg::Slice(s, e) => match v {
            J::Arr(mut a_rc) => {
                let a = Rc::make_mut(&mut a_rc);
                let lo = (*s).min(a.len());
                let hi = (*e).min(a.len()).max(lo);
                let repl = if rest.is_empty() {
                    new
                } else {
                    let sub = J::Arr(Rc::new(a[lo..hi].to_vec()));
                    setpath_owned(sub, rest, new)?
                };
                match repl {
                    J::Arr(rep) => {
                        a.splice(lo..hi, rep.iter().cloned());
                        Ok(J::Arr(a_rc))
                    }
                    _ => Err("A slice of an array can only be assigned another array".to_string().into()),
                }
            }
            other => Err(format!("Cannot slice {} ({})", other.kind(), short(&other)).into()),
        },
        PathSeg::Key(k) => match (v, k) {
            (J::Obj(mut o), J::Str(s)) => {
                let m = Rc::make_mut(&mut o);
                match m.pos(s) {
                    Some(i) => {
                        let prev = std::mem::replace(&mut m.as_mut_slice()[i].1, J::Null);
                        match setpath_owned(prev, rest, new) {
                            Ok(x) => m.as_mut_slice()[i].1 = x,
                            Err(e) => return Err(e),
                        }
                    }
                    None => {
                        let x = setpath_owned(J::Null, rest, new)?;
                        m.insert(s.clone(), x);
                    }
                }
                Ok(J::Obj(o))
            }
            (J::Null, J::Str(s)) => Ok(J::Obj(Rc::new(JObj::from_vec(vec![(s.clone(), setpath_owned(J::Null, rest, new)?)])))),
            (J::Arr(mut a_rc), J::Num(n, _)) => {
                if !n.is_finite() {
                    return Err("Array index too large".to_string().into());
                }
                let a = Rc::make_mut(&mut a_rc);
                let n = n.floor();
                let i = if n < 0.0 { a.len() as f64 + n } else { n };
                if i < 0.0 {
                    return Err("Out of bounds negative array index".to_string().into());
                }
                const MAX_JQ_ARRAY_IDX: f64 = 1_000_000.0;
                if i > MAX_JQ_ARRAY_IDX {
                    return Err("Array index too large".to_string().into());
                }
                let i = i as usize;
                if i >= a.len() {
                    a.resize(i + 1, J::Null);
                }
                let prev = std::mem::replace(&mut a[i], J::Null);
                a[i] = setpath_owned(prev, rest, new)?;
                Ok(J::Arr(a_rc))
            }
            (J::Null, J::Num(n, _)) => {
                if !n.is_finite() {
                    return Err("Array index too large".to_string().into());
                }
                let n = n.floor();
                if n < 0.0 {
                    return Err("Out of bounds negative array index".to_string().into());
                }
                const MAX_JQ_ARRAY_IDX: f64 = 1_000_000.0;
                if n > MAX_JQ_ARRAY_IDX {
                    return Err("Array index too large".to_string().into());
                }
                let i = n as usize;
                let mut a = vec![J::Null; i + 1];
                a[i] = setpath_owned(J::Null, rest, new)?;
                Ok(J::Arr(Rc::new(a)))
            }
            (other, k) => Err(JE::from(index(&other, k).err().unwrap_or_else(|| format!("Cannot update field at object index of {}", other.kind())))),
        },
    }
}

/// jq 1.7's definitions: `lhs |= f` updates each path with the first output of `f` (no output:
/// the path is deleted); `lhs = rhs` and `lhs op= rhs` run once per output `$x` of `rhs` (taken
/// on the original input) and set each path to `$x` / `getpath op $x` / `getpath // $x`.
fn update(o: &str, lhs: &F, rhs: &F, v: &J, env: &Env, out: &mut dyn FnMut(J) -> R) -> R {
    // Fast path for single-field updates like `.score += 1`, `.x = 0`, `.extra = .cat`, `.a //= "d"`:
    // skips all_paths Vec<Path>, collect(rhs) Vec<J>, and double key lookup.
    if o != "|=" {
        if let F::Index(t, k, false) = lhs {
            if matches!(**t, F::Identity) {
                if let F::Lit(J::Str(key)) = &**k {
                    if let J::Obj(obj_rc) = v {
                        let rhs_fast: Option<J> = match rhs {
                            F::Lit(rhs_val) => Some(rhs_val.clone()),
                            F::Index(rt, rk, false) if matches!(**rt, F::Identity) => {
                                if let F::Lit(J::Str(rkey)) = &**rk {
                                    Some(obj_rc.get(rkey).cloned().unwrap_or(J::Null))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(rhs_val) = rhs_fast {
                            let mut m = (**obj_rc).clone();
                            match m.pos(key) {
                                Some(i) => {
                                    let cur = &m.as_slice()[i].1;
                                    let new = match o {
                                        "=" => rhs_val,
                                        "//=" => if cur.truthy() { cur.clone() } else { rhs_val },
                                        _ => arith(&o[..o.len() - 1], cur, &rhs_val)?,
                                    };
                                    m.as_mut_slice()[i].1 = new;
                                }
                                None => {
                                    let new = match o {
                                        "=" | "//=" => rhs_val,
                                        _ => arith(&o[..o.len() - 1], &J::Null, &rhs_val)?,
                                    };
                                    m.insert(key.clone(), new);
                                }
                            }
                            return out(J::Obj(Rc::new(m)));
                        }
                    }
                }
            }
        }
    }
    let ps = all_paths(lhs, v, env)?;
    if o == "|=" {
        let mut cur = v.clone();
        let mut gone = vec![];
        for p in ps {
            let old = getpath(&cur, &p)?;
            let mut first = None;
            // stop after the first output (an error that every `?` on the way lets through)
            const STOP: &str = "\u{0}first output";
            let r = eval(rhs, &old, env, &mut |x| {
                if first.is_none() {
                    first = Some(x);
                }
                Err(JE { msg: STOP.into(), pass: 1 << 30, val: None })
            });
            match r {
                Err(e) if e.msg == STOP => {}
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            match first {
                Some(x) => cur = setpath_owned(cur, &p, x)?,
                None => gone.push(p),
            }
        }
        if !gone.is_empty() {
            cur = delpaths(&cur, gone)?;
        }
        return out(cur);
    }
    let xs = collect(rhs, v, env)?;
    for x in xs {
        let mut cur = v.clone();
        for p in &ps {
            let new = match o {
                "=" => x.clone(),
                "//=" => {
                    let old = getpath(&cur, p)?;
                    if old.truthy() {
                        old
                    } else {
                        x.clone()
                    }
                }
                _ => {
                    let old = getpath(&cur, p)?;
                    arith(&o[..o.len() - 1], &old, &x)?
                }
            };
            cur = setpath_owned(cur, p, new)?;
        }
        out(cur)?;
    }
    Ok(())
}
