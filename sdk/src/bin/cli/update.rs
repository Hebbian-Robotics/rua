//! Public release updates for standalone installations managed by the shell installer.

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode};
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use semver::Version;
use serde::Deserialize;

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Hebbian-Robotics/rua/releases/latest";
const INSTALL_GUIDE: &str =
    "https://github.com/Hebbian-Robotics/rua/tree/main/cli#install-and-run-the-cli";
const CHECK_INTERVAL: Duration = Duration::from_hours(24);
const RETRY_INTERVAL: Duration = Duration::from_mins(5);

struct StandaloneInstall {
    install_root: PathBuf,
    bin_directory: PathBuf,
    installer: PathBuf,
}

impl StandaloneInstall {
    fn discover() -> Option<Self> {
        let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
        let invoked = PathBuf::from(std::env::args_os().next()?);
        if invoked == Path::new("rua") {
            let search_path = std::env::var_os("PATH")?;
            std::env::split_paths(&search_path)
                .find_map(|directory| Self::from_shortcut(&executable, &directory.join("rua")))
        } else {
            Self::from_shortcut(&executable, &invoked)
        }
    }

    fn from_shortcut(executable: &Path, shortcut: &Path) -> Option<Self> {
        // INVARIANT: The archive keeps its executable in the wheel's .data/scripts directory.
        let bundle = executable.ancestors().nth(3)?;
        let installer = bundle.join("install.sh");
        if shortcut.file_name()? != "rua"
            || fs::read_link(shortcut).ok()? != bundle.join("bin/rua")
            || shortcut.canonicalize().ok()? != executable
            || !bundle.join(".rua-standalone-install").is_file()
            || !installer.is_file()
        {
            return None;
        }
        let parent = shortcut.parent()?;
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        Some(Self {
            install_root: bundle.parent()?.to_owned(),
            bin_directory: directory.canonicalize().ok()?,
            installer,
        })
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    state: String,
}

impl Release {
    fn installable_version(&self, archive: &str) -> Result<Version, String> {
        let version = self
            .tag_name
            .strip_prefix('v')
            .and_then(|version| Version::parse(version).ok())
            .filter(|version| version.pre.is_empty() && version.build.is_empty())
            .ok_or_else(|| format!("Unexpected public release tag {:?}", self.tag_name))?;
        for required_asset in [archive, &format!("{archive}.sha256")] {
            if !self
                .assets
                .iter()
                .any(|asset| asset.name == required_asset && asset.state == "uploaded")
            {
                return Err(format!(
                    "RUA v{version} is missing {required_asset}. Try checking again later."
                ));
            }
        }
        Ok(version)
    }
}

fn platform_archive() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("rua-linux-amd64.tar.gz"),
        ("linux", "aarch64") => Ok("rua-linux-arm64.tar.gz"),
        ("macos", "aarch64") => Ok("rua-macos-arm64.tar.gz"),
        _ => Err("Standalone updates are unavailable on this platform.".to_owned()),
    }
}

