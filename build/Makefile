# Rux Kernel Makefile
# Provides convenient build and configuration commands

# Project root directory
PROJECT_ROOT := $(shell pwd)/..
BUILD_DIR := $(shell pwd)

.PHONY: all config menuconfig build clean run help test

# Default target
all: build

# Display configuration info
config:
	@echo "Current kernel configuration:"
	@echo "=================="
	@if [ -f $(BUILD_DIR)/.config ]; then \
		echo "Active config : $(BUILD_DIR)/.config (make menuconfig)"; \
	else \
		echo "Active config : Kernel.toml (defaults; run make menuconfig to customize)"; \
	fi
	@echo "Platform      : $$( $(BUILD_DIR)/current-platform.sh )"
	@echo "Kernel name: $$(grep '^name' $(PROJECT_ROOT)/Kernel.toml | head -1 | cut -d'"' -f2)"
	@echo "Version: $$(grep '^version' $(PROJECT_ROOT)/Kernel.toml | head -1 | cut -d'"' -f2)"
	@echo "Target platform: $$(grep '^default_platform' $(PROJECT_ROOT)/Kernel.toml | head -1 | cut -d'"' -f2)"
	@echo ""
	@echo "Memory configuration:"
	@echo "  Heap size: $$(grep '^kernel_heap_size' $(PROJECT_ROOT)/Kernel.toml | cut -d= -f2) MB"
	@echo "  Physical memory: $$(grep '^physical_memory' $(PROJECT_ROOT)/Kernel.toml | cut -d= -f2) MB"
	@echo ""
	@echo "Generated constants:"
	@echo "  KERNEL_NAME = $$(grep '^pub const KERNEL_NAME' $(PROJECT_ROOT)/kernel/src/config.rs | cut -d'"' -f2)"
	@echo "  KERNEL_VERSION = $$(grep '^pub const KERNEL_VERSION' $(PROJECT_ROOT)/kernel/src/config.rs | cut -d'"' -f2)"

# Interactive configuration menu
menuconfig:
	@echo "Starting configuration menu..."
	@$(BUILD_DIR)/menuconfig.sh

