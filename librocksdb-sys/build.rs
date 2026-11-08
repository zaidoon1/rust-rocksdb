//! `librocksdb-sys` build script.
//!
//! High-level flow:
//!
//! 1. Read target info from `CARGO_CFG_*` env vars (typed in [`Target`]).
//! 2. Pick a [`Backend`] (vendored sources or prebuilt system library)
//!    based on env vars; see [`Backend::resolve`] for the precedence rules.
//! 3. Build vendored, or emit the system link directives.
//! 4. Link the platform runtime libs RocksDB needs regardless of backend
//!    (Windows rpcrt4/shlwapi, riscv64 libatomic, the C++ stdlib).
//! 5. Resolve `snappy` the same way if the `snappy` feature is on.
//! 6. Run `bindgen` against the *chosen* backend's headers so the
//!    generated FFI cannot drift from the linked library.
//! 7. Emit `cargo::metadata=` entries for downstream crates.
//!
//! See the project README for the full list of environment variables.
//! Every variable that can influence the build is registered with
//! `cargo::rerun-if-env-changed=` at the top of [`main`].

use std::env;
use std::path::{Path, PathBuf};

#[path = "build_support/msvc_eh.rs"]
mod msvc_eh;
#[path = "build_support/x86.rs"]
mod x86;

// =========================================================================
// Constants
// =========================================================================

/// On these platforms `jemalloc-sys` uses a prefixed jemalloc that cannot be
/// linked together with RocksDB's own usage of jemalloc symbols. This matches
/// the upstream jemalloc list for targets that do not support unprefixed malloc.
/// See <https://github.com/tikv/jemallocator/blob/0.7.0/jemalloc-sys/src/env.rs#L15-L25>.
/// Additionally, FreeBSD comes with jemalloc out of the box, so we don't
/// need to recompile it.
const NO_JEMALLOC_TARGETS: &[&str] = &["android", "dragonfly", "apple", "freebsd"];

/// Default C++ standard used to build RocksDB. Can be overridden with
/// `ROCKSDB_CXX_STD`.
const DEFAULT_CXX_STD: &str = "c++20";

// =========================================================================
// Target info
// =========================================================================

/// Snapshot of the **target** platform (NOT the host). Always read from
/// `CARGO_CFG_TARGET_*` env vars, never from `#[cfg(target_os=...)]`
/// attributes — those reflect the host machine where the build script
/// runs, which is wrong when cross-compiling.
struct Target {
    /// Full target triple, e.g. `x86_64-unknown-linux-gnu`.
    triple: String,
    /// e.g. `linux`, `macos`, `windows`, `ios`, `android`, `freebsd`.
    os: String,
    /// e.g. `x86_64`, `aarch64`, `riscv64`.
    arch: String,
    /// e.g. `unknown`, `pc`, `apple`.
    vendor: String,
    /// e.g. `gnu`, `musl`, `msvc`, or empty.
    env_abi: String,
    /// 32 or 64.
    pointer_width: u32,
    /// `little` or `big`.
    endian: String,
    /// Target features enabled at build time, e.g. `sse4.2`, `avx2`, `crc`.
    features: Vec<String>,
    /// Argument to `-Ctarget-cpu=`, if set in `RUSTFLAGS`.
    rust_target_cpu: Option<String>,
}

impl Target {
    fn from_env() -> Self {
        let features = env::var("CARGO_CFG_TARGET_FEATURE")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();

        Self {
            triple: env::var("TARGET").expect("TARGET is always set by Cargo"),
            os: env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS"),
            arch: env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH"),
            vendor: env::var("CARGO_CFG_TARGET_VENDOR").expect("CARGO_CFG_TARGET_VENDOR"),
            env_abi: env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default(),
            pointer_width: env::var("CARGO_CFG_TARGET_POINTER_WIDTH")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(64),
            endian: env::var("CARGO_CFG_TARGET_ENDIAN").expect("CARGO_CFG_TARGET_ENDIAN"),
            features,
            rust_target_cpu: parse_rust_target_cpu(),
        }
    }

    fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }

    fn is_msvc(&self) -> bool {
        self.env_abi == "msvc"
    }
}

/// Parse the `target-cpu` option from `CARGO_ENCODED_RUSTFLAGS`, if present.
fn parse_rust_target_cpu() -> Option<String> {
    const TARGET_CPU: &str = "target-cpu";
    // use rustflags since parsing is annoying
    // e.g. "-Ctarget-cpu=native" and "-C target-cpu=native" are equivalent
    rustflags::from_env().find_map(|flag| match flag {
        rustflags::Flag::Codegen { opt, value } if opt == TARGET_CPU => value,
        _ => None,
    })
}

// =========================================================================
// Backend resolution
// =========================================================================

/// Which RocksDB build path was chosen, plus the include director(ies)
/// that downstream stages (bindgen, downstream crates) should use.
enum Backend {
    /// Build RocksDB from the bundled `rocksdb/` submodule sources.
    Vendored { include: PathBuf },
    /// Link against an already-built RocksDB. The build script has already
    /// emitted the `cargo::rustc-link-*` directives; `includes` is the set
    /// of header directories for bindgen to scan. Empty means we couldn't
    /// determine one — [`bindings::generate`] panics with a helpful error
    /// in that case rather than silently misbinding.
    System { includes: Vec<PathBuf> },
}

impl Backend {
    /// Decide the backend and emit any needed link directives for the
    /// system path. Vendored compilation is deferred to [`vendor::build`].
    fn resolve(target: &Target) -> Self {
        // Highest priority: explicit "force compile" override.
        if env_truthy("ROCKSDB_COMPILE") {
            return Backend::Vendored {
                include: vendored_include(),
            };
        }

        // Opt-in pkg-config probe.
        if env_truthy("ROCKSDB_USE_PKG_CONFIG") {
            return system::probe_pkg_config();
        }

        // Explicit lib-dir override.
        if env::var_os("ROCKSDB_LIB_DIR").is_some() {
            return system::from_lib_dir_env();
        }

        // Fall through to the system library at the
        // platform's conventional location.
        if target.os == "freebsd" {
            return system::from_freebsd_defaults();
        }

        // Default: build vendored.
        Backend::Vendored {
            include: vendored_include(),
        }
    }

    /// All include directories for this backend. Bindgen passes each as
    /// `-I<path>` so headers split across multiple roots (rare but happens
    /// with chained pkg-config deps) are all visible. Downstream metadata
    /// emission (`emit_metadata`) takes the first one as the canonical
    /// `DEP_ROCKSDB_INCLUDE` path.
    ///
    /// Empty slice means the backend couldn't determine a header location;
    /// `bindings::generate` is responsible for panicking with an
    /// actionable error in that case.
    fn all_includes(&self) -> &[PathBuf] {
        match self {
            Backend::Vendored { include } => std::slice::from_ref(include),
            Backend::System { includes } => includes,
        }
    }
}

// =========================================================================
// Main
// =========================================================================

fn main() {
    rerun_if_env_changed(&[
        // RocksDB
        "ROCKSDB_COMPILE",
        "ROCKSDB_LIB_DIR",
        "ROCKSDB_STATIC",
        "ROCKSDB_INCLUDE_DIR",
        "ROCKSDB_USE_PKG_CONFIG",
        "ROCKSDB_CXX_STD",
        "ROCKSDB_NATIVE_DEBUG",
        // Snappy
        "SNAPPY_COMPILE",
        "SNAPPY_LIB_DIR",
        "SNAPPY_STATIC",
        // Compiler
        "CC",
        "CXX",
        "CFLAGS",
        "CXXFLAGS",
        "CXXSTDLIB",
        // Options cl.exe and clang-cl read before and after their command line.
        "CL",
        "_CL_",
        "CARGO_ENCODED_RUSTFLAGS",
        // Bindgen
        "BINDGEN_EXTRA_CLANG_ARGS",
        // pkg-config
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "PKG_CONFIG_ALL_STATIC",
        "PKG_CONFIG_ALLOW_CROSS",
        "PKG_CONFIG_SYSROOT_DIR",
        // Compression-sys upstream metadata. These are set by cargo via the
        // `links` mechanism, but cargo does NOT automatically register them
        // for rerun tracking — we must do that ourselves or the build will
        // silently use stale paths after an upstream sys-crate bumps.
        "DEP_LZ4_INCLUDE",
        "DEP_ZSTD_INCLUDE",
        "DEP_Z_INCLUDE",
        "DEP_BZIP2_INCLUDE",
        "DEP_JEMALLOC_ROOT",
        // coroutines
        "ROCKSDB_FOLLY_INSTALL_PATH",
        // Set by docs.rs; skips the C++ compile. See `docs_rs_build`.
        "DOCS_RS",
    ]);

    let target = Target::from_env();

    #[cfg(feature = "coroutines")]
    coroutines::validate_target(&target);

    let backend = Backend::resolve(&target);

    // Re-run build.rs if the local C-API extensions change. The
    // extensions are a small handful of files outside the submodule
    // (see librocksdb-sys/c-api-extensions/) compiled and linked into
    // every build, vendored or system. There's no patch application
    // step: the extensions just add new symbols additively.
    println!("cargo::rerun-if-changed=c-api-extensions/");

    match &backend {
        // docs.rs builds every release in a sandbox with a 15 minute rustdoc
        // budget and no network. Compiling RocksDB there is both the slowest
        // thing in the build and pointless: rustdoc never links, it only needs
        // `bindings.rs` to exist so the crate's items resolve. Skip the C++ and
        // let `bindings::generate` below run bindgen over `rocksdb/include`,
        // which is seconds.
        //
        // A docs.rs failure is only visible after publishing, and cannot be
        // fixed without a new version, so this is worth the branch.
        Backend::Vendored { .. } if docs_rs_build() => {
            ensure_submodule_present("rocksdb");
        }
        Backend::Vendored { .. } => {
            println!("cargo::rerun-if-changed=rocksdb/");
            ensure_submodule_present("rocksdb");
            vendor::build(&target);
        }
        Backend::System { .. } => {
            // Link directives already emitted by `Backend::resolve`.
            // We still need to link the C++ stdlib explicitly because
            // there's no `cc::Build` to do it for us.
            cpp_link_stdlib(&target);
            // The C-API extensions are not part of the user's installed
            // librocksdb, so we compile them ourselves and link the
            // resulting tiny static archive into the final binary
            // alongside the system rocksdb.
            extensions::build_for_system_backend(&target, &backend);
        }
    }

    // Platform runtime libs needed regardless of backend.
    apply_platform_runtime_libs(&target);

    #[cfg(feature = "coroutines")]
    {
        coroutines::warn_if_system_backend(&backend);
        coroutines::link();
    }

    // Same reasoning as the docs.rs arm above: snappy is another C++ compile
    // that rustdoc has no use for.
    if cfg!(feature = "snappy") && !docs_rs_build() {
        snappy::ensure(&target, &backend);
    }

    bindings::generate(&backend);

    if !docs_rs_build() {
        extensions::record_system_backend_compiler(&target);
    }

    emit_metadata(&backend);
}

/// Link platform-specific runtime libs that RocksDB needs whether built
/// vendored or linked from the system.
fn apply_platform_runtime_libs(target: &Target) {
    if target.os == "windows" {
        // RocksDB's port_win uses RPC + path-string APIs.
        println!("cargo::rustc-link-lib=dylib=rpcrt4");
        println!("cargo::rustc-link-lib=dylib=shlwapi");
    }

    // RISC-V has no sub-word load-reserved/store-conditional, so GCC lowers
    // the `compare_exchange_strong` on `db/write_thread.h`'s
    // `std::atomic<uint8_t> state` to a `__atomic_compare_exchange_1` call
    // into libatomic. Upstream's CMake probe only tests
    // `std::atomic<uint64_t>`, which is lock-free on rv64gc, so it misses this
    // and links nothing.
    //
    // Kept unconditional, which is what HEAD did. Narrowing it by libc or by
    // compiler both guess wrong somewhere: GCC without `-minline-atomics` needs
    // the library, current GCC and clang inline the sub-word CAS and do not. The
    // failure this avoids is an undefined symbol at link; the failure it can
    // cause is a missing libatomic on a minimal riscv64 sysroot. Upstream has
    // the same open question at `CMakeLists.txt` ("TODO: Check if -latomic
    // exists").
    if target.arch == "riscv64" {
        println!("cargo::rustc-link-lib=atomic");
    }
}

