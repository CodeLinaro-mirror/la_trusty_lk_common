LOCAL_DIR := $(GET_LOCAL_DIR)

ifndef ARCH_arm64_TOOLCHAIN_PREFIX
$(error Please run envsetup.sh to set ARCH_arm64_TOOLCHAIN_PREFIX)
endif

ifeq (false,$(call TOBOOL,$(ALLOW_FP_USE)))
ARCH_arm64_COMPILEFLAGS := -mgeneral-regs-only -DWITH_NO_FP=1
else
ARCH_arm64_COMPILEFLAGS :=
endif

ARCH_arm64_SUPPORTS_BTI := true
ARCH_arm64_SUPPORTS_PAC := true
ARCH_arm64_SUPPORTS_SCS := true
ARCH_arm64_DEFAULT_USER_SHADOW_STACK_SIZE ?= $(ARCH_DEFAULT_SHADOW_STACK_SIZE)
ifeq (true,$(call TOBOOL,$(SCS_ENABLED)))
# architecture-specific flag required for shadow call stack
ARCH_arm64_COMPILEFLAGS += -ffixed-x18
endif

# PLATFORM_arm64_COMPILEFLAGS allows platform to define additional global
# compile flags that it will be using.
ARCH_arm64_COMPILEFLAGS += $(PLATFORM_arm64_COMPILEFLAGS)

CLANG_ARM64_TARGET_SYS ?= linux
CLANG_ARM64_TARGET_ABI ?= gnu

ARCH_arm64_COMPILEFLAGS += -target aarch64-$(CLANG_ARM64_TARGET_SYS)-$(CLANG_ARM64_TARGET_ABI)

# Set Rust target to match clang target
ARCH_arm64_SUPPORTS_RUST := true
ifeq (true,$(call TOBOOL,$(TRUSTY_USERSPACE)))
# TODO(b/493298144): Re-enable the built-in target when it supports CFI
# but we need to upstream "supported-sanitizers":["cfi"] first
#ARCH_arm64_RUSTFLAGS := --target=aarch64-unknown-trusty
ARCH_arm64_RUST_USER_TARGET := $(LOCAL_DIR)/aarch64-unknown-trusty-user.json
ARCH_arm64_RUSTFLAGS := --target=$(ARCH_arm64_RUST_USER_TARGET) -Z unstable-options
else
# Save the path to custom toolchain so Rust targets targets can depend on it
ARCH_arm64_RUST_TARGET := $(LOCAL_DIR)/aarch64-unknown-trusty-kernel.json
ARCH_arm64_RUSTFLAGS := --target=$(ARCH_arm64_RUST_TARGET) -Z unstable-options
ARCH_arm64_SUPPORTS_RUST_CFI := true
endif
