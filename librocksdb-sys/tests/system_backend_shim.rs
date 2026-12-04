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

//! `c_api_extensions.cc` as `RUST_ROCKSDB_SYSTEM_BACKEND` builds it.
//!
//! No CI job links a system RocksDB, so without this the system half of the
//! shim is never compiled. It is checked against the vendored headers and
//! against copies made to look like RocksDB 11.13, which lacks the
//! TransactionDB batched MultiGet functions that 11.14 added.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

/// The two C functions 11.14 added that the system shim calls.
const TXN_BATCHED_MULTI_GET: &str = "rocksdb_transactiondb_batched_multi_get_cf";

fn vendored_include() -> PathBuf {
    Path::new(MANIFEST_DIR).join("rocksdb/include")
}

/// Compiles the shim with `-fsyntax-only` against `include`, returning the
/// compiler's diagnostics on failure.
fn check_system_shim(include: &Path) -> Result<(), String> {
    let cxx = std::env::var("CXX").unwrap_or_else(|_| "c++".to_owned());
    let output = Command::new(&cxx)
        .args(["-std=c++20", "-fsyntax-only", "-include", "cstdint"])
        .args(["-DNDEBUG", "-DRUST_ROCKSDB_SYSTEM_BACKEND"])
        .arg("-I")
        .arg(Path::new(MANIFEST_DIR).join("c-api-extensions"))
        .arg("-I")
        .arg(include)
        .arg(Path::new(MANIFEST_DIR).join("c-api-extensions/c_api_extensions.cc"))
        .output()
        .unwrap_or_else(|e| panic!("could not run `{cxx}`: {e}"));
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// Copies the contents but not the permissions: CI makes the source tree
/// read-only, and `fs::copy` would carry that over to files this test edits.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::write(target, fs::read(entry.path()).unwrap()).unwrap();
        }
    }
}

/// A copy of the vendored headers that reports 11.13 and declares neither
/// TransactionDB batched MultiGet function, as the real 11.13 headers do.
fn headers_without_txn_batched_multi_get() -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("system-shim-11.13-{}", uuid::Uuid::new_v4()));
    let include = root.join("include");
    copy_dir(&vendored_include(), &include);

    let version_h = include.join("rocksdb/version.h");
    let version = fs::read_to_string(&version_h).unwrap();
    let minor = version
        .lines()
        .find(|line| line.starts_with("#define ROCKSDB_MINOR "))
        .expect("version.h defines ROCKSDB_MINOR");
    fs::write(
        &version_h,
        version.replace(minor, "#define ROCKSDB_MINOR 13"),
    )
    .unwrap();

    // Renaming rather than deleting the declarations leaves c.h well formed
    // and every call to the real names undeclared.
    let c_h = include.join("rocksdb/c.h");
    let declarations = fs::read_to_string(&c_h).unwrap();
    assert!(declarations.contains(TXN_BATCHED_MULTI_GET));
    fs::write(
        &c_h,
        declarations.replace(
            TXN_BATCHED_MULTI_GET,
            "rust_rocksdb_test_absent_before_11_14",
        ),
    )
    .unwrap();
    include
}

#[test]
fn system_shim_compiles_against_the_vendored_headers() {
    if let Err(diagnostics) = check_system_shim(&vendored_include()) {
        panic!("the system backend shim does not compile:\n{diagnostics}");
    }
}

#[test]
fn system_shim_compiles_against_headers_older_than_11_14() {
    let include = headers_without_txn_batched_multi_get();
    let result = check_system_shim(&include);
    let _ = fs::remove_dir_all(include.parent().unwrap());
    if let Err(diagnostics) = result {
        panic!(
            "the system backend shim needs a RocksDB 11.14 C API to compile, \
             so rust-librocksdb-sys no longer builds against older system \
             RocksDB:\n{diagnostics}"
        );
    }
}
