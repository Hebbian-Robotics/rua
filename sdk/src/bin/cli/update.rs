//! Public release updates for standalone installations managed by the shell installer.

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode};
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use self_update::backends::github::Update;
use self_update::update::ReleaseAsset;
use semver::Version;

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

fn installable_version(
    version: &str,
    assets: &[ReleaseAsset],
    archive: &str,
) -> Result<Version, String> {
    let version = Version::parse(version)
        .ok()
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
        .ok_or_else(|| format!("Unexpected public release version {version:?}"))?;
    // WHY: GitHub supplies content digests for completed uploads. Require both exact
    // filenames so an incomplete release never triggers an update notification.
    for required_asset in [archive, &format!("{archive}.sha256")] {
        if !assets.iter().any(|asset| {
            asset.name() == required_asset
                && asset.digest().is_some_and(|digest| !digest.is_empty())
        }) {
            return Err(format!(
                "RUA v{version} is missing {required_asset}. Try checking again later."
            ));
        }
    }
    Ok(version)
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
    let releases = Update::configure()
        .repo_owner("Hebbian-Robotics")
        .repo_name("rua")
        .tag_prefix("v")
        .bin_name("rua")
        .current_version(env!("CARGO_PKG_VERSION"))
        .timeout(timeout)
        .build_async()
        .map_err(|error| error.to_string())?
        .get_latest_release_async()
        .await
        .map_err(|error| error.to_string())?;
    let release = releases.latest().ok_or("No public release found.")?;
    installable_version(release.version(), release.assets(), archive)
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

    struct StandaloneLayout {
        install_root: PathBuf,
        bundle: PathBuf,
        executable: PathBuf,
        first_bin: PathBuf,
        second_bin: PathBuf,
        first_shortcut: PathBuf,
        second_shortcut: PathBuf,
        _temporary: tempfile::TempDir,
    }

    fn standalone_layout() -> Result<StandaloneLayout, Box<dyn Error>> {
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
        Ok(StandaloneLayout {
            install_root,
            bundle,
            executable,
            first_bin,
            second_bin,
            first_shortcut,
            second_shortcut,
            _temporary: temporary,
        })
    }

    #[test]
    fn standalone_discovery_recognizes_only_the_packaged_bundle_layout()
    -> Result<(), Box<dyn Error>> {
        let layout = standalone_layout()?;
        let installer = layout.bundle.join("install.sh");
        fs::write(
            &installer, "exit 0
",
        )?;

        assert!(
            StandaloneInstall::from_shortcut(&layout.executable, &layout.first_shortcut).is_none(),
            "an unmarked bundle is not a standalone install"
        );
        fs::write(layout.bundle.join(".rua-standalone-install"), "")?;

        let discovered =
            StandaloneInstall::from_shortcut(&layout.executable, &layout.first_shortcut)
                .ok_or("the packaged shortcut was not recognized")?;
        assert_eq!(discovered.install_root, layout.install_root);
        assert_eq!(discovered.bin_directory, layout.first_bin.canonicalize()?);
        assert!(
            StandaloneInstall::from_shortcut(&layout.executable, &layout.second_shortcut).is_some(),
            "each shortcut into the bundle selects its own bin directory"
        );

        let renamed = layout.first_bin.join("not-rua");
        symlink(layout.bundle.join("bin/rua"), &renamed)?;
        assert!(
            StandaloneInstall::from_shortcut(&layout.executable, &renamed).is_none(),
            "a differently named link is not a rua shortcut"
        );
        let foreign = layout.install_root.join("foreign");
        fs::write(&foreign, "")?;
        assert!(
            StandaloneInstall::from_shortcut(&foreign, &layout.first_shortcut).is_none(),
            "a shortcut chain that ends outside the executable is not this install"
        );
        Ok(())
    }

    #[test]
    fn apply_release_exports_the_install_layout_and_reports_installer_failure()
    -> Result<(), Box<dyn Error>> {
        let layout = standalone_layout()?;
        fs::write(layout.bundle.join(".rua-standalone-install"), "")?;
        let installer = layout.bundle.join("install.sh");
        fs::write(
            &installer,
            concat!(
                "printf '%s' \"$RUA_VERSION\" > \"$RUA_BIN_DIR/attempted-update\"\n",
                "printf '%s' \"$RUA_INSTALL_DIR\" > \"$RUA_BIN_DIR/install-root-used\"\n",
                "exit 37\n",
            ),
        )?;

        let first_install = || {
            StandaloneInstall::from_shortcut(&layout.executable, &layout.first_shortcut)
                .ok_or("the packaged shortcut was not recognized")
        };
        let release = Version::new(u64::MAX, 0, 0);
        apply_release(first_install()?, &release, true)?;
        assert!(
            !layout.first_bin.join("attempted-update").exists(),
            "a check never runs the installer"
        );

        let failure = apply_release(first_install()?, &release, false)
            .expect_err("a failed installer does not report success");
        assert!(
            failure.contains("37"),
            "the installer status reaches the operator: {failure}"
        );
        assert_eq!(
            fs::read_to_string(layout.first_bin.join("attempted-update"))?,
            format!("v{release}"),
            "the installer receives the release version"
        );
        assert_eq!(
            fs::read_to_string(layout.first_bin.join("install-root-used"))?,
            layout.install_root.to_string_lossy(),
            "the installer receives the discovered install root"
        );
        assert!(
            !layout.second_bin.join("attempted-update").exists(),
            "the invoked shortcut's bin directory is the one updated"
        );
        Ok(())
    }

    #[test]
    fn automatic_checks_are_exclusive_and_throttled() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let install_root = temporary.path();
        let age_stamp = |age: Duration| -> io::Result<()> {
            let stamp = OpenOptions::new()
                .write(true)
                .open(install_root.join(".last-update-check"))?;
            stamp.set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now()
                        .checked_sub(age)
                        .expect("a positive age"),
                ),
            )
        };

        let first_check = lock_due_check(install_root);
        assert!(
            first_check.is_some(),
            "with no recorded check an update check is due"
        );
        assert!(
            lock_due_check(install_root).is_none(),
            "the held lock excludes a concurrent check"
        );
        drop(first_check);

        record_check(install_root, true);
        assert!(
            lock_due_check(install_root).is_none(),
            "a completed check snoozes immediate rechecks"
        );
        age_stamp(Duration::from_hours(6))?;
        assert!(
            lock_due_check(install_root).is_none(),
            "a six-hour-old completion is still inside the day-long cooldown"
        );
        age_stamp(Duration::from_hours(25))?;
        let due = lock_due_check(install_root);
        assert!(
            due.is_some(),
            "a day-old completion makes the check due again"
        );
        drop(due);

        record_check(install_root, false);
        assert!(
            lock_due_check(install_root).is_none(),
            "a failed check snoozes immediate rechecks"
        );
        age_stamp(Duration::from_hours(6))?;
        assert!(
            lock_due_check(install_root).is_some(),
            "a six-hour-old failure is past the five-minute retry cooldown"
        );
        record_check(install_root, false);
        age_stamp(Duration::from_mins(4))?;
        assert!(
            lock_due_check(install_root).is_none(),
            "a four-minute-old failure is still inside the retry cooldown"
        );
        Ok(())
    }

    #[test]
    fn release_requires_both_uploaded_platform_assets() -> Result<(), String> {
        let archive = "rua-linux-amd64.tar.gz";
        let checksum = format!("{archive}.sha256");
        let digest = format!("sha256:{}", "a".repeat(64));
        let asset = |name: &str, digest: Option<&str>| {
            let asset = ReleaseAsset::new(name, "");
            digest.map_or(asset.clone(), |digest| asset.with_digest(digest))
        };
        let uploaded = || {
            vec![
                asset(archive, Some(&digest)),
                asset(&checksum, Some(&digest)),
            ]
        };
        let rejected = |assets: &[ReleaseAsset]| {
            installable_version("1.2.3", assets, archive)
                .expect_err("an incomplete release is not installable")
        };

        for (assets, missing) in [
            (vec![], archive),
            (vec![asset(&checksum, Some(&digest))], archive),
            (
                vec![asset(archive, None), asset(&checksum, Some(&digest))],
                archive,
            ),
            (
                vec![asset(archive, Some("")), asset(&checksum, Some(&digest))],
                archive,
            ),
            (vec![asset(archive, Some(&digest))], checksum.as_str()),
            (
                vec![asset(archive, Some(&digest)), asset(&checksum, None)],
                checksum.as_str(),
            ),
        ] {
            let diagnostic = rejected(&assets);
            assert!(
                diagnostic.contains(&format!("missing {missing}")),
                "{diagnostic} must name {missing}"
            );
        }
        assert_eq!(
            installable_version("1.2.3", &uploaded(), archive)?,
            Version::new(1, 2, 3)
        );
        assert!(
            installable_version("1.2.3", &uploaded(), "rua-macos-arm64.tar.gz").is_err(),
            "another platform's archive must not satisfy this one"
        );
        assert!(
            installable_version("1.2.3-rc.1", &uploaded(), archive).is_err(),
            "prereleases are not standalone updates"
        );
        Ok(())
    }
}
