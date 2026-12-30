# ============================================================================
#  udtk-asm-llvm — hand-crafted x86-64 SSA/IR optimizer (`uasm_opt_func`)
#  ---------------------------------------------------------------------------
#  Win64 ABI:  rcx = *mut UirFunc  ->  rax = folded / simplified instruction count
#
#  Performs, entirely in hand-written Intel-syntax x86-64 assembly:
#    * constant propagation + folding (ConstI64 / Mov / binary ALU / Neg / Not)
#    * algebraic identities (x+0, 0+x, x-0, x-x, x*1, 1*x, x*0, 0*x, x^x)
#    * copy propagation (Mov of a known constant -> ConstI64)
#    * dead self-move marking (Mov dst,dst -> FLAG_DEAD)
#    * soundness barrier: every Label (op=27) invalidates the whole known-constant
#      table, so loop-carried / non-SSA reassigned variables are never folded.
#
#  Stack frame (all offsets from rbp, total 2368 bytes, well below one 4 KiB page):
#    rbp-8 .. rbp-56   saved rbx, rdi, rsi, r12, r13, r14, r15
#    rbp-2104          const_val[256]    (256 * i64 = 2048 bytes)  rbp-2104..rbp-57
#    rbp-2360          const_valid[256]  (256 * u8  =  256 bytes)  rbp-2360..rbp-2105
# ============================================================================
        .intel_syntax noprefix
        .text

# --- UirFunc field offsets (src/abi.rs, compile-time asserted) ---------------
        .equ UIF_INSTS,     16              # insts: *mut UirInst
        .equ UIF_INSTCOUNT, 24              # inst_count: u64

# --- UirInst field offsets (32-byte record) ---------------------------------
        .equ II_OP,    0                    # op: u8
        .equ II_FLAGS, 1                    # flags: u8
        .equ II_DST,   2                    # dst: u16
        .equ II_SRC1,  4                    # src1: u16
        .equ II_SRC2,  6                    # src2: u16
        .equ II_IMM,   16                   # imm: i64
        .equ II_SIZE,  32

# --- opcodes (src/abi.rs UirOp) ---------------------------------------------
        .equ OP_NOP,    0
        .equ OP_CONST,  1
        .equ OP_MOV,    2
        .equ OP_ADD,    3
        .equ OP_SUB,    4
        .equ OP_MUL,    5
        .equ OP_SDIV,   6
        .equ OP_SREM,   7
        .equ OP_AND,    8
        .equ OP_OR,     9
        .equ OP_XOR,    10
        .equ OP_SHL,    11
        .equ OP_SHR,    12
        .equ OP_SAR,    13
        .equ OP_CMPEQ,  14
        .equ OP_CMPNE,  15
        .equ OP_CMPLT,  16
        .equ OP_CMPLE,  17
        .equ OP_CMPGT,  18
        .equ OP_CMPGE,  19
        .equ OP_NEG,    29
        .equ OP_NOT,    30
        .equ OP_LABEL,  27

        .equ FLAG_DEAD, 1                   # UirInst.flags bit 0

# --- local frame layout ------------------------------------------------------
        .equ LV_VALID,  2360                # const_valid[256] u8  base = rbp-2360
        .equ LV_VAL,    2104                # const_val[256]   i64 base = rbp-2104
        .equ LV_FRAME,  2368                # sub rsp amount (keeps rsp 16-byte aligned)

# ---------------------------------------------------------------------------
#  CVLD  \v (64-bit reg holding a vreg index), \outb (byte reg)
#        \outb = 1 if \v is a tracked known-constant vreg, else 0.
#        Bounds-checked: vregs >= 256 (and VREG_NONE = 0xFFFF) are never tracked.
# ---------------------------------------------------------------------------
        .macro CVLD v, outb
        xor     \outb, \outb
        cmp     \v, 256
        jae     2f
        mov     \outb, byte ptr [rsi + \v]
2:
        .endm

# ---------------------------------------------------------------------------
#  u64 uasm_opt_func(*mut UirFunc)
# ---------------------------------------------------------------------------
        .p2align 4
        .globl  uasm_opt_func
