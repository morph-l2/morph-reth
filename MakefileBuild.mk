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

define cargo_build_and_upload
	@echo ">>> building $(BINARY) ($(PROFILE))"
	if [ ! -d $(DIST_DIR) ]; then mkdir -p $(DIST_DIR); fi
	CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch --locked
	SRC=$$(ls -d "$${CARGO_HOME:-$$HOME/.cargo}"/registry/src/*/ | head -1); \
	SRC=$${SRC%/}; \
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" LC_ALL=C TZ=UTC \
	RUSTFLAGS="--remap-path-prefix=$$(pwd)=/morph-reth --remap-path-prefix=$${SRC}=/registry $(RUSTFLAGS_ARCH)" \
	cargo build --bin $(BINARY) --profile "$(PROFILE)" --locked --target-dir "$(CARGO_TARGET_DIR)"
	cp "$(CARGO_TARGET_DIR)/$(PROFILE)/$(BINARY)" "$(DIST_DIR)/"
	@echo ">>> built $(DIST_DIR)/$(BINARY)"
	# Also ship the binary checksum inside dist: the build log can drop the tail
	# when its execution instance is switched or the container is torn down, and
	# the checksum must travel with the artifact for local comparison anyway
	# (`sha256sum -c dist/$(BINARY).sha256` after extracting the tarball).
	sha256sum "$(DIST_DIR)/$(BINARY)" > "$(DIST_DIR)/$(BINARY).sha256"
	@cat "$(DIST_DIR)/$(BINARY).sha256" | tee /dev/stderr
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
