// WHY: The built-in server stores workspace and provisioning records in one database.
// Both drivers run the same parameterized SQL and domain transactions.
use std::cell::RefCell;
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OpenFlags, TransactionBehavior};
use sqlx_core::transaction::Transaction;
use sqlx_postgres::Postgres;

pub(crate) mod postgres;
pub(crate) mod query;
pub(crate) use query::{Row, params};

const SCHEMA: &str = concat!(
    include_str!("workspaces.sql"),
    "\n",
    include_str!("configuration.sql")
);

#[derive(Clone)]
pub(crate) enum Database {
    Sqlite(Arc<PathBuf>),
    Postgres(Arc<PostgresDatabase>),
}

pub(crate) struct PostgresDatabase {
    pub(crate) pool: sqlx_postgres::PgPool,
    scope: Option<PostgresScope>,
}

pub(crate) enum PostgresScope {
    Inventory(Arc<dyn crate::inventory::InventoryPolicy>),
    Catalog(Arc<dyn crate::workspace_catalog::WorkspacePolicy>),
}

// WHY: The drivers both roll back a dropped transaction. Callers never need
// to pair BEGIN with cleanup on each early return.
pub(crate) enum Connection<'database> {
    Sqlite(rusqlite::Transaction<'database>),
    Postgres(
        RefCell<Transaction<'static, Postgres>>,
        Option<&'database PostgresScope>,
    ),
}

fn sqlite_path() -> Option<PathBuf> {
    match std::env::var("RUA_DATABASE_URL") {
        Ok(url) => url.strip_prefix("sqlite://").map(PathBuf::from),
        Err(std::env::VarError::NotPresent) => std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|data| data.join("rua/workspaces.sqlite3")),
        Err(_) => None,
    }
}

fn sqlite_connection(path: &Path) -> Result<rusqlite::Connection> {
    // INVARIANT: Opening a missing live database must fail. Recreating an
    // empty database would appear to the fleet as retirement of every robot.
    let connection = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(connection)
}

impl Connection<'_> {
    pub(crate) fn has_authority(&self) -> bool {
        matches!(self, Self::Postgres(_, Some(_)))
    }

    pub(crate) fn workspace_policy(
        &self,
    ) -> Option<&dyn crate::workspace_catalog::WorkspacePolicy> {
        match self {
            Self::Postgres(_, Some(PostgresScope::Catalog(policy))) => Some(policy.as_ref()),
            Self::Sqlite(_) | Self::Postgres(..) => None,
        }
    }

    // INVARIANT: An authority must operate on the transaction that owns the write.
    pub(crate) fn with_postgres<T>(
        &self,
        operation: impl AsyncFnOnce(&mut sqlx_postgres::PgConnection) -> Result<T>,
    ) -> Result<T> {
        let Self::Postgres(transaction, Some(_)) = self else {
            bail!("A PostgreSQL authority requires a scoped transaction");
        };
        let mut transaction = transaction.try_borrow_mut()?;
        postgres::wait_for(operation(&mut transaction))
    }
}

impl Database {
    pub(crate) fn scoped_postgres(pool: sqlx_postgres::PgPool, scope: PostgresScope) -> Self {
        Self::Postgres(Arc::new(PostgresDatabase {
            pool,
            scope: Some(scope),
        }))
    }

    fn scope(&self) -> Option<&PostgresScope> {
        match self {
            Self::Postgres(database) => database.scope.as_ref(),
            Self::Sqlite(_) => None,
        }
    }

    pub(crate) fn inventory_policy(&self) -> Option<&dyn crate::inventory::InventoryPolicy> {
        match self.scope()? {
            PostgresScope::Inventory(policy) => Some(policy.as_ref()),
            PostgresScope::Catalog(_) => None,
        }
    }

    pub(crate) fn workspace_policy(
        &self,
    ) -> Option<&dyn crate::workspace_catalog::WorkspacePolicy> {
        match self.scope()? {
            PostgresScope::Catalog(policy) => Some(policy.as_ref()),
            PostgresScope::Inventory(_) => None,
        }
    }

    pub(crate) fn configured() -> Result<Self> {
        if let Some(path) = sqlite_path() {
            ensure!(
                path.is_absolute(),
                "Use sqlite:///absolute/path for RUA_DATABASE_URL"
            );
            return Self::sqlite(&path);
        }
        match std::env::var("RUA_DATABASE_URL") {
            Ok(url) if url.starts_with("postgresql://") || url.starts_with("postgres://") => {
                Self::postgres(&url)
            }
            _ => bail!(
                "Set RUA_DATABASE_URL to sqlite:///absolute/path or postgresql://host/database, or set HOME for default SQLite storage"
            ),
        }
    }

    pub(crate) fn sqlite(path: &Path) -> Result<Self> {
        let filename = path.file_name().context("Expected a database filename")?;
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        // WHY: On macOS /var is a symlink. Resolve parents once while keeping
        // NOFOLLOW protection for the database itself.
        let path = directory.canonicalize()?.join(filename);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("Cannot open RUA database {}", path.display()))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.uid() == nix::unistd::Uid::effective().as_raw(),
            "Use a regular SQLite file owned by the server user without hard links"
        );
        // INVARIANT: Verify the SQLite file signature before changing permissions on a nonempty file.
        if metadata.mode() & 0o077 != 0 {
            if metadata.len() > 0 {
                let mut signature = [0; 16];
                std::io::Read::read_exact(&mut &file, &mut signature)?;
                ensure!(
                    &signature == b"SQLite format 3\0",
                    "Expected a SQLite database"
                );
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        let mut connection = sqlite_connection(&path)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(SCHEMA)?;
        transaction.commit()?;
        Ok(Self::Sqlite(Arc::new(path)))
    }

    pub(crate) fn read<T>(
        &self,
        operation: impl FnOnce(&Connection<'_>) -> Result<T>,
    ) -> Result<T> {
        self.transaction(false, operation)
    }

    pub(crate) fn write<T>(
        &self,
        operation: impl FnOnce(&Connection<'_>) -> Result<T>,
    ) -> Result<T> {
        self.transaction(true, operation)
    }

    fn transaction<T>(
        &self,
        write: bool,
        operation: impl FnOnce(&Connection<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut sqlite;
        let connection = match self {
            Self::Sqlite(path) => {
                sqlite = sqlite_connection(path)?;
                let behavior = if write {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                };
                Connection::Sqlite(sqlite.transaction_with_behavior(behavior)?)
            }
            Self::Postgres(database) => {
                let scope = database.scope.as_ref();
                let transaction = postgres::begin(&database.pool, write, scope)?;
                Connection::Postgres(RefCell::new(transaction), scope)
            }
        };
        let result = operation(&connection)?;
        match connection {
            Connection::Sqlite(transaction) => transaction.commit()?,
            Connection::Postgres(transaction, _) => {
                postgres::wait(transaction.into_inner().commit())?;
            }
        }
        Ok(result)
    }
}
