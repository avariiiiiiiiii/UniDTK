# ============================================================================
#  udtk-asm-llvm — hand-crafted x86-64 machine-code emitter (`uasm_emit_x64`)
#  ---------------------------------------------------------------------------
#  Win64 ABI:  rcx = *const UirFunc
#              rdx = *const RegAllocResult
#              r8  = *mut CodeBuf
#              eax = 0 on success, -1 buffer/reloc/fixup overflow, -2 unsupported
#                    opcode, -3 undefined/out-of-range label
#
#  Emits real, executable Win64 x86-64 machine code, one encoded instruction at
#  a time, straight into out->data.  Frame contract (locked by SPEC.md):
#      push rbp / mov rbp,rsp / sub rsp, frame_size
#      mov [rbp+16], rcx ; mov [rbp+24], rdx ; mov [rbp+32], r8 ; mov [rbp+40], r9
#      vreg v lives at  [rbp - 8 - spill_slot[v]]   (spill_slot[v] = v*8)
#      Param(i) reads   [rbp + 16 + i*8]            (Win64 caller shadow space)
#      Alloca           lea rax, [rbp - 8 - vreg_count*8 - local_bytes + imm]
#      epilogue         mov rsp,rbp / pop rbp / ret
#
#  Forward jumps are emitted with a zero rel32 placeholder and remembered in a
#  fixup list; a second pass resolves every rel32 as target - (patch_off + 4).
#  `Call` additionally appends a UirReloc (RELOC_X64_REL32_CALL) so the object
#  writer/linker can bind the callee.
#
#  Stack frame (offsets from rbp, 3072 bytes of tables + scalars):
#    rbp-8 .. rbp-56     saved rbx, rdi, rsi, r12, r13, r14, r15
#    rbp-1080            label_offset[256] i32 (init -1)
#    rbp-3128            fixups[256] {u32 patch_off, u32 label_id}
#    rbp-3136 ..         scalars
# ============================================================================
        .intel_syntax noprefix
        .text

# --- UirFunc field offsets ---------------------------------------------------
        .equ UIF_INSTS,      16
        .equ UIF_INSTCOUNT,  24
        .equ UIF_VREGCOUNT,  32
        .equ UIF_LOCALBYTES, 40

# --- UirInst field offsets (32-byte record) ---------------------------------
        .equ II_OP,    0
        .equ II_FLAGS, 1
        .equ II_DST,   2
        .equ II_SRC1,  4
        .equ II_SRC2,  6
        .equ II_SRC3,  8
        .equ II_SRC4,  10
        .equ II_AUX,   12
        .equ II_IMM,   16
        .equ II_SIZE,  32

# --- RegAllocResult / CodeBuf field offsets ---------------------------------
        .equ RAR_FRAME,    16
        .equ CB_DATA,      0
        .equ CB_LEN,       8
        .equ CB_CAP,       16
        .equ CB_RELOCS,    24
        .equ CB_RELOCN,    32
        .equ CB_RELOCCAP,  40
        .equ RELOC_SIZE,   24
        .equ RELOC_CALL32, 1

# --- opcodes -----------------------------------------------------------------
        .equ OP_NOP,     0
        .equ OP_CONST,   1
        .equ OP_MOV,     2
        .equ OP_ADD,     3
        .equ OP_SUB,     4
        .equ OP_MUL,     5
        .equ OP_SDIV,    6
        .equ OP_SREM,    7
        .equ OP_AND,     8
        .equ OP_OR,      9
        .equ OP_XOR,     10
        .equ OP_SHL,     11
        .equ OP_SHR,     12
        .equ OP_SAR,     13
        .equ OP_CMPEQ,   14
        .equ OP_CMPNE,   15
        .equ OP_CMPLT,   16
        .equ OP_CMPLE,   17
        .equ OP_CMPGT,   18
        .equ OP_CMPGE,   19
        .equ OP_LOAD64,  20
        .equ OP_STORE64, 21
        .equ OP_ALLOCA,  22
        .equ OP_JMP,     23
        .equ OP_BRIF,    24
        .equ OP_CALL,    25
        .equ OP_RET,     26
        .equ OP_LABEL,   27
        .equ OP_PARAM,   28
        .equ OP_NEG,     29
        .equ OP_NOT,     30

        .equ FLAG_DEAD,  1
        .equ VREG_NONE,  0xFFFF

