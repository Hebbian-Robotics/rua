#[cfg(target_os = "linux")]
use hebbian_rua_server::ServerAllocator;

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL_ALLOCATOR: ServerAllocator = ServerAllocator;

fn main() -> anyhow::Result<()> {
    hebbian_rua_server::run_server_cli(hebbian_rua_server::ServerExtensions::default())
}