uasm_opt_func:
        push    rbp
        mov     rbp, rsp
        push    rbx
        push    rdi
        push    rsi
        push    r12
        push    r13
        push    r14
        push    r15
        sub     rsp, LV_FRAME

        xor     r14d, r14d                  # folded / simplified counter
        test    rcx, rcx
        je      .Lout
        mov     rbx, qword ptr [rcx + UIF_INSTS]
        mov     r12, qword ptr [rcx + UIF_INSTCOUNT]
        test    r12, r12
        je      .Lout
        test    rbx, rbx
        je      .Lout

        lea     rsi, [rbp - LV_VALID]        # rsi = const_valid base
        lea     rdi, [rbp - LV_VAL]          # rdi = const_val   base

        # const_valid[0..255] = 0
        mov     rdx, rsi
        xor     eax, eax
        mov     ecx, 32
1:      mov     qword ptr [rdx], rax
        add     rdx, 8
        dec     ecx
        jnz     1b

        xor     r13d, r13d                   # r13 = instruction index
.Lloop:
        mov     r15, r13
        shl     r15, 5
        add     r15, rbx                     # r15 = &insts[i]  (i * 32)

        movzx   r8d,  word ptr [r15 + II_DST]        # r8  = dst
        movzx   r9d,  word ptr [r15 + II_SRC1]       # r9  = src1
        movzx   r10d, word ptr [r15 + II_SRC2]       # r10 = src2
        movzx   eax,  byte ptr [r15 + II_OP]

        cmp     eax, OP_CONST
        je      .Lp_const
        cmp     eax, OP_MOV
        je      .Lp_mov
        cmp     eax, OP_LABEL
        je      .Lp_label
        cmp     eax, OP_ADD
        jb      .Lp_clear                    # op 0 (Nop): nothing to track
        cmp     eax, OP_CMPGE
        jbe     .Lp_bin                      # ops 3..19: binary ALU
        cmp     eax, OP_NEG
        je      .Lp_unary
        cmp     eax, OP_NOT
        je      .Lp_unary
        jmp     .Lp_clear                    # Load/Alloca/Call/Param/...: kill dst

# --- ConstI64: remember the constant ---------------------------------------
.Lp_const:
        cmp     r8, 256
        jae     .Lnext
        mov     byte ptr [rsi + r8], 1
        mov     rax, qword ptr [r15 + II_IMM]
        mov     qword ptr [rdi + r8*8], rax
        jmp     .Lnext

# --- Label: invalidate the whole known-constant table (loop soundness) ------
.Lp_label:
        mov     rdx, rsi
        xor     eax, eax
        mov     ecx, 32
1:      mov     qword ptr [rdx], rax
        add     rdx, 8
        dec     ecx
        jnz     1b
        jmp     .Lnext

# --- Mov: dead self-move / copy propagation --------------------------------
.Lp_mov:
        cmp     r9d, r8d
        jne     .Lp_mov_prop
        or      byte ptr [r15 + II_FLAGS], FLAG_DEAD   # Mov v,v is a no-op
        inc     r14
        jmp     .Lnext
.Lp_mov_prop:
        CVLD    r9, dl
        test    dl, dl
        je      .Lp_mov_clr
        mov     rax, qword ptr [rdi + r9*8]            # known constant of src1
        mov     byte ptr [r15 + II_OP], OP_CONST       # rewrite Mov -> ConstI64
        mov     qword ptr [r15 + II_IMM], rax
        cmp     r8, 256
        jae     .Lp_mov_cnt
        mov     byte ptr [rsi + r8], 1
        mov     qword ptr [rdi + r8*8], rax
.Lp_mov_cnt:
        inc     r14
        jmp     .Lnext
.Lp_mov_clr:
        cmp     r8, 256
        jae     .Lnext
        mov     byte ptr [rsi + r8], 0
        jmp     .Lnext

# --- binary ALU (ops 3..19) ------------------------------------------------
.Lp_bin:
        CVLD    r9, r11b                     # r11b = const_valid[src1]
        CVLD    r10, dl                      # dl   = const_valid[src2]
        test    r11b, r11b
        jz      .Lp_bin_ident
        test    dl, dl
        je      .Lp_bin_ident
        movzx   eax, byte ptr [r15 + II_OP]
        cmp     eax, OP_SDIV
        je      .Lp_bin_guard
        cmp     eax, OP_SREM
        je      .Lp_bin_guard
        jmp     .Lp_bin_fold
.Lp_bin_guard:
        # never fold a division/remainder that would trap (#DE): /0 or INT64_MIN/-1
        mov     rax, qword ptr [rdi + r10*8]           # divisor
        test    rax, rax
        je      .Lp_bin_clr
        cmp     rax, -1
        jne     .Lp_bin_fold
        mov     rdx, 0x8000000000000000
        cmp     qword ptr [rdi + r9*8], rdx
        je      .Lp_bin_clr
