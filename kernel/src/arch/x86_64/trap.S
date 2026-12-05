/* MIT License
 *
 * Copyright (c) 2026 Fei Wang
 *
 * x86_64 trap entry/exit + syscall entry (IDT stubs).
 *
 * ## Frame layout (uniform 168 bytes == sizeof(PtRegs))
 *
 * In 64-bit mode the CPU pushes SS:RSP on EVERY interrupt/exception
 * entry (even same-CPL; Intel SDM Vol 3A 6.14) and IRETQ always pops all
 * five hardware words.  So every stub only has to:
 *
 *   1. push a dummy 0 for vectors WITHOUT a hardware error code (vectors
 *      8,10,11,12,13,14,17,21 push the real code) — the slot overlays
 *      pt_regs.orig_rax at 0x78;
 *   2. push the 15 GPRs so the struct overlays the stack 1:1:
 *
 *   offset  field      pushed by
 *   ------  -----      -------------------------------
 *   0x00    r15        stub (last)
 *   ...     ...        stub
 *   0x70    rdi        stub (first)
 *   0x78    orig_rax   stub dummy / hw error code / syscall nr
 *   0x80    rip        CPU (stub for the SYSCALL path)
 *   0x88    cs         CPU (stub)
 *   0x90    rflags     CPU (stub)
 *   0x98    rsp        CPU (stub)
 *   0xa0    ss         CPU (stub)
 *
 * User-mode entries: the CPU loaded TSS.rsp0 before pushing, so the
 * frame lands exactly at stack_top - 168 — the same contract the riscv64
 * twin keeps and `Task::pt_regs()` computes.  Kernel-mode entries push
 * on the current stack (nested frames, like the reference).
 *
 * ## C ABI alignment
 *
 * Kernel-mode interrupts arrive with arbitrary RSP alignment (the
 * interrupted code is mid-function), so the stub parks the frame
 * pointer in RBP and aligns RSP down to 16 before calling Rust.  RBP is
 * safe to reuse: its interrupted value is already stored in the frame.
 * The rustc target x86_64-unknown-none disables the red zone, so the
 * CPU-pushed frame cannot clobber live stack slots below the
 * interrupted RSP.
 *
 * ## GS / swapgs pairing (SMP)
 *
 * Kernel GS base = &PerCpu[cpu]; user GS base is whatever the task last
 * set (arch_prctl(ARCH_SET_GS) or wrgsbase; 0 unless it did).  Three
 * entry classes, the reference's division:
 *
 *  - Ordinary exceptions and IRQs (TRAP_STUB, error_entry's shape) run
 *    with interrupts masked from the ring switch on, so CS is a sound
 *    guide: user-origin entries SWAPGS, kernel-origin entries never
 *    touch GS, and the one kernel-CS-with-user-GS site — the iretq at
 *    user_iret_label — is recognized by RIP (bad-iret repair).
 *
 *  - SYSCALL swaps GS first thing (hardware does not switch GS) and so
 *    cannot recover the user stack from GS either; it stashes RSP in a
 *    per-CPU scratch slot (the reference entry_SYSCALL_64 trick).
 *
 *  - NMI, #DB and #MC can land on ANY instruction, including the two
 *    windows where CS says kernel but the user GS base is active (after
 *    the ring switch, before the interrupted stub's swapgs; after a
 *    user return's swapgs, before its iretq).  They go through
 *    paranoid_entry, which reads the real GS base instead of trusting
 *    CS.  The user-return paths keep SWAPGS as the instruction right
 *    before iretq/sysretq so no other such window exists.
 *
 * The stubs read the CPU number from %gs:PC_CPU_NUMBER for
 * trap_handler's per-CPU pt_regs slot.
 */

.section .text.trap
.align 8

/* pt_regs offsets — cross-checked by the static asserts in trap.rs */
.set PT_R15,      0x00
.set PT_R14,      0x08
.set PT_R13,      0x10
.set PT_R12,      0x18
.set PT_RBP,      0x20
.set PT_RBX,      0x28
.set PT_R11,      0x30
.set PT_R10,      0x38
.set PT_R9,       0x40
.set PT_R8,       0x48
.set PT_RAX,      0x50
.set PT_RCX,      0x58
.set PT_RDX,      0x60
.set PT_RSI,      0x68
.set PT_RDI,      0x70
.set PT_ORIG_RAX, 0x78
.set PT_RIP,      0x80
.set PT_CS,       0x88
.set PT_RFLAGS,   0x90
.set PT_RSP,      0x98
.set PT_SS,       0xa0
.set PT_SIZE,     0xa8

/* PerCpu offsets (pinned by the asserts in smp.rs) */
.set PC_CPU_NUMBER,      0x00
.set PC_TSS_RSP0,        0x08
.set PC_SYSCALL_SCRATCH, 0x10
/* selector values (GDT indices pinned in trap.rs) */
.set __KERNEL_CS, 0x08
.set __KERNEL_DS, 0x10
.set __USER_CS,   0x33
.set __USER_DS,   0x2b
/* Per-CPU GDT entry 3 (selector 0x18 | RPL 3), the reference's
 * GDT_ENTRY_CPUNODE: its LIMIT field carries the CPU number, so code
 * that must not go through %gs reads the number with LSL
 * (paranoid_entry installs %gs and cannot read it first). */
.set __CPUNODE_SEG,      (3 * 8 + 3)
.set VDSO_CPUNODE_MASK,  0xfff

.set MSR_GS_BASE,        0xC0000101       /* IA32_GS_BASE */
.set CR4_FSGSBASE,       16
.set X86_EFLAGS_DF,      0x400
/* Per-CPU NMI IST stack size — mirrors NMI_STACKS in the arch floor. */
.set NMI_IST_SIZE,       {nmi_ist_size}  /* injected from NmiStack's size */

.set SYSCALL_VECTOR, 0x80

/* TSS field offsets (see Tss in trap.rs) */
.set TSS_RSP0, 0x04
.set TSS_SP2,  0x14

.extern trap_handler
.extern trap_exit
.extern x86_double_fault_dump

