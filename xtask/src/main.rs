//! Project tasks, run as `cargo xtask <task>`:
//!
//! - `web` builds the browser clients for WebAssembly and writes their packages to `web/pkg`, each
//!   with a gzip copy of its WebAssembly (`<stem>_bg.wasm.gz`) for the server to send;
//! - `check` loads `.env`, then runs the licence check, formatting, lints, tests, the
//!   WebAssembly builds, the page script tests (with Node) and the check of installed editors;
//! - `licences`, `wasm` and `pages` run those parts of `check` on their own, so CI can run them
//!   side by side;
//! - `test` loads `.env`, then runs `cargo test` with the arguments given;
//! - `scale [-- <test name>]` loads `.env`, then runs the ignored scale tests (a library of
//!   100,000 files, a list of 100,000 items, and a type change of a list of 1,000,000 items) in
//!   a debug build with the test-only list generator, one at a time, printing the times they
//!   measure; a name runs only the tests that match it;
//! - `editors <list|build|compress|verify>` builds an editor from its fork and installs it into
//!   `editors/<id>`, with Brotli and gzip copies of its files; `compress` adds the copies to an
//!   editor already installed;
//! - `fake-secret-provider --port <n> --token-file <path>` serves the outside secret provider
//!   contract from memory on 127.0.0.1 only, for development: the token file is made, with a
//!   random token, when it does not exist;
//! - `fake-icap [--port 1344] [--preview 1024|none] [--slow] [--fail]` runs a small ICAP
//!   server for development: content holding the EICAR test string is infected, anything else
//!   clean;
//! - `fake-graph [--port 8210] [--files 50] [--secret-file PATH]` serves a fake Microsoft Graph
//!   and sign-in service on 127.0.0.1 (the port and the next one, for downloads) with a sample
//!   SharePoint library, for development; it prints the base addresses and a test client id,
//!   and writes the test secret to a file whose path it prints;
//! - `fake-github [--port 8211] [--owner o] [--repo r] [--branch b] [--files 20]` serves a fake
//!   GitHub REST API (reads and the Git Data writes) on 127.0.0.1 with a sample repository, for
//!   development; it prints the address to give as `SHARECRAFT_GITHUB_API`;
//! - `package [--out DIR]` makes a ready-to-run Windows package (release builds, the pages, the
//!   editors and a private PostgreSQL) and zips it; see `package.rs`.

mod editors;
// Also included by the server's tests, which use the parts the command does not.
#[allow(dead_code)]
mod fake_icap;
// Also included by the server's tests, which use the parts the command does not.
mod fake_github;
#[allow(dead_code)]
mod fake_graph;
mod fake_secret_provider;
mod installer;
mod package;
mod tls_proxy;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const WASM_TARGET: &str = "wasm32-unknown-unknown";
/// Crates that must keep compiling for the browser.
const WASM_CRATES: [&str; 7] = [
    "collab-core",
    "collab-live",
    "collab-text",
    "protocol",
    "table-client",
    "table-core",
    "web-client",
];
/// A WebAssembly package `web` builds into `web/pkg`.
struct WebPackage {
    /// The crate.
    krate: &'static str,
    /// The file stem cargo and wasm-bindgen give its output.
    stem: &'static str,
    /// The cargo profile it is built with; a profile's output is in a folder of its name.
    profile: &'static str,
    /// Whether wasm-bindgen removes the names and producers sections.
    slim: bool,
    /// The most its WebAssembly may weigh, in bytes, before compression.
    limit: Option<usize>,
}

