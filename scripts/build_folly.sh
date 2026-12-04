#!/usr/bin/env bash
# Build folly + all its transitive dependencies for the `coroutines` cargo
# feature.
#
# We do NOT use RocksDB's `make build_folly` target, because that runs
# `getdeps.py` without `--scratch-path`. With no `--scratch-path`, getdeps
# falls back to a `/tmp/fbcode_builder_getdeps-<munged-cwd>` directory
# (see folly's `build/fbcode_builder/getdeps/buildopts.py:setup_build_options`),
# which is unstable across machines and impossible to cache cleanly in CI.
# Instead, we replicate the few things `make build_folly` does (clone + pin
# folly, apply three upstream patches, run getdeps, patchelf libglog) and pass
# `--scratch-path` so the install lands at a predictable location.
#
# Usage:
#   ./scripts/build_folly.sh                       # builds to default scratch dir
#   ROCKSDB_FOLLY_SCRATCH_DIR=/path scripts/...    # explicit scratch dir
#
# The build is slow (~15-30 minutes on a clean machine, longer on CI). It
# downloads several hundred MB of source archives. On a warm cache the script
# is a near no-op.
#
# Sourcing the script defines the functions below and does nothing else, which
# is how tests/test_build_folly_script.rs exercises them.

# The FOLLY_COMMIT_HASH that the install under a scratch dir was built from.
folly_commit_stamp() {
    echo "$1/folly-commit-hash.txt"
}

# getdeps installs folly's dependencies to installed/<name>-<hash>, where the
# hash covers the dependency's manifest. A new FOLLY_COMMIT_HASH changes some
# of those manifests, so building it over an older install leaves both
# <name>-<old hash> and <name>-<new hash> behind. librocksdb-sys/build.rs then
# refuses to choose between them, and the patchelf step below may pick the
# old one. So start over whenever the install in "$1" was built from a commit
# other than "$2", or from one this script did not record. Downloads and
# extracted sources are kept: they are named after their archives.
reset_stale_folly_install() {
    local scratch_dir="$1" commit="$2" stamp built_from
    stamp="$(folly_commit_stamp "$scratch_dir")"
    built_from="$(cat "$stamp" 2>/dev/null || echo "an unrecorded commit")"
    if [ "$built_from" = "$commit" ]; then
        return 0
    fi
    rm -f "$stamp"
    if [ -d "$scratch_dir/installed" ] || [ -d "$scratch_dir/build" ]; then
        echo ">>> Removing the folly build from $built_from (now $commit)..."
        rm -rf "$scratch_dir/installed" "$scratch_dir/build"
    fi
}

# Written only once getdeps has finished, so an interrupted build is redone.
record_folly_install() {
    echo "$2" > "$(folly_commit_stamp "$1")"
}

# RocksDB's folly.mk patchelfs libglog.so to embed an rpath pointing at
# gflags, because folly's getdeps build links libglog -> libgflags but
# doesn't bake the lookup path in. Without this, ld.so cannot resolve
# libgflags when loading libglog at runtime, even if the user's binary has
# an rpath to libglog. glog installs through CMake's GNUInstallDirs, so its
# library may be in lib64. gflags 2.3.0 picks its own directory, lib unless
# LIB_SUFFIX is set, which getdeps does not do; the rpath names the directory
# that holds libgflags rather than assuming it. A warm rerun keeps the patched
# libglog, so an rpath already there is not added again. "$1" is the
# installed/ dir, and PATCHELF overrides the patchelf binary.
patch_glog_rpath() {
    local installed_dir="$1" patchelf="${PATCHELF:-patchelf}"
    local gflags_dir glog_dir glog_so gflags_so gflags_lib
    # Every lookup ends in `|| true`: under pipefail a failed `ls` would end
    # the script.
    gflags_dir="$(ls -d "$installed_dir/gflags-"* 2>/dev/null | head -1 || true)"
    glog_dir="$(ls -d "$installed_dir/glog-"* 2>/dev/null | head -1 || true)"
    if [ -z "$glog_dir" ] || [ -z "$gflags_dir" ]; then
        return 0
    fi
    glog_so="$(ls "$glog_dir"/lib*/libglog.so.*.*.* 2>/dev/null | head -1 || true)"
    if [ -z "$glog_so" ]; then
        echo "Warning: could not locate libglog shared object to patchelf." >&2
        return 0
    fi
    gflags_so="$(ls "$gflags_dir"/lib*/libgflags.so* 2>/dev/null | head -1 || true)"
    if [ -z "$gflags_so" ]; then
        echo "Warning: could not locate libgflags shared object for libglog's rpath." >&2
        return 0
    fi
    gflags_lib="$(dirname "$gflags_so")"
    case ":$("$patchelf" --print-rpath "$glog_so"):" in
        *":$gflags_lib:"*) return 0 ;;
    esac
    echo ">>> Patching $glog_so to find libgflags in $gflags_lib..."
    "$patchelf" --add-rpath "$gflags_lib" "$glog_so"
}

