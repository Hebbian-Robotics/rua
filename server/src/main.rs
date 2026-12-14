#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    hebbian_rua_server::run_server_cli(hebbian_rua_server::ServerExtensions::default())
}
