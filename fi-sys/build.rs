// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Build script for fi-sys, modeled on ucx-sys's build.rs:
//
// * Discovery: FI_PREFIX → $HOME/opt/libfabric → /usr → pkg-config(libfabric).
// * Version guard: the libfabric headers must be API 1.22 (the charter
//   baseline, and the version the committed bindings were generated from).
//   The guard runs in EVERY mode — even when compiling the committed
//   src/bindings.rs, linking against a different major/minor API is a lie.
// * Bindings: the committed src/bindings.rs is the source of truth.
//   Bindgen is opt-in via FI_GENERATE_BINDINGS=1 and writes ONLY to
//   OUT_DIR — it must never overwrite files in src/.

use std::env;
use std::path::{Path, PathBuf};

/// Supported libfabric API version (major, minor), pinned to the charter
/// baseline. The committed src/bindings.rs was generated from exactly these
/// headers; both bounds are inclusive so 1.22.x patches all pass.
const SUPPORTED_MAJOR: u32 = 1;
const SUPPORTED_MINOR: u32 = 22;

fn fabric_header(include_dir: &Path) -> PathBuf {
    include_dir.join("rdma").join("fabric.h")
}

/// Discover the libfabric include/lib dirs.
/// Order: FI_PREFIX → $HOME/opt/libfabric → /usr → pkg-config(libfabric).
/// The last fallback shells out to pkg-config, so a libfabric that only
/// ships a .pc file (e.g. some distro packages) still builds.
fn discover_libfabric() -> (PathBuf, PathBuf) {
    println!("cargo:rerun-if-env-changed=FI_PREFIX");

    if let Ok(prefix) = env::var("FI_PREFIX") {
        let prefix = PathBuf::from(prefix);
        let include = prefix.join("include");
        let lib = prefix.join("lib");
        if !fabric_header(&include).exists() {
            panic!(
                "FI_PREFIX={} does not contain include/rdma/fabric.h",
                prefix.display()
            );
        }
        return (include, lib);
    }

    // Default install prefix on the development machines (Beast/Spark).
    if let Some(home) = env::var_os("HOME") {
        let prefix = Path::new(&home).join("opt").join("libfabric");
        let include = prefix.join("include");
        let lib = prefix.join("lib");
        if fabric_header(&include).exists() {
            return (include, lib);
        }
    }

    let include = PathBuf::from("/usr/include");
    let lib = PathBuf::from("/usr/lib");
    if fabric_header(&include).exists() {
        return (include, lib);
    }

    // pkg-config fallback: last resort for layouts the fixed candidates miss.
    if let Some((include, lib)) = pkg_config_libfabric() {
        return (include, lib);
    }

    panic!(
        "libfabric not found: set FI_PREFIX=<prefix with include/rdma/fabric.h>, \
         or install libfabric (API {}.{}) to $HOME/opt/libfabric or /usr",
        SUPPORTED_MAJOR, SUPPORTED_MINOR
    );
}

/// Ask pkg-config for libfabric's include/lib dirs. Returns None when
/// pkg-config is missing or does not know the package.
fn pkg_config_libfabric() -> Option<(PathBuf, PathBuf)> {
    let cflags = run_pkg_config(&["--cflags-only-I"])?;
    let libs = run_pkg_config(&["--libs-only-L"])?;
    let include = cflags
        .split_whitespace()
        .find_map(|f| f.strip_prefix("-I").map(PathBuf::from))?;
    let lib = libs
        .split_whitespace()
        .find_map(|f| f.strip_prefix("-L").map(PathBuf::from))?;
    if fabric_header(&include).exists() {
        Some((include, lib))
    } else {
        None
    }
}

fn run_pkg_config(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("pkg-config")
        .arg("libfabric")
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Read `FI_MAJOR_VERSION` / `FI_MINOR_VERSION` from fabric.h under
/// `include_dir`. These are the API version the headers advertise — what
/// fi_getinfo's version argument and FI_VERSION() are checked against.
fn header_api_version(include_dir: &Path) -> (u32, u32) {
    let header = fabric_header(include_dir);
    println!("cargo:rerun-if-changed={}", header.display());
    let text = std::fs::read_to_string(&header)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", header.display()));
    let define = |name: &str| -> Option<u32> {
        text.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("#define"), Some(n), Some(value)) if n == name => value.parse().ok(),
                _ => None,
            }
        })
    };
    match (define("FI_MAJOR_VERSION"), define("FI_MINOR_VERSION")) {
        (Some(major), Some(minor)) => (major, minor),
        _ => panic!(
            "{} does not define numeric FI_MAJOR_VERSION and FI_MINOR_VERSION",
            header.display()
        ),
    }
}

