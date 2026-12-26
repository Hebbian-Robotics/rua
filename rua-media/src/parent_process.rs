use std::time::Duration;

const PARENT_POLL_INTERVAL: Duration = Duration::from_millis(500);

// WHY: After the server exits, the OS reparents its media child.
pub async fn wait_for_server_exit(server_pid: Option<u32>) {
    let Some(server_pid) = server_pid else {
        return std::future::pending().await;
    };
    while std::os::unix::process::parent_id() == server_pid {
        tokio::time::sleep(PARENT_POLL_INTERVAL).await;
    }
}
