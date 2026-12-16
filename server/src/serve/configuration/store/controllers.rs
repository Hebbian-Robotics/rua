use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hebbian_contracts::{
    ControllerFleet, ControllerProvisioning, ControllerProvisioningRevision, Identifier,
};

use super::{CameraArgument, ConfigurationDenial, Store, lock_group};

const CONTROLLER_DIRECTORY: &str = "controllers";
const GENERATION_FILE: &str = "generation";

fn controller_file(directory: &Path, controller: &Identifier) -> PathBuf {
    directory
        .join(CONTROLLER_DIRECTORY)
        .join(format!("{controller}.json"))
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

fn read_generation(directory: &Path) -> Result<u64> {
    match std::fs::read_to_string(directory.join(CONTROLLER_DIRECTORY).join(GENERATION_FILE)) {
        Ok(text) => text.trim().parse().context("Invalid controller generation"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

// INVARIANT: Every write survives power loss and a reader sees the old file or
// the new one, never a partial one.
fn write_durably(folder: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut staged, bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(target)?;
    File::open(folder)?.sync_all()?;
    Ok(())
}

// WHY: Decides a provisioning write without touching storage, so the rule is
// the same for every store and can be tested directly.
pub(super) fn next_revision(
    controller: &Identifier,
    current: Option<&ControllerProvisioningRevision>,
    expected: u64,
    change: ProvisioningChange<'_>,
) -> Result<Option<ControllerProvisioningRevision>, ConfigurationDenial> {
    let current_revision = current.map_or(0, |stored| stored.revision);
    if current_revision != expected {
        return Err(ConfigurationDenial::Stale);
    }
    if current.is_some_and(|stored| stored.retired_unix_millis.is_some()) {
        // INVARIANT: A retired controller never runs again; provision a new one.
        return Err(ConfigurationDenial::Occupied);
    }
    if let ProvisioningChange::Replace(provisioning) = change
        && provisioning.validate().is_err()
    {
        return Err(ConfigurationDenial::InvalidBinding);
    }
    let revision = current_revision + 1;
    Ok(match (change, current) {
        (ProvisioningChange::Replace(provisioning), Some(stored))
            if stored.provisioning == *provisioning =>
        {
            None
        }
        (ProvisioningChange::Replace(provisioning), _) => Some(ControllerProvisioningRevision {
            controller: controller.clone(),
            revision,
            provisioning: provisioning.clone(),
            retired_unix_millis: None,
        }),
        (ProvisioningChange::Retire { at_unix_millis }, Some(stored)) => {
            Some(ControllerProvisioningRevision {
                revision,
                retired_unix_millis: Some(at_unix_millis),
                ..stored.clone()
            })
        }
        (ProvisioningChange::Retire { .. }, None) => return Err(ConfigurationDenial::Stale),
    })
}

#[derive(Clone, Copy)]
pub(super) enum ProvisioningChange<'a> {
    Replace(&'a ControllerProvisioning),
    Retire { at_unix_millis: u64 },
}

impl Store {
    pub(in crate::serve::configuration) fn list_controllers(&self) -> Result<ControllerFleet> {
        match self {
            Self::Local(directory) => {
                // INVARIANT: The generation is read before the files. A writer
                // bumps it after the file, so a newer generation always comes
                // with the file it counts; an older one is re-listed next poll.
                // WHY: A crash between the two writes is harmless because a
                // server lists every controller when it starts.
                // ROBOT-SAFETY: A missing store is an outage, never an empty
                // fleet, or every controller would retire.
                anyhow::ensure!(
                    directory.try_exists()?,
                    "The configuration store at {} is unavailable",
                    directory.display()
                );
                let generation = read_generation(directory)?;
                let root = directory.join(CONTROLLER_DIRECTORY);
                let mut controllers = Vec::new();
                match std::fs::read_dir(&root) {
                    Ok(entries) => {
                        for entry in entries {
                            let path = entry?.path();
                            if path
                                .extension()
                                .is_some_and(|extension| extension == "json")
                            {
                                controllers.push(crate::tools::read_json::<
                                    ControllerProvisioningRevision,
                                >(&path)?);
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                controllers.sort_by(|left, right| left.controller.cmp(&right.controller));
                Ok(ControllerFleet {
                    generation,
                    controllers,
                })
            }
            Self::Postgres(database) => {
                database.camera_query("SELECT rua_configuration.list_controllers($1)", Vec::new())
            }
        }
    }

    pub(in crate::serve::configuration) fn read_controller(
        &self,
        controller: &Identifier,
    ) -> Result<Option<ControllerProvisioningRevision>> {
        match self {
            Self::Local(directory) => {
                match std::fs::metadata(controller_file(directory, controller)) {
                    Ok(_) => {
                        crate::tools::read_json(&controller_file(directory, controller)).map(Some)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error.into()),
                }
            }
            Self::Postgres(database) => database.optional_query(
                "SELECT rua_configuration.read_controller($1, $2)",
                vec![CameraArgument::Text(controller.to_string())],
            ),
        }
    }

    pub(in crate::serve::configuration) fn commit_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        provisioning: &ControllerProvisioning,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        match self {
            Self::Local(_) => self.write_controller(
                controller,
                expected,
                ProvisioningChange::Replace(provisioning),
            ),
            Self::Postgres(database) => {
                let proof = operator_proof.ok_or(ConfigurationDenial::Forbidden)?;
                database.camera_query(
                    "SELECT rua_configuration.commit_controller($1, $2, $3, $4, p_proof => $5)",
                    vec![
                        CameraArgument::Text(controller.to_string()),
                        CameraArgument::Integer(i64::try_from(expected)?),
                        CameraArgument::Json(serde_json::to_value(provisioning)?),
                        CameraArgument::Text(proof.to_owned()),
                    ],
                )
            }
        }
    }

    pub(in crate::serve::configuration) fn retire_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        match self {
            Self::Local(_) => self.write_controller(
                controller,
                expected,
                ProvisioningChange::Retire {
                    at_unix_millis: now_millis(),
                },
            ),
            Self::Postgres(database) => {
                let proof = operator_proof.ok_or(ConfigurationDenial::Forbidden)?;
                database.camera_query(
                    "SELECT rua_configuration.retire_controller($1, $2, $3, p_proof => $4)",
                    vec![
                        CameraArgument::Text(controller.to_string()),
                        CameraArgument::Integer(i64::try_from(expected)?),
                        CameraArgument::Text(proof.to_owned()),
                    ],
                )
            }
        }
    }

    fn write_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        change: ProvisioningChange<'_>,
    ) -> Result<ControllerProvisioningRevision> {
        let Self::Local(directory) = self else {
            anyhow::bail!("Only a local store writes controller files");
        };
        let folder = directory.join(CONTROLLER_DIRECTORY);
        std::fs::create_dir_all(&folder)?;
        // INVARIANT: One lock covers every controller, so the generation counts
        // each change exactly once.
        let _lock = lock_group(directory, CONTROLLER_DIRECTORY)?;
        let current = self.read_controller(controller)?;
        let Some(next) = next_revision(controller, current.as_ref(), expected, change)
            .map_err(anyhow::Error::new)?
        else {
            return current.context("Unchanged controller has a stored revision");
        };
        write_durably(
            &folder,
            &controller_file(directory, controller),
            &serde_json::to_vec_pretty(&next)?,
        )?;
        let generation = read_generation(directory)?
            .checked_add(1)
            .context("Generation overflow")?;
        write_durably(
            &folder,
            &folder.join(GENERATION_FILE),
            generation.to_string().as_bytes(),
        )?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provisioning() -> ControllerProvisioning {
        serde_json::from_value(serde_json::json!({
            "deployment": {"mode": "stand_in"},
            "arms": {"left": {"source": "profile", "profile": "so101", "profile_arm": "arm"}}
        }))
        .expect("valid provisioning")
    }

    #[test]
    fn controllers_are_versioned_retired_for_good_and_change_the_generation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let pair = Identifier::try_from("pair".to_owned()).map_err(anyhow::Error::msg)?;
        assert_eq!(store.list_controllers()?.generation, 0);

        let first = store.commit_controller(&pair, 0, &provisioning(), None)?;
        assert_eq!(first.revision, 1);
        assert_eq!(store.list_controllers()?.generation, 1);
        assert_eq!(
            store.commit_controller(&pair, 1, &provisioning(), None)?,
            first,
            "An unchanged commit is not a new revision"
        );
        assert_eq!(store.list_controllers()?.generation, 1);
        assert!(
            store
                .commit_controller(&pair, 0, &provisioning(), None)
                .is_err(),
            "A stale write is refused"
        );

        let retired = store.retire_controller(&pair, 1, None)?;
        assert!(retired.retired_unix_millis.is_some());
        assert_eq!(store.list_controllers()?.generation, 2);
        assert!(
            store
                .commit_controller(&pair, 2, &provisioning(), None)
                .is_err(),
            "A retired controller never runs again"
        );
        assert_eq!(store.read_controller(&pair)?, Some(retired));
        Ok(())
    }
}