# ---- Platform selection (Linux-style: config-driven) ----
# The active platform comes from build/.config (set by `make menuconfig`),
# falling back to Kernel.toml's default_platform. Override per-invocation
# with `make PLATFORM=x86_64` (same spirit as Linux's ARCH=).
PLATFORM := $(shell $(BUILD_DIR)/current-platform.sh)
# LOCKOWNER=1 appends the dfx-lock-owner feature (RawSpinlock holder
# stamps: owner cpu + acquirer pid/site/jiffies, printed by the
# deadlock_warn path + one remote-BT of the holder per stuck lock) —
# HUNT boots only: ~4 relaxed stores per raw acquire on the hottest
# allocator locks (165M slab acquires/boot) is measurable baseline
# noise, so it stays opt-in. rt-r4 P0 lesson: every prior DEADLOCK
# print was holder-anonymous because these forensics were compiled out
# of every standard build.
comma := ,
LOCKOWNER_FEAT := $(if $(LOCKOWNER),$(comma)dfx-lock-owner,)
# DEBUG=1 — the debug build profile (2026-11-28 drill lane): ONE flag that
# turns on every debug facility the tree offers as a compile-time feature,
# for the "boot the debug build and localize a live problem with zero new
# code" workflow. The release default stays OFF (the 2026-11-19 directive:
# only measured-zero code ships in every build). The profile is:
#
#   dfx-lock-owner   RawSpinlock holder stamps (owner cpu + acquirer
#                    pid/site/jiffies): the deadlock_warn path and the
#                    GRQ crime-scene dump name the HOLDER task, not just
#                    the lock word.
#   dfx-taskdump-bt  per-task symbolized stack backtrace lines in the
#                    taskdump family (sysrq-t, hung-task, watchdog).
#   dfx-grq-wedge    the synthetic GRQ wedge injector: one cpu spins in
#                    schedule()'s critical section so the holder-naming
#                    rig can be PROVED to name holder + waiters.
#                    DEBUG=1 compiles it in but does NOT arm it — the
#                    drill arms only in an explicit `make build
#                    DRILL=grq` build (the config-fragment mechanism).
#   debug-trace-all  arm EVERY trace event and boot with tracing_on on
#                    (user directive 2026-11-28: a debug boot localizes
#                    with zero flags). Release keeps the reference's
#                    events-off default.
#   debug-active     the ACTIVE instrumentation layer (dbg-active lane
#                    2026-11-29): kprobes/kretprobes via tracefs
#                    kprobe_events + the ftrace function/function_graph
#                    tracers + the bugdrill synthetic-bug target.
#                    Disarmed cost at call sites is zero (no probe = no
#                    patched byte); the layer compiles OUT of release
#                    builds per the DEBUG-gate discipline.
#   debug-dlspin     the spinlock-deadlock last-gasp bundle (holder peek,
#                    all-CPU stack twin, spinpanic escalation). DEBUG=1
#                    compiles the bundle in; the spinpanic escalation
#                    policy and the synthetic-deadlock drill arm only in
#                    explicit drill builds (DRILL=dlspin) or explicit
#                    config keys — the profile never changes panic
#                    policy by itself.
#   debug-bootsample the boot-window tick sampler (kernel/src/debug/
#                    bootsample.rs). DEBUG=1 compiles it in; the record
#                    window (debug_bootsample_window_secs) stays 0 by
#                    default so a debug boot never auto-writes
#                    /data/perf.data — a sampling build sets the window.
#   dfx-aa64-uaccess-selftest  the aarch64 bring-up uaccess fault-
#                    containment probe. Its only consumers are aarch64
#                    debug-class boots, so the debug profile arms it
#                    (inert on x86_64/riscv64 — the code is
#                    cfg(all(feature="aarch64", this-feature))).
#
# Runtime facilities (boot-start class) flip through the config fragment:
# DEBUG=1 merges kernel/configs/debug.toml over Kernel.toml, and that
# fragment carries the working debug set ON (khungtaskd, softlockup
# detector, schedstats boot default, nmi smoke/diag). Release builds merge
# no fragment and keep everything off (2026-11-29 directive: release
# defaults all-off). Always compiled, measured-zero class (the directive's
# exemption, each with its merge-gate band in debug-alignment.md §1.7):
# the trace event sites (armed() default false), kallsyms symbolization,
# sysrq, pstore, oops/taint, and the merge-gate instruments (syscost, fsw,
# cctx, ... — each now config-keyed: enable_debug_<name>, default off).
# Deliberately NOT in the profile: dfx-futex-trace (one uart line per
# futex op — a flood class that contaminates measurement and log-reading;
# enable it alone when hunting a specific futex-protocol bug), cov-dump
# (coverage vehicle, needs -C instrument-coverage), every drill key.
#
# DRILL=<name> — a drill build (user directive 2026-12-01: the synthetic
# injectors arm from config, never from boot flags; reference discipline
# = the self-test injectors are CONFIG options, default n):
#   DRILL=hardlockup  kernel/configs/drill-hardlockup.toml — the
#                     synthetic IF=0 hard-lockup wedge.
#   DRILL=softlockup  kernel/configs/drill-softlockup.toml — the
#                     tick-masked soft-lockup parity wedge.
#   DRILL=grq         kernel/configs/drill-grq.toml + the dfx-grq-wedge
#                     Cargo feature — the GRQ critical-section wedge.
#   DRILL=dlspin      kernel/configs/drill-dlspin.toml + the debug-dlspin
#                     Cargo feature — the synthetic spinlock deadlock.
# Drill keys stay OFF in the debug profile: a drill boot is ALWAYS an
# explicit build.
DEBUG_FEAT := $(if $(DEBUG),$(comma)dfx-lock-owner$(comma)dfx-taskdump-bt$(comma)dfx-grq-wedge$(comma)debug-trace-all$(comma)debug-active$(comma)debug-dlspin$(comma)debug-bootsample$(comma)dfx-aa64-uaccess-selftest,)
# Drill validation + the Cargo features each drill's compile-out code
# needs (the fragment carries the arm key; the feature compiles the code).
ifneq ($(DRILL),)
ifeq ($(filter hardlockup softlockup grq dlspin,$(DRILL)),)
$(error Unknown DRILL '$(DRILL)' — valid drills: hardlockup, softlockup, grq, dlspin)
endif
endif
DRILL_FEAT := $(if $(filter grq,$(DRILL)),$(comma)dfx-grq-wedge,)$(if $(filter dlspin,$(DRILL)),$(comma)debug-dlspin,)
# Exported to kernel/build.rs: the fragment FILES to merge over Kernel.toml
# (debug profile first, then the drill fragment so a drill key can only
# ever be flipped on). rerun-if-env-changed is declared, so DEBUG=1 <->
# release flips rebuild config.rs correctly.
RUX_CONFIG_FRAGMENTS := $(if $(DEBUG),kernel/configs/debug.toml)
ifneq ($(DRILL),)
ifneq ($(RUX_CONFIG_FRAGMENTS),)
RUX_CONFIG_FRAGMENTS := $(RUX_CONFIG_FRAGMENTS)$(comma)kernel/configs/drill-$(DRILL).toml
else
RUX_CONFIG_FRAGMENTS := kernel/configs/drill-$(DRILL).toml
endif
endif
RUX_CONFIG_FRAGMENTS_ENV := $(if $(RUX_CONFIG_FRAGMENTS),RUX_CONFIG_FRAGMENTS=$(RUX_CONFIG_FRAGMENTS),)
ifeq ($(PLATFORM),x86_64)
CARGO_TARGET := x86_64-unknown-none
CARGO_FEATURE_FLAGS := --no-default-features --features x86_64$(LOCKOWNER_FEAT)$(DEBUG_FEAT)$(DRILL_FEAT)
KERNEL_BIN := $(PROJECT_ROOT)/target/$(CARGO_TARGET)/debug/rux
else ifeq ($(PLATFORM),aarch64)
CARGO_TARGET := aarch64-unknown-none
CARGO_FEATURE_FLAGS := --no-default-features --features aarch64$(LOCKOWNER_FEAT)$(DEBUG_FEAT)$(DRILL_FEAT)
KERNEL_BIN := $(PROJECT_ROOT)/target/$(CARGO_TARGET)/debug/rux
else ifeq ($(PLATFORM),riscv64)
CARGO_TARGET := riscv64gc-unknown-none-elf
# riscv64 keeps default features (no --no-default-features base arch),
# so a non-empty feature list needs its own --features flag AND must
# not carry DEBUG_FEAT's leading comma (the x86_64/aarch64 lines hide
# it behind their base arch feature — riscv64+DEBUG=1 used to die on
# "unexpected argument ',dfx-lock-owner,...'").
RISCV_DEBUG_FEAT := $(DEBUG_FEAT:$(comma)%=%)$(DRILL_FEAT)
CARGO_FEATURE_FLAGS := $(if $(LOCKOWNER),--features dfx-lock-owner,)$(if $(RISCV_DEBUG_FEAT),--features $(RISCV_DEBUG_FEAT),)
KERNEL_BIN := $(PROJECT_ROOT)/target/$(CARGO_TARGET)/debug/rux
else
$(error Unsupported platform '$(PLATFORM)' — run `make menuconfig`)
endif