# --- local frame layout ------------------------------------------------------
        .equ EL_LABELS,  1080               # label_offset[256] i32, base = rbp-1080
        .equ EL_FIXUPS,  3128               # fixups[256],         base = rbp-3128
        .equ SC_ALLOC,   3136
        .equ SC_FIXN,    3144
        .equ SC_FRAME,   3152
        .equ SC_VCNT,    3160
        .equ SC_LOCAL,   3168
        .equ SC_RELOCS,  3176
        .equ SC_RELOCN,  3184
        .equ SC_RELOCCAP,3192
        .equ SC_AUX,     3200
        .equ SC_OUT,     3208
        .equ EL_SUB,     3176

# ---------------------------------------------------------------------------
#  Capacity guard: every emitter checks len + n <= cap BEFORE writing a byte.
#  Clobbers rcx only (safe: each sequence recomputes what it needs).
# ---------------------------------------------------------------------------
        .macro BUMP n
        lea     rcx, [rsi + \n]
        cmp     rcx, r11
        ja      .Loverflow
        .endm

# vreg home displacement:  disp = -(8 + v*8)   (v = 64-bit reg holding vreg id)
        .macro VDISP v, d
        lea     \d, [\v*8+8]
        neg     \d
        .endm

# spill-slot access emitters (all 7 bytes: REX.W, opcode, modrm=[rbp+disp32])
        .macro LOADV rex, modrm, v
        BUMP    7
        VDISP   \v, ecx
        mov     byte ptr [r10+rsi], \rex
        mov     byte ptr [r10+rsi+1], 0x8B
        mov     byte ptr [r10+rsi+2], \modrm
        mov     dword ptr [r10+rsi+3], ecx
        add     rsi, 7
        .endm

        .macro STOREV rex, modrm, v
        BUMP    7
        VDISP   \v, ecx
        mov     byte ptr [r10+rsi], \rex
        mov     byte ptr [r10+rsi+1], 0x89
        mov     byte ptr [r10+rsi+2], \modrm
        mov     dword ptr [r10+rsi+3], ecx
        add     rsi, 7
        .endm

# ALU/cmp against the src2 spill slot:  REX.W op [rbp + disp32]
        .macro ALU_MEM opcode
        BUMP    7
        VDISP   rdx, ecx
        mov     byte ptr [r10+rsi], 0x48
        mov     byte ptr [r10+rsi+1], \opcode
        mov     byte ptr [r10+rsi+2], 0x85
        mov     dword ptr [r10+rsi+3], ecx
        add     rsi, 7
        .endm

# single byte / 32-bit field / 64-bit field appenders (rsi advances)
        .macro E1 b
        mov     byte ptr [r10+rsi], \b
        add     rsi, 1
        .endm

        .macro E4 r32
        mov     dword ptr [r10+rsi], \r32
        add     rsi, 4
        .endm

        .macro E4Z
        mov     dword ptr [r10+rsi], 0
        add     rsi, 4
        .endm

        .macro E8Q r64
        mov     qword ptr [r10+rsi], \r64
        add     rsi, 8
        .endm

# ---------------------------------------------------------------------------
#  int uasm_emit_x64(*const UirFunc, *const RegAllocResult, *mut CodeBuf)
# ---------------------------------------------------------------------------
        .p2align 4
        .globl  uasm_emit_x64
uasm_emit_x64:
        push    rbp
        mov     rbp, rsp
        push    rbx
        push    rdi
        push    rsi
        push    r12
        push    r13
        push    r14
        push    r15
        sub     rsp, EL_SUB

        test    rcx, rcx
        je      .Lfail
        test    rdx, rdx
        je      .Lfail
        test    r8, r8
        je      .Lfail

        mov     rbx, rcx                             # func
        mov     r15, r8                              # out
        mov     qword ptr [rbp - SC_OUT], r8         # keep `out` for the final write-back
        mov     qword ptr [rbp - SC_ALLOC], rdx
        mov     r12, qword ptr [rcx + UIF_INSTS]
        mov     r13, qword ptr [rcx + UIF_INSTCOUNT]
        test    r12, r12
        jne     1f
        test    r13, r13
        jne     .Lfail                               # a null inst stream with work to do
