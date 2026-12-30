//! Shared `#[repr(C)]` ABI contract between the Rust driver/object writers and the
//! hand-crafted x86-64 assembly compiler passes (`asm/ir_opt.S`, `asm/regalloc.S`,
//! `asm/emit_x64.S`, `asm/emit_arm64.S`).
//!
//! Every struct layout and byte offset is locked by `const` size/offset assertions below
//! so the x86-64 assembly code can index fields directly with zero marshaling overhead.

#![allow(dead_code)]

use std::mem::{offset_of, size_of};

pub const ARCH_X86_64: u32 = 0;
pub const ARCH_AARCH64: u32 = 1;

pub const VREG_NONE: u16 = 0xFFFF;

/// Instruction flags (`UirInst.flags`).
pub const FLAG_DEAD: u8 = 1 << 0;
pub const FLAG_HAS_IMM: u8 = 1 << 1;

/// Function flags (`UirFunc.flags`).
pub const FUNC_EXPORT: u32 = 1 << 0;
pub const FUNC_EXTERN: u32 = 1 << 1;

/// Relocation kinds (`UirReloc.kind`).
pub const RELOC_X64_REL32_CALL: u32 = 1;
pub const RELOC_ARM64_CALL26: u32 = 2;

/// Opcodes (`UirInst.op`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UirOp {
    Nop = 0,
    ConstI64 = 1, // dst = imm
    Mov = 2,      // dst = src1
    Add = 3,      // dst = src1 + src2
    Sub = 4,      // dst = src1 - src2
    Mul = 5,      // dst = src1 * src2
    SDiv = 6,     // dst = src1 / src2 (signed)
    SRem = 7,     // dst = src1 % src2 (signed)
    And = 8,      // dst = src1 & src2
    Or = 9,       // dst = src1 | src2
    Xor = 10,     // dst = src1 ^ src2
    Shl = 11,     // dst = src1 << (src2 & 63)
    Shr = 12,     // dst = (u64)src1 >> (src2 & 63)
    Sar = 13,     // dst = (i64)src1 >> (src2 & 63)
    CmpEq = 14,   // dst = (src1 == src2) ? 1 : 0
    CmpNe = 15,   // dst = (src1 != src2) ? 1 : 0
    CmpLt = 16,   // dst = (src1 <  src2) ? 1 : 0 (signed)
    CmpLe = 17,   // dst = (src1 <= src2) ? 1 : 0 (signed)
    CmpGt = 18,   // dst = (src1 >  src2) ? 1 : 0 (signed)
    CmpGe = 19,   // dst = (src1 >= src2) ? 1 : 0 (signed)
    Load64 = 20,  // dst = *(i64*)(src1 + imm)
    Store64 = 21, // *(i64*)(src1 + imm) = src2
    Alloca = 22,  // dst = &stack_slot (imm = byte offset in local area, aux = byte size)
    Jmp = 23,     // goto label(imm)
    BrIf = 24,    // if src1 != 0 goto label(imm & 0xFFFFFFFF) else goto label(imm >> 32)
    Call = 25,    // dst = call func_idx(imm) with arg_count=aux, args=(src1, src2, src3, src4)
    Ret = 26,     // return src1 (if aux != 0) or void (if aux == 0)
    Label = 27,   // define basic block label id = imm (0..MAX_LABELS-1)
    Param = 28,   // dst = incoming argument imm (0..3)
    Neg = 29,     // dst = -src1
    Not = 30,     // dst = !src1
}

/// One 32-byte SSA/three-address IR instruction (`shl idx, 5` in assembly!).
///
/// Exact byte layout:
/// - `+0`:  `op: u8`
/// - `+1`:  `flags: u8`
/// - `+2`:  `dst: u16`
/// - `+4`:  `src1: u16`
/// - `+6`:  `src2: u16`
/// - `+8`:  `src3: u16`
/// - `+10`: `src4: u16`
/// - `+12`: `aux: u32`
/// - `+16`: `imm: i64`
/// - `+24`: `reserved: u64`
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct UirInst {
    pub op: u8,
    pub flags: u8,
    pub dst: u16,
    pub src1: u16,
    pub src2: u16,
    pub src3: u16,
    pub src4: u16,
    pub aux: u32,
    pub imm: i64,
    pub reserved: u64,
}

/// One IR function descriptor passed to the assembly passes.
///
/// Exact byte layout (48 bytes):
/// - `+0`:  `name_ptr: *const u8`
/// - `+8`:  `name_len: u64`
/// - `+16`: `insts: *mut UirInst`
/// - `+24`: `inst_count: u64`
/// - `+32`: `vreg_count: u32`
/// - `+36`: `param_count: u32`
/// - `+40`: `local_bytes: u32` (total bytes requested by `Alloca` slots)
/// - `+44`: `flags: u32`
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct UirFunc {
    pub name_ptr: *const u8,
    pub name_len: u64,
    pub insts: *mut UirInst,
    pub inst_count: u64,
    pub vreg_count: u32,
    pub param_count: u32,
    pub local_bytes: u32,
    pub flags: u32,
}

/// One machine-code relocation recorded by `uasm_emit_x64` / `uasm_emit_arm64`.
///
/// Exact byte layout (24 bytes):
/// - `+0`:  `code_offset: u32` (byte offset into `CodeBuf.data` to patch)
/// - `+4`:  `kind: u32` (`RELOC_X64_REL32_CALL` or `RELOC_ARM64_CALL26`)
/// - `+8`:  `sym_index: u32` (callee function index in module)
/// - `+12`: `addend: i32`
/// - `+16`: `reserved: u64`
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct UirReloc {
    pub code_offset: u32,
    pub kind: u32,
    pub sym_index: u32,
    pub addend: i32,
    pub reserved: u64,
}