/// Emit the platform-appropriate C++ standard library link. Called on
/// the system-link path; the vendored path lets `cc::Build` link the C++
/// stdlib automatically as part of `compile()`.
fn cpp_link_stdlib(target: &Target) {
    if let Ok(stdlib) = env::var("CXXSTDLIB") {
        if !stdlib.is_empty() {
            println!("cargo::rustc-link-lib=dylib={stdlib}");
        }
        return;
    }
    match target.os.as_str() {
        // Apple platforms, the BSDs, and Android (NDK r18+, 2018) all
        // default to libc++.
        "macos" | "ios" | "tvos" | "watchos" | "freebsd" | "openbsd" | "android" => {
            println!("cargo::rustc-link-lib=dylib=c++");
        }
        "aix" => {
            println!("cargo::rustc-link-lib=dylib=c++");
            println!("cargo::rustc-link-lib=dylib=c++abi");
        }
        "linux" | "netbsd" | "dragonfly" => {
            println!("cargo::rustc-link-lib=dylib=stdc++");
        }
        // Windows-MSVC links the CRT automatically.
        _ => {}
    }
}

/// Emit `cargo::metadata=` entries for downstream build scripts.
///
/// Cargo's `links = "rocksdb"` mechanism re-exposes each `KEY=VALUE`
/// emitted here to dependent crates as `DEP_ROCKSDB_<KEY>=VALUE`.
///
/// Keys emitted (mirroring `libz-sys`, `openssl-sys`, etc. where there
/// is a shared convention):
///
/// - `include` — path to the RocksDB headers. A single path, even when
///   bindgen sees multiple via pkg-config; downstream crates needing
///   the full set should probe pkg-config themselves.
/// - `root` — `OUT_DIR` of this crate.
/// - `link-target` — name of the linked library (always `rocksdb`).
///   Project-local key; equivalently readable as `CARGO_MANIFEST_LINKS`.
/// - `cargo_manifest_dir` — manifest dir of this crate.
/// - `out_dir` — alias for `root`.
fn emit_metadata(backend: &Backend) {
    if let Some(inc) = backend.all_includes().first() {
        println!("cargo::metadata=include={}", inc.display());
    }
    println!("cargo::metadata=root={}", out_dir().display());
    println!("cargo::metadata=link-target=rocksdb");
    println!(
        "cargo::metadata=cargo_manifest_dir={}",
        manifest_dir().display()
    );
    println!("cargo::metadata=out_dir={}", out_dir().display());
}

/// Keep Cargo's default development and test settings from generating large
/// native debug artifacts.
fn apply_native_dev_defaults(config: &mut cc::Build) {
    if env_truthy("ROCKSDB_NATIVE_DEBUG") || sanitizer_enabled() {
        return;
    }

    let profile = env::var("PROFILE").unwrap_or_default();
    let opt_level = env::var("OPT_LEVEL").unwrap_or_default();
    let debug = env::var("DEBUG").unwrap_or_default();
    let cargo_dev_defaults =
        profile == "debug" && opt_level == "0" && matches!(debug.as_str(), "2" | "full" | "true");

    if cargo_dev_defaults {
        config.opt_level(1);
        config.debug(false);
    }
}

