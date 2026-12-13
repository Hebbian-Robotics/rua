use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{ConfigurationRevision, GroupConfiguration};
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use tokio::runtime::Runtime;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigurationDenial {
    Forbidden,
    InvalidBinding,
    Occupied,
    Stale,
}

impl std::error::Error for ConfigurationDenial {}

impl std::fmt::Display for ConfigurationDenial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Forbidden => "The operator cannot modify this configuration",
            Self::InvalidBinding => "The binding is outside the provisioned inventory",
            Self::Occupied => "Another assignment already owns this binding",
            Self::Stale => "The configuration has changed. Refresh the plan.",
        })
    }
}

fn database_error(error: sqlx_core::error::Error) -> anyhow::Error {
    let code = error
        .as_database_error()
        .and_then(sqlx_core::error::DatabaseError::code);
    let denial = match code.as_deref() {
        Some("42501") => ConfigurationDenial::Forbidden,
        Some("22023") => ConfigurationDenial::InvalidBinding,
        Some("23505") => ConfigurationDenial::Occupied,
        Some("40001") => ConfigurationDenial::Stale,
        _ => return error.into(),
    };
    anyhow::Error::new(error).context(denial)
}

pub(super) enum Store {
    Local(PathBuf),
    Postgres(PostgresStore),
}

impl Store {
    pub(super) fn open(directory: Option<&Path>) -> Result<Self> {
        match std::env::var("RUA_CONFIGURATION_DATABASE_URL") {
            Ok(url) => {
                ensure!(
                    directory.is_none(),
                    "Choose either local configuration storage or Postgres"
                );
                let namespace = std::env::var("RUA_CONFIGURATION_NAMESPACE")
                    .context("Postgres needs RUA_CONFIGURATION_NAMESPACE")?;
                ensure!(
                    !namespace.trim().is_empty(),
                    "Configuration namespace cannot be empty"
                );
                Ok(Self::Postgres(PostgresStore::open(&url, namespace)?))
            }
            Err(std::env::VarError::NotPresent) => {
                ensure!(
                    std::env::var_os("RUA_CONFIGURATION_NAMESPACE").is_none(),
                    "Configuration namespace requires a Postgres URL"
                );
                let directory = directory
                    .context("Set --configuration-directory for durable local configuration")?;
                std::fs::create_dir_all(directory)?;
                Ok(Self::Local(directory.canonicalize()?))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn load_or_initialize(
        &self,
        group: &str,
        initial: GroupConfiguration,
    ) -> Result<ConfigurationRevision> {
        let Self::Local(directory) = self else {
            return self.read(group);
        };
        let _lock = lock_group(directory, group)?;
        if !file(directory, group).try_exists()? {
            write_revision(
                directory,
                group,
                &ConfigurationRevision {
                    revision: 1,
                    configuration: initial,
                    verified_revision: None,
                    verified_configuration: None,
                },
            )?;
        }
        self.read(group)
    }

    pub(super) fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        let stored = match self {
            Self::Local(directory) => crate::tools::read_json(&file(directory, group))?,
            Self::Postgres(database) => database.execute(group, Action::Read)?,
        };
        stored
            .configuration
            .validate()
            .map_err(anyhow::Error::msg)?;
        if let Some(verified) = &stored.verified_configuration {
            verified.validate().map_err(anyhow::Error::msg)?;
            ensure!(
                stored.verified_revision != Some(stored.revision)
                    || verified == &stored.configuration,
                "Verified settings differ from the current revision for group {group}"
            );
        }
        ensure!(
            stored.revision > 0
                && stored.verified_revision.is_some() == stored.verified_configuration.is_some()
                && stored
                    .verified_revision
                    .is_none_or(|value| value > 0 && value <= stored.revision),
            "Inconsistent configuration revision for group {group}"
        );
        Ok(stored)
    }

    pub(super) fn commit(
        &self,
        group: &str,
        expected: u64,
        target: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        target.validate().map_err(anyhow::Error::msg)?;
        match self {
            Self::Local(directory) => self.update_local(directory, group, expected, |stored| {
                if stored.configuration != *target {
                    stored.revision = stored
                        .revision
                        .checked_add(1)
                        .context("Revision overflow")?;
                    stored.configuration = target.clone();
                }
                Ok(())
            }),
            Self::Postgres(database) => database.execute(
                group,
                Action::Commit {
                    expected,
                    target,
                    operator_proof: operator_proof.ok_or(ConfigurationDenial::Forbidden)?,
                },
            ),
        }
    }

    pub(super) fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        match self {
            Self::Local(directory) => self.update_local(directory, group, expected, |stored| {
                stored.verified_revision = Some(stored.revision);
                stored.verified_configuration = Some(stored.configuration.clone());
                Ok(())
            }),
            Self::Postgres(database) => database.execute(
                group,
                Action::Verify {
                    expected,
                    operator_proof: operator_proof.ok_or(ConfigurationDenial::Forbidden)?,
                },
            ),
        }
    }

    fn update_local(
        &self,
        directory: &Path,
        group: &str,
        expected: u64,
        change: impl FnOnce(&mut ConfigurationRevision) -> Result<()>,
    ) -> Result<ConfigurationRevision> {
        let _lock = lock_group(directory, group)?;
        let mut current = self.read(group)?;
        ensure!(
            current.revision == expected,
            "Configuration changed. Refresh the plan."
        );
        let previous = current.clone();
        change(&mut current)?;
        if current != previous {
            write_revision(directory, group, &current)?;
        }
        Ok(current)
    }
}

fn file(directory: &Path, group: &str) -> PathBuf {
    directory.join(format!("{group}.json"))
}

struct GroupLock(File);

impl Drop for GroupLock {
    fn drop(&mut self) {
        // WHY: A concurrent fork can briefly inherit the descriptor before exec.
        // Release the lock when this writer exits even if that copy is still open.
        let _ = self.0.unlock();
    }
}

fn lock_group(directory: &Path, group: &str) -> Result<GroupLock> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .mode(0o600)
        .open(directory.join(format!(".{group}.lock")))?;
    lock.try_lock()
        .context("Another writer is updating this configuration")?;
    Ok(GroupLock(lock))
}

