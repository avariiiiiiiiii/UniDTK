# Plan: `rustc_codegen_asm` — the owned Zero-LLVM codegen spine

> **Status:** Stage 0 (the standalone `udtk-asm-llvm` compiler, session 187) is complete and verified. This master plan supersedes the three-stage sketch approved in session 188: it keeps those stages as Phases 2–4, hardens the core first, and drives the arc all the way to a production `-asm` engine inside `udtk build`.

## Goal

Turn the hand-crafted x86-64 assembly backend under `opt/codegen/asm-llvm/` into the codegen spine of UniDTK:

1. A loadable `rustc` codegen plugin (`rustc_codegen_asm.dll`, invoked with `-Zcodegen-backend=`) that compiles real UniDTK crates without LLVM and without rewriting a single line of Rust source.
2. The hot passes — optimizer, register allocator, both machine-code emitters — stay hand-written x86-64 assembly (`asm/ir_opt.S`, `asm/regalloc.S`, `asm/emit_x64.S`, `asm/emit_arm64.S`). Only the thin MIR bridge touches `rustc_private`.
3. An opt-in `-asm` engine on `udtk build` next to `-forge`, following [install.one-build-command](../reference/install.md#r-install.one-build-command) and [install.no-absolute-paths](../reference/install.md#r-install.no-absolute-paths), with the core and modules untouched.

The kernel, modules, storage and IPC contracts are not affected by anything here: the backend is a build-time tool, so [kernel.stable-api](../reference/kernel.md#r-kernel.stable-api) is trivially preserved and no module source changes at any phase.

## Position: our backend next to forge

Two Zero-LLVM tracks exist and they serve different purposes:

| | forge (adapted `0xtlt/forge` fork) | `udtk-asm-llvm` (own core) |
| :--- | :--- | :--- |
| Where | `GitHub/Contribution/forge`, binaries-only in UniDTK | `opt/codegen/asm-llvm/` (this repo) |
| Language | Rust crates (`rustc_private` throughout) | hand-written x86-64 assembly passes + thin Rust driver |
| Today | builds the whole workspace Zero-LLVM, `udtk build -forge`, CI runs its engine | standalone Rust-subset compiler, 55 tests, 5 benchmarks |
| Role | the production Zero-LLVM engine until parity, and the reference architecture | the strategic end state: fully-owned, nightly-independent core |

forge already proves the hard part is feasible: real crates lower from MIR to a non-LLVM IR and run (session 187 built all six Windows release binaries with zero LLVM fallbacks). Our plugin mirrors forge's bridge shape — the same nightly pin (`nightly-2026-11-13`, `rustc-dev` + `llvm-tools` + `rust-src`, pinned in forge's `rust-toolchain.toml`), the same `rustc_codegen_ssa` scaffolding for monomorphization, CGU partitioning and worker threads, the same per-CGU object feeding into rustc's normal linker invocation (see forge's `ARCHITECTURE.md` and `crates/rustc_codegen_forge/src/{backend,base,driver}.rs`). What it replaces is the codegen core: forge's Rust `forge-opt`/`forge-codegen`/`forge-x86_64` layers become our four assembly passes over the 32-byte `UirInst` contract.

## What exists today (verified)

- Core (`opt/codegen/asm-llvm/`): four assembly passes — `uasm_opt_func` (constant folding with label barriers, algebraic identities, copy propagation, dead-code marking), `uasm_regalloc` (two-pass liveness, volatile-register hints, deterministic `spill_slot[v] = v*8` homes, 16-byte aligned frames), `uasm_emit_x64` (Win64 ABI, two-pass branch fixups, call relocations), `uasm_emit_arm64` (AAPCS64, `B`/`CBNZ` patching, `CALL26` relocations).
- ABI contract (`src/abi.rs`, `SPEC.md`): 31 opcodes, 32-byte `UirInst`, compile-time `size_of`/`offset_of!` assertions locking the layout to the `.equ` tables in the assembly.
- Frontend and IR: `src/rust_frontend.rs` (Rust subset → `UirModule`), `src/parser.rs` (`.uir` text, lossless round-trip).
- Object writers and linker: `src/obj_coff.rs` (PE/COFF AMD64, one `.text` section, `REL32` call relocs), `src/obj_elf64.rs` (ELF64 AArch64, 16 KiB alignment, `CALL26`), `src/linker.rs` (`rust-lld -flavor link /NODEFAULTLIB` for CRT-free Windows executables, NDK `clang` for Android).
- Driver: `udtk-asmc` (`build`, `emit-ir`, `run`, `bench`), 55/55 tests, live benchmarks: IR→machine-code 7–21 µs per function, whole-suite compile+link 755.76 ms vs `rustc -O` 1032.27 ms.