.Lp_bin_fold:
        mov     rcx, qword ptr [rdi + r9*8]            # rcx = value of src1
        mov     rdx, qword ptr [rdi + r10*8]           # rdx = value of src2
        movzx   eax, byte ptr [r15 + II_OP]
        cmp     eax, OP_ADD
        je      .Lf_add
        cmp     eax, OP_SUB
        je      .Lf_sub
        cmp     eax, OP_MUL
        je      .Lf_mul
        cmp     eax, OP_SDIV
        je      .Lf_div
        cmp     eax, OP_SREM
        je      .Lf_rem
        cmp     eax, OP_AND
        je      .Lf_and
        cmp     eax, OP_OR
        je      .Lf_or
        cmp     eax, OP_XOR
        je      .Lf_xor
        cmp     eax, OP_SHL
        je      .Lf_shl
        cmp     eax, OP_SHR
        je      .Lf_shr
        cmp     eax, OP_SAR
        je      .Lf_sar
        jmp     .Lf_cmp
.Lf_add:
        add     rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_sub:
        sub     rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_mul:
        imul    rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_div:
        mov     r11, rdx
        mov     rax, rcx
        cqo
        idiv    r11
        jmp     .Lp_bin_store
.Lf_rem:
        mov     r11, rdx
        mov     rax, rcx
        cqo
        idiv    r11
        mov     rax, rdx
        jmp     .Lp_bin_store
.Lf_and:
        and     rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_or:
        or      rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_xor:
        xor     rcx, rdx
        mov     rax, rcx
        jmp     .Lp_bin_store
.Lf_shl:
        mov     rax, rcx
        mov     ecx, edx
        shl     rax, cl
        jmp     .Lp_bin_store
.Lf_shr:
        mov     rax, rcx
        mov     ecx, edx
        shr     rax, cl
        jmp     .Lp_bin_store
.Lf_sar:
        mov     rax, rcx
        mov     ecx, edx
        sar     rax, cl
        jmp     .Lp_bin_store
.Lf_cmp:
        movzx   eax, byte ptr [r15 + II_OP]
        cmp     eax, OP_CMPEQ
        je      .Lc_eq
        cmp     eax, OP_CMPNE
        je      .Lc_ne
        cmp     eax, OP_CMPLT
        je      .Lc_lt
        cmp     eax, OP_CMPLE
        je      .Lc_le
        cmp     eax, OP_CMPGT
        je      .Lc_gt
        jmp     .Lc_ge
.Lc_eq:
        cmp     rcx, rdx
        sete    al
        jmp     .Lc_done
.Lc_ne:
        cmp     rcx, rdx
        setne   al
        jmp     .Lc_done
.Lc_lt:
        cmp     rcx, rdx
        setl    al
        jmp     .Lc_done
.Lc_le:
        cmp     rcx, rdx
        setle   al
        jmp     .Lc_done
.Lc_gt:
        cmp     rcx, rdx
        setg    al
        jmp     .Lc_done
.Lc_ge:
        cmp     rcx, rdx
        setge   al
.Lc_done:
        movzx   rax, al
# --- fold result: rewrite the instruction into ConstI64 ---------------------
.Lp_bin_store:
        mov     byte ptr [r15 + II_OP], OP_CONST
        mov     qword ptr [r15 + II_IMM], rax
        cmp     r8, 256
        jae     .Lp_bin_cnt
        mov     byte ptr [rsi + r8], 1
        mov     qword ptr [rdi + r8*8], rax
.Lp_bin_cnt:
        inc     r14
        jmp     .Lnext
.Lp_bin_clr:
        cmp     r8, 256
        jae     .Lnext
        mov     byte ptr [rsi + r8], 0
        jmp     .Lnext

# --- algebraic identities (at most one operand is a known constant here) ---
.Lp_bin_ident:
        movzx   eax, byte ptr [r15 + II_OP]
        cmp     eax, OP_ADD
        je      .Li_add
        cmp     eax, OP_SUB
        je      .Li_sub
        cmp     eax, OP_MUL
        je      .Li_mul
        cmp     eax, OP_XOR
        je      .Li_xor
        jmp     .Lp_bin_clr
