# ============================================================================
#  udtk-asm-llvm — hand-crafted x86-64 register allocator (`uasm_regalloc`)
#  ---------------------------------------------------------------------------
#  Win64 ABI:  rcx = *const UirFunc
#              edx = arch  (0 = ARCH_X86_64, 1 = ARCH_AARCH64)
#              r8  = *mut RegAllocResult
#              eax = 0 on success, -1 on a rejected/invalid input
#
#  Produces the deterministic spill-slot & frame contract locked by SPEC.md:
#    * spill_slot[v] = v * 8   -> every vreg owns a private 8-byte stack home
#    * phys_reg[v]   = -1 (memory resident) or a volatile-register hint 0..3
#      for a vreg whose live interval neither crosses a `call` nor a `label`
#      (so it can never be clobbered and never needs a loop-carried reload)
#    * callee_mask   = 0       -> hints only ever name volatile registers
#    * frame_size rounded up to a 16-byte multiple, plus Win64 shadow space
#
#  Liveness is two real passes over the IR:
#    pass 1: per-vreg [first_def, last_use] intervals (u16, saturating)
#    pass 2: for every `call` (op=25) mark intervals that span it (bit 0),
#            for every `label` (op=27) mark intervals that span it (bit 1)
#
#  Stack frame (offsets from rbp, 2560 bytes of tables + scalars):
#    rbp-8 .. rbp-56    saved rbx, rdi, rsi, r12, r13, r14, r15
#    rbp-568            flags[512]    u8   (bit0 call-cross, bit1 label-cross, bit2 has-def)
#    rbp-1592           last_use[512] u16
#    rbp-2616           first_def[512] u16
#    rbp-2624 ..        scalars
# ============================================================================
        .intel_syntax noprefix
        .text

# --- UirFunc field offsets ---------------------------------------------------
        .equ UIF_INSTS,      16
        .equ UIF_INSTCOUNT,  24
        .equ UIF_VREGCOUNT,  32
        .equ UIF_LOCALBYTES, 40

# --- UirInst field offsets ---------------------------------------------------
        .equ II_OP,    0
        .equ II_DST,   2
        .equ II_SRC1,  4
        .equ II_SRC2,  6
        .equ II_SRC3,  8
        .equ II_SRC4,  10
        .equ II_SIZE,  32

# --- opcodes -----------------------------------------------------------------
        .equ OP_NOP,    0
        .equ OP_STORE64,21
        .equ OP_JMP,    23
        .equ OP_BRIF,   24
        .equ OP_CALL,   25
        .equ OP_RET,    26
        .equ OP_LABEL,  27

# --- RegAllocResult field offsets -------------------------------------------
        .equ RAR_PHYS,   0
        .equ RAR_SLOT,   8
        .equ RAR_FRAME,  16
        .equ RAR_CALLEE, 20

# --- local frame layout ------------------------------------------------------
        .equ RA_FLAGS,  568                 # flags[512]     base = rbp-568
        .equ RA_LAST,   1592                # last_use[512]  base = rbp-1592
        .equ RA_FIRST,  2616                # first_def[512] base = rbp-2616
        .equ SC_CUR,    2624
        .equ SC_LOCAL,  2632
        .equ SC_NOHINT, 2640
        .equ SC_ARCH,   2648
        .equ RA_FRAME,  2616                # sub rsp amount

        .equ F_CALL,    1                   # interval crosses a `call`
        .equ F_LABEL,   2                   # interval crosses a `label`
        .equ F_DEF,     4                   # vreg is defined somewhere

# ---------------------------------------------------------------------------
#  int uasm_regalloc(*const UirFunc, u32 arch, *mut RegAllocResult)
# ---------------------------------------------------------------------------
        .p2align 4
        .globl  uasm_regalloc