Known gaps that block real crates (each becomes a work item below):

- The IR is 64-bit words only: no sub-word loads/stores, no casts, no floats, no `i128`, no atomics.
- Calls: at most 4 arguments, no indirect calls, no aggregate-by-value or `sret` returns.
- No module data: no `.rdata`/`.data`, so no statics, no vtables, no string literals.
- `SPEC.md` overstates the COFF writer: it claims `.pdata`/`.xdata`, the code emits `.text` only. No COMDAT either, so generic functions duplicated across CGUs cannot link.
- Fixed-size assembly tables (256 labels in the emitters, 512 vregs in the register allocator, frontend caps at 240) are too small for real-crate functions.
- The shipped profile is `panic = "unwind"` (`Cargo.toml`), while the backend path is `panic = "abort"` first.

## Tracks

- **Track A — the core** (`opt/codegen/asm-llvm/`): ABI v2 surface, optimizer depth, register allocator v2, emitters, object writers, linker, budgets.
- **Track B — the plugin** (`opt/codegen/asm-llvm/rustc_codegen_asm/`): MIR → `UirModule` bridge, `FnAbi` plumbing, allocations, panic path.
- **Track C — Android ARM64 parity**: every core and plugin capability mirrored for the AArch64 emitter and ELF64 writer, ending on the live device.
- **Track V — verification spine**: conformance corpus, safe-Rust reference interpreter, differential and fuzz harnesses, live CLI gates.

## The gate ladder

| Gate | Meaning | Phase |
| :---: | :--- | :---: |
| G0 | Standalone conformance corpus + fuzz green on ABI v2, both targets | 1 |
| G1 | Plugin compiles and runs a `no_std fn main` with zero LLVM | 2 |
| G2 | Plugin compiles and runs a `std` `println!` program (leaf crate through the plugin, prebuilt `std` linked) | 2 |
| G3 | `unidtk-api` unit tests green through the plugin | 3 |
| G4 | `vpn-helper` built by the plugin runs its live start/stop/boot-start flows | 3 |
| G5 | Asm-built `udtk.exe` passes the live CLI gates side-by-side with the shipped CLI | 4 |
| G6 | ARM64 corpus parity + probe library on the device + `unidtk-api` tests on ARM64 | 5 |
| G7 | `udtk build -windows` with the `-asm` engine green in CI | 6 |

The ladder is also a panic-tolerance ladder. The workspace profile is `panic = "unwind"`, and the plugin path starts with `-C panic=abort`. The binaries are ordered so the abort-tolerant ones gate first: `vpn-helper` (short-lived, per-invocation), `unidtk-tg-worker` (already isolated in a Job Object with idle unload), `udtk` (stateless CLI). The kernel and the UI host wait for the Phase 7 unwinding decision.

## Phases and work items

One work item is one session's worth of work, ending with the whole crate test suite plus the touched corpus families green. Sizes are estimates.

### Phase 0 — Truth and scaffolding

- **W1 — Make the docs match the code, add `selftest`:** correct the `SPEC.md` COFF claims (`.text` only today); add a `selftest` subcommand to `src/main.rs` that compiles and runs the full conformance corpus in one command and prints a per-family report. Exit: report green; no doc claim without a test behind it.
- **W2 — Uir validator:** `src/validate.rs`, a safe-Rust legality checker run before any assembly pass touches a module (opcode range, vreg bounds against `vreg_count`, label use/def, `Call` argument presence, `Alloca` sanity); wired into `compile_module` and exposed as `udtk-asmc validate`. Exit: every corpus and fuzz module validates; malformed modules are rejected with named errors.

### Phase 1 — Core surface, ABI v2

