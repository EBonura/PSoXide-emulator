.DEFAULT_GOAL := help
.PHONY: help check test fmt fmt-check build run gate material-audit refresh-sdk check-sdk pgo-profile build-pgo gate-pgo build-strict test-strict
# The SDK crates the emulator links are vendored (committed) under crates/ and
# sdk/, at the revision pinned in components.lock.json, so none of the targets
# below needs a bootstrap step: `cargo run --release` works on a fresh clone.
# refresh-sdk and check-sdk are the only targets that fetch anything. They build
# the SDK's psoxide-components exporter once per pinned revision into .tools/.
SDK_REV    := $(shell sed -n '/"sdk": *{/,/"revision"/s/.*"revision": *"\([0-9a-f]*\)".*/\1/p' "$(CURDIR)/components.lock.json")
ifeq ($(SDK_REV),)
$(error no sdk revision found in "$(CURDIR)/components.lock.json")
endif
SDK_TOOLS  := $(CURDIR)/.tools/sdk-$(SDK_REV)
COMPONENTS := $(SDK_TOOLS)/bin/psoxide-components
XTASK      := $(SDK_TOOLS)/bin/xtask
# The vendored paths are the lock's "paths" list.
VENDORED   := $(shell sed -n '/"paths": *\[/,/\]/p' "$(CURDIR)/components.lock.json" | grep -o '"[^"]*/[^"]*"' | tr -d '"')
# Local export needs both sources. See README.md.
COMPONENTS_ARGS     ?=
MATERIAL_AUDIT_ARGS ?=
SDK_GIT    := https://github.com/EBonura/PSoXide

SDK_INSTALL = cargo install --locked --git $(SDK_GIT) --rev $(SDK_REV) --root "$(SDK_TOOLS)"

help:
	@echo "make check | test | build | run | gate | material-audit | refresh-sdk | check-sdk"
	@echo "make build-pgo | gate-pgo | pgo-profile   (profile-guided release builds, see below)"
	@echo "(or just: cargo run --release)"
# Every feature of every crate except the frontend's `editor` (and its
# `editor-preview-benchmark` add-on). `editor` compiles the PSoXide-editor
# crates and assets into the frontend; here those are empty placeholders
# (emu/crates/editor-placeholders), so that feature builds only in the editor
# workspace, which checks it there. The frontend's other features are checked
# explicitly.
check:
	cargo check --locked --workspace --all-features --exclude psoxide-emulator
	cargo check --locked -p psoxide-emulator --features native-jit,mcp
test:
	cargo test --locked --workspace
fmt:
	cargo fmt --all
fmt-check:
	cargo fmt --all -- --check
build:
	cargo build --locked --release -p psoxide-emulator
run:
	cargo run --locked --release -p psoxide-emulator

# Profile-guided release builds: the same source and the same results (every
# emulated game's end state is identical), 18 to 25% more frames per host
# cycle. pgo/psoxide.profdata.gz (the gzipped LLVM profile, 8 MB unpacked) is recorded
# from the benchmark games in emu/crates/psoxide-jit/bench/suite.txt by
# `make pgo-profile` (about ten minutes; needs the discs and tapes bench_suite.rs
# names). `make build` and a plain cargo build do not use it. A profile goes stale
# a function at a time as the code changes: the build still works, the
# changed functions just lose their profile, so refresh it now and then.
#
# A profile only fits symbols from the cargo invocation that recorded it: the
# crate hash in a symbol depends on the set of packages and features built
# together, so a gate built alone would match nothing. Recording and using
# therefore build one fixed set (PGO_BUILD) and the binaries come from it:
# target/pgo/release/{psoxide-emulator,psoxide-gate} and the jit_run and
# bench_suite examples. The path must not contain spaces.
PGO_PROFGZ   := $(CURDIR)/pgo/psoxide.profdata.gz
PGO_PROFDATA := $(CURDIR)/target/pgo-raw/psoxide.profdata
PGO_RAW      := $(CURDIR)/target/pgo-raw
PGO_SYSROOT  := $(shell rustc --print sysroot)
PGO_HOST     := $(shell rustc -vV | sed -n 's/^host: //p')
LLVM_PROFDATA ?= $(PGO_SYSROOT)/lib/rustlib/$(PGO_HOST)/bin/llvm-profdata
PGO_BUILD     = cargo build --locked --release -p psoxide-jit -p psoxide-gate -p psoxide-emulator --bins --examples
build-pgo:
	mkdir -p "$(PGO_RAW)"
	gzip -dc "$(PGO_PROFGZ)" > "$(PGO_PROFDATA)"
	RUSTFLAGS="-Cprofile-use=$(PGO_PROFDATA)" $(PGO_BUILD) --target-dir target/pgo