1:
        mov     eax, dword ptr [rcx + UIF_VREGCOUNT]
        mov     dword ptr [rbp - SC_VCNT], eax
        mov     eax, dword ptr [rcx + UIF_LOCALBYTES]
        mov     dword ptr [rbp - SC_LOCAL], eax
        mov     eax, dword ptr [rdx + RAR_FRAME]
        mov     dword ptr [rbp - SC_FRAME], eax

        mov     r10, qword ptr [r15 + CB_DATA]        # r10 = data base
        mov     r11, qword ptr [r15 + CB_CAP]         # r11 = capacity
        mov     rsi, qword ptr [r15 + CB_LEN]         # rsi = current length
        test    r10, r10
        je      .Lfail
        mov     rax, qword ptr [r15 + CB_RELOCS]
        mov     qword ptr [rbp - SC_RELOCS], rax
        mov     rax, qword ptr [r15 + CB_RELOCN]
        mov     qword ptr [rbp - SC_RELOCN], rax
        mov     rax, qword ptr [r15 + CB_RELOCCAP]
        mov     qword ptr [rbp - SC_RELOCCAP], rax
        mov     dword ptr [rbp - SC_FIXN], 0

        # label_offset[0..255] = -1 (sentinel: "never defined")
        lea     rdi, [rbp - EL_LABELS]
        mov     rax, -1
        mov     ecx, 128
        rep stosq

# --- prologue: frame + Win64 argument homes in the caller shadow space -----
        BUMP    27
        E1      0x55                                # push rbp
        E1      0x48                                # mov rbp, rsp
        E1      0x89
        E1      0xE5
        E1      0x48                                # sub rsp, imm32
        E1      0x81
        E1      0xEC
        mov     eax, dword ptr [rbp - SC_FRAME]
        E4      eax
        E1      0x48                                # mov [rbp+16], rcx   (arg 0)
        E1      0x89
        E1      0x4D
        E1      0x10
        E1      0x48                                # mov [rbp+24], rdx   (arg 1)
        E1      0x89
        E1      0x55
        E1      0x18
        E1      0x4C                                # mov [rbp+32], r8    (arg 2)
        E1      0x89
        E1      0x45
        E1      0x20
        E1      0x4C                                # mov [rbp+40], r9    (arg 3)
        E1      0x89
        E1      0x4D
        E1      0x28

        xor     r14d, r14d                          # i = 0
        mov     r15, r12                            # cur = insts
        jmp     .Lloopcheck
.Lnext:
        inc     r14
        add     r15, II_SIZE
.Lloopcheck:
        cmp     r14, r13
        jae     .Lfinish
.Lloop:
        test    byte ptr [r15 + II_FLAGS], FLAG_DEAD
        jnz     .Lnext
        movzx   eax, byte ptr [r15 + II_OP]
        movzx   r8d, word ptr [r15 + II_DST]         # r8  = dst  vreg
        movzx   r9d, word ptr [r15 + II_SRC1]        # r9  = src1 vreg
        movzx   edx, word ptr [r15 + II_SRC2]        # rdx = src2 vreg

        cmp     eax, OP_CONST
        je      .Le_const
        cmp     eax, OP_MOV
        je      .Le_mov
        cmp     eax, OP_ADD
        jb      .Lnext                               # OP_NOP
        je      .Le_add
        cmp     eax, OP_SUB
        je      .Le_sub
        cmp     eax, OP_MUL
        je      .Le_mul
        cmp     eax, OP_SDIV
        je      .Le_sdiv
        cmp     eax, OP_SREM
        je      .Le_srem
        cmp     eax, OP_AND
        je      .Le_and
        cmp     eax, OP_OR
        je      .Le_or
        cmp     eax, OP_XOR
        je      .Le_xor
        cmp     eax, OP_SHL
        je      .Le_shl
        cmp     eax, OP_SHR
        je      .Le_shr
        cmp     eax, OP_SAR
        je      .Le_sar
        cmp     eax, OP_CMPGE
        jbe     .Le_cmp                              # 14..19
        cmp     eax, OP_LOAD64
        je      .Le_load64
        cmp     eax, OP_STORE64
        je      .Le_store64
        cmp     eax, OP_ALLOCA
        je      .Le_alloca
        cmp     eax, OP_JMP
        je      .Le_jmp
        cmp     eax, OP_BRIF
        je      .Le_brif
        cmp     eax, OP_CALL
        je      .Le_call
        cmp     eax, OP_RET
        je      .Le_ret
        cmp     eax, OP_LABEL
        je      .Le_label
        cmp     eax, OP_PARAM
        je      .Le_param
        cmp     eax, OP_NEG
        je      .Le_neg
        cmp     eax, OP_NOT
        je      .Le_not
        jmp     .Lnext                               # OP_NOP and unknown: nothing

