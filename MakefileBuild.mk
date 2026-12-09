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

# Keep build metadata stable across rebuilds of the same commit.
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct HEAD)

# A rebuild of one commit must give the same binary on any build host, so
# nothing that depends on the host may reach the binary:
#
# - Source paths. rustc embeds them in panic locations and line tables, so
#   each one is remapped: the checkout (`pwd -P`, the physical path rustc
#   sees), every registry directory (crates.io and a mirror are named
#   differently) and every git checkout (named after the git URL, so a mirror
#   differs too; mapped to /git/<rev>).
# - C/C++ debug info. The profile's debug info makes cc build the C
#   dependencies (jemalloc, mdbx, aws-lc, rocksdb, zstd, ...) with DWARF, and
#   jemalloc adds -g3 on its own; the remaps do not reach the C compiler.
#   -g0 comes after both and drops it; the symbols stay. -ffile-prefix-map is
#   no alternative: mdbx embeds its CFLAGS in the binary verbatim.
# - jemalloc's configure probes the host for the virtual address width
#   (CPUID), the page size and the huge page size. Pin the x86_64 values.
# - The version suffix. build.rs derives `-dev` from git, which depends on the
#   checkout: the release system's shallow clones see no tags, and the helper
#   script it drops into the checkout makes the tree dirty. Release builds
#   carry no suffix; the commit SHA in the version identifies the build.
#
# No -C target-cpu: EC2 binaries keep the default x86_64 baseline so they run
# on every instance type.
REPRO_ENV = CFLAGS=-g0 CXXFLAGS=-g0 JEMALLOC_SYS_WITH_LG_VADDR=48 JEMALLOC_SYS_WITH_LG_PAGE=12 JEMALLOC_SYS_WITH_LG_HUGEPAGE=21 MORPH_VERSION_SUFFIX=""

# The binary's checksum ships inside the tarball (`sha256sum -c
# dist/morph-reth.sha256` after extracting it) and is printed before the slow
# tar/upload steps, so the release log shows it while the build is running.
define cargo_build
	if [ ! -d $(DIST_DIR) ]; then mkdir -p $(DIST_DIR); fi
	CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch --locked
	CH="$${CARGO_HOME:-$$HOME/.cargo}"; \
	RF="--remap-path-prefix=$$(pwd -P)=/morph-reth"; \
	for d in "$$CH"/registry/src/*/; do [ -d "$$d" ] && RF="$$RF --remap-path-prefix=$${d%/}=/registry"; done; \
	for d in "$$CH"/git/checkouts/*/*/; do [ -d "$$d" ] && d="$${d%/}" && RF="$$RF --remap-path-prefix=$$d=/git/$$(printf %.7s "$${d##*/}")"; done; \
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" LC_ALL=C $(REPRO_ENV) RUSTFLAGS="$$RF" \
	cargo build --bin $(BINARY) --profile "$(PROFILE)" --locked --target-dir "$(CARGO_TARGET_DIR)"
	cp "$(CARGO_TARGET_DIR)/$(PROFILE)/$(BINARY)" "$(DIST_DIR)/"
	sha256sum "$(DIST_DIR)/$(BINARY)" > "$(DIST_DIR)/$(BINARY).sha256"
	@echo ">>> sha256 $$(cat "$(DIST_DIR)/$(BINARY).sha256")"
endef

define cargo_build_and_upload
	$(cargo_build)
	tar -czvf $(TARBALL) $(DIST_DIR)
	aws s3 cp $(TARBALL) $(1)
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
# build image at a released commit and compare its ">>> sha256" line with the
# one in the release log:
#   make -f MakefileBuild.mk reproduce
.PHONY: reproduce
reproduce:
	$(cargo_build)