/* ============================================================================
 * Exception/IRQ stub macro
 *
 * \vec: vector number (also passed to trap_handler in RDX)
 * \ec:  1 when the CPU pushed an error code (8,10,11,12,13,14,17,21)
 * ============================================================================
 */
.macro TRAP_STUB vec, ec=0
.global stub_\vec
.hidden stub_\vec
stub_\vec:
    /* R70 (direction-flag discipline, reference entry-cld): user code may
     * leave EFLAGS.DF set when an exception/IRQ arrives — interrupt-gate
     * entry clears IF/TF but NOTHING clears DF (only SYSCALL masks it,
     * via IA32_FMASK TF|IF|DF, see trap.rs). The kernel's compiled code
     * and its rep movsb memcpy cores rely on the SysV ABI invariant
     * DF=0; with DF=1 every kernel memcpy lands len-1 bytes BELOW its
     * destination, smashing saved registers and return addresses with
     * the copied bytes. That was the x86 "scribble engine": kernel-mode
     * jumps to small integers / user addresses (#UD rip=0x4c, 0x1bf,
     * 0x6776; #PF rip=user-text), ASCII comm bytes inside Task headers
     * and callee-saved slots, byte-flipped stack pointers, locks stuck
     * on garbage words, and the recursive panic-then-jump-to-garbage
     * loop — with the ownership graph and allocator provably clean (the
     * R69 audit stays silent; the corruption is a legitimate copy with
     * a poisoned direction). Clear DF before anything else; iretq
     * restores the user's own flags on return to user. */
    cld
    .if \ec == 0
    /* orig_rax = -1 on non-syscall entries (the reference's entry_64
     * `movq $-1, ORIG_RAX` convention): the slot distinguishes
     * "syscall frame, slot = nr" from "any other frame, no nr" —
     * /proc/[pid]/syscall keys on it, and nothing else reads the
     * dummy on non-EC frames (EC frames push the hw error code). */
    pushq $-1
    .endif
    /* GPRs in reverse struct order: rdi ends highest (0x70), r15 lowest */
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    /* frame complete; RBP is dead (saved above) — park frame ptr in it */
    movq %rsp, %rbp
    andq $-16, %rsp              /* SysV: RSP 16-aligned at call sites */
    testb $3, PT_CS(%rbp)
    jz 8f
    swapgs                       /* came from user: GS -> percpu       */
    jmp 9f
8:  /* Kernel-origin.  Bad-iret repair (SCRIBBLE2, reference error_entry
     * discipline): trap_exit's user return runs `cli; pops; swapgs;
     * iretq` — an iretq that faults (#GP on a non-canonical user rip,
     * #SS/#PF on the user stack words) pushes THIS frame with CS=0x08
     * even though the exit path already swapgs'ed to the USER base.
     * Running the handler on the user GS base is the scribble engine:
     * with the segv-test habit of mapping page 0, every %gs-relative
     * read then goes through mapped user bytes (a zero page yields
     * "cpu 0") and the handler silently operates on the WRONG CPU's
     * slots — foreign rsp0 installs, cross-stack frames, torn return
     * addresses.  Repair: SWAPGS back to the kernel base and overlay
     * the pending user words onto the frame so the handler classifies
     * the fault as user-origin (SIGSEGV routing) and the exit path's
     * pairing stays balanced. */
    cmpq $user_iret_label, PT_RIP(%rbp)
    jne 9f
    swapgs
    movq PT_RIP+0x28(%rbp), %rax /* pending user rip  (frame + 0xa8)  */
    movq %rax, PT_RIP(%rbp)
    movq PT_CS+0x28(%rbp), %rax
    movq %rax, PT_CS(%rbp)
    movq PT_RFLAGS+0x28(%rbp), %rax
    movq %rax, PT_RFLAGS(%rbp)
    movq PT_RSP+0x28(%rbp), %rax
    movq %rax, PT_RSP(%rbp)
    movq PT_SS+0x28(%rbp), %rax
    movq %rax, PT_SS(%rbp)
9:  movl %gs:PC_CPU_NUMBER, %esi /* arg1: cpu id                      */
    movq $\vec, %rdx             /* arg2: vector                      */
    movq %rbp, %rdi              /* arg0: regs                        */
    call trap_handler
    movq %rbp, %rsp              /* unwind to the exact frame */
    jmp trap_exit
.endm

/* ---- CPU exceptions 0..31 (error-code vectors: 8,10-14,17,21) ----
 * Vector 2 (NMI) is stub_nmi below; vectors 3 (#DB) and 18 (#MC) are
 * PARANOID_STUBs below. */
TRAP_STUB 0
TRAP_STUB 1
TRAP_STUB 4
TRAP_STUB 5
TRAP_STUB 6
TRAP_STUB 7
/* vector 8 (double fault) has its own IST stub below */
TRAP_STUB 9
TRAP_STUB 10, 1
TRAP_STUB 11, 1
TRAP_STUB 12, 1
TRAP_STUB 13, 1
TRAP_STUB 14, 1
TRAP_STUB 15
TRAP_STUB 16
TRAP_STUB 17, 1
TRAP_STUB 19
TRAP_STUB 20
TRAP_STUB 21, 1
TRAP_STUB 22
TRAP_STUB 23
TRAP_STUB 24
TRAP_STUB 25
TRAP_STUB 26
TRAP_STUB 27
TRAP_STUB 28
TRAP_STUB 29
TRAP_STUB 30
TRAP_STUB 31

/* ---- PIC IRQ vectors 32..47 ---- */
TRAP_STUB 32
TRAP_STUB 33
TRAP_STUB 34
TRAP_STUB 35
TRAP_STUB 36
TRAP_STUB 37
TRAP_STUB 38
TRAP_STUB 39
TRAP_STUB 40
TRAP_STUB 41
TRAP_STUB 42
TRAP_STUB 43
TRAP_STUB 44
TRAP_STUB 45
TRAP_STUB 46
TRAP_STUB 47

/* ---- vectors 48..255: shared catch-all (unexpected IRQ/exception) ----
 * Passed as vector 255; trap_handler routes it through the conservative
 * external-IRQ EOI path (early reference style). */
.global stub_spurious
.hidden stub_spurious
stub_spurious:
    pushq $-1                    /* orig_rax dummy: not a syscall frame */
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rbp
    andq $-16, %rsp
    testb $3, PT_CS(%rbp)
    jz 8f
    swapgs
    jmp 9f
