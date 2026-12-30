//! Direct Rust-subset frontend: source text to [`ModuleIr`], with no `cargo`, no LLVM and
//! no external crates.
//!
//! The pipeline is a hand written lexer, a recursive-descent parser producing a small AST,
//! and a single lowering pass that emits `UirInst`s straight into the backend's `repr(C)`
//! layout. There is no intermediate SSA form to convert: every variable owns one virtual
//! register for the whole function, so an assignment re-targets its home slot and loop
//! carried values need no phi node.
//!
//! Supported subset:
//!
//! - `extern "C" { fn foo(a: i64) -> i64; }` declarations,
//! - `pub fn` / `fn` definitions with 0..4 `i64`-shaped parameters,
//! - `let`, `let mut`, plain and compound assignment (`+=`, `-=`, `*=`, `/=`, `%=`, `&=`,
//!   `|=`, `^=`, `<<=`, `>>=`),
//! - `||`, `&&` (short-circuit), `|`, `^`, `&`, `==`, `!=`, `<`, `<=`, `>`, `>=`, `<<`,
//!   `>>`, `+`, `-`, `*`, `/`, `%`, unary `-` and `!`, parentheses, decimal and `0x` hex
//!   literals (with optional `i64`/`u32`/`usize` style suffixes), calls `f(a, b)`,
//! - `if` / `else if` / `else` as a statement and as a trailing expression, `while`,
//!   `return`, `break`, `continue`, and trailing-expression returns,
//! - stack arrays: `let mut buf = [0i64; 8];`, `buf[i] = v;`, `let y = buf[i];` lowered to
//!   `Alloca` + `Add(base, i * 8)` + `Store64` / `Load64`.
//!
//! Values are 64-bit words throughout: `i64`, `i32`, `u64`, `usize`, `bool` and friends are
//! accepted in signatures and all lower to the same word. A function keeps
//! `vreg_count <= 240` and `label_count <= 240` so the assembly register allocator's frame
//! budget stays comfortable.

#![allow(dead_code)]

use std::collections::HashMap;

use crate::abi::{UirInst, UirOp, FUNC_EXPORT, FUNC_EXTERN, VREG_NONE};
use crate::{FuncIr, ModuleIr};

/// Virtual registers a single function may use; keeps the emitted frame small.
const MAX_VREGS: u32 = 240;
/// Basic-block labels a single function may define.
const MAX_LABELS: u32 = 240;
/// Parameters the Win64 / AAPCS64 register calling convention can pass inline.
const MAX_PARAMS: usize = 4;
/// Stack bytes a function may request through `alloca`.
const MAX_LOCAL_BYTES: u32 = 8192;
/// Elements a `[v; n]` stack array may declare.
const MAX_ARRAY_LEN: i64 = 256;

/// Compiles the supported Rust subset into `.uir` module IR.
pub fn compile_rust_source(source: &str) -> Result<ModuleIr, String> {
    let source = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let tokens = lex(source)?;
    let program = Grammar::new(tokens).parse_program()?;
    lower_program(&program)
}

// ---------------------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Int(i64),
    Str(String),
    P(&'static str),
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: u32,
}

/// Punctuation, longest first so `<<=` wins over `<<` and `<`.
const PUNCT: &[&str] = &[
    "<<=", ">>=", "==", "!=", "<=", ">=", "<<", ">>", "&&", "||", "+=", "-=", "*=", "/=", "%=",
    "&=", "|=", "^=", "->", "=>", "::", "+", "-", "*", "/", "%", "&", "|", "^", "!", "<", ">", "(",
    ")", "{", "}", "[", "]", ",", ";", "=", ":", ".", "~",
];

fn lex(source: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1u32;

    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Comments.
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            loop {
                if i + 1 >= chars.len() {
                    return Err(format!("line {line}: unterminated block comment"));
                }
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    break;
                }
                if chars[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            continue;
        }
        // Attributes are ignored (`#[inline]`, `#[no_mangle]`, ...).
        if c == '#' {
            let mut depth = 0i32;
            while i < chars.len() {
                match chars[i] {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth <= 0 {
                            i += 1;
                            break;
                        }
                    }
                    '\n' => line += 1,
                    _ => {}
                }
                i += 1;
            }
            continue;
        }
        // String literals only appear in `extern "C"`; the payload is irrelevant.
        if c == '"' {
            let start_line = line;
            i += 1;
            let mut text = String::new();
            loop {
                if i >= chars.len() {
                    return Err(format!("line {start_line}: unterminated string literal"));
                }
                match chars[i] {
                    '\\' => {
                        i += 2;
                        continue;
                    }
                    '"' => {
                        i += 1;
                        break;
                    }
                    '\n' => return Err(format!("line {start_line}: unterminated string literal")),
                    other => text.push(other),
                }
                i += 1;
            }
            out.push(Token {
                tok: Tok::Str(text),
                line: start_line,
            });
            continue;
        }
        if c == '\'' {
            return Err(format!(
                "line {line}: character literals are not supported (use a numeric literal)"
            ));
        }
        if c.is_ascii_digit() {
            let start = i;
            if c == '0' && i + 1 < chars.len() && (chars[i + 1] == 'x' || chars[i + 1] == 'X') {
                i += 2;
                while i < chars.len() && (chars[i].is_ascii_hexdigit() || chars[i] == '_') {
                    i += 1;
                }
            } else {
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
            }
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            let value = parse_int_literal(&text).map_err(|e| format!("line {line}: {e}"))?;
            out.push(Token {
                tok: Tok::Int(value),
                line,
            });
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            out.push(Token {
                tok: Tok::Ident(text),
                line,
            });
            continue;
        }
        let mut matched = None;
        for candidate in PUNCT {
            let mut fits = true;
            for (offset, want) in candidate.chars().enumerate() {
                if chars.get(i + offset) != Some(&want) {
                    fits = false;
                    break;
                }
            }
            if fits {
                matched = Some(*candidate);
                break;
            }
        }
        match matched {
            Some(p) => {
                i += p.chars().count();
                out.push(Token { tok: Tok::P(p), line });
            }
            None => return Err(format!("line {line}: unexpected character '{c}'")),
        }
    }

    Ok(out)
}

/// Parses a decimal or `0x` hexadecimal literal, dropping a `i64`/`usize`/... suffix.
/// Hexadecimal literals wrap into `i64` so 64-bit bit patterns such as `0xcbf29ce484222325`
/// can be written literally.
fn parse_int_literal(text: &str) -> Result<i64, String> {
    let (radix, body) = if text.starts_with("0x") || text.starts_with("0X") {
        (16u32, &text[2..])
    } else {
        (10u32, text)
    };
    let digits: String = body
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() && (*c == '_' || c.to_digit(radix).is_some()))
        .filter(|c| *c != '_')
        .collect();
    if digits.is_empty() {
        return Err(format!("invalid integer literal '{text}'"));
    }
    let value = u64::from_str_radix(&digits, radix)
        .map_err(|_| format!("integer literal '{text}' is out of range"))?;
    Ok(value as i64)
}

// ---------------------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetKind {
    Unit,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinOp {
    LogicAnd,
    LogicOr,
    BitOr,
    BitXor,
    BitAnd,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Shl,
    Shr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Debug)]
enum Expr {
    Int(i64),
    Var(String),
    Call(String, Vec<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Index(String, Box<Expr>),
    If {
        cond: Box<Expr>,
        then: Vec<Stmt>,
        els: Option<Vec<Stmt>>,
    },
}

#[derive(Clone, Debug)]
enum Stmt {
    Let {
        name: String,
        value: Expr,
    },
    LetArray {
        name: String,
        item: Expr,
        len: i64,
    },
    Assign {
        name: String,
        op: Option<BinOp>,
        value: Expr,
    },
    IndexAssign {
        name: String,
        index: Expr,
        value: Expr,
    },
    Expr(Expr),
    Tail(Expr),
    Return(Option<Expr>),
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    Block(Vec<Stmt>),
    Break,
    Continue,
}

#[derive(Clone, Debug)]
struct FuncDecl {
    name: String,
    params: Vec<String>,
    ret: RetKind,
    body: Vec<Stmt>,
    is_pub: bool,
    is_extern: bool,
}

#[derive(Clone, Debug, Default)]
struct Program {
    funcs: Vec<FuncDecl>,
}

// ---------------------------------------------------------------------------------------
// Recursive-descent parser
// ---------------------------------------------------------------------------------------

struct Grammar {
    tokens: Vec<Token>,
    pos: usize,
}

impl Grammar {
    fn new(tokens: Vec<Token>) -> Self {
        Grammar { tokens, pos: 0 }
    }

    fn line(&self) -> u32 {
        self.tokens
            .get(self.pos)
            .or_else(|| self.tokens.last())
            .map(|t| t.line)
            .unwrap_or(1)
    }

