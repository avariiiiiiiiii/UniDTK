# Plan: `rustc_codegen_asm` (Zero-LLVM x86-64 Assembly Backend)

> **Status:** Planned (Stage 0 standalone compiler `opt/codegen/asm-llvm/` complete and verified in session 187; Stage 1+ approved in session 188, stays inside `opt/codegen/asm-llvm/`).

## Goal

Turn the hand-crafted x86-64 assembly backend under `opt/codegen/asm-llvm/` into a loadable `rustc` codegen plugin (`rustc_codegen_asm.dll`, invoked via `rustc -Z codegen-backend=...`) that replaces LLVM for UniDTK crates without rewriting Rust source code.

## Existing foundation (Stage 0 — complete)

- Hand-written Intel-syntax x86-64 Win64-ABI assembly passes (`opt/codegen/asm-llvm/asm/`):
  - `ir_opt.S` — constant folding, algebraic identities, copy propagation, dead-code marking.
  - `regalloc.S` — liveness intervals, register hints, 16-byte aligned frame layout.
  - `emit_x64.S` — direct x86-64 Win64 machine-code emitter + two-pass branch fixups.
  - `emit_arm64.S` — direct AArch64 AAPCS64 machine-code emitter.
- Pure-`std` object writers (`src/obj_coff.rs` PE/COFF, `src/obj_elf64.rs` ELF64 AArch64 with 16 KiB `LOAD` alignment) and linker driver (`src/linker.rs`).
- Verified `55/55` tests and `5/5` live Windows x64 benchmarks (`6–22 µs` IR→machine-code, `1,024 B` native `.exe`, `574.5 KB` `udtk-asmc.exe`, zero external crates).

## Roadmap

### Stage 1 — `rustc` MIR → `UirModule` bridge (MVP)

**Target toolchain:** `nightly-2026-11-13-x86_64-pc-windows-msvc` (already installed locally with `rustc-dev` and `llvm-tools`).

1. **Plugin crate (`opt/codegen/asm-llvm/rustc_codegen_asm/`):**
   - `crate-type = ["dylib"]`, exporting `__rustc_codegen_backend` implementing `rustc_codegen_ssa::traits::CodegenBackend`.
   - Direct MIR lowering (`BasicBlock`, locals/places, `BinaryOp`/`UnaryOp`, `SwitchInt`, `Call`, `Cast`, `Load`/`Store`, `.rdata`/`.data` statics, external symbols) into `UirModule`.
2. **ASM core & COFF writer extensions (`src/abi.rs`, `asm/emit_x64.S`, `src/obj_coff.rs`):**
   - Sub-64-bit loads/stores (`i8`/`u8`/`i16`/`u16`/`i32`/`u32`) plus sign/zero extension and narrowing casts.
   - Win64 stack arguments (`> 4` parameters) and indirect calls (`call rax`).
   - `.rdata` and `.data` sections with `IMAGE_REL_AMD64_REL32` data/symbol relocations.
   - MSVC `__chkstk` probe sequence for frames `>= 4096` bytes (`mov eax, <frame>; call __chkstk; sub rsp, <frame>`).
3. **Stage 1 exit gate:**
   - Real `rustc +nightly-2026-11-13 -Z codegen-backend=rustc_codegen_asm.dll` compiles a `no_std` and basic `std` Rust program into a runnable Windows x64 `.exe` with zero LLVM invocation.

### Stage 2 — First real UniDTK crates

1. **Language & ABI coverage:**
   - `f32`/`f64` scalar SSE2 arithmetic and conversions in `emit_x64.S`.
   - `i128`/`u128` helpers and core atomic ops (`lock cmpxchg` / `xadd` / fences).
   - Fat pointers, slice metadata, `dyn Trait` vtable indirect calls, jump tables for dense `SwitchInt`, `panic=abort`.
2. **Stage 2 exit gate:**
   - Compile and pass unit tests for `unidtk-api` (`core/api`) via `rustc_codegen_asm.dll`.
   - Build and run a real `vpn-helper.exe` binary through `rustc_codegen_asm.dll`.

### Stage 3 — Android ARM64 parity & `udtk build` integration

1. Mirror all Stage 1–2 opcodes and data relocations in `asm/emit_arm64.S` and `src/obj_elf64.rs` (preserving `x18` reservation, 4 KiB stack probes, and `Align = 0x4000` 16 KiB `LOAD` segments).
2. Wire an explicit opt-in backend flag into `udtk build` alongside `-forge` (`r[install.one-build-command]`, `r[install.no-absolute-paths]`), keeping the core and modules untouched.

## Guardrails

- Keep `opt/codegen/asm-llvm/` in its own `[workspace]` so UniDTK's root workspace and core boundaries (`r[kernel.core-invisible]`, `r[modules.no-module-to-module]`) stay clean.
- Preserve zero external crates inside the core ASM engine (`opt/codegen/asm-llvm/Cargo.toml`); isolate `rustc_private` strictly to `opt/codegen/asm-llvm/rustc_codegen_asm/`.
- Never commit `target*` directories (`opt/codegen/**/target*` stays in `.gitignore`).