const WEB_PACKAGES: [WebPackage; 2] = [
    WebPackage {
        krate: "web-client",
        stem: "web_client",
        profile: "release",
        slim: false,
        limit: None,
    },
    WebPackage {
        krate: "table-client",
        stem: "table_client",
        profile: "page",
        slim: true,
        limit: Some(800_000),
    },
];

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let task = std::env::args().nth(1);
    let result = match task.as_deref() {
        Some("web") => web(),
        Some("check") => check(),
        // The parts of `check`, one at a time, for CI jobs that run them side by side.
        Some("licences") => workspace_root().and_then(|root| check_licences(&root)),
        Some("wasm") => check_wasm(),
        Some("pages") => workspace_root().and_then(|root| check_page_scripts(&root)),
        Some("test") => test(std::env::args_os().skip(2)),
        Some("scale") => scale(&std::env::args_os().skip(2).collect::<Vec<_>>()),
        Some("editors") => editors::dispatch(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("fake-icap") => fake_icap::run(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("fake-graph") => fake_graph::run(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("fake-github") => fake_github::run(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("fake-secret-provider") => {
            fake_secret_provider::run(&std::env::args().skip(2).collect::<Vec<_>>())
        }
        Some("package") => package::run_package(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("installer") => installer::run_installer(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("tls-proxy") => tls_proxy::run(&std::env::args().skip(2).collect::<Vec<_>>()),
        _ => Err(
            "usage: cargo xtask <web|check|licences|wasm|pages|test|scale|editors|fake-icap|fake-graph|fake-github|fake-secret-provider|package|installer|tls-proxy>"
                .to_owned(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Builds `web-client` and `table-client` in release mode, in turn, and generates their JavaScript
/// bindings in `web/pkg`, with a gzip copy of each WebAssembly file beside it
/// (`<stem>_bg.wasm.gz`), which the server sends to browsers that accept gzip. Prints each
/// WebAssembly size and its gzipped size; fails when one is over its limit, and then that
/// package has no copy.
fn web() -> Result<()> {
    let root = workspace_root()?;
    let lock = std::fs::read_to_string(root.join("Cargo.lock"))
        .map_err(|e| format!("cannot read Cargo.lock: {e}"))?;
    let version =
        locked_version(&lock, "wasm-bindgen").ok_or("Cargo.lock does not list wasm-bindgen")?;
    require_wasm_bindgen(version)?;

    let out_dir = root.join("web").join("pkg");
    for package in WEB_PACKAGES {
        let WebPackage {
            krate,
            stem,
            profile,
            slim,
            limit,
        } = package;
        run(cargo(&root).args([
            "build",
            "-p",
            krate,
            "--target",
            WASM_TARGET,
            "--profile",
            profile,
        ]))?;
        let wasm = target_dir(&root)?
            .join(WASM_TARGET)
            .join(profile)
            .join(format!("{stem}.wasm"));
        let mut bindgen = Command::new("wasm-bindgen");
        bindgen
            .arg("--target")
            .arg("web")
            .arg("--out-dir")
            .arg(&out_dir);
        if slim {
            bindgen
                .arg("--remove-name-section")
                .arg("--remove-producers-section");
        }
        let bytes = out_dir.join(format!("{stem}_bg.wasm"));
        let copy = out_dir.join(format!("{stem}_bg.wasm.gz"));
        // wasm-bindgen is about to replace the WebAssembly, so the old copy goes first: a copy
        // older than its file would have the server send the old code.
        remove_copy(&copy)?;
        run(bindgen.arg(&wasm))?;
        pack_wasm(&bytes, &copy, limit)?;
    }
    println!("xtask: wrote {}", out_dir.display());
    Ok(())
}

/// Writes the gzip copy of the WebAssembly at `path` to `copy`, and prints both sizes. Fails when
/// the WebAssembly is over `limit` bytes. Whatever fails, no older copy is left at `copy`.
fn pack_wasm(path: &Path, copy: &Path, limit: Option<usize>) -> Result<()> {
    remove_copy(copy)?;
    let shown = path.display();
    let original = std::fs::read(path).map_err(|e| format!("cannot read {shown}: {e}"))?;
    let size = original.len();
    let packed = gzip_bytes(&original).map_err(|e| format!("cannot compress {shown}: {e}"))?;
    println!(
        "xtask: {shown} is {size} bytes, {} bytes gzipped",
        packed.len()
    );
    if let Some(limit) = limit
        && size > limit
    {
        return Err(format!(
            "{shown} is {size} bytes, over the limit of {limit} bytes"
        ));
    }
    write_copy(copy, &packed)
}

/// The gzip form of `bytes`, at the best compression.
fn gzip_bytes(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// Removes the gzip copy at `path`, if there is one.
fn remove_copy(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

/// Writes the gzip copy `packed` to `path` by way of a temporary name, so a half-written copy
/// never has the name the server reads.
fn write_copy(path: &Path, packed: &[u8]) -> Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, packed)
        .map_err(|e| format!("cannot write {}: {e}", temporary.display()))?;
    std::fs::rename(&temporary, path)
        .map_err(|e| format!("cannot move {} into place: {e}", path.display()))
}

/// Runs `cargo test` with `args`, after loading `.env` so database tests find their URL.
fn test(args: impl Iterator<Item = OsString>) -> Result<()> {
    let root = workspace_root()?;
    load_env(&root)?;
    run(cargo(&root).arg("test").args(args))
}

/// Runs the scale tests in `crates/server/tests/scale.rs`, which are ignored by `cargo test`:
/// in a debug build, as their thresholds assume, one at a time so their times do not mix,
/// with their output shown. Then the ignored test of the change list in `sync_changes.rs`.
///
/// The list tests need the test-only list generator (D223), so the server is built with its
/// `list-generator` feature. Names given after `--` (`cargo xtask scale -- <test name>`) run just
/// the scale tests that match, and not the change-list test.
fn scale(filters: &[OsString]) -> Result<()> {
    let root = workspace_root()?;
    load_env(&root)?;
    let filters: Vec<&OsString> = filters.iter().filter(|name| *name != "--").collect();
    run(cargo(&root)
        .args([
            "test",
            "-p",
            "server",
            "--features",
            "list-generator",
            "--test",
            "scale",
            "--",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .args(&filters))?;
    if !filters.is_empty() {
        return Ok(());
    }
    // The change list of a library of 100,000 files (`crates/server/tests/sync_changes.rs`).
    run(cargo(&root).args([
        "test",
        "-p",
        "server",
        "--test",
        "sync_changes",
        "--",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]))
}

/// Loads `.env` from the workspace root into this process, and so into the commands it runs.
/// Variables already set win. A missing file is fine; the variables may come from elsewhere.
fn load_env(root: &Path) -> Result<()> {
    match dotenvy::from_path(root.join(".env")) {
        Ok(()) => Ok(()),
        Err(e) if e.not_found() => Ok(()),
        Err(e) => Err(env_error_message(&e)),
    }
}

/// What to say about a `.env` that could not be read. Never shows the error itself: for a
/// malformed line it prints the line, and so a secret.
fn env_error_message(error: &dotenvy::Error) -> String {
    match error {
        // The index counts characters into the offending line; dotenvy does not say which line.
        dotenvy::Error::LineParse(_, index) => {
            format!("cannot read .env: a line is malformed, at character {index} of that line")
        }
        dotenvy::Error::Io(e) => format!("cannot read .env: {}", e.kind()),
        _ => "cannot read .env".to_owned(),
    }
}

/// Runs every check the project requires before a commit.
fn check() -> Result<()> {
    let root = workspace_root()?;
    load_env(&root)?;
    check_licences(&root)?;
    run(cargo(&root).args(["fmt", "--all", "--", "--check"]))?;
    run(cargo(&root).args([
        "clippy",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]))?;
    run(cargo(&root).args(["test", "--workspace"]))?;
    check_wasm()?;
    check_page_scripts(&root)?;
    // Only editors that are installed are checked; a machine with none passes.
    editors::verify_installed(&root)?;
    println!("xtask: all checks passed");
    Ok(())
}

/// Builds every crate that must keep compiling for the browser. One build per crate, so
/// features enabled by another crate cannot hide a problem.
fn check_wasm() -> Result<()> {
    let root = workspace_root()?;
    for krate in WASM_CRATES {
        run(cargo(&root).args(["build", "-p", krate, "--target", WASM_TARGET]))?;
    }
    Ok(())
}

/// Runs the tests of the page scripts, `web/*.test.mjs`, with Node. Fails, never skips, when
/// Node is not installed.
fn check_page_scripts(root: &Path) -> Result<()> {
    let web = root.join("web");
    let entries =
        std::fs::read_dir(&web).map_err(|e| format!("cannot list {}: {e}", web.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("cannot list {}: {e}", web.display()))?
            .path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".test.mjs"))
        {
            files.push(path);
        }
    }
    files.sort();
    let found = Command::new("node").arg("--version").output();
    if !found.is_ok_and(|out| out.status.success()) {
        return Err(
            "Node.js is not installed or not on the path; the page script tests \
                    (web/*.test.mjs) need it. Install Node.js and run the check again."
                .to_owned(),
        );
    }
    run(Command::new("node")
        .current_dir(root)
        .arg("--test")
        .args(&files))
}

/// Fails naming every package outside this workspace whose licence is not allowed.
fn check_licences(root: &Path) -> Result<()> {
    let out = cargo(root)
        .args(["metadata", "--format-version", "1"])
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("cannot read cargo metadata: {e}"))?;
    let refused = refused_packages(&metadata);
    if refused.is_empty() {
        println!("xtask: licences are allowed");
        Ok(())
    } else {
        Err(format!(
            "these packages have a licence that is not allowed (no GPL, LGPL, AGPL, MPL, EUPL, \
             CDDL or SSPL):\n  {}",
            refused.join("\n  ")
        ))
    }
}

/// `name version (licence)` for each non-workspace package in `cargo metadata` output whose
/// licence is refused.
fn refused_packages(metadata: &serde_json::Value) -> Vec<String> {
    let members: Vec<&str> = metadata
        .get("workspace_members")
        .and_then(serde_json::Value::as_array)
        .map(|ids| ids.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = |package: &serde_json::Value, key: &str| {
        package
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    packages
        .iter()
        .filter(|package| !members.contains(&text(package, "id").as_str()))
        .filter_map(|package| {
            let licence = text(package, "license");
            (!licence_allowed(&licence)).then(|| {
                let shown = if licence.is_empty() {
                    "no licence expression"
                } else {
                    &licence
                };
                format!(
                    "{} {} ({shown})",
                    text(package, "name"),
                    text(package, "version")
                )
            })
        })
        .collect()
}

/// Licence families this project does not accept in dependencies.
const COPYLEFT: [&str; 7] = ["GPL", "LGPL", "AGPL", "MPL", "EUPL", "CDDL", "SSPL"];

/// Whether an SPDX licence expression offers a way to use the package without copyleft: true if
/// some `OR` alternative names none of the licences in [`COPYLEFT`]. An empty or unreadable
/// expression is refused.
fn licence_allowed(expr: &str) -> bool {
    // Old manifests write `MIT/Apache-2.0` for `MIT OR Apache-2.0`.
    let spaced = expr
        .replace('/', " OR ")
        .replace('(', " ( ")
        .replace(')', " ) ");
    let mut tokens = spaced.split_whitespace().peekable();
    let allowed = parse_or(&mut tokens);
    // Anything left over means the expression was not understood.
    allowed.is_some_and(|allowed| allowed && tokens.next().is_none())
}

type Tokens<'a> = std::iter::Peekable<std::str::SplitWhitespace<'a>>;

fn parse_or(tokens: &mut Tokens<'_>) -> Option<bool> {
    let mut allowed = parse_and(tokens)?;
    while tokens.next_if(|t| t.eq_ignore_ascii_case("OR")).is_some() {
        allowed |= parse_and(tokens)?;
    }
    Some(allowed)
}

fn parse_and(tokens: &mut Tokens<'_>) -> Option<bool> {
    let mut allowed = parse_term(tokens)?;
    while tokens.next_if(|t| t.eq_ignore_ascii_case("AND")).is_some() {
        allowed &= parse_term(tokens)?;
    }
    Some(allowed)
}

fn parse_term(tokens: &mut Tokens<'_>) -> Option<bool> {
    let token = tokens.next()?;
    if token == "(" {
        let allowed = parse_or(tokens)?;
        return (tokens.next()? == ")").then_some(allowed);
    }
    if token == ")" || ["AND", "OR", "WITH"].contains(&token.to_ascii_uppercase().as_str()) {
        return None;
    }
    // `GPL-2.0-only WITH Classpath-exception-2.0` is still the GPL.
    if tokens.next_if(|t| t.eq_ignore_ascii_case("WITH")).is_some() {
        tokens.next()?;
    }
    let id = token.to_ascii_uppercase();
    Some(!COPYLEFT.iter().any(|family| id.starts_with(family)))
}

/// Fails with the install command unless `wasm-bindgen` at exactly `version` is on the path.
fn require_wasm_bindgen(version: &str) -> Result<()> {
    let install = format!("cargo install wasm-bindgen-cli --version {version} --locked");
    let output = Command::new("wasm-bindgen").arg("--version").output();
    let reported = match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => return Err(format!("wasm-bindgen is not installed; run:\n  {install}")),
    };
    // Prints "wasm-bindgen 0.2.130"; the CLI must match the library exactly.
    if reported.split_whitespace().nth(1) != Some(version) {
        return Err(format!(
            "wasm-bindgen reports {:?} but Cargo.lock has {version}; run:\n  {install}",
            reported.trim()
        ));
    }
    Ok(())
}

/// The version of package `name` in the text of a `Cargo.lock`.
fn locked_version<'a>(lock: &'a str, name: &str) -> Option<&'a str> {
    let wanted = format!("name = \"{name}\"");
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() == wanted {
            return lines
                .next()?
                .trim()
                .strip_prefix("version = \"")?
                .strip_suffix('"');
        }
    }
    None
}

/// The directory holding this workspace's `Cargo.toml`.
fn workspace_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot find the workspace root".to_owned())
}

/// Where Cargo puts build output, honouring `CARGO_TARGET_DIR` and Cargo configuration.
fn target_dir(root: &Path) -> Result<PathBuf> {
    let out = cargo(root)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("cannot read cargo metadata: {e}"))?;
    metadata
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "cargo metadata has no target_directory".to_owned())
}

/// A `cargo` command run from the workspace root, using the same Cargo that runs this task.
fn cargo(root: &Path) -> Command {
    let program = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = Command::new(program);
    command.current_dir(root);
    command
}

fn run(command: &mut Command) -> Result<()> {
    let shown = format!("{command:?}");
    println!("xtask: running {shown}");
    let status = command
        .status()
        .map_err(|e| format!("cannot start {shown}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{shown} failed ({status})"))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn licence_expressions_are_judged() {
        assert!(licence_allowed("MIT OR Apache-2.0"));
        assert!(!licence_allowed("MPL-2.0"));
        assert!(licence_allowed("MPL-2.0 OR MIT"));
        assert!(licence_allowed("(MIT OR Apache-2.0) AND Unicode-3.0"));
        assert!(!licence_allowed("MIT AND LGPL-2.1-or-later"));
        assert!(!licence_allowed(""));
    }

    #[test]
    fn malformed_env_line_is_reported_by_position_without_its_content() {
        let error = dotenvy::Error::LineParse("PASSWORD=\"hunter2".to_owned(), 9);
        let message = env_error_message(&error);
        assert_eq!(
            message,
            "cannot read .env: a line is malformed, at character 9 of that line"
        );
        assert!(!message.contains("hunter2") && !message.contains("PASSWORD"));
        assert!(
            !message.contains("line 9"),
            "the index is not a line number"
        );
    }

    #[test]
    fn locked_version_reads_the_named_package() {
        let lock = "[[package]]\nname = \"wasm-bindgen-macro\"\nversion = \"9.9.9\"\n\n\
                    [[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.130\"\nsource = \"x\"\n";
        assert_eq!(locked_version(lock, "wasm-bindgen"), Some("0.2.130"));
        assert_eq!(locked_version(lock, "uuid"), None);
    }

    fn unpacked(packed: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(packed)
            .read_to_end(&mut unpacked)
            .unwrap();
        unpacked
    }

    #[test]
    fn gzip_bytes_unpack_to_the_original() {
        let original = "module bytes, module bytes, module bytes "
            .repeat(40)
            .into_bytes();
        let packed = gzip_bytes(&original).unwrap();
        assert!(packed.len() < original.len());
        assert_eq!(unpacked(&packed), original);
    }

    #[test]
    fn a_packed_copy_is_always_of_the_current_file() {
        let dir = std::env::temp_dir().join(format!("xtask-pack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wasm = dir.join("page_bg.wasm");
        let copy = dir.join("page_bg.wasm.gz");
        std::fs::write(&wasm, b"new module").unwrap();

        // An old copy is replaced. A file of exactly the limit is allowed.
        std::fs::write(&copy, b"old copy").unwrap();
        pack_wasm(&wasm, &copy, Some(10)).unwrap();
        assert_eq!(unpacked(&std::fs::read(&copy).unwrap()), b"new module");

        // Over the limit there is no copy, not even the old one.
        let message = pack_wasm(&wasm, &copy, Some(9)).unwrap_err();
        assert!(
            message.ends_with("page_bg.wasm is 10 bytes, over the limit of 9 bytes"),
            "{message}"
        );
        assert!(!copy.exists());

        // Nor is one left when the file cannot be read.
        std::fs::write(&copy, b"old copy").unwrap();
        std::fs::remove_file(&wasm).unwrap();
        assert!(pack_wasm(&wasm, &copy, None).is_err());
        assert!(!copy.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