    fn peek(&self) -> &Tok {
        self.tokens
            .get(self.pos)
            .map(|t| &t.tok)
            .unwrap_or(&Tok::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Tok {
        self.tokens
            .get(self.pos + offset)
            .map(|t| &t.tok)
            .unwrap_or(&Tok::Eof)
    }

    fn at_end(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn bump(&mut self) -> Tok {
        let tok = self.peek().clone();
        if !matches!(tok, Tok::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn check_p(&self, want: &str) -> bool {
        matches!(self.peek(), Tok::P(p) if *p == want)
    }

    fn eat_p(&mut self, want: &str) -> bool {
        if self.check_p(want) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn check_word(&self, want: &str) -> bool {
        matches!(self.peek(), Tok::Ident(name) if name == want)
    }

    fn eat_word(&mut self, want: &str) -> bool {
        if self.check_word(want) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_p(&mut self, want: &str) -> Result<(), String> {
        if self.eat_p(want) {
            return Ok(());
        }
        Err(format!(
            "line {}: expected '{want}', found {}",
            self.line(),
            describe(self.peek())
        ))
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        match self.peek().clone() {
            Tok::Ident(name) => {
                self.pos += 1;
                Ok(name)
            }
            other => Err(format!(
                "line {}: expected an identifier, found {}",
                self.line(),
                describe(&other)
            )),
        }
    }

    fn parse_program(&mut self) -> Result<Program, String> {
        let mut program = Program::default();
        while !self.at_end() {
            if self.eat_p(";") {
                continue;
            }
            let is_pub = self.eat_word("pub");
            if self.eat_word("extern") {
                if let Tok::Str(_) = self.peek() {
                    self.pos += 1;
                }
                if self.eat_p("{") {
                    while !self.eat_p("}") {
                        if self.at_end() {
                            return Err(format!(
                                "line {}: unterminated `extern` block",
                                self.line()
                            ));
                        }
                        if self.eat_p(";") {
                            continue;
                        }
                        let inner_pub = self.eat_word("pub");
                        program
                            .funcs
                            .push(self.parse_fn(true, is_pub || inner_pub)?);
                    }
                    continue;
                }
                program.funcs.push(self.parse_fn(true, is_pub)?);
                continue;
            }
            if self.eat_word("const") || self.eat_word("static") {
                return Err(format!(
                    "line {}: module-level `const`/`static` items are not supported; \
                     put the value in a function body",
                    self.line()
                ));
            }
            program.funcs.push(self.parse_fn(false, is_pub)?);
        }
        if program.funcs.is_empty() {
            return Err("no functions found in the source".to_string());
        }
        Ok(program)
    }

    fn parse_fn(&mut self, is_extern: bool, is_pub: bool) -> Result<FuncDecl, String> {
        if !self.eat_word("fn") {
            return Err(format!(
                "line {}: expected `fn`, found {}",
                self.line(),
                describe(self.peek())
            ));
        }
        let name = self.expect_ident()?;
        self.expect_p("(")?;
        let mut params = Vec::new();
        while !self.check_p(")") {
            let _ = self.eat_word("mut");
            let param = self.expect_ident()?;
            if self.eat_p(":") {
                self.parse_type()?;
            }
            params.push(param);
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p(")")?;
        if params.len() > MAX_PARAMS {
            return Err(format!(
                "line {}: `{name}` has {} parameters; the backend passes at most {MAX_PARAMS}",
                self.line(),
                params.len()
            ));
        }
        let mut ret = RetKind::Unit;
        if self.eat_p("->") {
            ret = self.parse_type()?;
        }
        if is_extern || self.check_p(";") {
            self.expect_p(";")?;
            return Ok(FuncDecl {
                name,
                params,
                ret,
                body: Vec::new(),
                is_pub,
                is_extern: true,
            });
        }
        let body = self.parse_block()?;
        Ok(FuncDecl {
            name,
            params,
            ret,
            body,
            is_pub,
            is_extern: false,
        })
    }

    fn parse_type(&mut self) -> Result<RetKind, String> {
        while self.eat_p("&") || self.eat_p("*") {
            let _ = self.eat_word("mut");
            let _ = self.eat_word("const");
        }
        if self.check_p("(") {
            self.expect_p("(")?;
            self.expect_p(")")?;
            return Ok(RetKind::Unit);
        }
        let name = self.expect_ident()?;
        Ok(match name.as_str() {
            "i64" | "i32" | "i16" | "i8" | "u64" | "u32" | "u16" | "u8" | "usize" | "isize"
            | "bool" => RetKind::Value,
            "Self" => return Err("`Self` is not supported".to_string()),
            other => {
                return Err(format!(
                    "line {}: unsupported type '{other}'; the frontend lowers 64-bit words only",
                    self.line()
                ))
            }
        })
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect_p("{")?;
        let mut stmts = Vec::new();
        while !self.check_p("}") {
            if self.at_end() {
                return Err(format!("line {}: unterminated block", self.line()));
            }
            if self.eat_p(";") {
                continue;
            }
            let stmt = self.parse_stmt()?;
            stmts.push(stmt);
        }
        self.expect_p("}")?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        if self.eat_word("let") {
            return self.parse_let();
        }
        if self.check_word("if") {
            let expr = self.parse_if_expr()?;
            return Ok(if self.eat_p(";") {
                Stmt::Expr(expr)
            } else {
                Stmt::Tail(expr)
            });
        }
        if self.eat_word("while") {
            let cond = self.parse_expr()?;
            let body = self.parse_block()?;
            return Ok(Stmt::While { cond, body });
        }
        if self.eat_word("return") {
            if self.eat_p(";") {
                return Ok(Stmt::Return(None));
            }
            let value = self.parse_expr()?;
            self.expect_p(";")?;
            return Ok(Stmt::Return(Some(value)));
        }
        if self.eat_word("break") {
            self.expect_p(";")?;
            return Ok(Stmt::Break);
        }
        if self.eat_word("continue") {
            self.expect_p(";")?;
            return Ok(Stmt::Continue);
        }
        if self.check_word("loop") || self.check_word("for") || self.check_word("match") {
            return Err(format!(
                "line {}: `loop`/`for`/`match` are outside the mini frontend; use `while`",
                self.line()
            ));
        }
        if self.check_p("{") {
            let block = self.parse_block()?;
            return Ok(Stmt::Block(block));
        }
        if let Some(assign) = self.try_assignment()? {
            return Ok(assign);
        }
        let expr = self.parse_expr()?;
        Ok(if self.eat_p(";") {
            Stmt::Expr(expr)
        } else {
            Stmt::Tail(expr)
        })
    }

    fn parse_let(&mut self) -> Result<Stmt, String> {
        let _ = self.eat_word("mut");
        let name = self.expect_ident()?;
        if self.eat_p(":") {
            self.parse_type()?;
        }
        self.expect_p("=")?;
        if self.check_p("[") {
            self.expect_p("[")?;
            let item = self.parse_expr()?;
            self.expect_p(";")?;
            let len = match self.bump() {
                Tok::Int(value) => value,
                other => {
                    return Err(format!(
                        "line {}: array length must be an integer literal, found {}",
                        self.line(),
                        describe(&other)
                    ))
                }
            };
            self.expect_p("]")?;
            self.expect_p(";")?;
            if len <= 0 || len > MAX_ARRAY_LEN {
                return Err(format!(
                    "line {}: array length {len} is outside 1..={MAX_ARRAY_LEN}",
                    self.line()
                ));
            }
            return Ok(Stmt::LetArray { name, item, len });
        }
        let value = self.parse_expr()?;
        self.expect_p(";")?;
        Ok(Stmt::Let { name, value })
    }

    /// Recognises `name = ...`, `name += ...` and `name[index] = ...` before falling back to
    /// expression statements (`name(...)` calls).
    fn try_assignment(&mut self) -> Result<Option<Stmt>, String> {
        let Tok::Ident(name) = self.peek().clone() else {
            return Ok(None);
        };
        let compound = match self.peek_at(1) {
            Tok::P(p) => compound_binop(p),
            _ => None,
        };
        if let Some(op) = compound {
            self.pos += 2;
            let value = self.parse_expr()?;
            self.expect_p(";")?;
            return Ok(Some(Stmt::Assign {
                name,
                op: Some(op),
                value,
            }));
        }
        if matches!(self.peek_at(1), Tok::P("=")) {
            self.pos += 2;
            let value = self.parse_expr()?;
            self.expect_p(";")?;
            return Ok(Some(Stmt::Assign {
                name,
                op: None,
                value,
            }));
        }
        if matches!(self.peek_at(1), Tok::P("[")) {
            // Look ahead past the balanced brackets for an `=` sign.
            let mut depth = 0i32;
            let mut offset = 1usize;
            let mut close = None;
            loop {
                match self.peek_at(offset) {
                    Tok::Eof => break,
                    Tok::P("[") => depth += 1,
                    Tok::P("]") => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(offset);
                            break;
                        }
                    }
                    _ => {}
                }
                offset += 1;
            }
            if let Some(close) = close {
                if matches!(self.peek_at(close + 1), Tok::P("=")) {
                    self.pos += 1;
                    self.expect_p("[")?;
                    let index = self.parse_expr()?;
                    self.expect_p("]")?;
                    self.expect_p("=")?;
                    let value = self.parse_expr()?;
                    self.expect_p(";")?;
                    return Ok(Some(Stmt::IndexAssign {
                        name,
                        index,
                        value,
                    }));
                }
            }
        }
        Ok(None)
    }

    fn parse_if_expr(&mut self) -> Result<Expr, String> {
        if !self.eat_word("if") {
            return Err(format!("line {}: expected `if`", self.line()));
        }
        let cond = self.parse_expr()?;
        let then = self.parse_block()?;
        let mut els = None;
        if self.eat_word("else") {
            if self.check_word("if") {
                els = Some(vec![Stmt::Tail(self.parse_if_expr()?)]);
            } else if self.check_p("{") {
                els = Some(self.parse_block()?);
            } else {
                return Err(format!(
                    "line {}: expected `if` or a block after `else`",
                    self.line()
                ));
            }
        }
        Ok(Expr::If {
            cond: Box::new(cond),
            then,
            els,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_binary(0)
    }

    fn parse_binary(&mut self, min_precedence: u8) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            let Some((precedence, op)) = binary_op(self.peek()) else {
                break;
            };
            if precedence < min_precedence {
                break;
            }
            self.pos += 1;
            let rhs = self.parse_binary(precedence + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat_p("-") {
            return Ok(Expr::Unary(UnOp::Neg, Box::new(self.parse_unary()?)));
        }
        if self.eat_p("!") {
            return Ok(Expr::Unary(UnOp::Not, Box::new(self.parse_unary()?)));
        }
        if self.check_p("&") || self.check_p("*") {
            return Err(format!(
                "line {}: references and raw pointer dereferences are not supported; \
                 use a stack array (`let mut buf = [0i64; n];`)",
                self.line()
            ));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.check_p("(") {
                let Expr::Var(name) = expr else {
                    return Err(format!(
                        "line {}: only direct function calls are supported",
                        self.line()
                    ));
                };
                self.expect_p("(")?;
                let mut args = Vec::new();
                while !self.check_p(")") {
                    args.push(self.parse_expr()?);
                    if !self.eat_p(",") {
                        break;
                    }
                }
                self.expect_p(")")?;
                if args.len() > MAX_PARAMS {
                    return Err(format!(
                        "line {}: `{name}` is called with {} arguments; the backend supports at most {MAX_PARAMS}",
                        self.line(),
                        args.len()
                    ));
                }
                expr = Expr::Call(name, args);
                continue;
            }
            if self.check_p("[") {
                let Expr::Var(name) = expr else {
                    return Err(format!(
                        "line {}: indexing needs a named stack array",
                        self.line()
                    ));
                };
                self.expect_p("[")?;
                let index = self.parse_expr()?;
                self.expect_p("]")?;
                expr = Expr::Index(name, Box::new(index));
                continue;
            }
            if self.check_p(".") {
                return Err(format!(
                    "line {}: field access is outside the mini frontend",
                    self.line()
                ));
            }
            break;
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.peek().clone() {
            Tok::Int(value) => {
                self.pos += 1;
                Ok(Expr::Int(value))
            }
            Tok::Ident(name) if name == "if" => self.parse_if_expr(),
            Tok::Ident(name) if name == "true" => {
                self.pos += 1;
                Ok(Expr::Int(1))
            }
            Tok::Ident(name) if name == "false" => {
                self.pos += 1;
                Ok(Expr::Int(0))
            }
            Tok::Ident(name) => {
                self.pos += 1;
                Ok(Expr::Var(name))
            }
            Tok::P("(") => {
                self.pos += 1;
                let inner = self.parse_expr()?;
                self.expect_p(")")?;
                Ok(inner)
            }
            other => Err(format!(
                "line {}: expected an expression, found {}",
                self.line(),
                describe(&other)
            )),
        }
    }
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Ident(name) => format!("`{name}`"),
        Tok::Int(value) => format!("`{value}`"),
        Tok::Str(_) => "a string literal".to_string(),
        Tok::P(p) => format!("`{p}`"),
        Tok::Eof => "end of input".to_string(),
    }
}

fn compound_binop(punct: &str) -> Option<BinOp> {
    Some(match punct {
        "+=" => BinOp::Add,
        "-=" => BinOp::Sub,
        "*=" => BinOp::Mul,
        "/=" => BinOp::Div,
        "%=" => BinOp::Rem,
        "&=" => BinOp::BitAnd,
        "|=" => BinOp::BitOr,
        "^=" => BinOp::BitXor,
        "<<=" => BinOp::Shl,
        ">>=" => BinOp::Shr,
        _ => return None,
    })
}

fn binary_op(tok: &Tok) -> Option<(u8, BinOp)> {
    let Tok::P(p) = tok else { return None };
    Some(match *p {
        "||" => (1, BinOp::LogicOr),
        "&&" => (2, BinOp::LogicAnd),
        "|" => (3, BinOp::BitOr),
        "^" => (4, BinOp::BitXor),
        "&" => (5, BinOp::BitAnd),
        "==" => (6, BinOp::Eq),
        "!=" => (6, BinOp::Ne),
        "<" => (7, BinOp::Lt),
        "<=" => (7, BinOp::Le),
        ">" => (7, BinOp::Gt),
        ">=" => (7, BinOp::Ge),
        "<<" => (8, BinOp::Shl),
        ">>" => (8, BinOp::Shr),
        "+" => (9, BinOp::Add),
        "-" => (9, BinOp::Sub),
        "*" => (10, BinOp::Mul),
        "/" => (10, BinOp::Div),
        "%" => (10, BinOp::Rem),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------
// Direct lowering to ModuleIr
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Local {
    Scalar(u16),
    Array { base: u16, len: i64 },
}

fn inst(op: UirOp, dst: u16, src1: u16, src2: u16) -> UirInst {
    UirInst {
        op: op as u8,
        flags: 0,
        dst,
        src1,
        src2,
        src3: VREG_NONE,
        src4: VREG_NONE,
        aux: 0,
        imm: 0,
        reserved: 0,
    }
}

fn inst_imm(op: UirOp, dst: u16, imm: i64) -> UirInst {
    UirInst {
        imm,
        ..inst(op, dst, VREG_NONE, VREG_NONE)
    }
}

fn binop_uir(op: BinOp) -> Option<UirOp> {
    Some(match op {
        BinOp::Add => UirOp::Add,
        BinOp::Sub => UirOp::Sub,
        BinOp::Mul => UirOp::Mul,
        BinOp::Div => UirOp::SDiv,
        BinOp::Rem => UirOp::SRem,
        BinOp::BitAnd => UirOp::And,
        BinOp::BitOr => UirOp::Or,
        BinOp::BitXor => UirOp::Xor,
        BinOp::Shl => UirOp::Shl,
        BinOp::Shr => UirOp::Sar,
        BinOp::Eq => UirOp::CmpEq,
        BinOp::Ne => UirOp::CmpNe,
        BinOp::Lt => UirOp::CmpLt,
        BinOp::Le => UirOp::CmpLe,
        BinOp::Gt => UirOp::CmpGt,
        BinOp::Ge => UirOp::CmpGe,
        BinOp::LogicAnd | BinOp::LogicOr => return None,
    })
}

struct Lowerer<'a> {
    name: &'a str,
    insts: Vec<UirInst>,
    vreg_count: u32,
    label_count: u32,
    local_bytes: u32,
    scopes: HashMap<String, Local>,
    indices: &'a HashMap<String, u32>,
    loops: Vec<(u32, u32)>,
}

impl<'a> Lowerer<'a> {
    fn new(name: &'a str, indices: &'a HashMap<String, u32>) -> Self {
        Lowerer {
            name,
            insts: Vec::new(),
            vreg_count: 0,
            label_count: 0,
            local_bytes: 0,
            scopes: HashMap::new(),
            indices,
            loops: Vec::new(),
        }
    }

    fn error(&self, message: impl std::fmt::Display) -> String {
        format!("function '{}': {message}", self.name)
    }

    fn new_vreg(&mut self) -> Result<u16, String> {
        if self.vreg_count >= MAX_VREGS {
            return Err(self.error(format!(
                "needs more than {MAX_VREGS} virtual registers; split the expression"
            )));
        }
        let vreg = self.vreg_count as u16;
        self.vreg_count += 1;
        Ok(vreg)
    }

    fn new_label(&mut self) -> Result<u32, String> {
        if self.label_count >= MAX_LABELS {
            return Err(self.error(format!(
                "needs more than {MAX_LABELS} labels; reduce the nesting depth"
            )));
        }
        let label = self.label_count;
        self.label_count += 1;
        Ok(label)
    }

    fn emit(&mut self, instruction: UirInst) {
        for operand in [
            instruction.dst,
            instruction.src1,
            instruction.src2,
            instruction.src3,
            instruction.src4,
        ] {
            if operand != VREG_NONE && operand as u32 + 1 > self.vreg_count {
                self.vreg_count = operand as u32 + 1;
            }
        }
        self.insts.push(instruction);
    }

    fn emit_label(&mut self, label: u32) {
        self.emit(inst_imm(UirOp::Label, VREG_NONE, label as i64));
    }

    fn emit_jmp(&mut self, label: u32) {
        self.emit(inst_imm(UirOp::Jmp, VREG_NONE, label as i64));
    }

    fn emit_br_if(&mut self, cond: u16, if_true: u32, if_false: u32) {
        let packed = (if_true as u64 | ((if_false as u64) << 32)) as i64;
        self.emit(UirInst {
            op: UirOp::BrIf as u8,
            flags: 0,
            dst: VREG_NONE,
            src1: cond,
            src2: VREG_NONE,
            src3: VREG_NONE,
            src4: VREG_NONE,
            aux: 0,
            imm: packed,
            reserved: 0,
        });
    }

    fn const_i64(&mut self, value: i64) -> Result<u16, String> {
        let vreg = self.new_vreg()?;
        self.emit(inst_imm(UirOp::ConstI64, vreg, value));
        Ok(vreg)
    }

    fn lookup(&self, name: &str) -> Result<Local, String> {
        self.scopes
            .get(name)
            .copied()
            .ok_or_else(|| self.error(format!("`{name}` is not a declared variable")))
    }

    fn scalar(&self, name: &str) -> Result<u16, String> {
        match self.lookup(name)? {
            Local::Scalar(vreg) => Ok(vreg),
            Local::Array { .. } => Err(self.error(format!(
                "`{name}` is a stack array; index it instead of using it as a value"
            ))),
        }
    }

    fn array_address(&mut self, name: &str, index: &Expr) -> Result<u16, String> {
        let Local::Array { base, .. } = self.lookup(name)? else {
            return Err(self.error(format!("`{name}` is not a stack array")));
        };
        let element = self.expr(index)?;
        let three = self.const_i64(3)?;
        let scaled = self.new_vreg()?;
        self.emit(inst(UirOp::Shl, scaled, element, three));
        let address = self.new_vreg()?;
        self.emit(inst(UirOp::Add, address, base, scaled));
        Ok(address)
    }

    fn block(&mut self, stmts: &[Stmt]) -> Result<Option<u16>, String> {
        for (position, stmt) in stmts.iter().enumerate() {
            if position + 1 == stmts.len() {
                if let Stmt::Tail(expr) = stmt {
                    return Ok(Some(self.expr(expr)?));
                }
            }
            self.stmt(stmt)?;
        }
        Ok(None)
    }

    /// Runs `body` with a nested binding scope: `let`s declared inside a block, loop body or
    /// `if` arm disappear again afterwards, exactly like Rust shadowing.
    fn nested_block(&mut self, stmts: &[Stmt]) -> Result<Option<u16>, String> {
        let saved = self.scopes.clone();
        let value = self.block(stmts);
        self.scopes = saved;
        value
    }

    fn stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::Let { name, value } => {
                let slot = match value {
                    Expr::Var(source) => {
                        let from = self.scalar(source)?;
                        let to = self.new_vreg()?;
                        self.emit(inst(UirOp::Mov, to, from, VREG_NONE));
                        to
                    }
                    _ => self.expr(value)?,
                };
                self.scopes.insert(name.clone(), Local::Scalar(slot));
                Ok(())
            }
            Stmt::LetArray { name, item, len } => {
                let bytes = (*len as u32) * 8;
                let offset = self.local_bytes;
                if offset + bytes > MAX_LOCAL_BYTES {
                    return Err(self.error(format!(
                        "stack arrays need {} bytes, above the {MAX_LOCAL_BYTES} byte budget",
                        offset + bytes
                    )));
                }
                self.local_bytes = offset + bytes;
                let base = self.new_vreg()?;
                let mut alloca = inst_imm(UirOp::Alloca, base, offset as i64);
                alloca.aux = bytes;
                self.emit(alloca);
                let item_vreg = self.expr(item)?;
                for element in 0..*len {
                    let mut store = inst(UirOp::Store64, VREG_NONE, base, item_vreg);
                    store.imm = element * 8;
                    self.emit(store);
                }
                self.scopes.insert(
                    name.clone(),
                    Local::Array {
                        base,
                        len: *len,
                    },
                );
                Ok(())
            }
            Stmt::Assign { name, op, value } => {
                let target = self.scalar(name)?;
                let from = self.expr(value)?;
                match op {
                    None => {
                        if target != from {
                            self.emit(inst(UirOp::Mov, target, from, VREG_NONE));
                        }
                    }
                    Some(op) => {
                        let uir = binop_uir(*op)
                            .ok_or_else(|| self.error("short-circuit operators cannot be compound"))?;
                        self.emit(inst(uir, target, target, from));
                    }
                }
                Ok(())
            }
            Stmt::IndexAssign { name, index, value } => {
                let address = self.array_address(name, index)?;
                let stored = self.expr(value)?;
                self.emit(inst(UirOp::Store64, VREG_NONE, address, stored));
                Ok(())
            }
            Stmt::Expr(Expr::If { cond, then, els }) => {
                self.if_stmt(cond, then, els.as_deref())
            }
            Stmt::Expr(expr) => {
                let _ = self.expr(expr)?;
                Ok(())
            }
            Stmt::Tail(expr) => {
                let _ = self.expr(expr)?;
                Ok(())
            }
            Stmt::Return(value) => {
                match value {
                    Some(expr) => {
                        let result = self.expr(expr)?;
                        let mut ret = inst(UirOp::Ret, VREG_NONE, result, VREG_NONE);
                        ret.aux = 1;
                        self.emit(ret);
                    }
                    None => self.emit(inst(UirOp::Ret, VREG_NONE, VREG_NONE, VREG_NONE)),
                }
                Ok(())
            }
            Stmt::While { cond, body } => {
                let head = self.new_label()?;
                let body_label = self.new_label()?;
                let exit = self.new_label()?;
                self.emit_label(head);
                let test = self.expr(cond)?;
                self.emit_br_if(test, body_label, exit);
                self.emit_label(body_label);
                self.loops.push((head, exit));
                let outcome = self.nested_block(body);
                self.loops.pop();
                outcome?;
                self.emit_jmp(head);
                self.emit_label(exit);
                Ok(())
            }
            Stmt::Block(block) => {
                self.nested_block(block)?;
                Ok(())
            }
            Stmt::Break => {
                let Some((_, exit)) = self.loops.last().copied() else {
                    return Err(self.error("`break` outside of a `while` loop"));
                };
                self.emit_jmp(exit);
                Ok(())
            }
            Stmt::Continue => {
                let Some((head, _)) = self.loops.last().copied() else {
                    return Err(self.error("`continue` outside of a `while` loop"));
                };
                self.emit_jmp(head);
                Ok(())
            }
        }
    }

    fn expr(&mut self, expr: &Expr) -> Result<u16, String> {
        match expr {
            Expr::Int(value) => self.const_i64(*value),
            Expr::Var(name) => self.scalar(name),
            Expr::Unary(UnOp::Neg, inner) => {
                let value = self.expr(inner)?;
                let dst = self.new_vreg()?;
                self.emit(inst(UirOp::Neg, dst, value, VREG_NONE));
                Ok(dst)
            }
            Expr::Unary(UnOp::Not, inner) => {
                // `!x` is `x == 0`, which is exact for 0/1 booleans and for any word.
                let value = self.expr(inner)?;
                let zero = self.const_i64(0)?;
                let dst = self.new_vreg()?;
                self.emit(inst(UirOp::CmpEq, dst, value, zero));
                Ok(dst)
            }
            Expr::Binary(BinOp::LogicAnd, lhs, rhs) => self.short_circuit(lhs, rhs, true),
            Expr::Binary(BinOp::LogicOr, lhs, rhs) => self.short_circuit(lhs, rhs, false),
            Expr::Binary(op, lhs, rhs) => {
                let left = self.expr(lhs)?;
                let right = self.expr(rhs)?;
                let uir = binop_uir(*op)
                    .ok_or_else(|| self.error(format!("operator {op:?} is not lowerable")))?;
                let dst = self.new_vreg()?;
                self.emit(inst(uir, dst, left, right));
                Ok(dst)
            }
            Expr::Index(name, index) => {
                let address = self.array_address(name, index)?;
                let dst = self.new_vreg()?;
                self.emit(inst(UirOp::Load64, dst, address, VREG_NONE));
                Ok(dst)
            }
            Expr::Call(name, args) => {
                let target = *self.indices.get(name).ok_or_else(|| {
                    self.error(format!("call to unknown function `{name}`"))
                })?;
                let mut operands = [VREG_NONE; 4];
                for (slot, arg) in operands.iter_mut().zip(args.iter()) {
                    *slot = self.expr(arg)?;
                }
                let dst = self.new_vreg()?;
                self.emit(UirInst {
                    op: UirOp::Call as u8,
                    flags: 0,
                    dst,
                    src1: operands[0],
                    src2: operands[1],
                    src3: operands[2],
                    src4: operands[3],
                    aux: args.len() as u32,
                    imm: target as i64,
                    reserved: 0,
                });
                Ok(dst)
            }
            Expr::If { cond, then, els } => self.if_expr(cond, then, els.as_deref()),
        }
    }

    fn short_circuit(&mut self, lhs: &Expr, rhs: &Expr, is_and: bool) -> Result<u16, String> {
        let dst = self.new_vreg()?;
        let zero = self.const_i64(0)?;
        self.emit(inst(UirOp::Mov, dst, zero, VREG_NONE));
        let rhs_label = self.new_label()?;
        let set_label = self.new_label()?;
        let end_label = self.new_label()?;

        let left = self.expr(lhs)?;
        if is_and {
            self.emit_br_if(left, rhs_label, end_label);
        } else {
            self.emit_br_if(left, set_label, rhs_label);
        }
        self.emit_label(rhs_label);
        let right = self.expr(rhs)?;
        self.emit_br_if(right, set_label, end_label);
        self.emit_label(set_label);
        let one = self.const_i64(1)?;
        self.emit(inst(UirOp::Mov, dst, one, VREG_NONE));
        self.emit_label(end_label);
        Ok(dst)
    }

    fn if_expr(
        &mut self,
        cond: &Expr,
        then: &[Stmt],
        els: Option<&[Stmt]>,
    ) -> Result<u16, String> {
        let dst = self.new_vreg()?;
        let zero = self.const_i64(0)?;
        self.emit(inst(UirOp::Mov, dst, zero, VREG_NONE));

        let then_label = self.new_label()?;
        let else_label = self.new_label()?;
        let end_label = self.new_label()?;

        let test = self.expr(cond)?;
        self.emit_br_if(test, then_label, else_label);

        self.emit_label(then_label);
        if let Some(value) = self.nested_block(then)? {
            self.emit(inst(UirOp::Mov, dst, value, VREG_NONE));
        }
        self.emit_jmp(end_label);

        self.emit_label(else_label);
        if let Some(els) = els {
            if let Some(value) = self.nested_block(els)? {
                self.emit(inst(UirOp::Mov, dst, value, VREG_NONE));
            }
        }
        self.emit_jmp(end_label);
        self.emit_label(end_label);
        Ok(dst)
    }

    /// `if` in statement position: no result register, arm values discarded.
    fn if_stmt(&mut self, cond: &Expr, then: &[Stmt], els: Option<&[Stmt]>) -> Result<(), String> {
        let then_label = self.new_label()?;
        let else_label = self.new_label()?;
        let end_label = self.new_label()?;

        let test = self.expr(cond)?;
        self.emit_br_if(test, then_label, else_label);

        self.emit_label(then_label);
        self.nested_block(then)?;
        self.emit_jmp(end_label);

        self.emit_label(else_label);
        if let Some(els) = els {
            self.nested_block(els)?;
        }
        self.emit_jmp(end_label);
        self.emit_label(end_label);
        Ok(())
    }

    fn ends_with_terminator(&self) -> bool {
        matches!(
            self.insts.last().map(|i| i.op),
            Some(op) if op == UirOp::Ret as u8 || op == UirOp::Jmp as u8 || op == UirOp::BrIf as u8
        )
    }
}

fn lower_program(program: &Program) -> Result<ModuleIr, String> {
    let mut indices = HashMap::new();
    for (index, func) in program.funcs.iter().enumerate() {
        if indices.insert(func.name.clone(), index as u32).is_some() {
            return Err(format!("function '{}' is defined twice", func.name));
        }
    }

    let mut funcs = Vec::with_capacity(program.funcs.len());
    for decl in &program.funcs {
        let mut flags = 0u32;
        if decl.is_pub {
            flags |= FUNC_EXPORT;
        }
        if decl.is_extern {
            flags |= FUNC_EXTERN;
            funcs.push(FuncIr {
                name: decl.name.clone(),
                insts: Vec::new(),
                vreg_count: 0,
                param_count: decl.params.len() as u32,
                local_bytes: 0,
                flags,
            });
            continue;
        }

        let mut lower = Lowerer::new(&decl.name, &indices);
        for (position, param) in decl.params.iter().enumerate() {
            let vreg = lower.new_vreg()?;
            lower.emit(inst_imm(UirOp::Param, vreg, position as i64));
            lower.scopes.insert(param.clone(), Local::Scalar(vreg));
        }

        let tail = lower.block(&decl.body)?;
        if !lower.ends_with_terminator() {
            match (decl.ret, tail) {
                (RetKind::Value, Some(value)) => {
                    let mut ret = inst(UirOp::Ret, VREG_NONE, value, VREG_NONE);
                    ret.aux = 1;
                    lower.emit(ret);
                }
                (RetKind::Value, None) => {
                    let zero = lower.const_i64(0)?;
                    let mut ret = inst(UirOp::Ret, VREG_NONE, zero, VREG_NONE);
                    ret.aux = 1;
                    lower.emit(ret);
                }
                (RetKind::Unit, _) => {
                    lower.emit(inst(UirOp::Ret, VREG_NONE, VREG_NONE, VREG_NONE));
                }
            }
        }

        funcs.push(FuncIr {
            name: decl.name.clone(),
            insts: lower.insts,
            vreg_count: lower.vreg_count,
            param_count: decl.params.len() as u32,
            local_bytes: lower.local_bytes,
            flags,
        });
    }

    Ok(prune_unused_externs(funcs))
}

/// Drops `extern` declarations that nothing calls.
///
/// The object writers turn every `FUNC_EXTERN` function into an undefined symbol, so an
/// unused declaration would make the link fail with `undefined symbol: ...`. A declaration
/// with no call site carries no runtime meaning, so it is removed and the remaining function
/// indices are remapped.
fn prune_unused_externs(funcs: Vec<FuncIr>) -> ModuleIr {
    let mut referenced = vec![false; funcs.len()];
    for func in &funcs {
        for inst in &func.insts {
            if inst.op == UirOp::Call as u8 && (inst.imm as usize) < funcs.len() {
                referenced[inst.imm as usize] = true;
            }
        }
    }
    let keep: Vec<bool> = funcs
        .iter()
        .enumerate()
        .map(|(index, func)| (func.flags & FUNC_EXTERN) == 0 || referenced[index])
        .collect();
    if keep.iter().all(|kept| *kept) {
        return ModuleIr { funcs };
    }

    let mut remap = vec![u32::MAX; funcs.len()];
    let mut next = 0u32;
    for (index, kept) in keep.iter().enumerate() {
        if *kept {
            remap[index] = next;
            next += 1;
        }
    }

    let mut kept_funcs = Vec::with_capacity(next as usize);
    for (index, mut func) in funcs.into_iter().enumerate() {
        if !keep[index] {
            continue;
        }
        for inst in &mut func.insts {
            if inst.op == UirOp::Call as u8 {
                let target = remap[inst.imm as usize];
                debug_assert!(target != u32::MAX, "a call target is always kept");
                inst.imm = target as i64;
            }
        }
        kept_funcs.push(func);
    }
    ModuleIr { funcs: kept_funcs }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::VREG_NONE;
    use std::collections::HashMap;

    /// Marker that turns a 64-bit word into a stack-frame address in the reference machine.
    const ALLOCA_TAG: u64 = 0xFFFF_0000_0000_0000;
    const ALLOCA_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

    /// Test-only reference interpreter. It implements exactly the semantics that
    /// `asm/emit_x64.S` and `asm/emit_arm64.S` must implement, so the frontend can be proven
    /// on real programs before the assembly emitters are available.
    struct Machine<'a> {
        module: &'a ModuleIr,
        steps: u64,
    }

    impl<'a> Machine<'a> {
        fn new(module: &'a ModuleIr) -> Self {
            Machine { module, steps: 0 }
        }

        fn run(&mut self, entry: &str, args: &[i64]) -> i64 {
            let index = self
                .module
                .funcs
                .iter()
                .position(|f| f.name == entry)
                .unwrap_or_else(|| panic!("no function named '{entry}'"));
            self.call(index, args)
        }

        fn call(&mut self, index: usize, args: &[i64]) -> i64 {
            let func = &self.module.funcs[index];
            assert_eq!(
                args.len(),
                func.param_count as usize,
                "arity mismatch calling '{}'",
                func.name
            );
            let insts = func.insts.clone();
            let mut regs = vec![0i64; (func.vreg_count as usize).max(1)];
            let mut frame = vec![0u8; (func.local_bytes as usize).max(8)];

            let mut labels: HashMap<u32, usize> = HashMap::new();
            for (pc, inst) in insts.iter().enumerate() {
                if inst.op == UirOp::Label as u8 {
                    labels.insert(inst.imm as u32, pc);
                }
            }

            let mut pc = 0usize;
            while pc < insts.len() {
                self.steps += 1;
                assert!(self.steps < 50_000_000, "reference interpreter ran too long");
                let inst = insts[pc];
                let s1 = if inst.src1 == VREG_NONE {
                    0
                } else {
                    regs[inst.src1 as usize]
                };
                let s2 = if inst.src2 == VREG_NONE {
                    0
                } else {
                    regs[inst.src2 as usize]
                };
                let dst = inst.dst as usize;

                match op_from_byte(inst.op) {
                    UirOp::Nop | UirOp::Label => {}
                    UirOp::ConstI64 => regs[dst] = inst.imm,
                    UirOp::Mov => regs[dst] = s1,
                    UirOp::Add => regs[dst] = s1.wrapping_add(s2),
                    UirOp::Sub => regs[dst] = s1.wrapping_sub(s2),
                    UirOp::Mul => regs[dst] = s1.wrapping_mul(s2),
                    UirOp::SDiv | UirOp::SRem => {
                        assert_ne!(s2, 0, "division by zero in '{}'", func.name);
                        assert!(
                            !(s1 == i64::MIN && s2 == -1),
                            "signed division overflow in '{}'",
                            func.name
                        );
                        regs[dst] = if inst.op == UirOp::SDiv as u8 {
                            s1 / s2
                        } else {
                            s1 % s2
                        };
                    }
                    UirOp::And => regs[dst] = s1 & s2,
                    UirOp::Or => regs[dst] = s1 | s2,
                    UirOp::Xor => regs[dst] = s1 ^ s2,
                    UirOp::Shl => regs[dst] = ((s1 as u64) << ((s2 as u64) & 63)) as i64,
                    UirOp::Shr => regs[dst] = ((s1 as u64) >> ((s2 as u64) & 63)) as i64,
                    UirOp::Sar => regs[dst] = s1 >> ((s2 as u64) & 63),
                    UirOp::CmpEq => regs[dst] = (s1 == s2) as i64,
                    UirOp::CmpNe => regs[dst] = (s1 != s2) as i64,
                    UirOp::CmpLt => regs[dst] = (s1 < s2) as i64,
                    UirOp::CmpLe => regs[dst] = (s1 <= s2) as i64,
                    UirOp::CmpGt => regs[dst] = (s1 > s2) as i64,
                    UirOp::CmpGe => regs[dst] = (s1 >= s2) as i64,
                    UirOp::Load64 => {
                        let at = frame_offset(s1, inst.imm, &func.name, frame.len());
                        let mut word = [0u8; 8];
                        word.copy_from_slice(&frame[at..at + 8]);
                        regs[dst] = i64::from_le_bytes(word);
                    }
                    UirOp::Store64 => {
                        let at = frame_offset(s1, inst.imm, &func.name, frame.len());
                        frame[at..at + 8].copy_from_slice(&s2.to_le_bytes());
                    }
                    UirOp::Alloca => {
                        let size = inst.aux as usize;
                        assert!(
                            inst.imm as usize + size <= frame.len(),
                            "alloca overflows the {} byte frame of '{}'",
                            frame.len(),
                            func.name
                        );
                        regs[dst] = (ALLOCA_TAG | inst.imm as u64) as i64;
                    }
                    UirOp::Jmp => {
                        pc = *labels.get(&(inst.imm as u32)).expect("undefined jmp label");
                        continue;
                    }
                    UirOp::BrIf => {
                        let bits = inst.imm as u64;
                        let target = if s1 != 0 {
                            bits & 0xFFFF_FFFF
                        } else {
                            (bits >> 32) & 0xFFFF_FFFF
                        };
                        pc = *labels.get(&(target as u32)).expect("undefined br_if label");
                        continue;
                    }
                    UirOp::Call => {
                        let operands = [inst.src1, inst.src2, inst.src3, inst.src4];
                        let call_args: Vec<i64> = operands
                            .iter()
                            .take(inst.aux as usize)
                            .map(|v| if *v == VREG_NONE { 0 } else { regs[*v as usize] })
                            .collect();
                        regs[dst] = self.call(inst.imm as usize, &call_args);
                    }
                    UirOp::Ret => return if inst.aux != 0 { s1 } else { 0 },
                    UirOp::Param => regs[dst] = args[inst.imm as usize],
                    UirOp::Neg => regs[dst] = s1.wrapping_neg(),
                    UirOp::Not => regs[dst] = (s1 == 0) as i64,
                }
                pc += 1;
            }
            0
        }
    }

    fn op_from_byte(raw: u8) -> UirOp {
        crate::parser::op_from_u8(raw).unwrap_or_else(|| panic!("bad opcode {raw}"))
    }

    fn frame_offset(address: i64, offset: i64, callee: &str, frame_len: usize) -> usize {
        assert!(
            (address as u64) & !ALLOCA_MASK == ALLOCA_TAG,
            "load/store through a non-stack address {address:#x} in '{callee}'"
        );
        let base = (address as u64 & ALLOCA_MASK) as usize;
        let at = base as i64 + offset;
        assert!(at >= 0, "negative stack offset in '{callee}'");
        let at = at as usize;
        assert!(
            at + 8 <= frame_len,
            "stack access at {at} exceeds the {frame_len} byte frame of '{callee}'"
        );
        at
    }

    fn compile(source: &str) -> ModuleIr {
        let module = compile_rust_source(source).unwrap_or_else(|e| panic!("frontend failed: {e}"));
        check_ir(&module);
        module
    }

    fn run(source: &str, entry: &str, args: &[i64]) -> i64 {
        let module = compile(source);
        Machine::new(&module).run(entry, args)
    }

    /// Structural invariants every module must satisfy for the assembly backend.
    fn check_ir(module: &ModuleIr) {
        for func in &module.funcs {
            assert!(func.vreg_count <= MAX_VREGS, "{}: vreg overflow", func.name);
            assert!(func.local_bytes <= MAX_LOCAL_BYTES, "{}: frame overflow", func.name);
            assert!(
                func.param_count as usize <= MAX_PARAMS,
                "{}: too many parameters",
                func.name
            );
            let mut labels = std::collections::BTreeSet::new();
            for inst in &func.insts {
                for operand in [inst.dst, inst.src1, inst.src2, inst.src3, inst.src4] {
                    assert!(
                        operand == VREG_NONE || (operand as u32) < func.vreg_count,
                        "{}: operand %{operand} outside vreg_count {}",
                        func.name,
                        func.vreg_count
                    );
                }
                if inst.op == UirOp::Label as u8 {
                    assert!(
                        inst.imm >= 0 && inst.imm < MAX_LABELS as i64,
                        "{}: label id {} outside 0..{MAX_LABELS}",
                        func.name,
                        inst.imm
                    );
                    assert!(labels.insert(inst.imm as u32), "{}: duplicate label", func.name);
                }
                if inst.op == UirOp::Call as u8 {
                    assert!(
                        (inst.imm as usize) < module.funcs.len(),
                        "{}: call target {} out of range",
                        func.name,
                        inst.imm
                    );
                    assert!(inst.aux <= MAX_PARAMS as u32, "{}: call arity", func.name);
                }
                if inst.op == UirOp::Ret as u8 {
                    assert!(inst.aux <= 1, "{}: ret aux must be a flag", func.name);
                }
            }
        }
    }

    #[test]
    fn recursive_fibonacci() {
        let source = r#"
            pub fn fib(n: i64) -> i64 {
                if n < 2 {
                    return n;
                }
                fib(n - 1) + fib(n - 2)
            }
            pub fn main() -> i64 { fib(20) }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("fib", &[10]), 55);
        assert_eq!(machine.run("fib", &[20]), 6765);
        assert_eq!(machine.run("main", &[]), 6765);
    }

    #[test]
    fn iterative_factorial_while_loop() {
        let source = r#"
            fn fact(n: i64) -> i64 {
                let mut acc = 1;
                let mut i = 2;
                while i <= n {
                    acc = acc * i;
                    i = i + 1;
                }
                acc
            }
            pub fn main() -> i64 { fact(20) }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("fact", &[0]), 1);
        assert_eq!(machine.run("fact", &[5]), 120);
        assert_eq!(machine.run("fact", &[20]), 2_432_902_008_176_640_000);
        assert_eq!(machine.run("main", &[]), 2_432_902_008_176_640_000);
    }

    #[test]
    fn euclid_gcd_uses_signed_remainder() {
        let source = r#"
            fn gcd(a: i64, b: i64) -> i64 {
                let mut x = a;
                let mut y = b;
                while y != 0 {
                    let t = y;
                    y = x % y;
                    x = t;
                }
                x
            }
            pub fn main() -> i64 { gcd(1071, 462) }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("gcd", &[1071, 462]), 21);
        assert_eq!(machine.run("gcd", &[270, 192]), 6);
        assert_eq!(machine.run("gcd", &[17, 5]), 1);
        assert_eq!(machine.run("main", &[]), 21);
    }

    #[test]
    fn fnv1a_with_hex_literals_and_wrapping_multiply() {
        let source = r#"
            fn fnv1a(n: i64) -> i64 {
                let mut h = 0xcbf29ce484222325;
                let mut i = 0;
                while i < n {
                    h = h ^ i;
                    h = h * 0x100000001b3;
                    i = i + 1;
                }
                h
            }
            pub fn main() -> i64 { fnv1a(1000) }
        "#;
        let expected = {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            let mut i: u64 = 0;
            while i < 1000 {
                h ^= i;
                h = h.wrapping_mul(0x100000001b3);
                i += 1;
            }
            h as i64
        };
        assert_eq!(run(source, "main", &[]), expected);
        assert_eq!(run(source, "fnv1a", &[0]), 0xcbf2_9ce4_8422_2325u64 as i64);
    }

    #[test]
    fn bubble_sort_over_a_stack_array() {
        let source = r#"
            fn bubble_sum() -> i64 {
                let mut a = [0i64; 8];
                let mut i = 0;
                while i < 8 {
                    a[i] = (8 - i) * 3;
                    i = i + 1;
                }
                let mut pass = 0;
                while pass < 7 {
                    let mut j = 0;
                    while j < 7 - pass {
                        if a[j] > a[j + 1] {
                            let tmp = a[j];
                            a[j] = a[j + 1];
                            a[j + 1] = tmp;
                        }
                        j = j + 1;
                    }
                    pass = pass + 1;
                }
                let mut sum = 0;
                let mut k = 0;
                while k < 8 {
                    sum = sum + a[k];
                    k = k + 1;
                }
                sum
            }
            pub fn main() -> i64 { bubble_sum() }
        "#;
        let module = compile(source);
        let func = module
            .funcs
            .iter()
            .find(|f| f.name == "bubble_sum")
            .expect("bubble_sum");
        assert_eq!(func.local_bytes, 64, "the array needs 8 * 8 stack bytes");
        assert!(func.vreg_count <= MAX_VREGS);
        assert!(func.insts.iter().any(|i| i.op == UirOp::Alloca as u8));
        assert!(func.insts.iter().any(|i| i.op == UirOp::Load64 as u8));
        assert!(func.insts.iter().any(|i| i.op == UirOp::Store64 as u8));
        assert_eq!(Machine::new(&module).run("main", &[]), 108);
    }

    #[test]
    fn precedence_bitwise_and_shifts() {
        let module = compile(
            r#"
            pub fn f() -> i64 {
                let a = 2 + 3 * 4;
                let b = 1 << 2 + 1;
                let c = (1 << 2) + 1;
                let d = 7 & 3 | 8 ^ 1;
                let e = -3 * -4;
                let g = 100 - 10 - 5;
                a + b * 100 + c * 10000 + d * 1000000 + e * 100000000 + g
            }
        "#,
        );
        let mut machine = Machine::new(&module);
        // a=14, b=8, c=5, d=(7&3)|(8^1)=3|9=11, e=12, g=85
        let expected = 14 + 800 + 50_000 + 11_000_000 + 1_200_000_000 + 85;
        assert_eq!(machine.run("f", &[]), expected);
    }

    #[test]
    fn signed_division_and_shifts_match_rust() {
        let source = r#"
            pub fn f(a: i64, b: i64) -> i64 {
                (a / b) * 100 + (a % b) * 10 + (a >> 1)
            }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        // -7 / 2 = -3, -7 % 2 = -1, -7 >> 1 = -4
        assert_eq!(machine.run("f", &[-7, 2]), -314);
    }

    #[test]
    fn if_else_chain_and_trailing_expression_values() {
        let source = r#"
            fn classify(n: i64) -> i64 {
                if n < 0 {
                    -1
                } else if n == 0 {
                    0
                } else if n < 10 {
                    1
                } else {
                    2
                }
            }
            pub fn main() -> i64 { classify(99) }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("classify", &[-5]), -1);
        assert_eq!(machine.run("classify", &[0]), 0);
        assert_eq!(machine.run("classify", &[7]), 1);
        assert_eq!(machine.run("classify", &[99]), 2);
        assert_eq!(machine.run("main", &[]), 2);
    }

    #[test]
    fn if_without_else_branch() {
        let source = r#"
            pub fn f(n: i64) -> i64 {
                let mut acc = 0;
                if n > 0 {
                    acc = 5;
                }
                acc + 1
            }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("f", &[1]), 6);
        assert_eq!(machine.run("f", &[0]), 1);
    }

    #[test]
    fn short_circuit_skips_the_dead_operand() {
        let source = r#"
            pub fn and_guard(n: i64) -> i64 {
                if n != 0 && 10 / n > 1 { 1 } else { 0 }
            }
            pub fn or_guard(n: i64) -> i64 {
                if n == 0 || 10 / n > 1 { 1 } else { 0 }
            }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        // `10 / n` must never be evaluated for n == 0.
        assert_eq!(machine.run("and_guard", &[0]), 0);
        assert_eq!(machine.run("and_guard", &[1]), 1);
        assert_eq!(machine.run("or_guard", &[0]), 1);
        assert_eq!(machine.run("or_guard", &[10]), 0);
    }

    #[test]
    fn logical_not_and_boolean_literals() {
        let source = r#"
            pub fn f(n: i64) -> i64 {
                let a = !(n == 3);
                let b = !n;
                a * 1000 + b * 100 + true * 10 + false
            }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        assert_eq!(machine.run("f", &[3]), 10);
        assert_eq!(machine.run("f", &[0]), 1110);
    }

    #[test]
    fn let_copies_and_later_assignment_does_not_alias() {
        let source = r#"
            pub fn f() -> i64 {
                let a = 5;
                let b = a;
                let mut c = a;
                c = 9;
                b * 10 + c
            }
        "#;
        let module = compile(source);
        assert_eq!(Machine::new(&module).run("f", &[]), 59);
    }

    #[test]
    fn compound_assignments_and_a_four_parameter_call() {
        let source = r#"
            fn mix(a: i64, b: i64, c: i64, d: i64) -> i64 {
                a * 1000 + b * 100 + c * 10 + d
            }
            pub fn main() -> i64 {
                let mut x = 7;
                x += 3;
                x -= 1;
                x *= 2;
                x /= 3;
                mix(x, 1, 2, 3)
            }
        "#;
        let module = compile(source);
        // x = ((7 + 3 - 1) * 2) / 3 = 6
        assert_eq!(Machine::new(&module).run("main", &[]), 6123);
    }

    #[test]
    fn break_and_continue_control_the_loop() {
        let source = r#"
            pub fn f(limit: i64) -> i64 {
                let mut i = 0;
                let mut acc = 0;
                while i < 100 {
                    i = i + 1;
                    if i % 2 == 0 {
                        continue;
                    }
                    if i > limit {
                        break;
                    }
                    acc = acc + i;
                }
                acc
            }
        "#;
        let module = compile(source);
        let mut machine = Machine::new(&module);
        // odd numbers 1 + 3 + 5 + 7 = 16 before 9 > 8 stops the loop
        assert_eq!(machine.run("f", &[8]), 16);
        assert_eq!(machine.run("f", &[1000]), 2500);
    }

    #[test]
    fn stack_array_read_write_round_trip() {
        let source = r#"
            pub fn f() -> i64 {
                let mut buf = [0i64; 4];
                buf[0] = 11;
                buf[1] = 22;
                buf[3] = buf[0] + buf[1];
                buf[3] * 100 + buf[2]
            }
        "#;
        let module = compile(source);
        let func = module.funcs.iter().find(|f| f.name == "f").expect("f");
        assert_eq!(func.local_bytes, 32);
        assert_eq!(Machine::new(&module).run("f", &[]), 3300);
    }

    #[test]
    fn extern_declarations_keep_only_the_called_ones() {
        let module = compile(
            r#"
            extern "C" {
                fn external_add(a: i64, b: i64) -> i64;
                fn never_called(a: i64) -> i64;
                pub fn external_mul(a: i64, b: i64) -> i64;
            }
            fn helper(a: i64) -> i64 { a + 1 }
            fn doubles(a: i64) -> i64 { external_add(a, a) }
            pub fn uses_mul(a: i64) -> i64 { external_mul(a, a) }
            pub fn main() -> i64 { helper(41) }
        "#,
        );
        let names: Vec<&str> = module.funcs.iter().map(|f| f.name.as_str()).collect();
        // `never_called` is dropped: an unreferenced declaration must not become an
        // undefined symbol in the object file.
        assert_eq!(
            names,
            vec!["external_add", "external_mul", "helper", "doubles", "uses_mul", "main"]
        );
        let external = &module.funcs[0];
        assert_eq!(external.flags & FUNC_EXTERN, FUNC_EXTERN);
        assert_eq!(external.flags & FUNC_EXPORT, 0);
        assert!(external.insts.is_empty());
        // `pub extern` keeps both flags.
        assert_eq!(module.funcs[1].flags, FUNC_EXTERN | FUNC_EXPORT);
        assert_eq!(module.funcs[2].flags, 0);
        assert_eq!(module.funcs[2].param_count, 1);
        assert_eq!(module.funcs[5].flags, FUNC_EXPORT);
        // Call indices were remapped onto the pruned function list.
        let call_target = |function: &'static str| {
            let func = module.funcs.iter().find(|f| f.name == function).expect("fn");
            let call = func
                .insts
                .iter()
                .find(|i| i.op == UirOp::Call as u8)
                .expect("call");
            call.imm
        };
        assert_eq!(call_target("doubles"), 0);
        assert_eq!(call_target("uses_mul"), 1);
        assert_eq!(Machine::new(&module).run("main", &[]), 42);
    }

    #[test]
    fn an_unused_extern_leaves_no_undefined_symbol() {
        let with_extern = compile(
            "extern \"C\" { fn missing(a: i64) -> i64; }
pub fn main() -> i64 { 7 }",
        );
        assert_eq!(with_extern.funcs.len(), 1);
        assert_eq!(with_extern.funcs[0].name, "main");
        assert_eq!(Machine::new(&with_extern).run("main", &[]), 7);
    }

    #[test]
    fn parameters_become_param_instructions() {
        let module = compile("pub fn f(a: i64, b: i64) -> i64 { b - a }");
        let func = &module.funcs[0];
        let params: Vec<(u16, i64)> = func
            .insts
            .iter()
            .filter(|i| i.op == UirOp::Param as u8)
            .map(|i| (i.dst, i.imm))
            .collect();
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].1, 0);
        assert_eq!(params[1].1, 1);
        assert_eq!(Machine::new(&module).run("f", &[4, 10]), 6);
    }