# Build kernel (per active configuration)
build:
	@echo "Building Rux kernel (platform=$(PLATFORM))..."
	@cd $(PROJECT_ROOT) && $(RUX_CONFIG_FRAGMENTS_ENV) cargo build --target $(CARGO_TARGET) $(CARGO_FEATURE_FLAGS)
	@cd $(PROJECT_ROOT) && python3 build/gen-ksyms.py $(KERNEL_BIN) $(CARGO_TARGET) kernel/src/debug/ksyms_generated.rs
	@cd $(PROJECT_ROOT) && $(RUX_CONFIG_FRAGMENTS_ENV) cargo build --target $(CARGO_TARGET) $(CARGO_FEATURE_FLAGS)
ifeq ($(PLATFORM),x86_64)
	@cd $(PROJECT_ROOT) && python3 build/mkbzimage.py $(KERNEL_BIN) $(PROJECT_ROOT)/target/$(CARGO_TARGET)/debug/bzImage
endif

# Release build (without debug logs, per active configuration)
#
# The symbol pass (build/gen-ksyms.py) runs here exactly like it does in
# the debug `build` target: without it the release kernel ships with the
# build.rs placeholder table, so /proc/kallsyms and the symbolized stack
# traces are EMPTY in the binary the x86 release flows actually boot
# (make ubuntu-run / make oh-run). The second cargo pass re-embeds the
# generated table.
build-release:
	@echo "Building Rux kernel (Release, platform=$(PLATFORM))..."
	@cd $(PROJECT_ROOT) && cargo build --target $(CARGO_TARGET) $(CARGO_FEATURE_FLAGS) --release
	@cd $(PROJECT_ROOT) && python3 build/gen-ksyms.py $(PROJECT_ROOT)/target/$(CARGO_TARGET)/release/rux $(CARGO_TARGET) kernel/src/debug/ksyms_generated.rs
	@cd $(PROJECT_ROOT) && cargo build --target $(CARGO_TARGET) $(CARGO_FEATURE_FLAGS) --release
