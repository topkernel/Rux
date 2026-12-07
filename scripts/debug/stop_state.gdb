# Panic-freeze register snapshots — read STOP_CPU_STATE on the frozen machine.
#
# The panic-path Stop IPI snapshots each stopped cpu's interrupted frame
# into STOP_CPU_STATE[cpu] (arch/unsafe.rs) BEFORE parking it, so the
# frozen machine keeps every cpu's pre-freeze context.  Attach the stub
# any time after the freeze (the park loop never returns) and source:
#
#   gdb-multiarch -batch -q -ex 'target remote 127.0.0.1:PORT' \
#       -x scripts/debug/stop_state.gdb
#
# (add `file target/x86_64-unknown-none/release/rux` first if symbols
#  are needed for the rip lines; the raw addresses decode with
#  `scripts/ksym.py`-style nm lookups too)
set pagination off
set confirm off
printf "=== STOP_CPU_STATE — per-cpu panic freeze snapshots ===\n"
set $base = (unsigned long *)&STOP_CPU_STATE
# Slot stride = sizeof(StopCpuState) = 176 bytes (saved rip rsp rbp
# rflags cs ss gpr[14] cr3, one u64 each).
set $stride = 176
set $i = 0
while $i < 8
  set $slot = $base + $i * $stride / 8
  set $saved = *(unsigned long *)$slot
  if $saved != 0
    printf "cpu%d saved=%d rip=%p rsp=%p rbp=%p rflags=%p cs=%d cr3=%p\n", \
        $i, $saved, \
        *(unsigned long *)($slot + 1), \
        *(unsigned long *)($slot + 2), \
        *(unsigned long *)($slot + 3), \
        *(unsigned long *)($slot + 4), \
        *(unsigned long *)($slot + 5) & 0xffff, \
        *(unsigned long *)($slot + 6), \
        *(unsigned long *)($slot + 22)
    printf "  gpr: rax=%p rbx=%p rcx=%p rdx=%p rsi=%p rdi=%p\n", \
        *(unsigned long *)($slot + 7), \
        *(unsigned long *)($slot + 8), \
        *(unsigned long *)($slot + 9), \
        *(unsigned long *)($slot + 10), \
        *(unsigned long *)($slot + 11), \
        *(unsigned long *)($slot + 12)
    printf "       r8=%p r9=%p r10=%p r11=%p r12=%p r13=%p r15=%p\n", \
        *(unsigned long *)($slot + 13), \
        *(unsigned long *)($slot + 14), \
        *(unsigned long *)($slot + 15), \
        *(unsigned long *)($slot + 16), \
        *(unsigned long *)($slot + 17), \
        *(unsigned long *)($slot + 18), \
        *(unsigned long *)($slot + 20)
    info symbol *(unsigned long *)($slot + 1)
  end
  set $i = $i + 1
end