if [ "${BASH_SOURCE[0]}" != "$0" ]; then
    return 0
fi

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ROCKSDB_DIR="$REPO_ROOT/librocksdb-sys/rocksdb"
SCRATCH_DIR="${ROCKSDB_FOLLY_SCRATCH_DIR:-$REPO_ROOT/librocksdb-sys/folly-build}"

if [ ! -f "$ROCKSDB_DIR/folly.mk" ]; then
    echo "Error: $ROCKSDB_DIR does not look like a RocksDB checkout." >&2
    echo "Did you clone with --recursive? Try:" >&2
    echo "    git submodule update --init --recursive" >&2
    exit 1
fi

case "$(uname -s)" in
    Linux*) ;;
    *)
        echo "Error: the coroutines feature is only supported on Linux." >&2
        echo "Folly's build (getdeps.py) does not reliably support" >&2
        echo "$(uname -s) and RocksDB's coroutine code path is Linux-only" >&2
        echo "(needs io_uring)." >&2
        exit 1
        ;;
esac

for tool in git python3 patchelf perl wget; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Error: required tool '$tool' is not on PATH." >&2
        echo "Hint: on Debian/Ubuntu, install with:" >&2
        echo "    apt-get install -y git python3 patchelf perl wget" >&2
        exit 1
    fi
done

# Extract the pinned folly commit from RocksDB's folly.mk
FOLLY_COMMIT_HASH="$(grep -E '^FOLLY_COMMIT_HASH = ' "$ROCKSDB_DIR/folly.mk" \
                       | sed -E 's/^FOLLY_COMMIT_HASH = //')"
if [ -z "$FOLLY_COMMIT_HASH" ]; then
    echo "Error: could not parse FOLLY_COMMIT_HASH from folly.mk." >&2
    exit 1
fi

FOLLY_DIR="$ROCKSDB_DIR/third-party/folly"
mkdir -p "$ROCKSDB_DIR/third-party"
mkdir -p "$SCRATCH_DIR"
reset_stale_folly_install "$SCRATCH_DIR" "$FOLLY_COMMIT_HASH"

# Written below if we end up building liburing ourselves. Cleared first so a
# re-run on a warm scratch dir cannot leave a stale prefix behind.
LIBURING_PREFIX_FILE="$SCRATCH_DIR/liburing-prefix.txt"
rm -f "$LIBURING_PREFIX_FILE"

# The pinned folly commit needs liburing >= 2.15. folly's getdeps does not
# fetch liburing as a managed dep, so we must put a new enough one on the
# include/lib paths before invoking it.
#
# 2.15 is the first release carrying every io_uring UAPI symbol that
# `folly/io/async/IoUringZeroCopyBufferPool.cpp` expects the system headers to
# provide. RocksDB 11.8 moved FOLLY_COMMIT_HASH to a folly that stopped
# declaring those itself: the older pin defined `zcrx_ctrl`, `ZCRX_REG_IMPORT`
# and friends locally, and the current one assumes the UAPI has caught up.
# 2.13 added `liburing/io_uring/query.h` (`io_uring_query_hdr`,
# `IO_URING_QUERY_ZCRX`) and 2.15 added the zcrx control structs and
# `io_uring_zcrx_ifq_reg::rx_buf_len`.
#
# No distro packages 2.15 yet, so in practice this always builds from source.
# The check stays version-based rather than unconditional so it becomes a
# no-op once distros catch up.
LIBURING_MIN_MINOR=15
need_liburing_build=yes
if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists liburing; then
    sys_version="$(pkg-config --modversion liburing)"
    sys_major="${sys_version%%.*}"
    sys_rest="${sys_version#*.}"
    sys_minor="${sys_rest%%.*}"
    if [ "${sys_major:-0}" -gt 2 ] \
       || { [ "${sys_major:-0}" -eq 2 ] \
            && [ "${sys_minor:-0}" -ge "$LIBURING_MIN_MINOR" ]; }; then
        echo ">>> System liburing $sys_version is sufficient (need >= 2.$LIBURING_MIN_MINOR); skipping source build."
        need_liburing_build=no
    else
        echo ">>> System liburing $sys_version is too old (need >= 2.$LIBURING_MIN_MINOR)."
    fi
else
    echo ">>> liburing not found via pkg-config."
fi

