//! Human-readable `.uir` intermediate representation: parser and pretty-printer.
//!
//! The textual form is a small LLVM-like SSA dialect that maps one to one onto the
//! `#[repr(C)]` instruction layout in [`crate::abi`]. Every one of the 31 [`UirOp`]
//! opcodes has exactly one mnemonic, so `parse_uir(format_uir(m))` is lossless and
//! `format_uir` output is byte-comparable in diffs.
//!
//! ```text
//! extern fn external_add(2)
//!
//! pub fn fib(1) {
//!   %0 = param 0
//!   %1 = const 2
//!   %2 = lt %0, %1
//!   br_if %2, L0, L1
//! L0:
//!   ret %0
//! L1:
//!   %3 = const 1
//!   %4 = sub %0, %3
//!   %5 = call fib(%4)
//!   %6 = const 2
//!   %7 = sub %0, %6
//!   %8 = call fib(%7)
//!   %9 = add %5, %8
//!   ret %9
//! }
//! ```
//!
//! Comments start with `;` or `//` and run to the end of the line; the pretty-printer
//! uses that to annotate instructions the assembly optimizer marked with `FLAG_DEAD`.
//!
//! Two bookkeeping counters are derived automatically while parsing, so hand written
//! `.uir` never has to declare them: `vreg_count` (highest virtual register index plus
//! one across every operand of the function) and `local_bytes` (the stack area covered
//! by `alloca`, with the offset of an `alloca <size>` form assigned in declaration
//! order).

#![allow(dead_code)]

use std::collections::HashMap;

use crate::abi::{UirInst, UirOp, FLAG_DEAD, FUNC_EXPORT, FUNC_EXTERN, VREG_NONE};
use crate::{FuncIr, ModuleIr};

/// Virtual-register ceiling accepted while parsing (`UirInst` stores `u16` indices).
const MAX_VREGS: u32 = 4096;
/// Label-id ceiling accepted while parsing; the backends allocate far fewer.
const MAX_LABELS: u32 = 4096;

/// Textual mnemonic of an opcode (stable: it is the parser's input vocabulary).
pub fn op_mnemonic(op: u8) -> &'static str {
    match op_from_u8(op) {
        Some(UirOp::Nop) => "nop",
        Some(UirOp::ConstI64) => "const",
        Some(UirOp::Mov) => "mov",
        Some(UirOp::Add) => "add",
        Some(UirOp::Sub) => "sub",
        Some(UirOp::Mul) => "mul",
        Some(UirOp::SDiv) => "sdiv",
        Some(UirOp::SRem) => "srem",
        Some(UirOp::And) => "and",
        Some(UirOp::Or) => "or",
        Some(UirOp::Xor) => "xor",
        Some(UirOp::Shl) => "shl",
        Some(UirOp::Shr) => "shr",
        Some(UirOp::Sar) => "sar",
        Some(UirOp::CmpEq) => "eq",
        Some(UirOp::CmpNe) => "ne",
        Some(UirOp::CmpLt) => "lt",
        Some(UirOp::CmpLe) => "le",
        Some(UirOp::CmpGt) => "gt",
        Some(UirOp::CmpGe) => "ge",
        Some(UirOp::Load64) => "load64",
        Some(UirOp::Store64) => "store64",
        Some(UirOp::Alloca) => "alloca",
        Some(UirOp::Jmp) => "jmp",
        Some(UirOp::BrIf) => "br_if",
        Some(UirOp::Call) => "call",
        Some(UirOp::Ret) => "ret",
        Some(UirOp::Label) => "label",
        Some(UirOp::Param) => "param",
        Some(UirOp::Neg) => "neg",
        Some(UirOp::Not) => "not",
        None => "invalid",
    }
}

