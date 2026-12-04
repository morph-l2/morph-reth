#!/bin/sh
# Fingerprint a morph-reth release build so that two builds of the same commit
# can be compared line by line.
#
#   build-fingerprint.sh env <target-dir> <profile> <source-date-epoch> <rustflags>
#   build-fingerprint.sh binary <binary> <profile-dir>
#
# MakefileBuild.mk runs `env` right before `cargo build` and `binary` right
# after it. Every line starts with ">>> fp ", so a release log reduces to
# `grep '>>> fp '` and can be diffed against `make -f MakefileBuild.mk
# reproduce` run on another machine.
#
# `env` must not write into the checkout: vergen counts untracked files as
# dirty, and a dirty tree changes the version string compiled into the binary.
# Every probe tolerates a missing tool, and values that may hold credentials
# are masked.

set -u
export GIT_OPTIONAL_LOCKS=0 LC_ALL=C

say() {
    printf '>>> fp %s\n' "$*"
}

# Prefix each line of stdin with ">>> fp <label>: ".
each() {
    while IFS= read -r line; do
        say "$1: $line"
    done
}

# Drop comments and blank lines; mask URL credentials and token-like keys.
mask() {
    grep -vE '^[[:space:]]*(#|$)' |
        sed -E \
            -e 's#(://)[^/@[:space:]]+@#\1<masked>@#g' \
            -e 's#^([^=]*([Tt][Oo][Kk][Ee][Nn]|[Pp][Aa][Ss][Ss]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Cc][Rr][Ee][Dd]|[Aa][Uu][Tt][Hh])[^=]*=).*#\1 <masked>#'
}

fp_env() {
    target_dir=$1
    profile=$2
    source_date_epoch=$3
    rustflags=$4
    cargo_home=${CARGO_HOME:-${HOME:-}/.cargo}

    say "user: $(id 2>&1)"
    say "home: ${HOME:-<unset>}"
    say "pwd: $(pwd -L) (physical: $(pwd -P))"
    say "checkout owner: $(stat -c '%U(%u)' . 2>&1)"
    say "cargo home: $cargo_home"
    say "rustup home: ${RUSTUP_HOME:-${HOME:-}/.rustup}"
    say "target dir: $target_dir (physical: $(cd "$target_dir" 2>/dev/null && pwd -P))"
    say "profile: $profile"
    say "source date epoch: ${source_date_epoch:-<empty>}"
    say "rustflags: $rustflags"

    rustc -vV 2>&1 | grep -E '^(release|commit-hash|host|LLVM version):' | each rustc
    say "cargo: $(cargo -V 2>&1)"
    for tool in cc gcc c++ ld ar make git; do
        if path=$(command -v "$tool" 2>/dev/null); then
            say "tool $tool: $path, $("$tool" --version 2>&1 | head -n 1)"
        else
            say "tool $tool: missing"
        fi
    done

    # jemalloc's configure probed these until MakefileBuild.mk pinned them, so
    # they explain a jemalloc difference between two older builds.
    say "host: $(uname -srm)"
    say "cpu: $(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo 2>/dev/null | head -n 1)"
    say "cpu address sizes: $(sed -n 's/^address sizes[[:space:]]*: //p' /proc/cpuinfo 2>/dev/null | head -n 1)"
    say "page size: $(getconf PAGESIZE 2>&1)"
    say "huge page size: $(sed -n 's/^Hugepagesize:[[:space:]]*//p' /proc/meminfo 2>/dev/null)"

    if git_head=$(git rev-parse HEAD 2>&1); then
        say "git head: $git_head"
        say "git commit time: $(git log -1 --format=%ct HEAD 2>&1)"
        say "git describe: $(git describe --always 2>&1) (with lightweight tags: $(git describe --tags --always 2>&1))"
        say "git shallow: $(git rev-parse --is-shallow-repository 2>&1)"
        status=$(git status --porcelain --untracked-files=all 2>&1)
        say "git status: $(printf '%s\n' "$status" | grep -c .) entries"
        printf '%s\n' "$status" | grep . | head -n 20 | each "git status"
    else
        say "git: $git_head"
    fi

    # cargo merges every .cargo/config.toml from the working directory up to
    # the root, then $CARGO_HOME/config.toml.
    seen=
    dir=$(pwd -P)
    while :; do
        for f in "$dir/.cargo/config.toml" "$dir/.cargo/config"; do
            seen="$seen|$f|"
            [ -f "$f" ] && mask <"$f" | each "cargo config $f"
        done
        [ "$dir" = / ] && break
        dir=$(dirname "$dir")
    done
    for f in "$cargo_home/config.toml" "$cargo_home/config"; do
        case $seen in *"|$f|"*) continue ;; esac
        [ -f "$f" ] && mask <"$f" | each "cargo config $f"
    done

    for d in "$cargo_home"/registry/src/*/; do
        [ -d "$d" ] && say "registry src: ${d%/} ($(ls "$d" | wc -l | tr -d ' ') crates)"
    done
    for d in "$cargo_home"/git/checkouts/*/*/; do
        [ -d "$d" ] && say "git checkout: ${d%/}"
    done

    env | sort | grep -E '^(CARGO|RUST|CC|CXX|AR|CFLAGS|CXXFLAGS|CPPFLAGS|LDFLAGS|JEMALLOC|SOURCE_DATE_EPOCH|VERGEN|SCCACHE|MAKEFLAGS|PROFILE|LC_|LANG|TZ|PATH)[A-Za-z0-9_]*=' |
        while IFS= read -r kv; do
            case ${kv%%=*} in
                *TOKEN* | *SECRET* | *PASS* | *KEY* | *CRED* | *AUTH* | *PROXY*) say "env ${kv%%=*}=<masked>" ;;
                *) say "env $kv" ;;
            esac
        done
}

