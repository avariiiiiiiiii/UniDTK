# emit_arm64.S — hand-crafted x86-64 assembly AArch64 (AAPCS64) machine-code emitter.
#
# uasm_emit_arm64(func: *const UirFunc, alloc: *const RegAllocResult, out: *mut CodeBuf) -> i32
#
# Win64 ABI: rcx = func, rdx = alloc, r8 = out.
# Preserves rbx, rbp, rdi, rsi, r12..r15. Local stack usage: 3136 bytes (< 3800).
#
# Emits 100% valid executable 32-bit AArch64 instructions directly into out->data.
# Every AArch64 encoding below was verified with the Android NDK llvm-objdump
# (aarch64-linux-android) against clang-assembled reference instructions.
#
# Frame contract (locked by SPEC.md / src/abi.rs):
#   prologue:  stp x29, x30, [sp, #-16]!   (0xA9BF7BFD)
#              mov x29, sp                 (0x910003FD)
#              sub sp, sp, #total_frame    total_frame = frame_size + 32
#              stur x0..x3, [x29, #-32..-8]  (home incoming params X0..X3)
#   vreg v home:   [sp + spill_slot[v]]   (spill_slot read from alloc->spill_slot)
#   param i home:  [x29 - 32 + i*8]       (Param op loads via ldur)
#   alloca area:   sp + ((vreg_count*8 + 7) & !7) + imm
#   epilogue:   mov sp, x29 ; ldp x29, x30, [sp], #16 ; ret
#
# Returns: 0 ok, -1 code/reloc buffer overflow, -2 unsupported op/operand,
#          -3 bad label id / bad spill slot / branch out of range / fixup overflow.

    .intel_syntax noprefix
    .text
    .globl uasm_emit_arm64

    .equ MAX_LABELS, 256
    .equ MAX_FIXUPS, 256
    .equ LOCAL_SIZE, 3144

# ---- local frame layout (rbp-relative) ----
#   Saved callee-saved regs (rbx..r15) live above rbp; locals live cleanly at
#   [rbp-8]..[rbp-3136] with 8-byte alignment padding so rsp % 16 == 0.
#   [rbp-8]    u64  L_ORIG       out->data at entry
#   [rbp-16]   u64  L_RELOC_CUR  current reloc write pointer
#   [rbp-24]   u64  L_RELOC_END  out->relocs + reloc_cap*24
#   [rbp-32]   u64  L_INST_END   insts + inst_count*32
#   [rbp-40]   u64  L_TOTALFRM   total_frame = frame_size + 32
#   [rbp-48]   u64  L_VAL        value spill for .Lemit_imm64
#   [rbp-52]   u8   L_ERR        error code (0 ok, 1 ovf, 2 unsup, 3 bad)
#   [rbp-56]   u32  L_FIXCOUNT   number of recorded branch fixups
#   [rbp-60]   u32  L_PATCH      scratch patch offset
#   [rbp-1088] 256 x u32         label byte offsets (0xFFFFFFFF = undefined)
#   [rbp-3136] 256 x 8 bytes     fixups {u32 patch_off; u32 (label<<1)|kind}

