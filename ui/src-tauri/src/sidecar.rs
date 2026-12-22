// Copyright 2026 Aayush Chawla
// SPDX-License-Identifier: Apache-2.0

//! Python environment and engine lifecycle management.
//!
//! In development: spawns `python -m laya.main` from the engine's dev venv.
//! In production: manages a venv at `~/.laya/venv/`, installs the exact
//! package versions pinned in the bundled `requirements.lock`, and runs the
//! engine from the bundled Python source in `Contents/Resources/engine/`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

pub fn engine_url() -> String {
    let port = std::env::var("LAYA_ENGINE_PORT").unwrap_or_else(|_| "8420".to_string());
    format!("http://127.0.0.1:{}", port)
}

pub fn engine_port() -> u16 {
    std::env::var("LAYA_ENGINE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8420)
}

/// On Windows, attach CREATE_NO_WINDOW so spawned child processes do not
/// flash a console window. No-op on other platforms.
#[cfg(windows)]
fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_window(_cmd: &mut Command) {}

// ── Path helpers ────────────────────────────────────────────────────────

use crate::process_util::laya_home;

/// ~/.laya/venv
fn venv_dir() -> PathBuf {
    laya_home().join("venv")
}

/// Python binary inside the managed venv.
fn venv_python() -> PathBuf {
    if cfg!(target_os = "windows") {
        venv_dir().join("Scripts").join("python.exe")
    } else {
        venv_dir().join("bin").join("python")
    }
}

/// Engine source directory (dev: repo checkout, prod: bundled in .app).
fn engine_source_dir() -> PathBuf {
    if cfg!(dev) {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest.join("..").join("..").join("engine")
    } else {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default();
        // macOS .app bundle: Contents/MacOS/ -> Contents/Resources/resources/engine
        // (Tauri nests bundle resources under a "resources" subdirectory)
        let mac_resources = exe_dir
            .parent() // Contents/
            .map(|p| p.join("Resources").join("resources").join("engine"))
            .unwrap_or_else(|| exe_dir.join("engine"));
        if mac_resources.exists() {
            return mac_resources;
        }
        // Linux AppImage / .deb: exe is at usr/bin/, resources at
        // usr/lib/<productName>/resources/engine/
        let linux_resources = exe_dir
            .parent() // usr/
            .map(|p| p.join("lib").join("Laya").join("resources").join("engine"))
            .unwrap_or_else(|| exe_dir.join("engine"));
        if linux_resources.exists() {
            return linux_resources;
        }
        // Windows MSI / NSIS: exe is at <install_dir>\laya-app.exe,
        // resources at <install_dir>\resources\engine\
        let win_resources = exe_dir.join("resources").join("engine");
        if win_resources.exists() {
            return win_resources;
        }
        // Fallback: next to executable
        exe_dir.join("engine")
    }
}

/// Path to the bundled requirements.txt.
fn requirements_path() -> PathBuf {
    engine_source_dir().join("requirements.txt")
}

/// Path to the optional ML requirements (torch, sentence-transformers, etc.).
fn requirements_ml_path() -> PathBuf {
    engine_source_dir().join("requirements-ml.txt")
}

/// Path to the optional OCR requirements (rapidocr, pypdfium2, opencv-python-headless).
fn requirements_ocr_path() -> PathBuf {
    engine_source_dir().join("requirements-ocr.txt")
}

/// Path to the bundled lock for the core requirements: every package,
/// including transitive ones, pinned to an exact version with hashes.
fn requirements_lock_path() -> PathBuf {
    engine_source_dir().join("requirements.lock")
}

/// Path to the bundled lock for the optional ML requirements.
fn requirements_ml_lock_path() -> PathBuf {
    engine_source_dir().join("requirements-ml.lock")
}

/// Path to the bundled lock for the optional OCR requirements.
fn requirements_ocr_lock_path() -> PathBuf {
    engine_source_dir().join("requirements-ocr.lock")
}

// ── Environment status ──────────────────────────────────────────────────

#[derive(serde::Serialize, Clone, Debug)]
pub struct EnvStatus {
    /// System Python path (None if not found)
    pub python_path: Option<String>,
    /// Detected Python version string
    pub python_version: Option<String>,
    /// Whether ~/.laya/venv exists and is valid
    pub venv_ready: bool,
    /// Whether pip dependencies are installed and up-to-date
    pub deps_installed: bool,
    /// Whether the engine source is available
    pub engine_source_found: bool,
    /// Whether a Node.js runtime for n8n is available
    pub node_found: bool,
    /// Whether n8n is installed in ~/.laya/n8n_module/
    pub n8n_installed: bool,
    /// Whether this launch must run the n8n upgrade, or recover an
    /// interrupted one (see `n8n_upgrade::upgrade_pending`). The splash
    /// screen runs setup when it is true.
    pub n8n_upgrade_needed: bool,
    /// Bundle integrity error (production only). None when all declared optional
    /// sets are present, or in dev builds where no manifest is bundled.
    pub bundle_error: Option<String>,
}

/// Check the full environment status.
pub fn check_environment() -> EnvStatus {
    let (python_path, python_version) = match find_python() {
        Ok((path, ver)) => (Some(path.to_string_lossy().to_string()), Some(ver)),
        Err(_) => (None, None),
    };

    let venv_ready = venv_is_usable();
    let deps_installed = venv_ready && deps_up_to_date();
    let engine_source_found = engine_source_dir().join("laya").join("main.py").exists();
    let node_found = crate::n8n_upgrade::active_runtime().is_some();
    let n8n_installed = crate::n8n::is_n8n_installed();
    let n8n_upgrade_needed = crate::n8n_upgrade::upgrade_pending();
    let bundle_error = check_bundle_integrity();

    EnvStatus {
        python_path,
        python_version,
        venv_ready,
        deps_installed,
        engine_source_found,
        node_found,
        n8n_installed,
        n8n_upgrade_needed,
        bundle_error,
    }
}

// ── AppImage environment sanitization ───────────────────────────────────

/// When running inside an AppImage, the runtime sets PYTHONHOME, PYTHONPATH,
/// and LD_LIBRARY_PATH which confuse the *system* Python (it can't find its
/// own stdlib — notably `encodings`). Strip these before calling out to the
/// host Python. Without this fix, `python -m venv` fails with:
///   "ModuleNotFoundError: No module named 'encodings'"
fn sanitize_python_cmd(cmd: &mut Command) {
    cmd.env_remove("PYTHONHOME").env_remove("PYTHONPATH");
    crate::process_util::sanitize_ld_library_path(cmd);
}

// ── Python detection ────────────────────────────────────────────────────

/// Oldest CPython minor version (3.x) Laya's engine supports.
const MIN_PYTHON_MINOR: u32 = 10;

/// System Pythons up to this minor are preferred (first detection pass):
/// every package, ML included, ships wheels for them on all our platforms.
const PREFERRED_MAX_PYTHON_MINOR: u32 = 13;

/// Newest CPython minor version (3.x) Laya will use from the *system* at
/// all (second detection pass), and the newest a venv may be built on.
///
/// Why a ceiling: core deps are installed with `--only-binary :all:`, so a
/// Python newer than what PyPI publishes wheels for fails the whole setup
/// (e.g. 3.15 → "Wheels are required for `aiohttp`", issue #14). Anything
/// newer than this is skipped so `ensure_runtimes` provisions the pinned,
/// tested managed CPython instead. 3.14 stays accepted because earlier
/// releases accepted it and existing installs (notably Homebrew 3.14 on
/// Apple Silicon) must keep their working venv. Raise this only after
/// verifying every package in requirements.txt ships wheels for it.
const MAX_PYTHON_MINOR: u32 = 14;

/// `sysconfig.get_platform()` values for which PyPI lacks wheels for core
/// deps (chromadb, tiktoken, litellm→fastuuid, grpcio, httptools) and torch.
///
/// Why: on Windows-on-ARM the (x64-only) Laya build runs under emulation and
/// would happily pick up a native ARM64 Python from PATH, whose venv can
/// never satisfy `--only-binary :all:` (issue #14). Rejecting it makes
/// `ensure_runtimes` download the managed x64 CPython, which runs fine under
/// emulation. 32-bit Windows Python has the same wheel gap. We deliberately
/// do NOT require "Python arch == app arch" globally: on macOS/Linux an
/// arm64 Python under an x64 app is fine (the engine is a separate process
/// and arm64 wheels exist there).
const UNSUPPORTED_PYTHON_PLATFORMS: &[&str] = &["win-arm64", "win32"];

/// Facts about an interpreter, gathered by actually running it.
#[derive(Debug, Clone, PartialEq)]
struct PythonProbe {
    minor: u32,
    /// Full version string, e.g. "3.12.13" or "3.15.0rc2".
    version: String,
    /// `sysconfig.get_platform()`, e.g. "win-amd64", "win-arm64",
    /// "macosx-11.0-arm64", "linux-x86_64". Note: `platform.machine()` is
    /// NOT usable for this — under Windows' x64 emulation it reports the
    /// host's "ARM64" even for an x64 interpreter.
    platform: String,
    /// `sys.executable` — the real interpreter path. Matters for the `py`
    /// launcher, where the command name is not the interpreter we'd want
    /// to hand to `uv venv --python`.
    executable: PathBuf,
}

/// Printed one fact per line so paths with spaces parse unambiguously.
const PROBE_SCRIPT: &str = "import sys, sysconfig, platform\n\
print(sys.version_info[0]); print(sys.version_info[1])\n\
print(platform.python_version()); print(sysconfig.get_platform())\n\
print(sys.executable)";

/// Parse `PROBE_SCRIPT` output. Returns None for anything that isn't CPython 3.
fn parse_probe_output(stdout: &str) -> Option<PythonProbe> {
    let mut lines = stdout.lines().map(str::trim);
    let major: u32 = lines.next()?.parse().ok()?;
    let minor: u32 = lines.next()?.parse().ok()?;
    let version = lines.next()?.to_string();
    let platform = lines.next()?.to_string();
    let executable = lines.next().filter(|s| !s.is_empty())?;
    if major != 3 {
        return None;
    }
    Some(PythonProbe {
        minor,
        version,
        platform,
        executable: PathBuf::from(executable),
    })
}

/// Run `program [prefix_args] -c PROBE_SCRIPT` and parse the result.
fn probe_python(program: &Path, prefix_args: &[&str]) -> Option<PythonProbe> {
    let mut cmd = Command::new(program);
    cmd.args(prefix_args).args(["-c", PROBE_SCRIPT]);
    no_window(&mut cmd);
    sanitize_python_cmd(&mut cmd);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_probe_output(&String::from_utf8_lossy(&output.stdout))
}

/// Why an interpreter is unsuitable for Laya's venv, or Ok if it is suitable.
/// `max_minor` is None for the managed runtime (pinned by us; no ceiling).
fn check_python_supported(probe: &PythonProbe, max_minor: Option<u32>) -> Result<(), String> {
    if probe.minor < MIN_PYTHON_MINOR {
        return Err(format!(
            "Python {} is older than 3.{}",
            probe.version, MIN_PYTHON_MINOR
        ));
    }
    if let Some(max) = max_minor {
        if probe.minor > max {
            return Err(format!(
                "Python {} is newer than the latest tested version (3.{}); prebuilt packages are not available for it yet",
                probe.version, max
            ));
        }
    }
    if UNSUPPORTED_PYTHON_PLATFORMS.contains(&probe.platform.as_str()) {
        return Err(format!(
            "Python {} is a {} build; required packages have no prebuilt wheels for that platform",
            probe.version, probe.platform
        ));
    }
    Ok(())
}

/// Find a supported Python interpreter, preferring Laya's managed install at
/// `~/.laya/python/` (if present) over whatever the user has on `PATH`.
///
/// The managed install is pinned to a known-good version that has been
/// tested against Laya's requirements, so picking it first avoids surprise
/// behavior changes when the user upgrades their system Python.
pub fn find_python() -> Result<(PathBuf, String), String> {
    if let Some(managed) = crate::runtime::managed_python() {
        if let Some(probe) = probe_python(&managed, &[]) {
            if check_python_supported(&probe, None).is_ok() {
                return Ok((managed, probe.version));
            }
        }
    }
    find_python_system()
}

/// Search the system for a supported interpreter (3.10–3.14, not a
/// platform lacking wheels), ignoring any managed install in
/// `~/.laya/python/`.  Used by the runtime provisioner to decide whether a
/// download is necessary; the regular `find_python()` entry point is what
/// the rest of the codebase should call.
pub fn find_python_system() -> Result<(PathBuf, String), String> {
    // (program, prefix args).
    let candidates: Vec<(&str, &[&str])> = if cfg!(target_os = "windows") {
        vec![
            // The python.org installer doesn't create `python3.X.exe`; each
            // version is reachable via the `py` launcher. Ask for versions
            // explicitly — a bare `py` picks the newest install, e.g. a 3.15
            // that can't install our deps even though a 3.12 is present.
            ("py", &["-3.14"]),
            ("py", &["-3.13"]),
            ("py", &["-3.12"]),
            ("py", &["-3.11"]),
            ("py", &["-3.10"]),
            ("python3.13", &[]),
            ("python3.12", &[]),
            ("python3.11", &[]),
            ("python3.10", &[]),
            ("python3", &[]),
            ("python", &[]),
        ]
    } else {
        // Unchanged from before issue #14 — the probe below adds the
        // version ceiling; ordering here must not change which interpreter
        // existing macOS/Linux installs pick.
        vec![
            // Prefer versioned binaries so we find 3.13 even if python3 -> 3.14
            ("python3.13", &[]),
            ("python3.12", &[]),
            ("python3.11", &[]),
            ("python3.10", &[]),
            ("/opt/homebrew/bin/python3.13", &[]),
            ("/opt/homebrew/bin/python3.12", &[]),
            ("/opt/homebrew/bin/python3.11", &[]),
            ("/opt/homebrew/bin/python3.10", &[]),
            ("/usr/local/bin/python3.13", &[]),
            ("/usr/local/bin/python3.12", &[]),
            ("/usr/local/bin/python3.11", &[]),
            ("/usr/local/bin/python3.10", &[]),
            ("python3", &[]),
            ("/opt/homebrew/bin/python3", &[]),
            ("/usr/local/bin/python3", &[]),
            ("/usr/bin/python3", &[]),
            ("python", &[]),
        ]
    };

    // Probe lazily, in order, and stop at the first match — never probe all
    // candidates up front. On macOS without the Command Line Tools,
    // executing `/usr/bin/python3` pops the "install developer tools" GUI
    // dialog, so it must only run when nothing earlier matched (as before).
    // Results are cached so the second pass doesn't re-spawn interpreters.
    let mut cache: Vec<Option<Option<(PathBuf, PythonProbe)>>> = vec![None; candidates.len()];

    // First pass: prefer 3.10–3.13 (known to work with ML packages).
    // Second pass: accept up to MAX_PYTHON_MINOR (3.14).
    let mut rejected: Vec<String> = Vec::new();
    for max in [PREFERRED_MAX_PYTHON_MINOR, MAX_PYTHON_MINOR] {
        for (i, (name, args)) in candidates.iter().enumerate() {
            let probed = cache[i].get_or_insert_with(|| {
                let program = which(name)?;
                let probe = probe_python(&program, args)?;
                Some((program, probe))
            });
            let Some((program, probe)) = probed else {
                continue;
            };
            match check_python_supported(probe, Some(max)) {
                Ok(()) => {
                    // For the `py` launcher, the command isn't the interpreter:
                    // `uv venv --python py.exe` would resolve the launcher's
                    // default (newest) version. Use the real sys.executable.
                    // Everywhere else keep the resolved command path, exactly
                    // as before, so macOS/Linux pick the same path they always did.
                    let path = if args.is_empty() {
                        program.clone()
                    } else {
                        probe.executable.clone()
                    };
                    log::info!(
                        "Using system Python {} ({}) at {} (via {})",
                        probe.version,
                        probe.platform,
                        path.display(),
                        name
                    );
                    return Ok((path, probe.version.clone()));
                }
                Err(reason) => {
                    if max == MAX_PYTHON_MINOR {
                        log::info!(
                            "Skipping {} (via {}): {}",
                            probe.executable.display(),
                            name,
                            reason
                        );
                        let entry = format!("{} ({})", probe.executable.display(), reason);
                        if !rejected.contains(&entry) {
                            rejected.push(entry);
                        }
                    }
                }
            }
        }
    }

    let mut msg =
        format!(
        "No compatible Python found (need Python 3.{MIN_PYTHON_MINOR}–3.{MAX_PYTHON_MINOR}{}). \
         Laya normally downloads its own Python automatically.",
        if cfg!(target_os = "windows") { ", 64-bit x86 build" } else { "" }
    );
    if !rejected.is_empty() {
        msg.push_str(&format!(" Skipped: {}.", rejected.join("; ")));
    }
    Err(msg)
}

/// Resolve a bare command name to its absolute path using the `which` crate.
/// The old implementation shelled out to a `which` binary, which doesn't
/// exist on a stock Windows install.
fn which(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(name);
    if p.is_absolute() && p.exists() {
        return Some(p);
    }
    ::which::which(name).ok()
}

// ── Venv management ─────────────────────────────────────────────────────

/// Whether `~/.laya/venv` exists at all (usable or not).
pub fn venv_exists() -> bool {
    venv_dir().exists()
}

/// Whether `~/.laya/venv` exists AND its interpreter is one we'd still pick.
///
/// Why not just `venv_python().exists()`: a venv built on an unsupported
/// interpreter (e.g. Windows ARM64 Python 3.15, issue #14) would otherwise
/// be reused on every launch, so users stay stuck on the failing
/// `pip install` even after the interpreter selection is fixed. Reporting
/// such a venv as not-ready makes setup rebuild it via `create_venv`.
fn venv_is_usable() -> bool {
    let python = venv_python();
    if !python.exists() {
        return false;
    }
    // Apply the same ceiling as system detection: an x64 venv built on a
    // too-new Python (3.15) is just as stuck as an ARM64 one. The managed
    // runtime pin is guaranteed to be within the ceiling (see the
    // `managed_python_pin_is_within_supported_range` test).
    match probe_python(&python, &[]) {
        Some(probe) => match check_python_supported(&probe, Some(MAX_PYTHON_MINOR)) {
            Ok(()) => true,
            Err(reason) => {
                log::warn!(
                    "Existing venv at {} is unusable: {}",
                    venv_dir().display(),
                    reason
                );
                false
            }
        },
        None => {
            log::warn!(
                "Existing venv interpreter {} failed to run",
                python.display()
            );
            false
        }
    }
}

/// Create a venv at ~/.laya/venv using the given Python interpreter.
/// Prefers `uv venv` (near-instant) with fallback to `python -m venv`.
///
/// Any existing venv is removed first, together with the deps hash.
pub fn create_venv(python: &PathBuf) -> Result<(), String> {
    let venv = venv_dir();
    log::info!(
        "Creating venv at {} using {}",
        venv.display(),
        python.display()
    );

    crate::fs_private::mkdir_private(&laya_home())
        .map_err(|e| format!("Failed to create ~/.laya: {e}"))?;

    // We only get here when the venv is missing or unusable (see
    // venv_is_usable). Start from scratch: `python -m venv` over an existing
    // venv from a different interpreter leaves a mixed environment, and uv's
    // overwrite behaviour varies by version. The deps hash lives OUTSIDE the
    // venv, so it must go too — otherwise a stale hash from a previous
    // successful install would make setup skip installing into the new,
    // empty venv.
    if venv.exists() {
        log::info!("Removing existing venv at {}", venv.display());
        std::fs::remove_dir_all(&venv).map_err(|e| {
            format!(
                "Failed to remove the old Python environment at {} ({e}). \
                 Close any running Laya engine processes and try again.",
                venv.display()
            )
        })?;
    }
    clear_all_hashes_in(&laya_home());

    // Try uv venv first — it's near-instant (no pip/setuptools bootstrap).
    if let Some(uv) = find_uv() {
        log::info!("Using uv for venv creation: {}", uv.display());
        let mut cmd = Command::new(&uv);
        no_window(&mut cmd);
        cmd.args([
            "venv",
            &venv.to_string_lossy(),
            "--python",
            &python.to_string_lossy(),
        ]);
        sanitize_python_cmd(&mut cmd);

        let output = cmd.output();
        match output {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                log::warn!("uv venv failed, falling back to python -m venv: {stderr}");
            }
            Err(e) => {
                log::warn!("uv venv failed to start, falling back: {e}");
            }
        }
    }

    // Fallback: python -m venv
    let mut cmd = Command::new(python);
    no_window(&mut cmd);
    cmd.args(["-m", "venv", &venv.to_string_lossy()]);
    sanitize_python_cmd(&mut cmd);

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to run python -m venv: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("venv creation failed: {stderr}"));
    }

    Ok(())
}