    #[test]
    fn unit_and_fallthrough_functions_terminate_with_ret() {
        let module =
            compile("pub fn void_fn() { let x = 1; }\npub fn implicit() -> i64 { let x = 2; }");
        let void_fn = &module.funcs[0];
        let last = void_fn.insts.last().expect("ret");
        assert_eq!(last.op, UirOp::Ret as u8);
        assert_eq!(last.aux, 0);
        let implicit = &module.funcs[1];
        let last = implicit.insts.last().expect("ret");
        assert_eq!(last.op, UirOp::Ret as u8);
        assert_eq!(last.aux, 1);
        assert_eq!(Machine::new(&module).run("implicit", &[]), 0);
    }

    #[test]
    fn bit_pattern_literals_wrap_into_i64() {
        let module = compile("pub fn f() -> i64 { 0xffffffffffffffff }");
        assert_eq!(Machine::new(&module).run("f", &[]), -1);
    }

    #[test]
    fn rejects_unsupported_and_malformed_input() {
        let cases: &[(&str, &str)] = &[
            ("pub fn f() -> i64 { missing(1) }", "unknown function"),
            (
                "pub fn f(a: i64, b: i64, c: i64, d: i64, e: i64) -> i64 { e }",
                "at most 4",
            ),
            ("pub fn f() -> i64 { 'x' }", "character literals"),
            ("const N: i64 = 3;\npub fn f() -> i64 { N }", "module-level"),
            ("pub fn f() -> i64 { break; 0 }", "outside of a `while`"),
            ("pub fn f() -> i64 { y + 1 }", "is not a declared variable"),
            ("pub fn f() -> i64 { let mut a = [0i64; 4]; a }", "stack array"),
            ("pub fn f(n: i64) -> i64 { &n }", "references"),
            ("pub fn f() -> i64 { for x in 0 { 1 } }", "`loop`/`for`/`match`"),
            ("pub fn f() -> i64 { loop { 1 } }", "`loop`/`for`/`match`"),
            ("pub fn f() -> i64 { let mut a = [0i64; 0]; 1 }", "outside 1..="),
            ("pub fn f() -> i64 { 1 + }", "expected an expression"),
            ("pub fn f() -> i64 { ((1) }", "expected"),
        ];
        for (source, needle) in cases {
            let error = match compile_rust_source(source) {
                Ok(_) => panic!("expected an error for:\n{source}"),
                Err(error) => error,
            };
            assert!(
                error.contains(needle),
                "error for:\n{source}\nexpected to mention '{needle}', got: {error}"
            );
        }
    }