fn sanitizer_enabled() -> bool {
    ["CFLAGS", "CXXFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .iter()
        .filter_map(env::var_os)
        .any(|flags| flags.to_string_lossy().contains("sanitize"))
}

/// Whether `cfg` will invoke `cl.exe` itself, as opposed to `clang-cl`.
///
/// ISA selection has to key on the compiler rather than on
/// `CARGO_CFG_TARGET_ENV`, because `clang-cl` builds `*-windows-msvc` targets
/// too but behaves like clang: it takes the GNU-style `-m` flags, turns them
/// into real target features, and rejects an intrinsic whose `__target__`
/// feature is not enabled no matter how the matching predefine got there.
/// Handing it `-D__SSE4_2__=1` instead of `-msse4.2` does not build.
fn compiles_with_cl_exe(cfg: &cc::Build) -> bool {
    let compiler = cfg.get_compiler();
    compiler.is_like_msvc() && !compiler.is_like_clang_cl()
}

/// Whether the C++ compiler already predefines `__PCLMUL__` under the flags
/// currently on `cfg`, including environment flags such as `-march=native`.
///
/// GCC and Clang use `-dM`; clang-cl requires `/clang:-dM`. The probe runs
/// after `apply_target_cpu`, so it also sees the `-march=` picked there.
///
/// Returns `false` for cl.exe and on probe failure. Those paths keep the
/// conservative Rust target-feature decision.
fn compiler_defines_pclmul(cfg: &cc::Build) -> bool {
    let compiler = cfg.get_compiler();
    let style = if compiler.is_like_clang_cl() {
        x86::MacroDumpStyle::ClangCl
    } else if compiler.is_like_gnu() || compiler.is_like_clang() {
        x86::MacroDumpStyle::GnuLike
    } else {
        return false;
    };
    let args = x86::pclmul_macro_dump_args(style);
    let Ok(out) = compiler
        .to_command()
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    out.status.success()
        && String::from_utf8_lossy(&out.stdout).lines().any(|line| {
            line.split_whitespace()
                .take(2)
                .eq(["#define", "__PCLMUL__"])
        })
}

/// Pin the C/C++ compiler to the CPU the Rust half is compiled for, as
/// `-march=` or `-mcpu=`. Shared by the RocksDB and snappy builds so both get
/// the same baseline.
///
/// That is `-Ctarget-cpu` when it is set. Without it, the compiler's own
/// default is no stand-in for the Rust target's: a distribution can configure
/// GCC with a higher one. RHEL 9 defaults to `x86-64-v2`, and the gcc-15 from
/// Ubuntu's `amd64v3` variant, which GitHub's ubuntu-26.04 image installs, to
/// `x86-64-v3`. Left alone, a build for plain x86-64 got AVX2, BMI2 and SSE4.2
/// code in both libraries, which would fault on CPUs that run the Rust half.
/// [`x86::baseline_cpu`] names the CPU to pin instead.
///
/// A compiler that rejects the flag keeps its own default, and the build warns,
/// because that default may be the raised one. zig is one: it spells the CPU
/// `x86_64`, and cargo-zigbuild before 0.23.4 hands it `-march=x86-64` as is.
/// cc-rs puts `CFLAGS`/`CXXFLAGS` after builder flags, so a `-march=` there
/// still wins either way.
fn apply_target_cpu(cfg: &mut cc::Build, target: &Target) {
    // Called once per library with the same inputs, so warn once.
    static WARNED: std::sync::Once = std::sync::Once::new();
    let Some(cpu) = target
        .rust_target_cpu
        .as_deref()
        .or_else(|| x86::baseline_cpu(&target.arch, &target.vendor))
    else {
        return;
    };
    // `cl.exe` has no `-march`/`-mcpu`. It names a baseline with `/arch:`
    // instead, which `apply_x86_msvc` derives from the target features, so
    // passing `-march=` here would only add a D9002 warning to each of the
    // several hundred translation units. `clang-cl` does accept `-march=`,
    // hence the compiler check rather than a target-env one.
    if compiles_with_cl_exe(cfg) {
        return;
    }
    let flag = match target.arch.as_str() {
        "x86_64" | "x86" => format!("-march={cpu}"),
        "aarch64" | "arm" => format!("-mcpu={cpu}"),
        other => {
            WARNED.call_once(|| {
                println!(
                    "cargo::warning=unknown target architecture: \
                     {other}; C/C++ target-cpu flag not passed through"
                );
            });
            return;
        }
    };
    if cfg.is_flag_supported(&flag).unwrap_or(false) {
        cfg.flag(flag);
    } else {
        WARNED.call_once(|| {
            println!(
                "cargo::warning=the C/C++ compiler rejected `{flag}`, so the \
                 vendored C++ builds for the compiler's default CPU, which can \
                 be above the Rust target's; set the equivalent in CXXFLAGS"
            );
        });
    }
}

// =========================================================================
// Vendored build
// =========================================================================

mod vendor {
    use super::*;

    /// Compile RocksDB from the bundled submodule sources.
    pub(super) fn build(target: &Target) {
        // Warned here rather than in `apply_optional_features`, which runs
        // twice on aarch64. Silently ignoring it would make
        // `optimize_filters_for_memory` quietly stop accounting for allocator
        // slack.
        if cfg!(feature = "malloc-usable-size") && !malloc_usable_size_supported(target) {
            println!(
                "cargo::warning=the `malloc-usable-size` feature is enabled but `{}` has \
                 no `malloc_usable_size`; RocksDB will charge requested sizes instead of \
                 allocated ones",
                target.os
            );
        }

        let (mut cfg, layout) = configure(target, CpuBaseline::FromTargetCpu);

        // These are pulled out into their own build below when they need
        // different `-march` flags than the rest of the library.
        let crc_sources = arm_crc32c_sources(target);

        let mut moved = 0;
        for src in collect_sources(target, layout) {
            if crc_sources.contains(&src) {
                moved += 1;
                continue;
            }
            cfg.file(format!("rocksdb/{src}"));
        }
        // Names are matched against rocksdb_lib_sources.txt by string. If a
        // rename upstream ever broke that match we would compile these twice
        // and hit duplicate symbols, so fail here with a readable message
        // instead.
        assert_eq!(
            moved,
            crc_sources.len(),
            "crc32c source names no longer match rocksdb_lib_sources.txt"
        );
        cfg.file("build_version.cc");
        // Local C-API extensions are compiled as a regular translation
        // unit alongside the submodule's `db/c.cc`. The two end up in the
        // same `librocksdb.a`; the linker resolves the new symbols out of
        // the extension's `.o` and everything else out of the submodule's.
        cfg.file("c-api-extensions/c_api_extensions.cc");
        cfg.compile("librocksdb.a");

        if !crc_sources.is_empty() {
            // `CpuBaseline::Ignore`: these two files pin their own `-march`, and
            // a user's `-mcpu` on top of it would be a second, conflicting
            // baseline flag. Dropping it costs nothing — they are self-contained
            // CRC routines, so per-CPU scheduling tuning is irrelevant, and the
            // only thing that matters is that `+crc` is available.
            let (mut crc_cfg, _) = configure(target, CpuBaseline::Ignore);
            crc_cfg.flag_if_supported(ARM_CRC32C_MARCH);
            for src in &crc_sources {
                crc_cfg.file(format!("rocksdb/{src}"));
            }
            // A second archive is fine here: these two translation units
            // reference only each other plus libc/libc++, so nothing in
            // them points back into `librocksdb.a`. The dependency runs the
            // other way (the rest of RocksDB calls `crc32c::Extend`), and
            // this archive is emitted second, so a single-pass linker
            // resolves it.
            crc_cfg.compile("librocksdb_crc32c_arm.a");
        }
    }

    /// Whether a `configure` call should pin the Rust target's CPU.
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum CpuBaseline {
        /// Pass `-Ctarget-cpu`, or the target's default CPU where the compiler
        /// needs telling, as `-march`/`-mcpu`. See [`apply_target_cpu`].
        FromTargetCpu,
        /// Ignore `-Ctarget-cpu`. Used for the aarch64 CRC32C translation
        /// units, which pin their own `-march` and would otherwise end up with
        /// two conflicting baseline flags.
        Ignore,
    }

    /// Everything about the build except which files go into it. Shared by the
    /// main library and the separate aarch64 CRC32C build so the two can't
    /// drift apart.
    fn configure(target: &Target, baseline: CpuBaseline) -> (cc::Build, SourceLayout) {
        let mut cfg = base_cfg(target);

        apply_compression_features(&mut cfg);
        apply_optional_features(&mut cfg, target);
        apply_jemalloc(&mut cfg, target);
        if baseline == CpuBaseline::FromTargetCpu {
            apply_target_cpu(&mut cfg, target);
        }
        apply_target_arch(&mut cfg, target);
        let layout = apply_target_os(&mut cfg, target);
        apply_lfs_defines(&mut cfg, target, layout);
        apply_io_uring(&mut cfg, target);
        apply_backtrace(&mut cfg, target);

        #[cfg(feature = "coroutines")]
        super::coroutines::apply_compile_config(&mut cfg);

        if !target.is_msvc() {
            // Force-include <cstdint>. Some translation units use uintN_t
            // through transitive includes that break under stricter GCC
            // versions (e.g. GCC 15 hides them by default).
            cfg.flag("-include").flag("cstdint");
        }

        apply_native_dev_defaults(&mut cfg);
        (cfg, layout)
    }

    /// Baseline that turns on the ARMv8 CRC32 and crypto instructions.
    const ARM_CRC32C_MARCH: &str = "-march=armv8-a+crc+crypto";

    /// The translation units to compile with [`ARM_CRC32C_MARCH`], or empty if
    /// that doesn't apply to this target.
    ///
    /// RocksDB's hardware CRC32C is behind `__ARM_FEATURE_CRC32`, which the
    /// compiler only defines when a `+crc` capable arch is selected:
    /// `util/crc32c_arm64.h` turns it into `HAVE_ARM64_CRC`, and all of
    /// `util/crc32c_arm64.cc` sits behind that guard. Without the flag the file
    /// is an empty object and every checksum falls back to the software table.
    ///
    /// The flag is deliberately not applied library-wide even though upstream's
    /// CMake does exactly that. folly's F14 hash table picks its
    /// `F14IntrinsicsMode` from `__ARM_FEATURE_CRC32`, so widening the flag to
    /// every translation unit makes RocksDB's folly-using TUs disagree with the
    /// prebuilt libfolly and the build fails at link time on
    /// `F14LinkCheck<SimdAndCrc>::check()`. Neither crc32c source includes
    /// folly, so scoping the flag to them keeps the two consistent.
    ///
    /// Both files need it together: `pmull_runtime_flag` is defined in
    /// `crc32c.cc` under `HAVE_ARM64_CRC` and declared `extern` in
    /// `crc32c_arm64.cc`.
    fn arm_crc32c_sources(target: &Target) -> Vec<&'static str> {
        if target.arch != "aarch64" {
            return Vec::new();
        }
        // `cl.exe` has no `-march`, and treats unknown options as a D9002
        // warning rather than an error, so `flag_if_supported` would happily
        // pass it through and spam every translation unit for no benefit.
        // MSVC infers the CRC intrinsics from `/arch:` instead, which is a
        // separate change.
        if target.is_msvc() {
            return Vec::new();
        }
        vec!["util/crc32c.cc", "util/crc32c_arm64.cc"]
    }

    /// Base `cc::Build` with the always-on flags, defines, includes, and
    /// warning settings. The local `c-api-extensions/` directory is
    /// prepended to the include path so `c_api_extensions.cc` finds its
    /// own header via `#include "c_api_extensions.h"` without needing a
    /// fully qualified path.
    fn base_cfg(target: &Target) -> cc::Build {
        let mut cfg = cc::Build::new();

        // First, before anything reads the compiler back off `cfg`. cc-rs picks
        // `CXX` or `CC` from this flag (`get_base_compiler`), so
        // `compiles_with_cl_exe` and every `flag_if_supported` probe would
        // otherwise inspect the C compiler: wrong tool family when only `CXX` is
        // set, and probes that use `CFLAGS` and a `.c` file for a C++ build.
        cfg.cpp(true);

        cfg.include("c-api-extensions/")
            .include("rocksdb/include/")
            .include("rocksdb/")
            .include("rocksdb/third-party/gtest-1.8.1/fused-src/")
            .include(".");

        cfg.define("NDEBUG", Some("1"));
        // True for C++ >= 17. We set `-std=c++20` below.
        cfg.define("HAVE_ALIGNED_NEW", None);
        // __uint128_t is supported by GCC and Clang; not MSVC. It also requires
        // a 64-bit target: GCC/Clang only provide __int128 where TImode exists,
        // so 32-bit targets (i686, armv7, thumbv7neon, armv7-linux-androideabi)
        // do not define __SIZEOF_INT128__. Defining it there made
        // `util/math128.h`'s `using Unsigned128 = __uint128_t;` a hard compile
        // error. RocksDB's own fallback in `util/fastrange.h` is a bit-identical
        // 64x64->hi64 decomposition, so dropping the define costs nothing but a
        // few instructions and keeps the SST format unchanged.
        if !target.is_msvc() && target.pointer_width == 64 {
            cfg.define("HAVE_UINT128_EXTENSION", None);
        }

        if target.is_msvc() {
            if cfg!(feature = "mt_static") {
                cfg.static_crt(true);
            }
            cfg.flag("-EHsc");
            // MSVC uses `-std:c++20`, not `-std=c++20`.
            cfg.flag("-std:c++20");
        } else {
            cfg.flag(cxx_standard());
            // GCC inline-expands `memcmp` for unknown lengths, which is slower
            // than glibc's SIMD `memcmp` at the key sizes RocksDB compares;
            // this flag keeps the library call. It affects `Slice::compare`,
            // the `dbformat.cc` comparators and the block binary search, so it
            // is squarely on the read hot path. Upstream's CMakeLists.txt only
            // passes it to GCC, and build_tools/build_detect_platform skips it
            // on Linux under USE_CLANG. Under Clang the flag tags every
            // function with a `no-builtin-memcmp` attribute, and LLVM won't
            // inline such a function into a caller that lacks it, so with the
            // `lto` feature and `-Clinker-plugin-lto` no C API function could
            // be inlined into its Rust caller.
            if cfg.get_compiler().is_like_gnu() {
                cfg.flag_if_supported("-fno-builtin-memcmp");
            }
            // Mirrors RocksDB's CMakeLists.txt warning flags.
            for f in [
                "-Wsign-compare",
                "-Wshadow",
                "-Wno-unused-parameter",
                "-Wno-unused-variable",
                "-Woverloaded-virtual",
                "-Wnon-virtual-dtor",
                "-Wno-missing-field-initializers",
                "-Wno-strict-aliasing",
                "-Wno-invalid-offsetof",
            ] {
                cfg.flag(f);
            }
        }

        // LTO: gated on the `lto` feature. RocksDB's Makefile only
        // supports clang-LTO; bail if the user's CC isn't clang.
        if cfg!(feature = "lto") {
            cfg.flag("-flto");
            if !cfg.get_compiler().is_like_clang() {
                panic!(
                    "the `lto` feature requires Clang; set \
                     `CC=/usr/bin/clang CXX=/usr/bin/clang++` or disable the feature"
                );
            }
        }

        cfg
    }

    /// Compression-format defines + include path injection. Each external
    /// compression library is its own `-sys` crate that exports
    /// `DEP_<NAME>_INCLUDE` for us via cargo `links` metadata.
    fn apply_compression_features(cfg: &mut cc::Build) {
        // snappy is special — we vendor it in this crate.
        if cfg!(feature = "snappy") {
            cfg.define("SNAPPY", Some("1"));
            cfg.include("snappy/");
        }

        // (enabled, rocksdb_define, dep_env_var)
        let externals: &[(bool, &str, &str)] = &[
            (cfg!(feature = "lz4"), "LZ4", "DEP_LZ4_INCLUDE"),
            (cfg!(feature = "zstd"), "ZSTD", "DEP_ZSTD_INCLUDE"),
            (cfg!(feature = "zlib"), "ZLIB", "DEP_Z_INCLUDE"),
            (cfg!(feature = "bzip2"), "BZIP2", "DEP_BZIP2_INCLUDE"),
        ];
        for (enabled, define, dep_var) in externals {
            if !*enabled {
                continue;
            }
            cfg.define(define, Some("1"));
            if let Some(p) = env::var_os(dep_var) {
                cfg.include(p);
            }
        }

        if cfg!(feature = "zstd") && cfg!(feature = "zstd-static-linking-only") {
            cfg.define("ZSTD_STATIC_LINKING_ONLY", Some("1"));
        }
    }

    /// Whether `port/malloc.h` can reach `malloc_usable_size` on this target.
    ///
    /// It includes `<malloc.h>`, or `<malloc_np.h>` under `OS_FREEBSD`. glibc,
    /// musl and bionic all declare the function; Apple spells it `malloc_size`
    /// and Windows has no equivalent, so those stay off. Upstream probes for
    /// the symbol rather than listing platforms, which reaches the same set.
    fn malloc_usable_size_supported(target: &Target) -> bool {
        matches!(target.os.as_str(), "linux" | "android" | "freebsd")
    }

    /// Other Cargo features that translate into preprocessor defines.
    fn apply_optional_features(cfg: &mut cc::Build, target: &Target) {
        if cfg!(feature = "rtti") || cfg!(feature = "coroutines") {
            cfg.define("ROCKSDB_USE_RTTI", None);
        } else if target.is_msvc() {
            cfg.flag_if_supported("/GR-");
        } else {
            cfg.flag_if_supported("-fno-rtti");
        }
        // The unsupported case is warned about once in `build`, not here:
        // aarch64 configures twice and would print it twice.
        if cfg!(feature = "malloc-usable-size") && malloc_usable_size_supported(target) {
            cfg.define("ROCKSDB_MALLOC_USABLE_SIZE", Some("1"));
        }
        if cfg!(feature = "valgrind") {
            cfg.define("ROCKSDB_VALGRIND_RUN", Some("1"));
        }
    }

    /// CPU-feature flags driven by `CARGO_CFG_TARGET_FEATURE`. RocksDB uses
    /// these to enable hardware-accelerated CRC32C and other intrinsics.
    fn apply_target_arch(cfg: &mut cc::Build, target: &Target) {
        match target.arch.as_str() {
            "x86_64" | "x86" => apply_x86(cfg, target),
            // aarch64 needs no library-wide flags. Its one arch-specific
            // concern, the CRC32 intrinsics, is handled per translation unit
            // by `arm_crc32c_sources`.
            _ => {}
        }
    }

    fn apply_x86(cfg: &mut cc::Build, target: &Target) {
        if compiles_with_cl_exe(cfg) {
            apply_x86_msvc(cfg, target);
        } else {
            apply_x86_gnu(cfg, target);
        }
    }

    /// Hint to `util/crc32c.cc` that the three-way pipelined CRC32C kernel is
    /// not compilable here, without giving up hardware CRC32C.
    ///
    /// That kernel is gated on `__SSE4_2__ && __PCLMUL__` and nothing else,
    /// then calls `_mm_clmulepi64_si128` and `_mm_crc32_u64` inside it. The
    /// macro pair can be true in two configurations where those intrinsics do
    /// not exist, and each is a hard compile error rather than a slow build:
    ///
    /// - `port/lang.h` back-fills both macros from `__AVX__`, but AVX does not
    ///   imply PCLMUL. `-Ctarget-cpu=x86-64-v3` and `-v4` select AVX2 without
    ///   it, and MSVC's `/arch:AVX` has no PCLMUL level at all.
    /// - `_mm_crc32_u64` is 64-bit only. Clang keeps it behind
    ///   `#ifdef __x86_64__` in `crc32intrin.h`, so any 32-bit x86 target that
    ///   reaches the kernel fails, which `-Ctarget-cpu=westmere` or newer does
    ///   on i686.
    ///
    /// `NO_PCLMUL` is RocksDB's own opt-out for this (`port/lang.h`). It costs
    /// the pipelining and nothing else: `__SSE4_2__` still selects the hardware
    /// `_mm_crc32_*` path in `DefaultCRC32`.
    ///
    /// A macro-dump-capable compiler pointed at PCLMUL through the environment
    /// keeps this kernel. cl.exe stays keyed to Rust's PCLMUL feature because
    /// its `/arch:AVX*` levels do not promise PCLMUL and RocksDB has no x86
    /// runtime dispatch for this implementation.
    fn disable_three_way_crc(cfg: &mut cc::Build, target: &Target) {
        cfg.define("NO_PCLMUL", None);
        // Only worth a warning where adding the feature would change the
        // outcome. On 32-bit the kernel cannot compile at all, and if
        // PCLMULQDQ is already present then something else ruled the kernel out
        // and telling the user to add it is just wrong.
        let actionable = target.pointer_width == 64
            && target.has_feature("sse4.2")
            && !target.has_feature("pclmulqdq");
        if actionable {
            println!(
                "cargo::warning=this target has SSE4.2 but not PCLMULQDQ, so CRC32C \
                 runs on the hardware instruction without three-way pipelining. \
                 `-Ctarget-cpu=x86-64-v3` and `-v4` are the usual way to land here; \
                 add `-Ctarget-feature=+pclmulqdq` or name a CPU such as \
                 `-Ctarget-cpu=haswell` to get it"
            );
        }
    }

    fn apply_x86_gnu(cfg: &mut cc::Build, target: &Target) {
        // SSE4.2 enables hardware CRC32C (Intel Nehalem+ / AMD Bulldozer+).
        if target.has_feature("sse2") {
            cfg.flag_if_supported("-msse2");
        }
        if target.has_feature("sse4.1") {
            cfg.flag_if_supported("-msse4.1");
        }
        if target.has_feature("sse4.2") {
            cfg.flag_if_supported("-msse4.2");
        } else {
            println!(
                r#"cargo::warning=compiling without SSE4.2: CRC will be slow (set RUSTFLAGS="-Ctarget-cpu=..." to optimize RocksDB e.g. -Ctarget-cpu=broadwell)"#
            );
        }
        if target.has_feature("avx2") {
            cfg.flag_if_supported("-mavx2");
        }
        if target.has_feature("bmi1") {
            cfg.flag_if_supported("-mbmi");
        }
        // Without -mbmi2 the compiler never defines __BMI2__, so RocksDB's
        // `BottomNBits` (util/math.h) stays off `bzhi` and the LOUDS trie
        // select stays off `pdep`, even for a user who explicitly asked for
        // `-Ctarget-feature=+bmi2`.
        //
        // 64-bit only, for the same reason as `-mpclmul` below: `__BMI2__` opens
        // the `sizeof(T) <= 8` arm of `BottomNBits`, which calls `_bzhi_u64`,
        // and clang declares that one only under `__x86_64__`. `clock_cache.cc`
        // instantiates `BottomNBits` on `uint64_t`, so i686 with
        // `-Ctarget-cpu=haswell` fails to compile rather than running slower.
        if target.pointer_width == 64 && target.has_feature("bmi2") {
            cfg.flag_if_supported("-mbmi2");
        }
        if target.has_feature("popcnt") {
            cfg.flag_if_supported("-mpopcnt");
        }
        if target.has_feature("lzcnt") {
            cfg.flag_if_supported("-mlzcnt");
        }
        // NDK clang defines `__PCLMUL__` from `-mpclmul` like any other clang,
        // so android needs no carve-out.
        let rust_has_pclmul = target.has_feature("pclmulqdq");
        if target.pointer_width == 64 && rust_has_pclmul {
            cfg.flag_if_supported("-mpclmul");
        }
        let compiler_has_pclmul =
            target.pointer_width == 64 && !rust_has_pclmul && compiler_defines_pclmul(cfg);
        if x86::should_disable_three_way_crc(
            target.pointer_width,
            rust_has_pclmul,
            compiler_has_pclmul,
        ) {
            disable_three_way_crc(cfg, target);
        }
    }

    /// `cl.exe` has no `-m<feature>` options. It reports them as a D9002
    /// warning, exits 0, and ignores them, so every GNU-style flag above was a
    /// no-op on MSVC and left Windows builds on the software CRC32C table, the
    /// scalar Bloom probe and the non-BMI2 `BottomNBits` no matter what the
    /// user asked for.
    ///
    /// MSVC declares every x86 intrinsic regardless of `/arch:` and gates only
    /// the feature macros RocksDB dispatches on: `port/lang.h` back-fills
    /// `__SSE4_2__` and `__PCLMUL__` from `__AVX__`, then `__POPCNT__` from
    /// `__SSE4_2__`, and `__AVX__` / `__AVX2__` appear only under `/arch:`.
    ///
    /// Upstream's CMake hardcodes `/arch:AVX2` when `PORTABLE=0`. We derive the
    /// level from the target features instead so the C++ half never assumes
    /// more than the baseline rustc compiled the Rust half for.
    fn apply_x86_msvc(cfg: &mut cc::Build, target: &Target) {
        // `/arch:` names one level rather than accumulating, so take the
        // highest the target features justify. It stops at AVX2 on purpose:
        // `/arch:AVX512` means F+CD+BW+DQ+VL to `cl.exe`, while rustc's
        // `avx512f` does not imply the rest (`-Ctarget-cpu=knl` reports F and CD
        // only), so keying that level on `avx512f` would tell the C++ half more
        // than the Rust baseline supports. Nothing RocksDB dispatches on is lost
        // by capping here; the only macro above `__AVX2__` read anywhere in the
        // tree is `__AVX512F__` in the vendored xxhash, which picks a wider
        // `XXH_VECTOR` and is a pure codegen choice.
        //
        // `flag()` rather than `flag_if_supported()` because the probe is
        // useless here: `cl.exe` reports an unknown option as a D9002 warning
        // and still exits 0, so `is_flag_supported` cannot tell an accepted
        // option from an ignored one and would only cost an extra compile.
        let level = if target.has_feature("avx2") {
            Some("/arch:AVX2")
        } else if target.has_feature("avx") {
            Some("/arch:AVX")
        } else {
            None
        };

        if let Some(level) = level {
            cfg.flag(level);
        } else if target.has_feature("sse4.2") {
            // There is no `/arch:` level for plain SSE4.2, so define the macro
            // `port/lang.h` would have derived from `__AVX__`. `cl.exe`
            // declares every x86 intrinsic regardless of `/arch:`, and
            // `util/crc32c.cc` carries an MSVC-specific pragma inside the
            // three-way branch, so this is a configuration upstream expects.
            cfg.define("__SSE4_2__", Some("1"));
        } else {
            println!(
                r#"cargo::warning=compiling without AVX or SSE4.2: CRC will be slow (set RUSTFLAGS="-Ctarget-cpu=..." to optimize RocksDB e.g. -Ctarget-cpu=broadwell)"#
            );
        }

        // Decided explicitly in both directions, because neither branch above
        // settles it: the `/arch:AVX*` levels get `__PCLMUL__` back-filled from
        // `__AVX__` without PCLMULQDQ being implied, and the SSE4.2 branch says
        // nothing about it either way. `-Ctarget-cpu=nehalem` and
        // `-Ctarget-cpu=x86-64-v2` reach the SSE4.2 branch without PCLMULQDQ and
        // `x86-64-v3` reaches `/arch:AVX2` without it. `cl.exe` emits the
        // instruction regardless of `/arch:`, so getting this wrong is an
        // illegal instruction at the first checksum, not a build error.
        //
        // `level.is_none()` below covers two cases, the SSE4.2 branch and
        // the no-features branch. In the second, `__PCLMUL__` lands without
        // `__SSE4_2__` and `crc32c.cc` ignores it, since it needs both.
        let rust_has_pclmul = target.has_feature("pclmulqdq");
        if x86::should_disable_three_way_crc(target.pointer_width, rust_has_pclmul, false) {
            disable_three_way_crc(cfg, target);
        } else if level.is_none() {
            cfg.define("__PCLMUL__", Some("1"));
        }
    }

    /// What source-file filter to apply when collecting RocksDB sources.
    /// Non-Windows targets use POSIX implementations; Windows swaps in its
    /// own `port/win/` set.
    #[derive(Copy, Clone)]
    enum SourceLayout {
        Posix,
        Windows,
    }

    /// All POSIX-ish targets share these two defines.
    fn define_posix(cfg: &mut cc::Build) {
        cfg.define("ROCKSDB_PLATFORM_POSIX", None);
        cfg.define("ROCKSDB_LIB_IO_POSIX", None);
    }

    /// Plain `OS_<NAME>` mapping for the BSDs and AIX, all of which need
    /// nothing beyond `define_posix()` + their own OS marker.
    const PLAIN_POSIX_OS: &[(&str, &str)] = &[
        ("freebsd", "OS_FREEBSD"),
        ("dragonfly", "OS_DRAGONFLYBSD"),
        ("netbsd", "OS_NETBSD"),
        ("openbsd", "OS_OPENBSD"),
        ("aix", "OS_AIX"),
    ];

    /// Apply target-OS specific defines. Returns the source layout to use.
    fn apply_target_os(cfg: &mut cc::Build, target: &Target) -> SourceLayout {
        if let Some((_, marker)) = PLAIN_POSIX_OS.iter().find(|(os, _)| *os == target.os) {
            cfg.define(marker, None);
            define_posix(cfg);
            return SourceLayout::Posix;
        }

        match target.os.as_str() {
            "ios" | "tvos" | "watchos" => {
                cfg.define("OS_MACOSX", None);
                cfg.define("IOS_CROSS_COMPILE", None);
                cfg.define("PLATFORM", "IOS");
                // NIOSTATS_CONTEXT / NPERF_CONTEXT are deliberately NOT set.
                // They compile PerfContext and IOStatsContext out entirely,
                // which silently made this crate's whole `perf` API report
                // zeros on Apple mobile targets. Upstream defaults both
                // features ON (CMakeLists.txt WITH_IOSTATS_CONTEXT /
                // WITH_PERF_CONTEXT) and its IOS branch in
                // build_tools/build_detect_platform sets neither; the defines
                // here were mirroring a RocksDB Makefile behaviour that no
                // longer exists.
                define_posix(cfg);
                // Enable RocksDB's fcntl(F_FULLFSYNC) path for true on-
                // disk durability. F_FULLFSYNC is Apple-specific and is
                // available on all supported macOS / iOS / tvOS / watchOS
                // versions. RocksDB's CMakeLists.txt detects it via
                // check_cxx_symbol_exists; we hardcode it for Apple
                // targets since the constant is universally available.
                cfg.define("HAVE_FULLFSYNC", None);
                // Pin the iOS deployment target via compiler flag rather
                // than mutating process env (which Rust 2024 marks unsafe).
                // Only emit for actual iOS — tvos/watchos use their own
                // version-min flags and we don't pin those here, letting
                // cc-rs's SDK detection drive the default. Use `flag()`
                // (not `flag_if_supported`) so a non-Apple Clang fails
                // loudly rather than silently dropping the pin.
                if target.os == "ios" {
                    cfg.flag("-mios-version-min=12.0");
                }
                SourceLayout::Posix
            }
            "macos" => {
                cfg.define("OS_MACOSX", None);
                define_posix(cfg);
                // Enable true on-disk durability via fcntl(F_FULLFSYNC).
                // See the iOS arm above for rationale.
                cfg.define("HAVE_FULLFSYNC", None);
                SourceLayout::Posix
            }
            "android" => {
                cfg.define("OS_ANDROID", None);
                define_posix(cfg);
                // bionic has had getauxval since API 18. RocksDB's aarch64
                // CRC32C runtime check (`crc32c_runtime_check`) returns 0
                // unless this is defined, so without it the hardware CRC32C
                // path is unreachable on Android even when the compiler flags
                // enable the intrinsics.
                cfg.define("ROCKSDB_AUXV_GETAUXVAL_PRESENT", None);
                if target.triple == "armv7-linux-androideabi" {
                    cfg.define("_FILE_OFFSET_BITS", Some("32"));
                }
                SourceLayout::Posix
            }
            "linux" => {
                cfg.define("OS_LINUX", None);
                define_posix(cfg);
                // getauxval has been in glibc since 2.16 (2012) and musl
                // since 1.1.0 (2014); both predate our MSRV ecosystem.
                for d in [
                    "ROCKSDB_SCHED_GETCPU_PRESENT",
                    "ROCKSDB_AUXV_GETAUXVAL_PRESENT",
                    "ROCKSDB_FALLOCATE_PRESENT",
                    "ROCKSDB_RANGESYNC_PRESENT",
                ] {
                    cfg.define(d, None);
                }
                // PTHREAD_MUTEX_ADAPTIVE_NP is a glibc extension. Without it,
                // rocksdb uses default pthread mutexes; with it, contended
                // mutexes spin briefly before falling back to a futex wait,
                // which is a small win for read-heavy workloads. Enable on
                // Linux glibc only - musl and bionic don't define the constant.
                if target.env_abi != "musl" {
                    cfg.define("ROCKSDB_PTHREAD_ADAPTIVE_MUTEX", None);
                }
                SourceLayout::Posix
            }
            "windows" => {
                // Mirrors RocksDB's CMakeLists.txt Windows branch:
                //   add_definitions(-DWIN32 -DOS_WIN -D_MBCS -DWIN64 -DNOMINMAX)
                for d in [
                    "WIN32",
                    "OS_WIN",
                    "_MBCS",
                    "WIN64",
                    "NOMINMAX",
                    "ROCKSDB_WINDOWS_UTF8_FILENAMES",
                ] {
                    cfg.define(d, None);
                }
                // Every MinGW target, not just x86_64: the previous exact-triple
                // check missed i686, aarch64 and the `*-windows-gnullvm` set.
                // Upstream gates all three of these on CMake's `MINGW`, which
                // covers the lot. One `env_abi` arm is enough because the
                // gnullvm targets also report `target_env = "gnu"`; they are
                // distinguished by `target_abi = "llvm"`, which nothing here
                // needs.
                //
                // `_WIN32_WINNT` is the one that matters. `env_win.cc` switches
                // `AreFilesSame` to a `NotSupported` stub at
                // `_WIN32_WINNT == _WIN32_WINNT_VISTA`; the other arm uses
                // `FILE_ID_INFO` and `FileIdInfo`, which mingw-w64 only
                // declares from `_WIN32_WINNT >= 0x0602`, so a header set that
                // gates them fails to compile without this. The cost is that
                // MinGW loses the real `AreFilesSame`, so RocksDB falls back to
                // path comparison when detecting a doubly-opened DB. Upstream
                // makes the same trade.
                if target.env_abi == "gnu" {
                    // Upstream parity only. The single reader in the tree is
                    // `port/port_posix.cc`, which the Windows layout does not
                    // compile, and it wants `>= 200112L` anyway.
                    cfg.define("_POSIX_C_SOURCE", Some("1"));
                    cfg.define("_WIN32_WINNT", Some("_WIN32_WINNT_VISTA"));
                    // Some RocksDB translation units exceed the COFF section
                    // limit under MinGW's assembler. Upstream passes this too.
                    // GNU `as` registers `-mbig-obj` for PE on i386 and x86-64
                    // and clang's integrated assembler accepts it everywhere I
                    // could test, so the probe is belt and braces: on an
                    // assembler that rejects it, dropping the flag is better
                    // than failing the build.
                    cfg.flag_if_supported("-Wa,-mbig-obj");
                }
                SourceLayout::Windows
            }
            other => {
                println!(
                    "cargo::warning=unknown target OS `{other}`; \
                     building with default POSIX configuration"
                );
                define_posix(cfg);
                SourceLayout::Posix
            }
        }
    }

    /// Apply LFS (Large File Support) defines for 32-bit POSIX targets.
    /// Inside [`apply_target_os`] for android-armv7 we already set
    /// `_FILE_OFFSET_BITS=32`, so skip that case here.
    fn apply_lfs_defines(cfg: &mut cc::Build, target: &Target, layout: SourceLayout) {
        if matches!(layout, SourceLayout::Windows) {
            return;
        }
        if target.triple == "armv7-linux-androideabi" {
            return;
        }
        if target.pointer_width != 64 {
            cfg.define("_FILE_OFFSET_BITS", Some("64"));
            cfg.define("_LARGEFILE64_SOURCE", Some("1"));
        }
    }

    fn apply_jemalloc(cfg: &mut cc::Build, target: &Target) {
        if !cfg!(feature = "jemalloc") {
            return;
        }
        if NO_JEMALLOC_TARGETS
            .iter()
            .any(|t| target.triple.contains(t))
        {
            return;
        }
        cfg.define("ROCKSDB_JEMALLOC", Some("1"));
        cfg.define("JEMALLOC_NO_DEMANGLE", Some("1"));
        if let Some(root) = env::var_os("DEP_JEMALLOC_ROOT") {
            cfg.include(Path::new(&root).join("include"));
        }
    }

    fn apply_io_uring(_cfg: &mut cc::Build, _target: &Target) {
        #[cfg(feature = "io-uring")]
        {
            if _target.os == "linux" {
                pkg_config::probe_library("liburing").unwrap_or_else(|e| {
                    panic!(
                        "the `io-uring` feature was requested but pkg-config probe for \
                         `liburing` failed: {e}\n\
                         Hints:\n\
                          - Debian/Ubuntu:  apt-get install liburing-dev\n\
                          - Fedora/RHEL:    dnf install liburing-devel\n\
                          - Arch:           pacman -S liburing\n\
                          - Alpine:         apk add liburing-dev\n\
                          - or set PKG_CONFIG_PATH to a directory containing liburing.pc\n\
                          - when cross-compiling, also set PKG_CONFIG_ALLOW_CROSS=1\n\
                            and point PKG_CONFIG_PATH at the target sysroot's pkgconfig dir."
                    )
                });
                _cfg.define("ROCKSDB_IOURING_PRESENT", Some("1"));
            }
        }
    }

    /// Enable rocksdb's `execinfo.h`-based stack tracer (`port/stack_trace.cc`).
    /// Without `ROCKSDB_BACKTRACE` defined, that file compiles a no-op
    /// stub and rocksdb crashes (segfaults, aborts, assertion failures)
    /// print no C++ frames at all - a real DX regression vs. the Makefile
    /// build, which sets this define on every glibc-Linux and Apple target.
    ///
    /// We enable it on the same set: Linux glibc and Apple (macOS/iOS).
    /// Skip:
    ///   - musl Linux: doesn't ship libexecinfo by default; some distros
    ///     patch it in via the `libexecinfo` package but we can't assume.
    ///   - Android: bionic only added `<execinfo.h>` in API 33; older API
    ///     levels would fail to compile.
    ///   - Windows / MSVC: no equivalent; would need DbgHelp instead.
    ///   - BSDs: would need libexecinfo from ports.
    fn apply_backtrace(cfg: &mut cc::Build, target: &Target) {
        let supported = match target.os.as_str() {
            "linux" => target.env_abi != "musl",
            "macos" | "ios" => true,
            _ => false,
        };
        if supported {
            cfg.define("ROCKSDB_BACKTRACE", None);
        }
    }

    /// Read `rocksdb_lib_sources.txt`, drop the pre-generated
    /// `build_version.cc` and the unused `fault_injection_fs.cc` test helper,
    /// and apply the OS-specific source filter.
    fn collect_sources(target: &Target, layout: SourceLayout) -> Vec<&'static str> {
        let sources = include_str!("rocksdb_lib_sources.txt")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            // We ship our own build_version.cc; the upstream one needs git.
            .filter(|f| *f != "util/build_version.cc")
            // Test helper. The library only references it under `#ifndef NDEBUG`,
            // and the vendored build always defines NDEBUG.
            .filter(|f| *f != "utilities/fault_injection_fs.cc");

        let mut out: Vec<&'static str> = match layout {
            SourceLayout::Posix => sources.collect(),
            SourceLayout::Windows => sources
                .filter(|f| {
                    !matches!(
                        *f,
                        "port/port_posix.cc"
                            | "env/env_posix.cc"
                            | "env/fs_posix.cc"
                            | "env/io_posix.cc"
                    )
                })
                .collect(),
        };

        if matches!(layout, SourceLayout::Windows) {
            out.extend([
                "port/win/env_default.cc",
                "port/win/port_win.cc",
                "port/win/xpress_win.cc",
                "port/win/io_win.cc",
                "port/win/win_thread.cc",
                "port/win/env_win.cc",
                "port/win/win_logger.cc",
            ]);
            if cfg!(feature = "jemalloc")
                && !NO_JEMALLOC_TARGETS
                    .iter()
                    .any(|t| target.triple.contains(t))
            {
                out.push("port/win/win_jemalloc.cc");
            }
        }

        out
    }

    /// Returns the `-std=c++NN` flag to use. Honors `ROCKSDB_CXX_STD`.
    fn cxx_standard() -> String {
        env::var("ROCKSDB_CXX_STD").map_or_else(
            |_| format!("-std={DEFAULT_CXX_STD}"),
            |s| {
                if s.starts_with("-std=") {
                    s
                } else {
                    format!("-std={s}")
                }
            },
        )
    }
}

