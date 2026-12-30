//! `cargo xtask installer [--out DIR] [--without-editors] [--prebuilt-web]`: the Windows
//! installer of ShareCraft,
//! `ShareCraft-Setup-<version>.exe`, with its SHA-256 beside it in `<name>.sha256`, in `--out` or
//! else the `installer` folder of the cargo target folder.
//!
//! It builds `sharecraft-server` in release mode and the browser packages (as `cargo xtask web`
//! does; with `--prebuilt-web` it uses the packages already in `web\pkg`, as CI does with the
//! ones another job built), and, unless `--without-editors` is given, refuses unless every editor
//! in `editors.toml` is installed and matches it. It stages the program folder in the installer's
//! layout ([`Layout::Installer`]) under the cargo target folder, then runs NSIS's `makensis`
//! on `packaging\windows-installer\sharecraft.nsi`. A build without the editors is a test build
//! (ruling Q14): its file name ends in `-test.exe` and its title says so.
//!
//! `makensis` is `SHARECRAFT_MAKENSIS`, else the first on the path, else
//! `C:\Program Files (x86)\NSIS\makensis.exe`, else `%LOCALAPPDATA%\tauri\NSIS\makensis.exe`
//! (where the desktop app's build puts it). Versions before 3.08 are refused.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::package::{self, Layout, Sources};
use crate::{Result, WEB_PACKAGES, cargo, editors, run, target_dir, web, workspace_root};

/// The folder under the cargo target folder where the installer goes when `--out` is not given.
const DEFAULT_OUT: &str = "installer";
/// The variable naming the `makensis` to use.
const MAKENSIS_VARIABLE: &str = "SHARECRAFT_MAKENSIS";
/// Where NSIS's own installer puts `makensis`.
const NSIS_INSTALLED: &str = r"C:\Program Files (x86)\NSIS\makensis.exe";
/// The oldest `makensis` accepted.
const OLDEST_MAKENSIS: (u32, u32) = (3, 8);
/// The installer's script, relative to the workspace root.
const SCRIPT: [&str; 3] = ["packaging", "windows-installer", "sharecraft.nsi"];
const USAGE: &str = "usage: cargo xtask installer [--out DIR] [--without-editors] [--prebuilt-web]";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
struct Args {
    out: Option<PathBuf>,
    with_editors: bool,
    prebuilt_web: bool,
}

