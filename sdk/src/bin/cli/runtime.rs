//! Local processes have their own option parsers and process lifetimes.
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub(super) fn commands(client: clap::Command) -> clap::Command {
    client
        .subcommand(
            clap::Command::new("controller")
                .about("Connect a robot on this machine to a RUA server")
                .subcommand_required(true)
                .subcommand(clap::Command::new("start").about("Start a provisioned controller")),
        )
        .subcommand(
            clap::Command::new("server")
                .about("Manage a separately installed self-hosted server")
                .subcommand_required(true)
                .subcommand(clap::Command::new("start").about("Run hebbian-rua-server serve")),
        )
        .mut_subcommand("camera", |camera| {
            camera
                .subcommand(clap::Command::new("devices").about("List local capture devices"))
                .subcommand(clap::Command::new("publish").about("Publish a local camera to RUA"))
                .subcommand(clap::Command::new("livekit").about("Publish directly to LiveKit"))
        })
}

fn companion(executable: &Path, name: &str) -> Option<PathBuf> {
    let executable = executable.canonicalize().ok()?;
    let directory = executable.parent()?;
    // CONSTRAINT: The standalone archive preserves the wheel's data directory. Python
    // installers move its contents into the environment prefix.
    let prefix = directory.parent()?;
    let data = if directory.ends_with("scripts") {
        prefix.join("data")
    } else {
        prefix.to_owned()
    };
    [
        data.join("share/hebbian-rua-cli/bin").join(name),
        directory.join(name),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

const CAMERA: &str = "hebbian-rua-camera";
const CONTROLLER: &str = "hebbian-rua-controller";

fn bundled_companion(bundle: &Path, name: &str) -> Option<PathBuf> {
    companion(&bundle.join("bin/rua"), name)
}

fn cached_companion(name: &str) -> Result<PathBuf, String> {
    let archive = crate::update::platform_archive()?;
    let version = env!("CARGO_PKG_VERSION");
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .ok_or("Set HOME or XDG_CACHE_HOME for the RUA companion cache")?
        .join("rua/companions")
        .join(version);
    let bundle = cache.join(archive.trim_end_matches(".tar.gz"));
    if let Some(program) = bundled_companion(&bundle, name) {
        return Ok(program);
    }
    fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(bundle.with_extension("lock"))
        .map_err(|error| error.to_string())?;
    lock.lock().map_err(|error| error.to_string())?;
    if let Some(program) = bundled_companion(&bundle, name) {
        return Ok(program);
    }

    install_bundle(&cache, &bundle, version, archive)?;
    bundled_companion(&bundle, name)
        .ok_or_else(|| format!("Missing {name} in {}", bundle.display()))
}

fn install_bundle(cache: &Path, bundle: &Path, version: &str, archive: &str) -> Result<(), String> {
    // WHY: Cargo installs just rua. Run the same checksum-verifying installer under
    // a private prefix, without modifying Cargo's bin directory or PATH.
    eprintln!("Downloading RUA v{version} controller and camera tools ({archive})...");
    let staging = tempfile::tempdir_in(cache).map_err(|error| error.to_string())?;
    let output = Command::new("sh")
        .arg("-c")
        .arg(include_str!("install.sh"))
        .env("RUA_VERSION", format!("v{version}"))
        .env("RUA_INSTALL_DIR", staging.path().join("install"))
        .env("RUA_BIN_DIR", staging.path().join("bin"))
        .output()
        .map_err(|error| format!("Cannot run the RUA installer: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot install RUA v{version} tools: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let shortcut =
        fs::read_link(staging.path().join("bin/rua")).map_err(|error| error.to_string())?;
    let installed = shortcut
        .ancestors()
        .nth(2)
        .ok_or("Invalid RUA installation")?;
    for required in [CAMERA, CONTROLLER] {
        if bundled_companion(installed, required).is_none() {
            return Err(format!(
                "The RUA v{version} release lacks {required}. Install a newer CLI."
            ));
        }
    }
    // WHY: Cache cleanup can remove a single executable from an existing bundle.
    if bundle.exists() {
        fs::rename(bundle, staging.path().join("incomplete")).map_err(|error| error.to_string())?;
    }
    fs::rename(installed, bundle).map_err(|error| error.to_string())
}

fn resolve(name: &str) -> Result<PathBuf, String> {
    if name == CAMERA
        && let Some(media) = std::env::var_os("HEBBIAN_MEDIA")
    {
        return Ok(media.into());
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    if let Some(program) = companion(&executable, name) {
        return Ok(program);
    }
    if name == CAMERA
        && let Some(media) = companion(&executable, "hebbian-rua-media")
    {
        return Ok(media);
    }
    cached_companion(name)
}

pub(super) fn camera() -> Result<PathBuf, String> {
    resolve(CAMERA)
}

pub(super) fn controller() -> Result<PathBuf, String> {
    resolve(CONTROLLER)
}

// WHY: Forward before parsing global client options. For instance, camera publish
// accepts multiple --robot values while client operations select one robot.
pub(super) async fn dispatch(arguments: &[OsString]) -> Option<ExitCode> {
    let [group, action, options @ ..] = arguments else {
        return None;
    };
    let (program, operation) = match (group.to_str()?, action.to_str()?) {
        ("camera", "publish") => {
            return Some(crate::camera_publish::run(options.iter().cloned()).await);
        }
        ("camera", "devices") => (camera(), "camera-devices"),
        ("camera", "livekit") => (camera(), "livekit"),
        ("controller", "start") => (controller(), "controller"),
        ("server", "start") => (
            Ok(std::env::var_os("HEBBIAN_RUA_SERVER")
                .map_or_else(|| "hebbian-rua-server".into(), PathBuf::from)),
            "serve",
        ),
        _ => return None,
    };
    let program = match program {
        Ok(path) => path,
        Err(error) => {
            eprintln!("rua: {error}");
            return Some(ExitCode::FAILURE);
        }
    };
    let mut command = Command::new(&program);
    if operation == "serve" {
        command.arg0("rua server start");
    }
    let error = command.arg(operation).args(options).exec();
    eprintln!("Cannot start {}: {error}", program.display());
    if operation == "serve" {
        eprintln!(
            "Build the server separately and set HEBBIAN_RUA_SERVER to its path. See https://github.com/Hebbian-Robotics/rua/blob/main/docs/install-from-source.md"
        );
    }
    Some(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_launcher_finds_tools_in_the_wheel_data_directory() -> std::io::Result<()> {
        let bundle = tempfile::tempdir()?;
        let wheel = bundle.path().join("rua.data");
        let tools = wheel.join("data/share/hebbian-rua-cli/bin");
        fs::create_dir_all(&tools)?;
        fs::create_dir(wheel.join("scripts"))?;
        fs::File::create(wheel.join("scripts/rua"))?;
        fs::create_dir(bundle.path().join("bin"))?;
        let launcher = bundle.path().join("bin/rua");
        std::os::unix::fs::symlink("../rua.data/scripts/rua", &launcher)?;
        for name in [CAMERA, CONTROLLER] {
            let tool = tools.join(name);
            fs::File::create(&tool)?;
            assert_eq!(companion(&launcher, name), Some(tool.canonicalize()?));
        }
        Ok(())
    }
}
