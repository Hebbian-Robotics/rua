use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use sqlx_core::{query::query, raw_sql::raw_sql, transaction::Transaction};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode, Postgres};
use tokio::runtime::Runtime;

use super::{Database, Deployment, PostgresScope, SCHEMA};

// WHY: The server's fleet supervisor and database workers are synchronous.
// Keep pooled connection IO alive across both sets of callers.
static RUNTIME: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("rua-database")
        .enable_all()
        .build()
});

fn runtime() -> Result<&'static Runtime> {
    RUNTIME
        .as_ref()
        .map_err(|error| anyhow::anyhow!("Database runtime: {error}"))
}

pub fn pool(url: &str, limit: u32) -> Result<PgPool> {
    let _guard = runtime()?.enter();
    Ok(PgPoolOptions::new()
        .max_connections(limit)
        // WHY: Idle sessions occupy a server connection on session poolers.
        .idle_timeout(Duration::from_secs(60))
        .acquire_slow_threshold(Duration::from_millis(250))
        .acquire_timeout(Duration::from_secs(4))
        .connect_lazy_with(options(url)?))
}

pub(crate) fn wait<T>(future: impl Future<Output = Result<T, sqlx_core::Error>>) -> Result<T> {
    runtime()?.block_on(async {
        tokio::time::timeout(Duration::from_secs(12), future)
            .await
            .context("PostgreSQL operation timed out")?
            .map_err(Into::into)
    })
}

fn options(url: &str) -> Result<PgConnectOptions> {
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

// INVARIANT: Serialize read-modify-write operations across all server processes,
// including initial schema creation, just as SQLite BEGIN IMMEDIATE does.
pub(super) fn begin(
    pool: &PgPool,
    write: bool,
    deployment: Option<&Deployment>,
) -> Result<Transaction<'static, Postgres>> {
    wait(async {
        let mut transaction = pool.begin().await?;
        if write {
            query("SELECT pg_advisory_xact_lock(1953853696, 1)")
                .execute(&mut *transaction)
                .await?;
        } else {
            query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut *transaction)
                .await?;
        }
        // INVARIANT: Never inherit a namespace or search path from the previous
        // borrower of a pooled session. The database checks the login as well.
        if let Some(deployment) = deployment {
            query("SELECT set_config('rua.namespace', $1, true)")
                .bind(&deployment.namespace)
                .execute(&mut *transaction)
                .await?;
            let (schema, authorize) = match deployment.scope {
                PostgresScope::Catalog(_) => (
                    "SET LOCAL search_path TO rua_catalog, pg_temp",
                    "SELECT rua_catalog.namespace()",
                ),
                PostgresScope::Inventory => (
                    "SET LOCAL search_path TO rua_inventory, pg_temp",
                    "SELECT rua_inventory.namespace()",
                ),
            };
            query(schema).execute(&mut *transaction).await?;
            query(authorize).execute(&mut *transaction).await?;
        } else {
            query("SET LOCAL search_path TO rua_server, pg_temp")
                .execute(&mut *transaction)
                .await?;
        }
        Ok(transaction)
    })
}

impl Database {
    pub(super) fn postgres(url: &str) -> Result<Self> {
        let pool = pool(url, 6)?;
        let mut transaction = begin(&pool, true, None)?;
        wait(query("CREATE SCHEMA IF NOT EXISTS rua_server").execute(&mut *transaction))?;
        wait(raw_sql(SCHEMA).execute(&mut *transaction))?;
        wait(transaction.commit())?;
        Ok(Self::Postgres(std::sync::Arc::new(
            super::PostgresDatabase {
                pool,
                deployment: None,
            },
        )))
    }
}