    #[test]
    fn long_straight_line_body_stays_inside_the_register_budget() {
        let mut source = String::from("pub fn f(a: i64) -> i64 {\n  let mut acc = 0;\n");
        for _ in 0..40 {
            source.push_str("  acc = acc + a * 3 - 1;\n");
        }
        source.push_str("  acc\n}\n");
        let module = compile(&source);
        let func = &module.funcs[0];
        assert!(func.vreg_count <= MAX_VREGS);
        assert_eq!(Machine::new(&module).run("f", &[2]), 40 * (2 * 3 - 1));
    }

    #[test]
    fn blocks_and_shadowing_lower_cleanly() {
        let source = r#"
            pub fn f() -> i64 {
                let x = 1;
                {
                    let x = 2;
                    x;
                }
                let x = x + 10;
                x
            }
        "#;
        let module = compile(source);
        assert_eq!(Machine::new(&module).run("f", &[]), 11);
    }

    #[test]
    fn attributes_and_comments_are_ignored() {
        let source = r#"
            // header comment
            #[inline(never)]
            pub fn f() -> i64 {
                /* block comment */
                let a = 2; // trailing
                a * 21
            }
        "#;
        let module = compile(source);
        assert_eq!(Machine::new(&module).run("f", &[]), 42);
    }