# --- ConstI64:  movabs rax, imm64 ; mov [rbp+disp(dst)], rax --------------
.Le_const:
        BUMP    17
        E1      0x48
        E1      0xB8
        mov     rax, qword ptr [r15 + II_IMM]
        E8Q     rax
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Mov:  mov rax, [src1] ; mov [dst], rax --------------------------------
.Le_mov:
        LOADV   0x48, 0x85, r9
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Add / Sub / And / Or / Xor:  mov rax,[src1] ; op rax,[src2] ; store ---
.Le_add:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x03
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_sub:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x2B
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_and:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x23
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_or:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x0B
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_xor:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x33
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Mul:  mov rax,[src1] ; imul rax, [src2] ------------------------------
.Le_mul:
        LOADV   0x48, 0x85, r9
        BUMP    7
        VDISP   rdx, ecx
        E1      0x48
        E1      0x0F
        E1      0xAF
        E1      0x85
        E4      ecx
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- SDiv / SRem:  mov rax,[src1] ; cqo ; idiv qword ptr [src2] -----------
.Le_sdiv:
        LOADV   0x48, 0x85, r9
        BUMP    9
        E1      0x48
        E1      0x99                                # cqo
        VDISP   rdx, ecx
        E1      0x48
        E1      0xF7
        E1      0xBD                                # idiv qword ptr [rbp+disp32]
        E4      ecx
        STOREV  0x48, 0x85, r8                      # quotient (rax)
        jmp     .Lnext
.Le_srem:
        LOADV   0x48, 0x85, r9
        BUMP    9
        E1      0x48
        E1      0x99
        VDISP   rdx, ecx
        E1      0x48
        E1      0xF7
        E1      0xBD
        E4      ecx
        STOREV  0x48, 0x95, r8                      # remainder (rdx)
        jmp     .Lnext

# --- Shl / Shr / Sar:  mov rax,[src1] ; mov rcx,[src2] ; sh? rax, cl -------
.Le_shl:
        LOADV   0x48, 0x85, r9
        LOADV   0x48, 0x8D, rdx
        BUMP    3
        E1      0x48
        E1      0xD3
        E1      0xE0
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_shr:
        LOADV   0x48, 0x85, r9
        LOADV   0x48, 0x8D, rdx
        BUMP    3
        E1      0x48
        E1      0xD3
        E1      0xE8
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_sar:
        LOADV   0x48, 0x85, r9
        LOADV   0x48, 0x8D, rdx
        BUMP    3
        E1      0x48
        E1      0xD3
        E1      0xF8
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Cmp*:  mov rax,[src1] ; cmp rax,[src2] ; setcc al ; movzx rax,al -----
.Le_cmp:
        LOADV   0x48, 0x85, r9
        ALU_MEM 0x3B
        BUMP    7
        movzx   eax, byte ptr [r15 + II_OP]
        cmp     eax, OP_CMPEQ
        je      .Lcc_eq
        cmp     eax, OP_CMPNE
        je      .Lcc_ne
        cmp     eax, OP_CMPLT
        je      .Lcc_lt
        cmp     eax, OP_CMPLE
        je      .Lcc_le
        cmp     eax, OP_CMPGT
        je      .Lcc_gt
        E1      0x0F
        E1      0x9D                                # setge al
        jmp     .Lcc_tail
.Lcc_eq:
        E1      0x0F
        E1      0x94                                # sete  al
        jmp     .Lcc_tail
.Lcc_ne:
        E1      0x0F
        E1      0x95                                # setne al
        jmp     .Lcc_tail
.Lcc_lt:
        E1      0x0F
        E1      0x9C                                # setl  al
        jmp     .Lcc_tail
.Lcc_le:
        E1      0x0F
        E1      0x9E                                # setle al
        jmp     .Lcc_tail
.Lcc_gt:
        E1      0x0F
        E1      0x9F                                # setg  al
.Lcc_tail:
        E1      0xC0
        E1      0x48                                # movzx rax, al
        E1      0x0F
        E1      0xB6
        E1      0xC0
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Load64:  mov rcx,[src1] ; mov rax, [rcx + imm32] ---------------------
.Le_load64:
        LOADV   0x48, 0x8D, r9
        BUMP    7
        E1      0x48
        E1      0x8B
        E1      0x81
        mov     eax, dword ptr [r15 + II_IMM]
        E4      eax
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Store64:  mov rcx,[src1] ; mov rax,[src2] ; mov [rcx + imm32], rax ---
.Le_store64:
        LOADV   0x48, 0x8D, r9
        LOADV   0x48, 0x85, rdx
        BUMP    7
        E1      0x48
        E1      0x89
        E1      0x81
        mov     eax, dword ptr [r15 + II_IMM]
        E4      eax
        jmp     .Lnext