uasm_emit_arm64:
    push rbx
    push rdi
    push rsi
    push r12
    push r13
    push r14
    push r15
    push rbp
    mov rbp, rsp
    sub rsp, LOCAL_SIZE

    mov r14, rcx                    # r14 = func
    mov r15, rdx                    # r15 = alloc
    mov r13, r8                     # r13 = out

    mov rax, qword ptr [r13]        # out->data
    mov qword ptr [rbp-8], rax      # L_ORIG
    mov r12, rax
    add r12, qword ptr [r13+8]      # r12 = write ptr = data + len
    mov rdi, rax
    add rdi, qword ptr [r13+16]     # rdi = end ptr = data + cap

    mov rsi, qword ptr [r15+8]      # rsi = alloc->spill_slot

    mov rax, qword ptr [r13+24]     # out->relocs
    mov rcx, qword ptr [r13+32]     # reloc_count
    imul rcx, rcx, 24
    add rax, rcx
    mov qword ptr [rbp-16], rax     # L_RELOC_CUR
    mov rax, qword ptr [r13+24]
    mov rcx, qword ptr [r13+40]     # reloc_cap
    imul rcx, rcx, 24
    add rax, rcx
    mov qword ptr [rbp-24], rax     # L_RELOC_END

    mov rax, qword ptr [r14+16]     # func->insts
    mov rcx, qword ptr [r14+24]     # func->inst_count
    shl rcx, 5                      # * sizeof(UirInst) = 32
    add rax, rcx
    mov qword ptr [rbp-32], rax     # L_INST_END

    mov byte ptr [rbp-52], 0        # L_ERR = 0
    mov dword ptr [rbp-56], 0       # L_FIXCOUNT = 0

    # init label offsets to 0xFFFFFFFF (undefined sentinel)
    lea rdi, [rbp-1088]
    mov ecx, MAX_LABELS
    mov eax, -1
    rep stosd
    mov rdi, qword ptr [r13]        # reload end ptr (rdi clobbered)
    add rdi, qword ptr [r13+16]

    mov rbx, qword ptr [r14+16]     # rbx = inst cursor

    # ================= AAPCS64 prologue =================
    mov eax, 0xA9BF7BFD             # stp x29, x30, [sp, #-16]!
    call .Lemit4
    mov eax, 0x910003FD             # mov x29, sp
    call .Lemit4

    mov eax, dword ptr [r15+16]     # alloc->frame_size (u32, zero-extends)
    add rax, 32                     # total_frame = frame_size + 32
    mov qword ptr [rbp-40], rax
    cmp rax, 4095
    ja .Lbigframe
    shl eax, 10
    or eax, 0xD10003FF              # sub sp, sp, #total_frame
    call .Lemit4
    jmp .Lframe_done
.Lbigframe:
    mov rax, qword ptr [rbp-40]
    mov ecx, 9
    call .Lemit_imm64               # movz/movk x9, #total_frame
    mov eax, 0xCB2963FF             # sub sp, sp, x9 (extended uxtx; SP form)
    call .Lemit4
.Lframe_done:
    mov eax, 0xF81E03A0             # stur x0, [x29, #-32]
    call .Lemit4
    mov eax, 0xF81E83A1             # stur x1, [x29, #-24]
    call .Lemit4
    mov eax, 0xF81F03A2             # stur x2, [x29, #-16]
    call .Lemit4
    mov eax, 0xF81F83A3             # stur x3, [x29, #-8]
    call .Lemit4

    # ================= main instruction loop =================
.Lloop:
    cmp rbx, qword ptr [rbp-32]
    jae .Lpass2
    movzx eax, byte ptr [rbx+1]     # inst.flags
    test al, 1                      # FLAG_DEAD
    jnz .Lnext
    movzx eax, byte ptr [rbx]       # inst.op
    cmp eax, 30
    ja .Lbadop
    lea rdx, [rip+.Ljt]
    jmp qword ptr [rdx+rax*8]

.Lbadop:
    mov byte ptr [rbp-52], 2        # unsupported opcode
    jmp .Lnext

.Lnext:
    cmp byte ptr [rbp-52], 0
    jne .Lerr
    add rbx, 32
    jmp .Lloop

# ---- op 0: Nop ----
.Lop0:
    jmp .Lnext

# ---- op 1: ConstI64  dst = imm ----
.Lop1:
    mov rax, qword ptr [rbx+16]     # imm
    mov ecx, 9
    call .Lemit_imm64               # movz/movk x9, #imm
    call .Lst_dst_x9
    jmp .Lnext

# ---- op 2: Mov  dst = src1 ----
.Lop2:
    call .Lld_s1_x9
    call .Lst_dst_x9
    jmp .Lnext

# ---- ops 3..6, 8..13: register binary ops (x9 op x10 -> x9) ----
.Lop3:                              # Add
    mov r10d, 0x8B0A0129            # add x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop4:                              # Sub
    mov r10d, 0xCB0A0129            # sub x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop5:                              # Mul
    mov r10d, 0x9B0A7D29            # mul x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop6:                              # SDiv
    mov r10d, 0x9ACA0D29            # sdiv x9, x9, x10
    call .Lbinop
    jmp .Lnext

