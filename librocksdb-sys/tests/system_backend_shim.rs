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
//! TransactionDB batched MultiGet functions that 11.14 added. A probe built
//! with the same command checks that the shim's catches see what a C API
//! function throws.

#[path = "../build_support/msvc_eh.rs"]
mod msvc_eh;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

/// The two C functions 11.14 added that the system shim calls.
const TXN_BATCHED_MULTI_GET: &str = "rocksdb_transactiondb_batched_multi_get_cf";

fn vendored_include() -> PathBuf {
    Path::new(MANIFEST_DIR).join("rocksdb/include")
}

/// The command a system build compiles the shim with, as build.rs recorded
/// it: `CXX` with any wrapper, `CXXFLAGS`, the target's flags,
/// `ROCKSDB_CXX_STD`, the shim's defines, and the variables cc sets for the
/// compiler, such as cl.exe's `INCLUDE`.
struct ShimCompiler {
    program: String,
    /// The compiler, which `program` is too unless it is a wrapper.
    #[cfg_attr(
        not(target_env = "msvc"),
        expect(dead_code, reason = "only the MSVC tests tell cl.exe apart")
    )]
    compiler: String,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    /// Variables to leave out of the compiler's environment.
    unset: Vec<&'static str>,
}

impl ShimCompiler {
    fn recorded() -> Self {
        let recorded = fs::read_to_string(env!("RUST_ROCKSDB_SYSTEM_SHIM_COMPILER")).unwrap();
        let mut program = None;
        let mut compiler = None;
        let mut args = Vec::new();
        let mut envs = Vec::new();
        for line in recorded.lines() {
            let parsed = line.split_once('\t').and_then(|(kind, rest)| match kind {
                "program" => {
                    program = Some(rest.to_owned());
                    Some(())
                }
                "compiler" => {
                    compiler = Some(rest.to_owned());
                    Some(())
                }
                "arg" => {
                    args.push(rest.to_owned());
                    Some(())
                }
                "env" => {
                    let (key, value) = rest.split_once('\t')?;
                    envs.push((key.to_owned(), value.to_owned()));
                    Some(())
                }
                _ => None,
            });
            assert!(
                parsed.is_some(),
                "unexpected line in the recorded shim command: {line:?}"
            );
        }
        Self {
            program: program
                .expect("build.rs could not resolve a C++ compiler for the system shim"),
            compiler: compiler.expect("build.rs recorded no compiler behind the program"),
            args,
            envs,
            unset: Vec::new(),
        }
    }