uasm_regalloc:
        push    rbp
        mov     rbp, rsp
        push    rbx
        push    rdi
        push    rsi
        push    r12
        push    r13
        push    r14
        push    r15
        sub     rsp, RA_FRAME

        test    rcx, rcx
        je      .Lbad
        test    r8, r8
        je      .Lbad
        cmp     edx, 1
        ja      .Lbad                        # unknown architecture
        mov     r15, r8                      # r15 = out
        mov     dword ptr [rbp - SC_ARCH], edx

        mov     r12, qword ptr [rcx + UIF_INSTS]
        mov     r13, qword ptr [rcx + UIF_INSTCOUNT]
        mov     eax, dword ptr [rcx + UIF_VREGCOUNT]
        cmp     eax, 512
        ja      .Lbad                        # contract limit: vreg_count <= 512
        mov     ebx, eax                     # rbx = vreg_count
        mov     eax, dword ptr [rcx + UIF_LOCALBYTES]
        mov     dword ptr [rbp - SC_LOCAL], eax
        mov     dword ptr [rbp - SC_NOHINT], 0

        # spill_slot / phys_reg arrays must exist when there is work to do
        test    rbx, rbx
        je      .Ltables
        cmp     qword ptr [r15 + RAR_PHYS], 0
        je      .Lbad
        cmp     qword ptr [r15 + RAR_SLOT], 0
        je      .Lbad

.Ltables:
        # zero flags[512] | last_use[512] | first_def[512]  (2560 bytes, 320 qwords)
        lea     rdi, [rbp - RA_FIRST]
        xor     eax, eax
        mov     ecx, 320
        rep stosq

        lea     rsi, [rbp - RA_FLAGS]        # rsi  = flags base
        lea     r10, [rbp - RA_LAST]         # r10  = last_use base
        lea     r11, [rbp - RA_FIRST]        # r11  = first_def base

        # spill_slot[v] = v*8, phys_reg[v] = -1
        mov     rdi, qword ptr [r15 + RAR_SLOT]
        mov     rdx, qword ptr [r15 + RAR_PHYS]
        xor     ecx, ecx
1:      cmp     rcx, rbx
        jae     2f
        lea     eax, [rcx*8]
        mov     dword ptr [rdi + rcx*4], eax
        mov     byte ptr [rdx + rcx], -1
        inc     rcx
        jmp     1b
2:
        cmp     r13, 65535
        jbe     .Lpass1
        mov     dword ptr [rbp - SC_NOHINT], 1     # intervals not representable

        test    r13, r13
        je      .Lframe                            # no instructions: nothing is live
        test    r12, r12
        je      .Lframe                            # a null inst stream: nothing is live

# --- pass 1: record [first_def, last_use] per vreg -------------------------
.Lpass1:
        xor     r14d, r14d
        mov     rax, r12
        mov     qword ptr [rbp - SC_CUR], rax
.Lp1_loop:
        cmp     r14, r13
        jae     .Lpass1_done
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, byte ptr [r8 + II_OP]
        cmp     eax, OP_LABEL
        je      .Lp1_next                     # labels have no operands

        movzx   eax, word ptr [r8 + II_SRC1]
        xor     ecx, ecx
        call    rec_touch
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, word ptr [r8 + II_SRC2]
        xor     ecx, ecx
        call    rec_touch
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, word ptr [r8 + II_SRC3]
        xor     ecx, ecx
        call    rec_touch
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, word ptr [r8 + II_SRC4]
        xor     ecx, ecx
        call    rec_touch

        # instructions that do not define a value
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, byte ptr [r8 + II_OP]
        cmp     eax, OP_NOP
        je      .Lp1_next
        cmp     eax, OP_STORE64
        je      .Lp1_next
        cmp     eax, OP_JMP
        je      .Lp1_next
        cmp     eax, OP_BRIF
        je      .Lp1_next
        cmp     eax, OP_RET
        je      .Lp1_next
        movzx   eax, word ptr [r8 + II_DST]
        mov     ecx, 1
        call    rec_touch
.Lp1_next:
        inc     r14
        add     qword ptr [rbp - SC_CUR], II_SIZE
        jmp     .Lp1_loop
.Lpass1_done:

# --- pass 2: mark intervals that span a call (bit0) or a label (bit1) ------
.Lpass2:
        cmp     dword ptr [rbp - SC_NOHINT], 0
        jne     .Lhint
        xor     r14d, r14d
        mov     rax, r12
        mov     qword ptr [rbp - SC_CUR], rax