// =========================================================================
// System backend (env-vars and pkg-config)
// =========================================================================

mod system {
    use super::*;

    /// Build a `Backend::System` from `ROCKSDB_LIB_DIR`. Emits the
    /// corresponding `cargo::rustc-link-*` directives.
    pub(super) fn from_lib_dir_env() -> Backend {
        let lib_dir =
            env::var_os("ROCKSDB_LIB_DIR").expect("checked by caller in Backend::resolve");
        emit_link_directives(Path::new(&lib_dir));

        Backend::System {
            includes: env_includes_override(),
        }
    }

    /// FreeBSD default: link `/usr/local/lib/librocksdb.{so,a}` and read
    /// headers from `/usr/local/include`. Honors `ROCKSDB_INCLUDE_DIR`
    /// if set; `ROCKSDB_LIB_DIR` is handled in [`Backend::resolve`] and
    /// does not reach this function.
    pub(super) fn from_freebsd_defaults() -> Backend {
        emit_link_directives(Path::new("/usr/local/lib"));

        let mut includes = env_includes_override();
        if includes.is_empty() {
            includes.push(PathBuf::from("/usr/local/include"));
        }
        Backend::System { includes }
    }

    /// Use `pkg-config` to find rocksdb. Honors the standard `pkg-config`
    /// crate env vars (`PKG_CONFIG_ALL_STATIC`, `PKG_CONFIG_PATH`, ...)
    /// plus our `ROCKSDB_STATIC` for static-link opt-in.
    pub(super) fn probe_pkg_config() -> Backend {
        let mut config = pkg_config::Config::new();
        // Honor ROCKSDB_STATIC even when going through pkg-config.
        if env::var_os("ROCKSDB_STATIC").is_some() {
            config.statik(true);
        }
        // We intentionally don't pass `.atleast_version(...)` — power
        // users opting into this path know what version they have
        // installed and are responsible for ABI compatibility.
        let lib = config.probe("rocksdb").unwrap_or_else(|e| {
            panic!(
                "ROCKSDB_USE_PKG_CONFIG=1 but pkg-config probe for `rocksdb` failed: {e}\n\
                 Hints:\n\
                  - Debian/Ubuntu:  apt-get install librocksdb-dev\n\
                  - Fedora/RHEL:    dnf install rocksdb-devel\n\
                  - Arch:           pacman -S rocksdb\n\
                  - Alpine:         apk add rocksdb-dev\n\
                  - macOS:          brew install rocksdb\n\
                  - or set PKG_CONFIG_PATH to a directory containing rocksdb.pc\n\
                  - when cross-compiling, also set PKG_CONFIG_ALLOW_CROSS=1\n\
                    and point PKG_CONFIG_PATH at the target sysroot's pkgconfig dir."
            )
        });

        // pkg-config crate already emitted the link directives. We pass
        // ALL of its discovered include paths to bindgen so headers split
        // across multiple roots are visible.
        //
        // ROCKSDB_INCLUDE_DIR, when set, is merged in front of pkg-config's
        // paths: bindgen sees the env-override path first (so it wins on
        // duplicate header names), with pkg-config's additional paths
        // remaining visible for vendors that ship rocksdb with sibling
        // include dirs (e.g. for chained deps).
        let mut includes = env_includes_override();
        for p in lib.include_paths {
            if !includes.contains(&p) {
                includes.push(p);
            }
        }

        Backend::System { includes }
    }