if [ "$need_liburing_build" = "yes" ]; then
    if ! command -v make >/dev/null 2>&1 || ! command -v cc >/dev/null 2>&1; then
        echo "Error: liburing source build requires 'make' and a C compiler." >&2
        echo "Install them, or install liburing 2.$LIBURING_MIN_MINOR or newer." >&2
        exit 1
    fi
    liburing_version="2.15"
    liburing_prefix="$SCRATCH_DIR/liburing-$liburing_version"
    if [ ! -f "$liburing_prefix/lib/pkgconfig/liburing.pc" ]; then
        echo ">>> Building liburing $liburing_version from source..."
        liburing_src="$SCRATCH_DIR/liburing-src-$liburing_version"
        if [ ! -d "$liburing_src" ]; then
            git clone --quiet --depth 1 \
                --branch "liburing-$liburing_version" \
                https://github.com/axboe/liburing.git "$liburing_src"
        fi
        (
            cd "$liburing_src"
            ./configure --prefix="$liburing_prefix" >/dev/null
            make -j"$(nproc 2>/dev/null || echo 2)" >/dev/null
            make install >/dev/null
        )
    fi
    # Expose the freshly-built liburing to folly's CMake and to any subsequent
    # build (rust-rocksdb's `io-uring` feature uses pkg-config too).
    export PKG_CONFIG_PATH="$liburing_prefix/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
    export CPATH="$liburing_prefix/include:${CPATH:-}"
    export LIBRARY_PATH="$liburing_prefix/lib:${LIBRARY_PATH:-}"
    export LD_LIBRARY_PATH="$liburing_prefix/lib:${LD_LIBRARY_PATH:-}"
    # These exports die with this process, so record the prefix for callers
    # that build against folly later in a separate step. It lives in the
    # scratch dir, which CI caches alongside the folly install.
    echo "$liburing_prefix" > "$LIBURING_PREFIX_FILE"
fi

echo ">>> Cloning folly @ $FOLLY_COMMIT_HASH..."
if [ -d "$FOLLY_DIR/.git" ]; then
    (cd "$FOLLY_DIR" && git fetch --quiet origin)
else
    git clone --quiet https://github.com/facebook/folly.git "$FOLLY_DIR"
fi
(cd "$FOLLY_DIR" && git reset --hard --quiet "$FOLLY_COMMIT_HASH")

echo ">>> Applying upstream patches..."
# These match the three `perl -pi -e` invocations in RocksDB's folly.mk
# `checkout_folly` target. The first two let the upstream folly commit compile
# cleanly against a modern toolchain. The third points getdeps' libaio
# manifest at Debian's copy of the release archive, because Pagure was
# decommissioned and its URL now 404s; folly needs libaio on Linux and getdeps
# builds it from source. The pinned folly's manifest already carries the
# sha256 and subdir of that same archive, so only the URL needs rewriting.
# They are idempotent across re-runs.
perl -pi -e 's/(#include <atomic>)/$1\n#include <cstring>/ unless /#include <cstring>/' \
    "$FOLLY_DIR/folly/lang/Exception.h"
perl -pi -e 's/: environ/: (const char**)(environ)/ unless /\(const char\*\*\)\(environ\)/' \
    "$FOLLY_DIR/folly/Subprocess.cpp"
perl -pi -e 's|https://releases.pagure.org/libaio/libaio-0.3.113.tar.gz|https://deb.debian.org/debian/pool/main/liba/libaio/libaio_0.3.113.orig.tar.gz|' \
    "$FOLLY_DIR/build/fbcode_builder/manifests/libaio"

# getdeps pulls autoconf/automake/libtool from ftpmirror.gnu.org, which
# intermittently serves an empty archive. getdeps checks the sha256 and dies
# on the mismatch, but it only ever tries the one URL, so a single bad
# response fails the whole build. RocksDB ships a helper that fetches those
# few archives up front, tries several mirrors, and keeps verified copies in
# a cache dir. `make build_folly` runs it; we drive getdeps directly, so we
# have to run it ourselves. It only warns on failure, which leaves getdeps to
# fetch and report as before.
echo ">>> Pre-fetching mirror-flaky getdeps archives..."
python3 "$ROCKSDB_DIR/build_tools/getdeps_fallback_mirror.py" \
    "$SCRATCH_DIR/downloads" \
    "$SCRATCH_DIR/getdeps-cache" \
    "$FOLLY_DIR/build/fbcode_builder/manifests"

echo ">>> Building folly + dependencies into $SCRATCH_DIR..."
echo "    (allow 15-30 minutes on a cold cache)"
cd "$FOLLY_DIR"
GETDEPS_USE_WGET=1 \
CXXFLAGS=" -DHAVE_CXX11_ATOMIC " \
python3 build/fbcode_builder/getdeps.py \
    --scratch-path "$SCRATCH_DIR" \
    build --no-tests
record_folly_install "$SCRATCH_DIR" "$FOLLY_COMMIT_HASH"

# The commit is recorded before patching: if patchelf fails, a rerun keeps
# the build and only patches again, since patch_glog_rpath runs every time.
INSTALLED_DIR="$SCRATCH_DIR/installed"
patch_glog_rpath "$INSTALLED_DIR"

cat <<EOF

==============================================================
Folly and its dependencies are installed under:
    $INSTALLED_DIR

To build rust-rocksdb with the coroutines feature:
    export ROCKSDB_FOLLY_INSTALL_PATH="$INSTALLED_DIR"
    cargo build --release --features coroutines,io-uring
==============================================================
EOF