/// Inverse of [`op_mnemonic`].
pub fn op_from_mnemonic(name: &str) -> Option<UirOp> {
    Some(match name {
        "nop" => UirOp::Nop,
        "const" => UirOp::ConstI64,
        "mov" => UirOp::Mov,
        "add" => UirOp::Add,
        "sub" => UirOp::Sub,
        "mul" => UirOp::Mul,
        "sdiv" => UirOp::SDiv,
        "srem" => UirOp::SRem,
        "and" => UirOp::And,
        "or" => UirOp::Or,
        "xor" => UirOp::Xor,
        "shl" => UirOp::Shl,
        "shr" => UirOp::Shr,
        "sar" => UirOp::Sar,
        "eq" => UirOp::CmpEq,
        "ne" => UirOp::CmpNe,
        "lt" => UirOp::CmpLt,
        "le" => UirOp::CmpLe,
        "gt" => UirOp::CmpGt,
        "ge" => UirOp::CmpGe,
        "load64" => UirOp::Load64,
        "store64" => UirOp::Store64,
        "alloca" => UirOp::Alloca,
        "jmp" => UirOp::Jmp,
        "br_if" => UirOp::BrIf,
        "call" => UirOp::Call,
        "ret" => UirOp::Ret,
        "label" => UirOp::Label,
        "param" => UirOp::Param,
        "neg" => UirOp::Neg,
        "not" => UirOp::Not,
        _ => return None,
    })
}

/// Decodes the raw `UirInst.op` byte back into the typed opcode.
pub fn op_from_u8(v: u8) -> Option<UirOp> {
    Some(match v {
        0 => UirOp::Nop,
        1 => UirOp::ConstI64,
        2 => UirOp::Mov,
        3 => UirOp::Add,
        4 => UirOp::Sub,
        5 => UirOp::Mul,
        6 => UirOp::SDiv,
        7 => UirOp::SRem,
        8 => UirOp::And,
        9 => UirOp::Or,
        10 => UirOp::Xor,
        11 => UirOp::Shl,
        12 => UirOp::Shr,
        13 => UirOp::Sar,
        14 => UirOp::CmpEq,
        15 => UirOp::CmpNe,
        16 => UirOp::CmpLt,
        17 => UirOp::CmpLe,
        18 => UirOp::CmpGt,
        19 => UirOp::CmpGe,
        20 => UirOp::Load64,
        21 => UirOp::Store64,
        22 => UirOp::Alloca,
        23 => UirOp::Jmp,
        24 => UirOp::BrIf,
        25 => UirOp::Call,
        26 => UirOp::Ret,
        27 => UirOp::Label,
        28 => UirOp::Param,
        29 => UirOp::Neg,
        30 => UirOp::Not,
        _ => return None,
    })
}

/// `true` when the opcode writes its first operand into `dst`.
fn op_has_dst(op: UirOp) -> bool {
    !matches!(
        op,
        UirOp::Nop
            | UirOp::Store64
            | UirOp::Jmp
            | UirOp::BrIf
            | UirOp::Ret
            | UirOp::Label
    )
}

/// One instruction under construction, with pending name-based `call` references.
struct FuncBuilder {
    name: String,
    param_count: u32,
    flags: u32,
    insts: Vec<UirInst>,
    vreg_count: u32,
    local_bytes: u32,
    /// `(instruction index, callee name)` resolved after the whole module was read.
    call_fixups: Vec<(usize, String)>,
}

impl FuncBuilder {
    fn new(name: String, param_count: u32, flags: u32) -> Self {
        FuncBuilder {
            name,
            param_count,
            flags,
            insts: Vec::new(),
            vreg_count: 0,
            local_bytes: 0,
            call_fixups: Vec::new(),
        }
    }

    fn touch(&mut self, vreg: u16) -> Result<(), String> {
        if vreg == VREG_NONE {
            return Ok(());
        }
        let needed = vreg as u32 + 1;
        if needed > self.vreg_count {
            self.vreg_count = needed;
        }
        if self.vreg_count > MAX_VREGS {
            return Err(format!(
                "function '{}' needs more than {MAX_VREGS} virtual registers",
                self.name
            ));
        }
        Ok(())
    }

    /// Appends an instruction, folding every operand into the register counters.
    fn push(&mut self, inst: UirInst) -> Result<usize, String> {
        for operand in [inst.dst, inst.src1, inst.src2, inst.src3, inst.src4] {
            self.touch(operand)?;
        }
        let index = self.insts.len();
        self.insts.push(inst);
        Ok(index)
    }