# --- Alloca:  lea rax, [rbp - vreg_count*8 - local_bytes + imm] -----------
# vregs occupy [rbp - vreg_count*8 .. rbp - 1]; locals occupy
# [rbp - vreg_count*8 - local_bytes .. rbp - vreg_count*8 - 1], safely above
# the 32-byte Win64 outgoing call shadow space at [rsp .. rsp + 32).
.Le_alloca:
        BUMP    7
        mov     eax, dword ptr [rbp - SC_VCNT]
        lea     ecx, [rax*8]
        add     ecx, dword ptr [rbp - SC_LOCAL]
        neg     ecx
        add     ecx, dword ptr [r15 + II_IMM]
        E1      0x48
        E1      0x8D
        E1      0x85
        E4      ecx
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Param:  mov rax, [rbp + 16 + imm*8]  (Win64 caller shadow space) -----
.Le_param:
        mov     eax, dword ptr [r15 + II_IMM]
        cmp     eax, 3
        ja      .Lfail2                             # only rcx/rdx/r8/r9 exist
        BUMP    7
        lea     ecx, [rax*8+16]
        E1      0x48
        E1      0x8B
        E1      0x85
        E4      ecx
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Neg / Not -------------------------------------------------------------
.Le_neg:
        LOADV   0x48, 0x85, r9
        BUMP    3
        E1      0x48
        E1      0xF7
        E1      0xD8                                # neg rax
        STOREV  0x48, 0x85, r8
        jmp     .Lnext
.Le_not:
        LOADV   0x48, 0x85, r9
        BUMP    3
        E1      0x48
        E1      0xF7
        E1      0xD0                                # not rax
        STOREV  0x48, 0x85, r8
        jmp     .Lnext

# --- Label:  label_offset[imm] = current length ---------------------------
.Le_label:
        mov     eax, dword ptr [r15 + II_IMM]
        cmp     eax, 255
        ja      .Lfail3
        lea     rdi, [rbp - EL_LABELS]
        mov     dword ptr [rdi + rax*4], esi
        jmp     .Lnext

# --- Jmp:  jmp rel32 (fixup) ----------------------------------------------
.Le_jmp:
        BUMP    5
        lea     r9d, [rsi + 1]
        E1      0xE9
        E4Z
        mov     eax, dword ptr [rbp - SC_FIXN]
        cmp     eax, 256
        jae     .Loverflow
        lea     rdi, [rbp - EL_FIXUPS]
        lea     rcx, [rax*8]
        add     rdi, rcx
        mov     dword ptr [rdi], r9d
        mov     edx, dword ptr [r15 + II_IMM]
        mov     dword ptr [rdi+4], edx
        inc     eax
        mov     dword ptr [rbp - SC_FIXN], eax
        jmp     .Lnext

# --- BrIf:  test rax,rax ; jnz then ; jmp else  (two fixups) ---------------
.Le_brif:
        LOADV   0x48, 0x85, r9
        BUMP    14
        E1      0x48
        E1      0x85
        E1      0xC0                                # test rax, rax
        E1      0x0F
        E1      0x85                                # jnz rel32
        E4Z
        E1      0xE9                                # jmp rel32
        E4Z
        mov     eax, dword ptr [rbp - SC_FIXN]
        cmp     eax, 254
        jae     .Loverflow
        lea     rdi, [rbp - EL_FIXUPS]
        lea     rcx, [rax*8]
        add     rdi, rcx
        lea     r9d, [rsi - 9]                      # patch_off of the jnz rel32
        mov     dword ptr [rdi], r9d
        mov     r9, qword ptr [r15 + II_IMM]
        mov     dword ptr [rdi+4], r9d              # then label = imm & 0xFFFFFFFF
        lea     ecx, [rsi - 4]                      # patch_off of the jmp rel32
        mov     dword ptr [rdi+8], ecx
        shr     r9, 32
        mov     dword ptr [rdi+12], r9d             # else label = imm >> 32
        add     eax, 2
        mov     dword ptr [rbp - SC_FIXN], eax
        jmp     .Lnext

# --- Call:  args into rcx/rdx/r8/r9 ; call rel32 ; UirReloc ----------------
.Le_call:
        mov     eax, dword ptr [r15 + II_AUX]
        cmp     eax, 4
        jbe     1f
        mov     eax, 4