# ---- op 7: SRem  dst = src1 - (src1/src2)*src2 ----
.Lop7:
    call .Lld_s1s2
    mov eax, 0x9ACA0D2B             # sdiv x11, x9, x10
    call .Lemit4
    mov eax, 0x9B0AA569             # msub x9, x11, x10, x9
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

.Lop8:                              # And
    mov r10d, 0x8A0A0129            # and x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop9:                              # Or
    mov r10d, 0xAA0A0129            # orr x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop10:                             # Xor
    mov r10d, 0xCA0A0129            # eor x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop11:                             # Shl
    mov r10d, 0x9ACA2129            # lsl x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop12:                             # Shr
    mov r10d, 0x9ACA2529            # lsr x9, x9, x10
    call .Lbinop
    jmp .Lnext
.Lop13:                             # Sar
    mov r10d, 0x9ACA2929            # asr x9, x9, x10
    call .Lbinop
    jmp .Lnext

# ---- ops 14..19: comparisons -> cset ----
.Lop14:                             # CmpEq (cond EQ = 0)
    mov r10d, 0
    jmp .Lcmp_common
.Lop15:                             # CmpNe (cond NE = 1)
    mov r10d, 1
    jmp .Lcmp_common
.Lop16:                             # CmpLt (cond LT = 0xB)
    mov r10d, 0xB
    jmp .Lcmp_common
.Lop17:                             # CmpLe (cond LE = 0xD)
    mov r10d, 0xD
    jmp .Lcmp_common
.Lop18:                             # CmpGt (cond GT = 0xC)
    mov r10d, 0xC
    jmp .Lcmp_common
.Lop19:                             # CmpGe (cond GE = 0xA)
    mov r10d, 0xA
.Lcmp_common:
    call .Lld_s1s2
    mov eax, 0xEB0A013F             # subs xzr, x9, x10 (cmp x9, x10)
    call .Lemit4
    xor r10d, 1                     # cset uses inverted condition
    shl r10d, 12
    mov eax, 0x9A9F07E9             # csinc x9, xzr, xzr, inv_cond (cset x9, cond)
    or eax, r10d
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

# ---- op 20: Load64  dst = *(i64*)(src1 + imm) ----
.Lop20:
    call .Loff_s1
    call .Lemit_ld_x10              # ldr x10, [sp, #off(src1)]
    mov rax, qword ptr [rbx+16]     # imm
    test rax, rax
    jz .Lop20_noimm
    mov ecx, 11
    call .Lemit_imm64               # materialize imm into x11
    mov eax, 0x8B0B014A             # add x10, x10, x11
    call .Lemit4
.Lop20_noimm:
    mov eax, 0xF9400149             # ldr x9, [x10]
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

# ---- op 21: Store64  *(i64*)(src1 + imm) = src2 ----
.Lop21:
    call .Loff_s1
    call .Lemit_ld_x10              # x10 = src1 (address base)
    call .Loff_s2
    call .Lemit_ld_x9               # x9 = src2 (value)
    mov rax, qword ptr [rbx+16]     # imm
    test rax, rax
    jz .Lop21_noimm
    mov ecx, 11
    call .Lemit_imm64
    mov eax, 0x8B0B014A             # add x10, x10, x11
    call .Lemit4
.Lop21_noimm:
    mov eax, 0xF9000149             # str x9, [x10]
    call .Lemit4
    jmp .Lnext

# ---- op 22: Alloca  dst = sp + ((vreg_count*8+7)&!7) + imm ----
.Lop22:
    mov eax, dword ptr [r14+32]     # func->vreg_count
    shl eax, 3                      # * 8
    add eax, 7
    and eax, -8                     # & !7
    mov edx, eax                    # zero-extend to rdx
    add rdx, qword ptr [rbx+16]     # + imm
    mov rax, rdx
    mov ecx, 11
    call .Lemit_imm64               # x11 = offset
    mov eax, 0x8B2B63E9             # add x9, sp, x11 (extended uxtx)
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