    /// Common link-directive emission: search path + static/dylib choice.
    fn emit_link_directives(lib_dir: &Path) {
        println!("cargo::rustc-link-search=native={}", lib_dir.display());
        let kind = link_kind();
        println!("cargo::rustc-link-lib={kind}=rocksdb");
    }

    /// `ROCKSDB_STATIC` set to any non-empty value → static link;
    /// otherwise dylib.
    fn link_kind() -> &'static str {
        if env::var_os("ROCKSDB_STATIC").is_some() {
            "static"
        } else {
            "dylib"
        }
    }

    /// Read `ROCKSDB_INCLUDE_DIR` as a Vec (one element if set, empty
    /// otherwise). Uses `var_os` so non-UTF-8 paths work on Unix.
    fn env_includes_override() -> Vec<PathBuf> {
        env::var_os("ROCKSDB_INCLUDE_DIR")
            .map(|p| vec![PathBuf::from(p)])
            .unwrap_or_default()
    }
}

// =========================================================================
// Snappy
// =========================================================================

mod snappy {
    use super::*;

    /// Ensure libsnappy is available to the build. With a vendored
    /// rocksdb, that means either linking a prebuilt snappy (via
    /// `SNAPPY_LIB_DIR`) or compiling our bundled copy.
    ///
    /// With a system rocksdb, snappy is a no-op: the prebuilt librocksdb
    /// is typically already linked against its own libsnappy (or was
    /// built with snappy disabled). Adding another copy here risks
    /// duplicate-symbol link errors and silent version skew, so we skip
    /// entirely — and emit a `cargo::warning=` so users who explicitly
    /// enabled the `snappy` feature alongside a system rocksdb aren't
    /// silently surprised that the feature is ignored.
    pub(super) fn ensure(target: &Target, backend: &Backend) {
        if matches!(backend, Backend::System { .. }) {
            println!(
                "cargo::warning=`snappy` feature is enabled but rocksdb \
                 is being linked from the system; skipping vendored \
                 snappy build (the system library is expected to provide \
                 snappy support itself)."
            );
            return;
        }
        if try_system() {
            return;
        }
        println!("cargo::rerun-if-changed=snappy/");
        ensure_submodule_present("snappy");
        build_vendored(target);
    }

