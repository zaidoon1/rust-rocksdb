// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `scripts/build_folly.sh` rebuilding over an install from another folly
//! commit, and pointing libglog at libgflags.
//!
//! getdeps installs folly's dependencies as `installed/<name>-<hash>`. Before
//! the script cleared stale installs, rerunning it after a RocksDB upgrade
//! moved FOLLY_COMMIT_HASH left `<name>-<old>` beside `<name>-<new>`, and
//! `resolve_dep` in `librocksdb-sys/build.rs` panicked on the pair. A real
//! folly build takes half an hour, so these tests run the script's functions
//! on a fake scratch dir, with a fake `patchelf`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const OLD_COMMIT: &str = "1111111111111111111111111111111111111111";
const NEW_COMMIT: &str = "2222222222222222222222222222222222222222";

/// Sources the script and runs `commands` in bash with `$SCRATCH` set.
fn run_script_functions(scratch: &Path, commands: &str) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/build_folly.sh");
    let output = Command::new("bash")
        .arg("-c")
        // `$0` stays "bash": the script's sourced-or-run check compares it
        // with its own path.
        .arg(format!("set -euo pipefail; source \"$1\"; {commands}"))
        .arg("bash")
        .arg(&script)
        .env("SCRATCH", scratch)
        .output()
        .expect("bash runs");
    assert!(
        output.status.success(),
        "`{commands}` failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A scratch dir as a finished getdeps build of some commit leaves it.
fn scratch_dir(name: &str) -> TempDir {
    let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
    let scratch = dir.path();
    for dir in [
        "installed/folly/lib",
        "installed/glog-oldhash/lib",
        "build/glog-oldhash",
        "downloads",
        "extracted/glog-v0.6.0.tar.gz",
    ] {
        fs::create_dir_all(scratch.join(dir)).unwrap();
    }
    fs::write(scratch.join("downloads/glog-v0.6.0.tar.gz"), b"archive").unwrap();
    dir
}

fn exists(scratch: &Path, path: &str) -> bool {
    scratch.join(path).exists()
}

#[test]
fn an_install_from_another_folly_commit_is_cleared_before_building() {
    let dir = scratch_dir("_rust_rocksdb_folly_stale_install");
    let scratch = dir.path();
    run_script_functions(
        scratch,
        &format!("record_folly_install \"$SCRATCH\" {OLD_COMMIT}"),
    );

    run_script_functions(
        scratch,
        &format!("reset_stale_folly_install \"$SCRATCH\" {NEW_COMMIT}"),
    );

    // getdeps would install glog-newhash next to glog-oldhash otherwise.
    assert!(!exists(scratch, "installed"), "stale installs removed");
    assert!(!exists(scratch, "build"), "stale build dirs removed");
    assert!(
        !exists(scratch, "folly-commit-hash.txt"),
        "no commit recorded until the new build finishes"
    );
    assert!(exists(scratch, "downloads/glog-v0.6.0.tar.gz"));
    assert!(exists(scratch, "extracted/glog-v0.6.0.tar.gz"));
}

#[test]
fn an_install_whose_commit_was_never_recorded_is_cleared() {
    // Every install made before the script recorded commits looks like this.
    let dir = scratch_dir("_rust_rocksdb_folly_unrecorded_install");
    let scratch = dir.path();

    run_script_functions(
        scratch,
        &format!("reset_stale_folly_install \"$SCRATCH\" {NEW_COMMIT}"),
    );

    assert!(!exists(scratch, "installed"));
    assert!(!exists(scratch, "build"));
    assert!(exists(scratch, "downloads/glog-v0.6.0.tar.gz"));
}

#[test]
fn an_install_from_the_same_commit_is_kept() {
    // A warm rerun must stay a near no-op.
    let dir = scratch_dir("_rust_rocksdb_folly_current_install");
    let scratch = dir.path();
    run_script_functions(
        scratch,
        &format!("record_folly_install \"$SCRATCH\" {NEW_COMMIT}"),
    );

    run_script_functions(
        scratch,
        &format!("reset_stale_folly_install \"$SCRATCH\" {NEW_COMMIT}"),
    );

    assert!(exists(scratch, "installed/glog-oldhash/lib"));
    assert!(exists(scratch, "build/glog-oldhash"));
    assert_eq!(
        fs::read_to_string(scratch.join("folly-commit-hash.txt")).unwrap(),
        format!("{NEW_COMMIT}\n")
    );
}

#[test]
fn sourcing_the_script_does_not_start_a_build() {
    // The tests above rely on this: sourced, the script only defines its
    // functions. Run directly on macOS, it would refuse to build at all.
    let dir = scratch_dir("_rust_rocksdb_folly_sourced");
    let scratch = dir.path();
    run_script_functions(scratch, "declare -F reset_stale_folly_install >/dev/null");
    assert!(exists(scratch, "installed/glog-oldhash/lib"));
}

/// A `patchelf` that logs each call to `$SCRATCH/patchelf.log` and keeps each
/// file's rpath in `<file>.rpath`.
const FAKE_PATCHELF: &str = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$SCRATCH/patchelf.log"
case "$1" in
    --print-rpath) cat "$2.rpath" 2>/dev/null || true ;;
    --add-rpath)
        old="$(cat "$3.rpath" 2>/dev/null || true)"
        echo "${old:+$old:}$2" > "$3.rpath" ;;
    *) exit 1 ;;
