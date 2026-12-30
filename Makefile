# 统一入口；GNU Make 3.81。组件依赖顺序由 Cargo workspace 管理。
.DEFAULT_GOAL := help

VERSION ?= $(_WORKSPACE_VERSION)
ALL_FEATURES ?= false

# Keep compiler caches outside the repository so worktrees can share them.
_BUILD_CACHE_HOME := $(if $(filter Windows_NT,$(OS)),$(if $(strip $(USERPROFILE)),$(subst \,/,$(USERPROFILE)),$(HOME)),$(HOME))
export RUST_CACHE_DIR ?= $(_BUILD_CACHE_HOME)/rust-cache
export SCCACHE_DIR ?= $(RUST_CACHE_DIR)/sccache
export CCACHE_DIR ?= $(RUST_CACHE_DIR)/ccache

ifeq ($(OS),Windows_NT)
_NULL := NUL
_FAIL := exit /b 1
else
_NULL := /dev/null
_FAIL := exit 1
endif

# sccache 只用于本地编译缓存；缺少时直接使用 rustc，CI 不依赖它。
# 用 /dev/null 区分真实主机，避免在 POSIX 上静态检查 Windows 分支时创建 NUL 文件。
ifndef RUSTC_WRAPPER
ifneq ($(wildcard /dev/null),)
_SCCACHE := $(strip $(shell command -v sccache 2>/dev/null))
else
_SCCACHE := $(strip $(shell where sccache 2>NUL))
endif
ifneq ($(_SCCACHE),)
export RUSTC_WRAPPER := sccache
endif
endif

# pkgid 只读取本地清单和锁文件；不改版本，不解析远程依赖。
# 不重定向到 NUL，便于在 POSIX 上静态检查 OS=Windows_NT 分支。
_HASH := \#
_PACKAGE_ID := $(if $(and $(wildcard Cargo.toml),$(wildcard Cargo.lock)),$(shell cargo pkgid --locked --offline --quiet -p eliteforge-agent-framework))
_WORKSPACE_VERSION := $(if $(findstring $(_HASH),$(_PACKAGE_ID)),$(lastword $(subst $(_HASH), ,$(_PACKAGE_ID))))
_CARGO_FLAGS := --locked --target-dir target
_WORKSPACE_FLAGS := $(strip --workspace $(if $(filter true,$(ALL_FEATURES)),--all-features))
_RUSTDOCFLAGS := $(RUSTDOCFLAGS)

ifneq ($(ALL_FEATURES),true)
ifneq ($(ALL_FEATURES),false)
$(error 错误：ALL_FEATURES 只接受 true 或 false)
endif
endif

.PHONY: help doctor install clean format lint architecture-check build deploy _version

help:
	@echo 统一命令：
	@echo   make help       显示帮助
	@echo   make doctor     只读检查 Rust、C 工具链、锁文件和发布条件
	@echo   make install    使用 Cargo.lock 拉取依赖
	@echo   make clean      清理本仓库 target 目录，保留锁文件和运行数据
	@echo   make format     格式化全部 Rust 源码
	@echo   make lint       格式检查、Clippy、编译检查和严格 Rustdoc 检查
	@echo   make architecture-check 检查 Framework、support 与 plugin 依赖方向
	@echo   make development-capability-check 校验并编译开发技能能力包
	@echo   make build      构建全部 workspace 库的 release 产物
	@echo   make deploy     不提供软件包上传；源码版本使用 scripts/release.py tag
	@echo 能力：未检测到 Docker、Compose 或应用壳，不生成对应目标
	@echo 覆盖变量：
	@echo   VERSION        默认读取 Cargo.toml 的 workspace.package.version；适用于 build、deploy
	@echo                  只接受与清单一致的版本；Cargo 不支持命令行修改包版本
	@echo                  cargo fetch 和 cargo build 不隐含测试；当前 deploy 不可用
	@echo   ALL_FEATURES   默认 false，仅允许 true 或 false；适用于 lint、build
	@echo                  true 启用全部特性，包括可选 SQLite 原生资源及其完整性检查
	@echo 工具链：仓库已验证 Rust/Cargo 1.95.0，尚未声明最低支持版本
	@echo   RUST_CACHE_DIR 默认当前用户目录下的 rust-cache；编译前自动创建，worktree 共用

doctor:
	@echo 检查：统一本地路径需要 Cargo、rustc、rustfmt、Clippy 和 C 工具链
ifeq ($(OS),Windows_NT)
	@where cargo >$(_NULL) 2>&1 || (echo 错误：缺少 cargo，请准备 Rust 工具链 & $(_FAIL))
	@where rustc >$(_NULL) 2>&1 || (echo 错误：缺少 rustc，请准备 Rust 工具链 & $(_FAIL))
	@where sccache >$(_NULL) 2>&1 || (echo 提示：未找到 sccache，构建不使用编译缓存)
	@rustc -vV | findstr /c:"-pc-windows-msvc" >$(_NULL) && (where cl >$(_NULL) 2>&1 && where lib >$(_NULL) 2>&1 && where link >$(_NULL) 2>&1) || (rustc -vV | findstr /c:"-pc-windows-gnu" >$(_NULL) && where gcc >$(_NULL) 2>&1 && where ar >$(_NULL) 2>&1) || (echo 错误：MSVC 需要 cl、lib、link；GNU 需要 gcc、ar，请准备匹配的 Windows C 工具链 & $(_FAIL))
	@if not exist Cargo.lock (echo 错误：缺少 Cargo.lock，不能执行锁定构建 & $(_FAIL))