- **W3 — Reference interpreter and fuzz harness:** `src/interp.rs`, a safe-Rust interpreter of the same word machine; `udtk-asmc fuzz --seed N` generates bounded-valid random `UirModule`s, executes interpreter vs emitted Windows binary, and compares exit codes. This is the soundness net for the assembly passes — it catches emitter bugs without any frontend involvement. Exit: 1000 seeds green; interpreter agrees with the existing frontend tests.
- **W4 — Sub-word memory and casts:** opcodes `Load8/16/32`, `Store8/16/32` (width and extension mode in `aux`), `Zext`, `Sext`, `Trunc` in `abi.rs`, folding rules in `ir_opt.S`, encoders in both emitters (`movzx`/`movsx`/`mov r/m8..32`; `ldrb`/`ldrh`/`ldrsw`/`strb`/`strh`), mnemonics in `parser.rs`, `i32`-shaped locals in `rust_frontend.rs`. Exit: corpus family "typed memory" green on both targets.
- **W5 — Wide and indirect calls:** stack arguments past the register ones (Win64 caller writes `[rsp+32..]`, callee reads params 5+ at `[rbp+48..]`; ARM64 SP-relative pairs), plus `CallIndirect` (target address in `src1`). Exit: corpus families "wide calls" and "indirect dispatch" green.
- **W6 — Module data:** `statics` on `ModuleIr` (name, bytes, relocs, writable, alignment), `.rdata`/`.data` sections in `obj_coff.rs` and `obj_elf64.rs`, new reloc kinds (`RELOC_X64_REL32_DATA`; `RELOC_ARM64_ADRP` + `RELOC_ARM64_ADD` as a pair), and address-materialization emission. Exit: binaries read their own static tables; strings and vtables link.
- **W7 — Stack probes and budget audit:** `__chkstk` prologue for frames ≥ 4096 bytes (Win64) and a 4 KiB probe loop (ARM64, the pattern forge-aarch64 uses); raise the fixed tables (labels 256 → 1024, vregs 512 → 2048) across all four `.S` passes with their stack frames resized, and lift the frontend's 240 cap. Exit: a 900-local stress function compiles; large frames probe correctly.
- **W8 — COFF for real crates:** COMDAT sections (`IMAGE_COMDAT_SELECT_ANY`, `@feat.00`) so generic functions can appear in many CGUs, associative `.pdata`/`.xdata` with fixed-prologue unwind codes (making the `SPEC.md` claim true), ELF64 section-group parity in `obj_elf64.rs`. Exit: two objects with duplicate generic symbols link cleanly; `llvm-readobj` validates the unwind chain. **Gate G0.**

### Phase 2 — The plugin MVP

