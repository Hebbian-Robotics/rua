use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;

pub(crate) fn run_client(name: &str, arguments: &[OsString]) -> anyhow::Result<()> {
    exec(&client_executable()?, name, arguments)
}

pub(crate) fn run_camera_publish(arguments: &[OsString]) -> anyhow::Result<()> {
    let executable = client_executable()?;
    Err(Command::new(&executable)
        .arg0("rua camera publish")
        .args(arguments)
        .env("HEBBIAN_MEDIA", crate::media::find_media(None))
        .exec())
    .with_context(|| format!("Cannot start {}", executable.display()))
}

fn client_executable() -> anyhow::Result<PathBuf> {
    let executable = std::env::current_exe()?
        .canonicalize()?
        .with_file_name("hebbian-rua");
    anyhow::ensure!(
        executable.is_file(),
        "Cannot find the RUA client companion beside the server"
    );
    Ok(executable)
}

pub(crate) fn run_so101(arguments: &[OsString]) -> anyhow::Result<()> {
    anyhow::ensure!(
        arguments
            .first()
            .is_none_or(|argument| argument != "update"),
        "The SO-101 companion is bundled with RUA. Update RUA to upgrade it."
    );
    let native_executable = std::env::current_exe()?.canonicalize()?;
    let installed = std::env::var_os("HEBBIAN_RUA_INSTALL_DATA").map(PathBuf::from);
    let bundle = native_executable
        .parent()
        .map(|directory| directory.join("../data"));
    let executable = installed
        .into_iter()
        .chain(bundle)
        .map(|directory| directory.join("share/hebbian-rua-so101/so101"))
        .find(|path| path.is_file())
        .or_else(|| {
            let adjacent = native_executable.with_file_name("so101");
            adjacent.is_file().then_some(adjacent)
        })
        .context("Cannot find the SO-101 companion")?;
    exec(&executable, "rua so101", arguments)
}

pub(crate) fn run_camera_publisher(arguments: &[OsString]) -> anyhow::Result<()> {
    let arguments: Vec<_> = std::iter::once(OsString::from("livekit"))
        .chain(arguments.iter().cloned())
        .collect();
    exec(&crate::media::find_media(None), "rua camera", &arguments)
}

fn exec(executable: &Path, name: &str, arguments: &[OsString]) -> anyhow::Result<()> {
    Err(Command::new(executable).arg0(name).args(arguments).exec())
        .with_context(|| format!("Cannot start {}", executable.display()))
}