# ---- op 23: Jmp  goto label(imm) ----
.Lop23:
    mov rax, r12
    sub rax, qword ptr [rbp-8]      # patch_off = current code length
    mov dword ptr [rbp-60], eax
    mov eax, 0x14000000             # b #0 placeholder
    call .Lemit4
    mov eax, dword ptr [rbp-60]
    xor ecx, ecx                    # kind = 0 (B26)
    mov edx, dword ptr [rbx+16]     # label id = imm low 32
    call .Lrecord_fixup
    jmp .Lnext

# ---- op 24: BrIf  if src1 != 0 goto label(imm lo32) else label(imm hi32) ----
.Lop24:
    call .Lld_s1_x9                 # ldr x9, [sp, #off(src1)]
    mov rax, r12
    sub rax, qword ptr [rbp-8]
    mov dword ptr [rbp-60], eax
    mov eax, 0xB5000009             # cbnz x9, #0 placeholder
    call .Lemit4
    mov eax, dword ptr [rbp-60]
    mov ecx, 1                      # kind = 1 (CBNZ19)
    mov edx, dword ptr [rbx+16]     # then label = imm & 0xFFFFFFFF
    call .Lrecord_fixup
    mov rax, r12
    sub rax, qword ptr [rbp-8]
    mov dword ptr [rbp-60], eax
    mov eax, 0x14000000             # b #0 placeholder
    call .Lemit4
    mov eax, dword ptr [rbp-60]
    xor ecx, ecx                    # kind = 0 (B26)
    mov rdx, qword ptr [rbx+16]
    shr rdx, 32                     # else label = imm >> 32
    call .Lrecord_fixup
    jmp .Lnext

# ---- op 25: Call  dst = call func(imm) with aux args (src1..src4) ----
.Lop25:
    mov r8d, dword ptr [rbx+12]     # aux = arg count
    cmp r8d, 4
    ja .Lop25_bad
    test r8d, r8d
    jz .Lop25_argsdone
    call .Loff_s1
    call .Lemit_ld_x0               # ldr x0, [sp, #off(src1)]
    cmp r8d, 2
    jb .Lop25_argsdone
    call .Loff_s2
    call .Lemit_ld_x1               # ldr x1, [sp, #off(src2)]
    cmp r8d, 3
    jb .Lop25_argsdone
    call .Loff_s3
    call .Lemit_ld_x2               # ldr x2, [sp, #off(src3)]
    cmp r8d, 4
    jb .Lop25_argsdone
    call .Loff_s4
    call .Lemit_ld_x3               # ldr x3, [sp, #off(src4)]
.Lop25_argsdone:
    mov rax, r12
    sub rax, qword ptr [rbp-8]
    mov dword ptr [rbp-60], eax     # bl_offset
    mov eax, 0x94000000             # bl #0 placeholder
    call .Lemit4
    call .Lappend_reloc             # UirReloc{kind=RELOC_ARM64_CALL26}
    call .Lst_dst_x0                # str x0 -> dst (skip if dst == 0xFFFF)
    jmp .Lnext
.Lop25_bad:
    mov byte ptr [rbp-52], 2        # arg count > 4 unsupported
    jmp .Lnext

# ---- op 26: Ret  return src1 (aux != 0) or void ----
.Lop26:
    mov eax, dword ptr [rbx+12]     # aux
    test eax, eax
    jz .Lop26_void
    call .Loff_s1
    call .Lemit_ld_x0               # ldr x0, [sp, #off(src1)]
.Lop26_void:
    mov eax, 0x910003BF             # mov sp, x29
    call .Lemit4
    mov eax, 0xA8C17BFD             # ldp x29, x30, [sp], #16
    call .Lemit4
    mov eax, 0xD65F03C0             # ret
    call .Lemit4
    jmp .Lnext

# ---- op 27: Label  define label id = imm ----
.Lop27:
    mov edx, dword ptr [rbx+16]     # label id
    cmp edx, MAX_LABELS
    jae .Lop27_bad
    mov rax, r12
    sub rax, qword ptr [rbp-8]      # current code offset
    lea rcx, [rbp-1088]
    mov dword ptr [rcx+rdx*4], eax
    jmp .Lnext
.Lop27_bad:
    mov byte ptr [rbp-52], 3
    jmp .Lnext