    #[test]
    fn implements_every_opcode_the_frontend_needs() {
        let source = r#"
            fn helper(a: i64, b: i64) -> i64 { a + b }
            pub fn all(a: i64, b: i64) -> i64 {
                let mut buf = [0i64; 2];
                buf[0] = a;
                buf[1] = b;
                let sum = helper(buf[0], buf[1]);
                let prod = a * b;
                let diff = a - b;
                let mut q = a / b;
                q = q % 3;
                let bits = (a & b) | (a ^ b);
                let shifts = (a << 2) + (a >> 1);
                let cmps = (a == b) + (a != b) + (a < b) + (a <= b) + (a > b) + (a >= b);
                let neg = -q;
                let not = !cmps;
                let mut k = 0;
                while k < 2 {
                    k = k + 1;
                }
                sum + prod + diff + neg + not + bits + shifts + k
            }
        "#;
        let module = compile(source);
        let func = module.funcs.iter().find(|f| f.name == "all").expect("all");
        let present: std::collections::BTreeSet<u8> = func.insts.iter().map(|i| i.op).collect();
        for required in [
            UirOp::Param,
            UirOp::ConstI64,
            UirOp::Mov,
            UirOp::Add,
            UirOp::Sub,
            UirOp::Mul,
            UirOp::SDiv,
            UirOp::SRem,
            UirOp::And,
            UirOp::Or,
            UirOp::Xor,
            UirOp::Shl,
            UirOp::Sar,
            UirOp::CmpEq,
            UirOp::CmpNe,
            UirOp::CmpLt,
            UirOp::CmpLe,
            UirOp::CmpGt,
            UirOp::CmpGe,
            UirOp::Load64,
            UirOp::Store64,
            UirOp::Alloca,
            UirOp::Jmp,
            UirOp::BrIf,
            UirOp::Call,
            UirOp::Ret,
            UirOp::Label,
            UirOp::Neg,
        ] {
            assert!(
                present.contains(&(required as u8)),
                "{} missing from the lowered function",
                crate::parser::op_mnemonic(required as u8)
            );
        }
        // Independent expectation, computed exactly as the source describes it.
        let args = [7i64, 3];
        let (a, b) = (args[0], args[1]);
        let q = (a / b) % 3;
        let bits = (a & b) | (a ^ b);
        let shifts = (a << 2) + (a >> 1);
        let cmps = (a == b) as i64
            + (a != b) as i64
            + (a < b) as i64
            + (a <= b) as i64
            + (a > b) as i64
            + (a >= b) as i64;
        let not = (cmps == 0) as i64;
        let expected = (a + b) + (a * b) + (a - b) + (-q) + not + bits + shifts + 2;
        assert_eq!(Machine::new(&module).run("all", &args), expected);
    }
}
