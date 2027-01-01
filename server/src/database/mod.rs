// WHY: The built-in server stores workspace and provisioning records in one database.
// Both drivers run the same parameterized SQL and domain transactions.
use std::cell::RefCell;
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::inventory::PostgresInventory;
use crate::workspace_catalog::{PostgresCatalog, WorkspaceAuthority, WorkspacePolicy};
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

pub(crate) enum InventoryAuthority<'a> {
    Server,
    Provisioned(&'a dyn crate::inventory::InventoryPolicy),
}

pub(crate) enum PostgresDatabase {
    Server(sqlx_postgres::PgPool),
    Inventory(PostgresInventory),
    Catalog(PostgresCatalog),
}

impl PostgresDatabase {
    pub(crate) fn pool(&self) -> &sqlx_postgres::PgPool {
        match self {
            Self::Server(pool) => pool,
            Self::Inventory(inventory) => &inventory.pool,
            Self::Catalog(catalog) => &catalog.pool,
        }
    }
}

fn workspace_authority(database: Option<&PostgresDatabase>) -> Option<&WorkspaceAuthority> {
    match database {
        None | Some(PostgresDatabase::Server(_)) => Some(&WorkspaceAuthority::InstanceOperators),
        Some(PostgresDatabase::Catalog(catalog)) => Some(&catalog.authority),
        Some(PostgresDatabase::Inventory(_)) => None,
    }
}

// WHY: The drivers both roll back a dropped transaction. Callers never need
// to pair BEGIN with cleanup on each early return.
pub(crate) enum Connection<'database> {
    Sqlite(rusqlite::Transaction<'database>),
    Postgres(
        RefCell<Transaction<'static, Postgres>>,
        &'database PostgresDatabase,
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
    pub(crate) fn workspace_authority(&self) -> Option<&WorkspaceAuthority> {
        workspace_authority(match self {
            Self::Sqlite(_) => None,
            Self::Postgres(_, database) => Some(database),
        })
    }

    pub(crate) fn catalog(&self) -> Option<&PostgresCatalog> {
        match self {
            Self::Postgres(_, PostgresDatabase::Catalog(catalog)) => Some(catalog),
            Self::Sqlite(_)
            | Self::Postgres(_, PostgresDatabase::Server(_) | PostgresDatabase::Inventory(_)) => {
                None
            }
        }
    }

    // INVARIANT: An authority must operate on the transaction that owns the write.
    pub(crate) fn with_postgres<T>(
        &self,
        operation: impl AsyncFnOnce(&mut sqlx_postgres::PgConnection) -> Result<T>,
    ) -> Result<T> {
        let Self::Postgres(
            transaction,
            PostgresDatabase::Catalog(_) | PostgresDatabase::Inventory(_),
        ) = self
        else {
            bail!("A PostgreSQL authority requires a scoped transaction");
        };
        let mut transaction = transaction.try_borrow_mut()?;
        postgres::wait_for(operation(&mut transaction))
    }
}

impl Database {
    fn postgres_database(&self) -> Option<&PostgresDatabase> {
        match self {
            Self::Postgres(database) => Some(database),
            Self::Sqlite(_) => None,
        }
    }

    pub(crate) fn inventory_authority(&self) -> Result<InventoryAuthority<'_>> {
        match self.postgres_database() {
            None | Some(PostgresDatabase::Server(_)) => Ok(InventoryAuthority::Server),
            Some(PostgresDatabase::Inventory(inventory)) => {
                Ok(InventoryAuthority::Provisioned(inventory.policy.as_ref()))
            }
            Some(PostgresDatabase::Catalog(_)) => {
                bail!("A workspace catalog cannot provision controllers")
            }
        }
    }

    pub(crate) fn supports_enrollment_with(&self, catalog: &Self) -> bool {
        match (self, catalog) {
            (Self::Sqlite(inventory), Self::Sqlite(workspaces)) => inventory == workspaces,
            (Self::Postgres(inventory), Self::Postgres(workspaces)) => {
                match (inventory.as_ref(), workspaces.as_ref()) {
                    (PostgresDatabase::Server(_), PostgresDatabase::Server(_)) => {
                        Arc::ptr_eq(inventory, workspaces)
                    }
                    (PostgresDatabase::Inventory(_), PostgresDatabase::Catalog(catalog)) => {
                        matches!(catalog.authority, WorkspaceAuthority::Catalog(_))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    pub(crate) fn workspace_authority(&self) -> Option<&WorkspaceAuthority> {
        workspace_authority(self.postgres_database())
    }

    pub(crate) fn workspace_policy(&self) -> Option<&dyn WorkspacePolicy> {
        match self.postgres_database()? {
            PostgresDatabase::Catalog(catalog) => Some(catalog.policy.as_ref()),
            PostgresDatabase::Inventory(_) | PostgresDatabase::Server(_) => None,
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
                let transaction = postgres::begin(database, write)?;
                Connection::Postgres(RefCell::new(transaction), database)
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