fn find_uv() -> Option<PathBuf> {
    crate::runtime::managed_uv()
}

/// Hash of everything that decides which packages get installed: the core
/// requirements file (required) followed by the ML requirements and both lock
/// files (each skipped when absent). Returns None if the core file is unreadable.
///
/// The locks are part of the hash because a relock changes the installed
/// versions without touching the requirements files.
fn deps_fingerprint(core: &Path, optional: &[PathBuf]) -> Option<String> {
    let mut combined = std::fs::read_to_string(core).ok()?;
    for path in optional {
        if let Ok(content) = std::fs::read_to_string(path) {
            combined.push_str(&content);
        }
    }
    Some(simple_hash(&combined))
}

/// Fingerprint for the core requirements set.
/// Returns None if requirements.txt is unreadable (missing bundle).
fn core_deps_fingerprint() -> Option<String> {
    deps_fingerprint(&requirements_path(), &[requirements_lock_path()])
}

/// Fingerprint for the optional ML requirements set, including the core lock
/// so a core relock (which also updates the ML lock via -c) invalidates this.
/// Returns None when requirements-ml.txt is absent (ML is not bundled).
fn ml_deps_fingerprint() -> Option<String> {
    deps_fingerprint(
        &requirements_ml_path(),
        &[requirements_ml_lock_path(), requirements_lock_path()],
    )
}