fp_binary() {
    bin=$1
    profile_dir=$2
    if [ ! -f "$bin" ]; then
        say "binary: $bin missing"
        return 0
    fi

    say "binary: $bin, $(wc -c <"$bin" | tr -d ' ') bytes, sha256 $(sha256sum "$bin" | cut -d' ' -f1)"
    if command -v timeout >/dev/null 2>&1; then
        timeout 30 "$bin" --version 2>&1 | head -n 8 | each version
    else
        "$bin" --version 2>&1 | head -n 8 | each version
    fi

    for f in "$profile_dir"/build/tikv-jemalloc-sys-*/out/build/include/jemalloc/internal/jemalloc_internal_defs.h; do
        [ -f "$f" ] && say "jemalloc: $(grep -E '^#define (LG_VADDR|LG_PAGE|LG_HUGEPAGE) ' "$f" | cut -d' ' -f2- | tr '\n' ' ')"
    done

    if command -v readelf >/dev/null 2>&1; then
        readelf -p .comment "$bin" 2>/dev/null | sed -n 's/^ *\[ *[0-9a-f]*\] *//p' | each comment
        # A hash per section narrows a difference down: .debug_* alone means
        # debug info, .rodata embedded strings (paths, versions), .text code.
        readelf -S -W "$bin" | sed -n 's/^ *\[ *[0-9]*\] //p' |
            while read -r name type _addr off size _rest; do
                case "$name:$type" in NULL:* | *:NOBITS) continue ;; esac
                hash=$(tail -c +$((0x$off + 1)) "$bin" | head -c $((0x$size)) | sha256sum | cut -c1-16)
                say "section $name: $((0x$size)) bytes, $hash"
            done
    fi

    if command -v strings >/dev/null 2>&1 && tmp=$(mktemp "${TMPDIR:-/tmp}/morph-reth-fp.XXXXXX"); then
        strings -a "$bin" >"$tmp"
        # After the remaps, embedded source paths start with /morph-reth,
        # /registry, /git/<rev> or /rustc/<hash>. Any registry/src or
        # git/checkouts path came from the build host. A build-dir path is
        # only a leak outside /morph-reth/target; it is matched at line start
        # because strings(1) glues adjacent Rust literals ("lib.rs/morph-reth/
        # target/..."), while C debug info stores paths NUL-terminated.
        say "paths: /morph-reth $(grep -c '/morph-reth/' "$tmp"), /registry $(grep -c '/registry/' "$tmp"), /git $(grep -cE '/git/[0-9a-f]{7}/' "$tmp"), /rustc $(grep -cE '/rustc/[0-9a-f]{40}/' "$tmp")"
        leaks=$({
            grep -oE '(/[A-Za-z0-9_.+-]+)+/(git/checkouts/[A-Za-z0-9_.-]+/[0-9a-f]+|registry/src/[A-Za-z0-9_.-]+)/' "$tmp"
            grep -oE '^(/[A-Za-z0-9_.+-]+)+/target/[A-Za-z0-9_-]+/build/' "$tmp" | grep -v '^/morph-reth/target/'
        } | sort | uniq -c | sort -rn)
        say "host paths: $(printf '%s\n' "$leaks" | grep -c .) distinct"
        printf '%s\n' "$leaks" | grep . | head -n 15 | each "host path"
        grep -m 3 -E -- '-ffunction-sections.*-fdata-sections' "$tmp" | cut -c1-300 | each "c flags"
        rm -f "$tmp"
    fi
}

case ${1:-} in
    env)
        shift
        fp_env "$@"
        ;;
    binary)
        shift
        fp_binary "$@"
        ;;
    *)
        echo "usage: $0 env <target-dir> <profile> <source-date-epoch> <rustflags>" >&2
        echo "       $0 binary <binary> <profile-dir>" >&2
        exit 2
        ;;
esac