async fn latest_version(timeout: Duration) -> Result<Version, String> {
    let archive = platform_archive()?;
    let release = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(concat!("rua/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error.to_string())?
        .get(LATEST_RELEASE_URL)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.to_string())?
        .json::<Release>()
        .await
        .map_err(|error| error.to_string())?;
    release.installable_version(archive)
}

fn newer_than_installed(version: &Version) -> bool {
    Version::parse(env!("CARGO_PKG_VERSION")).is_ok_and(|installed| version > &installed)
}

pub(super) async fn notify() {
    if !io::stderr().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var_os("HEBBIAN_NO_UPDATE_CHECK").is_some()
        || std::env::var_os("RUA_NO_UPDATE_CHECK").is_some()
    {
        return;
    }
    let Some(install) = StandaloneInstall::discover() else {
        return;
    };

    let Some(_lock) = lock_due_check(&install.install_root) else {
        return;
    };
    let latest = latest_version(Duration::from_millis(750)).await;
    record_check(&install.install_root, latest.is_ok());
    if let Ok(version) = latest
        && newer_than_installed(&version)
    {
        eprintln!("{}", available_message(&version));
    }
}

fn lock_due_check(install_root: &Path) -> Option<File> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(install_root.join(".update-check.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    let stamp = install_root.join(".last-update-check");
    let interval = if fs::read_to_string(&stamp).is_ok_and(|status| status == "complete") {
        CHECK_INTERVAL
    } else {
        RETRY_INTERVAL
    };
    let recently_checked = fs::metadata(stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < interval);
    (!recently_checked).then_some(lock)
}

fn record_check(install_root: &Path, completed: bool) {
    // WHY: Failed checks use a shorter cooldown so a release can finish uploading.
    if let Ok(mut stamp) = tempfile::NamedTempFile::new_in(install_root) {
        if completed && stamp.write_all(b"complete").is_err() {
            return;
        }
        let _ = stamp.persist(install_root.join(".last-update-check"));
    }
}

fn available_message(version: &Version) -> String {
    format!(
        "rua {version} is available (installed: {}). Run rua update to install it.",
        env!("CARGO_PKG_VERSION")
    )
}

pub(super) fn command() -> Command {
    Command::new("update")
        .about("Update a standalone install to the latest public release")
        .arg(
            Arg::new("check")
                .long("check")
                .action(ArgAction::SetTrue)
                .help("Check for a public release without installing it"),
        )
}

pub(super) async fn run(arguments: &ArgMatches) -> ExitCode {
    match update(arguments.get_flag("check")).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rua update: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn update(check_only: bool) -> Result<(), String> {
    let install = StandaloneInstall::discover().ok_or_else(|| {
        format!("Use your original installation method to update this CLI. See {INSTALL_GUIDE}.")
    })?;
    let latest = latest_version(Duration::from_secs(5)).await?;
    apply_release(install, &latest, check_only)
}

fn apply_release(
    install: StandaloneInstall,
    latest: &Version,
    check_only: bool,
) -> Result<(), String> {
    if !newer_than_installed(latest) {
        println!(
            "rua {} is up to date (latest published: {latest}).",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }
    if check_only {
        println!("{}", available_message(latest));
        return Ok(());
    }
    println!(
        "Updating rua from {} to {latest}.",
        env!("CARGO_PKG_VERSION")
    );
    let status = ProcessCommand::new("sh")
        .arg(install.installer)
        .env("RUA_VERSION", format!("v{latest}"))
        .env("RUA_INSTALL_DIR", install.install_root)
        .env("RUA_BIN_DIR", install.bin_directory)
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        println!("Updated rua to {latest}.");
        Ok(())
    } else {
        Err(format!("Installer exited with {status}"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn update_targets_the_invoked_shortcut_and_preserves_it_on_failure()
    -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::tempdir()?;
        let install_root = temporary.path().canonicalize()?;
        let bundle = install_root.join("bundle");
        let scripts = bundle.join("rua.data/scripts");
        let executable = scripts.join("hebbian-rua");
        fs::create_dir_all(&scripts)?;
        fs::write(&executable, "")?;

        let bundled_bin = bundle.join("bin");
        fs::create_dir(&bundled_bin)?;
        let bundled_shortcut = bundled_bin.join("rua");
        symlink("../rua.data/scripts/hebbian-rua", &bundled_shortcut)?;

        let first_bin = install_root.join("first-bin");
        let second_bin = install_root.join("second-bin");
        fs::create_dir(&first_bin)?;
        fs::create_dir(&second_bin)?;
        let first_shortcut = first_bin.join("rua");
        let second_shortcut = second_bin.join("rua");
        symlink(&bundled_shortcut, &first_shortcut)?;
        symlink(&bundled_shortcut, &second_shortcut)?;

        let installer = bundle.join("install.sh");
        fs::write(
            &installer,
            "printf '%s' \"$RUA_VERSION\" > \"$RUA_BIN_DIR/attempted-update\"\nexit 37\n",
        )?;
        assert!(StandaloneInstall::from_shortcut(&executable, &first_shortcut).is_none());

        fs::write(bundle.join(".rua-standalone-install"), "")?;
        let release = Version::new(u64::MAX, 0, 0);
        let first_install = || {
            StandaloneInstall::from_shortcut(&executable, &first_shortcut)
                .ok_or("First shortcut was not recognized")
        };
        assert!(StandaloneInstall::from_shortcut(&executable, &second_shortcut).is_some());
        apply_release(first_install()?, &release, true)?;
        assert!(!first_bin.join("attempted-update").exists());

        let failure = apply_release(first_install()?, &release, false);
        assert!(failure.is_err_and(|error| error.contains("37")));
        assert_eq!(
            fs::read_to_string(first_bin.join("attempted-update"))?,
            format!("v{release}")
        );
        assert!(!second_bin.join("attempted-update").exists());
        assert_eq!(fs::read_link(first_shortcut)?, bundled_shortcut);
        assert_eq!(fs::read_link(second_shortcut)?, bundled_shortcut);
        Ok(())
    }

    #[test]
    fn automatic_checks_are_exclusive_and_throttled() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let install_root = temporary.path();
        let first_check = lock_due_check(install_root);
        assert!(first_check.is_some());
        assert!(lock_due_check(install_root).is_none());
        record_check(install_root, true);
        drop(first_check);
        assert!(lock_due_check(install_root).is_none());
        Ok(())
    }

    #[test]
    fn release_requires_both_uploaded_platform_assets() -> Result<(), String> {
        let archive = "rua-linux-amd64.tar.gz";
        let mut release = Release {
            tag_name: "v1.2.3".to_owned(),
            assets: vec![ReleaseAsset {
                name: archive.to_owned(),
                state: "uploaded".to_owned(),
            }],
        };
        assert!(release.installable_version(archive).is_err());
        release.assets.push(ReleaseAsset {
            name: format!("{archive}.sha256"),
            state: "starter".to_owned(),
        });
        assert!(release.installable_version(archive).is_err());
        release.assets[1].state = "uploaded".to_owned();
        assert_eq!(release.installable_version(archive)?, Version::new(1, 2, 3));
        assert!(
            release
                .installable_version("rua-macos-arm64.tar.gz")
                .is_err()
        );
        Ok(())
    }
}