# The fleet gate from the profile-guided build.
gate-pgo: build-pgo
	target/pgo/release/psoxide-gate $(GATE_ARGS)

pgo-profile:
	rm -rf "$(PGO_RAW)"
	RUSTFLAGS="-Cprofile-generate=$(PGO_RAW)" $(PGO_BUILD) --target-dir target/pgo-gen
	LLVM_PROFILE_FILE="$(PGO_RAW)/p_%m_%p.profraw" target/pgo-gen/release/examples/bench_suite --reps 1
	mkdir -p pgo
	"$(LLVM_PROFDATA)" merge --sparse -o "$(PGO_PROFDATA)" "$(PGO_RAW)"/*.profraw
	gzip -9 -n -c "$(PGO_PROFDATA)" > "$(PGO_PROFGZ)"

# Strict Expansion 2 stores are compiled out of the default build. `make build-strict`
# builds the binaries that have them (`--strict-exp2`, `PSOXIDE_STRICT_EXP2=1`) into
# target/strict/release/, for a pre-burn check; `make test-strict` runs their tests.
build-strict:
	cargo build --locked --release --target-dir target/strict -p psoxide-emulator -p psoxide-gate --features psoxide-emulator/strict-exp2,psoxide-gate/strict-exp2
test-strict:
	cargo test --locked -p emulator-core --lib --features strict-exp2 strict_exp2
	cargo test --locked -p psoxide-jit --features strict-exp2 --test strict_exp2

# The fleet gate (TESTING.md): every game's journey on the CPU and hardware
# renderers. GATE_ARGS e.g. "run nitroxide" or "run all --jobs 2".
GATE_ARGS ?= run all --strict
gate:
	cargo run --locked --release -p psoxide-gate -- $(GATE_ARGS)

material-audit:
	@[ -x "$(XTASK)" ] || $(SDK_INSTALL) xtask
	"$(XTASK)" material-audit --repo "$(CURDIR)" $(MATERIAL_AUDIT_ARGS)

# Re-export the vendored SDK crates from the pinned revision and stage them.
# Run it after changing the revision in components.lock.json. The exporter
# refuses to replace tracked files, so the old copies are removed first. The SDK
# workspace manifest lists every SDK crate; only the vendored ones are kept as
# members, so cargo can load it.
refresh-sdk:
	@[ -x "$(COMPONENTS)" ] || $(SDK_INSTALL) psoxide-link
	git rm -r -q --cached --ignore-unmatch -- $(VENDORED)
	rm -rf $(VENDORED)
	"$(COMPONENTS)" --root "$(CURDIR)" $(COMPONENTS_ARGS)
	@for name in $$(sed -n 's|^ *"crates/\(.*\)",$$|\1|p' sdk/Cargo.toml); do \
		[ -d "sdk/crates/$$name" ] || sed -i.bak "\|^ *\"crates/$$name\",$$|d" sdk/Cargo.toml; \
	done; rm -f sdk/Cargo.toml.bak .components-receipt.json
	# The packed track decoder needs le and a constant square root. Keep the
	# other math code on the emulator's base revision until the pins converge.
	@set -e; cd sdk/crates/psx-math/src; \
	  awk '{print} /^pub mod wide_div;$$/ {print "pub mod le;"}' lib.rs > lib.rs.new; \
	  mv lib.rs.new lib.rs; \
	  sed 's/^pub fn isqrt_u32(/pub const fn isqrt_u32(/' int32.rs > int32.rs.new; \
	  mv int32.rs.new int32.rs
	git add -- $(VENDORED)

# Fails when the committed copies differ from the pinned revision (CI runs it).
check-sdk: refresh-sdk
	git diff --cached --exit-code HEAD -- $(VENDORED)