/// The libfabric version guard: panics unless the headers under
/// `include_dir` advertise the supported API version. Runs in every mode
/// (committed-bindings builds included): the committed bindings are honest
/// only against the API they were generated from.
fn check_libfabric_version(include_dir: &Path) {
    let (major, minor) = header_api_version(include_dir);
    if (major, minor) != (SUPPORTED_MAJOR, SUPPORTED_MINOR) {
        panic!(
            "libfabric API {}.{} ({}), but this crate supports {}.{} only \
             (charter baseline; the committed bindings were generated from \
             {}.{} headers)",
            major,
            minor,
            fabric_header(include_dir).display(),
            SUPPORTED_MAJOR,
            SUPPORTED_MINOR,
            SUPPORTED_MAJOR,
            SUPPORTED_MINOR
        );
    }
    println!(
        "cargo:warning=libfabric API {}.{} ({}) matches supported range",
        major,
        minor,
        fabric_header(include_dir).display()
    );
}

/// `bindgen::RustTarget` for `CARGO_PKG_RUST_VERSION` (`1.<minor>[.<patch>]`),
/// so bindgen emits code the crate's MSRV accepts (bindgen otherwise targets
/// the newest stable; #231 lesson from ucx-sys).
fn msrv_rust_target() -> bindgen::RustTarget {
    let msrv = env::var("CARGO_PKG_RUST_VERSION").unwrap_or_default();
    let mut parts = msrv.split('.').map(|part| part.parse::<u64>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(1)), Some(Ok(minor)), patch) => {
            let patch = match patch {
                Some(Ok(patch)) => patch,
                _ => 0,
            };
            bindgen::RustTarget::stable(minor, patch)
                .unwrap_or_else(|e| panic!("bindgen cannot target rust-version {msrv}: {e}"))
        }
        _ => panic!("cannot parse rust-version {msrv:?} from Cargo.toml"),
    }
}

/// What a `--version` probe of a candidate C compiler tells us.
enum CompilerProbe {
    /// Executes and reports a clang (LLVM) — usable for the LTO shim path.
    Clang,
    /// Executes but reports some other compiler (gcc, icc, ...) — NOT usable.
    Other(String),
    /// Cannot be executed at all.
    Dead,
}

/// Probe one candidate compiler for the FI_SHIM_LTO=1 path. Only a clang
/// counts: cross-language LTO needs the shim compiled to LLVM bitcode, and
/// gcc emits machine code, so a gcc answer is a refusal, not a fallback.
fn probe_compiler(compiler: &str) -> CompilerProbe {
    // CC may carry arguments ("clang -mavx2"); probe the first token only.
    let path = compiler.split_whitespace().next().unwrap_or(compiler);
    match std::process::Command::new(path).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let version = String::from_utf8_lossy(&out.stdout);
            if version.to_lowercase().contains("clang") {
                CompilerProbe::Clang
            } else {
                CompilerProbe::Other(version.lines().next().unwrap_or("").trim().to_string())
            }
        }
        _ => CompilerProbe::Dead,
    }
}

/// Find a clang for the LTO shim path: the `CC` env first (the same knob
/// the `cc` crate itself honors), then plain `clang` on PATH. Anything
/// else fails LOUDLY — a silent gcc fallback would produce a build that
/// looks like LTO but whose shim is machine code and therefore cannot
/// be inlined into the Rust caller at the final link.
fn find_clang_for_lto() -> String {
    let mut report = String::new();
    if let Ok(cc) = env::var("CC") {
        if !cc.is_empty() {
            // CC may carry arguments ("clang -mavx2"); only the first
            // token is the compiler, and shim.compiler() takes a path,
            // not a command line — return the SPLIT token.
            let cc_path = cc.split_whitespace().next().unwrap_or(&cc).to_string();
            match probe_compiler(&cc_path) {
                CompilerProbe::Clang => return cc_path,
                CompilerProbe::Other(v) => {
                    report.push_str(&format!("CC={cc:?} is not clang ({v}); "));
                }
                CompilerProbe::Dead => {
                    report.push_str(&format!("CC={cc:?} cannot be executed; "));
                }
            }
        }
    }
    match probe_compiler("clang") {
        CompilerProbe::Clang => return "clang".to_string(),
        CompilerProbe::Other(v) => {
            report.push_str(&format!("'clang' on PATH is not clang ({v}); "));
        }
        CompilerProbe::Dead => {
            report.push_str("'clang' not found on PATH; ");
        }
    }
    panic!(
        "FI_SHIM_LTO=1 but no usable clang was found: {report}\
         cross-language LTO needs clang (LLVM bitcode); gcc cannot merge \
         with rustc — refusing to fall back to gcc (a gcc-built shim is \
         ELF machine code, and the consumer's linker-plugin LTO could not \
         inline it). Unset FI_SHIM_LTO for the default build, or install \
         a MATCHING clang / point CC at one: the clang AND its lld must \
         match rustc -vV's LLVM version (Beast today: rustc 1.96.0 / \
         LLVM 22.1.2; Debian's apt clang is 19 — the rustc book's own \
         table pairs clang 19 with Rust 1.82-1.86 — and will NOT link \
         this rustc's bitcode)."
    );
}

