//! Zero-dependency ELF64 AArch64 (Android) relocatable object (`.o`) writer.
//!
//! Emits a clean `ELFCLASS64` / `ELFDATA2LSB` / `ET_REL` / `EM_AARCH64` (183)
//! object file using pure `std`, directly linkable by the Android NDK
//! `aarch64-linux-android29-clang` driver (`-Wl,-z,max-page-size=16384`) into
//! executable ARM64 binaries and shared libraries.
//!
//! Sections (fixed indices): null (0), `.text` (1, `SHF_ALLOC|SHF_EXECINSTR`,
//! `sh_addralign = 16`, functions padded with AArch64 `nop`), `.rela.text`
//! (2, `SHT_RELA`, `sh_link = .symtab`, `sh_info = .text`,
//! `R_AARCH64_CALL26 = 283`), `.symtab` (3, local symbols before global
//! symbols, accurate `sh_info` = first global symbol index), `.strtab` (4),
//! `.shstrtab` (5).
//!
//! Relocation contract with `uasm_emit_arm64` (`asm/emit_arm64.S`): each
//! `UirReloc { code_offset, kind: RELOC_ARM64_CALL26, sym_index, addend }`
//! marks the `bl` instruction at byte offset `code_offset` inside that
//! function's code; `sym_index` is the callee's index in
//! `CompiledModule.funcs`. The writer emits
//! `r_offset = func_text_offset + code_offset`,
//! `r_info = (target_sym_index << 32) | R_AARCH64_CALL26`,
//! `r_addend = addend` (AArch64 CALL26 semantics: target = S + A - P, so a
//! plain `bl sym` uses addend = 0).

use crate::abi::{FUNC_EXTERN, FUNC_EXPORT, RELOC_ARM64_CALL26};
use crate::{CompiledModule, Target};

const ET_REL: u16 = 1;
const EM_AARCH64: u16 = 183;

const SHT_NULL: u32 = 0;
const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_RELA: u32 = 4;

const SHF_ALLOC: u64 = 0x2;
const SHF_EXECINSTR: u64 = 0x4;

const STB_LOCAL: u8 = 0;
const STB_GLOBAL: u8 = 1;
const STT_NOTYPE: u8 = 0;
const STT_FUNC: u8 = 2;
const STT_SECTION: u8 = 3;

const SHN_UNDEF: u16 = 0;

const R_AARCH64_CALL26: u32 = 283;

/// AArch64 `nop` (`0xD503201F` little-endian), used as inter-function padding.
const ARM64_NOP: [u8; 4] = [0x1F, 0x20, 0x03, 0xD5];

// Fixed section indices.
#[allow(dead_code)]
const SEC_NULL: usize = 0;
const SEC_TEXT: usize = 1;
#[allow(dead_code)]
const SEC_RELA: usize = 2;
const SEC_SYMTAB: usize = 3;
const SEC_STRTAB: usize = 4;
const SEC_SHSTRTAB: usize = 5;
const SEC_COUNT: usize = 6;

const EHDR_SIZE: usize = 64;
const SHDR_SIZE: usize = 64;
const SYM_SIZE: usize = 24;
const RELA_SIZE: usize = 24;

/// Section-name string table (`\0.text\0.rela.text\0.symtab\0.strtab\0.shstrtab\0`).
const SHSTRTAB: &[u8] = b"\0.text\0.rela.text\0.symtab\0.strtab\0.shstrtab\0";
const SHNAME_TEXT: u32 = 1;
const SHNAME_RELA: u32 = 7;
const SHNAME_SYMTAB: u32 = 18;
const SHNAME_STRTAB: u32 = 26;
const SHNAME_SHSTRTAB: u32 = 34;

struct Sym {
    name: String,
    info: u8,  // bind << 4 | type
    shndx: u16,
    value: u64,
    size: u64,
}