    /// Try to link a prebuilt snappy via `SNAPPY_LIB_DIR`. Returns true if
    /// linking succeeded and no vendored build is needed.
    fn try_system() -> bool {
        if env_truthy("SNAPPY_COMPILE") {
            return false;
        }
        let Some(lib_dir) = env::var_os("SNAPPY_LIB_DIR") else {
            return false;
        };
        println!(
            "cargo::rustc-link-search=native={}",
            lib_dir.to_string_lossy()
        );
        let kind = if env::var_os("SNAPPY_STATIC").is_some() {
            "static"
        } else {
            "dylib"
        };
        println!("cargo::rustc-link-lib={kind}=snappy");
        true
    }

    /// Enable an instruction set for the snappy build, and optionally the
    /// macro that selects the code using it.
    ///
    /// `define` is `None` where snappy derives the macro from a compiler
    /// predefine on its own, so only the flag is needed.
    ///
    /// If the compiler rejects the flag, neither the flag nor the macro is
    /// applied and snappy keeps its portable path. Setting the macro anyway
    /// would break the build rather than slow it down.
    ///
    /// Only reached for compilers that take `-m` flags, which includes
    /// `clang-cl`. `cl.exe` returns earlier in [`apply_snappy_x86_isa`].
    fn enable_isa(cfg: &mut cc::Build, flag: &str, define: Option<&str>) {
        if !cfg.is_flag_supported(flag).unwrap_or(false) {
            return;
        }
        cfg.flag(flag);
        if let Some(define) = define {
            cfg.define(define, Some("1"));
        }
    }

    /// Turn on snappy's x86 accelerated paths.
    ///
    /// `SNAPPY_HAVE_SSSE3` drives `SNAPPY_HAVE_VECTOR_BYTE_SHUFFLE` and the
    /// vectorized pattern copy in `IncrementalCopy`. `SNAPPY_HAVE_X86_CRC32`
    /// selects `_mm_crc32_u32` for the compressor's hash and
    /// `SNAPPY_HAVE_BMI2` selects `_bzhi_u32` in `ExtractLowBytes`; snappy
    /// derives those two from `__SSE4_2__` and `__BMI2__` itself.
    fn apply_snappy_x86_isa(cfg: &mut cc::Build, target: &Target) {
        if target.arch != "x86_64" && target.arch != "x86" {
            return;
        }

        if compiles_with_cl_exe(cfg) {
            // `cl.exe` has no `-m` options but declares every x86 intrinsic
            // regardless of `/arch:`, so the macro is all that is needed.
            // Upstream snappy reaches the same conclusion from the other end:
            // its CMake probes compile those intrinsics with no ISA flag, which
            // succeeds on MSVC.
            //
            // Still gated on the target features. `cl.exe` will emit `pshufb`
            // and `crc32` for a baseline that does not include them, and the
            // result faults on the first block rather than failing to build.
            if target.has_feature("ssse3") {
                cfg.define("SNAPPY_HAVE_SSSE3", Some("1"));
            }
            // Set by hand because snappy derives this one from `__SSE4_2__`
            // alone and, unlike its `SNAPPY_HAVE_BMI2` case, carries no
            // `_MSC_VER` fallback, and `cl.exe` never predefines `__SSE4_2__`.
            if target.has_feature("sse4.2") {
                cfg.define("SNAPPY_HAVE_X86_CRC32", Some("1"));
            }
            // Snappy normally infers BMI2 from MSVC's AVX2 macro. Rust treats
            // those as independent target features, so select this path from
            // BMI2 itself and do not raise the compiler's broader `/arch:`
            // baseline.
            if let Some(define) = x86::snappy_msvc_bmi2_define(&target.features) {
                cfg.define(define, Some("1"));
            }
            return;
        }

        // A `SNAPPY_HAVE_*` macro is not an optimization hint. Setting one
        // makes `snappy-internal.h` call the matching intrinsic from a plain
        // inline function, so on GCC and Clang the ISA has to be enabled on the
        // command line or the translation unit fails to compile.
        if target.has_feature("ssse3") {
            enable_isa(cfg, "-mssse3", Some("SNAPPY_HAVE_SSSE3"));
        }
        // These two need the flag and no macro: without the flag the compiler
        // never defines `__SSE4_2__` or `__BMI2__`, which left the CRC32
        // compressor hash and `_bzhi_u32` off on every x86 build regardless of
        // what the user asked for.
        if target.has_feature("sse4.2") {
            enable_isa(cfg, "-msse4.2", None);
        }
        if target.has_feature("bmi2") {
            enable_isa(cfg, "-mbmi2", None);
        }
    }

    fn build_vendored(target: &Target) {
        let mut cfg = cc::Build::new();
        // Set before any `enable_isa` call: `is_flag_supported` probes with a
        // `.cpp` or `.c` file depending on this, and snappy is C++.
        cfg.cpp(true);
        cfg.include("snappy/")
            .include(".")
            .define("NDEBUG", Some("1"))
            .extra_warnings(false);

        if target.is_msvc() {
            cfg.flag("-EHsc");
            if cfg!(feature = "mt_static") {
                cfg.static_crt(true);
            }
            cfg.flag("-std:c++20");
        } else {
            cfg.flag("-std=c++20");
        }

        if target.endian == "big" {
            cfg.define("SNAPPY_IS_BIG_ENDIAN", Some("1"));
        }

        // snappy expects a generated `config.h` (its own CMakeLists.txt probes
        // for these). We don't generate one and never define HAVE_CONFIG_H, so
        // every `#if HAVE_*` in snappy-stubs-internal.h evaluated to 0 and the
        // library was built with all of its accelerated paths disabled. snappy
        // is in this crate's default feature set, so that affected stock builds.
        if !target.is_msvc() {
            // Without these, SNAPPY_PREDICT_TRUE/FALSE become no-ops and
            // `Bits::FindLSBSetNonZero` uses a portable loop instead of
            // __builtin_ctz.
            cfg.define("HAVE_BUILTIN_EXPECT", Some("1"));
            cfg.define("HAVE_BUILTIN_CTZ", Some("1"));
            cfg.define("HAVE_BUILTIN_PREFETCH", Some("1"));
        }
        // `SNAPPY_HAVE_NEON` drives `SNAPPY_HAVE_VECTOR_BYTE_SHUFFLE` and needs
        // no flag: NEON is mandatory in AArch64, so the baseline provides it.
        //
        // The arch check is load-bearing. snappy's NEON path calls
        // `vqtbl1q_u8`, `vminvq_u8` and `vmaxvq_u8`, which only exist in
        // AArch64, but `neon` is also a target feature on 32-bit ARM, and the
        // `thumbv7neon-*` targets enable it by default. The feature check
        // narrows within AArch64 for the targets that build without SIMD.
        if target.arch == "aarch64" && target.has_feature("neon") {
            cfg.define("SNAPPY_HAVE_NEON", Some("1"));
        }
        // This build has its own `cc::Build` and never runs through
        // `apply_x86`, so it takes RocksDB's CPU baseline here and its own x86
        // flags after that. Without the baseline, snappy alone kept the
        // compiler's default and its `SNAPPY_HAVE_*` paths followed it.
        apply_target_cpu(&mut cfg, target);
        apply_snappy_x86_isa(&mut cfg, target);

        for src in [
            "snappy/snappy.cc",
            "snappy/snappy-sinksource.cc",
            "snappy/snappy-c.cc",
        ] {
            cfg.file(src);
        }
        apply_native_dev_defaults(&mut cfg);
        cfg.compile("libsnappy.a");
    }
}

// =========================================================================
// Bindgen
// =========================================================================

mod bindings {
    use super::*;

