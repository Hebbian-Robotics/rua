pub mod error;
#[doc(hidden)]
pub mod parent_process;
pub mod recorder;

pub use recorder::follow_server;

use std::collections::BTreeSet;
use tokio::io::AsyncReadExt;

#[doc(hidden)]
pub async fn read_rooms(path: &std::path::Path) -> std::io::Result<BTreeSet<String>> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(65_537).read_to_end(&mut bytes).await?;
    if bytes.len() > 65_536 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Too many camera subscription bytes",
        ));
    }
    let rooms: BTreeSet<String> = serde_json::from_slice(&bytes)?;
    if rooms.iter().any(String::is_empty) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Empty camera room name",
        ));
    }
    Ok(rooms)
}
