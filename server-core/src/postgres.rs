use anyhow::Result;
use sqlx_postgres::{PgConnectOptions, PgSslMode};

pub fn connection_options(url: &str) -> Result<PgConnectOptions> {
    let options = url
        .parse::<PgConnectOptions>()
        .map_err(|_| anyhow::anyhow!("Invalid PostgreSQL connection settings"))?;
    let local = options
        .get_host()
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    Ok(
        if local && matches!(options.get_ssl_mode(), PgSslMode::Disable) {
            options
        } else {
            options.ssl_mode(PgSslMode::VerifyFull)
        },
    )
}