fn write_revision(directory: &Path, group: &str, revision: &ConfigurationRevision) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut staged, revision)?;
    staged.as_file().sync_all()?;
    staged.persist(file(directory, group))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Action<'a> {
    Read,
    Commit {
        expected: u64,
        target: &'a GroupConfiguration,
        operator_proof: &'a str,
    },
    Verify {
        expected: u64,
        operator_proof: &'a str,
    },
}

pub(super) struct PostgresStore {
    namespace: String,
    pool: PgPool,
    runtime: Runtime,
}

impl PostgresStore {
    fn open(url: &str, namespace: String) -> Result<Self> {
        let options = url
            .parse::<PgConnectOptions>()
            .map_err(|_| anyhow::anyhow!("Invalid Postgres configuration settings"))?;
        // CONSTRAINT: A local development database may explicitly disable TLS. Never downgrade a remote connection.
        let local = options
            .get_host()
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        let options = if local && matches!(options.get_ssl_mode(), PgSslMode::Disable) {
            options
        } else {
            options.ssl_mode(PgSslMode::VerifyFull)
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("configuration-store")
            .enable_all()
            .build()?;
        let pool = {
            let _guard = runtime.enter();
            PgPoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options)
        };
        Ok(Self {
            namespace,
            pool,
            runtime,
        })
    }

    fn execute(&self, group: &str, action: Action<'_>) -> Result<ConfigurationRevision> {
        let statement = match action {
            Action::Read => "SELECT rua_configuration.read_group($1, $2)",
            // INVARIANT: Never pass a proof to a function expecting an operator name.
            Action::Commit { .. } => {
                "SELECT rua_configuration.commit_group($1, $2, $3, $4, p_proof => $5)"
            }
            Action::Verify { .. } => {
                "SELECT rua_configuration.verify_group($1, $2, $3, p_proof => $4)"
            }
        };
        let query = query_scalar::<_, Option<serde_json::Value>>(statement)
            .bind(&self.namespace)
            .bind(group);
        let query = match action {
            Action::Read => query,
            Action::Commit {
                expected,
                target,
                operator_proof,
            } => query
                .bind(i64::try_from(expected)?)
                .bind(serde_json::to_value(target)?)
                .bind(operator_proof),
            Action::Verify {
                expected,
                operator_proof,
            } => query.bind(i64::try_from(expected)?).bind(operator_proof),
        };
        let value = self
            .runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), query.fetch_one(&self.pool)).await
            })
            .context(
                "Configuration store timed out. Inspect the current revision before retrying.",
            )?
            .map_err(database_error)?
            .with_context(|| format!("No configuration has been provisioned for {group}"))?;
        Ok(serde_json::from_value(value)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_writer_can_lock_after_previous_writer_leaves_a_duplicate_descriptor() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let writer = lock_group(directory.path(), "pair")?;
        let inherited_descriptor = writer.0.try_clone()?;

        assert!(lock_group(directory.path(), "pair").is_err());
        drop(writer);
        let next_writer = lock_group(directory.path(), "pair")?;
        drop(inherited_descriptor);
        drop(next_writer);

        Ok(())
    }

    #[test]
    fn stale_write_does_not_undo_a_commit_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let original: GroupConfiguration =
            serde_json::from_value(serde_json::json!({"arms":{"left":{"device":"left"}}}))?;
        let first = store.load_or_initialize("pair", original.clone())?;
        store.verify("pair", first.revision, None)?;
        let mut changed = original.clone();
        changed.parked = true;
        let second = store.commit("pair", first.revision, &changed, None)?;
        assert!(
            store
                .commit("pair", first.revision, &original, None)
                .is_err()
        );
        assert!(store.verify("pair", first.revision, None).is_err());
        let restarted = Store::Local(directory.path().to_owned());
        let restored = restarted.load_or_initialize("pair", original.clone())?;
        assert_eq!(restored.verified_configuration, Some(original));
        assert_eq!(restored.configuration, changed);
        assert_eq!(restored.revision, second.revision);
        assert_eq!(
            restarted.commit("pair", second.revision, &changed, None)?,
            restored
        );
        Ok(())
    }
}