8:  cmpq $user_iret_label, PT_RIP(%rbp)
    jne 9f
    swapgs
    movq PT_RIP+0x28(%rbp), %rax
    movq %rax, PT_RIP(%rbp)
    movq PT_CS+0x28(%rbp), %rax
    movq %rax, PT_CS(%rbp)
    movq PT_RFLAGS+0x28(%rbp), %rax
    movq %rax, PT_RFLAGS(%rbp)
    movq PT_RSP+0x28(%rbp), %rax
    movq %rax, PT_RSP(%rbp)
    movq PT_SS+0x28(%rbp), %rax
    movq %rax, PT_SS(%rbp)
9:  movl %gs:PC_CPU_NUMBER, %esi
    movq %rbp, %rdi
    movq $255, %rdx
    call trap_handler
    movq %rbp, %rsp
    jmp trap_exit

/* ---- vectors 224..230: LAPIC timer + IPIs + APIC error (ipi.rs) ---- */
TRAP_STUB 224
TRAP_STUB 225
TRAP_STUB 226
TRAP_STUB 227
TRAP_STUB 228
TRAP_STUB 229
TRAP_STUB 230

/* ---- vector 129 (0x81): virtio-blk MSI-X completion (DIO-CONC) ---- */
TRAP_STUB 129

/* ============================================================================
 * NMI entry (vector 2) — stub_nmi, a port of the reference's asm_exc_nmi
 * (arch/x86/entry/entry_64.S).  Interrupt gate on IST2: the per-CPU NMI
 * stack (NMI_STACKS in the arch floor, TSS IST2).  Only the parts that
 * exist here are ported: no CR3 switch, no IBRS, no unwind hints.
 *
 * Why the reference runs the handler on an IST stack and keeps nesting
 * state in the stack itself — copied verbatim, because both properties
 * are load-bearing:
 *
 *  - An NMI can interrupt ANY code/stack state, including the syscall
 *    entry window where ring 0 still runs on the user's RSP; a frame
 *    pushed there is not survivable.  The IST stack is always valid.
 *
 *  - GS is not decided from CS.  paranoid_entry (below) reads the real
 *    GS base and installs this CPU's kernel base; the exit restores
 *    what it found.  An NMI landing between the CPU's ring switch and
 *    the interrupted stub's own swapgs (kernel CS, user GS base) used
 *    to fault on its first %gs-relative access, and the #PF stub then
 *    re-entered the same window: an unbounded recursion that wrote
 *    through 385 MiB of memory before it died.
 *
 *  - Nesting.  A nested NMI re-enters at the TOP of the IST stack and
 *    would overwrite the outer NMI's frames.  The reference keeps an
 *    "NMI executing" marker plus two copies of the interrupt frame in
 *    the stack and makes a nested NMI redirect the outer NMI's return
 *    to repeat_nmi instead of running the handler twice.
 * ============================================================================
 */
.global stub_nmi
.hidden stub_nmi
stub_nmi:
    cld
    /* Use %rdx as our temp variable throughout */
    pushq %rdx

    /*
     * If %cs was not the kernel segment, then the NMI triggered in user
     * space, which means it is definitely not nested.  (16(%rsp) is the
     * interrupted CS: the frame sits eight bytes above the saved rdx.)
     */
    testb $3, 16(%rsp)
    jz .Lnmi_from_kernel

    /*
     * NMI from user mode.  We need to run on the thread stack, but we
     * can't go through the normal entry paths: NMIs are masked, and
     * we don't want to enable interrupts, because then we'll end
     * up in an awkward situation in which IRQs are on but NMIs
     * are off.
     *
     * We also must not push anything to the stack before switching
     * stacks lest we corrupt the "NMI executing" variable.
     */
    swapgs
    movq %rsp, %rdx
    movq %gs:PC_TSS_RSP0, %rsp    /* top of the current task's kernel stack */
    pushq 5*8(%rdx)	/* pt_regs->ss */
    pushq 4*8(%rdx)	/* pt_regs->rsp */
    pushq 3*8(%rdx)	/* pt_regs->flags */
    pushq 2*8(%rdx)	/* pt_regs->cs */
    pushq 1*8(%rdx)	/* pt_regs->rip */
    pushq $-1		/* pt_regs->orig_ax */
    /* ALL 15 GPRs, PUSH_AND_CLEAR_REGS order — the frame must be a full
     * pt_regs: the 12-03 build missed rdi/rsi here, the frame came out
     * 16 bytes short with every field above rdx shifted, and every
     * user-origin NMI killed its task at the exit selector check. */
    pushq %rdi		/* pt_regs->di */
    pushq %rsi		/* pt_regs->si */
    pushq (%rdx)	/* pt_regs->dx (stashed on entry) */
    pushq %rcx		/* pt_regs->cx */
    pushq %rax		/* pt_regs->ax */
    pushq %r8		/* pt_regs->r8 */
    pushq %r9		/* pt_regs->r9 */
    pushq %r10		/* pt_regs->r10 */
    pushq %r11		/* pt_regs->r11 */
    pushq %rbx		/* pt_regs->bx */
    pushq %rbp		/* pt_regs->bp */
    pushq %r12		/* pt_regs->r12 */
    pushq %r13		/* pt_regs->r13 */
    pushq %r14		/* pt_regs->r14 */
    pushq %r15		/* pt_regs->r15 */
    movq %rsp, %rbp
    andq $-16, %rsp
    movl %gs:PC_CPU_NUMBER, %esi /* arg1: cpu id */
    movq %rbp, %rdi              /* arg0: regs */
    call x86_nmi_entry           /* debug/hardlockup.rs — NO locks */
    /*
     * Return back to user mode.  We must *not* do the normal exit
     * work, because we don't want to enable interrupts.  .Lrestore_all's
     * user half is the tail every user return takes (pops, swapgs, the
     * iretq at user_iret_label): a fault on that iretq is repaired by
     * the exception stubs' bad-iret path like any other user return.
     * (RBP still holds the frame; .Lrestore_all reloads RSP from it.)
     */
    jmp .Lrestore_all

