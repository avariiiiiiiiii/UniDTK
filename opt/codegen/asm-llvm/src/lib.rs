//! `udtk-asm-llvm` — Zero-LLVM native compiler backend written in hand-crafted x86-64 assembly.

pub mod abi;
pub mod linker;
pub mod obj_coff;
pub mod obj_elf64;
pub mod parser;
pub mod rust_frontend;

use abi::{
    CodeBuf, RegAllocResult, UirFunc, UirInst, UirReloc, ARCH_AARCH64, ARCH_X86_64, FUNC_EXTERN,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Target {
    WindowsX64,
    AndroidArm64,
}

#[derive(Clone, Debug)]
pub struct FuncIr {
    pub name: String,
    pub insts: Vec<UirInst>,
    pub vreg_count: u32,
    pub param_count: u32,
    pub local_bytes: u32,
    pub flags: u32,
}

#[derive(Clone, Debug, Default)]
pub struct ModuleIr {
    pub funcs: Vec<FuncIr>,
}

#[derive(Clone, Debug)]
pub struct CompiledFunc {
    pub name: String,
    pub code: Vec<u8>,
    pub relocs: Vec<UirReloc>,
    pub flags: u32,
    pub frame_size: u32,
    pub folded_ops: u64,
}

#[derive(Clone, Debug)]
pub struct CompiledModule {
    pub target: Target,
    pub funcs: Vec<CompiledFunc>,
}

/// Runs the x86-64 assembly compiler pipeline (`uasm_opt_func` -> `uasm_regalloc` ->
/// `uasm_emit_x64` or `uasm_emit_arm64`) over every defined function in `module`.
pub fn compile_module(module: &mut ModuleIr, target: Target, optimize: bool) -> Result<CompiledModule, String> {
    let arch = match target {
        Target::WindowsX64 => ARCH_X86_64,
        Target::AndroidArm64 => ARCH_AARCH64,
    };

    let mut compiled = Vec::with_capacity(module.funcs.len());
    for f in &mut module.funcs {
        if (f.flags & FUNC_EXTERN) != 0 {
            compiled.push(CompiledFunc {
                name: f.name.clone(),
                code: Vec::new(),
                relocs: Vec::new(),
                flags: f.flags,
                frame_size: 0,
                folded_ops: 0,
            });
            continue;
        }

        let mut uir = UirFunc {
            name_ptr: f.name.as_ptr(),
            name_len: f.name.len() as u64,
            insts: f.insts.as_mut_ptr(),
            inst_count: f.insts.len() as u64,
            vreg_count: f.vreg_count,
            param_count: f.param_count,
            local_bytes: f.local_bytes,
            flags: f.flags,
        };

        let folded_ops = if optimize {
            unsafe { abi::uasm_opt_func(&mut uir) }
        } else {
            0
        };

        let vregs = (f.vreg_count as usize).max(1);
        let mut phys_reg = vec![-1i8; vregs];
        let mut spill_slot = vec![0i32; vregs];
        let mut alloc = RegAllocResult {
            phys_reg: phys_reg.as_mut_ptr(),
            spill_slot: spill_slot.as_mut_ptr(),
            frame_size: 0,
            callee_mask: 0,
        };

        let rc = unsafe { abi::uasm_regalloc(&uir, arch, &mut alloc) };
        if rc != 0 {
            return Err(format!("uasm_regalloc failed for '{}' (rc={rc})", f.name));
        }

        let code_cap = (f.insts.len().max(16)) * 64 + 1024;
        let reloc_cap = (f.insts.len().max(16)) + 64;
        let mut code = vec![0u8; code_cap];
        let mut relocs = vec![UirReloc::default(); reloc_cap];
        let mut buf = CodeBuf {
            data: code.as_mut_ptr(),
            len: 0,
            cap: code_cap as u64,
            relocs: relocs.as_mut_ptr(),
            reloc_count: 0,
            reloc_cap: reloc_cap as u64,
        };

        let rc = unsafe {
            match target {
                Target::WindowsX64 => abi::uasm_emit_x64(&uir, &alloc, &mut buf),
                Target::AndroidArm64 => abi::uasm_emit_arm64(&uir, &alloc, &mut buf),
            }
        };
        if rc != 0 {
            return Err(format!(
                "uasm_emit({target:?}) failed for '{}' (rc={rc})",
                f.name
            ));
        }

        code.truncate(buf.len as usize);
        relocs.truncate(buf.reloc_count as usize);

        compiled.push(CompiledFunc {
            name: f.name.clone(),
            code,
            relocs,
            flags: f.flags,
            frame_size: alloc.frame_size,
            folded_ops,
        });
    }

    Ok(CompiledModule {
        target,
        funcs: compiled,
    })
}