else
	@command -v cargo >$(_NULL) 2>&1 || { echo 错误：缺少 cargo，请准备 Rust 工具链; $(_FAIL); }
	@command -v rustc >$(_NULL) 2>&1 || { echo 错误：缺少 rustc，请准备 Rust 工具链; $(_FAIL); }
	@command -v sccache >$(_NULL) 2>&1 || { echo 提示：未找到 sccache，构建不使用编译缓存; }
	@command -v cc >$(_NULL) 2>&1 || { echo 错误：SQLite bundled 构建需要 C 编译器 cc; $(_FAIL); }
	@command -v ar >$(_NULL) 2>&1 || { echo 错误：SQLite bundled 构建需要归档工具 ar; $(_FAIL); }
	@test -f Cargo.lock || { echo 错误：缺少 Cargo.lock，不能执行锁定构建; $(_FAIL); }
endif
	@cargo --version
	@rustc --version
ifeq ($(OS),Windows_NT)
	@rustdoc --version || (echo 错误：缺少 rustdoc，请准备 Rust 文档工具 & $(_FAIL))
	@cargo fmt --version || (echo 错误：缺少 rustfmt，请准备 Rust 格式化组件 & $(_FAIL))
	@cargo clippy --version || (echo 错误：缺少 Clippy，请准备 Rust 静态检查组件 & $(_FAIL))
	@cargo metadata --locked --offline --no-deps --format-version 1 >$(_NULL) || (echo 错误：Cargo workspace 清单无法读取 & $(_FAIL))
else
	@rustdoc --version || { echo 错误：缺少 rustdoc，请准备 Rust 文档工具; $(_FAIL); }
	@cargo fmt --version || { echo 错误：缺少 rustfmt，请准备 Rust 格式化组件; $(_FAIL); }
	@cargo clippy --version || { echo 错误：缺少 Clippy，请准备 Rust 静态检查组件; $(_FAIL); }
	@cargo metadata --locked --offline --no-deps --format-version 1 >$(_NULL) || { echo 错误：Cargo workspace 清单无法读取; $(_FAIL); }
endif
ifeq ($(_WORKSPACE_VERSION),)
	@echo 错误：无法从 Cargo 清单解析 workspace 版本
	@$(_FAIL)
else
	@echo 检查：workspace 版本为 $(_WORKSPACE_VERSION)，使用 Cargo.lock，无仓库 wrapper 或包管理器冲突
endif
	@echo 警告：本项目使用 Git tag 发布；版本命令见 docs/Git-tag发布.md
	@echo 检查：未配置 Docker、Compose 或应用壳，本地目标不要求这些可选工具

install:
	cargo fetch --locked

clean:
	cargo clean --locked --offline --target-dir target

format:
	cargo fmt --all

lint: export RUSTDOCFLAGS := $(_RUSTDOCFLAGS) -D warnings
lint:
	$(PYTHON) scripts/check_architecture.py
	cargo fmt --all -- --check
	cargo clippy $(_CARGO_FLAGS) $(_WORKSPACE_FLAGS) --all-targets -- -D warnings
	cargo check $(_CARGO_FLAGS) $(_WORKSPACE_FLAGS) --all-targets
	cargo doc $(_CARGO_FLAGS) $(_WORKSPACE_FLAGS) --no-deps

build: _version
	@echo 检查：构建前请使用 make lint 执行静态检查
	cargo build $(_CARGO_FLAGS) $(_WORKSPACE_FLAGS) --release

# 源码版本通过 scripts/release.py tag 创建，不上传软件包。
deploy: _version
	@echo 错误：本项目通过 Git tag 发布；请使用 python3 scripts/release.py tag 创建本地 tag，再显式推送
	@$(_FAIL)

_version:
ifeq ($(_WORKSPACE_VERSION),)
	@echo 错误：无法解析 Cargo 清单版本，请先运行 make doctor
	@$(_FAIL)
else ifneq ($(VERSION),$(_WORKSPACE_VERSION))
	@echo 错误：VERSION 必须与 Cargo.toml 的 workspace.package.version 一致；不支持动态改写包版本
	@$(_FAIL)
else
	@echo 检查：目标版本与 Cargo 清单一致，为 $(_WORKSPACE_VERSION)
endif

.PHONY: _build-cache
lint build: | _build-cache
_build-cache:
ifeq ($(OS),Windows_NT)
	@if not exist "$(subst /,\,$(SCCACHE_DIR))\" mkdir "$(subst /,\,$(SCCACHE_DIR))"
	@if not exist "$(subst /,\,$(CCACHE_DIR))\" mkdir "$(subst /,\,$(CCACHE_DIR))"
else
	@mkdir -p "$(SCCACHE_DIR)" "$(CCACHE_DIR)"
endif

# Development skill sources belong to this workspace; consumers only install the pack.
PYTHON ?= python3
architecture-check:
	$(PYTHON) scripts/check_architecture.py
SKILL_VALIDATOR ?= $(if $(strip $(CODEX_HOME)),$(CODEX_HOME),$(_BUILD_CACHE_HOME)/.codex)/skills/.system/skill-creator/scripts/quick_validate.py
.PHONY: development-capability-check
development-capability-check:
	$(PYTHON) "$(SKILL_VALIDATOR)" crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-framework-integration
	$(PYTHON) "$(SKILL_VALIDATOR)" crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-capability-pack-development
	$(PYTHON) "$(SKILL_VALIDATOR)" crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-ui-integration
	$(PYTHON) "$(SKILL_VALIDATOR)" crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-ui-theme
	$(PYTHON) "$(SKILL_VALIDATOR)" crates/capability/eliteforge-agent-capability-official-development/skills/tron-capability-pack-publish
	cargo check $(_CARGO_FLAGS) -p eliteforge-agent-capability-official-development
