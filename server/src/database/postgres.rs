use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use hebbian_rua_core::postgres::{AdvisoryLock, connection_options};
use sqlx_core::{query::query, raw_sql::raw_sql, transaction::Transaction};
use sqlx_postgres::{PgPool, PgPoolOptions, Postgres};
use tokio::runtime::Runtime;

use super::{Database, PostgresDatabase, SCHEMA};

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
        .connect_lazy_with(connection_options(url)?))
}

pub(crate) fn wait<T>(future: impl Future<Output = Result<T, sqlx_core::Error>>) -> Result<T> {
    wait_for(async { Ok(future.await?) })
}

pub(crate) fn wait_for<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    runtime()?.block_on(async {
        tokio::time::timeout(Duration::from_secs(12), future)
            .await
            .context("PostgreSQL operation timed out")?
    })
}

pub(super) fn begin(
    database: &PostgresDatabase,
    write: bool,
) -> Result<Transaction<'static, Postgres>> {
    wait_for(async {
        let mut transaction = database.pool().begin().await?;
        if write {
            AdvisoryLock::ServerWrite
                .acquire_until_commit(&mut transaction)
                .await?;
        } else {
            query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut *transaction)
                .await?;
        }
        match database {
            PostgresDatabase::Catalog(catalog) => catalog.policy.begin(&mut transaction).await?,
            PostgresDatabase::Inventory(inventory) => {
                inventory.policy.begin(&mut transaction).await?;
            }
            PostgresDatabase::Server(_) => {
                query("SET LOCAL search_path TO rua_server, pg_temp")
                    .execute(&mut *transaction)
                    .await?;
            }
        }
        Ok(transaction)
    })
}

impl Database {
    pub(super) fn postgres(url: &str) -> Result<Self> {
        let database = PostgresDatabase::Server(pool(url, 6)?);
        let mut transaction = begin(&database, true)?;
        wait(query("CREATE SCHEMA IF NOT EXISTS rua_server").execute(&mut *transaction))?;
        wait(raw_sql(SCHEMA).execute(&mut *transaction))?;
        wait(transaction.commit())?;
        Ok(Self::Postgres(std::sync::Arc::new(database)))
    }
}