    fn finish(self, functions: &HashMap<String, u32>) -> Result<FuncIr, String> {
        let mut insts = self.insts;
        for (index, callee) in &self.call_fixups {
            let Some(&target) = functions.get(callee) else {
                return Err(format!(
                    "function '{}': call to unknown function '{callee}'",
                    self.name
                ));
            };
            insts[*index].imm = target as i64;
        }
        let param_count = self.param_count;
        Ok(FuncIr {
            name: self.name,
            insts,
            vreg_count: self.vreg_count,
            param_count,
            local_bytes: self.local_bytes,
            flags: self.flags,
        })
    }
}

/// Parses a `.uir` module.
pub fn parse_uir(source: &str) -> Result<ModuleIr, String> {
    let mut builders: Vec<FuncBuilder> = Vec::new();
    let mut current: Option<FuncBuilder> = None;
    let mut current_open_line = 0usize;

    for (index, raw) in source.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let tokens = tokenize(line);

        match current.as_mut() {
            None => {
                let header = parse_header(&tokens).map_err(|e| format!("line {line_no}: {e}"))?;
                if header.extern_fn {
                    builders.push(FuncBuilder::new(header.name, header.param_count, header.flags));
                } else {
                    current = Some(FuncBuilder::new(header.name, header.param_count, header.flags));
                    current_open_line = line_no;
                }
            }
            Some(builder) => {
                if tokens.len() == 1 && tokens[0] == "}" {
                    let done = current.take().expect("function in progress");
                    builders.push(done);
                    continue;
                }
                parse_instruction(&tokens, builder).map_err(|e| format!("line {line_no}: {e}"))?;
            }
        }
    }

    if current.is_some() {
        return Err(format!("line {current_open_line}: function body is never closed"));
    }
    if builders.is_empty() {
        return Err("no functions found: a .uir module needs at least one `fn`".to_string());
    }

    // Function indices are the declaration order; `call` operands name the callee.
    let mut indices = HashMap::new();
    for (index, builder) in builders.iter().enumerate() {
        if indices.insert(builder.name.clone(), index as u32).is_some() {
            return Err(format!("duplicate function '{}'", builder.name));
        }
    }

    let mut funcs = Vec::with_capacity(builders.len());
    for builder in builders {
        funcs.push(builder.finish(&indices)?);
    }
    Ok(ModuleIr { funcs })
}

/// Pretty-prints a module back into the canonical `.uir` text.
pub fn format_uir(module: &ModuleIr) -> String {
    let mut out = String::new();
    for (index, func) in module.funcs.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&format_function(func, module));
    }
    out
}