/// Fingerprint for the optional OCR requirements set, including the core lock
/// so a core relock invalidates this alongside core and ML.
/// Returns None when requirements-ocr.txt is absent (OCR is not bundled).
fn ocr_deps_fingerprint() -> Option<String> {
    deps_fingerprint(
        &requirements_ocr_path(),
        &[requirements_ocr_lock_path(), requirements_lock_path()],
    )
}

/// True if the stored hash at `path` matches `expected`.
fn hash_matches(path: &Path, expected: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|s| s.trim() == expected)
        .unwrap_or(false)
}

// ── Optional dependency failure tracking ────────────────────────────────
//
// Two marker files per optional set, written under `~/.laya/`:
//
//   .deps_hash_{ml,ocr}_unsupported  — deterministic platform incompatibility.
//       Content: <fingerprint>
//       Suppresses install attempts until the requirements fingerprint changes.
//       Reset by venv rebuild or a successful install.
//
//   .deps_hash_{ml,ocr}_failed  — transient failure after MAX retries.
//       Content: <fingerprint> <unix_timestamp_secs>
//       Suppresses for RETRY_COOLDOWN_SECS.  After the cooldown the set is
//       retried, allowing recovery when a temporary problem resolves (network
//       outage, disk pressure, etc.).  Cleared by a successful install.
//
//   .deps_hash_{ml,ocr}_retries  — in-progress transient retry counter.
//       Content: <fingerprint> <count>
//       Fingerprint mismatch (requirements changed) resets count to zero.

/// Consecutive transient failures before writing the cooldown marker.
const MAX_OPTIONAL_RETRIES: u32 = 3;

/// How long the transient-failure cooldown suppresses install retries.
/// After this window the set is retried once more, allowing recovery.
const RETRY_COOLDOWN_SECS: u64 = 24 * 3600;

/// True when the installer output explicitly states that no pre-built wheel
/// exists for this OS/Python combination.  Errors NOT matched here (network
/// timeouts, disk errors, solver ambiguities) are treated as transient.
///
/// Only explicit wheel-compatibility phrases are matched; broad messages such
/// as "no solution found" are intentionally excluded because they can also
/// arise from temporary network or resolver issues.
fn is_unsupported_platform_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("doesn't have a matching wheel")
        || lower.contains("does not have a matching wheel")
}

/// Read the retry count stored for `fp` in `counter_path`.
/// Returns 0 when the file is absent or its fingerprint does not match.
fn read_retry_count(counter_path: &Path, fp: &str) -> u32 {
    let content = std::fs::read_to_string(counter_path).unwrap_or_default();
    if let Some((stored_fp, n)) = content.trim().split_once(' ') {
        if stored_fp == fp {
            return n.parse().unwrap_or(0);
        }
    }
    0
}

fn increment_retry_count_for(counter_path: &Path, fp: &str) -> u32 {
    let count = read_retry_count(counter_path, fp) + 1;
    let _ = std::fs::write(counter_path, format!("{fp} {count}"));
    count
}

/// Read the timestamp from a cooldown marker file.  Returns `None` when the
/// file is absent, unreadable, or stores a different fingerprint.
fn read_failed_timestamp(failed_path: &Path, fp: &str) -> Option<u64> {
    let content = std::fs::read_to_string(failed_path).ok()?;
    let (stored_fp, ts_str) = content.trim().split_once(' ')?;
    if stored_fp != fp {
        return None;
    }
    ts_str.parse().ok()
}

fn now_secs() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Whether an optional set is current, evaluated at `now` seconds since UNIX epoch.
/// Separated from `optional_set_current` so tests can inject an arbitrary clock.
fn optional_set_current_at(
    fp: &str,
    success_path: &Path,
    unsupported_path: &Path,
    failed_path: &Path,
    now: u64,
) -> bool {
    // Successfully installed with these requirements.
    if hash_matches(success_path, fp) {
        return true;
    }
    // Deterministic platform incompatibility — suppress until requirements change.
    if hash_matches(unsupported_path, fp) {
        return true;
    }
    // Transient failure that exhausted retries — suppress during cooldown window.
    if let Some(ts) = read_failed_timestamp(failed_path, fp) {
        if now.saturating_sub(ts) < RETRY_COOLDOWN_SECS {
            return true;
        }
        // Cooldown expired: retry allowed; return false to trigger install.
    }
    false
}

/// Whether an optional dependency set is current for startup purposes.
///
/// Returns false when the set has never been attempted, when requirements
/// changed, or when a transient-failure cooldown has expired.
fn optional_set_current(
    fp: &str,
    success_path: &Path,
    unsupported_path: &Path,
    failed_path: &Path,
) -> bool {
    optional_set_current_at(fp, success_path, unsupported_path, failed_path, now_secs())
}

/// Persist the outcome of a failed optional dep install.
///
/// `is_unsupported`: installer reported no wheel for this platform.
///   → Write `unsupported_name` with the fingerprint; suppresses until
///     requirements change.
///
/// Otherwise (transient): increment `retries_name` counter.  Below
/// `MAX_OPTIONAL_RETRIES` no marker is written and the set retries on the
/// next launch.  On exhaustion `failed_name` is written with the fingerprint
/// and a timestamp; the cooldown then suppresses retries for `RETRY_COOLDOWN_SECS`
/// before allowing one more attempt.
fn handle_optional_failure_in(
    home: &Path,
    fp: &str,
    is_unsupported: bool,
    unsupported_name: &str,
    failed_name: &str,
    retries_name: &str,
) {
    if is_unsupported {
        let _ = std::fs::write(home.join(unsupported_name), fp);
        // Clear transient state for this set.
        let _ = std::fs::remove_file(home.join(failed_name));
        let _ = std::fs::remove_file(home.join(retries_name));
        return;
    }
    let counter_path = home.join(retries_name);
    let count = increment_retry_count_for(&counter_path, fp);
    if count >= MAX_OPTIONAL_RETRIES {
        let ts = now_secs();
        let _ = std::fs::write(home.join(failed_name), format!("{fp} {ts}"));
        let _ = std::fs::remove_file(&counter_path);
    }
    // Below threshold: no marker written — retried on the next launch.
}

/// Remove all dependency hash, failure-marker, and retry-counter files.
/// Called by `create_venv()` so a rebuilt venv starts with a clean slate.
/// (Venv rebuilds happen when the managed Python version changes, so the
/// environment fingerprint effectively resets.)
fn clear_all_hashes_in(home: &Path) {
    for name in [
        ".deps_hash",
        ".deps_hash_ml",
        ".deps_hash_ocr",
        ".deps_hash_ml_unsupported",
        ".deps_hash_ocr_unsupported",
        ".deps_hash_ml_failed",
        ".deps_hash_ocr_failed",
        ".deps_hash_ml_retries",
        ".deps_hash_ocr_retries",
    ] {
        let _ = std::fs::remove_file(home.join(name));
    }
}

/// Inner implementation of `deps_up_to_date`, parameterised on `home` so
/// tests can operate on a temp dir without touching `~/.laya`.
fn deps_up_to_date_in(home: &Path) -> bool {
    let Some(core_fp) = core_deps_fingerprint() else {
        return false;
    };
    if !hash_matches(&home.join(".deps_hash"), &core_fp) {
        return false;
    }
    if let Some(ml_fp) = ml_deps_fingerprint() {
        if !optional_set_current(
            &ml_fp,
            &home.join(".deps_hash_ml"),
            &home.join(".deps_hash_ml_unsupported"),
            &home.join(".deps_hash_ml_failed"),
        ) {
            return false;
        }
    }
    if let Some(ocr_fp) = ocr_deps_fingerprint() {
        if !optional_set_current(
            &ocr_fp,
            &home.join(".deps_hash_ocr"),
            &home.join(".deps_hash_ocr_unsupported"),
            &home.join(".deps_hash_ocr_failed"),
        ) {
            return false;
        }
    }
    true
}

fn deps_up_to_date() -> bool {
    deps_up_to_date_in(&laya_home())
}

fn save_core_hash_in(home: &Path) {
    if let Some(hash) = core_deps_fingerprint() {
        let _ = std::fs::write(home.join(".deps_hash"), hash);
    }
}

fn save_ml_hash_in(home: &Path) {
    if let Some(hash) = ml_deps_fingerprint() {
        let _ = std::fs::write(home.join(".deps_hash_ml"), &hash);
        // Clear all failure state for this set.
        let _ = std::fs::remove_file(home.join(".deps_hash_ml_unsupported"));
        let _ = std::fs::remove_file(home.join(".deps_hash_ml_failed"));
        let _ = std::fs::remove_file(home.join(".deps_hash_ml_retries"));
    }
}

fn save_ocr_hash_in(home: &Path) {
    if let Some(hash) = ocr_deps_fingerprint() {
        let _ = std::fs::write(home.join(".deps_hash_ocr"), &hash);
        let _ = std::fs::remove_file(home.join(".deps_hash_ocr_unsupported"));
        let _ = std::fs::remove_file(home.join(".deps_hash_ocr_failed"));
        let _ = std::fs::remove_file(home.join(".deps_hash_ocr_retries"));
    }
}

fn save_core_hash() {
    save_core_hash_in(&laya_home());
}

fn save_ml_hash() {
    save_ml_hash_in(&laya_home());
}

fn save_ocr_hash() {
    save_ocr_hash_in(&laya_home());
}

/// Check that every optional dependency set declared in `bundle-features.txt`
/// has its requirements file present in the engine source directory.
///
/// Returns `None` when the manifest is absent (dev builds, or the bundle
/// predates this check), or when all declared sets are present.
/// Returns `Some(message)` listing every declared set whose requirements file
/// is missing — indicating a packaging error rather than an intentional omission.
///
/// Parameterised on `engine_dir` so unit tests can supply a temp directory.
pub fn check_bundle_integrity_in(engine_dir: &Path) -> Option<String> {
    let manifest = engine_dir.join("bundle-features.txt");
    let content = std::fs::read_to_string(&manifest).ok()?;
    let mut errors: Vec<String> = Vec::new();
    for line in content.lines() {
        let feature = line.trim();
        if feature.is_empty() {
            continue;
        }
        let (req_path, lock_path) = match feature {
            "ml" => (
                engine_dir.join("requirements-ml.txt"),
                engine_dir.join("requirements-ml.lock"),
            ),
            "ocr" => (
                engine_dir.join("requirements-ocr.txt"),
                engine_dir.join("requirements-ocr.lock"),
            ),
            // Unknown feature — skip silently; a future version of the manifest
            // may add entries this binary does not know about.
            _ => continue,
        };
        for (label, path) in [("requirements file", &req_path), ("lock file", &lock_path)] {
            if !path.exists() {
                errors.push(format!(
                    "bundle declares '{}' but {} ({}) is missing",
                    feature,
                    label,
                    path.display()
                ));
            }
        }
    }
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}

pub fn check_bundle_integrity() -> Option<String> {
    check_bundle_integrity_in(&engine_source_dir())
}