.Lp2_loop:
        cmp     r14, r13
        jae     .Lhint
        mov     r8, qword ptr [rbp - SC_CUR]
        movzx   eax, byte ptr [r8 + II_OP]
        cmp     eax, OP_CALL
        je      .Lp2_call
        cmp     eax, OP_LABEL
        jne     .Lp2_next
        mov     r9d, F_LABEL
        jmp     .Lp2_scan
.Lp2_call:
        mov     r9d, F_CALL
.Lp2_scan:
        xor     rdx, rdx
.Lp2_v:
        cmp     rdx, rbx
        jae     .Lp2_next
        test    byte ptr [rsi + rdx], F_DEF
        jz      .Lp2_vnext
        cmp     word ptr [r11 + rdx*2], r14w       # first_def[v] <= i ?
        ja      .Lp2_vnext
        cmp     word ptr [r10 + rdx*2], r14w       # last_use[v]  >= i ?
        jb      .Lp2_vnext
        or      byte ptr [rsi + rdx], r9b
.Lp2_vnext:
        inc     rdx
        jmp     .Lp2_v
.Lp2_next:
        inc     r14
        add     qword ptr [rbp - SC_CUR], II_SIZE
        jmp     .Lp2_loop

# --- register hints: single-block, call-free vregs get volatile 0..3 ------
.Lhint:
        cmp     dword ptr [rbp - SC_NOHINT], 0
        jne     .Lframe
        mov     rdi, qword ptr [r15 + RAR_PHYS]
        xor     r8d, r8d                            # next hint id
        xor     edx, edx                            # v
.Lhint_loop:
        cmp     rdx, rbx
        jae     .Lframe
        cmp     r8d, 4
        jae     .Lframe                             # hints 0..3 already handed out
        movzx   eax, byte ptr [rsi + rdx]
        test    al, F_DEF
        jz      .Lhint_next
        test    al, F_CALL | F_LABEL
        jnz     .Lhint_next
        cmp     word ptr [r10 + rdx*2], 65534       # saturated interval?
        ja      .Lhint_next
        mov     ecx, r8d
        and     ecx, 3
        mov     byte ptr [rdi + rdx], cl
        inc     r8d
.Lhint_next:
        inc     rdx
        jmp     .Lhint_loop

# --- 16-byte aligned frame size -------------------------------------------
.Lframe:
        mov     rax, rbx
        shl     rax, 3                              # vreg_bytes = vreg_count * 8
        mov     ecx, dword ptr [rbp - SC_LOCAL]
        add     ecx, 7
        and     ecx, -8                             # locals = (local_bytes + 7) & !7
        add     rax, rcx
        cmp     dword ptr [rbp - SC_ARCH], 0
        jne     1f
        add     rax, 32                             # Win64 32-byte shadow space
1:      add     rax, 15
        and     rax, -16
        cmp     dword ptr [rbp - SC_ARCH], 0
        jne     2f
        cmp     rax, 32
        jae     3f
        mov     eax, 32
        jmp     3f
2:      cmp     rax, 16
        jae     3f
        mov     eax, 16
3:      mov     dword ptr [r15 + RAR_FRAME], eax
        mov     dword ptr [r15 + RAR_CALLEE], 0
        xor     eax, eax
        jmp     .Lret

.Lbad:
        mov     eax, -1

.Lret:
        add     rsp, RA_FRAME
        pop     r15
        pop     r14
        pop     r13
        pop     r12
        pop     rsi
        pop     rdi
        pop     rbx
        pop     rbp
        ret

# ---------------------------------------------------------------------------
#  rec_touch — record one vreg touch at instruction index r14.
#    in:  rax = vreg index (0..65535), ecx = 1 if this is a definition
#    clobbers: rax, rcx, rdx, r8, r9     preserves: rbx, rsi, r10, r11, r13, r14
# ---------------------------------------------------------------------------
rec_touch:
        cmp     rax, rbx
        jae     9f
        cmp     r14, 65535
        jae     8f                                  # saturated: stop widening
        mov     word ptr [r10 + rax*2], r14w        # last_use[v] = i
8:      test    ecx, ecx
        jz      9f
        test    byte ptr [rsi + rax], F_DEF
        jnz     9f
        or      byte ptr [rsi + rax], F_DEF
        cmp     r14, 65535
        jae     9f
        mov     word ptr [r11 + rax*2], r14w        # first_def[v] = i
9:      ret