/// Pretty-prints one function; `module` resolves callee names for `call` operands.
pub fn format_function(func: &FuncIr, module: &ModuleIr) -> String {
    let mut out = String::new();
    if (func.flags & FUNC_EXTERN) != 0 {
        out.push_str(&format!("extern fn {}({})\n", func.name, func.param_count));
        return out;
    }
    let visibility = if (func.flags & FUNC_EXPORT) != 0 { "pub " } else { "" };
    out.push_str(&format!("{visibility}fn {}({}) {{\n", func.name, func.param_count));
    for inst in &func.insts {
        out.push_str("  ");
        out.push_str(&format_inst(inst, module));
        if (inst.flags & FLAG_DEAD) != 0 {
            out.push_str("  ; dead");
        }
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

/// Formats a single instruction without indentation.
pub fn format_inst(inst: &UirInst, module: &ModuleIr) -> String {
    let Some(op) = op_from_u8(inst.op) else {
        return format!("nop  ; unknown opcode {}", inst.op);
    };
    let m = op_mnemonic(inst.op);
    let dst = match op {
        UirOp::Label => String::new(),
        _ if op_has_dst(op) => format!("%{} = ", inst.dst),
        _ => String::new(),
    };

    let body = match op {
        UirOp::Nop => "nop".to_string(),
        UirOp::Label => return format!("L{}:", inst.imm),
        UirOp::ConstI64 => format!("{m} {}", inst.imm),
        UirOp::Param => format!("{m} {}", inst.imm),
        UirOp::Mov | UirOp::Neg | UirOp::Not => format!("{m} %{}", inst.src1),
        UirOp::Jmp => format!("jmp L{}", inst.imm),
        UirOp::BrIf => {
            let bits = inst.imm as u64;
            let if_true = bits & 0xFFFF_FFFF;
            let if_false = (bits >> 32) & 0xFFFF_FFFF;
            format!("{m} %{}, L{if_true}, L{if_false}", inst.src1)
        }
        UirOp::Ret => {
            if inst.aux != 0 {
                format!("ret %{}", inst.src1)
            } else {
                "ret".to_string()
            }
        }
        UirOp::Store64 => {
            let mut s = format!("{m} %{}, %{}", inst.src1, inst.src2);
            if inst.imm != 0 {
                s.push_str(&format!(", {}", inst.imm));
            }
            s
        }
        UirOp::Load64 => {
            let mut s = format!("{m} %{}", inst.src1);
            if inst.imm != 0 {
                s.push_str(&format!(", {}", inst.imm));
            }
            s
        }
        UirOp::Alloca => format!("{m} {}, {}", inst.imm, inst.aux),
        UirOp::Call => {
            let callee = module
                .funcs
                .get(inst.imm as usize)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| format!("func#{}", inst.imm));
            let operands = [inst.src1, inst.src2, inst.src3, inst.src4];
            let args: Vec<String> = operands
                .iter()
                .take(inst.aux as usize)
                .map(|v| format!("%{v}"))
                .collect();
            format!("{m} {callee}({})", args.join(", "))
        }
        UirOp::Add
        | UirOp::Sub
        | UirOp::Mul
        | UirOp::SDiv
        | UirOp::SRem
        | UirOp::And
        | UirOp::Or
        | UirOp::Xor
        | UirOp::Shl
        | UirOp::Shr
        | UirOp::Sar
        | UirOp::CmpEq
        | UirOp::CmpNe
        | UirOp::CmpLt
        | UirOp::CmpLe
        | UirOp::CmpGt
        | UirOp::CmpGe => format!("{m} %{}, %{}", inst.src1, inst.src2),
    };
    format!("{dst}{body}")
}

struct Header {
    name: String,
    param_count: u32,
    flags: u32,
    extern_fn: bool,
}

fn parse_header(tokens: &[String]) -> Result<Header, String> {
    let mut cursor = 0usize;
    let mut flags = 0u32;
    let mut extern_fn = false;
    loop {
        match tokens.get(cursor).map(String::as_str) {
            Some("pub") => {
                flags |= FUNC_EXPORT;
                cursor += 1;
            }
            Some("extern") => {
                flags |= FUNC_EXTERN;
                extern_fn = true;
                cursor += 1;
            }
            Some("fn") => {
                cursor += 1;
                break;
            }
            Some(other) => {
                return Err(format!(
                    "expected a function header (`fn name(params) {{`), found '{other}'"
                ))
            }
            None => return Err("truncated function header".to_string()),
        }
    }

    let name = tokens
        .get(cursor)
        .ok_or_else(|| "function header is missing a name".to_string())?
        .clone();
    if name.starts_with('%') || !is_ident(&name) {
        return Err(format!("'{name}' is not a valid function name"));
    }
    cursor += 1;

    expect_token(tokens, &mut cursor, "(")?;
    let count_tok = tokens
        .get(cursor)
        .ok_or_else(|| format!("function '{name}' is missing its parameter count"))?;
    let param_count: u32 = count_tok
        .parse()
        .map_err(|_| format!("'{count_tok}' is not a parameter count"))?;
    cursor += 1;
    expect_token(tokens, &mut cursor, ")")?;

    if extern_fn {
        if tokens.get(cursor).map(String::as_str) == Some("{") {
            return Err("an `extern fn` declaration cannot have a body".to_string());
        }
    } else {
        expect_token(tokens, &mut cursor, "{")?;
    }

    if let Some(extra) = tokens.get(cursor) {
        return Err(format!("unexpected token '{extra}' after the function header"));
    }
    Ok(Header {
        name,
        param_count,
        flags,
        extern_fn,
    })
}

fn expect_token(tokens: &[String], cursor: &mut usize, want: &str) -> Result<(), String> {
    match tokens.get(*cursor).map(String::as_str) {
        Some(got) if got == want => {
            *cursor += 1;
            Ok(())
        }
        Some(got) => Err(format!("expected '{want}', found '{got}'")),
        None => Err(format!("expected '{want}', found end of line")),
    }
}

fn parse_instruction(tokens: &[String], builder: &mut FuncBuilder) -> Result<(), String> {
    // `L3:` label definition (the tokenizer splits the colon off).
    if tokens.len() == 2 && tokens[1] == ":" {
        let id = parse_label(&tokens[0])?;
        builder.push(UirInst {
            op: UirOp::Label as u8,
            imm: id as i64,
            dst: VREG_NONE,
            src1: VREG_NONE,
            src2: VREG_NONE,
            src3: VREG_NONE,
            src4: VREG_NONE,
            ..Default::default()
        })?;
        return Ok(());
    }
    if tokens.len() == 1 && tokens[0].ends_with(':') {
        let id = parse_label(tokens[0].trim_end_matches(':'))?;
        builder.push(UirInst {
            op: UirOp::Label as u8,
            imm: id as i64,
            dst: VREG_NONE,
            src1: VREG_NONE,
            src2: VREG_NONE,
            src3: VREG_NONE,
            src4: VREG_NONE,
            ..Default::default()
        })?;
        return Ok(());
    }

    // Optional `%dst =` prefix.
    let mut dst = VREG_NONE;
    let mut start = 0usize;
    if tokens.len() >= 3 && tokens[0].starts_with('%') && tokens[1] == "=" {
        dst = parse_vreg(&tokens[0])?;
        start = 2;
    }
    let rest = &tokens[start..];
    let mnemonic = rest
        .first()
        .ok_or_else(|| "empty instruction".to_string())?
        .as_str();
    let op = op_from_mnemonic(mnemonic)
        .ok_or_else(|| format!("unknown instruction '{mnemonic}'"))?;
    if op_has_dst(op) && dst == VREG_NONE && !matches!(op, UirOp::Nop | UirOp::Label) {
        return Err(format!("'{mnemonic}' needs a `%dst =` result"));
    }
    if !op_has_dst(op) && dst != VREG_NONE {
        return Err(format!("'{mnemonic}' does not produce a result"));
    }

    // Operand list with the separators removed.
    let args: Vec<&str> = rest[1..]
        .iter()
        .filter(|t| t.as_str() != ",")
        .map(String::as_str)
        .collect();

    let mut inst = UirInst {
        op: op as u8,
        dst,
        src1: VREG_NONE,
        src2: VREG_NONE,
        src3: VREG_NONE,
        src4: VREG_NONE,
        ..Default::default()
    };

    match op {
        UirOp::Nop => {
            expect_arity(mnemonic, &args, 0, 0)?;
        }
        UirOp::Label => {
            expect_arity(mnemonic, &args, 1, 1)?;
            inst.imm = parse_label(args[0])? as i64;
        }
        UirOp::ConstI64 => {
            expect_arity(mnemonic, &args, 1, 1)?;
            inst.imm = parse_i64(args[0])?;
        }
        UirOp::Param => {
            expect_arity(mnemonic, &args, 1, 1)?;
            inst.imm = parse_i64(args[0])?;
        }
        UirOp::Mov | UirOp::Neg | UirOp::Not => {
            expect_arity(mnemonic, &args, 1, 1)?;
            inst.src1 = parse_vreg(args[0])?;
        }
        UirOp::Jmp => {
            expect_arity(mnemonic, &args, 1, 1)?;
            inst.imm = parse_label(args[0])? as i64;
        }
        UirOp::BrIf => {
            expect_arity(mnemonic, &args, 3, 3)?;
            inst.src1 = parse_vreg(args[0])?;
            let if_true = parse_label(args[1])? as u64;
            let if_false = parse_label(args[2])? as u64;
            inst.imm = (if_true | (if_false << 32)) as i64;
        }
        UirOp::Ret => {
            expect_arity(mnemonic, &args, 0, 1)?;
            if let Some(arg) = args.first() {
                inst.src1 = parse_vreg(arg)?;
                inst.aux = 1;
            }
        }
        UirOp::Store64 => {
            expect_arity(mnemonic, &args, 2, 3)?;
            inst.src1 = parse_vreg(args[0])?;
            inst.src2 = parse_vreg(args[1])?;
            if let Some(offset) = args.get(2) {
                inst.imm = parse_i64(offset)?;
            }
        }
        UirOp::Load64 => {
            expect_arity(mnemonic, &args, 1, 2)?;
            inst.src1 = parse_vreg(args[0])?;
            if let Some(offset) = args.get(1) {
                inst.imm = parse_i64(offset)?;
            }
        }
        UirOp::Alloca => {
            expect_arity(mnemonic, &args, 1, 2)?;
            let (offset, size) = if args.len() == 1 {
                let size = parse_u32(args[0])?;
                let offset = builder.local_bytes;
                (offset, size)
            } else {
                (parse_u32(args[0])?, parse_u32(args[1])?)
            };
            let size = size.max(1);
            let end = offset.saturating_add(size);
            if end > builder.local_bytes {
                builder.local_bytes = end;
            }
            inst.imm = offset as i64;
            inst.aux = size;
        }
        UirOp::Call => {
            let callee = args
                .first()
                .ok_or_else(|| "call needs a function name".to_string())?;
            if !is_ident(callee) {
                return Err(format!("'{callee}' is not a valid function name"));
            }
            let (callee, operand_tokens) = (callee.to_string(), &args[1..]);
            if operand_tokens.first() != Some(&"(") || operand_tokens.last() != Some(&")") {
                return Err(format!("call to '{callee}' needs an argument list: {callee}()"));
            }
            let inner = &operand_tokens[1..operand_tokens.len() - 1];
            if inner.len() > 4 {
                return Err(format!(
                    "call to '{callee}' passes {} arguments, but the backend supports at most 4",
                    inner.len()
                ));
            }
            let slots = [&mut inst.src1, &mut inst.src2, &mut inst.src3, &mut inst.src4];
            for (slot, token) in slots.into_iter().zip(inner.iter()) {
                *slot = parse_vreg(token)?;
            }
            inst.aux = inner.len() as u32;
            let index = builder.push(inst)?;
            builder.call_fixups.push((index, callee));
            return Ok(());
        }
        UirOp::Add
        | UirOp::Sub
        | UirOp::Mul
        | UirOp::SDiv
        | UirOp::SRem
        | UirOp::And
        | UirOp::Or
        | UirOp::Xor
        | UirOp::Shl
        | UirOp::Shr
        | UirOp::Sar
        | UirOp::CmpEq
        | UirOp::CmpNe
        | UirOp::CmpLt
        | UirOp::CmpLe
        | UirOp::CmpGt
        | UirOp::CmpGe => {
            expect_arity(mnemonic, &args, 2, 2)?;
            inst.src1 = parse_vreg(args[0])?;
            inst.src2 = parse_vreg(args[1])?;
        }
    }

    builder.push(inst)?;
    Ok(())
}

fn expect_arity(mnemonic: &str, args: &[&str], min: usize, max: usize) -> Result<(), String> {
    if args.len() < min || args.len() > max {
        let expected = if min == max {
            format!("{min}")
        } else {
            format!("{min}..={max}")
        };
        return Err(format!(
            "'{mnemonic}' takes {expected} operands, found {}",
            args.len()
        ));
    }
    Ok(())
}

/// Removes a trailing `;` or `//` comment.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b';' => return &line[..index],
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'/' => {
                return &line[..index]
            }
            _ => index += 1,
        }
    }
    line
}