ifeq ($(PLATFORM),x86_64)
	@cd $(PROJECT_ROOT) && python3 build/mkbzimage.py $(PROJECT_ROOT)/target/$(CARGO_TARGET)/release/rux $(PROJECT_ROOT)/target/$(CARGO_TARGET)/release/bzImage
endif

# Fully-optimized release build: same as build-release but forces the
# strong profile (lto=true, codegen-units=1, strip) via cargo env
# overrides, independent of what [profile.release] in the root
# Cargo.toml currently says. This is the build-option gate for perf-lane
# L0 measurements (perf-report.md 8.10): the default release profile is
# untouched; run this target to produce the strong-profile kernel and
# copy the bzImage out before/after any other release build (they share
# target/$(CARGO_TARGET)/release/bzImage).
build-release-opt: export CARGO_PROFILE_RELEASE_LTO := true
build-release-opt: export CARGO_PROFILE_RELEASE_CODEGEN_UNITS := 1
build-release-opt: export CARGO_PROFILE_RELEASE_STRIP := symbols
build-release-opt:
	@echo "Building Rux kernel (Release-opt LTO/CGU1/strip, platform=$(PLATFORM))..."
	@cd $(PROJECT_ROOT) && cargo build --target $(CARGO_TARGET) $(CARGO_FEATURE_FLAGS) --release
ifeq ($(PLATFORM),x86_64)
	@cd $(PROJECT_ROOT) && python3 build/mkbzimage.py $(PROJECT_ROOT)/target/$(CARGO_TARGET)/release/rux $(PROJECT_ROOT)/target/$(CARGO_TARGET)/release/bzImage
endif

# x86_64 convenience alias — equivalent to `PLATFORM=x86_64 make build`
build-x86:
	@$(MAKE) -C $(PROJECT_ROOT)/build PLATFORM=x86_64 build

# aarch64 convenience alias — equivalent to `PLATFORM=aarch64 make build`
build-x86-release:
	@$(MAKE) -C $(PROJECT_ROOT)/build PLATFORM=x86_64 build-release

