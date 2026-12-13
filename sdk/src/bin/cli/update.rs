//! Public release updates for standalone installations managed by the shell installer.

use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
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

struct StandaloneInstall {
    install_root: PathBuf,
    bin_directory: PathBuf,
    installer: PathBuf,
}

impl StandaloneInstall {
    fn discover() -> Option<Self> {
        let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
        // INVARIANT: The archive keeps its executable in the wheel's .data/scripts directory.
        let bundle = executable.ancestors().nth(3)?;
        let receipt = fs::read_to_string(bundle.join(".rua-bin-directory")).ok()?;
        let bin_directory = PathBuf::from(receipt.strip_suffix('\n')?);
        let installer = bundle.join("install.sh");
        if !bin_directory.is_absolute()
            || bin_directory.join("rua").canonicalize().ok()? != executable
            || !installer.is_file()
        {
            return None;
        }
        Some(Self {
            install_root: bundle.parent()?.to_owned(),
            bin_directory,
            installer,
        })
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

async fn latest_version(timeout: Duration) -> Result<Version, String> {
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
    release
        .tag_name
        .strip_prefix('v')
        .and_then(|version| Version::parse(version).ok())
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
        .ok_or_else(|| format!("Unexpected public release tag {:?}", release.tag_name))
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

    // WHY: Record failures too so offline use and rate limits stay quiet.
    let stamp = install.install_root.join(".last-update-check");
    let recently_checked = fs::metadata(&stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < CHECK_INTERVAL);
    if recently_checked {
        return;
    }
    let Ok(stamp_file) = tempfile::NamedTempFile::new_in(&install.install_root) else {
        return;
    };
    if stamp_file.persist(stamp).is_err() {
        return;
    }
    if let Ok(version) = latest_version(Duration::from_millis(750)).await
        && newer_than_installed(&version)
    {
        eprintln!("{}", available_message(&version));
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
    if !newer_than_installed(&latest) {
        println!(
            "rua {} is up to date (latest published: {latest}).",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }
    if check_only {
        println!("{}", available_message(&latest));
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
