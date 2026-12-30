# `udtk-asm-llvm` — Zero-LLVM Compiler Backend in Hand-Crafted x86-64 Assembly

## Architecture
Every core compiler backend pass is written in **real Intel-syntax x86-64 assembly** (Win64 ABI, assembled via `build.rs` with zero LLVM runtime/library linkage):
- `asm/ir_opt.S` — `uasm_opt_func`: constant folding (`ConstI64` propagation + arithmetic/bitwise/comparison folding), algebraic identities (`x + 0`, `x - 0`, `x * 1`, `x * 0`, `x ^ x`, `x - x`), copy propagation (`Mov`), and dead-code marking (`FLAG_DEAD`).
- `asm/regalloc.S` — `uasm_regalloc`: computes liveness intervals `[first_def, last_use]` for every virtual register `0..vreg_count`, allocates volatile/callee-saved registers or stack spill slots (`spill_slot[v] = slot_index * 8`), reserves `local_bytes` for `Alloca`, and rounds `frame_size` up to 16-byte alignment (including Win64 32-byte shadow space for `ARCH_X86_64`, or AAPCS64 FP/LR save area for `ARCH_AARCH64`).
- `asm/emit_x64.S` — `uasm_emit_x64`: direct binary x86-64 machine-code encoder targeting Win64 ABI (`RCX, RDX, R8, R9` params, `RAX` return, `RBP` frame pointer, 32-byte shadow space before `call`, two-pass `jmp`/`jnz` relative rel32 label patching, `UirReloc` emission for `RELOC_X64_REL32_CALL`).
- `asm/emit_arm64.S` — `uasm_emit_arm64`: direct binary AArch64 (ARM64) 32-bit instruction encoder written IN x86-64 assembly targeting Android AAPCS64 (`X0..X3` params, `X0` return, `STP X29, X30, [SP, #-16]!`, `MOVZ`/`MOVK` 64-bit immediates, two-pass `B`/`CBNZ` immediate patching, `BL` with `RELOC_ARM64_CALL26`).

## Spill-Slot & Frame Contract (Shared by `regalloc.S`, `emit_x64.S`, `emit_arm64.S`)
To guarantee 100% deterministic interop between `regalloc.S` and both emitters:
- Every vreg `v` (`0..vreg_count`) gets a unique 8-byte home slot offset `spill_slot[v] = (v * 8)` (so even register-allocated vregs have a known valid home slot across calls, OR spilled vregs live at `spill_slot[v]`).
- Specifically:
  - **x86-64 Win64 frame (`emit_x64.S`):**
    - Prologue:
      - `push rbp` (`55`)
      - `mov rbp, rsp` (`48 89 E5`)
      - `sub rsp, frame_size` (`48 81 EC <imm32>`) where `frame_size` is a multiple of 16 and `>= ((vreg_count * 8 + local_bytes + 47) & !15)` (reserves local/spill area directly below `rbp`, PLUS 32 bytes of Win64 shadow space at `[rsp..rsp+32]`).
    - Vreg `v` home address: `[rbp - 8 - spill_slot[v]]` (i.e. `[rbp - 8 - v*8]`).
    - `Alloca` local area starts at `rbp - 8 - (vreg_count * 8) - local_bytes + imm` (aligned to 8 bytes).
    - Because `push rbp` aligns `rsp` from `16n + 8` (Win64 call entry) to `16n`, subtracting a multiple-of-16 `frame_size` keeps `rsp` **16-byte aligned** at every `call` site with `[rsp..rsp+32]` ready as the Win64 shadow space!
  - **AArch64 Android AAPCS64 frame (`emit_arm64.S`):**
    - Prologue:
      - `stp x29, x30, [sp, #-16]!` (`FD 7B BF A9`)
      - `mov x29, sp` (`FD 03 00 91`)
      - `sub sp, sp, #frame_size` (using `sub` immediate or `movz/sub` if `> 4095`), where `frame_size` is a multiple of 16 and `>= ((vreg_count * 8 + local_bytes + 15) & !15)`.
    - Vreg `v` home address: `[sp + spill_slot[v]]` (offset `0, 8, 16, ...` — all multiples of 8, valid for `LDR/STR Xt, [SP, #imm12*8]` up to 32 KiB!).
    - `Alloca` local area starts at `sp + ((vreg_count * 8 + 7) & !7) + imm`.
    - Epilogue:
      - `mov sp, x29` (`BF 03 00 91`)
      - `ldp x29, x30, [sp], #16` (`FD 7B C1 A8`)
      - `ret` (`C0 03 5F D6`)

## Register Allocation Hints (`phys_reg[v]`)
- `uasm_regalloc` computes real live intervals `[first_def[v], last_use[v]]` and assigns:
  - On `ARCH_X86_64`: `0..=3` for non-call-crossing hot vregs (mapped to `r10, r11, r8, r9` or `rbx, rsi, rdi, r12`), `-1` for spilled/call-crossing vregs.
  - On `ARCH_AARCH64`: `0..=5` for hot vregs (`x19..x24` or `x9..x14`), `-1` for spilled.
- Both `emit_x64.S` and `emit_arm64.S` honor `alloc` (`frame_size`, `spill_slot`, `phys_reg`, `callee_mask`) cleanly!

## Native Object Writers (Zero Dependencies)
- `src/obj_coff.rs`: emits standard PE/COFF x86-64 `.obj` files (`IMAGE_FILE_MACHINE_AMD64`, `.text`, `.pdata`/`.xdata`, `IMAGE_REL_AMD64_REL32`, external & defined symbols) directly linkable by `rust-lld -flavor link`!
- `src/obj_elf64.rs`: emits standard ELF64 AArch64 `.o` files (`EM_AARCH64`, `.text`, `.rela.text` `R_AARCH64_CALL26`, `.symtab`, `.strtab`, 16-byte/4096-byte alignment) directly linkable by NDK `aarch64-linux-android29-clang` (`-Wl,-z,max-page-size=16384`) into executable Android ARM64 binaries & shared libraries!

## Driver & Frontend (`src/`)
- `src/parser.rs`: `.uir` textual IR parser/printer (LLVM-like readable SSA IR).
- `src/rust_frontend.rs`: clean Rust-subset compiler frontend (`fn`, `extern "C" fn`, `let`, `let mut`, `if`/`else`, `while`, `return`, arithmetic, comparisons, bitwise, pointers/indexing, recursion, multi-function calls) lowering directly into `UirModule` (`Vec<UirFunc>`).
- `src/linker.rs`: invokes `rust-lld` (Windows `.exe`) or Android NDK `clang` (Android ARM64 executable/`.so`) directly — zero Cargo, zero LLVM!
- `src/main.rs`: `udtk-asmc` CLI (`build`, `run`, `emit-ir`, `bench`) + full differential test suite!