struct Shdr {
    name: u32,
    typ: u32,
    flags: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    addralign: u64,
    entsize: u64,
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_u64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn pad_to(v: &mut Vec<u8>, align: usize) {
    while v.len() % align != 0 {
        v.push(0);
    }
}

/// Writes `module` as an ELF64 AArch64 `ET_REL` object file.
///
/// Returns the complete `.o` file image, or a descriptive error on any
/// contract violation (wrong target arch, bad reloc kind/offset/symbol,
/// non-4-aligned AArch64 code, relocs on an undefined function).
pub fn write_elf64_obj(module: &CompiledModule) -> Result<Vec<u8>, String> {
    if module.target != Target::AndroidArm64 {
        return Err(format!(
            "write_elf64_obj: module target {:?} is not AndroidArm64",
            module.target
        ));
    }

    // ---- .text: concatenate defined functions, 16-byte aligned with nop padding ----
    let mut text: Vec<u8> = Vec::new();
    // (text offset, size) for each defined function; None for externs.
    let mut func_off: Vec<Option<(u64, u64)>> = Vec::with_capacity(module.funcs.len());
    for f in &module.funcs {
        if (f.flags & FUNC_EXTERN) != 0 {
            if !f.code.is_empty() {
                return Err(format!(
                    "write_elf64_obj: extern function '{}' must have empty code",
                    f.name
                ));
            }
            func_off.push(None);
            continue;
        }
        if f.code.len() % 4 != 0 {
            return Err(format!(
                "write_elf64_obj: function '{}' code length {} is not a multiple of 4 (AArch64)",
                f.name,
                f.code.len()
            ));
        }
        while text.len() % 16 != 0 {
            text.extend_from_slice(&ARM64_NOP);
        }
        let off = text.len() as u64;
        text.extend_from_slice(&f.code);
        func_off.push(Some((off, f.code.len() as u64)));
    }

    // ---- symbols: null, locals (section sym + defined non-export fns), globals ----
    let mut syms: Vec<Sym> = Vec::new();
    syms.push(Sym { name: String::new(), info: 0, shndx: SHN_UNDEF, value: 0, size: 0 });
    syms.push(Sym {
        name: String::new(),
        info: (STB_LOCAL << 4) | STT_SECTION,
        shndx: SEC_TEXT as u16,
        value: 0,
        size: 0,
    });
    let mut func_sym: Vec<u32> = vec![0; module.funcs.len()];
    for (i, f) in module.funcs.iter().enumerate() {
        if (f.flags & (FUNC_EXTERN | FUNC_EXPORT)) != 0 {
            continue;
        }
        let (off, size) = func_off[i].expect("defined function has a text offset");
        func_sym[i] = syms.len() as u32;
        syms.push(Sym {
            name: f.name.clone(),
            info: (STB_LOCAL << 4) | STT_FUNC,
            shndx: SEC_TEXT as u16,
            value: off,
            size,
        });
    }
    let first_global = syms.len() as u32;
    for (i, f) in module.funcs.iter().enumerate() {
        if (f.flags & FUNC_EXTERN) != 0 {
            func_sym[i] = syms.len() as u32;
            syms.push(Sym {
                name: f.name.clone(),
                info: (STB_GLOBAL << 4) | STT_NOTYPE,
                shndx: SHN_UNDEF,
                value: 0,
                size: 0,
            });
        } else if (f.flags & FUNC_EXPORT) != 0 {
            let (off, size) = func_off[i].expect("defined function has a text offset");
            func_sym[i] = syms.len() as u32;
            syms.push(Sym {
                name: f.name.clone(),
                info: (STB_GLOBAL << 4) | STT_FUNC,
                shndx: SEC_TEXT as u16,
                value: off,
                size,
            });
        }
    }

    // ---- .strtab ----
    let mut strtab: Vec<u8> = vec![0];
    let mut name_off: Vec<u32> = Vec::with_capacity(syms.len());
    for s in &syms {
        if s.name.is_empty() {
            name_off.push(0);
        } else {
            name_off.push(strtab.len() as u32);
            strtab.extend_from_slice(s.name.as_bytes());
            strtab.push(0);
        }
    }

    // ---- .symtab ----
    let mut symtab: Vec<u8> = Vec::with_capacity(syms.len() * SYM_SIZE);
    for (i, s) in syms.iter().enumerate() {
        put_u32(&mut symtab, name_off[i]);
        symtab.push(s.info);
        symtab.push(0); // st_other
        put_u16(&mut symtab, s.shndx);
        put_u64(&mut symtab, s.value);
        put_u64(&mut symtab, s.size);
    }

    // ---- .rela.text ----
    let mut rela: Vec<u8> = Vec::new();
    for (i, f) in module.funcs.iter().enumerate() {
        let Some((off, _)) = func_off[i] else {
            if !f.relocs.is_empty() {
                return Err(format!(
                    "write_elf64_obj: extern function '{}' carries relocations",
                    f.name
                ));
            }
            continue;
        };
        for r in &f.relocs {
            if r.kind != RELOC_ARM64_CALL26 {
                return Err(format!(
                    "write_elf64_obj: function '{}': unsupported reloc kind {} (expected RELOC_ARM64_CALL26={})",
                    f.name, r.kind, RELOC_ARM64_CALL26
                ));
            }
            if r.code_offset as usize + 4 > f.code.len() {
                return Err(format!(
                    "write_elf64_obj: function '{}': reloc code_offset {} out of code bounds ({} bytes)",
                    f.name,
                    r.code_offset,
                    f.code.len()
                ));
            }
            let target = r.sym_index as usize;
            if target >= module.funcs.len() {
                return Err(format!(
                    "write_elf64_obj: function '{}': reloc sym_index {} out of module bounds ({} funcs)",
                    f.name,
                    r.sym_index,
                    module.funcs.len()
                ));
            }
            put_u64(&mut rela, off + r.code_offset as u64); // r_offset
            put_u64(&mut rela, ((func_sym[target] as u64) << 32) | R_AARCH64_CALL26 as u64); // r_info
            put_u64(&mut rela, r.addend as i64 as u64); // r_addend
        }
    }

    // ---- file layout ----
    let mut out: Vec<u8> = vec![0; EHDR_SIZE];

    pad_to(&mut out, 16);
    let text_off = out.len() as u64;
    out.extend_from_slice(&text);

    pad_to(&mut out, 8);
    let rela_off = out.len() as u64;
    out.extend_from_slice(&rela);

    pad_to(&mut out, 8);
    let symtab_off = out.len() as u64;
    out.extend_from_slice(&symtab);

    let strtab_off = out.len() as u64;
    out.extend_from_slice(&strtab);

    let shstrtab_off = out.len() as u64;
    out.extend_from_slice(SHSTRTAB);

    pad_to(&mut out, 8);
    let shoff = out.len() as u64;

    let shdrs = [
        Shdr { name: 0, typ: SHT_NULL, flags: 0, offset: 0, size: 0, link: 0, info: 0, addralign: 0, entsize: 0 },
        Shdr {
            name: SHNAME_TEXT,
            typ: SHT_PROGBITS,
            flags: SHF_ALLOC | SHF_EXECINSTR,
            offset: text_off,
            size: text.len() as u64,
            link: 0,
            info: 0,
            addralign: 16,
            entsize: 0,
        },
        Shdr {
            name: SHNAME_RELA,
            typ: SHT_RELA,
            flags: 0,
            offset: rela_off,
            size: rela.len() as u64,
            link: SEC_SYMTAB as u32,
            info: SEC_TEXT as u32,
            addralign: 8,
            entsize: RELA_SIZE as u64,
        },
        Shdr {
            name: SHNAME_SYMTAB,
            typ: SHT_SYMTAB,
            flags: 0,
            offset: symtab_off,
            size: symtab.len() as u64,
            link: SEC_STRTAB as u32,
            info: first_global,
            addralign: 8,
            entsize: SYM_SIZE as u64,
        },
        Shdr {
            name: SHNAME_STRTAB,
            typ: SHT_STRTAB,
            flags: 0,
            offset: strtab_off,
            size: strtab.len() as u64,
            link: 0,
            info: 0,
            addralign: 1,
            entsize: 0,
        },
        Shdr {
            name: SHNAME_SHSTRTAB,
            typ: SHT_STRTAB,
            flags: 0,
            offset: shstrtab_off,
            size: SHSTRTAB.len() as u64,
            link: 0,
            info: 0,
            addralign: 1,
            entsize: 0,
        },
    ];
    debug_assert_eq!(shdrs.len(), SEC_COUNT);
    for s in &shdrs {
        put_u32(&mut out, s.name);
        put_u32(&mut out, s.typ);
        put_u64(&mut out, s.flags);
        put_u64(&mut out, 0); // sh_addr (unused in ET_REL)
        put_u64(&mut out, s.offset);
        put_u64(&mut out, s.size);
        put_u32(&mut out, s.link);
        put_u32(&mut out, s.info);
        put_u64(&mut out, s.addralign);
        put_u64(&mut out, s.entsize);
    }

    // ---- ELF header ----
    out[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    out[4] = 2; // EI_CLASS = ELFCLASS64
    out[5] = 1; // EI_DATA = ELFDATA2LSB
    out[6] = 1; // EI_VERSION = EV_CURRENT
    out[7] = 0; // EI_OSABI = ELFOSABI_SYSV
    out[16..18].copy_from_slice(&ET_REL.to_le_bytes());
    out[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes()); // e_version
    out[40..48].copy_from_slice(&shoff.to_le_bytes()); // e_shoff
    out[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes()); // e_ehsize
    out[58..60].copy_from_slice(&(SHDR_SIZE as u16).to_le_bytes()); // e_shentsize
    out[60..62].copy_from_slice(&(SEC_COUNT as u16).to_le_bytes()); // e_shnum
    out[62..64].copy_from_slice(&(SEC_SHSTRTAB as u16).to_le_bytes()); // e_shstrndx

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
        // main: bl #0 (patched via reloc to helper) ; ret
        let main_code = vec![
            0x00, 0x00, 0x00, 0x94, // bl #0 placeholder
            0xC0, 0x03, 0x5F, 0xD6, // ret
        ];
        // helper: mov x0, #7 ; ret
        let helper_code = vec![
            0xE0, 0x00, 0x80, 0xD2, // mov x0, #7
            0xC0, 0x03, 0x5F, 0xD6, // ret
        ];
        CompiledModule {
            target: Target::AndroidArm64,
            funcs: vec![
                func("main", main_code, vec![reloc(0, RELOC_ARM64_CALL26, 1, 0)], FUNC_EXPORT),
                func("helper", helper_code, vec![], FUNC_EXPORT),
                func("internal", vec![0xC0, 0x03, 0x5F, 0xD6], vec![], 0),
                func("ext_puts", vec![], vec![], FUNC_EXTERN),
            ],
        }
    }

    fn rd_u16(b: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([b[off], b[off + 1]])
    }
    fn rd_u32(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }
    fn rd_u64(b: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
    }

    struct Sh {
        name: u32,
        typ: u32,
        flags: u64,
        offset: u64,
        size: u64,
        link: u32,
        info: u32,
        addralign: u64,
        entsize: u64,
    }

    fn shdrs(b: &[u8]) -> Vec<Sh> {
        let shoff = rd_u64(b, 40) as usize;
        let n = rd_u16(b, 60) as usize;
        (0..n)
            .map(|i| {
                let o = shoff + i * 64;
                Sh {
                    name: rd_u32(b, o),
                    typ: rd_u32(b, o + 4),
                    flags: rd_u64(b, o + 8),
                    offset: rd_u64(b, o + 24),
                    size: rd_u64(b, o + 32),
                    link: rd_u32(b, o + 40),
                    info: rd_u32(b, o + 44),
                    addralign: rd_u64(b, o + 48),
                    entsize: rd_u64(b, o + 56),
                }
            })
            .collect()
    }

    fn shstr(b: &[u8], sh: &Sh, name_off: u32) -> String {
        let start = sh.offset as usize + name_off as usize;
        let end = b[start..].iter().position(|&c| c == 0).unwrap() + start;
        String::from_utf8_lossy(&b[start..end]).into_owned()
    }

    #[test]
    fn elf_header_and_sections() {
        let m = sample_module();
        let obj = write_elf64_obj(&m).expect("write_elf64_obj failed");

        assert_eq!(&obj[0..4], &[0x7F, b'E', b'L', b'F']);
        assert_eq!(obj[4], 2, "ELFCLASS64");
        assert_eq!(obj[5], 1, "ELFDATA2LSB");
        assert_eq!(rd_u16(&obj, 16), ET_REL, "e_type");
        assert_eq!(rd_u16(&obj, 18), EM_AARCH64, "e_machine");
        assert_eq!(rd_u64(&obj, 32), 0, "e_phoff");
        assert_eq!(rd_u16(&obj, 52), 64, "e_ehsize");
        assert_eq!(rd_u16(&obj, 58), 64, "e_shentsize");
        assert_eq!(rd_u16(&obj, 60), SEC_COUNT as u16, "e_shnum");
        assert_eq!(rd_u16(&obj, 62), SEC_SHSTRTAB as u16, "e_shstrndx");

        let shs = shdrs(&obj);
        assert_eq!(shs.len(), SEC_COUNT);
        let shstrtab = &shs[SEC_SHSTRTAB];
        assert_eq!(shstr(&obj, shstrtab, shs[SEC_TEXT].name), ".text");
        assert_eq!(shstr(&obj, shstrtab, shs[SEC_RELA].name), ".rela.text");
        assert_eq!(shstr(&obj, shstrtab, shs[SEC_SYMTAB].name), ".symtab");
        assert_eq!(shstr(&obj, shstrtab, shs[SEC_STRTAB].name), ".strtab");
        assert_eq!(shstr(&obj, shstrtab, shs[SEC_SHSTRTAB].name), ".shstrtab");

        let text = &shs[SEC_TEXT];
        assert_eq!(text.typ, SHT_PROGBITS);
        assert_eq!(text.flags, SHF_ALLOC | SHF_EXECINSTR);
        assert_eq!(text.addralign, 16);
        assert_eq!(text.offset % 16, 0, ".text file offset 16-aligned");

        let rela = &shs[SEC_RELA];
        assert_eq!(rela.typ, SHT_RELA);
        assert_eq!(rela.link, SEC_SYMTAB as u32, ".rela.text sh_link = symtab");
        assert_eq!(rela.info, SEC_TEXT as u32, ".rela.text sh_info = .text");
        assert_eq!(rela.entsize, 24);

        let symtab = &shs[SEC_SYMTAB];
        assert_eq!(symtab.typ, SHT_SYMTAB);
        assert_eq!(symtab.link, SEC_STRTAB as u32, ".symtab sh_link = .strtab");
        assert_eq!(symtab.entsize, 24);
        assert_eq!(symtab.addralign, 8);
    }

    #[test]
    fn text_layout_and_padding() {
        let m = sample_module();
        let obj = write_elf64_obj(&m).expect("write_elf64_obj failed");
        let shs = shdrs(&obj);
        let text = &shs[SEC_TEXT];
        let bytes = &obj[text.offset as usize..(text.offset + text.size) as usize];

        // main (8 bytes) at 0, helper 16-aligned at 16, internal at 32; no trailing pad.
        assert_eq!(text.size, 36);
        assert_eq!(&bytes[0..4], &[0x00, 0x00, 0x00, 0x94]);
        assert_eq!(&bytes[8..12], &ARM64_NOP, "nop padding between functions");
        assert_eq!(&bytes[12..16], &ARM64_NOP, "nop padding between functions");
        assert_eq!(&bytes[16..20], &[0xE0, 0x00, 0x80, 0xD2]);
        assert_eq!(&bytes[32..36], &[0xC0, 0x03, 0x5F, 0xD6]);
    }

    #[test]
    fn symbol_table_order_and_flags() {
        let m = sample_module();
        let obj = write_elf64_obj(&m).expect("write_elf64_obj failed");
        let shs = shdrs(&obj);
        let symtab = &shs[SEC_SYMTAB];
        let strtab = &shs[SEC_STRTAB];
        let n = (symtab.size / 24) as usize;
        // null + .text section sym + internal (local) + main/helper/ext_puts (global)
        assert_eq!(n, 6);

        let sym = |i: usize| {
            let o = symtab.offset as usize + i * 24;
            (
                rd_u32(&obj, o),              // st_name
                obj[o + 4],                   // st_info
                rd_u16(&obj, o + 6),          // st_shndx
                rd_u64(&obj, o + 8),          // st_value
                rd_u64(&obj, o + 16),         // st_size
            )
        };
        let name = |no: u32| {
            let start = strtab.offset as usize + no as usize;
            let end = obj[start..].iter().position(|&c| c == 0).unwrap() + start;
            String::from_utf8_lossy(&obj[start..end]).into_owned()
        };

        // index 0: null symbol
        assert_eq!(sym(0), (0, 0, 0, 0, 0));
        // index 1: .text section symbol (local)
        assert_eq!(sym(1).1, (STB_LOCAL << 4) | STT_SECTION);
        assert_eq!(sym(1).2, SEC_TEXT as u16);

        // locals before globals; sh_info = first global index
        let first_global = symtab.info as usize;
        assert!(first_global >= 2);
        for i in 1..first_global {
            assert_eq!(sym(i).1 >> 4, STB_LOCAL, "symbol {i} must be local");
        }
        for i in first_global..n {
            assert_eq!(sym(i).1 >> 4, STB_GLOBAL, "symbol {i} must be global");
        }

        // find symbols by name
        let mut found: Vec<(String, u8, u16, u64, u64)> = Vec::new();
        for i in 0..n {
            let (no, info, shndx, value, size) = sym(i);
            if no != 0 {
                found.push((name(no), info, shndx, value, size));
            }
        }
        let get = |nm: &str| found.iter().find(|f| f.0 == nm).expect("symbol missing").clone();

        let main = get("main");
        assert_eq!(main.1, (STB_GLOBAL << 4) | STT_FUNC, "main is GLOBAL FUNC");
        assert_eq!(main.2, SEC_TEXT as u16);
        assert_eq!(main.3, 0, "main st_value");
        assert_eq!(main.4, 8, "main st_size");

        let helper = get("helper");
        assert_eq!(helper.1, (STB_GLOBAL << 4) | STT_FUNC);
        assert_eq!(helper.3, 16, "helper st_value (16-aligned)");
        assert_eq!(helper.4, 8, "helper st_size");

        let internal = get("internal");
        assert_eq!(internal.1, (STB_LOCAL << 4) | STT_FUNC, "internal is LOCAL FUNC");
        assert_eq!(internal.3, 32);

        let ext = get("ext_puts");
        assert_eq!(ext.1, (STB_GLOBAL << 4) | STT_NOTYPE, "extern is GLOBAL NOTYPE");
        assert_eq!(ext.2, SHN_UNDEF, "extern is SHN_UNDEF");
        assert_eq!(ext.3, 0);
        assert_eq!(ext.4, 0);
    }

    #[test]
    fn rela_entries() {
        let m = sample_module();
        let obj = write_elf64_obj(&m).expect("write_elf64_obj failed");
        let shs = shdrs(&obj);
        let rela = &shs[SEC_RELA];
        assert_eq!(rela.size, 24, "exactly one relocation");

        let o = rela.offset as usize;
        let r_offset = rd_u64(&obj, o);
        let r_info = rd_u64(&obj, o + 8);
        let r_addend = rd_u64(&obj, o + 16) as i64;
        assert_eq!(r_offset, 0, "reloc at main+0 (the bl)");
        assert_eq!((r_info & 0xFFFF_FFFF) as u32, R_AARCH64_CALL26, "reloc type");
        let sym_idx = (r_info >> 32) as u32;

        // the target symbol must be "helper"
        let symtab = &shs[SEC_SYMTAB];
        let strtab = &shs[SEC_STRTAB];
        let so = symtab.offset as usize + sym_idx as usize * 24;
        let no = rd_u32(&obj, so);
        let start = strtab.offset as usize + no as usize;
        let end = obj[start..].iter().position(|&c| c == 0).unwrap() + start;
        assert_eq!(&obj[start..end], b"helper");
        assert_eq!(r_addend, 0);
    }

    #[test]
    fn error_cases() {
        // wrong target arch
        let mut m = sample_module();
        m.target = Target::WindowsX64;
        assert!(write_elf64_obj(&m).is_err());

        // bad reloc kind
        let mut m = sample_module();
        m.funcs[0].relocs[0].kind = 99;
        assert!(write_elf64_obj(&m).is_err());

        // reloc offset out of bounds
        let mut m = sample_module();
        m.funcs[0].relocs[0].code_offset = 1000;
        assert!(write_elf64_obj(&m).is_err());

        // sym_index out of bounds
        let mut m = sample_module();
        m.funcs[0].relocs[0].sym_index = 77;
        assert!(write_elf64_obj(&m).is_err());

        // non-4-aligned code
        let mut m = sample_module();
        m.funcs[1].code.push(0x90);
        assert!(write_elf64_obj(&m).is_err());

        // extern function carrying code or relocs
        let mut m = sample_module();
        m.funcs[3].code = vec![0; 4];
        assert!(write_elf64_obj(&m).is_err());
        let mut m = sample_module();
        m.funcs[3].relocs = vec![reloc(0, RELOC_ARM64_CALL26, 0, 0)];
        assert!(write_elf64_obj(&m).is_err());
    }

    #[test]
    fn empty_module() {
        let m = CompiledModule { target: Target::AndroidArm64, funcs: vec![] };
        let obj = write_elf64_obj(&m).expect("empty module must still emit a valid object");
        assert_eq!(&obj[0..4], &[0x7F, b'E', b'L', b'F']);
        let shs = shdrs(&obj);
        assert_eq!(shs[SEC_TEXT].size, 0);
        // null sym + section sym only
        assert_eq!(shs[SEC_SYMTAB].size, 48);
        assert_eq!(shs[SEC_SYMTAB].info, 2, "first global index");
    }
}