1:      mov     dword ptr [rbp - SC_AUX], eax
        test    eax, eax
        jz      .Lcall_emit
        LOADV   0x48, 0x8D, r9                      # arg0 -> rcx
        cmp     dword ptr [rbp - SC_AUX], 2
        jb      .Lcall_emit
        LOADV   0x48, 0x95, rdx                     # arg1 -> rdx
        cmp     dword ptr [rbp - SC_AUX], 3
        jb      .Lcall_emit
        movzx   eax, word ptr [r15 + II_SRC3]
        LOADV   0x4C, 0x85, rax                     # arg2 -> r8
        cmp     dword ptr [rbp - SC_AUX], 4
        jb      .Lcall_emit
        movzx   eax, word ptr [r15 + II_SRC4]
        LOADV   0x4C, 0x8D, rax                     # arg3 -> r9
.Lcall_emit:
        BUMP    5
        lea     r9d, [rsi + 1]                      # code_offset of the rel32 field
        E1      0xE8                                # call rel32
        E4Z
        mov     rax, qword ptr [rbp - SC_RELOCN]
        cmp     rax, qword ptr [rbp - SC_RELOCCAP]
        jae     .Loverflow
        mov     rcx, qword ptr [rbp - SC_RELOCS]
        lea     rdx, [rax + rax*2]                  # *3
        shl     rdx, 3                              # *24 = sizeof(UirReloc)
        add     rcx, rdx
        mov     dword ptr [rcx + 0], r9d            # code_offset
        mov     dword ptr [rcx + 4], RELOC_CALL32   # kind
        mov     edx, dword ptr [r15 + II_IMM]       # sym_index = callee index
        mov     dword ptr [rcx + 8], edx
        mov     dword ptr [rcx + 12], 0             # addend
        mov     qword ptr [rcx + 16], 0             # reserved
        inc     rax
        mov     qword ptr [rbp - SC_RELOCN], rax
        cmp     r8d, VREG_NONE
        je      .Lnext
        STOREV  0x48, 0x85, r8                      # dst = rax
        jmp     .Lnext

# --- Ret:  [mov rax,[src1] ;] mov rsp,rbp ; pop rbp ; ret ------------------
.Le_ret:
        mov     eax, dword ptr [r15 + II_AUX]
        test    eax, eax
        jz      .Lret_epilogue
        LOADV   0x48, 0x85, r9
.Lret_epilogue:
        BUMP    5
        E1      0x48
        E1      0x89
        E1      0xEC                                # mov rsp, rbp
        E1      0x5D                                # pop rbp
        E1      0xC3                                # ret
        jmp     .Lnext

# --- end of instruction stream: guarantee an epilogue exists ---------------
.Lfinish:
        BUMP    5
        E1      0x48
        E1      0x89
        E1      0xEC
        E1      0x5D
        E1      0xC3

# --- pass 2: resolve every rel32 fixup ------------------------------------
        xor     r14d, r14d
.Lpatch:
        mov     eax, dword ptr [rbp - SC_FIXN]
        cmp     r14d, eax
        jae     .Lpatched
        lea     rdi, [rbp - EL_FIXUPS]
        mov     eax, dword ptr [rdi + r14*8]        # patch_off
        mov     ecx, dword ptr [rdi + r14*8 + 4]    # label id
        cmp     ecx, 255
        ja      .Lfail3
        lea     rdx, [rbp - EL_LABELS]
        mov     edx, dword ptr [rdx + rcx*4]        # target offset
        cmp     edx, -1
        je      .Lfail3                             # label never defined
        sub     edx, eax
        sub     edx, 4                              # rel32 = target - (patch_off + 4)
        mov     dword ptr [r10 + rax], edx
        inc     r14d
        jmp     .Lpatch
.Lpatched:
        mov     rax, qword ptr [rbp - SC_RELOCN]
        mov     rdi, qword ptr [rbp - SC_OUT]       # r15 is the instruction cursor now
        mov     qword ptr [rdi + CB_RELOCN], rax
        mov     qword ptr [rdi + CB_LEN], rsi
        xor     eax, eax
        jmp     .Lepi

.Loverflow:
.Lfail:
        mov     eax, -1
        jmp     .Lepi
.Lfail2:
        mov     eax, -2
        jmp     .Lepi
.Lfail3:
        mov     eax, -3

.Lepi:
        add     rsp, EL_SUB
        pop     r15
        pop     r14
        pop     r13
        pop     r12
        pop     rsi
        pop     rdi
        pop     rbx
        pop     rbp
        ret