/// Simple string hash (not cryptographic — just for change detection).
fn simple_hash(s: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Whether a requirements file is a lock (exact pins with hashes) or a
/// hand-written list of version ranges that the installer has to resolve.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ReqKind {
    Locked,
    Ranges,
}

/// Arguments for `uv pip install` of one requirements file into `python`'s venv.
fn uv_install_args(req: &Path, python: &Path, kind: ReqKind) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "pip".into(),
        "install".into(),
        "-r".into(),
        req.to_string_lossy().into_owned(),
        "--python".into(),
        python.to_string_lossy().into_owned(),
        "--only-binary".into(),
        ":all:".into(),
        // Keep the streamed output / log free of ANSI escape codes.
        "--color".into(),
        "never".into(),
    ];
    if kind == ReqKind::Locked {
        // Refuse any package that is not pinned with a matching hash, so the
        // venv holds exactly what the lock names.
        args.push("--require-hashes".into());
    }
    args
}

/// Arguments for `python -m pip install` of one requirements file.
fn pip_install_args(req: &Path, kind: ReqKind) -> Vec<String> {
    // No --log: run_install_cmd tees the streamed stdout/stderr to the log
    // file, so a pip --log here would be a second writer racing the same file.
    let mut args: Vec<String> = vec![
        "-m".into(),
        "pip".into(),
        "install".into(),
        "-r".into(),
        req.to_string_lossy().into_owned(),
        "--only-binary".into(),
        ":all:".into(),
        "--progress-bar".into(),
        "off".into(),
    ];
    if kind == ReqKind::Locked {
        args.push("--require-hashes".into());
    }
    args
}

/// Run package install for a given requirements file.
/// Prefers `uv pip install` (10-100x faster) with fallback to regular pip.
/// Returns Ok(true) on success, Ok(false) if the file doesn't exist (skipped),
/// or Err on failure.
fn pip_install<F: FnMut(&str)>(
    req: &std::path::Path,
    kind: ReqKind,
    log_name: &str,
    on_line: &mut F,
) -> Result<bool, String> {
    if !req.exists() {
        return Ok(false);
    }

    if let Some(uv) = find_uv() {
        return uv_pip_install(&uv, req, kind, log_name, on_line);
    }
    legacy_pip_install(req, kind, log_name, on_line)
}

/// Install from `lock`, and if that is not possible, from `req`.
///
/// The lock gives every install the same tested versions. It can still be
/// unusable on a particular machine: a pinned version may publish no wheel for
/// an OS or Python the lock was never checked against (scripts/check-locks.sh
/// lists the ones it was). Resolving `req` instead lets the installer pick
/// versions that do have wheels there, so setup succeeds wherever it would
/// without a lock.
///
/// Both installers resolve and download everything before changing the venv,
/// so a failed locked install leaves nothing behind for the second attempt.
///
/// `install(file, kind, log_name)` performs one install attempt and `notify`
/// receives a progress line when the lock is abandoned.
fn install_locked_or_ranges(
    lock: &Path,
    req: &Path,
    log_name: &str,
    fallback_log_name: &str,
    notify: &mut dyn FnMut(&str),
    install: &mut dyn FnMut(&Path, ReqKind, &str) -> Result<bool, String>,
) -> Result<bool, String> {
    if lock.exists() {
        match install(lock, ReqKind::Locked, log_name) {
            Ok(installed) => return Ok(installed),
            Err(e) => {
                log::warn!(
                    "Install from {} failed, resolving {} instead: {}",
                    lock.display(),
                    req.display(),
                    e
                );
                notify("Pinned package set unavailable on this system, resolving compatible versions...");
            }
        }
    } else {
        log::warn!(
            "{} not found, resolving {} instead",
            lock.display(),
            req.display()
        );
    }
    install(req, ReqKind::Ranges, fallback_log_name)
}

/// `install_locked_or_ranges` with the real installer, streaming to `on_line`.
fn pip_install_locked_or_ranges<F: FnMut(&str)>(
    lock: &Path,
    req: &Path,
    log_name: &str,
    fallback_log_name: &str,
    on_line: &mut F,
) -> Result<bool, String> {
    // Both closures report through `on_line`, one at a time.
    let on_line = std::cell::RefCell::new(on_line);
    install_locked_or_ranges(
        lock,
        req,
        log_name,
        fallback_log_name,
        &mut |line| (*on_line.borrow_mut())(line),
        &mut |file, kind, log| {
            pip_install(file, kind, log, &mut |line| (*on_line.borrow_mut())(line))
        },
    )
}

/// Install packages using uv (Astral's fast pip replacement).
fn uv_pip_install<F: FnMut(&str)>(
    uv: &Path,
    req: &Path,
    kind: ReqKind,
    log_name: &str,
    on_line: &mut F,
) -> Result<bool, String> {
    let python = venv_python();
    if !python.exists() {
        return Err("Python not found in venv — venv may be corrupt".to_string());
    }

    let log_dir = laya_home().join("logs");
    crate::fs_private::mkdir_private(&log_dir).ok();
    let log_path = log_dir.join(log_name);

    log::info!(
        "Installing from {} via uv (log: {})",
        req.display(),
        log_path.display()
    );

    let mut cmd = Command::new(uv);
    no_window(&mut cmd);
    cmd.args(uv_install_args(req, &python, kind))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sanitize_python_cmd(&mut cmd);

    run_install_cmd(&mut cmd, &log_path, on_line, "uv pip install")
}

/// Install packages using regular pip (fallback when uv is unavailable).
fn legacy_pip_install<F: FnMut(&str)>(
    req: &Path,
    kind: ReqKind,
    log_name: &str,
    on_line: &mut F,
) -> Result<bool, String> {
    let python = venv_python();
    if !python.exists() {
        return Err("Python not found in venv — venv may be corrupt".to_string());
    }

    let log_dir = laya_home().join("logs");
    crate::fs_private::mkdir_private(&log_dir).ok();
    let log_path = log_dir.join(log_name);

    log::info!(
        "Installing from {} via pip (log: {})",
        req.display(),
        log_path.display()
    );

    let mut cmd = Command::new(&python);
    no_window(&mut cmd);
    cmd.args(pip_install_args(req, kind))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sanitize_python_cmd(&mut cmd);

    run_install_cmd(&mut cmd, &log_path, on_line, "pip install")
}

/// Shared logic for running an install command and streaming output.
fn run_install_cmd<F: FnMut(&str)>(
    cmd: &mut Command,
    log_path: &Path,
    on_line: &mut F,
    label: &str,
) -> Result<bool, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start {label}: {e}"))?;

    // Tee streamed output to the log file. uv (unlike pip) has no --log flag,
    // so without this the log file would never be written; the legacy pip path
    // no longer passes --log either, so this is the single writer for both.
    let mut log = crate::fs_private::create_file_private(log_path).ok();
    let mut output_lines: Vec<String> = Vec::new();

    if let Some(stdout) = child.stdout.take() {
        let stderr = child.stderr.take();
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if let Ok(line) = line {
                on_line(&line);
                if let Some(f) = log.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
                output_lines.push(line);
            }
        }
        if let Some(stderr) = stderr {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                if let Ok(line) = line {
                    on_line(&line);
                    if let Some(f) = log.as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    output_lines.push(line);
                }
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("{label} wait failed: {e}"))?;
    if !status.success() {
        let tail: Vec<&str> = output_lines
            .iter()
            .rev()
            .take(5)
            .map(|s| s.as_str())
            .collect();
        let detail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        let msg = format!(
            "{label} failed (exit code {}).\nSee full log: {}\n\nLast output:\n{}",
            status.code().unwrap_or(-1),
            log_path.display(),
            detail
        );
        return Err(msg);
    }

    Ok(true)
}

/// Install all requirements into the managed venv.
///
/// 1. Core deps (required — fails the setup if these fail)
/// 2. OCR deps (optional — logs a warning but continues if unavailable)
/// 3. ML deps (optional — logs a warning but continues if unavailable)
///
/// Each set is installed from its lock file, falling back to the requirements
/// file (see `install_locked_or_ranges`). Each set has its own fingerprint file;
/// a stale or absent fingerprint causes `deps_up_to_date()` to return false,
/// which triggers a full run of `install_requirements()` on the next launch.
/// Optional sets that were previously skipped (hash absent) are retried each
/// run; sets whose hash matches the current requirements are reinstalled cheaply
/// (uv skips already-satisfied packages).
///
/// Calls `on_line` for each line of pip output (for progress reporting).
pub fn install_requirements<F: FnMut(&str)>(mut on_line: F) -> Result<(), String> {
    // Core dependencies — must succeed
    let req = requirements_path();
    if !req.exists() {
        return Err(format!("requirements.txt not found at {}", req.display()));
    }
    pip_install_locked_or_ranges(
        &requirements_lock_path(),
        &req,
        "pip-install.log",
        "pip-install-fallback.log",
        &mut on_line,
    )?;
    save_core_hash();

    // OCR dependencies (rapidocr, pypdfium2, opencv-python-headless) — optional.
    // These may fail on platforms without compatible wheels.
    let ocr_req = requirements_ocr_path();
    if ocr_req.exists() {
        let result = pip_install_locked_or_ranges(
            &requirements_ocr_lock_path(),
            &ocr_req,
            "pip-install-ocr.log",
            "pip-install-ocr-fallback.log",
            &mut on_line,
        );
        match result {
            Ok(_) => {
                log::info!("OCR dependencies installed successfully");
                // Success: write the success hash and remove any stale failure marker.
                save_ocr_hash();
            }
            Err(e) => {
                let unsupported = is_unsupported_platform_error(&e);
                log::warn!(
                    "OCR dependencies failed to install (non-fatal, unsupported={}): {}",
                    unsupported,
                    e
                );
                on_line(
                    "Note: OCR packages unavailable on this platform — scanned PDF support disabled",
                );
                if let Some(fp) = ocr_deps_fingerprint() {
                    handle_optional_failure_in(
                        &laya_home(),
                        &fp,
                        unsupported,
                        ".deps_hash_ocr_unsupported",
                        ".deps_hash_ocr_failed",
                        ".deps_hash_ocr_retries",
                    );
                }
            }
        }
    }

    // ML dependencies (torch, sentence-transformers, onnxruntime) — optional.
    // These may fail on platforms without compatible wheels (e.g., macOS x86_64).
    let ml_req = requirements_ml_path();
    if ml_req.exists() {
        // uv runs quiet (no live progress bar in non-TTY), so the torch wheel
        // (~hundreds of MB) downloads with no output. Surface a hint so the
        // footer holds an explanatory message instead of looking frozen.
        on_line("Downloading large ML packages (torch, sentence-transformers) — this can take several minutes...");
        let result = pip_install_locked_or_ranges(
            &requirements_ml_lock_path(),
            &ml_req,
            "pip-install-ml.log",
            "pip-install-ml-fallback.log",
            &mut on_line,
        );
        match result {
            Ok(_) => {
                log::info!("ML dependencies installed successfully");
                save_ml_hash();
            }
            Err(e) => {
                let unsupported = is_unsupported_platform_error(&e);
                log::warn!(
                    "ML dependencies failed to install (non-fatal, unsupported={}): {}",
                    unsupported,
                    e
                );
                on_line(
                    "Note: ML packages unavailable on this platform — local embeddings disabled",
                );
                if let Some(fp) = ml_deps_fingerprint() {
                    handle_optional_failure_in(
                        &laya_home(),
                        &fp,
                        unsupported,
                        ".deps_hash_ml_unsupported",
                        ".deps_hash_ml_failed",
                        ".deps_hash_ml_retries",
                    );
                }
            }
        }
    }

    Ok(())
}

