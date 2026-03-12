LOCAL_DIR := $(GET_LOCAL_DIR)

# x86-32 toolchain
ifeq ($(SUBARCH),x86-32)

ifndef ARCH_x86_TOOLCHAIN_PREFIX
$(error Please run envsetup.sh to set ARCH_x86_TOOLCHAIN_PREFIX)
endif

endif

# x86-64 toolchain
ifeq ($(SUBARCH),x86-64)

ifndef ARCH_x86_64_TOOLCHAIN_PREFIX
$(error Please run envsetup.sh to set ARCH_x86_64_TOOLCHAIN_PREFIX)
endif

CLANG_X86_64_TARGET_SYS ?= linux
CLANG_X86_64_TARGET_ABI ?= gnu

ARCH_x86_COMPILEFLAGS := -target x86_64-$(CLANG_X86_64_TARGET_SYS)-$(CLANG_X86_64_TARGET_ABI)

# Set Rust target to match clang target
ARCH_x86_SUPPORTS_RUST := true
ARCH_x86_SUPPORTS_RUST_CFI := true
ifeq (true,$(call TOBOOL,$(TRUSTY_USERSPACE)))
# TODO(b/493298144): Re-enable the built-in target when it supports CFI
# but we need to upstream "supported-sanitizers":["cfi"] first
#ARCH_x86_RUSTFLAGS := --target=x86_64-unknown-trusty
ARCH_x86_RUST_USER_TARGET := $(LOCAL_DIR)/x86_64-unknown-trusty-user.json
ARCH_x86_RUSTFLAGS := --target=$(ARCH_x86_RUST_USER_TARGET) -Z unstable-options
else
# Save the path to custom toolchain so Rust targets targets can depend on it
ARCH_x86_RUST_TARGET := $(LOCAL_DIR)/x86_64-unknown-trusty-kernel.json
# Use custom toolchain file that disables hardware floating point
ARCH_x86_RUSTFLAGS := --target=$(ARCH_x86_RUST_TARGET) -Z unstable-options
endif

endif

