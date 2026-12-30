//! Zero-dependency Windows x64 PE/COFF object (`.obj`) writer.
//!
//! Emits a clean `IMAGE_FILE_MACHINE_AMD64` (`0x8664`) COFF object file using
//! pure `std`, directly linkable by `rust-lld -flavor link` (and MSVC `link`).
//!
//! Layout: COFF header, one `.text` section header, `.text` raw data (all
//! defined functions concatenated, 16-byte aligned with `0xCC` padding),
//! COFF relocations (`IMAGE_REL_AMD64_REL32 = 0x0004`), the COFF symbol table
//! (18 bytes per symbol) and the COFF string table (for names longer than
//! 8 bytes). `FUNC_EXPORT` definitions are `IMAGE_SYM_CLASS_EXTERNAL (2)`;
//! defined non-exported functions are `IMAGE_SYM_CLASS_STATIC (3)`;
//! `FUNC_EXTERN` functions are undefined externals (`SectionNumber = 0`,
//! `StorageClass = 2`).
//!
//! Relocation contract with `uasm_emit_x64` (`asm/emit_x64.S`): each
//! `UirReloc { code_offset, kind: RELOC_X64_REL32_CALL, sym_index, addend }`
//! marks the 4-byte rel32 field at byte offset `code_offset` inside that
//! function's code; `sym_index` is the callee's index in
//! `CompiledModule.funcs`. COFF stores the relocation addend implicitly in
//! the relocated field itself, so this writer patches `addend` into the
//! field before emitting the relocation entry; the linker then computes
//! `disp = S + addend - (P + 4)` (standard x86 call semantics: a plain
//! `call sym` uses addend = 0, giving `disp = S - (P + 4)`).

use crate::abi::{FUNC_EXTERN, FUNC_EXPORT, RELOC_X64_REL32_CALL};
use crate::{CompiledModule, Target};

const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;

const IMAGE_SCN_CNT_CODE: u32 = 0x0000_0020;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SCN_ALIGN_16BYTES: u32 = 0x0050_0000;

const IMAGE_REL_AMD64_REL32: u16 = 0x0004;

const IMAGE_SYM_CLASS_EXTERNAL: u8 = 2;
const IMAGE_SYM_CLASS_STATIC: u8 = 3;

/// `IMAGE_SYM_DTYPE_FUNCTION << 8`.
const IMAGE_SYM_TYPE_FUNCTION: u16 = 0x20;

const COFF_HEADER_SIZE: usize = 20;
const SECTION_HEADER_SIZE: usize = 40;
const SYMBOL_SIZE: usize = 18;
#[allow(dead_code)]
const RELOC_SIZE: usize = 10;