.Lnmi_from_kernel:
    /*
     * Stack frame, from the top of this CPU's NMI stack downward:
     * +---------------------------------------------------------+
     * | original SS                                             |
     * | original Return RSP                                     |
     * | original RFLAGS                                         |
     * | original CS                                             |
     * | original RIP                                            |
     * +---------------------------------------------------------+
     * | temp storage for rdx                                    |
     * +---------------------------------------------------------+
     * | "NMI executing" variable                                |
     * +---------------------------------------------------------+
     * | iret SS          |  Copied from "outermost" frame        |
     * | iret Return RSP  |  on each loop iteration; overwritten  |
     * | iret RFLAGS      |  by a nested NMI to force another     |
     * | iret CS          |  iteration if needed.                 |
     * | iret RIP         |                                       |
     * +---------------------------------------------------------+
     * | outermost SS          |  initialized in first_nmi;       |
     * | outermost Return RSP  |  will not be changed before      |
     * | outermost RFLAGS      |  NMI processing is done.         |
     * | outermost CS          |  Copied to "iret" frame on each  |
     * | outermost RIP         |  iteration.                      |
     * +---------------------------------------------------------+
     * | pt_regs                                                 |
     * +---------------------------------------------------------+
     *
     * The "original" frame is used by hardware.  Before re-enabling
     * NMIs, we need to be done with it, and we need to leave enough
     * space for the asm code here.
     *
     * We return by executing IRET while RSP points to the "iret" frame.
     * That will either return for real or it will loop back into NMI
     * processing.
     *
     * The "outermost" frame is copied to the "iret" frame on each
     * iteration of the loop, so each iteration starts with the "iret"
     * frame pointing to the final return target.
     */

    /*
     * Determine whether we're a nested NMI.
     *
     * If we interrupted kernel code between repeat_nmi and
     * end_repeat_nmi, then we are a nested NMI.  We must not
     * modify the "iret" frame because it's being written by
     * the outer NMI.  That's okay; the outer NMI handler is
     * about to about to call x86_nmi_entry() anyway, so we can just
     * resume the outer NMI.
     */
    movq $.Lrepeat_nmi, %rdx
    cmpq 8(%rsp), %rdx
    ja 1f
    movq $.Lend_repeat_nmi, %rdx
    cmpq 8(%rsp), %rdx
    ja .Lnested_nmi_out
1:
    /*
     * Now check "NMI executing".  If it's set, then we're nested.
     * This will not detect if we interrupted an outer NMI just
     * before IRET.
     */
    cmpl $1, -8(%rsp)
    je .Lnested_nmi

    /*
     * Now test if the previous stack was an NMI stack.  This covers
     * the case where we interrupt an outer NMI after it clears
     * "NMI executing" but before IRET.  We need to be careful, though:
     * there is one case in which RSP could point to the NMI stack
     * despite there being no NMI active: naughty userspace controls
     * RSP at the very beginning of the SYSCALL targets.  We can
     * pull a fast one on naughty userspace, though: we program
     * SYSCALL to mask DF, so userspace cannot cause DF to be set
     * if it controls the kernel's RSP.  We set DF before we clear
     * "NMI executing".
     */
    lea 6*8(%rsp), %rdx
    /* Compare the NMI stack (rdx) with the stack we came from (4*8(%rsp)) */
    cmpq %rdx, 4*8(%rsp)
    /* If the stack pointer is above the NMI stack, this is a normal NMI */
    ja .Lfirst_nmi

    subq $NMI_IST_SIZE, %rdx
    cmpq %rdx, 4*8(%rsp)
    /* If it is below the NMI stack, it is a normal NMI */
    jb .Lfirst_nmi

    /* Ah, it is within the NMI stack. */

    testb $(X86_EFLAGS_DF >> 8), (3*8 + 1)(%rsp)
    jz .Lfirst_nmi	/* RSP was user controlled. */

    /* This is a nested NMI. */

.Lnested_nmi:
    /*
     * Modify the "iret" frame to point to repeat_nmi, forcing another
     * iteration of NMI handling.
     */
    subq $8, %rsp
    leaq -10*8(%rsp), %rdx
    pushq $__KERNEL_DS
    pushq %rdx
    pushfq
    pushq $__KERNEL_CS
    pushq $.Lrepeat_nmi

    /* Put stack back */
    addq $(6*8), %rsp

.Lnested_nmi_out:
    popq %rdx

    /* We are returning to kernel mode, so this cannot result in a fault. */
    iretq

.Lfirst_nmi:
    /* Restore rdx. */
    movq (%rsp), %rdx

    /* Make room for "NMI executing". */
    pushq $0

    /* Leave room for the "iret" frame */
    subq $(5*8), %rsp

    /* Copy the "original" frame to the "outermost" frame */
    .rept 5
    pushq 11*8(%rsp)
    .endr

    /* Everything up to here is safe from nested NMIs */

.Lrepeat_nmi:
    /*
     * If there was a nested NMI, the first NMI's iret will return
     * here. But NMIs are still enabled and we can take another
     * nested NMI. The nested NMI checks the interrupted RIP to see
     * if it is between repeat_nmi and end_repeat_nmi, and if so
     * it will just return, as we are about to repeat an NMI anyway.
     * This makes it safe to copy to the stack frame that a nested
     * NMI will update.
     *
     * RSP is pointing to "outermost RIP".  gsbase is unknown, but, if
     * we're repeating an NMI, gsbase has the same value that it had on
     * the first iteration.  paranoid_entry will load the kernel
     * gsbase if needed before we call x86_nmi_entry().  "NMI executing"
     * is zero.
     */
    movq $1, 10*8(%rsp)		/* Set "NMI executing". */

    /*
     * Copy the "outermost" frame to the "iret" frame.  NMIs that nest
     * here must not modify the "iret" frame while we're writing to
     * it or it will end up containing garbage.
     */
    addq $(10*8), %rsp
    .rept 5
    pushq -6*8(%rsp)
    .endr
    subq $(5*8), %rsp
