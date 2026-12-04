# Internal Makefile for building and deploying morph-reth binaries to AWS S3.
# Mirrors the target naming convention from go-ethereum/MakefileBuild.mk.
#
# New release system: MakefileBuild.mk only produces build artifacts.
# Service start commands live in MakefileEc2.mk / MakefileEks.mk.

DIST_DIR         = dist
BINARY           = morph-reth
TARBALL          = morph-reth.tar.gz
CARGO_TARGET_DIR ?= target
# Production deploys use the deterministic `reproducible` profile by default.
# Override with PROFILE=profiling when line-table symbols are needed for
# diagnostics. `maxperf` remains available for throughput-sensitive builds.
PROFILE          ?= reproducible

# Production EC2 binaries intentionally use the default x86_64 CPU baseline.
# Keep this empty so the binary remains compatible across EC2 instance types.
RUSTFLAGS_ARCH :=

# Keep build metadata stable across rebuilds of the same commit.
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct HEAD)

# A rebuild of one commit must give the same binary on any build host, so
# nothing that depends on the host may reach the binary:
#
# - Source paths. rustc embeds them in panic locations and line tables, so
#   each one is remapped: the checkout, every registry directory (crates.io
#   and a mirror are named differently), every git checkout (named after the
#   git URL, so a mirror differs too; mapped to /git/<rev>) and the target
#   dir. `pwd -P` is the physical path rustc sees behind a symlink.
# - C/C++ debug info. The profile's debug info makes cc build the C
#   dependencies (jemalloc, mdbx, aws-lc, rocksdb, zstd, ...) with DWARF, and
#   jemalloc adds -g3 on its own; the remaps do not reach the C compiler.
#   -g0 comes after both and drops it; the symbols stay. -ffile-prefix-map is
#   no alternative: mdbx embeds its CFLAGS in the binary verbatim.
# - jemalloc's configure probes the host for the virtual address width
#   (CPUID), the page size and the huge page size. Pin the x86_64 values.
REPRO_ENV = CFLAGS=-g0 CXXFLAGS=-g0 JEMALLOC_SYS_WITH_LG_VADDR=48 JEMALLOC_SYS_WITH_LG_PAGE=12 JEMALLOC_SYS_WITH_LG_HUGEPAGE=21

# Prints ">>> fp" lines describing the build environment (before the build)
# and the binary (after it). Diff them against `make -f MakefileBuild.mk
# reproduce` on another machine to see why two builds of one commit differ.
FINGERPRINT = sh etc/build-fingerprint.sh

# The binary's checksum is written into dist/ so it ships inside the tarball
# (`sha256sum -c dist/morph-reth.sha256` after extracting it), and printed
# before the slow tar/upload steps so it reaches the release-system log while
# the build is still running.
#
# Print it with a plain echo. `tee /dev/stderr` reopens the log instead of
# writing to the inherited descriptor: when the log is a regular file that
# truncates it, and when the build runs as another user than the one that
# opened it the open fails and make stops before the upload.
#
# Comments stay out of the define: every line in it becomes a recipe line,
# so make would echo them into the build log.
define cargo_build
	@echo ">>> building $(BINARY) ($(PROFILE))"
	if [ ! -d $(DIST_DIR) ]; then mkdir -p $(DIST_DIR); fi
	CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch --locked
	mkdir -p "$(CARGO_TARGET_DIR)"; \
	CH="$${CARGO_HOME:-$$HOME/.cargo}"; \
	RF="--remap-path-prefix=$$(pwd -P)=/morph-reth"; \
	[ "$$(pwd)" = "$$(pwd -P)" ] || RF="$$RF --remap-path-prefix=$$(pwd)=/morph-reth"; \
	for d in "$$CH"/registry/src/*/; do [ -d "$$d" ] && RF="$$RF --remap-path-prefix=$${d%/}=/registry"; done; \
	for d in "$$CH"/git/checkouts/*/*/; do [ -d "$$d" ] && d="$${d%/}" && RF="$$RF --remap-path-prefix=$$d=/git/$$(printf %.7s "$${d##*/}")"; done; \
	RF="$$RF --remap-path-prefix=$$(cd "$(CARGO_TARGET_DIR)" && pwd -P)=/morph-reth/target $(RUSTFLAGS_ARCH)"; \
	$(FINGERPRINT) env "$(CARGO_TARGET_DIR)" "$(PROFILE)" "$(SOURCE_DATE_EPOCH)" "$$RF" || true; \
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" LC_ALL=C TZ=UTC $(REPRO_ENV) RUSTFLAGS="$$RF" \
	cargo build --bin $(BINARY) --profile "$(PROFILE)" --locked --target-dir "$(CARGO_TARGET_DIR)"
	cp "$(CARGO_TARGET_DIR)/$(PROFILE)/$(BINARY)" "$(DIST_DIR)/"
	@echo ">>> built $(DIST_DIR)/$(BINARY)"
	sha256sum "$(DIST_DIR)/$(BINARY)" > "$(DIST_DIR)/$(BINARY).sha256"
	@echo ">>> sha256 $$(cat "$(DIST_DIR)/$(BINARY).sha256")"
	-@$(FINGERPRINT) binary "$(DIST_DIR)/$(BINARY)" "$(CARGO_TARGET_DIR)/$(PROFILE)"
endef

define cargo_build_and_upload
	$(cargo_build)
	tar -czvf $(TARBALL) $(DIST_DIR)
	@echo ">>> packaged $(TARBALL)"
	aws s3 cp $(TARBALL) $(1)
	@echo ">>> uploaded $(TARBALL)"
endef

# ─── Mainnet ─────────────────────────────────────────────────────────────────

build-bk-prod-morph-prod-mainnet-to-morph-reth:
	$(call cargo_build_and_upload,s3://morph-0582-morph-technical-department-mainnet-data/morph-setup/morph-reth.tar.gz)

# ─── Testnet (Hoodi) ────────────────────────────────────────────────────────

build-bk-prod-morph-prod-testnet-to-morph-reth-hoodi:
	$(call cargo_build_and_upload,s3://morph-0582-morph-technical-department-testnet-data/testnet/hoodi/morph-setup/morph-reth.tar.gz)

# ─── QA Net ──────────────────────────────────────────────────────────────────

build-bk-test-morph-test-qanet-to-morph-reth-qanet:
	$(call cargo_build_and_upload,s3://morph-7637-morph-technical-department-qanet-data/morph-setup/morph-reth.tar.gz)

# ─── Local reproduction ──────────────────────────────────────────────────────

# The release build without packaging or uploading. Run it in the release
# build image to rebuild a published binary, then compare the ">>> fp" lines
# of both logs:
#   make -f MakefileBuild.mk reproduce
.PHONY: reproduce
reproduce:
	$(cargo_build)

# ─── Checksums ───────────────────────────────────────────────────────────────

# Recompute the SHA-256 of a built artifact locally for comparison:
#   make -f MakefileBuild.mk sha256
#   make -f MakefileBuild.mk sha256 FILE=morph-reth.tar.gz
# The binary is the reproducible artifact; the tarball also embeds gzip
# metadata, so compare binaries when checking that two builds match.
FILE ?= $(DIST_DIR)/$(BINARY)

.PHONY: sha256
sha256:
	@test -f "$(FILE)" || { echo "error: $(FILE) not found; run a build target first" >&2; exit 1; }
	sha256sum "$(FILE)"