- **W9 — Plugin skeleton:** `rustc_codegen_asm/` as its own crate inside the codegen workspace (its own `rust-toolchain.toml` pinning `nightly-2026-11-13` + `rustc-dev` + `llvm-tools` + `rust-src`), `crate-type = "dylib"`, `__rustc_codegen_backend` implementing `CodegenBackend` over the `rustc_codegen_ssa` scaffolding, mirroring forge's `{backend,base,driver}.rs` split; metadata stays rustc-owned. Exit: the plugin loads through `-Zcodegen-backend=` and compiles one leaf function.
- **W10 — MIR lowering:** mono items and CGUs from `tcx`; locals → vregs with a width/signedness table; places and projections → address arithmetic; rvalues → `UirInst`s; terminators: `Return`, `Goto` → `Jmp`, `SwitchInt` → `BrIf` chains, `Call`, `Unreachable` → `ud2`, `Assert` → the panic path. Exit: **G1** — a `no_std fn main` runs.
- **W11 — ABI plumbing:** consume `tcx.fn_abi_of_instance` for argument and return placement — by-value aggregates, `sret` indirect returns, register classes; `extern "C"` and Rust ABI. Exit: a C-ABI probe corpus compiled three ways (our emitter, `clang -c`, forge's `abi.rs` table) agrees.
- **W12 — Allocations and statics:** rustc const-eval allocations → `.rdata`/`.data` blobs with internal relocations; `static mut`; ZST edge cases. Exit: **G2** — a `std` program with `println!` runs (leaf crate through the plugin, prebuilt `std` linked by rustc's normal invocation).
- **W13 — Panic path and differential harness:** `panic_fmt`/`abort` lowering with no landing pads; `udtk-asmc diff` compiles each corpus program both through `rustc` + LLVM and through the plugin, runs both, and compares exit codes. Exit: the whole corpus is differentially green.

### Phase 3 — First real crates

- **W14 — Scalar floats:** an FPR vreg class; `FAdd`, `FSub`, `FMul`, `FDiv`, `FCmp`, `FCvt`, `FSqrt` with the xmm0–xmm5 working set on Win64 and scalar V registers on ARM64; FP arguments and returns per each ABI; values still live in 8-byte home slots. Exit: the float corpus family is green on both targets; `f64` formatting works in a `std` program.
- **W15 — `i128`/`u128`:** two-word ABI passing and lowering to compiler-builtins calls (`__addti3`, `__multi3`, `__udivti3`, …) linked from the prebuilt sysroot. Exit: the `i128` corpus family is green.
- **W16 — Atomics and fences:** `lock xadd`/`xchg`/`cmpxchg` and fences on x64; `ldaxr`/`stlxr`/`dmb` on ARM64; the whole `core::sync::atomic` surface. Exit: a spin-lock test passes on both targets.
- **W17 — Fat pointers, slices, `dyn`:** two-word values (pointer + length, pointer + vtable), `CallIndirect` through vtables, `&str`/`&[u8]` passing, upcasts. Exit: a vtable-dispatch corpus is green.
- **W18 — `unidtk-api` gate:** compile `core/api` and its tree (serde, serde_json, dirs, tokio) with the plugin and run its unit tests, fixing what falls out. Exit: **G3**.
- **W19 — `vpn-helper` gate:** build the `vpn-helper` toolchain binary with the plugin and exercise its live `start`/`stop`/`boot-start` flows on a scratch `--data` directory (PID file, nonce, done-file protocol — no real VPN engine started). Exit: **G4** — behavior identical to the LLVM-built helper.

### Phase 4 — The first shipped binary: `udtk.exe`

- **W20 — Win32 FFI surface:** `extern "system"` imports, `repr(C)` aggregates by value, the `windows`-crate const tables, and raw-blob `global_asm` passthrough (whole-item assembly with extern symbol references — the pattern `ring` uses). Exit: a Win32 probe corpus plus a `ring`-dependent test crate build and run.
- **W21 — Aggregate ABI completion:** full Win64 classification cross-checked three ways (our emitter vs `clang`-compiled objects vs forge's `abi.rs`). Exit: the three-way table matches 100%.
- **W22 — Register allocator v2:** real linear-scan assignment over live intervals with callee-saved save/restore (`callee_mask` becomes live), move coalescing, selectable with `--regalloc=v1|v2`; v1 stays the default until the bench gate passes. Exit: measurably fewer spill accesses on record-heavy cases with zero exit-code regressions.
- **W23 — `udtk.exe` through the plugin:** the CLI's whole dependency tree (TCP IPC, JSON, `pulldown-cmark`, `png`, `ring`, `sha2`, `url`, `base64`, `chrono`) lowers. Exit: **G5** — the asm-built CLI passes `udtk doctor -ping`, `udtk doctor --host`, `udtk logs --limit`, and `udtk doc --check` against the live installed core, side-by-side with the shipped CLI.
- **W24 — Differential soak:** a repeatable `udtk-asmc diff` run over the whole corpus and bench, both targets, crash-only exit-code parity report. Exit: seven consecutive green soak runs.

### Phase 5 — Android ARM64 parity

- **W25 — ARM64 mirror:** every Phase 1–4 opcode in `emit_arm64.S` and `obj_elf64.rs` — sub-word memory, wide calls, `ADRP`+`ADD` data relocations, atomics, scalar FP, `i128` calls, stack probes, section groups. Exit: the ARM64 corpus equals the Windows corpus.
- **W26 — AAPCS64 aggregates and HFAs:** classification via `fn_abi`, cross-checked against the NDK `clang`. Exit: the AAPCS64 probe corpus is green.
- **W27 — Device gates:** `adb push` the ARM64 corpus and the probe `.so` to the OnePlus Pad 2 and run them; run the `unidtk-api` test binary through `adb shell`. Exit: **G6**.

### Phase 6 — Production integration

- **W28 — The `-asm` engine on `udtk build`:** engine selection next to `-forge` (one command, [install.one-build-command](../reference/install.md#r-install.one-build-command); plugin discovery through the checkout and environment, no absolute paths, [install.no-absolute-paths](../reference/install.md#r-install.no-absolute-paths)). The engine implies `-C panic=abort` for the crates it compiles; v1 covers the panic-tolerant binaries only (`vpn-helper`, `unidtk-tg-worker`, `udtk`), and the kernel and UI host stay on the LLVM/forge path. Exit: the canonical build produces dev-run binaries and passes the live gates with them in place.
- **W29 — CI job:** a dedicated workflow job (manual + weekly) that builds `vpn-helper` and `udtk` with the `-asm` engine and runs their gates, publishing the metrics. Exit: green CI run recorded in [status](../status.md).
- **W30 — Performance and size pass:** cold and incremental codegen time on `unidtk-api` and `vpn-helper` against LLVM and forge; the regalloc v2 default decision; code size within +15% of LLVM pre-strip. Exit: targets recorded and tracked in [status](../status.md).
- **W31 — Documentation:** the build chapter and the `udtk` book learn the engine flag; every work item above lands its own session entry. Exit: `udtk doc --check` green. **Gate G7.**

### Phase 7 — Horizon (unscheduled, decision points with the user)

- **H1 — Unwinding on Win64:** SEH landing pads over the `.pdata`/`.xdata` from W8, `invoke` semantics — the door to the shipped `panic = "unwind"` profile for the kernel and UI host. This is a genuine product decision (abort-on-panic vs unwind semantics for a desktop shell) and gets asked, not assumed.
- **H2 — `unidtk-tg-worker` (tokio stress) and the kernel `unidtk.exe`.**
- **H3 — SIMD vectors for the Rune hot crates and `unidtk-ui.exe`** — the full release set on the owned backend.
- **H4 — Jump tables for dense `SwitchInt`, branch layout, and peephole round two.**

## Verification spine (how every item proves itself)

1. **Unit tests** — the 55 existing tests stay green through every item; each new opcode or reloc adds its own emitter/writer/interpreter tests.
2. **Conformance corpus** — table-driven programs per construct under `tests/`, compiled and executed through `udtk-asmc selftest`, the fuzz harness, and (from Phase 2) `udtk-asmc diff` against `rustc` + LLVM. A construct is "supported" only when its corpus family is green on both targets.
3. **Reference interpreter** — `src/interp.rs` is the semantic oracle for the assembly passes; any disagreement is a bug in one of the two, never a pass condition.
4. **Benchmarks** — the five-program suite stays the µs gate (IR→machine-code per function); regressions beyond 2× block the item that caused them.
5. **Live gates** — from G4 on, artifacts are exercised against the real installed application exactly like a QA user: the CLI commands from [the `udtk` book](../udtk/README.md), screenshots, log checks, and for W28+ the full canonical build-and-install cycle.

## Risks

| Risk | Mitigation |
| :--- | :--- |
| `rustc_private` API churn breaks the plugin | The pin moves with forge (both re-pin together); the bridge is one crate; the assembly core has no `rustc_private` at all |
| Win64/AAPCS64 aggregate ABI bugs corrupt real data | W11/W21 probe corpora cross-checked against `clang` and forge's `abi.rs` before any crate gate |
| `global_asm` crates (`ring`) block the CLI gate | W20 raw-blob passthrough covers the whole-item pattern first; full template expansion only if a real crate needs it |
| Panic model mismatch with the shipped profile | `-asm` v1 declares `-C panic=abort` and gates only abort-tolerant binaries; the ladder defers kernel/UI to H1 |
| Fixed assembly tables overflow on real functions | W7 raises budgets before the plugin exists; the validator (W2) makes any overflow a named error, never a silent miscompile |
| Proc-macro crates dragged through the backend on clean builds | Build scripts and proc macros reuse the cached LLVM-built host artifacts from the normal workspace builds; CI warms the cache before the `-asm` job |
| Register allocator v2 regresses the µs gate | v1 stays selectable and default until W22's bench gate passes |
| Scope creep into linkers or LTO | Explicit non-goals below |

## Non-goals

- No own linker: `rust-lld` (Windows) and the NDK `clang` driver (Android) stay. "Zero-LLVM" here means zero LLVM *codegen*, the same line forge draws.
- No LTO, no debug info (PDB/DWARF) in v1 — the shipped profile already strips symbols.
- No varargs, no 32-bit x86, no wasm (forge covers wasm), no rewriting Rust sources, and `std` itself never passes through the backend: the prebuilt sysroot `std` links as-is, the plugin compiles the leaf crates.

## Guardrails

- `opt/codegen/asm-llvm/` keeps its own `[workspace]` and zero external crates in the core; `rustc_private` lives only inside `rustc_codegen_asm/`.
- The toolchain, core, and modules stay untouched until Phase 6 adds the opt-in engine flag; no build path changes for anyone not passing it.
- Every session logs to [sessions](../sessions.md) per the house standard; this plan changes only by recording what moved in a session, not by silent edits.