struct CoffSym {
    name: String,
    value: u32,
    sec_num: i16, // 1-based section index, 0 = undefined
    typ: u16,
    class: u8,
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_i16(v: &mut Vec<u8>, x: i16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn pad_to(v: &mut Vec<u8>, align: usize, fill: u8) {
    while v.len() % align != 0 {
        v.push(fill);
    }
}

/// Writes `module` as a Windows x64 COFF `.obj` file image.
///
/// Returns the complete object file, or a descriptive error on any contract
/// violation (wrong target arch, bad reloc kind/offset/symbol, relocs on an
/// undefined function, more than 65535 relocations).
pub fn write_coff_obj(module: &CompiledModule) -> Result<Vec<u8>, String> {
    if module.target != Target::WindowsX64 {
        return Err(format!(
            "write_coff_obj: module target {:?} is not WindowsX64",
            module.target
        ));
    }

    // ---- .text: concatenate defined functions, 16-byte aligned, 0xCC padding ----
    let mut text: Vec<u8> = Vec::new();
    // text offset of each defined function; None for externs.
    let mut func_off: Vec<Option<u32>> = Vec::with_capacity(module.funcs.len());
    for f in &module.funcs {
        if (f.flags & FUNC_EXTERN) != 0 {
            if !f.code.is_empty() {
                return Err(format!(
                    "write_coff_obj: extern function '{}' must have empty code",
                    f.name
                ));
            }
            func_off.push(None);
            continue;
        }
        pad_to(&mut text, 16, 0xCC);
        let off = text.len() as u32;
        text.extend_from_slice(&f.code);
        func_off.push(Some(off));
    }

    // ---- symbols ----
    let mut syms: Vec<CoffSym> = Vec::with_capacity(module.funcs.len());
    let mut func_sym: Vec<u32> = vec![0; module.funcs.len()];
    for (i, f) in module.funcs.iter().enumerate() {
        func_sym[i] = syms.len() as u32;
        if (f.flags & FUNC_EXTERN) != 0 {
            syms.push(CoffSym {
                name: f.name.clone(),
                value: 0,
                sec_num: 0, // undefined
                typ: 0,
                class: IMAGE_SYM_CLASS_EXTERNAL,
            });
        } else {
            let exported = (f.flags & FUNC_EXPORT) != 0;
            syms.push(CoffSym {
                name: f.name.clone(),
                value: func_off[i].expect("defined function has a text offset"),
                sec_num: 1, // .text
                typ: IMAGE_SYM_TYPE_FUNCTION,
                class: if exported {
                    IMAGE_SYM_CLASS_EXTERNAL
                } else {
                    IMAGE_SYM_CLASS_STATIC
                },
            });
        }
    }

    // ---- relocations (patch the implicit addend into .text first) ----
    let mut relocs: Vec<u8> = Vec::new();
    let mut reloc_count: u32 = 0;
    for (i, f) in module.funcs.iter().enumerate() {
        let Some(base) = func_off[i] else {
            if !f.relocs.is_empty() {
                return Err(format!(
                    "write_coff_obj: extern function '{}' carries relocations",
                    f.name
                ));
            }
            continue;
        };
        for r in &f.relocs {
            if r.kind != RELOC_X64_REL32_CALL {
                return Err(format!(
                    "write_coff_obj: function '{}': unsupported reloc kind {} (expected RELOC_X64_REL32_CALL={})",
                    f.name, r.kind, RELOC_X64_REL32_CALL
                ));
            }
            if r.code_offset as usize + 4 > f.code.len() {
                return Err(format!(
                    "write_coff_obj: function '{}': reloc code_offset {} out of code bounds ({} bytes)",
                    f.name,
                    r.code_offset,
                    f.code.len()
                ));
            }
            let target = r.sym_index as usize;
            if target >= module.funcs.len() {
                return Err(format!(
                    "write_coff_obj: function '{}': reloc sym_index {} out of module bounds ({} funcs)",
                    f.name,
                    r.sym_index,
                    module.funcs.len()
                ));
            }
            // COFF keeps the addend inside the relocated field: patch it in so
            // the entry is independent of whatever placeholder the emitter left.
            let field = base as usize + r.code_offset as usize;
            text[field..field + 4].copy_from_slice(&r.addend.to_le_bytes());

            put_u32(&mut relocs, base + r.code_offset); // VirtualAddress
            put_u32(&mut relocs, func_sym[target]); // SymbolTableIndex
            put_u16(&mut relocs, IMAGE_REL_AMD64_REL32); // Type
            reloc_count += 1;
        }
    }
    if reloc_count > 0xFFFF {
        return Err(format!(
            "write_coff_obj: {} relocations exceed the COFF u16 section limit",
            reloc_count
        ));
    }

    // ---- string table (names > 8 bytes) ----
    let mut strtab: Vec<u8> = Vec::new();
    put_u32(&mut strtab, 0); // total size, patched below
    let mut name_bytes: Vec<[u8; 8]> = Vec::with_capacity(syms.len());
    for s in &syms {
        let b = s.name.as_bytes();
        if b.len() <= 8 {
            let mut short = [0u8; 8];
            short[..b.len()].copy_from_slice(b);
            name_bytes.push(short);
        } else {
            let off = strtab.len() as u32;
            strtab.extend_from_slice(b);
            strtab.push(0);
            let mut long = [0u8; 8];
            long[4..8].copy_from_slice(&off.to_le_bytes());
            name_bytes.push(long);
        }
    }
    let strtab_size = strtab.len() as u32;
    strtab[0..4].copy_from_slice(&strtab_size.to_le_bytes());

    // ---- symbol table ----
    let mut symtab: Vec<u8> = Vec::with_capacity(syms.len() * SYMBOL_SIZE);
    for (i, s) in syms.iter().enumerate() {
        symtab.extend_from_slice(&name_bytes[i]);
        put_u32(&mut symtab, s.value);
        put_i16(&mut symtab, s.sec_num);
        put_u16(&mut symtab, s.typ);
        symtab.push(s.class);
        symtab.push(0); // NumberOfAuxSymbols
    }

    // ---- file layout ----
    let mut out: Vec<u8> = Vec::new();
    out.resize(COFF_HEADER_SIZE + SECTION_HEADER_SIZE, 0);

    pad_to(&mut out, 16, 0);
    let text_off = out.len() as u32;
    out.extend_from_slice(&text);

    pad_to(&mut out, 4, 0);
    let reloc_off = out.len() as u32;
    out.extend_from_slice(&relocs);

    pad_to(&mut out, 4, 0);
    let symtab_off = out.len() as u32;
    out.extend_from_slice(&symtab);

    let strtab_off = out.len() as u32;
    out.extend_from_slice(&strtab);

    // ---- COFF header ----
    out[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    out[2..4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    out[4..8].copy_from_slice(&0u32.to_le_bytes()); // TimeDateStamp (deterministic)
    out[8..12].copy_from_slice(&symtab_off.to_le_bytes()); // PointerToSymbolTable
    out[12..16].copy_from_slice(&(syms.len() as u32).to_le_bytes()); // NumberOfSymbols
    out[16..18].copy_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    out[18..20].copy_from_slice(&0u16.to_le_bytes()); // Characteristics

    // ---- section header (.text) ----
    let sh = COFF_HEADER_SIZE;
    out[sh..sh + 8].copy_from_slice(b".text\0\0\0");
    out[sh + 8..sh + 12].copy_from_slice(&0u32.to_le_bytes()); // VirtualSize (unused in obj)
    out[sh + 12..sh + 16].copy_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    out[sh + 16..sh + 20].copy_from_slice(&(text.len() as u32).to_le_bytes()); // SizeOfRawData
    out[sh + 20..sh + 24].copy_from_slice(&text_off.to_le_bytes()); // PointerToRawData
    out[sh + 24..sh + 28].copy_from_slice(&reloc_off.to_le_bytes()); // PointerToRelocations
    out[sh + 28..sh + 32].copy_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    out[sh + 32..sh + 34].copy_from_slice(&(reloc_count as u16).to_le_bytes()); // NumberOfRelocations
    out[sh + 34..sh + 36].copy_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    out[sh + 36..sh + 40].copy_from_slice(
        &(IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ | IMAGE_SCN_ALIGN_16BYTES)
            .to_le_bytes(),
    );

    let _ = strtab_off; // string table immediately follows the symbol table
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::UirReloc;
    use crate::CompiledFunc;

    fn func(name: &str, code: Vec<u8>, relocs: Vec<UirReloc>, flags: u32) -> CompiledFunc {
        CompiledFunc {
            name: name.to_string(),
            code,
            relocs,
            flags,
            frame_size: 0,
            folded_ops: 0,
        }
    }

    fn reloc(code_offset: u32, kind: u32, sym_index: u32, addend: i32) -> UirReloc {
        UirReloc { code_offset, kind, sym_index, addend, reserved: 0 }
    }

    fn sample_module() -> CompiledModule {
        // helper: mov eax, 42 ; ret
        let helper_code = vec![0xB8, 42, 0, 0, 0, 0xC3];
        // main: sub rsp,40 ; call rel32 (placeholder) ; add rsp,40 ; ret
        // rel32 field lives at code offset 5 (after the E8 opcode at offset 4).
        let main_code = vec![
            0x48, 0x83, 0xEC, 0x28, // sub rsp, 40
            0xE8, 0xAA, 0xBB, 0xCC, 0xDD, // call rel32 (placeholder garbage)
            0x48, 0x83, 0xC4, 0x28, // add rsp, 40
            0xC3, // ret
        ];
        CompiledModule {
            target: Target::WindowsX64,
            funcs: vec![
                func(
                    "main",
                    main_code,
                    vec![reloc(5, RELOC_X64_REL32_CALL, 1, 0)],
                    FUNC_EXPORT,
                ),
                func("helper", helper_code, vec![], FUNC_EXPORT),
                func("internal", vec![0xC3], vec![], 0),
                func("a_very_long_exported_function_name", vec![0xC3], vec![], FUNC_EXPORT),
                func("ext_func", vec![], vec![], FUNC_EXTERN),
            ],
        }
    }

    fn rd_u16(b: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([b[off], b[off + 1]])
    }
    fn rd_u32(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }
    fn rd_i16(b: &[u8], off: usize) -> i16 {
        i16::from_le_bytes([b[off], b[off + 1]])
    }

    struct Sym {
        name: String,
        value: u32,
        sec_num: i16,
        typ: u16,
        class: u8,
    }

    fn parse_symbols(b: &[u8]) -> (Vec<Sym>, u32, u32) {
        let symtab_off = rd_u32(b, 8) as usize;
        let n = rd_u32(b, 12) as usize;
        // string table follows the symbol table
        let strtab_off = symtab_off + n * SYMBOL_SIZE;
        let strtab_size = rd_u32(b, strtab_off) as usize;
        let strtab = &b[strtab_off..strtab_off + strtab_size];
        let mut syms = Vec::with_capacity(n);
        for i in 0..n {
            let o = symtab_off + i * SYMBOL_SIZE;
            let raw = &b[o..o + 8];
            let name = if raw[0..4] == [0, 0, 0, 0] {
                let off = rd_u32(raw, 4) as usize;
                let end = strtab[off..].iter().position(|&c| c == 0).unwrap() + off;
                String::from_utf8_lossy(&strtab[off..end]).into_owned()
            } else {
                let end = raw.iter().position(|&c| c == 0).unwrap_or(8);
                String::from_utf8_lossy(&raw[..end]).into_owned()
            };
            syms.push(Sym {
                name,
                value: rd_u32(b, o + 8),
                sec_num: rd_i16(b, o + 12),
                typ: rd_u16(b, o + 14),
                class: b[o + 16],
            });
        }
        (syms, symtab_off as u32, n as u32)
    }

    #[test]
    fn header_and_section() {
        let m = sample_module();
        let obj = write_coff_obj(&m).expect("write_coff_obj failed");

        assert_eq!(rd_u16(&obj, 0), IMAGE_FILE_MACHINE_AMD64, "machine");
        assert_eq!(rd_u16(&obj, 2), 1, "one section");
        assert_eq!(rd_u32(&obj, 4), 0, "deterministic timestamp");
        assert_eq!(rd_u16(&obj, 16), 0, "no optional header");

        let sh = COFF_HEADER_SIZE;
        assert_eq!(&obj[sh..sh + 8], b".text\0\0\0");
        let raw_size = rd_u32(&obj, sh + 16) as usize;
        let raw_off = rd_u32(&obj, sh + 20) as usize;
        assert_eq!(raw_off % 16, 0, ".text raw data 16-aligned");
        let chars = rd_u32(&obj, sh + 36);
        assert_eq!(
            chars,
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ | IMAGE_SCN_ALIGN_16BYTES
        );

        // main (14 bytes) at 0; helper 16-aligned at 16; internal at 32;
        // long-name func at 48; each gap padded with 0xCC.
        assert_eq!(raw_size, 49);
        let text = &obj[raw_off..raw_off + raw_size];
        assert_eq!(&text[0..4], &[0x48, 0x83, 0xEC, 0x28]);
        assert_eq!(&text[14..16], &[0xCC, 0xCC], "0xCC padding");
        assert_eq!(&text[16..22], &[0xB8, 42, 0, 0, 0, 0xC3]);
        assert_eq!(text[32], 0xC3);
        assert_eq!(text[48], 0xC3);
    }

    #[test]
    fn addend_patched_into_text() {
        let m = sample_module();
        let obj = write_coff_obj(&m).expect("write_coff_obj failed");
        let sh = COFF_HEADER_SIZE;
        let raw_off = rd_u32(&obj, sh + 20) as usize;
        // the emitter placeholder 0xAABBCCDD must have been replaced by addend 0
        assert_eq!(&obj[raw_off + 5..raw_off + 9], &[0, 0, 0, 0]);

        // and a nonzero addend must be patched through as-is
        let mut m2 = sample_module();
        m2.funcs[0].relocs[0].addend = -4;
        let obj2 = write_coff_obj(&m2).expect("write_coff_obj failed");
        assert_eq!(&obj2[raw_off + 5..raw_off + 9], &(-4i32).to_le_bytes());
    }

    #[test]
    fn relocations() {
        let m = sample_module();
        let obj = write_coff_obj(&m).expect("write_coff_obj failed");
        let sh = COFF_HEADER_SIZE;
        assert_eq!(rd_u16(&obj, sh + 32), 1, "one relocation");
        let reloc_off = rd_u32(&obj, sh + 24) as usize;
        assert_eq!(rd_u32(&obj, reloc_off), 5, "VirtualAddress = main+5 (rel32 field)");
        assert_eq!(rd_u16(&obj, reloc_off + 8), IMAGE_REL_AMD64_REL32, "reloc type");

        let (syms, _, _) = parse_symbols(&obj);
        let target = rd_u32(&obj, reloc_off + 4) as usize;
        assert_eq!(syms[target].name, "helper", "reloc targets helper's symbol");
    }

    #[test]
    fn symbols_and_string_table() {
        let m = sample_module();
        let obj = write_coff_obj(&m).expect("write_coff_obj failed");
        let (syms, _, n) = parse_symbols(&obj);
        assert_eq!(n as usize, 5);
        assert_eq!(syms.len(), 5);

        let get = |nm: &str| syms.iter().find(|s| s.name == nm).expect("symbol missing");

        let main = get("main");
        assert_eq!(main.class, IMAGE_SYM_CLASS_EXTERNAL, "FUNC_EXPORT is external");
        assert_eq!(main.sec_num, 1);
        assert_eq!(main.value, 0);
        assert_eq!(main.typ, IMAGE_SYM_TYPE_FUNCTION);

        let helper = get("helper");
        assert_eq!(helper.class, IMAGE_SYM_CLASS_EXTERNAL);
        assert_eq!(helper.value, 16, "helper 16-aligned in .text");

        let internal = get("internal");
        assert_eq!(internal.class, IMAGE_SYM_CLASS_STATIC, "non-export is static");
        assert_eq!(internal.sec_num, 1);
        assert_eq!(internal.value, 32);

        // long name must round-trip through the string table
        let long = get("a_very_long_exported_function_name");
        assert_eq!(long.class, IMAGE_SYM_CLASS_EXTERNAL);
        assert_eq!(long.value, 48);

        let ext = get("ext_func");
        assert_eq!(ext.class, IMAGE_SYM_CLASS_EXTERNAL);
        assert_eq!(ext.sec_num, 0, "FUNC_EXTERN is undefined (SectionNumber 0)");
        assert_eq!(ext.value, 0);
    }

    #[test]
    fn error_cases() {
        // wrong target arch
        let mut m = sample_module();
        m.target = Target::AndroidArm64;
        assert!(write_coff_obj(&m).is_err());

        // bad reloc kind
        let mut m = sample_module();
        m.funcs[0].relocs[0].kind = 2;
        assert!(write_coff_obj(&m).is_err());

        // reloc offset out of bounds
        let mut m = sample_module();
        m.funcs[0].relocs[0].code_offset = 1000;
        assert!(write_coff_obj(&m).is_err());

        // sym_index out of bounds
        let mut m = sample_module();
        m.funcs[0].relocs[0].sym_index = 77;
        assert!(write_coff_obj(&m).is_err());

        // extern function carrying code or relocs
        let mut m = sample_module();
        m.funcs[4].code = vec![0xC3];
        assert!(write_coff_obj(&m).is_err());
        let mut m = sample_module();
        m.funcs[4].relocs = vec![reloc(0, RELOC_X64_REL32_CALL, 0, 0)];
        assert!(write_coff_obj(&m).is_err());
    }

    #[test]
    fn empty_module() {
        let m = CompiledModule { target: Target::WindowsX64, funcs: vec![] };
        let obj = write_coff_obj(&m).expect("empty module must still emit a valid object");
        assert_eq!(rd_u16(&obj, 0), IMAGE_FILE_MACHINE_AMD64);
        assert_eq!(rd_u32(&obj, 12), 0, "no symbols");
        let sh = COFF_HEADER_SIZE;
        assert_eq!(rd_u32(&obj, sh + 16), 0, "empty .text");
        assert_eq!(rd_u16(&obj, sh + 32), 0, "no relocations");
    }
}