// ── Engine spawning ─────────────────────────────────────────────────────

/// Spawn the engine process.
///
/// Dev mode: uses the repo's engine/.venv/bin/python.
/// Prod mode: uses ~/.laya/venv/bin/python with bundled engine source.
pub fn spawn_engine() -> Result<Child, String> {
    if cfg!(dev) {
        return spawn_dev_engine();
    }
    spawn_prod_engine()
}

fn spawn_dev_engine() -> Result<Child, String> {
    let engine = engine_source_dir();
    let python = engine.join(if cfg!(target_os = "windows") {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    });

    if !python.exists() {
        return Err(format!("Dev venv not found at {}", python.display()));
    }

    log::info!("Spawning engine (dev): {} -m laya.main", python.display());

    let mut cmd = Command::new(&python);
    no_window(&mut cmd);
    cmd.arg("-m")
        .arg("laya.main")
        .current_dir(&engine)
        .env("LAYA_PARENT_PID", std::process::id().to_string())
        .env(crate::ENGINE_TOKEN_ENV, crate::engine_token())
        .env(crate::N8N_TOKEN_ENV, crate::n8n_token());

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            // Make the engine its OWN process-group leader (pgid == its own pid).
            // In dev, `uvicorn --reload` spawns a multiprocessing WORKER
            // subprocess that actually holds laya.db and the :8420 socket — that
            // worker is our GRANDCHILD. Signalling only the direct child (the
            // reload supervisor) on quit leaves the worker orphaned, keeping the
            // DB open and the port bound. Owning a dedicated group lets the Exit
            // handler kill(-pgid) the entire engine subtree in one shot.
            // (The old setpgid(0, getppid()) tried to JOIN laya-app's group, but
            // laya-app is usually not a group leader — the dev shell owns the
            // group — so it silently failed and left us no reliable group handle.)
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to spawn engine: {e}"))
}