.Li_add:
        test    r11b, r11b
        jz      .Li_add_r
        cmp     qword ptr [rdi + r9*8], 0
        jne     .Li_add_r
        mov     r9, r10                      # x + 0 -> x  (src2)
        jmp     .Li_to_mov
.Li_add_r:
        test    dl, dl
        jz      .Lp_bin_clr
        cmp     qword ptr [rdi + r10*8], 0
        jne     .Lp_bin_clr
        jmp     .Li_to_mov                    # 0 + x -> x  (src1 unchanged)
.Li_sub:
        cmp     r9d, r10d
        je      .Li_zero                     # x - x -> 0
        test    dl, dl
        jz      .Lp_bin_clr
        cmp     qword ptr [rdi + r10*8], 0
        jne     .Lp_bin_clr
        jmp     .Li_to_mov                    # x - 0 -> x
.Li_mul:
        test    r11b, r11b
        jz      .Li_mul_r
        mov     rax, qword ptr [rdi + r9*8]
        cmp     rax, 1
        je      .Li_mul_swap                 # 1 * x -> x
        cmp     rax, 0
        je      .Li_zero                     # 0 * x -> 0
.Li_mul_r:
        test    dl, dl
        jz      .Lp_bin_clr
        mov     rax, qword ptr [rdi + r10*8]
        cmp     rax, 1
        je      .Li_to_mov                   # x * 1 -> x
        cmp     rax, 0
        je      .Li_zero                     # x * 0 -> 0
        jmp     .Lp_bin_clr
.Li_mul_swap:
        mov     r9, r10
        jmp     .Li_to_mov
.Li_xor:
        cmp     r9d, r10d
        je      .Li_zero                     # x ^ x -> 0
        jmp     .Lp_bin_clr
.Li_zero:
        mov     byte ptr [r15 + II_OP], OP_CONST
        mov     qword ptr [r15 + II_IMM], 0
        cmp     r8, 256
        jae     .Li_zero_cnt
        mov     byte ptr [rsi + r8], 1
        mov     qword ptr [rdi + r8*8], 0
.Li_zero_cnt:
        inc     r14
        jmp     .Lnext
# --- rewrite to Mov(dst, r9) and re-run copy propagation ------------------
.Li_to_mov:
        mov     byte ptr [r15 + II_OP], OP_MOV
        mov     word ptr [r15 + II_SRC1], r9w
        CVLD    r9, dl
        test    dl, dl
        je      .Li_mov_clr
        mov     rax, qword ptr [rdi + r9*8]
        mov     byte ptr [r15 + II_OP], OP_CONST       # Mov of a constant -> ConstI64
        mov     qword ptr [r15 + II_IMM], rax
        cmp     r8, 256
        jae     .Li_mov_cnt
        mov     byte ptr [rsi + r8], 1
        mov     qword ptr [rdi + r8*8], rax
.Li_mov_cnt:
        inc     r14
        jmp     .Lnext
.Li_mov_clr:
        cmp     r8, 256
        jae     .Li_mov_cnt2
        mov     byte ptr [rsi + r8], 0
.Li_mov_cnt2:
        inc     r14
        jmp     .Lnext

# --- Neg / Not -------------------------------------------------------------
.Lp_unary:
        CVLD    r9, dl
        test    dl, dl
        je      .Lp_bin_clr
        mov     rax, qword ptr [rdi + r9*8]
        movzx   ecx, byte ptr [r15 + II_OP]
        cmp     ecx, OP_NEG
        jne     .Lun_not
        neg     rax
        jmp     .Lun_store
.Lun_not:
        not     rax
.Lun_store:
        mov     byte ptr [r15 + II_OP], OP_CONST
        mov     qword ptr [r15 + II_IMM], rax
        cmp     r8, 256
        jae     .Lun_cnt
        mov     byte ptr [rsi + r8], 1
        mov     qword ptr [rdi + r8*8], rax
.Lun_cnt:
        inc     r14
        jmp     .Lnext

# --- generic: forget whatever constant dst used to hold -------------------
.Lp_clear:
        cmp     r8, 256
        jae     .Lnext
        mov     byte ptr [rsi + r8], 0
        jmp     .Lnext

.Lnext:
        inc     r13
        cmp     r13, r12
        jb      .Lloop

.Lout:
        mov     rax, r14
        add     rsp, LV_FRAME
        pop     r15
        pop     r14
        pop     r13
        pop     r12
        pop     rsi
        pop     rdi
        pop     rbx
        pop     rbp
        ret