esac
"#;

/// A scratch dir whose install holds glog and gflags, each in `libdir`.
fn glog_and_gflags_in(name: &str, libdir: &str) -> TempDir {
    let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
    let scratch = dir.path();
    for (package, library) in [
        ("glog-abc", "libglog.so.0.6.0"),
        ("gflags-def", "libgflags.so.2.2"),
    ] {
        let lib = scratch.join("installed").join(package).join(libdir);
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join(library), b"ELF").unwrap();
    }
    let patchelf = scratch.join("patchelf");
    fs::write(&patchelf, FAKE_PATCHELF).unwrap();
    fs::set_permissions(&patchelf, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

const PATCH_GLOG: &str = "PATCHELF=\"$SCRATCH/patchelf\" patch_glog_rpath \"$SCRATCH/installed\"";

fn rpath_of_glog(scratch: &Path, libdir: &str) -> String {
    fs::read_to_string(
        scratch
            .join("installed/glog-abc")
            .join(libdir)
            .join("libglog.so.0.6.0.rpath"),
    )
    .unwrap_or_default()
}

#[test]
fn glog_finds_gflags_in_lib_or_lib64() {
    // glog's GNUInstallDirs can choose lib64. gflags 2.3.0 installs to lib
    // under getdeps, but the rpath follows the library wherever it is.
    for libdir in ["lib", "lib64"] {
        let dir = glog_and_gflags_in("_rust_rocksdb_folly_glog_rpath", libdir);
        let scratch = dir.path();
        run_script_functions(scratch, PATCH_GLOG);
        let gflags_lib = scratch.join("installed/gflags-def").join(libdir);
        assert_eq!(
            rpath_of_glog(scratch, libdir),
            format!("{}\n", gflags_lib.display()),
            "libglog's rpath, both in {libdir}"
        );
    }
}

#[test]
fn rerunning_does_not_repeat_the_glog_rpath() {
    // A warm rerun keeps getdeps' patched libglog, so patching it again would
    // stack a second copy of the same entry.
    let dir = glog_and_gflags_in("_rust_rocksdb_folly_glog_rerun", "lib");
    let scratch = dir.path();
    run_script_functions(scratch, PATCH_GLOG);
    run_script_functions(scratch, PATCH_GLOG);
    let gflags_lib = scratch.join("installed/gflags-def/lib");
    assert_eq!(
        rpath_of_glog(scratch, "lib"),
        format!("{}\n", gflags_lib.display())
    );
}

#[test]
fn an_install_without_glog_or_gflags_is_left_alone() {
    // The script runs under `set -euo pipefail`, where a failed `ls` in a
    // pipeline would end it after a finished build.
    for missing in ["glog-abc", "gflags-def"] {
        let dir = glog_and_gflags_in("_rust_rocksdb_folly_glog_missing", "lib");
        let scratch = dir.path();
        fs::remove_dir_all(scratch.join("installed").join(missing)).unwrap();
        run_script_functions(scratch, PATCH_GLOG);
        assert!(
            !exists(scratch, "patchelf.log"),
            "patchelf ran without {missing}"
        );
    }
}
