# usb_host of the stock OH image segfaulted in every boot: the kernel had no HDF io-service devices

Date: 2026-12-19. Worktree `stack16` (branch `hdf-service`), five
commits on main `1d8a39512`: `3e4696e38`, `88335b1a4`, `186f5cdef`,
`e316419d5` and `8a71f737e`. Class: an interface the image depends on
was missing, and a comment had named another cause for its symptom
without the evidence.

## Verdict

**The USB PnP manager of usb_host binds a kernel service by name before
it makes its listener list, and the node of that service did not
exist.** `DdkDevMgrInit` of the image's `libusb_pnp_manager.z.so` is
one `HdfIoServiceBind("hdf_usb_pnp_notify_service")` call.
`HdfIoServiceAdapterObtain` of the userspace resolves
`/dev/hdf/<service name>`, asks the device manager to load the driver
when the node is missing and waits 200 ms; `/dev` had no node of the
kind. The bind returned NULL, `UsbPnpManagerInit` returned before
`DdkListenerMgrInit`, and the next device of the host (the USB device
interface) registered its listener: `DdkListenerMgrAdd` walked a list
whose head was still zero and faulted on `mov (%rbx),%rax` with
`rbx` 0.

In every boot usb_host segfaulted four times between 1.8 s and 2.0 s
and was not running afterwards; a restart by hand crashed the same
way within 30 ms (`usb_host[2949]: segfault at 0 ip 2aab2cc56bac`, the
same address every time). The other hosts and the device manager lost
the power event listener of `hdf_kevent` at every start, which they
report as a warning.