# ---- op 28: Param  dst = incoming argument imm (0..3) ----
.Lop28:
    mov edx, dword ptr [rbx+16]     # param index
    cmp edx, 4
    jae .Lop28_bad
    shl edx, 15                     # (i*8) << 12 == i << 15
    mov eax, 0xF85E03A9             # ldur x9, [x29, #-32]
    add eax, edx                    # ldur x9, [x29, #-32 + i*8]
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext
.Lop28_bad:
    mov byte ptr [rbp-52], 2
    jmp .Lnext

# ---- op 29: Neg  dst = -src1 ----
.Lop29:
    call .Lld_s1_x9
    mov eax, 0xCB0903E9             # sub x9, xzr, x9
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

# ---- op 30: Not  dst = ~src1 ----
.Lop30:
    call .Lld_s1_x9
    mov eax, 0xAA2903E9             # orn x9, xzr, x9 (mvn x9, x9)
    call .Lemit4
    call .Lst_dst_x9
    jmp .Lnext

# ================= pass 2: finalize + patch branches =================
.Lpass2:
    cmp byte ptr [rbp-52], 0
    jne .Lerr
    mov rax, r12
    sub rax, qword ptr [rbp-8]
    mov qword ptr [r13+8], rax      # out->len = total bytes emitted

    mov rax, qword ptr [rbp-16]     # reloc_cur
    sub rax, qword ptr [r13+24]     # - out->relocs
    xor edx, edx
    mov ecx, 24
    div rcx                         # rax = reloc count
    mov qword ptr [r13+32], rax     # out->reloc_count

    mov r8d, dword ptr [rbp-56]     # fixup count
    xor r9d, r9d                    # i = 0
.Lpatch_loop:
    cmp r9d, r8d
    jae .Lsuccess
    lea rax, [rbp-3136]
    mov ecx, dword ptr [rax+r9*8]   # patch_off
    mov edx, dword ptr [rax+r9*8+4] # packed (label<<1)|kind
    mov esi, edx
    and esi, 1                      # kind
    shr edx, 1                      # label id
    lea rax, [rbp-1088]
    mov eax, dword ptr [rax+rdx*4]  # target_off
    cmp eax, -1                     # undefined label sentinel
    je .Lbadlabel
    sub eax, ecx                    # delta_bytes = target - patch_off
    test al, 3
    jnz .Lbadlabel                  # must be 4-byte aligned
    sar eax, 2                      # delta_words (signed)
    test esi, esi
    jnz .Lpatch_cbnz
    # B: imm26 word offset, range +-2^25 words
    cmp eax, 0x2000000
    jge .Lbadlabel
    cmp eax, -0x2000000
    jl .Lbadlabel
    and eax, 0x03FFFFFF
    or eax, 0x14000000
    jmp .Lpatch_write
.Lpatch_cbnz:
    # CBNZ: imm19 word offset, range +-2^18 words
    cmp eax, 0x40000
    jge .Lbadlabel
    cmp eax, -0x40000
    jl .Lbadlabel
    and eax, 0x7FFFF
    shl eax, 5
    or eax, 0xB5000009
.Lpatch_write:
    add rcx, qword ptr [rbp-8]      # rcx = orig data + patch_off (ecx zero-extended)
    mov dword ptr [rcx], eax
    inc r9d
    jmp .Lpatch_loop

.Lbadlabel:
    mov byte ptr [rbp-52], 3
.Lerr:
    movzx eax, byte ptr [rbp-52]
    neg eax                         # return -code
    jmp .Lret
.Lsuccess:
    xor eax, eax
.Lret:
    add rsp, LOCAL_SIZE
    pop rbp
    pop r15
    pop r14
    pop r13
    pop r12
    pop rsi
    pop rdi
    pop rbx
    ret

# ================= helper subroutines =================
# All helpers are entered via `call` and may tail-jmp deeper; the final
# `ret` always returns to the original caller. Errors are reported through
# the L_ERR byte, checked by the main loop at .Lnext.

# ---- .Lemit4: emit 32-bit word in eax at r12, advance r12 ----
# clobbers: r11, flags. Sets L_ERR=1 on buffer overflow.
.Lemit4:
    lea r11, [r12+4]
    cmp r11, rdi
    ja .Lemit4_ovf
    mov dword ptr [r12], eax
    mov r12, r11
    ret
