# Debug capture scripts

## stop_state.gdb — panic freeze snapshots

The panic path's Stop IPI saves each stopped cpu's interrupted frame
into `STOP_CPU_STATE[cpu]` (kernel/src/arch/unsafe.rs) before parking
it, so a panic-frozen machine keeps every cpu's pre-freeze registers.

Usage — boot the machine with a gdbstub, let it freeze, then attach:

    qemu-system-x86_64 ... -gdb tcp:127.0.0.1:1268   # or the boot driver's stub
    gdb-multiarch -batch -q \
        -ex 'file target/x86_64-unknown-none/release/rux' \
        -ex 'target remote 127.0.0.1:1268' \
        -x scripts/debug/stop_state.gdb

The dump names each stopped cpu's rip (symbolized against the loaded
kernel ELF) plus rsp/rbp/rflags/gpr/cr3.  The park loop never returns,
so the freeze state is attachable at any later time.

## oh-freeze-capture.sh — one-shot freeze capture driver

Boots the OH image with a gdbstub, waits for the known freeze triggers
(a PICK-STRAND panic, a DEADLOCK watchdog report), attaches, and dumps
the stop states plus the live cpu contexts into run/oh-freeze-*.log.