.Lend_repeat_nmi:
    /*
     * Everything below this point can be preempted by a nested NMI.
     * If this happens, then the inner NMI will change the "iret"
     * frame to point back to repeat_nmi.
     */
    pushq $-1				/* ORIG_RAX: no syscall to restart */
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rbp
    andq $-16, %rsp
    /*
     * Use paranoid_entry to handle SWAPGS, but no need to use paranoid_exit
     * as we should not be calling schedule in NMI context.
     * Even with normal interrupts enabled. An NMI should not be
     * setting NEED_RESCHED or anything that normal interrupts and
     * exceptions might do.
     */
    call paranoid_entry
    movl %gs:PC_CPU_NUMBER, %esi /* arg1: cpu id */
    movq %rbp, %rdi              /* arg0: regs */
    call x86_nmi_entry           /* debug/hardlockup.rs — NO locks */
    /*
     * paranoid_entry stored the GSBASE-related information in R/EBX;
     * x86_nmi_entry is a C entry, so RBX is callee-saved.  If FSGSBASE
     * is enabled, restore the saved GSBASE value unconditionally,
     * otherwise take the conditional SWAPGS path.
     */
    call paranoid_exit
    movq %rbp, %rsp
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbp
    popq %rbx
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rax
    popq %rcx
    popq %rdx
    popq %rsi
    popq %rdi
    /*
     * Skip orig_ax and the "outermost" frame to point RSP at the "iret"
     * frame.
     */
    addq $6*8, %rsp
    /*
     * Clear "NMI executing".  Set DF first so that we can easily
     * distinguish the remaining code between here and IRET from
     * the SYSCALL entry and exit paths.
     *
     * We arguably should just inspect RIP instead, but I (Andy) wrote
     * this code when I had the misapprehension that Xen PV supported
     * NMIs, and Xen PV would break that approach.
     */
    std
    movq $0, 5*8(%rsp)		/* clear "NMI executing" */
    /*
     * iretq reads the "iret" frame and exits the NMI stack in a
     * single instruction.  We are returning to kernel mode, so this
     * cannot result in a fault.  Similarly, we don't need to worry
     * about espfix64 on the way back to kernel mode.
     */
    iretq

/* ============================================================================
 * paranoid_entry / paranoid_exit — the GS part of the reference's pair
 * (arch/x86/entry/entry_64.S), as called subroutines.  Used by the
 * entries that can interrupt ANY code/stack state (NMI, #DB, #MC), where
 * CS does not tell whether the kernel or the user GS base is active: the
 * window between the CPU's ring switch and the interrupted stub's own
 * swapgs, and the tail of a user return after its swapgs.
 *
 * On entry the caller has saved the GPRs (RBX, RAX, RCX, RDX are scratch
 * here) and aligned RSP.  On return this CPU's kernel GS base is
 * installed, and RBX carries what paranoid_exit needs, depending on the
 * availability of the FSGSBASE instructions:
 *
 * CR4.FSGSBASE  RBX
 *     clear     0 -> SWAPGS on exit
 *               1 -> no SWAPGS on exit
 *     set       GS base found at entry, restored with WRGSBASE on exit
 *
 * Handling GSBASE depends on the availability of FSGSBASE.
 *
 * Without FSGSBASE the kernel enforces that negative GSBASE
 * values indicate kernel GSBASE. With FSGSBASE no assumptions
 * can be made about the GSBASE value when entering from user
 * space.
 *
 * The reference selects the two forms with a static ALTERNATIVE keyed
 * on X86_FEATURE_FSGSBASE; the feature is armed by setting
 * CR4.FSGSBASE, so reading that CR4 bit is the same selection.
 * ============================================================================
 */
.hidden paranoid_entry
paranoid_entry:
    movq %cr4, %rax
    testl $(1 << CR4_FSGSBASE), %eax
    jz .Lparanoid_entry_checkgs

    /*
     * Read the current GSBASE and store it in %rbx unconditionally,
     * retrieve and set the current CPUs kernel GSBASE. The stored value
     * has to be restored in paranoid_exit unconditionally.
     *
     * The unconditional write to GS base below ensures that no subsequent
     * loads based on a mispredicted GS base can happen, therefore no LFENCE
     * is needed here.
     */
    rdgsbase %rbx
    /* GET_PERCPU_BASE: the CPU number from the per-CPU GDT entry's
     * limit, then this CPU's kernel GS base from the offset table. */
    movq $__CPUNODE_SEG, %rax
    lsl %rax, %rax
    andl $VDSO_CPUNODE_MASK, %eax
    leaq x86_per_cpu_offset(%rip), %rdx
    movq (%rdx,%rax,8), %rax
    wrgsbase %rax
    jmp .Lparanoid_gsbase_done

.Lparanoid_entry_checkgs:
    /* EBX = 1 -> kernel GSBASE active, no restore required */
    movl $1, %ebx

    /*
     * The kernel-enforced convention is a negative GSBASE indicates
     * a kernel value. No SWAPGS needed on entry and exit.
     */
    movl $MSR_GS_BASE, %ecx
    rdmsr
    testl %edx, %edx
    js .Lparanoid_kernel_gsbase

    /* EBX = 0 -> SWAPGS required on exit */
    xorl %ebx, %ebx
    swapgs
.Lparanoid_kernel_gsbase:
    /*
     * FENCE_SWAPGS_KERNEL_ENTRY: prevent the swapgs from getting
     * speculatively skipped when coming from user space.  The
     * reference patches the LFENCE in only on the CPUs that need it
     * (X86_FEATURE_FENCE_SWAPGS_KERNEL); this is a cold path, so the
     * fence is unconditional here.
     */
    lfence
.Lparanoid_gsbase_done:
    ret

/*
 * "Paranoid" exit path.  This is invoked only on return from NMI, #DB
 * and #MC that came from kernel space.
 *
 * We may be returning to very strange contexts (e.g. very early
 * in syscall entry), so checking for preemption here would
 * be complicated.  Fortunately, there's no good reason to try
 * to handle preemption here.
 *
 * R/EBX contains the GSBASE related information left by paranoid_entry
 * (see above).
 */
.hidden paranoid_exit
paranoid_exit:
    /* Handle the two GSBASE cases */
    movq %cr4, %rax
    testl $(1 << CR4_FSGSBASE), %eax
    jz .Lparanoid_exit_checkgs

    /* With FSGSBASE enabled, unconditionally restore GSBASE */
    wrgsbase %rbx
    ret