    /// Runs the recorded command with `extra` after its arguments, in `dir`,
    /// returning the compiler's diagnostics on failure.
    fn run(&self, dir: &Path, extra: &[OsString]) -> Result<(), String> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .args(extra)
            .envs(self.envs.iter().map(|(key, value)| (key, value)))
            .current_dir(dir);
        for key in &self.unset {
            command.env_remove(key);
        }
        let output = command
            .output()
            .unwrap_or_else(|e| panic!("could not run {command:?}: {e}"));
        if output.status.success() {
            Ok(())
        } else {
            // cl.exe prints its diagnostics on stdout.
            Err(format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }

    /// Compiles the shim, checking syntax only, against `include`.
    fn check_shim(&self, include: &Path) -> Result<(), String> {
        let syntax_only = if cfg!(target_env = "msvc") {
            "-Zs"
        } else {
            "-fsyntax-only"
        };
        self.run(
            Path::new(MANIFEST_DIR),
            &[
                syntax_only.into(),
                "-I".into(),
                Path::new(MANIFEST_DIR).join("c-api-extensions").into(),
                "-I".into(),
                include.into(),
                Path::new(MANIFEST_DIR)
                    .join("c-api-extensions/c_api_extensions.cc")
                    .into(),
            ],
        )
    }
}

/// A new directory under the test target's scratch space.
fn scratch_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("system-shim-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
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
    let include = scratch_dir("11.13").join("include");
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
    if let Err(diagnostics) = ShimCompiler::recorded().check_shim(&vendored_include()) {
        panic!("the system backend shim does not compile:\n{diagnostics}");
    }
}

#[test]
fn system_shim_compiles_against_headers_older_than_11_14() {
    let include = headers_without_txn_batched_multi_get();
    let result = ShimCompiler::recorded().check_shim(&include);
    let _ = fs::remove_dir_all(include.parent().unwrap());
    if let Err(diagnostics) = result {
        panic!(
            "the system backend shim needs a RocksDB 11.14 C API to compile, \
             so rust-librocksdb-sys no longer builds against older system \
             RocksDB:\n{diagnostics}"
        );
    }
}

/// Throws out of an `extern "C"` function, as c.cc's functions throw what
/// RocksDB throws.
const PROBE_THROWS: &str = r#"
extern "C" void rust_rocksdb_probe_throw() { throw 7; }
"#;

/// Catches that throw with a destructor in a frame between, as the shim's
/// catches do around its C API object guards. The exit code says what went
/// wrong: 2 for a destructor that did not run. A catch that never sees the
/// exception ends the program in `std::terminate`.
const PROBE_CATCHES: &str = r#"
extern "C" void rust_rocksdb_probe_throw();

static int destroyed = 0;

struct Guard {
  ~Guard() { ++destroyed; }
};

#ifdef _MSC_VER
__declspec(noinline)
#else
__attribute__((noinline))
#endif
static void call_with_guard() {
  Guard guard;
  rust_rocksdb_probe_throw();
}

int main() {
  try {
    call_with_guard();
  } catch (int) {
    return destroyed == 1 ? 0 : 2;
  }
  return 1;
}
"#;

/// What became of the unwinding probe.
enum Probe {
    /// The compiler rejected it, as clang-cl does without `/EH`.
    DidNotBuild(String),
    Ran(ExitStatus),
}

/// Builds the probe with `compiler` and runs it.
fn run_unwinding_probe(compiler: &ShimCompiler) -> Probe {
    let dir = scratch_dir("unwind-probe");
    fs::write(dir.join("throws.cc"), PROBE_THROWS).unwrap();
    fs::write(dir.join("catches.cc"), PROBE_CATCHES).unwrap();
    let exe = dir.join(format!("probe{}", std::env::consts::EXE_SUFFIX));
    let mut extra: Vec<OsString> = vec!["catches.cc".into(), "throws.cc".into()];
    if cfg!(target_env = "msvc") {
        let mut output = OsString::from("-Fe");
        output.push(&exe);
        extra.push(output);
    } else {
        extra.extend(["-o".into(), exe.clone().into()]);
    }
    // Link the probe the way rustc linked this test. With `crt-static`, the
    // default on musl, the test binary needs no dynamic loader, but a cross
    // g++ links dynamically against the target's loader, which the machine
    // running the test may not have. Exec then fails with ENOENT. On MSVC,
    // `crt-static` picks the CRT instead, and cl.exe has no `-static`.
    if cfg!(target_feature = "crt-static") && !cfg!(target_env = "msvc") {
        extra.push("-static".into());
    }
    let probe = match compiler.run(&dir, &extra) {
        Ok(()) => Probe::Ran(Command::new(&exe).status().unwrap()),
        Err(diagnostics) => Probe::DidNotBuild(diagnostics),
    };
    let _ = fs::remove_dir_all(&dir);
    probe
}

/// Before build.rs passed `-EHs` on MSVC, cl.exe built the shim without
/// unwinding, which this probe sees as exit code 2, and clang-cl did not build
/// it at all. Under `-EHsc` clang-cl compiles the catch out. Elsewhere C++
/// exceptions are on by default and this passes either way.
#[test]
fn system_shim_flags_catch_an_exception_thrown_through_a_c_function() {
    match run_unwinding_probe(&ShimCompiler::recorded()) {
        Probe::DidNotBuild(diagnostics) => {
            panic!("could not build the unwinding probe:\n{diagnostics}")
        }
        Probe::Ran(status) if status.success() => {}
        Probe::Ran(status) if status.code() == Some(2) => panic!(
            "the shim's flags catch a C++ exception but skip the destructors \
             it unwinds through, so the shim leaks what its guards hold"
        ),
        Probe::Ran(status) => panic!(
            "the shim's flags let a C++ exception thrown through an \
             `extern \"C\"` function escape its catch ({status})"
        ),
    }
}

/// The flags build.rs compiled the shim with before it added `-EHs`: the
/// recorded command without it. Without any other exception option either,
/// such as one from `CXXFLAGS`, `CL` or `_CL_`, which would undo the change.
#[cfg(target_env = "msvc")]
fn compiler_without_unwinding() -> ShimCompiler {
    use msvc_eh::ExceptionModel;

    let mut compiler = ShimCompiler::recorded();
    assert!(
        compiler.args.iter().any(|arg| arg == "-EHs"),
        "build.rs no longer passes -EHs for the system shim"
    );
    compiler
        .args
        .retain(|arg| !ExceptionModel::is_exception_option(arg));
    compiler.unset = vec!["CL", "_CL_"];
    assert_eq!(
        ExceptionModel::of_args(compiler.args.iter().map(String::as_str)),
        ExceptionModel::default(),
    );
    compiler
}

/// The bug `-EHs` fixes, reproduced with the flags from before it.
#[cfg(target_env = "msvc")]
#[test]
fn without_eh_s_msvc_skips_the_destructors_a_throw_unwinds_through() {
    let compiler = compiler_without_unwinding();
    // cl.exe builds the probe anyway, and only running it shows the bug.
    // clang-cl rejects `try` instead.
    // `compiler`, not `program`, which can be a wrapper such as sccache.
    let cl_exe = Path::new(&compiler.compiler)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cl"));
    match run_unwinding_probe(&compiler) {
        Probe::DidNotBuild(diagnostics) => assert!(
            !cl_exe,
            "cl.exe did not build the probe without -EHs:\n{diagnostics}"
        ),
        Probe::Ran(status) => assert_eq!(
            status.code(),
            Some(2),
            "without -EHs the probe should catch the exception and skip the \
             guard's destructor"
        ),
    }
}

/// The shim refuses to compile without unwinding, whatever flags it is given,
/// rather than build with the bug above.
#[cfg(target_env = "msvc")]
#[test]
fn system_shim_refuses_to_compile_without_unwinding() {
    match compiler_without_unwinding().check_shim(&vendored_include()) {
        Ok(()) => panic!("the system shim compiled without exception unwinding"),
        Err(diagnostics) => assert!(
            diagnostics.contains("needs C++ exception unwinding"),
            "the system shim failed to compile, but not on its unwinding \
             check:\n{diagnostics}"
        ),
    }
}

/// cc puts `CXXFLAGS` after build.rs's `-EHs`, so a `/EHsc` there turns `c`
/// back on, and `_CPPUNWIND` stays defined, so the shim's own check passes.
/// Only build.rs's reading of the options, which it makes on the same
/// command before it compiles the shim for a system RocksDB, refuses it.
#[cfg(target_env = "msvc")]
#[test]
fn eh_sc_after_the_shims_flags_passes_the_shims_check_but_not_build_rs() {
    use msvc_eh::ExceptionModel;

    let catches = |compiler: &ShimCompiler| {
        let (cl, cl_after) = (std::env::var("CL").ok(), std::env::var("_CL_").ok());
        ExceptionModel::of_run(
            cl.as_deref(),
            compiler.args.iter().map(String::as_str),
            cl_after.as_deref(),
        )
        .catches_throws_from_c_functions()
    };
    let mut compiler = ShimCompiler::recorded();
    assert!(
        catches(&compiler),
        "build.rs would refuse to compile the shim with {:?}",
        compiler.args
    );
    compiler.args.push("/EHsc".into());
    assert!(!catches(&compiler));
    if let Err(diagnostics) = compiler.check_shim(&vendored_include()) {
        panic!("the system shim did not compile under -EHs then /EHsc:\n{diagnostics}");
    }
}
