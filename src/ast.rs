//! AST (abstract syntax tree) for flash-sh scripts.
use std::sync::{Arc, OnceLock};

/// A word is a sequence of parts that are expanded and concatenated.
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Word {
    pub parts: Vec<WordPart>,
}

impl Word {
    pub fn lit(s: &str) -> Word {
        Word { parts: vec![WordPart::Lit(s.to_string())] }
    }
    /// The literal text if the word has no expansions and no quoting.
    pub fn as_plain(&self) -> Option<String> {
        let mut s = String::new();
        for p in &self.parts {
            match p {
                WordPart::Lit(t) => s.push_str(t),
                _ => return None,
            }
        }
        Some(s)
    }
    /// True if any part of the word was quoted (used for heredoc delimiters, empty-field rules).
    #[allow(dead_code)]
    pub fn has_quotes(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, WordPart::SQ(_) | WordPart::DQ(_)))
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum WordPart {
    /// Unquoted literal text (globs active).
    Lit(String),
    /// Single-quoted / escaped text (never expanded further).
    SQ(String),
    /// Double-quoted region.
    DQ(Vec<WordPart>),
    Param(Box<ParamExp>),
    CmdSub(Arc<Program>),
    /// `<(cmd)` (true) / `>(cmd)` (false)
    ProcSub(Arc<Program>, bool),
    Arith(Word),
    /// `~` or `~user` at the start of a word.
    Tilde(String),
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Subscript {
    None,
    At,
    Star,
    Index(Word),
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ParamExp {
    pub name: String,
    pub sub: Subscript,
    pub op: ParamOp,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum ParamOp {
    Plain,
    Length,
    /// `${!name}` indirect
    Indirect,
    /// `${!name:-w}`, `${!name#p}`, `${!name@Q}` …: indirect expansion, then the operator applied
    /// to the parameter it names (the operator is never `Plain`, `Length`, `Indirect` or `Keys`)
    IndirectOp(Box<ParamOp>),
    /// `${!arr[@]}` keys
    Keys,
    /// colon flag, word: `-` `=` `?` `+`
    Default(bool, Word),
    Assign(bool, Word),
    Error(bool, Word),
    Alt(bool, Word),
    /// longest?, pattern
    RemPrefix(bool, Word),
    RemSuffix(bool, Word),
    /// mode: 0=first 1=all 2=prefix 3=suffix
    Replace(u8, Word, Word),
    Substr(Word, Option<Word>),
    /// all?, mode (0 lower, 1 upper, 2 toggle), optional pattern of characters to change
    Case(bool, u8, Option<Word>),
    /// `${x@Q}` and friends: the operator letter
    Transform(char),
    /// `${!prefix*}` (true) / `${!prefix@}` (false): names of variables starting with prefix
    PrefixNames(bool),
    /// Closed `${...}` with invalid syntax; errors at expansion time (Bash `bad substitution`).
    BadSubst(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedirOp {
    Out,       // >
    Append,    // >>
    In,        // <
    InOut,     // <>
    DupOut,    // >&
    DupIn,     // <&
    AndOut,    // &>
    AndAppend, // &>>
    Clobber,   // >|
    HereDoc,   // << / <<-
    HereString, // <<<
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Redir {
    pub fd: Option<i32>,
    pub fd_var: Option<String>,
    pub op: RedirOp,
    pub target: Word,
    /// heredoc body, filled in when the parser reaches the next newline
    pub heredoc: Option<Arc<OnceLock<Word>>>,
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Assign {
    pub name: String,
    pub index: Option<Word>,
    pub append: bool,
    pub value: AssignValue,
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub enum AssignValue {
    Scalar(Word),
    Array(Vec<Word>),
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Command {
    Simple(SimpleCmd),
    Compound(Compound, Vec<Redir>),
    FuncDef(String, Arc<Command>, Arc<str>),
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct SimpleCmd {
    pub assigns: Vec<Assign>,
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
    pub line: usize,
    /// for declaration builtins (local/declare/export/readonly/typeset): word index -> assignment
    pub decl_assigns: Vec<(usize, Assign)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CaseTerm {
    Break,       // ;;
    Fallthrough, // ;&
    Continue,    // ;;&
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Compound {
    Brace(Program),
    Subshell(Program),
    If(Vec<(Program, Program)>, Option<Program>),
    For(String, Option<Vec<Word>>, Program),
    /// init, cond, step, body, line of `for` (for error messages and $LINENO)
    ArithFor(Word, Word, Word, Program, usize),
    While(Program, Program, bool /* until */),
    Case(Word, Vec<(Vec<Word>, Program, CaseTerm)>),
    /// `[[ ]]` and its line
    Cond(CondExpr, usize),
    /// `(( ))` and its line
    Arith(Word, usize),
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub enum CondExpr {
    And(Box<CondExpr>, Box<CondExpr>),
    Or(Box<CondExpr>, Box<CondExpr>),
    Not(Box<CondExpr>),
    Unary(String, Word),
    Binary(String, Word, Word),
    Word(Word),
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Pipeline {
    pub negate: bool,
    pub cmds: Vec<Arc<Command>>,
    /// `time` / `time -p` in front of the pipeline: Some(posix_format)
    pub time: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AndOrOp {
    And,
    Or,
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(AndOrOp, Pipeline)>,
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ListItem {
    pub cmd: Arc<AndOr>,
    pub background: bool,
    /// True when terminated by a newline or EOF (Bash top-level error recovery boundary).
    pub nl_after: bool,
}

#[derive(Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Program {
    pub items: Vec<ListItem>,
}