The reference declares both services for the kernel in the product's
device list (`vendor/edu/x86_64_virt/hdf_config/khdf/device_info/
device_info.hcs`: `HDF_USB_PNP_NOTIFY` and `HDF_KEVENT`, policy 2) and
publishes each as a character device of the "hdf" class under
`/dev/hdf`. The new `kernel/src/drivers/hdf_service.rs` has their
kernel side in the reference's shape (`framework/core/adapter/vnode/
src/hdf_vnode_adapter.c`): one client per open file description;
`HDF_WRITE_READ` with `struct HdfWriteReadBuf` and a reply that starts
with the client's address in the raw `HdfSBuf` layout; the four
listener ioctls and poll; the HDF status as the ioctl's return value.
The USB PnP service answers as the reference does where it finds no
USB device: an empty device list and link status 0, every known
command's reply ending with `INT32_MAX`. Rux has no USB host-controller
driver, no suspend and resume and no framebuffer notifier, so no
event is ever queued and `HDF_READ_DEV_EVENT` answers
`HDF_DEV_ERR_NODATA`, the reference's answer for empty queues. The
listener threads of the userspace park in poll on the file's own wait
queue.

## How it was found

1. The thirty-boot series of the day's first round had one boot that
   stayed at the animation, and every boot had the four segfaults. A
   boot with a console (`run/ohconsole.py`) showed the same crash on
   `begetctl start_service usb_host`, 30 ms after the command.
2. The syscall trace of the main thread (tracefs `raw_syscalls/sys_enter`)
   and the binder trace showed the host attaching six devices and no
   failure that explained a NULL list: the directory
   `/sys/bus/usb/devices` opened, the memory was ample.
3. Three hardware breakpoints through the gdb stub of the running
   machine (`run/usbgdb.cmd`), on the entry of `DdkListenerMgrAdd`, the
   entry of `DdkListenerMgrInit` and the faulting instruction: the
   listener list's four words were all zero at the entry of the add,
   and the initializer was not entered once in a full restart. The
   fault is not a race; the initializer never runs.
4. The disassembly of `DdkDevMgrInit` (0x161e0 of the library) is
   `HdfIoServiceBind("hdf_usb_pnp_notify_service")` and a return of
   -4 when it is NULL; `UsbPnpManagerInit` (0x28a40) returns -1 on
   that result before the call of `DdkListenerMgrInit`. The userspace's
   `HdfIoServiceAdapterObtain` resolves `/dev/hdf/<name>`. On the
   running system `ls /dev | grep -c hdf` was 0.
5. A comment in `kernel/src/fs/sysfs.rs` (of 2026-10-21) had named a
   missing `/sys/bus/usb/devices` as the cause of the same fault
   address. The directory existed and opened; the comment is corrected
   (`88335b1a4`).

A statement of the first report of the day is corrected here: it said
the fifth usb_host comes up in 29 of the 30 boots. usb_host did not
come up in any boot measured since; the ten `cppcrash-usb_host-*`
files in `/data/log/faultlog/faultlogger` are dated 2026-10-26 and
ship with the image. Whether the one boot that stayed at the animation
had anything to do with usb_host is not known.

## The changes

| commit | change |
|---|---|
| `3e4696e38` | the io-service devices `/dev/hdf/hdf_kevent` and `/dev/hdf/hdf_usb_pnp_notify_service` (major 231, minors 0 and 1, mode 0660): the six ioctls, poll with the file's own wait queue, the two services' dispatch |
| `88335b1a4` | the `/sys/bus/usb` comment of `kernel/src/fs/sysfs.rs` no longer names the directory as the cause |
| `186f5cdef` | unit tests of the argument layout, the reply layout, the service's answers and the poll report |
| `e316419d5` | the `hdfsvc` probe joins the archive |
| `8a71f737e` | the module comment and the test file's header state four segfaults a boot, not ten (comments only) |

## Verification

Gate on the tree `8a71f737e`, the five commits on main `1d8a39512`
(the working tree held documentation beyond it only). The commits were
first gated on the main of the morning, `ff9c61ce0`, with the same
verdict in every step; main moved during that gate and everything
below is the gate taken again on the rebased tree (`run/gate-hdf3.log`).

- Builds of x86_64 (debug and release), riscv64 and aarch64; the
  minimal system at 2G, 4G and 8G; the riscv64 boot check.
- `hdfsvc` (`scripts/test/ftlike_boot.py --src test/hdfsvc.c --name
  hdfsvc --marker "HDF PROBE RESULT:"`): 32 checks on the nodes, the
  service calls, the listener protocol and poll. On the kernel before
  (main's debug kernel) the first check fails with ENOENT; on this
  tree three runs pass. The listener thread is seen asleep in poll
  before the wakeup and woken by it.
- The unit suites: x86_64 3479 passed, 0 failed; riscv64 3580 passed,
  0 failed; aarch64 3318 passed, 3 failed (the three `kprobe` argument
  capture tests that fail on main as well). Each count is main's plus
  the 24 checks of the new group (3455, 3556, 3294 passed).
- The stock OH image on the debug kernel with the devices, at a
  console (taken on the tree before the rebase, whose code is the
  same): no segfault line in the kernel's log; usb_host pid 647 with
  five threads (usb_host, OS_IPC_0_835, evt_list_869, evt_list_967,
  libusb_event), the two listener threads in state S with 0 ticks of
  CPU time over 5 s; the machine 96.5 percent idle over 5 s; a stop
  and a start by hand bring usb_host up again (pid 2388, five threads)
  with no segfault.
- The full LTP list on main's scan image with main's runner: 1144
  PASS, 163 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 2 POISON,
  449 TCONF against the scan of main `1d8a39512` (1147, 162, 26, 3, 3,
  5, 0, 449). Three lines differ. send02 fails one of its four
  subtests, as it did in the scan of the same morning on the previous
  main. ftest02 and ftest05 each stopped the scan once: 240 s without
  a result line, the kernel's last output being two `hres-gate stuck`
  lines and then nothing, and the scanner parked them as POISON and
  took the rest of the list on a new boot. Run alone, each sequence
  on a fresh boot: the 59 tests of the list's 400th to ftest02 passed
  11 times of 11 on this tree and 10 of 11 on main's kernel (one
  stall, ftest01 in flight), and ftest03, ftest04, ftest05 11 of 11 on
  both. The cause is not known (Still open).
- Performance, the DEFAULT RELEASE kernel with the stock tools. Tier
  1 on the first boot: 23 of the 26 rows in band (banners 1, panics 0,
  TERM 8, REFUSED 0, tick 100/s on both CPUs, null 65 ns, read 389 ns,
  write 67 ns, nanosleep p99 1.068 ms, MemFree 1597 MB). Out of band
  were `op_clock_gettime_avg_ns` at 107 ns against 85.5 ± 17.1 (the
  first boots on main's kernels read 108 and 111 ns there in the two
  gates of the day), `syscalls_per_s` at 5606 against 7067 ± 1413 (a
  boot whose services start late, a shape main's round lists on trees
  without it), and `fork_per_s` at 0.03 against 0.07 ± 0.01. The last
  row divides the forks of the 60 s window by its length, and the
  count is the `sleep` and the `cat` of the second sample: 2 forks
  here (965 to 967 in `/proc/stat`), where main's release kernel
  counted 2 in its isolated rerun of the morning and 4 in its first
  boot (997 to 999, 1014 to 1018). The rerun in isolation read 114 ns
  on that row with 24 rows in band and `fork_per_s` at 0.10; then this
  tree's kernel and main `1d8a39512`'s by turns, two boots each on a
  quiet host: `op_clock_gettime_avg_ns` 111 and 108 ns here against
  116 and 110 ns on main's, the other rows in band except
  `syscalls_per_s` at 5486 on the last boot of this tree (a boot whose
  services start late, a shape main's round lists on trees without it)
  and `fork_per_s`. Two forks of that row are the `sleep` and the
  `cat` of the second sample, the rest is whatever else the boot's
  services fork in the window: 2, 6, 6 and 4 here (965 to 967, 955 to
  961, 962 to 968, 958 to 962), 5 and 6 on main's (1011 to 1016, 1012
  to 1018). The clock_gettime row read 79 to 116 ns over the day on
  kernels without this change (main's own gate of the morning: 111, 83
  and 79 ns).
- Tier 2, this tree's release kernel beside main `1d8a39512`'s, four
  pairs of boards taken one after the other, with another session's
  virtual machine on the host for part of the time (both kernels read
  alike higher on the file system rows than in the morning): medians
  of the medians `p1_clock` 0.060 against 0.060 µs, `p2_ctxsw` 0.155
  against 0.168 µs, `p4_fork_exit` 40.495 against 40.210 µs,
  `p4_fork_exec` 72.805 against 72.690 µs, `p6_stat` 0.351 against
  0.351 µs, `p6_openclose` 0.661 against 0.661 µs, `p6_getdents`
  31.839 against 31.804 µs, `p6_read_cached` 0.892 against 0.897 µs,
  `p6_write_fsync` 6242 against 6124 µs, `p6_append` 0.761 against
  0.761 µs, `p6_mkdrmdir` 62.757 against 65.247 µs, `p6_unlink` 20.668
  against 21.175 µs, `p7_sleep1ms` 4.240 against 4.240 µs. `p1_null`
  0.050 against 0.050 µs (averages 0.046 to 0.047 on both).
- On the previous main (`ff9c61ce0`), where the commits were gated
  first, the thirteen rows read the same way (within 3.1 percent of
  main's medians over four quiet pairs) and `p1_null` did not: 0.050 µs
  on the ten boards of this tree's kernel and 0.040 µs on 16 of main's
  19 boards (averages 0.046 to 0.048 against 0.044 to 0.045). The
  per-call cost of the null syscall has two modes 10 ns apart (the
  minimum is 0.040 µs on every board of both kernels, and the median
  follows the heavier mode), and the difference was the position of
  the code in the image, not code of this change on the path: the
  entry and `trap_handler` were the same 14,064 bytes of instructions
  in both kernels (`objdump` of the two ELF files), moved by 0x11b0
  bytes; the same tree with the two hooks of this change left out (the
  dispatch in `sys_ioctl` and the entry in the poll wait table, neither
  executed by a null syscall) read 0.040 µs, average 0.045, on two
  boards, with `trap_handler` at another address; the same tree with
  the module at another place of the module list, or without the nodes
  made at boot, read 0.050 on six boards. The same kernel of the
  previous round read 0.040 on one board and 0.050 on the next
  (`c17.b1`, `c17.b2`). The main of this gate and this tree sit on the
  same step.
- Thirty boots of the stock OH image on the release kernel: 30 of 30
  reached the lock screen (24 at 10.1 s, 4 at 8.0 s and 2 at 9.0 s
  after the kernel's first line), with no panic and no slow start, and
  no boot's kernel log has a `usb_host` segfault line. The series of
  the same morning on the previous main: 29 of 30, with four segfault
  lines in every boot.

## Still open

- ftest02 and ftest05 each stopped the full LTP list once (above).
  Alone, each on a fresh boot, they pass on this tree and on main's
  kernel (22 fresh boots of the two sequences here without one stall,
  22 on main's kernel with one); the family hung once before this
  round as well (ftest01, 150 s, in the report of the stack release
  round). Nothing in this change is on their path. What stops them is
  not known and is the next thing to hunt, with the gdb stub on a
  boot that hangs.
- The null syscall's cost has two modes 10 ns apart, and the share of
  the longer one follows the position of the code in the image (the
  `p1_null` paragraph above). What decides a call's mode is not known;
  the main of the morning had about 45 percent of its calls on it.
- About one boot in thirty stayed at the animation (boot 27 of the
  series of the first round, on the previous main). Its cause is not
  known.
- The lock screen appears at 10.1 s in most boots and at 8.0 s in
  some. The application log's first line (SystemUI's
  `NavigationBar_AbilityStage onCreate`) comes 8.0 s after hilogd
  started in the slow boots and 2.0 s after it in the fast ones; the
  kernel's milestones (render service at 1.7 s, first page flip at
  2.0 s) are the same in both. What the longer boots wait for is not
  known.
- `usb_service` of the image logs every second that it cannot get
  `usb_device_interface_service` (also before this change): the
  service is not registered in the device manager, and Rux has no USB
  host-controller driver.
- The HDF devices have no sysfs side here (the reference's "hdf"
  device class); the nodes are made by the kernel at boot. Nothing in
  the image was seen to look for the class.