.Lparanoid_exit_checkgs:
    /* On non-FSGSBASE systems, conditionally do SWAPGS */
    testl %ebx, %ebx
    jnz 1f

    /* We are returning to a context with user GSBASE */
    swapgs
1:  ret

/* ============================================================================
 * #DB (vector 3, IST3) and #MC (vector 18, IST4) — a port of the
 * reference's idtentry_mce_db (arch/x86/entry/entry_64.S): both vectors
 * get IST stacks ("they can hit any random state" — the interrupted
 * kernel stack may be anywhere, including deep inside an entry stub),
 * and the GS handling is the paranoid pair:
 *
 * If the entry comes from user space the IST still applies (an IST gate
 * switches RSP regardless of CPL), so the stub switches DOWN from the
 * IST stack to the current task's kernel stack — the reference's
 * noist_-prefix path (.Lfrom_usermode_switch_stack_) — rebuilds the
 * full frame there and runs the normal entry path including the return
 * to user space work and preemption checks on exit.
 *
 * If it hits in kernel mode it stays on the IST stack and goes through
 * the paranoid entry as the exception can hit any random state. No
 * preemption check on exit to keep the paranoid path simple.
 * ============================================================================
 */
.macro PARANOID_STUB vec
.global stub_\vec
.hidden stub_\vec
stub_\vec:
    cld
    /* Stash dx first — it is the scratch register below, and the
     * hardware frame sits one slot down: rip@8, cs@16, rflags@24,
     * rsp@32, ss@40. */
    pushq %rdx
    testb $3, 16(%rsp)
    jz .Lparanoid_kernel_\vec

    /* User origin: the IST applied, but the reference runs user hits
     * as noist on the regular task stack.  Copy the five hardware
     * words off the IST frame and rebuild the whole pt_regs at the
     * task stack top (swapgs first — a ring3->ring0 switch has no
     * user-GS window). */
    swapgs
    movq %rsp, %rdx
    movq %gs:PC_TSS_RSP0, %rsp
    pushq 40(%rdx)	/* pt_regs->ss */
    pushq 32(%rdx)	/* pt_regs->rsp */
    pushq 24(%rdx)	/* pt_regs->flags */
    pushq 16(%rdx)	/* pt_regs->cs */
    pushq 8(%rdx)	/* pt_regs->rip */
    pushq $-1		/* pt_regs->orig_ax */
    pushq %rdi
    pushq %rsi
    pushq (%rdx)	/* pt_regs->dx (stashed on entry) */
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rbp
    andq $-16, %rsp
    movl %gs:PC_CPU_NUMBER, %esi /* arg1: cpu id */
    movq $\vec, %rdx             /* arg2: vector */
    movq %rbp, %rdi              /* arg0: regs */
    call trap_handler
    movq %rbp, %rsp
    jmp trap_exit

    /* Kernel origin: the frame is already on the IST stack; GPRs are
     * still live.  (%rsp) is the dx stash from the entry — pushed in
     * the dx slot.  paranoid_entry returns GS information for
     * paranoid_exit in EBX. */
.Lparanoid_kernel_\vec:
    pushq $-1
    pushq %rdi
    pushq %rsi
    pushq (%rsp)	/* pt_regs->dx (stashed on entry) */
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rbp
    andq $-16, %rsp
    call paranoid_entry
    movl %gs:PC_CPU_NUMBER, %esi /* arg1: cpu id */
    movq $\vec, %rdx             /* arg2: vector */
    movq %rbp, %rdi              /* arg0: regs */
    call trap_handler
    call paranoid_exit
    movq %rbp, %rsp
    /* restore_regs_and_return_to_kernel */
    jmp .Lrestore_kernel_tail
.endm

PARANOID_STUB 3
PARANOID_STUB 18

/* ============================================================================
 * Double fault (#DF, vector 8) — IST1
 *
 * Build the faulting context's pt_regs on IST1, the reference's idtentry
 * shape (PUSH_AND_CLEAR_REGS over the CPU-pushed frame).  #DF pushes an
 * error code, which lands in the pt_regs->orig_ax slot by itself — only
 * the vectors WITHOUT an error code pad that slot with -1.  The GPRs are
 * still live on entry — nothing may run before they are pushed, or the
 * dump prints its own registers instead of the fault's.
 * x86_double_fault_dump must not take locks or allocate (it uses the
 * same raw serial path as the dfx taskdump helpers).
 * ============================================================================
 */
.global stub_8
.hidden stub_8
stub_8:
    cld                          /* R70: same DF discipline as TRAP_STUB */
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rdi              /* arg0: regs */
    call x86_double_fault_dump
1:  cli
    hlt
    jmp 1b

/* ============================================================================
 * SYSCALL entry (LSTAR target)
 *
 * On entry: RCX = user rip, R11 = user rflags, RSP = user rsp,
 * CS/SS loaded from STAR (0x08 / 0x10), RFLAGS &= ~FMASK (IF cleared).
 *
 * The CPU pushed NOTHING, switched NO stack and did NOT swap GS — the
 * stub does all three itself: SWAPGS first (GS: user NULL -> percpu),
 * then builds the whole frame on this CPU's kernel stack top, which it
 * reads through %gs (PerCpu.tss_rsp0 — the same value trap.rs keeps in
 * TSS.rsp0 for interrupt entries).  rcx/r11 are ABI-clobbered by the
 * syscall itself (hardware), so their pt_regs slots carry the user
 * rip/rflags — same as the reference.
 *
 * The user RSP is stashed in a per-CPU scratch slot because the stack
 * switch happens before it can be pushed and no register is free to
 * hold it.
 * ============================================================================
 */