fn main() {
    let (include_dir, lib_dir) = discover_libfabric();

    // Version guard runs FIRST and in every mode: the committed bindings
    // and the shim must both be built against the API they were written
    // for, and a wrong prefix should fail with this message, not with a
    // C-compiler error from shim.c (see check_libfabric_version).
    check_libfabric_version(&include_dir);

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    // rpath for THIS crate's own artifacts (tests, binaries). Cargo does
    // not propagate a dependency's link-args to dependent crates, so
    // libfabric-rs test binaries need LD_LIBRARY_PATH=<lib> (documented in
    // the README, the ucx-sys pattern).
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    println!("cargo:rustc-link-lib=fabric");

    // The static-inline dispatcher wrappers (see shim.h): compiled from
    // the same headers bindgen/the committed bindings describe. The shim
    // is needed in every mode — the committed bindings declare its
    // externs.
    println!("cargo:rerun-if-changed=shim.c");
    println!("cargo:rerun-if-changed=shim.h");
    println!("cargo:rerun-if-env-changed=FI_SHIM_LTO");

    let mut shim = cc::Build::new();
    shim.file("shim.c").include(&include_dir);
    if env::var("FI_SHIM_LTO").as_deref() == Ok("1") {
        // Opt-in cross-language LTO: compile the shim as LLVM bitcode
        // (clang -flto=full -O3) so a consumer linking with linker-plugin
        // LTO can inline the shim body into the Rust caller. gcc cannot do
        // this — gcc emits machine code, and rustc's linker-plugin LTO
        // only merges bitcode — hence the LOUD clang requirement
        // (find_clang_for_lto refuses to fall back to gcc).
        let clang = find_clang_for_lto();
        shim.compiler(&clang).flag("-flto=full").flag("-O3");
        println!(
            "cargo:warning=FI_SHIM_LTO=1: shim.c compiled as LLVM bitcode \
             ({clang} -flto=full -O3). The CONSUMER still needs the final \
             link to be LTO for the shims to actually inline: \
             RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld' \
             CARGO_PROFILE_RELEASE_LTO=fat — the linker must be lld (the \
             LLVM linker that reads bitcode; passing -flto to the linker \
             driver is NOT a substitute) and fat LTO must actually be on \
             (the plugin default is thin). The clang AND its lld must \
             match rustc -vV's LLVM (Beast today: rustc 1.96.0 / LLVM \
             22.1.2; Debian's apt clang is 19 — the rustc book's own table \
             pairs clang 19 with Rust 1.82-1.86 — and will NOT link this \
             rustc's bitcode). See README, 'LTO-ready shims'."
        );
    } else {
        // Default path: byte-identical flags to before this env existed.
        // cc scrapes Cargo's OPT_LEVEL for the profile's -O level itself.
        shim.flag_if_supported("-Wno-unused-parameter");
    }
    shim.compile("fishim");

    // The committed src/bindings.rs is the source of truth. Bindgen is
    // opt-in via FI_GENERATE_BINDINGS=1 and writes ONLY to OUT_DIR.
    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap()).join("bindings.rs");
    let src_path = PathBuf::from("src").join("bindings.rs");
    println!("cargo:rerun-if-changed={}", src_path.display());
    println!("cargo:rerun-if-env-changed=FI_GENERATE_BINDINGS");

    if env::var("FI_GENERATE_BINDINGS").as_deref() != Ok("1") {
        std::fs::copy(&src_path, &out_path)
            .unwrap_or_else(|e| panic!("Failed to copy pre-generated bindings.rs to OUT_DIR: {e}"));
        println!("cargo:warning=using pre-generated src/bindings.rs (set FI_GENERATE_BINDINGS=1 to regenerate)");
        return;
    }

    // FI_GENERATE_BINDINGS=1: bindgen against the headers just verified.
    // Allowlist keeps the committed bindings to the libfabric API surface:
    // fi_* functions/types, fid_* handle structs, FI_* constants. glibc
    // internals that leak in via included system headers stay out.
    let builder = bindgen::Builder::default()
        .rust_target(msrv_rust_target())
        .generate_comments(false)
        .rustified_enum(".*")
        .allowlist_function("fi_.*")
        .allowlist_type("fi_.*")
        .allowlist_type("fid.*")
        .allowlist_var("FI_.*")
        .clang_arg(format!("-I{}", include_dir.display()))
        .clang_arg(format!("-I{}", env::var("CARGO_MANIFEST_DIR").unwrap()))
        .header("wrapper.h")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));
    let bindings = builder.generate().unwrap_or_else(|e| {
        panic!(
            "FI_GENERATE_BINDINGS=1 but bindgen failed against {}: {e}",
            include_dir.display()
        )
    });
    bindings
        .write_to_file(&out_path)
        .expect("Failed to write bindings to OUT_DIR");
    println!("cargo:warning=bindgen succeeded — fresh bindings written to OUT_DIR only");
}