.Lemit4_ovf:
    mov byte ptr [rbp-52], 1
    ret

# ---- .Lslot_off: ecx = vreg index -> eax = spill byte offset ----
# Validates v < vreg_count, 0 <= off <= 32760, off % 8 == 0.
# clobbers: eax, flags. Sets L_ERR=3 and returns eax=0 on bad slot.
.Lslot_off:
    cmp ecx, dword ptr [r14+32]     # func->vreg_count
    jae .Lslot_bad
    mov eax, dword ptr [rsi+rcx*4]  # alloc->spill_slot[v]
    test eax, eax
    js .Lslot_bad
    cmp eax, 32760                  # max LDR/STR unsigned imm12*8 offset
    ja .Lslot_bad
    test al, 7
    jnz .Lslot_bad
    ret
.Lslot_bad:
    mov byte ptr [rbp-52], 3
    xor eax, eax
    ret

# ---- operand offset helpers (tail-call .Lslot_off) ----
.Loff_s1:
    movzx ecx, word ptr [rbx+4]
    jmp .Lslot_off
.Loff_s2:
    movzx ecx, word ptr [rbx+6]
    jmp .Lslot_off
.Loff_s3:
    movzx ecx, word ptr [rbx+8]
    jmp .Lslot_off
.Loff_s4:
    movzx ecx, word ptr [rbx+10]
    jmp .Lslot_off

# ---- load/store emit helpers: eax = spill byte offset ----
# off<<7 == (off>>3)<<10 for 8-aligned offsets.
.Lemit_ld_x9:
    shl eax, 7
    or eax, 0xF94003E9              # ldr x9, [sp, #off]
    jmp .Lemit4
.Lemit_ld_x10:
    shl eax, 7
    or eax, 0xF94003EA              # ldr x10, [sp, #off]
    jmp .Lemit4
.Lemit_ld_x0:
    shl eax, 7
    or eax, 0xF94003E0              # ldr x0, [sp, #off]
    jmp .Lemit4
.Lemit_ld_x1:
    shl eax, 7
    or eax, 0xF94003E1              # ldr x1, [sp, #off]
    jmp .Lemit4
.Lemit_ld_x2:
    shl eax, 7
    or eax, 0xF94003E2              # ldr x2, [sp, #off]
    jmp .Lemit4
.Lemit_ld_x3:
    shl eax, 7
    or eax, 0xF94003E3              # ldr x3, [sp, #off]
    jmp .Lemit4
.Lemit_st_x9:
    shl eax, 7
    or eax, 0xF90003E9              # str x9, [sp, #off]
    jmp .Lemit4
.Lemit_st_x0:
    shl eax, 7
    or eax, 0xF90003E0              # str x0, [sp, #off]
    jmp .Lemit4

# ---- composite operand helpers ----
.Lld_s1_x9:
    call .Loff_s1
    jmp .Lemit_ld_x9
.Lld_s1s2:
    call .Loff_s1
    call .Lemit_ld_x9               # ldr x9, [sp, #off(src1)]
    call .Loff_s2
    jmp .Lemit_ld_x10               # ldr x10, [sp, #off(src2)]
.Lst_dst_x9:
    movzx ecx, word ptr [rbx+2]     # inst.dst
    cmp ecx, 0xFFFF                 # VREG_NONE
    je .Lstd9_skip
    call .Lslot_off
    jmp .Lemit_st_x9
.Lstd9_skip:
    ret
.Lst_dst_x0:
    movzx ecx, word ptr [rbx+2]
    cmp ecx, 0xFFFF
    je .Lstd0_skip
    call .Lslot_off
    jmp .Lemit_st_x0
.Lstd0_skip:
    ret

# ---- .Lbinop: r10d = AArch64 opcode word; ld s1->x9, s2->x10; op; st dst ----
# clobbers: eax, ecx, r11, flags (r10 preserved)
.Lbinop:
    call .Lld_s1s2
    mov eax, r10d
    call .Lemit4
    call .Lst_dst_x9
    ret

