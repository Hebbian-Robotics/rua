use anyhow::Result;
use sqlx_core::{query::query, transaction::Transaction};
use sqlx_postgres::{PgConnectOptions, PgSslMode, Postgres};

#[repr(i32)]
pub enum AdvisoryLock {
    ServerWrite = 1,
    CameraViewerGrants = 2,
    HistorySchema = 3,
}

impl AdvisoryLock {
    pub const NAMESPACE: i32 = 1_953_853_696;

    pub async fn acquire_until_commit(
        self,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<()> {
        query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(Self::NAMESPACE)
            .bind(self as i32)
            .execute(&mut **transaction)
            .await?;
        Ok(())
    }
}

pub fn connection_options(url: &str) -> Result<PgConnectOptions> {
    let options = url
        .parse::<PgConnectOptions>()
        .map_err(|_| anyhow::anyhow!("Invalid PostgreSQL connection settings"))?;
    let loopback = options
        .get_host()
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if loopback && matches!(options.get_ssl_mode(), PgSslMode::Disable) {
        return Ok(options);
    }
    Ok(options.ssl_mode(PgSslMode::VerifyFull))
}