fn spawn_prod_engine() -> Result<Child, String> {
    let python = venv_python();
    if !python.exists() {
        return Err("Managed venv not ready — run setup first".to_string());
    }

    let engine = engine_source_dir();
    if !engine.join("laya").join("main.py").exists() {
        return Err(format!("Engine source not found at {}", engine.display()));
    }

    log::info!(
        "Spawning engine: {} -m laya.main (engine: {})",
        python.display(),
        engine.display()
    );

    let log_dir = laya_home().join("logs");
    crate::fs_private::mkdir_private(&log_dir)
        .map_err(|e| format!("Failed to create log dir: {e}"))?;

    let mut cmd = Command::new(&python);
    no_window(&mut cmd);
    cmd.arg("-m")
        .arg("laya.main")
        .current_dir(&engine)
        // Pipe stdout/stderr so pipe_to_rotating() can capture them into a
        // size-capped, rotating engine-stdout.log (see below).
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Prevent Python from writing __pycache__/*.pyc into the signed .app bundle,
        // which would invalidate the code signature.
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // LAYA_PARENT_PID lets the engine's parent-watchdog monitor the actual
        // laya-app process, not the intermediate Python launcher (uvicorn spawns
        // a worker subprocess on Windows, so os.getppid() points at the wrong PID).
        .env("LAYA_PARENT_PID", std::process::id().to_string())
        // The engine authenticates REST requests against this token.
        .env(crate::ENGINE_TOKEN_ENV, crate::engine_token())
        // The token n8n presents on the routes the bundled workflows call.
        .env(crate::N8N_TOKEN_ENV, crate::n8n_token());
    // AppImage env vars break even the venv Python (see sanitize_python_cmd).
    sanitize_python_cmd(&mut cmd);

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            // Own process group (pgid == our pid) so the Exit handler can
            // kill(-pgid) the whole engine subtree. Prod runs uvicorn without
            // --reload (single process), but this keeps dev/prod symmetric and
            // still cleanly reaps any helper subprocesses the engine spawns.
            // See spawn_dev_engine() for the full rationale.
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn engine: {e}"))?;

    // Capture the engine's stdout/stderr into a size-capped, rotating log so
    // engine-stdout.log can't grow unbounded within a long session (the old
    // File::create sink was only truncated at launch). 10 MB × 3 backups.
    if let Err(e) = crate::rotating_log::pipe_to_rotating(
        &mut child,
        &log_dir,
        "engine-stdout.log",
        10 * 1024 * 1024,
        3,
    ) {
        log::warn!("Failed to set up rotating engine log capture: {e}");
    }

    Ok(child)
}

/// Outcome of waiting for a freshly spawned engine to answer `/health`.
pub enum EngineWait {
    Ready,
    /// The engine process exited before `/health` ever answered. `status` is
    /// the exit status description (`exit status: 1`, `signal: 9`) and
    /// `last_line` is the final non-empty line it wrote to stdout/stderr —
    /// for a Python crash that is the `SomeError: ...` line of the traceback.
    Exited {
        status: String,
        last_line: Option<String>,
    },
    TimedOut,
}

impl EngineWait {
    /// One-line, user-facing description suitable for the setup screen. The
    /// last log line is included verbatim because the setup screen is often
    /// the only thing a user looks at before filing a bug report.
    pub fn describe(&self) -> String {
        match self {
            EngineWait::Ready => "Engine is running".to_string(),
            EngineWait::TimedOut => "Engine started but is not responding".to_string(),
            EngineWait::Exited { status, last_line } => {
                // Dev mode inherits the terminal instead of piping into the
                // log file, so the traceback is only in the terminal.
                let where_to_look = if cfg!(dev) {
                    "the terminal running the app".to_string()
                } else {
                    engine_stdout_log_path().display().to_string()
                };
                match last_line {
                    Some(line) => format!(
                        "Engine exited during startup ({status}): {line} — full traceback in {where_to_look}"
                    ),
                    None => format!(
                        "Engine exited during startup ({status}) — see {where_to_look}"
                    ),
                }
            }
        }
    }
}

/// Where `spawn_prod_engine` captures the engine's stdout/stderr.
fn engine_stdout_log_path() -> PathBuf {
    laya_home().join("logs").join("engine-stdout.log")
}

/// The most informative line of the captured engine log, trimmed to a length
/// that still fits on the setup screen.
///
/// Returns `None` in dev mode: `spawn_dev_engine` inherits the terminal
/// instead of piping into the log, so any file present was written by an
/// earlier packaged run and would describe the wrong process.
fn engine_log_last_line() -> Option<String> {
    if cfg!(dev) {
        return None;
    }
    let content = std::fs::read_to_string(engine_stdout_log_path()).ok()?;
    let line = pick_error_line(&content)?;
    const MAX: usize = 300;
    if line.chars().count() > MAX {
        Some(format!("{}…", line.chars().take(MAX).collect::<String>()))
    } else {
        Some(line.to_string())
    }
}

/// Choose the line that best explains a crash. A Python traceback ends with
/// `SomeError: message`, but interpreter warnings emitted at shutdown append
/// their source context (`  warnings.warn(`) after it, so the literal last
/// line is often noise. Prefer the last line that reads as an exception or an
/// `ERROR`/`CRITICAL` log line, and fall back to the last non-empty line.
fn pick_error_line(content: &str) -> Option<&str> {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|l| looks_like_error_line(l))
        .or_else(|| lines.last())
        .copied()
}

fn looks_like_error_line(line: &str) -> bool {
    if line.starts_with("ERROR") || line.starts_with("CRITICAL") || line.starts_with("FATAL") {
        return true;
    }
    // `pkg.mod.NameError: detail` or a bare `KeyboardInterrupt`.
    let head = line.split(':').next().unwrap_or("");
    let is_dotted_ident = !head.is_empty()
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    is_dotted_ident
        && ["Error", "Exception", "Exit", "Interrupt"]
            .iter()
            .any(|suffix| head.ends_with(suffix))
}

/// Poll the engine's /health endpoint until it responds, the engine process
/// exits, or the timeout elapses.
///
/// `engine` is the shared child handle (the `EngineProcess` state). Checking it
/// each iteration distinguishes "crashed at import" from "still booting": an
/// engine that dies on startup (e.g. an ImportError from a bad dependency
/// resolution) would otherwise sit through the full timeout and surface as a
/// generic "not responding", with the real traceback buried in the log file.
pub fn wait_for_engine(
    timeout: Duration,
    engine: Option<&std::sync::Mutex<Option<Child>>>,
) -> EngineWait {
    let start = std::time::Instant::now();
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();

    while start.elapsed() < timeout {
        if let Some(exit) = engine.and_then(child_exit_status) {
            log::error!("Engine process exited before becoming healthy: {exit}");
            // The log-capture threads copy the pipes until the child closes
            // them; give them a moment to land the traceback's final lines.
            std::thread::sleep(Duration::from_millis(300));
            return EngineWait::Exited {
                status: exit,
                last_line: engine_log_last_line(),
            };
        }

        match client.get(format!("{}/health", engine_url())).send() {
            Ok(resp) if resp.status().is_success() => {
                log::info!("Engine is ready");
                return EngineWait::Ready;
            }
            _ => {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    log::error!("Engine failed to start within {:?}", timeout);
    EngineWait::TimedOut
}

/// Non-blocking check that the shared engine child exists and has not exited.
pub fn child_is_running(engine: &std::sync::Mutex<Option<Child>>) -> bool {
    let Ok(mut guard) = engine.try_lock() else {
        return false;
    };
    match guard.as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => false,
    }
}

/// Non-blocking check of the shared engine child. Returns the exit status
/// description if the process has already terminated, `None` if it is still
/// running, was never stored, or the lock is unavailable.
fn child_exit_status(engine: &std::sync::Mutex<Option<Child>>) -> Option<String> {
    let mut guard = engine.try_lock().ok()?;
    let child = guard.as_mut()?;
    match child.try_wait() {
        Ok(Some(status)) => Some(status.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn locked_installs_require_hashes_and_range_installs_do_not() {
        let req = Path::new("requirements.lock");
        let py = Path::new("python");
        let has = |args: &[String]| args.iter().any(|a| a == "--require-hashes");

        assert!(has(&uv_install_args(req, py, ReqKind::Locked)));
        assert!(has(&pip_install_args(req, ReqKind::Locked)));
        assert!(!has(&uv_install_args(req, py, ReqKind::Ranges)));
        assert!(!has(&pip_install_args(req, ReqKind::Ranges)));

        // Wheels-only applies to both kinds.
        for args in [
            uv_install_args(req, py, ReqKind::Locked),
            uv_install_args(req, py, ReqKind::Ranges),
            pip_install_args(req, ReqKind::Locked),
            pip_install_args(req, ReqKind::Ranges),
        ] {
            let i = args
                .iter()
                .position(|a| a == "--only-binary")
                .expect("wheels only");
            assert_eq!(args[i + 1], ":all:");
        }
    }

    /// Runs `install_locked_or_ranges` with a fake installer whose result for
    /// the lock is `lock_result`; returns the outcome and the attempts made.
    fn run_locked_or_ranges(
        lock_exists: bool,
        lock_result: Result<bool, String>,
        ranges_result: Result<bool, String>,
    ) -> (
        Result<bool, String>,
        Vec<(String, ReqKind, String)>,
        Vec<String>,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "laya-lock-fallback-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("requirements.lock");
        let req = dir.join("requirements.txt");
        std::fs::remove_file(&lock).ok();
        if lock_exists {
            std::fs::write(&lock, "mcp==1.26.0\n").unwrap();
        }

        let mut attempts = Vec::new();
        let mut notes = Vec::new();
        let result = install_locked_or_ranges(
            &lock,
            &req,
            "pip-install.log",
            "pip-install-fallback.log",
            &mut |line| notes.push(line.to_string()),
            &mut |file, kind, log| {
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                attempts.push((name, kind, log.to_string()));
                match kind {
                    ReqKind::Locked => lock_result.clone(),
                    ReqKind::Ranges => ranges_result.clone(),
                }
            },
        );
        std::fs::remove_dir_all(&dir).ok();
        (result, attempts, notes)
    }

    #[test]
    fn usable_lock_is_the_only_install_attempt() {
        let (result, attempts, notes) = run_locked_or_ranges(true, Ok(true), Ok(true));
        assert_eq!(result, Ok(true));
        assert_eq!(
            attempts,
            vec![(
                "requirements.lock".to_string(),
                ReqKind::Locked,
                "pip-install.log".to_string()
            )]
        );
        assert!(notes.is_empty());
    }

    /// A lock that cannot be installed on this machine must not fail setup.
    #[test]
    fn unusable_lock_falls_back_to_resolving_the_requirements_file() {
        let (result, attempts, notes) =
            run_locked_or_ranges(true, Err("no wheel for this platform".into()), Ok(true));
        assert_eq!(result, Ok(true));
        assert_eq!(
            attempts,
            vec![
                (
                    "requirements.lock".to_string(),
                    ReqKind::Locked,
                    "pip-install.log".to_string()
                ),
                // A separate log keeps the locked attempt's output for diagnosis.
                (
                    "requirements.txt".to_string(),
                    ReqKind::Ranges,
                    "pip-install-fallback.log".to_string()
                ),
            ]
        );
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn missing_lock_resolves_the_requirements_file() {
        let (result, attempts, _) = run_locked_or_ranges(false, Ok(true), Ok(true));
        assert_eq!(result, Ok(true));
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].1, ReqKind::Ranges);
    }

    #[test]
    fn failure_of_both_attempts_reports_the_fallback_error() {
        let (result, attempts, _) =
            run_locked_or_ranges(true, Err("lock failed".into()), Err("network down".into()));
        assert_eq!(result, Err("network down".to_string()));
        assert_eq!(attempts.len(), 2);
    }

    // ── deps_up_to_date_in orchestration tests ──────────────────────────────
    //
    // These tests write controlled hash files to a temp dir and exercise the
    // real deps_up_to_date_in() logic.  They rely on the production fingerprint
    // functions reading the actual repo requirements files, so they can only run
    // in a dev checkout where those files exist.  If a fingerprint returns None
    // (requirements file absent in an unusual checkout), the corresponding check
    // is skipped by design.

    fn write_hash(dir: &Path, name: &str, hash: &str) {
        std::fs::write(dir.join(name), hash).unwrap();
    }

    /// OCR never attempted (no success hash, no failure marker) → stale →
    /// installation is triggered.  This covers the first-ever launch scenario.
    #[test]
    fn ocr_never_attempted_triggers_install() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(_ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-a-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Core and ML succeeded; OCR failed — hash file absent.
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);

        assert!(
            !deps_up_to_date_in(&dir),
            "OCR never attempted must make deps_up_to_date return false"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ML never attempted (no success hash, no failure marker) → stale →
    /// installation is triggered.
    #[test]
    fn ml_never_attempted_triggers_install() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(_ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Core and OCR succeeded; ML failed — hash file absent.
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);

        assert!(
            !deps_up_to_date_in(&dir),
            "ML never attempted must make deps_up_to_date return false"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// OCR success + ML failure: OCR is recognised as current; overall state is
    /// stale (ML drives it), so a next-launch retry will re-attempt ML without
    /// OCR being considered stale itself.
    #[test]
    fn ocr_success_ml_failure_independent_state() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(_ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        // ML never attempted (no hash, no failure marker).

        // Overall: stale (ML not seen yet).
        assert!(!deps_up_to_date_in(&dir));

        // OCR hash on its own matches — OCR would not be retried if we could
        // skip it.  Verify by checking OCR individually.
        assert!(hash_matches(&dir.join(".deps_hash_ocr"), &ocr_fp));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// ML success + OCR failure: inverse of Test C.
    #[test]
    fn ml_success_ocr_failure_independent_state() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(_ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-d-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        // OCR never attempted.

        assert!(!deps_up_to_date_in(&dir));
        assert!(hash_matches(&dir.join(".deps_hash_ml"), &ml_fp));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// All optional installs succeed: subsequent launch skips all sets.
    #[test]
    fn all_succeed_subsequent_launch_skips_install() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);

        assert!(
            deps_up_to_date_in(&dir),
            "all hashes current must make deps_up_to_date return true"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stale hash (representing a changed lock file) invalidates only its own
    /// set; the other set's current hash is unaffected.
    #[test]
    fn stale_hash_invalidates_only_its_own_set() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-orch-f-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // All current → up to date.
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        assert!(deps_up_to_date_in(&dir));

        // Stale OCR hash (simulates a changed OCR lock) → stale overall.
        write_hash(&dir, ".deps_hash_ocr", "stale_ocr");
        assert!(!deps_up_to_date_in(&dir));
        // ML and core still current.
        assert!(hash_matches(&dir.join(".deps_hash_ml"), &ml_fp));
        assert!(hash_matches(&dir.join(".deps_hash"), &core_fp));

        // Restore OCR, stale ML → stale overall.
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        write_hash(&dir, ".deps_hash_ml", "stale_ml");
        assert!(!deps_up_to_date_in(&dir));
        assert!(hash_matches(&dir.join(".deps_hash_ocr"), &ocr_fp));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// OCR path helpers resolve relative to the engine source directory.
    #[test]
    fn ocr_path_helpers_resolve_under_engine_source() {
        let base = engine_source_dir();
        assert_eq!(requirements_ocr_path(), base.join("requirements-ocr.txt"));
        assert_eq!(
            requirements_ocr_lock_path(),
            base.join("requirements-ocr.lock")
        );
    }

    /// OCR requirements and lock are part of the dependency fingerprint, so a
    /// change to either invalidates the stored hash and triggers reinstall.
    #[test]
    fn fingerprint_includes_ocr_files() {
        let dir = std::env::temp_dir().join(format!("laya-fp-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = dir.join("requirements.txt");
        let ocr_lock = dir.join("requirements-ocr.lock");
        std::fs::write(&core, "mcp>=1.0.0,<2\n").unwrap();
        std::fs::write(&ocr_lock, "rapidocr==3.10.0\n").unwrap();
        let optional = [ocr_lock.clone()];

        let before = deps_fingerprint(&core, &optional).expect("readable");
        std::fs::write(&ocr_lock, "rapidocr==3.11.0\n").unwrap();
        assert_ne!(deps_fingerprint(&core, &optional), Some(before));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Core fingerprint covers only core files; changing an optional file does
    /// not change the core hash (independent invalidation per set).
    #[test]
    fn core_fingerprint_excludes_optional_files() {
        let dir = std::env::temp_dir().join(format!("laya-fp-core-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let core_txt = dir.join("requirements.txt");
        let core_lock = dir.join("requirements.lock");
        let ocr_lock = dir.join("requirements-ocr.lock");
        std::fs::write(&core_txt, "mcp>=1.0.0\n").unwrap();
        std::fs::write(&core_lock, "mcp==1.26.0\n").unwrap();
        std::fs::write(&ocr_lock, "rapidocr==3.10.0\n").unwrap();

        // Core fingerprint: only core txt + core lock.
        let fp_before = deps_fingerprint(&core_txt, &[core_lock.clone()]).unwrap();

        // Changing the OCR lock must not affect the core fingerprint.
        std::fs::write(&ocr_lock, "rapidocr==3.11.0\n").unwrap();
        assert_eq!(
            deps_fingerprint(&core_txt, &[core_lock.clone()]),
            Some(fp_before),
            "core fingerprint changed when OCR lock changed"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// ML fingerprint includes the core lock so a core relock (which also
    /// updates the ML lock via -c) invalidates the ML fingerprint.
    #[test]
    fn ml_fingerprint_includes_core_lock() {
        let dir = std::env::temp_dir().join(format!("laya-fp-ml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ml_txt = dir.join("requirements-ml.txt");
        let ml_lock = dir.join("requirements-ml.lock");
        let core_lock = dir.join("requirements.lock");
        std::fs::write(&ml_txt, "torch>=2.0.0\n").unwrap();
        std::fs::write(&ml_lock, "torch==2.5.0\n").unwrap();
        std::fs::write(&core_lock, "mcp==1.26.0\n").unwrap();

        let fp_before = deps_fingerprint(&ml_txt, &[ml_lock.clone(), core_lock.clone()]).unwrap();

        std::fs::write(&core_lock, "mcp==1.30.0\n").unwrap();
        assert_ne!(
            deps_fingerprint(&ml_txt, &[ml_lock, core_lock]),
            Some(fp_before),
            "ML fingerprint did not change when core lock changed"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// OCR fingerprint includes the core lock (same rationale as ML).
    #[test]
    fn ocr_fingerprint_includes_core_lock() {
        let dir = std::env::temp_dir().join(format!("laya-fp-ocr2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ocr_txt = dir.join("requirements-ocr.txt");
        let ocr_lock = dir.join("requirements-ocr.lock");
        let core_lock = dir.join("requirements.lock");
        std::fs::write(&ocr_txt, "rapidocr>=3.10.0\n").unwrap();
        std::fs::write(&ocr_lock, "rapidocr==3.10.0\n").unwrap();
        std::fs::write(&core_lock, "mcp==1.26.0\n").unwrap();

        let fp_before = deps_fingerprint(&ocr_txt, &[ocr_lock.clone(), core_lock.clone()]).unwrap();

        std::fs::write(&core_lock, "mcp==1.30.0\n").unwrap();
        assert_ne!(
            deps_fingerprint(&ocr_txt, &[ocr_lock, core_lock]),
            Some(fp_before),
            "OCR fingerprint did not change when core lock changed"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A missing primary requirements file makes the fingerprint absent,
    /// which causes deps_up_to_date() to report the set as stale.
    #[test]
    fn fingerprint_absent_when_requirements_file_missing() {
        let dir = std::env::temp_dir().join(format!("laya-fp-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let absent = dir.join("requirements-ocr.txt");
        let lock = dir.join("requirements.lock");
        std::fs::write(&lock, "mcp==1.26.0\n").unwrap();

        assert_eq!(
            deps_fingerprint(&absent, &[lock]),
            None,
            "fingerprint should be None when primary file is absent"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A relock changes installed versions without touching requirements.txt,
    /// so it must invalidate the stored hash and trigger a reinstall.
    #[test]
    fn deps_fingerprint_changes_when_a_lock_changes() {
        let dir = std::env::temp_dir().join(format!("laya-deps-fp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = dir.join("requirements.txt");
        let lock = dir.join("requirements.lock");
        let missing = dir.join("requirements-ml.lock");
        std::fs::write(&core, "mcp>=1.0.0,<2\n").unwrap();
        std::fs::write(&lock, "mcp==1.26.0\n").unwrap();
        let optional = [lock.clone(), missing];

        let before = deps_fingerprint(&core, &optional).expect("core readable");
        assert_eq!(deps_fingerprint(&core, &optional).as_ref(), Some(&before));

        std::fs::write(&lock, "mcp==1.30.0\n").unwrap();
        assert_ne!(deps_fingerprint(&core, &optional), Some(before));

        assert_eq!(deps_fingerprint(&dir.join("absent.txt"), &optional), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn probe(minor: u32, version: &str, platform: &str) -> PythonProbe {
        PythonProbe {
            minor,
            version: version.into(),
            platform: platform.into(),
            executable: PathBuf::from("python"),
        }
    }

    #[test]
    fn parse_probe_output_reads_all_fields_including_spaced_path() {
        let out = "3\r\n12\r\n3.12.13\r\nwin-amd64\r\nC:\\Program Files\\Python312\\python.exe\r\n";
        let p = parse_probe_output(out).expect("parses");
        assert_eq!(p.minor, 12);
        assert_eq!(p.version, "3.12.13");
        assert_eq!(p.platform, "win-amd64");
        assert_eq!(
            p.executable,
            PathBuf::from("C:\\Program Files\\Python312\\python.exe")
        );
    }

    #[test]
    fn parse_probe_output_rejects_non_python3_and_garbage() {
        assert_eq!(
            parse_probe_output("2\n7\n2.7.18\nlinux-x86_64\n/usr/bin/python\n"),
            None
        );
        assert_eq!(
            parse_probe_output("Python was not found; run without arguments...\n"),
            None
        );
        assert_eq!(parse_probe_output("3\n12\n3.12.1\nwin-amd64\n"), None); // truncated
    }

    /// Issue #14: ARM64 Python 3.15 on Windows-on-ARM was accepted and every
    /// wheels-only install then failed.
    #[test]
    fn rejects_issue_14_interpreter() {
        let err =
            check_python_supported(&probe(15, "3.15.0rc2", "win-arm64"), Some(MAX_PYTHON_MINOR))
                .unwrap_err();
        assert!(err.contains("newer than the latest tested"), "{err}");
    }

    #[test]
    fn rejects_too_new_system_python_even_on_supported_platform() {
        assert!(
            check_python_supported(&probe(15, "3.15.0", "win-amd64"), Some(MAX_PYTHON_MINOR))
                .is_err()
        );
        assert!(check_python_supported(
            &probe(15, "3.15.0", "macosx-11.0-arm64"),
            Some(MAX_PYTHON_MINOR)
        )
        .is_err());
    }

    /// No regression for existing installs: 3.14 (e.g. Homebrew on Apple
    /// Silicon) was accepted by the old second pass and must still be —
    /// both for detection and for keeping an existing venv.
    #[test]
    fn python_3_14_is_second_pass_only() {
        let p = probe(14, "3.14.2", "macosx-14.0-arm64");
        assert!(check_python_supported(&p, Some(PREFERRED_MAX_PYTHON_MINOR)).is_err());
        assert_eq!(check_python_supported(&p, Some(MAX_PYTHON_MINOR)), Ok(()));
    }

    #[test]
    fn rejects_platforms_without_wheels_even_at_supported_version() {
        for plat in ["win-arm64", "win32"] {
            let err = check_python_supported(&probe(12, "3.12.13", plat), Some(MAX_PYTHON_MINOR))
                .unwrap_err();
            assert!(err.contains(plat), "{err}");
        }
    }

    #[test]
    fn accepts_supported_interpreters() {
        for (minor, plat) in [
            (10, "win-amd64"),
            (13, "win-amd64"),
            (12, "macosx-11.0-arm64"),
            (12, "macosx-10.13-universal2"),
            (11, "linux-aarch64"),
            (12, "linux-x86_64"),
        ] {
            let p = probe(minor, &format!("3.{minor}.0"), plat);
            assert_eq!(
                check_python_supported(&p, Some(MAX_PYTHON_MINOR)),
                Ok(()),
                "{plat} 3.{minor}"
            );
        }
    }

    #[test]
    fn rejects_too_old_python() {
        assert!(check_python_supported(&probe(9, "3.9.18", "win-amd64"), None).is_err());
    }

    /// venv_is_usable() applies MAX_PYTHON_MINOR, so a venv built from the
    /// managed runtime would be rebuilt on every launch if the pin exceeded it.
    #[test]
    fn managed_python_pin_is_within_supported_range() {
        let minor: u32 = crate::runtime::PYTHON_VERSION
            .split('.')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (MIN_PYTHON_MINOR..=MAX_PYTHON_MINOR).contains(&minor),
            "runtime::PYTHON_VERSION {} is outside 3.{}–3.{}",
            crate::runtime::PYTHON_VERSION,
            MIN_PYTHON_MINOR,
            MAX_PYTHON_MINOR
        );
    }

    /// The managed runtime has no version ceiling in find_python(), but the
    /// platform check still applies.
    #[test]
    fn no_ceiling_mode_still_checks_platform() {
        assert_eq!(
            check_python_supported(&probe(15, "3.15.0", "win-amd64"), None),
            Ok(())
        );
        assert!(check_python_supported(&probe(12, "3.12.13", "win-arm64"), None).is_err());
    }

    /// A child that dies before ever answering `/health` must be reported as
    /// `Exited` with its exit status, not as a timeout.
    #[cfg(unix)]
    #[test]
    fn wait_for_engine_reports_child_exit() {
        let child = Command::new("sh")
            .args(["-c", "echo 'ImportError: boom' >&2; exit 3"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");
        let engine = Mutex::new(Some(child));
        // Let the child finish so the exit check fires on the first poll,
        // regardless of whether a real engine happens to be listening.
        std::thread::sleep(Duration::from_millis(200));

        let outcome = wait_for_engine(Duration::from_secs(5), Some(&engine));
        match outcome {
            EngineWait::Exited { status, .. } => assert!(status.contains('3'), "status: {status}"),
            EngineWait::Ready => panic!("dead child reported as ready"),
            EngineWait::TimedOut => panic!("dead child reported as timeout"),
        }
    }

    #[test]
    fn pick_error_line_prefers_exception_over_trailing_warning_context() {
        let log = "Traceback (most recent call last):\n  File \"x.py\", line 1\n\
ImportError: cannot import name 'McpError' from 'mcp.shared.exceptions'\n\
/usr/lib/python3.13/multiprocessing/resource_tracker.py:324: UserWarning: leaked semaphore\n\
  warnings.warn(\n";
        assert_eq!(
            pick_error_line(log),
            Some("ImportError: cannot import name 'McpError' from 'mcp.shared.exceptions'")
        );
    }

    #[test]
    fn pick_error_line_recognises_uvicorn_bind_error() {
        let log = "INFO:     Will watch for changes\n\
ERROR:    [Errno 48] error while attempting to bind on address ('127.0.0.1', 8420): address already in use\n\
INFO:     Waiting for child process\n";
        assert!(pick_error_line(log).unwrap().starts_with("ERROR:"));
    }

    #[test]
    fn pick_error_line_falls_back_to_last_nonempty_line() {
        assert_eq!(pick_error_line("hello\nworld\n\n"), Some("world"));
        assert_eq!(pick_error_line("\n \n"), None);
    }

    /// A child that is still running is never reported as `Exited`; with no
    /// engine listening the wait simply times out.
    #[cfg(unix)]
    #[test]
    fn wait_for_engine_does_not_mistake_running_child_for_exit() {
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let engine = Mutex::new(Some(child));

        let outcome = wait_for_engine(Duration::from_millis(1200), Some(&engine));
        assert!(!matches!(outcome, EngineWait::Exited { .. }));

        if let Some(mut child) = engine.lock().ok().and_then(|mut g| g.take()) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    // ── Failure-marker, retry and bundle-integrity tests ─────────────────

    // Write a cooldown-format failure marker (fp + past timestamp).
    fn write_cooldown_marker(dir: &std::path::Path, name: &str, fp: &str, age_secs: u64) {
        let ts = now_secs().saturating_sub(age_secs);
        std::fs::write(dir.join(name), format!("{fp} {ts}")).unwrap();
    }

    fn write_full_bundle(dir: &std::path::Path, feature: &str) {
        let prefix = format!("requirements-{feature}");
        std::fs::write(dir.join(format!("{prefix}.txt")), "pkg>=1.0\n").unwrap();
        std::fs::write(dir.join(format!("{prefix}.lock")), "pkg==1.0.0\n").unwrap();
    }

    // ── Error classification ──────────────────────────────────────────────

    /// Only explicit "no matching wheel" messages are classified as unsupported.
    /// Generic solver errors (which can arise from transient network issues) are
    /// intentionally NOT matched.
    #[test]
    fn error_classification_conservative() {
        for msg in [
            "package doesn't have a matching wheel for this platform",
            "package does not have a matching wheel",
        ] {
            assert!(
                is_unsupported_platform_error(msg),
                "should classify as unsupported: {msg}"
            );
        }
        for msg in [
            "error: No solution found when resolving dependencies",
            "ERROR: Could not find a version that satisfies the requirement torch==2.3.1",
            "No matching distribution found for torch==2.3.1",
            "error: Request error: Connection timed out",
            "Network error: temporary DNS failure",
            "Disk full",
            "pip install failed (exit code 1).",
        ] {
            assert!(
                !is_unsupported_platform_error(msg),
                "should NOT classify as unsupported: {msg}"
            );
        }
    }

    // ── Unsupported-platform semantics ────────────────────────────────────

    /// Unsupported error writes the _unsupported marker immediately and
    /// suppresses all further install attempts for the current requirements.
    #[test]
    fn unsupported_ocr_suppresses_on_first_failure() {
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-unsup-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);

        handle_optional_failure_in(
            &dir,
            &ocr_fp,
            true,
            ".deps_hash_ocr_unsupported",
            ".deps_hash_ocr_failed",
            ".deps_hash_ocr_retries",
        );

        assert!(
            dir.join(".deps_hash_ocr_unsupported").exists(),
            "unsupported marker must be written"
        );
        assert!(
            !dir.join(".deps_hash_ocr_failed").exists(),
            "no cooldown marker for unsupported"
        );
        assert!(
            !dir.join(".deps_hash_ocr_retries").exists(),
            "no retry counter for unsupported"
        );
        assert!(deps_up_to_date_in(&dir), "startup must not be blocked");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Unsupported ML error immediately suppresses without touching OCR state.
    #[test]
    fn unsupported_ml_suppresses_on_first_failure() {
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-unsup-ml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);

        handle_optional_failure_in(
            &dir,
            &ml_fp,
            true,
            ".deps_hash_ml_unsupported",
            ".deps_hash_ml_failed",
            ".deps_hash_ml_retries",
        );

        assert!(dir.join(".deps_hash_ml_unsupported").exists());
        assert!(deps_up_to_date_in(&dir));
        assert!(hash_matches(&dir.join(".deps_hash_ocr"), &ocr_fp));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Requirements change invalidates the unsupported marker — the set is
    /// retried when new requirements are deployed (e.g., new wheels released).
    #[test]
    fn requirements_change_invalidates_unsupported_marker() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        if ocr_deps_fingerprint().is_none() {
            return;
        }

        let dir = std::env::temp_dir().join(format!("laya-unsup-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        write_hash(&dir, ".deps_hash_ocr_unsupported", "old_fingerprint_hash");

        assert!(
            !deps_up_to_date_in(&dir),
            "stale unsupported marker must trigger re-attempt"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── Core startup not blocked when optional set is in any failed state ─

    /// Core starts even when OCR has an unsupported marker.
    #[test]
    fn core_ready_when_ocr_unsupported() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-ready-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        write_hash(&dir, ".deps_hash_ocr_unsupported", &ocr_fp);

        assert!(
            deps_up_to_date_in(&dir),
            "unsupported OCR must not block startup"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Core starts even when ML is in a cooldown window.
    #[test]
    fn core_ready_when_ml_in_cooldown() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-mlcool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        // Cooldown marker 1 hour old — still within the 24h window.
        write_cooldown_marker(&dir, ".deps_hash_ml_failed", &ml_fp, 3600);

        assert!(deps_up_to_date_in(&dir), "cooldown must suppress startup");
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── Transient failure / cooldown semantics ────────────────────────────

    /// A transient failure below MAX_OPTIONAL_RETRIES writes no marker and
    /// leaves the set eligible for another attempt on the next launch.
    #[test]
    fn transient_ocr_failure_allows_retry_below_threshold() {
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-retry-ocr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);

        handle_optional_failure_in(
            &dir,
            &ocr_fp,
            false,
            ".deps_hash_ocr_unsupported",
            ".deps_hash_ocr_failed",
            ".deps_hash_ocr_retries",
        );

        assert!(
            !dir.join(".deps_hash_ocr_unsupported").exists(),
            "no unsupported marker"
        );
        assert!(
            !dir.join(".deps_hash_ocr_failed").exists(),
            "no cooldown marker yet"
        );
        assert!(
            dir.join(".deps_hash_ocr_retries").exists(),
            "counter written"
        );
        assert!(!deps_up_to_date_in(&dir), "set must still be retried");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Transient ML failure below threshold → eligible for retry.
    #[test]
    fn transient_ml_failure_allows_retry_below_threshold() {
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-retry-ml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);

        handle_optional_failure_in(
            &dir,
            &ml_fp,
            false,
            ".deps_hash_ml_unsupported",
            ".deps_hash_ml_failed",
            ".deps_hash_ml_retries",
        );

        assert!(!dir.join(".deps_hash_ml_failed").exists());
        assert!(!deps_up_to_date_in(&dir), "set must still be retried");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// After MAX_OPTIONAL_RETRIES transient failures the cooldown marker is
    /// written (not the unsupported marker) and startup is suppressed during the
    /// cooldown window.
    #[test]
    fn transient_failure_enters_cooldown_after_max_retries() {
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-maxretry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);

        for _ in 0..MAX_OPTIONAL_RETRIES {
            handle_optional_failure_in(
                &dir,
                &ocr_fp,
                false,
                ".deps_hash_ocr_unsupported",
                ".deps_hash_ocr_failed",
                ".deps_hash_ocr_retries",
            );
        }

        assert!(
            dir.join(".deps_hash_ocr_failed").exists(),
            "cooldown marker must be written after max retries"
        );
        assert!(
            !dir.join(".deps_hash_ocr_unsupported").exists(),
            "unsupported marker must NOT be written for transient exhaustion"
        );
        assert!(
            !dir.join(".deps_hash_ocr_retries").exists(),
            "retry counter removed"
        );
        assert!(deps_up_to_date_in(&dir), "cooldown must suppress startup");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// After the cooldown window expires the set becomes eligible for retry again.
    /// Uses `optional_set_current_at` with an injected clock to test without
    /// waiting 24 hours.
    #[test]
    fn transient_failure_eventually_retryable_after_cooldown() {
        let fp = "test_fingerprint_abc123";
        let success = std::env::temp_dir().join(format!("laya-cool-s-{}", std::process::id()));
        let unsupported = std::env::temp_dir().join(format!("laya-cool-u-{}", std::process::id()));
        let failed = std::env::temp_dir().join(format!("laya-cool-f-{}", std::process::id()));

        // Expired cooldown: timestamp 25 hours in the past.
        let expired_ts = now_secs().saturating_sub(RETRY_COOLDOWN_SECS + 3600);
        std::fs::write(&failed, format!("{fp} {expired_ts}")).unwrap();

        assert!(
            !optional_set_current_at(fp, &success, &unsupported, &failed, now_secs()),
            "expired cooldown must allow retry"
        );

        // Active cooldown: timestamp just written.
        let fresh_ts = now_secs();
        std::fs::write(&failed, format!("{fp} {fresh_ts}")).unwrap();
        assert!(
            optional_set_current_at(fp, &success, &unsupported, &failed, now_secs()),
            "active cooldown must suppress"
        );

        std::fs::remove_file(&failed).ok();
    }

    /// A successful install clears all failure state: unsupported marker,
    /// cooldown marker, and retry counter.
    #[test]
    fn success_clears_all_failure_state() {
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-clear-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash_ml_unsupported", &ml_fp);
        write_cooldown_marker(&dir, ".deps_hash_ml_failed", &ml_fp, 0);
        std::fs::write(dir.join(".deps_hash_ml_retries"), format!("{ml_fp} 2")).unwrap();

        save_ml_hash_in(&dir);

        assert!(hash_matches(&dir.join(".deps_hash_ml"), &ml_fp));
        assert!(!dir.join(".deps_hash_ml_unsupported").exists());
        assert!(!dir.join(".deps_hash_ml_failed").exists());
        assert!(!dir.join(".deps_hash_ml_retries").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A successful OCR install while ML is unsupported: OCR success hash is
    /// intact and startup is not blocked.
    #[test]
    fn successful_set_not_reinstalled_because_other_set_failed() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-indep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        handle_optional_failure_in(
            &dir,
            &ml_fp,
            true,
            ".deps_hash_ml_unsupported",
            ".deps_hash_ml_failed",
            ".deps_hash_ml_retries",
        );

        assert!(deps_up_to_date_in(&dir));
        assert!(hash_matches(&dir.join(".deps_hash_ocr"), &ocr_fp));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Requirements change invalidates a cooldown marker too — fresh requirements
    /// get a clean attempt regardless of whether the previous lock had a cooldown.
    #[test]
    fn requirements_change_invalidates_cooldown_marker() {
        let Some(core_fp) = core_deps_fingerprint() else {
            return;
        };
        let Some(ml_fp) = ml_deps_fingerprint() else {
            return;
        };
        let Some(ocr_fp) = ocr_deps_fingerprint() else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("laya-reqs-chg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_hash(&dir, ".deps_hash", &core_fp);
        write_hash(&dir, ".deps_hash_ml", &ml_fp);
        // Cooldown marker from OLD requirements (fingerprint mismatch).
        std::fs::write(
            dir.join(".deps_hash_ocr_failed"),
            format!("old_fp {}", now_secs()),
        )
        .unwrap();

        assert!(
            !deps_up_to_date_in(&dir),
            "stale cooldown marker must allow retry after requirements change"
        );

        write_hash(&dir, ".deps_hash_ocr", &ocr_fp);
        let _ = std::fs::remove_file(dir.join(".deps_hash_ocr_failed"));
        assert!(deps_up_to_date_in(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── Bundle integrity tests ────────────────────────────────────────────

    /// No bundle-features.txt (dev build or pre-manifest bundle) → no error.
    #[test]
    fn bundle_integrity_absent_manifest_returns_none() {
        let dir = std::env::temp_dir().join(format!("laya-bundle-absent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(check_bundle_integrity_in(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Manifest declares ml and ocr with all four files present → no error.
    #[test]
    fn bundle_integrity_declared_sets_present_returns_none() {
        let dir = std::env::temp_dir().join(format!("laya-bundle-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "ml\nocr\n").unwrap();
        write_full_bundle(&dir, "ml");
        write_full_bundle(&dir, "ocr");

        assert_eq!(check_bundle_integrity_in(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Manifest declares OCR, requirements file missing → packaging error.
    #[test]
    fn bundle_integrity_ocr_requirements_missing() {
        let dir = std::env::temp_dir().join(format!("laya-bundle-req-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "ocr\n").unwrap();
        std::fs::write(dir.join("requirements-ocr.lock"), "pkg==1.0.0\n").unwrap();

        let err = check_bundle_integrity_in(&dir).expect("should report error");
        assert!(err.contains("ocr"), "error must name the feature: {err}");
        assert!(
            err.contains("requirements file"),
            "error must name what is missing: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Manifest declares OCR, lock file missing → packaging error.
    #[test]
    fn bundle_integrity_ocr_lock_missing() {
        let dir =
            std::env::temp_dir().join(format!("laya-bundle-lock-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "ocr\n").unwrap();
        std::fs::write(dir.join("requirements-ocr.txt"), "rapidocr>=3.10\n").unwrap();

        let err = check_bundle_integrity_in(&dir).expect("should report error");
        assert!(err.contains("ocr"), "error must name the feature: {err}");
        assert!(
            err.contains("lock file"),
            "error must distinguish lock from requirements: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Manifest declares ML with files missing → error names ml.
    #[test]
    fn bundle_integrity_ml_files_missing() {
        let dir = std::env::temp_dir().join(format!("laya-bundle-ml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "ml\nocr\n").unwrap();
        write_full_bundle(&dir, "ocr");

        let err = check_bundle_integrity_in(&dir).expect("should report error");
        assert!(err.contains("ml"), "error must name ml: {err}");
        assert!(!err.contains("ocr"), "present set must not appear: {err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Unknown feature names in the manifest are silently skipped.
    #[test]
    fn bundle_integrity_unknown_feature_skipped() {
        let dir = std::env::temp_dir().join(format!("laya-bundle-unknown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "future_feature\nocr\n").unwrap();
        write_full_bundle(&dir, "ocr");

        assert_eq!(check_bundle_integrity_in(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Bundle-integrity errors surface through the same path check_environment()
    /// uses: check_bundle_integrity_in parameterised on the engine dir.
    #[test]
    fn bundle_error_surfaces_through_env_status_path() {
        let dir = std::env::temp_dir().join(format!("laya-status-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bundle-features.txt"), "ocr\n").unwrap();

        let err = check_bundle_integrity_in(&dir);
        assert!(
            err.is_some(),
            "check_bundle_integrity_in must report the packaging error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