.global syscall_entry
.hidden syscall_entry
syscall_entry:
    /* R70: SYSCALL already masks DF via IA32_FMASK (TF|IF|DF, trap.rs),
     * but defense-in-depth costs one byte — never run kernel code with a
     * user-controlled direction flag. */
    cld
    swapgs
    movq %rsp, %gs:PC_SYSCALL_SCRATCH  /* stash user rsp                */
    movq %gs:PC_TSS_RSP0, %rsp         /* kernel stack top (this CPU)  */
    pushq $__USER_DS                   /* 0xa0 ss                       */
    pushq %gs:PC_SYSCALL_SCRATCH       /* 0x98 rsp (user)               */
    pushq %r11                         /* 0x90 rflags (user)            */
    pushq $__USER_CS                   /* 0x88 cs                       */
    pushq %rcx                         /* 0x80 rip (user)               */
    pushq %rax                         /* 0x78 orig_rax = syscall nr    */
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rax
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %rbx
    pushq %rbp
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    /* frame at rsp0 - 168 == Task::pt_regs(), same as IRQ entries */
    movq %rsp, %rbp
    andq $-16, %rsp
    movl %gs:PC_CPU_NUMBER, %esi
    movq %rbp, %rdi
    movq $SYSCALL_VECTOR, %rdx
    call trap_handler
    movq %rbp, %rsp
    jmp trap_exit_syscall

/* ============================================================================
 * trap_exit_syscall — trap_exit for SYSCALL frames (gap-net / syscall
 * floor): same signal/resched check loop, then an OPPORTUNISTIC SYSRET
 * tail.  The entry stub parked the hardware rcx/r11 (user rip/rflags)
 * in PT_RCX/PT_R11; on the untouched fast path they still mirror
 * PT_RIP/PT_EFLAGS and SYSRET can return with them — cheaper than the
 * full iretq state machine (the reference syscall_return_via_sysret
 * discipline).  ANY frame rewrite (signal delivery, ptrace, sigreturn,
 * execve) breaks the mirror and falls into the common iret tail.
 *
 * The mirror checks double as the canonical-rip guard for the SYSRET
 * #GP class: a non-canonical PT_RIP cannot pass the (sar/inc/ja) range
 * test below, and a rewritten PT_RIP without a matching PT_RCX fails
 * the mirror compare.
 * ============================================================================
 */
.global trap_exit_syscall
.hidden trap_exit_syscall
trap_exit_syscall:
    movq %rsp, %rbp
    andq $-16, %rsp
    /* A syscall frame is always user-origin (cs & 3 == 3 by construction);
     * the kernel-tail branch exists only for frame-tearing paranoia —
     * borrow trap_exit's kernel-tail path (same file scope). */
    testb $3, PT_CS(%rbp)
    jz .Lrestore_kernel
    movq %rbp, %rdi
    call check_and_deliver_signals
.Lcheck_resched_sc:
    call asm_need_resched
    testq %rax, %rax
    jz .Lrestore_all_sc
    call x86_preemptible
    testq %rax, %rax
    jz .Lrestore_all_sc
    call asm_schedule
    /* After the switch back, RSP/RBP are restored from thread.sp /
     * thread.callee.rbp saved at switch-out — both still point at this
     * frame (same contract as trap_exit's loop). */
    jmp .Lcheck_resched_sc

.Lrestore_all_sc:
    movq %rbp, %rsp
    testb $3, PT_CS(%rsp)
    jz .Lrestore_kernel_tail
    cmpq $__USER_CS, PT_CS(%rsp)
    jne .Lbad_frame
    cmpq $__USER_DS, PT_SS(%rsp)
    jne .Lbad_frame
    /* Opportunistic SYSRET eligibility:
     * 1) PT_RCX still mirrors PT_RIP (entry parked user rip in rcx; any
     *    kernel rewrite of the frame's rip breaks it),
     * 2) PT_R11 still mirrors PT_EFLAGS,
     * 3) PT_RIP is canonical (sar/inc/ja: 0 -> 1 or -1 -> 0, anything
     *    else is non-canonical). */
    movq PT_RIP(%rbp), %rax
    cmpq %rax, PT_RCX(%rbp)
    jne 2f
    movq PT_RFLAGS(%rbp), %rax
    cmpq %rax, PT_R11(%rbp)
    jne 2f
    /* Reference parity (entry_64.S syscall_return_via_sysret): fall
     * back to the iret tail when the user rflags carries TF or RF.
     * SYSRET cannot restore RF properly, and returning with TF set
     * single-steps the first user instruction immediately after the
     * sysret — the shape the reference avoids so a #DB can never land
     * in the sysret window (e.g. single-stepping code that points RCX
     * at itself loops). */
    testq $(0x100 | 0x10000), PT_RFLAGS(%rbp) /* TF | RF */
    jnz 2f
    movq PT_RIP(%rbp), %rax
    sarq $47, %rax
    incq %rax
    cmpq $1, %rax
    ja 2f
    /* SYSRET path.  IF is cleared here and SYSRET re-enables it from
     * the restored r11 (user rflags) — the same contract iretq gives.
     * Pops keep the KERNEL GS active (the SMP pairing rule); rsp only
     * becomes the user stack at the final pop, the reference
     * popq-rsp/swapgs/sysretq shape. */
    cli
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbp
    popq %rbx
    popq %r11                 /* = user rflags (mirror check passed) */
    popq %r10
    popq %r9
    popq %r8
    popq %rax
    popq %rcx                 /* = user rip (mirror check passed) */
    popq %rdx
    popq %rsi
    popq %rdi
    addq $8, %rsp             /* skip orig_rax */
    addq $8, %rsp             /* skip PT_RIP — returns via RCX */
    addq $8, %rsp             /* skip PT_CS — SYSRET loads 0x33 */
    popq %r11                 /* user rflags (frame slot, same value) */
    popq %rsp                 /* user rsp; ss slot abandoned */
    swapgs
    sysretq
2:  /* Mirror broken or rip non-canonical — the full iret tail. */
    jmp .Lrestore_all

/* ============================================================================
 * trap_exit — common return path (rsp -> pt_regs)
 *
 * Mirror of the riscv64 ret_from_exception: user-origin returns check
 * pending signals (may rewrite the frame) and need_resched in a loop;
 * kernel-origin returns go straight to the register restore.  IF is
 * never touched here — iretq restores it from the saved rflags.
 *
 * Kernel-exit preemption is deliberately absent (the riscv64 twin keeps
 * it effectively disabled too): the idle loop calls schedule() itself,
 * and preempting mid-kernel-frame is CONFIG_PREEMPT territory.
 * ============================================================================
 */