/// Runs `cargo xtask installer [--out DIR] [--without-editors] [--prebuilt-web]`.
pub fn run_installer(args: &[String]) -> Result<()> {
    let Args {
        out,
        with_editors,
        prebuilt_web,
    } = parse_args(args)?;
    let root = workspace_root()?;
    // The quick refusals come before the long build.
    if prebuilt_web {
        require_web_packages(&root)?;
    }
    let makensis = find_makensis()?;
    let editors = if with_editors {
        editors::require_all_installed(&root)?
    } else {
        Vec::new()
    };
    let postgres = package::postgres_dir()?;
    package::check_postgres(&postgres)?;
    let version = package::version_info(&root)?;

    // The server shows this version at the foot of its signed-in pages.
    run(cargo(&root).env("SHARECRAFT_BUILD", &version.name).args([
        "build",
        "--release",
        "-p",
        "server",
        "--bin",
        "sharecraft-server",
    ]))?;
    if !prebuilt_web {
        web()?;
    }
    let target = target_dir(&root)?;
    let out = out_dir(out, &target);
    let server = target.join("release").join("sharecraft-server.exe");

    let test_build = !with_editors;
    let stage = target
        .join("installer-stage")
        .join(format!("ShareCraft-{}", version.name));
    if stage.exists() {
        std::fs::remove_dir_all(&stage)
            .map_err(|e| format!("cannot remove the old {}: {e}", stage.display()))?;
    }
    let name = installer_name(&version.name, test_build);
    let number = version_number(&version.name);
    let sources = Sources {
        root,
        server,
        xtask: None,
        postgres,
        editors,
        version,
    };
    package::stage(
        &sources,
        &stage,
        Layout::Installer {
            editors: with_editors,
        },
    )?;

    std::fs::create_dir_all(&out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let exe = out.join(&name);
    let sums = out.join(format!("{name}.sha256"));
    for old in [&exe, &sums] {
        match std::fs::remove_file(old) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove the old {}: {e}", old.display())),
        }
    }
    let mut args = makensis_args(&sources.version.name, &number, &stage, &exe, test_build);
    if let Some(script) = args.last_mut() {
        *script = sources
            .root
            .join(script.as_str())
            .to_string_lossy()
            .into_owned();
    }
    run(Command::new(&makensis).args(&args))?;
    let bytes = std::fs::read(&exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    std::fs::write(&sums, checksum_line(&bytes, &name))
        .map_err(|e| format!("cannot write {}: {e}", sums.display()))?;
    println!(
        "xtask: wrote {} ({} MB, {} bytes)",
        exe.display(),
        editors::megabytes(u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
        bytes.len()
    );
    println!("xtask: wrote {}", sums.display());
    Ok(())
}

/// Refuses unless every file `cargo xtask web` writes for each page package is in `web\pkg`
/// (`--prebuilt-web`): the JavaScript, the WebAssembly and its gzip copy.
fn require_web_packages(root: &Path) -> Result<()> {
    let pkg = root.join("web").join("pkg");
    for package in WEB_PACKAGES {
        let stem = package.stem;
        for name in [
            format!("{stem}.js"),
            format!("{stem}_bg.wasm"),
            format!("{stem}_bg.wasm.gz"),
        ] {
            let file = pkg.join(&name);
            if !file.is_file() {
                return Err(format!(
                    "--prebuilt-web needs {}, which is missing; run `cargo xtask web`",
                    file.display()
                ));
            }
        }
    }
    Ok(())
}

/// The arguments, from `[--out DIR] [--without-editors] [--prebuilt-web]`.
fn parse_args(args: &[String]) -> Result<Args> {
    let mut out = None;
    let mut with_editors = true;
    let mut prebuilt_web = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => match args.next() {
                Some(dir) if !dir.is_empty() && out.is_none() => out = Some(PathBuf::from(dir)),
                _ => return Err(USAGE.to_owned()),
            },
            "--without-editors" if with_editors => with_editors = false,
            "--prebuilt-web" if !prebuilt_web => prebuilt_web = true,
            _ => return Err(USAGE.to_owned()),
        }
    }
    Ok(Args {
        out,
        with_editors,
        prebuilt_web,
    })
}

/// Where the installer goes: `--out`, else [`DEFAULT_OUT`] under the cargo target folder.
fn out_dir(out: Option<PathBuf>, target: &Path) -> PathBuf {
    out.unwrap_or_else(|| target.join(DEFAULT_OUT))
}

/// The Apps & features `VersionNumber` of a version (ruling Q9): `0.2.0` → `0.2.0.0`, and a
/// development build `0.1.0-abc1234` (or `…-modified`) → `0.1.0.0`, so development builds of one
/// release install over each other.
pub fn version_number(display: &str) -> String {
    let release = display.split('-').next().unwrap_or(display);
    format!("{release}.0")
}

/// `ShareCraft-Setup-<version>.exe`, or `…-test.exe` for a test build.
fn installer_name(version: &str, test_build: bool) -> String {
    let test = if test_build { "-test" } else { "" };
    format!("ShareCraft-Setup-{version}{test}.exe")
}

/// The line of `<name>.sha256`: the hexadecimal SHA-256 of `bytes`, two spaces and the name, as
/// `sha256sum` writes it and `sha256sum -c` reads it.
fn checksum_line(bytes: &[u8], name: &str) -> String {
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{hex}  {name}\n")
}