/// Splits a line into words and single-character punctuation tokens.
fn tokenize(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    for ch in line.chars() {
        match ch {
            '(' | ')' | ',' | '=' | '{' | '}' | ':' => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                out.push(ch.to_string());
            }
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

fn is_ident(token: &str) -> bool {
    let mut chars = token.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

fn parse_vreg(token: &str) -> Result<u16, String> {
    let digits = token
        .strip_prefix('%')
        .ok_or_else(|| format!("'{token}' is not a virtual register (expected `%<n>`)"))?;
    let value: u32 = digits
        .parse()
        .map_err(|_| format!("'{token}' is not a valid virtual register"))?;
    if value >= VREG_NONE as u32 {
        return Err(format!("virtual register '{token}' is out of range"));
    }
    Ok(value as u16)
}

fn parse_label(token: &str) -> Result<u32, String> {
    let digits = match token.strip_prefix('L').or_else(|| token.strip_prefix('l')) {
        Some(rest) if !rest.is_empty() => rest,
        _ => token,
    };
    let value: u32 = digits
        .parse()
        .map_err(|_| format!("'{token}' is not a label (expected `L<n>`)"))?;
    if value >= MAX_LABELS {
        return Err(format!("label '{token}' exceeds the supported {MAX_LABELS} labels"));
    }
    Ok(value)
}

fn parse_u32(token: &str) -> Result<u32, String> {
    parse_i64(token)?
        .try_into()
        .map_err(|_| format!("'{token}' does not fit in an unsigned 32-bit value"))
}

fn parse_i64(token: &str) -> Result<i64, String> {
    let (negative, digits) = match token.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, token),
    };
    let trimmed = digits.trim_start_matches("0x").trim_start_matches("0X");
    let hex = digits.starts_with("0x") || digits.starts_with("0X");
    let cleaned: String = trimmed.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() {
        return Err(format!("'{token}' is not an integer"));
    }
    let magnitude = if hex {
        u64::from_str_radix(&cleaned, 16)
            .map_err(|_| format!("'{token}' is not a valid hex integer"))?
            .min(i64::MAX as u64)
    } else {
        cleaned
            .parse::<u64>()
            .map_err(|_| format!("'{token}' is not an integer"))?
            .min(i64::MAX as u64)
    } as i64;
    Ok(if negative { -magnitude } else { magnitude })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(func: &FuncIr) -> Vec<u8> {
        func.insts.iter().map(|i| i.op).collect()
    }

    #[test]
    fn parses_the_spec_example() {
        let source = r#"
extern fn external_add(2)

pub fn fib(1) {
  %0 = param 0
  %1 = const 2
  %2 = lt %0, %1
  br_if %2, L0, L1
L0:
  ret %0
L1:
  %3 = const 1
  %4 = sub %0, %3
  %5 = call fib(%4)
  %6 = const 2
  %7 = sub %0, %6
  %8 = call fib(%7)
  %9 = add %5, %8
  ret %9
}
"#;
        let module = parse_uir(source).expect("parse");
        assert_eq!(module.funcs.len(), 2);
        let ext = &module.funcs[0];
        assert_eq!(ext.name, "external_add");
        assert_eq!(ext.param_count, 2);
        assert_eq!(ext.flags & FUNC_EXTERN, FUNC_EXTERN);
        assert!(ext.insts.is_empty());

        let fib = &module.funcs[1];
        assert_eq!(fib.name, "fib");
        assert_eq!(fib.param_count, 1);
        assert_eq!(fib.flags & FUNC_EXPORT, FUNC_EXPORT);
        assert_eq!(fib.vreg_count, 10);
        assert_eq!(fib.insts.len(), 15);
        // `call fib(%4)` resolved to function index 1.
        let call = fib
            .insts
            .iter()
            .find(|i| i.op == UirOp::Call as u8)
            .expect("call");
        assert_eq!(call.imm, 1);
        assert_eq!(call.aux, 1);
        assert_eq!(call.src1, 4);
        assert_eq!(call.dst, 5);
        // `br_if %2, L0, L1` packs true/false into one immediate.
        let br = fib
            .insts
            .iter()
            .find(|i| i.op == UirOp::BrIf as u8)
            .expect("br_if");
        assert_eq!(br.imm as u64 & 0xFFFF_FFFF, 0);
        assert_eq!((br.imm as u64) >> 32, 1);
    }

    #[test]
    fn round_trips_through_the_printer() {
        let source = r#"
extern fn helper(2)
pub fn main(0) {
  %0 = const -7
  %1 = alloca 0, 8
  store64 %1, %0
  %2 = load64 %1, 8
  %3 = neg %2
  %4 = not %3
  %5 = call helper(%3, %4)
  ret %5
}
fn plain(0) {
  nop
  ret
}
"#;
        let first = parse_uir(source).expect("parse");
        let text = format_uir(&first);
        let second = parse_uir(&text).expect("re-parse");
        assert_eq!(first.funcs.len(), second.funcs.len());
        for (a, b) in first.funcs.iter().zip(second.funcs.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.param_count, b.param_count);
            assert_eq!(a.flags, b.flags);
            assert_eq!(a.vreg_count, b.vreg_count);
            assert_eq!(a.local_bytes, b.local_bytes);
            assert_eq!(a.insts, b.insts);
        }
        assert!(text.contains("pub fn main(0) {"));
        assert!(text.contains("extern fn helper(2)"));
        assert!(text.contains("%1 = alloca 0, 8"));
    }

    #[test]
    fn covers_all_thirty_one_opcodes() {
        let source = r#"
extern fn helper(2)
pub fn everything(2) {
  nop
  %0 = const 1
  %1 = mov %0
  %2 = add %0, %1
  %3 = sub %2, %1
  %4 = mul %3, %1
  %5 = sdiv %4, %1
  %6 = srem %5, %1
  %7 = and %6, %1
  %8 = or %7, %1
  %9 = xor %8, %1
  %10 = shl %9, %1
  %11 = shr %10, %1
  %12 = sar %11, %1
  %13 = eq %12, %1
  %14 = ne %13, %1
  %15 = lt %14, %1
  %16 = le %15, %1
  %17 = gt %16, %1
  %18 = ge %17, %1
  %19 = load64 %18
  store64 %19, %18
  %20 = alloca 16
  %21 = param 1
  %22 = neg %21
  %23 = not %22
  br_if %23, L0, L1
L0:
  jmp L2
L1:
  label 2
L2:
  %24 = call helper(%22, %23)
  ret %24
}
"#;
        let module = parse_uir(source).expect("parse");
        let func = &module.funcs[1];
        let seen: std::collections::BTreeSet<u8> = ops(func).into_iter().collect();
        for raw in 0..=30u8 {
            assert!(
                seen.contains(&raw),
                "opcode {raw} ({}) missing from the parsed program",
                op_mnemonic(raw)
            );
        }
        // `alloca 16` without an explicit offset takes the next free slot.
        let alloca = func
            .insts
            .iter()
            .find(|i| i.op == UirOp::Alloca as u8)
            .expect("alloca");
        assert_eq!(alloca.imm, 0);
        assert_eq!(alloca.aux, 16);
        assert_eq!(func.local_bytes, 16);
        assert_eq!(func.vreg_count, 25);
        let call = func
            .insts
            .iter()
            .find(|i| i.op == UirOp::Call as u8)
            .expect("call");
        assert_eq!(call.imm, 0);
        assert_eq!(call.aux, 2);
        assert_eq!(call.src1, 22);
        assert_eq!(call.src2, 23);
    }

    #[test]
    fn strips_both_comment_styles() {
        let module = parse_uir(
            "; leading comment\npub fn f(0) { // trailing\n  %0 = const 5 ; five\n  ret %0\n}\n",
        )
        .expect("parse");
        assert_eq!(module.funcs[0].insts.len(), 2);
    }

    #[test]
    fn marks_dead_instructions_in_the_printer() {
        let mut module = parse_uir("pub fn f(0) {\n  %0 = const 5\n  ret %0\n}\n").expect("parse");
        module.funcs[0].insts[0].flags |= FLAG_DEAD;
        let text = format_uir(&module);
        assert!(text.contains("%0 = const 5  ; dead"), "got:\n{text}");
    }

    #[test]
    fn reports_line_numbers_and_shape_errors() {
        let err = parse_uir("pub fn f(0) {\n  %0 = bogus %1\n}\n").unwrap_err();
        assert!(err.starts_with("line 2:"), "got: {err}");
        assert!(err.contains("unknown instruction"));

        let err = parse_uir("pub fn f(0) {\n  %0 = const 5\n").unwrap_err();
        assert!(err.contains("never closed"), "got: {err}");

        let err = parse_uir("pub fn f(0) {\n  %9 = call missing(%1)\n  ret %9\n}\n").unwrap_err();
        assert!(err.contains("unknown function 'missing'"), "got: {err}");

        let err = parse_uir("pub fn f(0) {\n  jmp %1\n}\n").unwrap_err();
        assert!(err.contains("is not a label"), "got: {err}");
    }

    #[test]
    fn tracks_vregs_and_local_bytes_across_operands() {
        let module = parse_uir(
            "pub fn f(3) {\n  %7 = param 0\n  %8 = alloca 32\n  %9 = alloca 32, 16\n  store64 %8, %9, 24\n  ret %9\n}\n",
        )
        .expect("parse");
        let func = &module.funcs[0];
        assert_eq!(func.vreg_count, 10);
        assert_eq!(func.local_bytes, 48);
        assert_eq!(func.param_count, 3);
        assert_eq!(func.insts[1].imm, 0);
        assert_eq!(func.insts[1].aux, 32);
        assert_eq!(func.insts[2].imm, 32);
        assert_eq!(func.insts[3].imm, 24);
    }
}