.global trap_exit
.hidden trap_exit
trap_exit:
    movq %rsp, %rbp              /* frame pointer; RBP is callee-saved */
    andq $-16, %rsp              /* across the C calls below          */
    testb $3, PT_CS(%rbp)
    jz .Lrestore_kernel

.Lreturn_user:
    movq %rbp, %rdi
    call check_and_deliver_signals
.Lcheck_resched:
    call asm_need_resched
    testq %rax, %rax
    jz .Lrestore_all
    call x86_preemptible
    testq %rax, %rax
    jz .Lrestore_all
    call asm_schedule
    /* After the switch back, RSP/RBP are restored from thread.sp /
     * thread.callee.rbp saved at switch-out — both still point at this
     * frame, so just re-run the signal/resched checks. */
    jmp .Lcheck_resched

.Lrestore_kernel:
    /* no signal delivery on kernel-origin returns */

.Lrestore_all:
    movq %rbp, %rsp
    testb $3, PT_CS(%rsp)       /* pairing rule: swap GS only on the  */
    jz .Lrestore_kernel_tail    /* user-return path (mirror of the    */
    /* R67 (scribbled-frame guard, user tail): the selectors are kernel
     * policy, never data. A parked frame torn by a wild writer can carry
     * half-kernel half-user control words (the observed cs=0x33-with-
     * garbage-ss shapes); iretq would #GP inside the exit path at best
     * and execute through a mixed frame at worst. Strict selectors or
     * the task dies (reference fixup_bad_iret discipline). */
    cmpq $__USER_CS, PT_CS(%rsp)
    jne .Lbad_frame
    cmpq $__USER_DS, PT_SS(%rsp)
    jne .Lbad_frame
    /* SMP GS-pairing fix (x86-smprace), second phase (x86-scribble):
     * the original order ran `cli; swapgs` BEFORE the sixteen register
     * pops, so any exception landing in that ~20-instruction window
     * (an iretq-frame #GP, a faulting pop, an NMI — IF does not mask
     * those) entered as kernel-origin, correctly performed no swapgs,
     * and ran the WHOLE handler on the USER GS base: every %gs-relative
     * access then read/wrote through a wild base (garbage cpu ids,
     * PER_CPU/CURRENT_PT_REGS miswrites, foreign rsp0 → frames pushed
     * onto other tasks' stacks — the byte-level scribble family).
     * Popping FIRST keeps the kernel GS active through the pops, and
     * swapgs becomes the immediately-preceding instruction of iretq.
     * The residual bad window is the iretq itself (frame still bad):
     * an exception there enters as kernel-origin with the user GS base,
     * and the bad-iret repair at the head of the stub (the
     * user_iret_label check, the reference error_entry discipline) is
     * what swaps the base back for it. */
    cli
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbp
    popq %rbx
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rax
    popq %rcx
    popq %rdx
    popq %rsi
    popq %rdi
    addq $8, %rsp                /* skip orig_rax/error-code slot */
    swapgs
    /* user_iret_label: the iretq exception stubs compare PT_RIP against
     * (bad-iret repair, see TRAP_STUB).  Keep it directly ON the iretq. */
.global user_iret_label
.hidden user_iret_label
user_iret_label:
    iretq                        /* pops rip,cs,rflags,rsp,ss */

.Lrestore_kernel_tail:
    /* no signal delivery on kernel-origin returns */
    /* R67 (scribbled-frame guard, kernel tail): a kernel-origin frame's
     * rip is ALWAYS inside the kernel text [__stext, __etext) — the
     * kernel has no modules, and .rodata/.data are non-executable, so
     * no legit kernel rip exists outside text. The residual x86
     * wild-jump family (scribble3/4 hunts: rip=0x4c with cs=8 and
     * rflags=0xc13, rip=user-code with cs=8, torn rip=0x30ff03f8_80434c81,
     * rip=stack-address) is exactly this check's complement: a parked
     * frame whose control tail was overwritten by a wild writer, then
     * loaded by this iretq — the kernel executed user page-0 bytes and
     * cascaded. Refuse the frame: report forensics and kill the task
     * (the frame's owner is doomed; the SYSTEM survives — the reference
     * fixup_bad_iret discipline for the bad-frame class).
     * Bounds derive from the LINKER SYMBOLS (the R57 lesson: hand-set
     * constants drift) — the old hardcoded [0xffffffff80000000,
     * 0xffffffff81000000) 16MB window already only cleared the image by
     * the image's own growth (bzImage kernel ~16.6MB, text ending at
     * 0xffffffff80805000) and would misfire the moment .text outgrew
     * the window. kernel_text_window() reads the same symbols. */
    movq PT_RIP(%rbp), %rax
    leaq __stext(%rip), %rdx
    cmpq %rdx, %rax
    jb .Lbad_frame
    leaq __etext(%rip), %rdx
    cmpq %rdx, %rax
    jae .Lbad_frame
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbp
    popq %rbx
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rax
    popq %rcx
    popq %rdx
    popq %rsi
    popq %rdi
    addq $8, %rsp                /* skip orig_rax/error-code slot */
    iretq                        /* pops rip,cs,rflags,rsp,ss */

.Lbad_frame:
    /* Frame failed the exit validation. RBP still holds the frame; hand
     * it to the Rust validator which dumps forensics and do_exit()s the
     * task (never returns). RSP is 16-aligned from .Lrestore_all's
     * movq %rbp,%rsp path... it is whatever the frame gave us; align for
     * the call. */
    movq %rbp, %rdi
    andq $-16, %rsp
    call x86_bad_frame_exit
1:  cli
    hlt
    jmp 1b

/* ============================================================================
 * ret_from_fork / ret_from_fork_kernel now live in trap.rs as Rust naked
 * fns (leg-31): their addresses are taken from Rust code, and any LTO
 * setting instantiated this include_str!'d global_asm! unit more than
 * once, double-defining the address-taken symbols and failing the
 * release-profile link. Contracts unchanged — see the naked fns' block
 * comment for the fork/kthread entry protocol (frame layout, callee
 * registers, the schedule_tail-then-trap_exit sequence).
 * ============================================================================
 */