/// `makensis`'s arguments: the values the script needs, then the script (relative to the
/// workspace root; the command makes it absolute).
pub fn makensis_args(
    version: &str,
    number: &str,
    stage: &Path,
    out_file: &Path,
    test_build: bool,
) -> Vec<String> {
    let mut args = vec![
        "/INPUTCHARSET".to_owned(),
        "UTF8".to_owned(),
        format!("/DVERSION={version}"),
        format!("/DVERSION_NUMBER={number}"),
        format!("/DSTAGE={}", stage.display()),
        format!("/DOUTFILE={}", out_file.display()),
    ];
    if test_build {
        args.push("/DTEST_BUILD".to_owned());
    }
    args.push(SCRIPT.join("\\"));
    args
}

/// The `(major, minor)` that `makensis /VERSION` prints (`v3.13`).
fn makensis_version(reported: &str) -> Option<(u32, u32)> {
    let text = reported.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split(['.', '-', ' ']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// The `makensis` to run: `variable` (`SHARECRAFT_MAKENSIS`) if set, else the first
/// `makensis.exe` in the folders of `path`, else NSIS's own install folder, else the one the
/// desktop app's build keeps under `local_app_data`. `exists` says whether a file is there.
fn choose_makensis(
    variable: Option<PathBuf>,
    path: Option<&OsStr>,
    local_app_data: Option<PathBuf>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(variable) = variable.filter(|v| !v.as_os_str().is_empty()) {
        return Some(variable);
    }
    let on_path = path
        .map(|path| {
            std::env::split_paths(path)
                .map(|dir| dir.join("makensis.exe"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let tauri = local_app_data.map(|local| local.join("tauri").join("NSIS").join("makensis.exe"));
    on_path
        .into_iter()
        .chain(std::iter::once(PathBuf::from(NSIS_INSTALLED)))
        .chain(tauri)
        .find(|candidate| exists(candidate))
}

/// Finds `makensis` and refuses one that is missing or older than 3.08.
fn find_makensis() -> Result<PathBuf> {
    let makensis = choose_makensis(
        std::env::var_os(MAKENSIS_VARIABLE).map(PathBuf::from),
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        &|path| path.is_file(),
    )
    .ok_or_else(|| {
        format!(
            "makensis (NSIS 3.08 or later) is not installed: it was looked for in \
             {MAKENSIS_VARIABLE}, on the path, in {NSIS_INSTALLED} and in \
             %LOCALAPPDATA%\\tauri\\NSIS. Install NSIS from https://nsis.sourceforge.io or set \
             {MAKENSIS_VARIABLE} to its makensis.exe"
        )
    })?;
    let out = Command::new(&makensis)
        .arg("/VERSION")
        .output()
        .map_err(|e| format!("cannot run {}: {e}", makensis.display()))?;
    let reported = String::from_utf8_lossy(&out.stdout).into_owned();
    match makensis_version(&reported) {
        Some(found) if out.status.success() && found >= OLDEST_MAKENSIS => Ok(makensis),
        _ => Err(format!(
            "{} reports version {:?}; the installer needs NSIS 3.08 or later",
            makensis.display(),
            reported.trim()
        )),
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
    use crate::package::tests::{fake_sources, listing, scratch};
    use crate::package::{Layout, stage};

    #[test]
    fn installer_version_number_is_the_release_with_a_zero() {
        assert_eq!(version_number("0.2.0"), "0.2.0.0");
        assert_eq!(version_number("0.1.0-abc1234"), "0.1.0.0");
        assert_eq!(version_number("0.1.0-abc1234-modified"), "0.1.0.0");
    }

    #[test]
    fn installer_makensis_args_name_the_values_and_end_with_the_script() {
        let stage = Path::new(r"J:\t\stage\ShareCraft 0.2.0");
        let out = Path::new(r"J:\out\ShareCraft-Setup-0.2.0-test.exe");
        let args = makensis_args("0.2.0", "0.2.0.0", stage, out, true);
        assert_eq!(&args[..2], ["/INPUTCHARSET", "UTF8"]);
        assert!(args.contains(&"/DVERSION=0.2.0".to_owned()), "{args:?}");
        assert!(
            args.contains(&"/DVERSION_NUMBER=0.2.0.0".to_owned()),
            "{args:?}"
        );
        assert!(
            args.contains(&r"/DSTAGE=J:\t\stage\ShareCraft 0.2.0".to_owned()),
            "{args:?}"
        );
        assert!(
            args.contains(&r"/DOUTFILE=J:\out\ShareCraft-Setup-0.2.0-test.exe".to_owned()),
            "{args:?}"
        );
        assert!(args.contains(&"/DTEST_BUILD".to_owned()), "{args:?}");
        let script = args.last().unwrap();
        assert!(
            script.ends_with(r"packaging\windows-installer\sharecraft.nsi"),
            "{script}"
        );
        let release = makensis_args("0.2.0", "0.2.0.0", stage, out, false);
        assert!(!release.contains(&"/DTEST_BUILD".to_owned()), "{release:?}");
        assert_eq!(release.len(), args.len() - 1);
        assert_eq!(release.last(), args.last());
    }

    #[test]
    fn installer_names_and_checksum() {
        assert_eq!(installer_name("0.2.0", false), "ShareCraft-Setup-0.2.0.exe");
        assert_eq!(
            installer_name("0.1.0-abc1234", true),
            "ShareCraft-Setup-0.1.0-abc1234-test.exe"
        );
        assert_eq!(
            checksum_line(b"abc", "ShareCraft-Setup-0.2.0.exe"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  \
             ShareCraft-Setup-0.2.0.exe\n"
        );
    }

    #[test]
    fn installer_makensis_is_found_in_order_and_its_version_read() {
        assert_eq!(makensis_version("v3.13\r\n"), Some((3, 13)));
        assert_eq!(makensis_version("v3.08"), Some((3, 8)));
        assert_eq!(makensis_version("v2.51"), Some((2, 51)));
        assert_eq!(makensis_version("3.10"), Some((3, 10)));
        assert_eq!(makensis_version("garbage"), None);

        let all = |_: &Path| true;
        let chosen = choose_makensis(
            Some(PathBuf::from(r"D:\nsis\makensis.exe")),
            Some(std::ffi::OsStr::new(r"C:\on-path")),
            Some(PathBuf::from(r"C:\Users\a\AppData\Local")),
            &all,
        );
        assert_eq!(chosen, Some(PathBuf::from(r"D:\nsis\makensis.exe")));
        let chosen = choose_makensis(
            None,
            Some(std::ffi::OsStr::new(r"C:\on-path")),
            Some(PathBuf::from(r"C:\Users\a\AppData\Local")),
            &all,
        );
        assert_eq!(chosen, Some(Path::new(r"C:\on-path").join("makensis.exe")));
        let not_on_path = |path: &Path| !path.starts_with(r"C:\on-path");
        let chosen = choose_makensis(
            None,
            Some(std::ffi::OsStr::new(r"C:\on-path")),
            Some(PathBuf::from(r"C:\Users\a\AppData\Local")),
            &not_on_path,
        );
        assert_eq!(
            chosen,
            Some(PathBuf::from(r"C:\Program Files (x86)\NSIS\makensis.exe"))
        );
        let only_tauri = |path: &Path| path.starts_with(r"C:\Users");
        let chosen = choose_makensis(
            None,
            None,
            Some(PathBuf::from(r"C:\Users\a\AppData\Local")),
            &only_tauri,
        );
        assert_eq!(
            chosen,
            Some(
                Path::new(r"C:\Users\a\AppData\Local")
                    .join("tauri")
                    .join("NSIS")
                    .join("makensis.exe")
            )
        );
        assert_eq!(choose_makensis(None, None, None, &|_| false), None);
    }

    #[test]
    fn installer_arguments() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let parsed = |list: &[&str]| parse_args(&args(list)).unwrap();
        let wanted = |out: Option<&str>, with_editors, prebuilt_web| Args {
            out: out.map(PathBuf::from),
            with_editors,
            prebuilt_web,
        };
        assert_eq!(parsed(&[]), wanted(None, true, false));
        let target = Path::new(r"J:\t\target");
        assert_eq!(out_dir(None, target), target.join("installer"));
        assert_eq!(
            out_dir(Some(PathBuf::from(r"D:\i")), target),
            PathBuf::from(r"D:\i")
        );
        assert_eq!(
            parsed(&["--without-editors", "--out", r"D:\i"]),
            wanted(Some(r"D:\i"), false, false)
        );
        assert_eq!(
            parsed(&["--out", r"D:\i"]),
            wanted(Some(r"D:\i"), true, false)
        );
        assert_eq!(
            parsed(&["--prebuilt-web", "--out", r"D:\i", "--without-editors"]),
            wanted(Some(r"D:\i"), false, true)
        );
        for bad in [
            &["--out"][..],
            &["--zip"],
            &["--out", ""],
            &["--without-editors", "x"],
            &["--prebuilt-web", "--prebuilt-web"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn installer_prebuilt_web_packages_must_all_be_there() {
        let base = scratch("installer-prebuilt-web");
        let pkg = base.join("web").join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let names = [
            "web_client.js",
            "web_client_bg.wasm",
            "web_client_bg.wasm.gz",
            "table_client.js",
            "table_client_bg.wasm",
            "table_client_bg.wasm.gz",
        ];
        for name in names {
            std::fs::write(pkg.join(name), "x").unwrap();
        }
        require_web_packages(&base).unwrap();
        for name in names {
            std::fs::remove_file(pkg.join(name)).unwrap();
            let error = require_web_packages(&base).unwrap_err();
            assert!(error.contains(name), "{error}");
            std::fs::write(pkg.join(name), "x").unwrap();
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn installer_stage_has_the_program_at_the_root() {
        let base = scratch("installer-stage");
        let sources = fake_sources(&base, true);
        for editors in [true, false] {
            let folder = base.join(format!("out-{editors}"));
            stage(&sources, &folder, Layout::Installer { editors }).unwrap();
            let files = listing(&folder);
            assert!(
                files.contains(&"sharecraft-server.exe".to_owned()),
                "{files:?}"
            );
            assert!(!files.iter().any(|f| f.starts_with("bin/")), "{files:?}");
            assert!(!files.iter().any(|f| f.ends_with("xtask.exe")), "{files:?}");
            assert!(
                !files.contains(&"Install ShareCraft.cmd".to_owned()),
                "{files:?}"
            );
            assert!(
                !files.iter().any(|f| f.starts_with("scripts/")),
                "{files:?}"
            );
            assert!(
                files.contains(&"pgsql/bin/pg_ctl.exe".to_owned()),
                "{files:?}"
            );
            assert!(
                files.contains(&"web/pkg/web_client_bg.wasm".to_owned()),
                "{files:?}"
            );
            assert!(files.contains(&"LICENCES.html".to_owned()), "{files:?}");
            assert!(files.contains(&"VERSION".to_owned()), "{files:?}");
            assert_eq!(
                files.iter().any(|f| f.starts_with("editors/")),
                editors,
                "{files:?}"
            );
            let licences = std::fs::read_to_string(folder.join("LICENCES.html")).unwrap();
            assert_eq!(licences.contains("editors\\gridcraft"), editors);
            assert!(licences.contains("sharecraft-server.exe"), "{licences}");
        }
        // The installer needs no xtask.exe; the zip refuses to go without one.
        let mut sources = sources;
        sources.xtask = None;
        stage(
            &sources,
            &base.join("no-xtask-installer"),
            Layout::Installer { editors: false },
        )
        .unwrap();
        let error = stage(&sources, &base.join("no-xtask-zip"), Layout::Zip).unwrap_err();
        assert!(error.contains("xtask.exe"), "{error}");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