build-aarch64:
	@$(MAKE) -C $(PROJECT_ROOT)/build PLATFORM=aarch64 build

# Quick build (compile only, no output)
build-quiet:
	@cd $(PROJECT_ROOT) && cargo build --target riscv64gc-unknown-none-elf --quiet

# Clean build artifacts
clean:
	@echo "Cleaning build artifacts..."
	@cd $(PROJECT_ROOT) && cargo clean
	@rm -f $(PROJECT_ROOT)/kernel.bin
	@rm -f $(PROJECT_ROOT)/serial.log
	@rm -f $(PROJECT_ROOT)/virt.dtb
	@echo "Clean complete"


# Debug kernel
debug: build
	@echo "Starting QEMU (debug mode)..."
	@cd $(PROJECT_ROOT) && qemu-system-riscv64 -M virt -cpu rv64 -m 2G -nographic \
		-kernel target/riscv64gc-unknown-none-elf/debug/rux \
		-S -s & \
		echo "QEMU PID: $$!" ; \
		echo "Connect with GDB: riscv64-unknown-elf-gdb -ex 'target remote localhost:1234'"

# Generate kernel binary
bin: build
	@echo "Generating kernel binary file..."
	@cd $(PROJECT_ROOT) && rust-objcopy -O binary target/riscv64gc-unknown-none-elf/debug/rux kernel.bin
	@echo "Binary file: $(PROJECT_ROOT)/kernel.bin"

# Display project info
info:
	@echo "Rux Kernel Project Info"
	@echo "=================="
	@echo "Project root: $(PROJECT_ROOT)"
	@echo "Build directory:   $(BUILD_DIR)"
	@echo ""
	@echo "Directory structure:"
	@echo "  kernel/  - Kernel source code"
	@echo "  build/   - Build and configuration tools"
	@echo "  test/    - Test scripts"
	@echo "  docs/    - Documentation"
	@echo ""
	@echo "Configuration files:"
	@ls -1 $(PROJECT_ROOT)/*.toml 2>/dev/null || echo "  (none)"

# Install dependencies
deps:
	@echo "Checking build dependencies..."
	@which cargo >/dev/null || (echo "Error: Rust not installed" && exit 1)
	@which qemu-system-riscv64 >/dev/null || (echo "Warning: QEMU not installed" && exit 0)
	@which rust-objcopy >/dev/null || (echo "Warning: rust-objcopy not installed" && exit 0)
	@echo "Dependency check complete"

# Display help
help:
	@echo "Rux Kernel Build System"
	@echo ""
	@echo "Usage (run from project root):"
	@echo "  cd .. && make -C build <target>"
	@echo ""
	@echo "Or use Makefile inside build directory:"
	@echo "  make <target>"
	@echo ""
	@echo "Available targets:"
	@echo "  make config       - Display current configuration"
	@echo "  make menuconfig   - Interactive configuration menu"
	@echo "  make build        - Build kernel"
	@echo "  make build-quiet  - Quiet build"
	@echo "  make clean        - Clean build artifacts"
	@echo "  make run          - Run kernel (QEMU)"
	@echo "  make test         - Run test suite"
	@echo "  make debug        - Debug kernel (QEMU + GDB)"
	@echo "  make bin          - Generate binary file"
	@echo "  make info         - Display project info"
	@echo "  make deps         - Check build dependencies"
	@echo "  make help         - Display this help"
	@echo ""
	@echo "Quick start:"
	@echo "  1. make menuconfig  # Configure kernel"
	@echo "  2. make build       # Build kernel"
	@echo "  3. make run         # Run kernel"
	@echo ""
	@echo "Configuration files:"
	@echo "  Kernel.toml - Main configuration file"
	@echo ""
	@echo "Documentation:"
	@echo "  docs/CONFIG.md - Configuration system docs"
	@echo "  docs/DESIGN.md  - Design docs"
	@echo "  TODO.md         - Task list"