    /// Generate Rust FFI bindings against the backend's headers.
    /// Critically, this uses the **chosen backend's** include dirs so a
    /// system link cannot produce ABI-mismatched bindings.
    ///
    /// If we couldn't determine an include directory (only possible when
    /// the system path was chosen and neither `ROCKSDB_INCLUDE_DIR` nor
    /// pkg-config provided one), this panics with an actionable message
    /// rather than guessing `/usr/include` and silently misbinding.
    pub(super) fn generate(backend: &Backend) {
        let includes = backend.all_includes();
        // The first include path is only used as a sanity check (it has to
        // exist or the build will fail downstream); the actual primary
        // header is our local extensions header, which `#include`s
        // `rocksdb/c.h` and then declares the additional symbols.
        let _primary = includes.first().unwrap_or_else(|| {
            panic!(
                "could not determine the RocksDB include directory.\n\
                 Set ROCKSDB_INCLUDE_DIR to the directory containing \
                 `rocksdb/c.h`, OR ensure your pkg-config rocksdb.pc \
                 file has correct Cflags."
            )
        });

        // Bindgen reads our extensions header as the primary input. The
        // extensions header pulls in `rocksdb/c.h` via `#include "rocksdb/c.h"`,
        // so bindgen ends up scanning the full upstream C API surface plus
        // our local additions in one pass.
        let header = manifest_dir()
            .join("c-api-extensions")
            .join("c_api_extensions.h");

        let mut builder = bindgen::Builder::default()
            .header(header.display().to_string())
            .derive_debug(false)
            // https://github.com/rust-lang-nursery/rust-bindgen/issues/550
            .blocklist_type("max_align_t")
            .ctypes_prefix("libc")
            .size_t_is_usize(true);

        // Pass every backend include path so headers split across multiple
        // roots (rare but happens with chained pkg-config deps) are all
        // found.
        for inc in includes {
            builder = builder.clang_arg(format!("-I{}", inc.display()));
        }

        // Escape hatch for exotic system layouts. Whitespace-split — paths
        // with spaces aren't supported; users with such paths should
        // pre-process them upstream (e.g. via a shell function).
        if let Ok(extra) = env::var("BINDGEN_EXTRA_CLANG_ARGS") {
            for arg in extra.split_whitespace() {
                builder = builder.clang_arg(arg);
            }
        }

        let bindings = builder.generate().unwrap_or_else(|e| {
            panic!(
                "failed to generate RocksDB bindings from `{}`: {e}\n\
                 Tried include paths: {:?}\n\
                 Hints:\n\
                  - confirm `{}` exists and is readable\n\
                  - set BINDGEN_EXTRA_CLANG_ARGS=\"-I/extra/include\" if needed\n\
                  - on cross-compile, ensure clang can find your sysroot headers",
                header.display(),
                includes,
                header.display(),
            )
        });

        let out = out_dir().join("bindings.rs");
        bindings
            .write_to_file(&out)
            .unwrap_or_else(|e| panic!("failed to write bindings to `{}`: {e}", out.display()));
    }
}

// =========================================================================
// Coroutines (folly) — gated behind the `coroutines` feature
// =========================================================================

#[cfg(feature = "coroutines")]
mod coroutines {
    use super::*;

    /// Validates that the requested target is one we can build the
    /// `coroutines` feature for. Folly only ships a working build for
    /// Linux; macOS, Windows, and the BSDs are missing pieces (notably
    /// the io_uring async file system, and folly's getdeps build itself
    /// is flaky elsewhere).
    pub(super) fn validate_target(target: &Target) {
        if target.os != "linux" {
            panic!(
                "the `coroutines` feature is only supported on Linux \
                 (target was `{}`)",
                target.triple
            );
        }
    }

    /// Compile-time configuration for the coroutines build: defines,
    /// compiler flags, and include paths for folly + its dependencies.
    /// Mirrors RocksDB's `CMakeLists.txt` (USE_COROUTINES branch) and
    /// `folly.mk`.
    pub(super) fn apply_compile_config(cfg: &mut cc::Build) {
        cfg.define("USE_COROUTINES", None);
        cfg.define("USE_FOLLY", None);
        cfg.define("FOLLY_NO_CONFIG", None);
        cfg.define("HAVE_CXX11_ATOMIC", None);

        // GCC needs explicit -fcoroutines; clang enables coroutines under
        // -std=c++20 by default. Using `flag()` (not `flag_if_supported`)
        // forces an old GCC to fail loudly with "unrecognized option"
        // rather than silently produce confusing template errors deep in
        // folly headers.
        if !cfg.get_compiler().is_like_clang() {
            cfg.flag("-fcoroutines");
        }
        // Folly's headers trip warnings RocksDB's stricter flags would
        // otherwise treat as significant.
        for f in [
            "-Wno-deprecated",
            "-Wno-redundant-move",
            "-Wno-maybe-uninitialized",
            "-Wno-invalid-memory-model",
        ] {
            cfg.flag_if_supported(f);
        }

        let install_root = install_root();
        for dep in [
            "folly",
            "boost",
            "fmt",
            "glog",
            "gflags",
            "fast_float",
            "libevent",
            "libsodium",
        ] {
            let include = resolve_dep(&install_root, dep).join("include");
            cfg.flag("-isystem").flag(include.as_os_str());
        }
    }

    /// When the user has opted into `coroutines` AND a system rocksdb,
    /// emit a `cargo::warning=` so a missing-symbol link error has a
    /// breadcrumb back to this combination. This crate cannot tell
    /// whether the prebuilt librocksdb was actually compiled with
    /// `USE_COROUTINES=1`; we still emit the folly link directives (the
    /// user accepted responsibility by opting into both), but surface
    /// the risk loudly.
    pub(super) fn warn_if_system_backend(backend: &Backend) {
        if matches!(backend, Backend::System { .. }) {
            println!(
                "cargo::warning=`coroutines` feature is enabled and \
                 RocksDB is being linked from the system: ensure that \
                 librocksdb was built with USE_COROUTINES=1 and \
                 USE_FOLLY=1, otherwise you will get unresolved-symbol \
                 link errors against folly's coroutine helpers."
            );
        }
    }

    /// Link-time configuration: emit the `cargo::rustc-link-*` directives
    /// for folly and its transitive deps. Order matters — folly must be
    /// listed *after* librocksdb on the link line so its coroutine symbols
    /// satisfy RocksDB's references.
    pub(super) fn link() {
        let install_root = install_root();

        let folly = resolve_dep(&install_root, "folly");
        let boost = resolve_dep(&install_root, "boost");
        let fmt = resolve_dep(&install_root, "fmt");
        let glog = resolve_dep(&install_root, "glog");
        let gflags = resolve_dep(&install_root, "gflags");
        let libevent = resolve_dep(&install_root, "libevent");
        let libsodium = resolve_dep(&install_root, "libsodium");
        let libunwind = resolve_dep(&install_root, "libunwind");

        // folly itself. Each library below is found under `lib` or `lib64`,
        // whichever holds it: CMake's GNUInstallDirs picks `lib64` on some
        // distributions.
        let folly_libdir = libdir_containing(&folly, "folly");
        println!("cargo::rustc-link-search=native={}", folly_libdir.display());
        println!("cargo::rustc-link-lib=static=folly");

        // Boost components — list matches folly.mk's PLATFORM_LDFLAGS.
        // If FOLLY_COMMIT_HASH is bumped and a component vanishes, the
        // link will fail with "cannot find -lboost_<x>"; trim this list
        // then. folly.mk also finds them under `lib*` rather than `lib`,
        // because the boost build can install to `lib64`.
        let boost_libdir = libdir_containing(&boost, "boost_context");
        println!("cargo::rustc-link-search=native={}", boost_libdir.display());
        for c in [
            "context",
            "filesystem",
            "atomic",
            "program_options",
            "thread",
        ] {
            println!("cargo::rustc-link-lib=static=boost_{c}");
        }

        // fast_float is header-only, so it contributes an include path in
        // `apply_compile_config` and nothing here.

        // folly.mk finds libevent under `lib*` too.
        let libevent_libdir = libdir_containing(&libevent, "event");
        println!(
            "cargo::rustc-link-search=native={}",
            libevent_libdir.display()
        );
        println!("cargo::rustc-link-lib=static=event");

        let libsodium_libdir = libdir_containing(&libsodium, "sodium");
        println!(
            "cargo::rustc-link-search=native={}",
            libsodium_libdir.display()
        );
        println!("cargo::rustc-link-lib=static=sodium");

        // folly.mk links libunwind since RocksDB 11.14. getdeps builds it
        // from source into the install tree like the other dependencies.
        let libunwind_libdir = libdir_containing(&libunwind, "unwind");
        println!(
            "cargo::rustc-link-search=native={}",
            libunwind_libdir.display()
        );
        println!("cargo::rustc-link-lib=static=unwind");

        // glog and gflags build as shared libs only. We export their dirs
        // as `cargo::metadata=folly_glog_libdir` etc. so downstream binary
        // crates can embed rpath; cargo:rustc-link-arg doesn't propagate
        // through transitive `-sys` crates (rust-lang/cargo#9554).
        let glog_libdir = libdir_containing(&glog, "glog");
        let gflags_libdir = libdir_containing(&gflags, "gflags");
        println!("cargo::rustc-link-search=native={}", glog_libdir.display());
        println!(
            "cargo::rustc-link-search=native={}",
            gflags_libdir.display()
        );
        println!("cargo::rustc-link-lib=dylib=glog");
        println!("cargo::rustc-link-lib=dylib=gflags");
        println!(
            "cargo::metadata=folly_glog_libdir={}",
            glog_libdir.display()
        );
        println!(
            "cargo::metadata=folly_gflags_libdir={}",
            gflags_libdir.display()
        );

        let fmt_libdir = libdir_containing(&fmt, "fmt");
        println!("cargo::rustc-link-search=native={}", fmt_libdir.display());
        println!("cargo::rustc-link-lib=static=fmt");

        // folly transitive dep
        println!("cargo::rustc-link-lib=dylib=dl");
    }

    /// `ROCKSDB_FOLLY_INSTALL_PATH` — must point at a folly install root
    /// produced by `scripts/build_folly.sh` (or equivalent).
    fn install_root() -> PathBuf {
        let raw = env::var("ROCKSDB_FOLLY_INSTALL_PATH").unwrap_or_else(|_| {
            panic!(
                "the `coroutines` feature requires the env var \
                 ROCKSDB_FOLLY_INSTALL_PATH to point at a folly install \
                 produced by `scripts/build_folly.sh` (or equivalent)."
            )
        });
        PathBuf::from(raw)
    }

    /// Resolve a dependency directory under folly's `installed/` tree.
    ///
    /// getdeps has two naming conventions:
    /// 1. The project being built (folly itself) installs to
    ///    `<root>/<name>` with no suffix.
    /// 2. Its dependencies install to `<root>/<name>-<hash>`.
    ///
    /// We check (1) first then fall back to globbing (2). Panicking on
    /// zero or multiple matches catches stale installs from prior
    /// FOLLY_COMMIT_HASH values that would otherwise resolve non-
    /// deterministically.
    fn resolve_dep(install_root: &Path, name: &str) -> PathBuf {
        let bare = install_root.join(name);
        if bare.is_dir() {
            return bare;
        }
        let pattern = install_root.join(format!("{name}-*"));
        let pattern_str = pattern
            .to_str()
            .expect("ROCKSDB_FOLLY_INSTALL_PATH must be valid UTF-8");
        let matches: Vec<PathBuf> = glob::glob(pattern_str)
            .unwrap_or_else(|e| panic!("invalid glob `{pattern_str}`: {e}"))
            .filter_map(Result::ok)
            .collect();
        match matches.as_slice() {
            [] => panic!(
                "could not find `{name}` or `{name}-*` under {}; \
                 did `scripts/build_folly.sh` finish successfully?",
                install_root.display()
            ),
            [only] => only.clone(),
            many => panic!(
                "found {} `{name}-*` directories under {}:\n  {}\n\
                 this usually means a stale install from a prior \
                 FOLLY_COMMIT_HASH is mixed with the current one. Remove \
                 the stale entries or point ROCKSDB_FOLLY_INSTALL_PATH at \
                 a clean install.",
                many.len(),
                install_root.display(),
                many.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            ),
        }
    }