/// Output buffer for emitted machine code and relocations.
///
/// Exact byte layout (48 bytes):
/// - `+0`:  `data: *mut u8`
/// - `+8`:  `len: u64`
/// - `+16`: `cap: u64`
/// - `+24`: `relocs: *mut UirReloc`
/// - `+32`: `reloc_count: u64`
/// - `+40`: `reloc_cap: u64`
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CodeBuf {
    pub data: *mut u8,
    pub len: u64,
    pub cap: u64,
    pub relocs: *mut UirReloc,
    pub reloc_count: u64,
    pub reloc_cap: u64,
}

/// Register allocation & stack-frame plan produced by `uasm_regalloc`.
///
/// Exact byte layout (24 bytes):
/// - `+0`:  `phys_reg: *mut i8` (length `vreg_count`: physical register index or `-1` if spilled)
/// - `+8`:  `spill_slot: *mut i32` (length `vreg_count`: positive byte offset from `RBP`/`FP` base or negative offset depending on arch contract: we use **positive byte offset from frame local base** `slot_offset >= 0`, so every vreg `v` lives at `[rbp - 8 - slot_offset]` on x64 and `[sp + slot_offset]` on AArch64!)
/// - `+16`: `frame_size: u32` (16-byte aligned total stack frame size in bytes)
/// - `+20`: `callee_mask: u32` (bitmask of callee-saved registers used)
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct RegAllocResult {
    pub phys_reg: *mut i8,
    pub spill_slot: *mut i32,
    pub frame_size: u32,
    pub callee_mask: u32,
}

// Compile-time ABI layout verification (breaks build immediately if Rust & ASM ever drift).
const _: () = {
    assert!(size_of::<UirInst>() == 32);
    assert!(offset_of!(UirInst, op) == 0);
    assert!(offset_of!(UirInst, flags) == 1);
    assert!(offset_of!(UirInst, dst) == 2);
    assert!(offset_of!(UirInst, src1) == 4);
    assert!(offset_of!(UirInst, src2) == 6);
    assert!(offset_of!(UirInst, src3) == 8);
    assert!(offset_of!(UirInst, src4) == 10);
    assert!(offset_of!(UirInst, aux) == 12);
    assert!(offset_of!(UirInst, imm) == 16);

    assert!(size_of::<UirFunc>() == 48);
    assert!(offset_of!(UirFunc, name_ptr) == 0);
    assert!(offset_of!(UirFunc, name_len) == 8);
    assert!(offset_of!(UirFunc, insts) == 16);
    assert!(offset_of!(UirFunc, inst_count) == 24);
    assert!(offset_of!(UirFunc, vreg_count) == 32);
    assert!(offset_of!(UirFunc, param_count) == 36);
    assert!(offset_of!(UirFunc, local_bytes) == 40);
    assert!(offset_of!(UirFunc, flags) == 44);

    assert!(size_of::<UirReloc>() == 24);
    assert!(offset_of!(UirReloc, code_offset) == 0);
    assert!(offset_of!(UirReloc, kind) == 4);
    assert!(offset_of!(UirReloc, sym_index) == 8);
    assert!(offset_of!(UirReloc, addend) == 12);

    assert!(size_of::<CodeBuf>() == 48);
    assert!(offset_of!(CodeBuf, data) == 0);
    assert!(offset_of!(CodeBuf, len) == 8);
    assert!(offset_of!(CodeBuf, cap) == 16);
    assert!(offset_of!(CodeBuf, relocs) == 24);
    assert!(offset_of!(CodeBuf, reloc_count) == 32);
    assert!(offset_of!(CodeBuf, reloc_cap) == 40);

    assert!(size_of::<RegAllocResult>() == 24);
    assert!(offset_of!(RegAllocResult, phys_reg) == 0);
    assert!(offset_of!(RegAllocResult, spill_slot) == 8);
    assert!(offset_of!(RegAllocResult, frame_size) == 16);
    assert!(offset_of!(RegAllocResult, callee_mask) == 20);
};

extern "C" {
    /// Hand-crafted x86-64 assembly IR optimizer (`asm/ir_opt.S`).
    /// Performs constant folding, algebraic simplification, copy propagation, and DCE.
    /// Returns the number of instructions folded/eliminated.
    pub fn uasm_opt_func(func: *mut UirFunc) -> u64;

    /// Hand-crafted x86-64 assembly register allocator & frame layout pass (`asm/regalloc.S`).
    /// Assigns physical register IDs or deterministic stack spill slots (`spill_slot[v]`)
    /// and computes a 16-byte aligned `frame_size`. Returns 0 on success, <0 on error.
    pub fn uasm_regalloc(func: *const UirFunc, arch: u32, out: *mut RegAllocResult) -> i32;

    /// Hand-crafted x86-64 assembly x86-64 machine-code emitter (`asm/emit_x64.S`).
    /// Emits Win64-ABI x86-64 machine code directly into `out->data` and records call relocations.
    /// Returns 0 on success, <0 on error (e.g. -1 buffer overflow, -2 unsupported op, -3 bad label).
    pub fn uasm_emit_x64(
        func: *const UirFunc,
        alloc: *const RegAllocResult,
        out: *mut CodeBuf,
    ) -> i32;

    /// Hand-crafted x86-64 assembly AArch64 machine-code emitter (`asm/emit_arm64.S`).
    /// Emits AAPCS64 ARM64 32-bit instructions directly into `out->data` and records `CALL26` relocs.
    /// Returns 0 on success, <0 on error.
    pub fn uasm_emit_arm64(
        func: *const UirFunc,
        alloc: *const RegAllocResult,
        out: *mut CodeBuf,
    ) -> i32;
}
