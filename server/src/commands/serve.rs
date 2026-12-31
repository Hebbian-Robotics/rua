use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(clap::Args)]
pub(crate) struct ServeArguments {
    /// Static server settings. Set `RUA_DATABASE_URL` for PostgreSQL or a specific SQLite file.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) selection: crate::controller_backend::discovery::SelectionArguments,
    /// Defaults to `$HEBBIAN_PROFILE_DIRECTORY`, else the installed or checkout
    /// robot catalog above the server binary or the working directory.
    #[arg(long)]
    pub(crate) profile_directory: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) http: HttpArguments,
    /// Serve camera snapshots and recordings (`hebbian-rua-media serve`) on this address.
    #[arg(long, default_value = "127.0.0.1:8781")]
    pub(crate) media_address: SocketAddr,
    /// Add or override a USB camera as `name=device`. Repeat for multiple cameras.
    ///
    /// Run `hebbian-rua-server camera devices` for device paths or indices. For example, pass
    /// `--camera wrist=2 --camera overhead=4`. Use `name=none` to drop a profile camera.
    #[arg(long = "camera", value_parser = parse_camera)]
    pub(crate) cameras: Vec<(String, Option<String>)>,
    /// Where the control groups' configs and a simulator's plant sockets go, as
    /// `NAME.plant.sock`. Default: a new short directory in `/tmp`, so the socket paths fit.
    #[arg(long)]
    pub(crate) work_directory: Option<PathBuf>,
    /// Where the cycle traces go. Default: the config's own.
    #[arg(long)]
    pub(crate) trace_directory: Option<PathBuf>,
    /// How long to wait for your simulator to connect to each plant socket.
    #[arg(long, default_value_t = 30.0)]
    pub(crate) simulator_connect_seconds: f64,
    /// How long your simulator may take to answer one step before the control group trips.
    #[arg(long, default_value_t = 5.0)]
    pub(crate) simulator_reply_seconds: f64,
}

#[derive(clap::Args)]
pub(crate) struct HttpArguments {
    /// Serve the server HTTP API and event stream on this address.
    #[arg(long, default_value = "127.0.0.1:8792")]
    pub(crate) http_address: String,
    /// Give every client that can reach the API operator access to all robots without signing in.
    /// Use only on a trusted network. Cannot be combined with `RUA_WORKSPACE_OIDC_CONFIG`.
    #[arg(long)]
    pub(crate) allow_unauthenticated: bool,
}

fn parse_camera(text: &str) -> Result<(String, Option<String>), String> {
    match text.split_once('=') {
        Some((name, "none")) if !name.is_empty() => Ok((name.to_owned(), None)),
        Some((name, device)) if !name.is_empty() && !device.is_empty() => {
            Ok((name.to_owned(), Some(device.to_owned())))
        }
        _ => Err("expected NAME=DEVICE or NAME=none".to_owned()),
    }
}