# ---- .Lemit_imm64: rax = 64-bit value, ecx = target reg (9 or 11) ----
# Emits movz xr, #lo16, then movk xr, #chunk, lsl #16/32/48 for each
# nonzero 16-bit chunk (zero chunks skipped to keep code tiny).
# clobbers: rax, rdx, r9, r11, flags; uses [rbp-48].
.Lemit_imm64:
    mov qword ptr [rbp-48], rax
    mov r9d, ecx                    # target register base
    mov edx, eax
    and edx, 0xFFFF
    shl edx, 5
    or edx, 0xD2800000              # movz base (hw = 0)
    or edx, r9d
    mov eax, edx
    call .Lemit4
    mov rax, qword ptr [rbp-48]
    shr rax, 16
    and eax, 0xFFFF
    jz .Lei_c2
    shl eax, 5
    or eax, 0xF2A00000              # movk base (hw = 1, lsl #16)
    or eax, r9d
    call .Lemit4
.Lei_c2:
    mov rax, qword ptr [rbp-48]
    shr rax, 32
    and eax, 0xFFFF
    jz .Lei_c3
    shl eax, 5
    or eax, 0xF2C00000              # movk base (hw = 2, lsl #32)
    or eax, r9d
    call .Lemit4
.Lei_c3:
    mov rax, qword ptr [rbp-48]
    shr rax, 48
    and eax, 0xFFFF
    jz .Lei_done
    shl eax, 5
    or eax, 0xF2E00000              # movk base (hw = 3, lsl #48)
    or eax, r9d
    call .Lemit4
.Lei_done:
    ret

# ---- .Lrecord_fixup: eax = patch_off, ecx = kind (0=B26, 1=CBNZ19),
#      edx = label id. Appends to the fixup array.
# clobbers: r8, r9, flags. Sets L_ERR=3 on bad label / fixup overflow.
.Lrecord_fixup:
    cmp edx, MAX_LABELS
    jae .Lrf_bad
    mov r8d, dword ptr [rbp-56]     # fixup count
    cmp r8d, MAX_FIXUPS
    jae .Lrf_bad
    lea r9, [rbp-3136]
    mov dword ptr [r9+r8*8], eax    # patch_off
    shl edx, 1
    or edx, ecx                     # (label<<1)|kind
    mov dword ptr [r9+r8*8+4], edx
    inc r8d
    mov dword ptr [rbp-56], r8d
    ret
.Lrf_bad:
    mov byte ptr [rbp-52], 3
    ret

# ---- .Lappend_reloc: append UirReloc for the bl at [rbp-60] ----
# { code_offset = bl offset, kind = 2 (RELOC_ARM64_CALL26),
#   sym_index = imm low 32, addend = 0, reserved = 0 }
# clobbers: rax, rcx, rdx, flags. Sets L_ERR=1 on reloc buffer overflow.
.Lappend_reloc:
    mov rax, qword ptr [rbp-16]     # reloc_cur
    lea rdx, [rax+24]
    cmp rdx, qword ptr [rbp-24]     # reloc_end
    ja .Lar_bad
    mov ecx, dword ptr [rbp-60]
    mov dword ptr [rax], ecx        # code_offset
    mov dword ptr [rax+4], 2        # kind = RELOC_ARM64_CALL26
    mov ecx, dword ptr [rbx+16]
    mov dword ptr [rax+8], ecx      # sym_index = imm low 32
    mov dword ptr [rax+12], 0       # addend
    mov qword ptr [rax+16], 0       # reserved
    mov qword ptr [rbp-16], rdx
    ret
.Lar_bad:
    mov byte ptr [rbp-52], 1
    ret

# ================= opcode dispatch table (31 entries) =================
    .align 8
.Ljt:
    .quad .Lop0,  .Lop1,  .Lop2,  .Lop3,  .Lop4,  .Lop5,  .Lop6,  .Lop7
    .quad .Lop8,  .Lop9,  .Lop10, .Lop11, .Lop12, .Lop13, .Lop14, .Lop15
    .quad .Lop16, .Lop17, .Lop18, .Lop19, .Lop20, .Lop21, .Lop22, .Lop23
    .quad .Lop24, .Lop25, .Lop26, .Lop27, .Lop28, .Lop29, .Lop30