    /// Returns whichever of `<prefix>/lib` or `<prefix>/lib64` actually
    /// contains the named library. getdeps sometimes leaves an empty
    /// sibling directory as a CMake `GNUInstallDirs` side effect, so a
    /// plain `is_dir()` check is not enough.
    fn libdir_containing(prefix: &Path, lib_name: &str) -> PathBuf {
        for sub in ["lib64", "lib"] {
            let candidate = prefix.join(sub);
            if !candidate.is_dir() {
                continue;
            }
            let pattern = candidate.join(format!("lib{lib_name}.*"));
            let Some(pattern_str) = pattern.to_str() else {
                continue;
            };
            let mut iter = match glob::glob(pattern_str) {
                Ok(it) => it,
                Err(_) => continue,
            };
            if iter.any(|r| r.is_ok()) {
                return candidate;
            }
        }
        panic!(
            "could not find `lib{lib_name}.{{so,a}}*` in either \
             `{}/lib/` or `{}/lib64/`. The folly install at `{}` looks \
             incomplete - rerun `scripts/build_folly.sh` to rebuild from \
             scratch.",
            prefix.display(),
            prefix.display(),
            prefix.display()
        );
    }
}

// =========================================================================
// Small utilities
// =========================================================================

fn rerun_if_env_changed(vars: &[&str]) {
    for v in vars {
        println!("cargo::rerun-if-env-changed={v}");
    }
}

fn out_dir() -> PathBuf {
    PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"))
}

/// Whether this is a docs.rs build. docs.rs sets `DOCS_RS` for build scripts
/// so they can skip work that only a real link needs.
fn docs_rs_build() -> bool {
    env::var_os("DOCS_RS").is_some()
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
}

fn vendored_include() -> PathBuf {
    manifest_dir().join("rocksdb").join("include")
}

/// Truthy interpretation of `1`, `true` (case-insensitive). Any other
/// value (including unset) is falsy.
fn env_truthy(name: &str) -> bool {
    match env::var(name) {
        Ok(v) => {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true")
        }
        Err(_) => false,
    }
}

// =========================================================================
// Local C-API extensions
// =========================================================================

/// Local additions to the RocksDB C API for C++ features that have no
/// upstream C wrapper yet. The actual sources live in
/// `librocksdb-sys/c-api-extensions/`:
///
/// - `c_api_extensions.h` declares the new C symbols and `#include`s
///   `rocksdb/c.h`, making it a clean superset of the upstream C API
///   header that bindgen scans as its primary input.
/// - `c_api_extensions.cc` defines the new symbols by reaching into the
///   relevant C++ types (`DB`, `ColumnFamilyHandle`, `Options`,
///   `ReadOptions`, `WriteBatch`, `Snapshot`).
///
/// For the Vendored backend, `vendor::build()` already adds the extension
/// `.cc` to its `cc::Build` source list — there's nothing extra to do.
/// This module exists for the System backend, where the user supplies a
/// pre-built `librocksdb` that doesn't contain our extensions: we compile
/// the extension as a tiny standalone static archive and link it
/// alongside the system library.
mod extensions {
    use super::*;

    /// The `cc::Build` that compiles `c_api_extensions.cc` for the System
    /// backend, before its include dirs and source file are added.
    fn system_backend_config(target: &Target) -> cc::Build {
        let mut cfg = cc::Build::new();
        cfg.define("RUST_ROCKSDB_SYSTEM_BACKEND", None);
        // `base_cfg` defines this for the vendored build, where the same
        // source file is compiled into librocksdb.a. Without it here, one
        // source file gets two different `assert` and `rocksdb/slice.h`
        // inline-function semantics depending on which backend built it, and
        // the prebuilt system librocksdb this links against was itself almost
        // certainly built with NDEBUG.
        cfg.define("NDEBUG", Some("1"));
        cfg.cpp(true);
        if target.is_msvc() && cfg!(feature = "mt_static") {
            cfg.static_crt(true);
        }

        // Match the vendored build's C++ standard so the extension's
        // headers compile the same way against the user's
        // `rocksdb/options.h`.
        let cxx_std = env::var("ROCKSDB_CXX_STD").unwrap_or_else(|_| DEFAULT_CXX_STD.to_string());
        if target.is_msvc() {
            // cc adds no `/EH` flag. Without one, cl.exe compiles the shim's
            // try/catch but runs no destructors while an exception unwinds
            // (warning C4530), so a throw skips the guards that free C API
            // objects, and clang-cl rejects `try` outright. Not the vendored
            // build's `/EHsc`: its `c` tells the compiler that `extern "C"`
            // functions never throw, and this shim exists to catch what c.cc's
            // `extern "C"` functions throw. Under `/EHsc` the compiler may
            // drop those catches, and clang-cl does. Options from elsewhere
            // can still turn `c` back on, which
            // `ensure_shim_catches_throws_from_c_functions` refuses.
            cfg.flag("-EHs");
            cfg.flag(format!("/std:{cxx_std}"));
        } else {
            cfg.flag(format!("-std={cxx_std}"));
            // See `vendor::build`'s identical force-include of <cstdint>:
            // some translation units need it on stricter GCC versions.
            cfg.flag("-include").flag("cstdint");
        }

        apply_native_dev_defaults(&mut cfg);
        cfg
    }

    /// Compile `c_api_extensions.cc` as a small standalone static
    /// archive and emit the cargo link directives to pull it into the
    /// final binary. Used only on the System backend; the Vendored
    /// backend folds the same source into `librocksdb.a` directly.
    pub(super) fn build_for_system_backend(target: &Target, backend: &Backend) {
        let mut cfg = system_backend_config(target);
        if target.is_msvc() {
            ensure_shim_catches_throws_from_c_functions(&cfg);
        }

        // The extension references types from `rocksdb/options.h` and
        // `rocksdb/table.h`, plus the opaque-handle types from
        // `rocksdb/c.h`. Pass the system rocksdb's include dirs so those
        // resolve against the version the user has installed.
        cfg.include("c-api-extensions/");
        for inc in backend.all_includes() {
            cfg.include(inc);
        }

        cfg.file("c-api-extensions/c_api_extensions.cc");
        cfg.compile("rust_rocksdb_c_api_extensions");
    }

    /// Panics unless cl.exe or clang-cl would compile the shim able to catch
    /// what an `extern "C"` function throws. `-EHs` from
    /// [`system_backend_config`] is not the last word: cc puts `CXXFLAGS`
    /// after it and options embedded in `CXX` before it, and the compiler
    /// reads `CL` before its command line and `_CL_` after it. A `/EHsc` in
    /// any of those turns `c` back on, and the shim's own `_CPPUNWIND` check
    /// cannot see that, because `c` defines no macro.
    fn ensure_shim_catches_throws_from_c_functions(cfg: &cc::Build) {
        use msvc_eh::ExceptionModel;

        // `compile` reports a compiler cc cannot find.
        let Ok(tool) = cfg.try_get_compiler() else {
            return;
        };
        // The arguments of the command cc runs, not `Tool::args`, which leaves
        // out the options embedded in `CXX`.
        let args: Vec<String> = tool
            .to_command()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        // Lossy rather than `env::var`, which would treat a value that is not
        // UTF-8 as unset and miss the options in it.
        let variable = |key| env::var_os(key).map(|value| value.to_string_lossy().into_owned());
        let cl = variable("CL");
        let cl_after = variable("_CL_");
        let model = ExceptionModel::of_run(
            cl.as_deref(),
            args.iter().map(String::as_str),
            cl_after.as_deref(),
        );
        if model.catches_throws_from_c_functions() {
            return;
        }
        let options = |args: &mut dyn Iterator<Item = &str>| {
            let options: Vec<&str> = args
                .filter(|arg| ExceptionModel::is_exception_option(arg))
                .collect();
            if options.is_empty() {
                "none".to_owned()
            } else {
                options.join(" ")
            }
        };
        let in_variable = |value: &Option<String>| {
            options(&mut value.iter().flat_map(|value| value.split_whitespace()))
        };
        panic!(
            "librocksdb-sys compiles its C++ shim for a system RocksDB with \
             -EHs, so that it catches the C++ exceptions RocksDB's C API \
             functions throw, but other options undo that. In the order the \
             compiler reads them, its exception options are: CL: {}; command \
             line (with CXX and CXXFLAGS): {}; _CL_: {}. A `c`, as in /EHsc, \
             tells the compiler `extern \"C\"` functions never throw, so it may \
             drop those catches and let an exception end the process. Remove \
             the option, or follow it with /EHc-.",
            in_variable(&cl),
            options(&mut args.iter().map(String::as_str)),
            in_variable(&cl_after),
        );
    }

    /// Writes the command that compiles the System backend's shim and points
    /// `RUST_ROCKSDB_SYSTEM_SHIM_COMPILER` at it. No CI job links a system
    /// RocksDB, so `tests/system_backend_shim.rs` compiles the shim itself,
    /// and with this it uses what a system build would: `CXX` with any
    /// wrapper such as ccache, `CXXFLAGS`, the target's flags and
    /// `ROCKSDB_CXX_STD`.
    ///
    /// One line per item, tab separated: `program`, the `compiler` behind any
    /// wrapper, then an `arg` line per argument, then an `env` line per
    /// variable cc sets for the compiler, such as the `INCLUDE` and `LIB` that
    /// cl.exe needs. Only those: the command cc builds also carries the whole
    /// build script environment, which can hold secrets. The file is empty if
    /// cc cannot resolve a compiler.
    pub(super) fn record_system_backend_compiler(target: &Target) {
        use std::fmt::Write as _;

        let command = match system_backend_config(target).try_get_compiler() {
            Ok(tool) => {
                let command = tool.to_command();
                let mut lines = String::new();
                let program = command.get_program().to_string_lossy();
                writeln!(lines, "program\t{program}").unwrap();
                writeln!(lines, "compiler\t{}", tool.path().display()).unwrap();
                for arg in command.get_args() {
                    writeln!(lines, "arg\t{}", arg.to_string_lossy()).unwrap();
                }
                // `get_envs` replaces `env` only from cc 1.10, and this
                // crate takes any cc from 1.2.
                #[allow(deprecated)]
                let envs = tool.env();
                for (key, value) in envs {
                    let (key, value) = (key.to_string_lossy(), value.to_string_lossy());
                    writeln!(lines, "env\t{key}\t{value}").unwrap();
                }
                lines
            }
            Err(_) => String::new(),
        };
        let path = out_dir().join("system-backend-shim-compiler.txt");
        std::fs::write(&path, command).expect("write the system shim's compiler command");
        println!(
            "cargo::rustc-env=RUST_ROCKSDB_SYSTEM_SHIM_COMPILER={}",
            path.display()
        );
    }
}

/// Exit with a helpful error if a vendored submodule looks unpopulated.
/// On crates.io, the source tarball ships pre-populated, so this is only
/// hit by git-clone consumers who forgot `git submodule update --init`.
fn ensure_submodule_present(name: &str) {
    let dir = manifest_dir().join(name);
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| {
        panic!(
            "cannot read `{}`: {e}\n\
             If you cloned this repo with git, run:\n  \
             git submodule update --init --recursive",
            dir.display()
        )
    });
    if entries.count() == 0 {
        panic!(
            "the `{}` directory is empty. If you cloned this repo \
             with git, run:\n  git submodule update --init --recursive",
            dir.display()
        );
    }
}
