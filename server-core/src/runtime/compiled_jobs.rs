use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Context;
use hebbian_contracts::{
    COMPILATION_SCHEMA_VERSION, CompilationDiagnostic, CompilationTarget, CompiledJob, Job,
    MotionStrategy, PlantAccess,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use hebbian_rua_controller::control_link::LinkHandle;

const MAXIMUM_RETAINED_EXECUTION_COMPILATIONS: usize = 128;
const MAXIMUM_RETAINED_INSPECTION_COMPILATIONS: usize = 128;

pub struct RetainedJobArtifact {
    pub compilation: CompiledJob,
    files: OnceLock<ArtifactFiles>,
}

struct ArtifactFiles {
    directory: PathBuf,
    _workspace: Arc<super::artifact_workspace::ArtifactWorkspace>,
}

#[derive(Clone, Copy)]
pub(crate) enum CompilationRetention {
    InMemory,
    WithInspectionFiles,
}

#[derive(Default)]
pub(crate) struct CompiledJobStore {
    state: Mutex<JobStoreState>,
    inspection_workspace: Mutex<Option<Arc<super::artifact_workspace::ArtifactWorkspace>>>,
}

#[derive(Default)]
struct JobStoreState {
    execution_compilations: VecDeque<Arc<RetainedJobArtifact>>,
    inspection_compilations: VecDeque<Arc<RetainedJobArtifact>>,
}

pub enum JobCompilation {
    Ready(Arc<RetainedJobArtifact>),
    Rejected(Vec<CompilationDiagnostic>),
}

pub(crate) enum ArtifactLookup {
    Found(Arc<RetainedJobArtifact>),
    Missing,
    Incompatible,
}

// WHY: A read-only model can still have a planner for geometry and previews.
pub(super) fn motion_strategy(link: &LinkHandle) -> MotionStrategy {
    match link.plant_access() {
        PlantAccess::Commandable if link.has_policy() => MotionStrategy::LearnedPolicy,
        PlantAccess::Commandable if link.pose_planner().is_some() => MotionStrategy::PlannedIk,
        PlantAccess::Commandable if link.planner().is_some() => MotionStrategy::PlannedJoints,
        PlantAccess::Commandable if link.gripper().is_some() => MotionStrategy::GripperOnly,
        PlantAccess::Commandable | PlantAccess::ObservationOnly => MotionStrategy::ObservationOnly,
    }
}

pub(crate) fn server_targets(
    links: &BTreeMap<String, LinkHandle>,
) -> anyhow::Result<BTreeMap<String, CompilationTarget>> {
    links
        .iter()
        .map(|(control_group, link)| {
            let configuration = serde_json::to_vec(link.config())?;
            Ok((
                control_group.clone(),
                CompilationTarget {
                    command_space: link.config().command_space,
                    controller_group: link.controller_group().map(str::to_owned),
                    configuration_identity: hex::encode(Sha256::digest(configuration)),
                    joint_count: link.config().joint_count,
                    jaw_closing_axis: link.config().jaw_closing_axis,
                    control_mode: motion_strategy(link),
                    joint_limits: link.config().joint_limits(),
                    max_joint_speed: link.config().max_joint_speed,
                    trajectory_limits: link.config().motion.trajectory_limits(),
                    supports_grouped_clearance: link.config().has_group_clearance(),
                    has_gripper: link.gripper().is_some(),
                },
            ))
        })
        .collect()
}

impl CompiledJobStore {
    pub fn compile(
        &self,
        instance_id: &str,
        targets: &BTreeMap<String, CompilationTarget>,
        source: Job,
        retention: CompilationRetention,
    ) -> anyhow::Result<JobCompilation> {
        // WHY: The compiler reports unknown groups alongside other diagnostics.
        let referenced_targets: BTreeMap<_, _> = source
            .steps
            .iter()
            .flat_map(|step| step.control_groups.keys())
            .filter_map(|name| targets.get_key_value(name))
            .collect();
        let compiler_version = hebbian_rua_compiler::VERSION;
        let identity = serde_json::to_vec(&(
            COMPILATION_SCHEMA_VERSION,
            compiler_version,
            &referenced_targets,
            &source,
        ))?;
        let id = hex::encode(Sha256::digest(identity));
        // WHY: JSON encodes non-finite speeds as null, just like an omitted limit.
        if let ArtifactLookup::Found(artifact) = self.lookup(&id, targets)
            && artifact.compilation.source == source
        {
            if matches!(retention, CompilationRetention::InMemory) || artifact.directory().is_some()
            {
                return Ok(JobCompilation::Ready(artifact));
            }
            return self.retain(instance_id, artifact, retention);
        }

        let started = std::time::Instant::now();
        let compiled = match hebbian_rua_compiler::compile(&source, targets) {
            Ok(compiled) => compiled,
            Err(diagnostics) => return Ok(JobCompilation::Rejected(diagnostics)),
        };
        let artifact = Arc::new(RetainedJobArtifact {
            compilation: CompiledJob {
                schema_version: COMPILATION_SCHEMA_VERSION,
                compiler_version: compiler_version.into(),
                structural_compilation_seconds: started.elapsed().as_secs_f64(),
                compilation_id: id,
                server_instance_id: instance_id.to_owned(),
                targets: referenced_targets
                    .into_iter()
                    .map(|(name, target)| (name.clone(), target.clone()))
                    .collect(),
                source,
                compiled,
                diagnostics: Vec::new(),
            },
            files: OnceLock::new(),
        });
        self.retain(instance_id, artifact, retention)
    }

    fn retain(
        &self,
        instance_id: &str,
        candidate: Arc<RetainedJobArtifact>,
        retention: CompilationRetention,
    ) -> anyhow::Result<JobCompilation> {
        // WHY: Another request may have retained or promoted this job while we compiled.
        let id = candidate.compilation.compilation_id.as_str();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(artifact) = state
            .inspection_compilations
            .iter()
            .find(|artifact| artifact.compilation.compilation_id == id)
        {
            return Ok(JobCompilation::Ready(Arc::clone(artifact)));
        }
        let existing = state
            .execution_compilations
            .iter()
            .position(|artifact| artifact.compilation.compilation_id == id);
        let artifact = existing.map_or(candidate, |index| {
            Arc::clone(&state.execution_compilations[index])
        });
        let expired = match retention {
            CompilationRetention::InMemory => {
                if existing.is_some() {
                    return Ok(JobCompilation::Ready(artifact));
                }
                let artifacts = &mut state.execution_compilations;
                let expired = eviction_index(artifacts, MAXIMUM_RETAINED_EXECUTION_COMPILATIONS)?
                    .and_then(|index| artifacts.remove(index));
                artifacts.push_back(Arc::clone(&artifact));
                expired
            }
            CompilationRetention::WithInspectionFiles => {
                let eviction = eviction_index(
                    &state.inspection_compilations,
                    MAXIMUM_RETAINED_INSPECTION_COMPILATIONS,
                )?;
                self.save_compilation(instance_id, &artifact)?;
                if let Some(index) = existing {
                    state.execution_compilations.remove(index);
                }
                let expired =
                    eviction.and_then(|index| state.inspection_compilations.remove(index));
                state
                    .inspection_compilations
                    .push_back(Arc::clone(&artifact));
                expired
            }
        };
        if let Some(directory) = expired.as_ref().and_then(|artifact| artifact.directory())
            && let Err(error) = std::fs::remove_dir_all(directory)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %directory.display(), %error, "Cannot remove expired compilation artifact");
        }
        Ok(JobCompilation::Ready(artifact))
    }

    fn save_compilation(
        &self,
        instance_id: &str,
        artifact: &RetainedJobArtifact,
    ) -> anyhow::Result<()> {
        let mut workspace = self
            .inspection_workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if workspace.is_none() {
            *workspace = Some(Arc::new(
                super::artifact_workspace::ArtifactWorkspace::open(instance_id)?,
            ));
        }
        let workspace = workspace
            .as_ref()
            .context("Missing compilation workspace")?;
        let directory = workspace
            .directory()
            .join(&artifact.compilation.compilation_id);
        let contents = serde_json::to_vec(&artifact.compilation)?;
        std::fs::create_dir(&directory)
            .context("Cannot create compilation artifact directory in the locked workspace")?;
        if let Err(error) = std::fs::write(directory.join("compilation.json"), contents) {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(error).context("Cannot save compilation artifact");
        }
        assert!(
            artifact
                .files
                .set(ArtifactFiles {
                    directory,
                    _workspace: Arc::clone(workspace)
                })
                .is_ok()
        );
        Ok(())
    }

    pub fn lookup(
        &self,
        id: &str,
        targets: &BTreeMap<String, CompilationTarget>,
    ) -> ArtifactLookup {
        let artifact = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .inspection_compilations
                .iter()
                .chain(&state.execution_compilations)
                .find(|artifact| artifact.compilation.compilation_id == id)
                .cloned()
        };
        let Some(artifact) = artifact else {
            return ArtifactLookup::Missing;
        };
        if !artifact
            .compilation
            .targets
            .iter()
            .all(|(control_group, target)| targets.get(control_group) == Some(target))
        {
            return ArtifactLookup::Incompatible;
        }
        ArtifactLookup::Found(artifact)
    }
}

fn eviction_index(
    artifacts: &VecDeque<Arc<RetainedJobArtifact>>,
    capacity: usize,
) -> anyhow::Result<Option<usize>> {
    if artifacts.len() < capacity {
        return Ok(None);
    }
    artifacts
        .iter()
        .position(|artifact| Arc::strong_count(artifact) == 1)
        .map(Some)
        .context("All retained compilation artifacts are in use")
}

impl RetainedJobArtifact {
    pub(super) fn directory(&self) -> Option<&std::path::Path> {
        self.files.get().map(|files| files.directory.as_path())
    }

    pub(super) fn persist_execution_updates(
        self: &Arc<Self>,
        mut updates: tokio::sync::watch::Receiver<hebbian_contracts::JobRun>,
    ) {
        if self.files.get().is_none() {
            return;
        }
        let artifact = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let execution = updates.borrow_and_update().clone();
                let finished = !execution.phase.is_active();
                let artifact = Arc::clone(&artifact);
                match tokio::task::spawn_blocking(move || artifact.save_execution(&execution)).await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(error = %format_args!("{error:#}"), "Cannot persist execution outcome");
                    }
                    Err(error) => tracing::error!(%error, "Execution artifact worker failed"),
                }
                if finished || updates.changed().await.is_err() {
                    break;
                }
            }
        });
    }

    pub(super) fn record_prepared_step(
        self: &Arc<Self>,
        job_run_id: &str,
        source_step: usize,
        actions: &[hebbian_rua_controller::action_step::PreparedControlGroupAction],
    ) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct PreparedStepSnapshot<'a> {
            schema_version: u32,
            compilation_id: &'a str,
            job_run_id: &'a str,
            source_step: usize,
            prepared_actions:
                &'a [hebbian_rua_controller::action_step::PreparedControlGroupAction],
        }
        let contents = serde_json::to_vec(&PreparedStepSnapshot {
            schema_version: COMPILATION_SCHEMA_VERSION,
            compilation_id: &self.compilation.compilation_id,
            job_run_id,
            source_step,
            prepared_actions: actions,
        })?;
        self.persist_step_file(
            job_run_id,
            &format!("step-{source_step}.prepared.json"),
            contents,
        );
        Ok(())
    }

    pub(super) fn record_step_timing(
        self: &Arc<Self>,
        job_run_id: &str,
        source_step: usize,
        preparation_seconds: f64,
        admission_seconds: f64,
    ) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct StepTiming<'a> {
            schema_version: u32,
            compilation_id: &'a str,
            job_run_id: &'a str,
            source_step: usize,
            preparation_seconds: f64,
            admission_seconds: f64,
        }
        let contents = serde_json::to_vec(&StepTiming {
            schema_version: COMPILATION_SCHEMA_VERSION,
            compilation_id: &self.compilation.compilation_id,
            job_run_id,
            source_step,
            preparation_seconds,
            admission_seconds,
        })?;
        self.persist_step_file(
            job_run_id,
            &format!("step-{source_step}.timing.json"),
            contents,
        );
        Ok(())
    }

    fn persist_step_file(self: &Arc<Self>, job_run_id: &str, filename: &str, contents: Vec<u8>) {
        let Some(directory) = self.directory() else {
            return;
        };
        let directory = directory.join("executions").join(job_run_id);
        let destination = directory.join(filename);
        let artifact = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let temporary = destination.with_extension("json.pending");
            let saved = std::fs::create_dir_all(&directory)
                .and_then(|()| std::fs::write(&temporary, contents))
                .and_then(|()| std::fs::rename(&temporary, &destination));
            if let Err(error) = saved {
                tracing::warn!(
                    compilation_id = %artifact.compilation.compilation_id,
                    %error,
                    "Cannot persist compilation step inspection"
                );
            }
        });
    }

    pub(super) fn save_execution(
        &self,
        execution: &hebbian_contracts::JobRun,
    ) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct ExecutionManifest<'a> {
            schema_version: u32,
            compilation_id: &'a str,
            execution: &'a hebbian_contracts::JobRun,
        }
        let Some(directory) = self.directory() else {
            return Ok(());
        };
        let contents = serde_json::to_vec(&ExecutionManifest {
            schema_version: COMPILATION_SCHEMA_VERSION,
            compilation_id: &self.compilation.compilation_id,
            execution,
        })?;
        let directory = directory.join("executions").join(&execution.id);
        std::fs::create_dir_all(&directory)
            .context("Cannot create execution artifact directory")?;
        let destination = directory.join("record.json");
        let temporary = destination.with_extension("json.pending");
        std::fs::write(&temporary, contents).context("Cannot save execution record")?;
        std::fs::rename(&temporary, &destination).context("Cannot finalize execution record")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{ControlGroupCommand, JobRun, JobRunPhase, JobStep};

    fn inputs() -> (Job, BTreeMap<String, CompilationTarget>) {
        (
            Job {
                steps: vec![JobStep::single(
                    "left",
                    ControlGroupCommand::Gripper {
                        gripper_opening: 0.8,
                        max_joint_speed: None,
                    },
                )],
            },
            BTreeMap::from([(
                "left".into(),
                CompilationTarget {
                    command_space: None,
                    controller_group: None,
                    configuration_identity: "configuration-a".into(),
                    joint_count: 1,
                    jaw_closing_axis: Some(hebbian_contracts::JawClosingAxis::X),
                    control_mode: MotionStrategy::GripperOnly,
                    joint_limits: vec![[-1.0, 1.0]],
                    max_joint_speed: 1.0,
                    trajectory_limits: hebbian_contracts::TrajectoryLimits {
                        acceleration_limit: 1.0,
                        jerk_limit: 1.0,
                    },
                    supports_grouped_clearance: false,
                    has_gripper: true,
                },
            )]),
        )
    }

    #[test]
    fn a_gripper_without_a_pose_planner_only_accepts_writable_jobs() {
        use hebbian_rua_controller::config::{
            ControllerConfig, ControllerConfigInput, GripperLimits,
        };
        use hebbian_rua_controller::control_link::Link;
        use hebbian_rua_controller::motion_authority::MotionAuthority;

        let mut input: ControllerConfigInput =
            serde_json::from_str(crate::TEST_CONTROLLER_CONFIG).unwrap();
        input.driven_joints.push("gripper".into());
        input.gripper = Some(GripperLimits {
            closed_radians: 0.0,
            open_radians: 1.0,
            position_tolerance_radians: 0.02,
            contact_dwell_seconds: 0.1,
        });
        let config = ControllerConfig::try_from(input).unwrap();
        let (job, _) = inputs();
        for access in [PlantAccess::Commandable, PlantAccess::ObservationOnly] {
            let (link, _endpoint) = Link::for_server_group(
                &config,
                Arc::new(MotionAuthority::new()),
                "main".into(),
                access,
            )
            .unwrap();
            let targets =
                server_targets(&BTreeMap::from([("left".into(), link.handle())])).unwrap();
            let mode = targets["left"].control_mode;
            assert!(!mode.supports_joint_moves());
            assert!(!mode.supports_pose_moves());
            assert_eq!(targets["left"].gripper_access(), Some(access));
            assert_eq!(
                hebbian_rua_compiler::compile(&job, &targets).is_ok(),
                access == PlantAccess::Commandable
            );
        }
    }

    #[test]
    fn a_cached_default_speed_cannot_mask_a_non_finite_speed() {
        let store = CompiledJobStore::default();
        let (mut source, targets) = inputs();
        let compile = |job| {
            store
                .compile("server", &targets, job, CompilationRetention::InMemory)
                .unwrap()
        };
        assert!(matches!(compile(source.clone()), JobCompilation::Ready(_)));
        source.steps[0] = JobStep::single(
            "left",
            ControlGroupCommand::Gripper {
                gripper_opening: 0.8,
                max_joint_speed: Some(f64::NAN),
            },
        );
        assert!(matches!(compile(source), JobCompilation::Rejected(_)));
    }

    #[test]
    fn identical_content_reuses_the_artifact_and_ignores_unreferenced_targets() {
        let instance = uuid::Uuid::new_v4().to_string();
        let store = CompiledJobStore::default();
        let (source, mut targets) = inputs();
        let compile =
            |store: &CompiledJobStore, targets: &BTreeMap<String, CompilationTarget>, retention| {
                let JobCompilation::Ready(artifact) = store
                    .compile(&instance, targets, source.clone(), retention)
                    .unwrap()
                else {
                    panic!("valid source must compile");
                };
                artifact
            };
        let original = compile(&store, &targets, CompilationRetention::InMemory);
        targets.insert("other".into(), targets["left"].clone());
        let promoted = compile(&store, &targets, CompilationRetention::WithInspectionFiles);
        assert!(Arc::ptr_eq(&original, &promoted));
        assert_eq!(promoted.compilation.targets.len(), 1);
        let manifest = promoted.directory().unwrap().join("compilation.json");
        let original_bytes = std::fs::read(&manifest).unwrap();
        let modified = std::fs::metadata(&manifest).unwrap().modified().unwrap();
        let repeated = compile(&store, &targets, CompilationRetention::WithInspectionFiles);
        assert!(Arc::ptr_eq(&original, &repeated));
        assert_eq!(std::fs::read(&manifest).unwrap(), original_bytes);
        assert_eq!(
            std::fs::metadata(&manifest).unwrap().modified().unwrap(),
            modified
        );
        let independent = compile(
            &CompiledJobStore::default(),
            &targets,
            CompilationRetention::InMemory,
        );
        assert_eq!(
            independent.compilation.compilation_id,
            original.compilation.compilation_id
        );
        targets.get_mut("left").unwrap().configuration_identity = "changed".into();
        let changed = compile(&store, &targets, CompilationRetention::InMemory);
        assert_ne!(
            changed.compilation.compilation_id,
            original.compilation.compilation_id
        );
        targets.remove("left");
        let JobCompilation::Rejected(diagnostics) = store
            .compile(&instance, &targets, source, CompilationRetention::InMemory)
            .unwrap()
        else {
            panic!("a cached job must still reject a missing target");
        };
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.control_group.as_deref() == Some("left"))
        );
    }

    #[tokio::test]
    async fn saved_compilation_and_execution_keep_distinct_identities_and_source() {
        let instance = uuid::Uuid::new_v4().to_string();
        let store = CompiledJobStore::default();
        let (source, targets) = inputs();
        let JobCompilation::Ready(artifact) = store
            .compile(
                &instance,
                &targets,
                source,
                CompilationRetention::WithInspectionFiles,
            )
            .unwrap()
        else {
            panic!("valid source must compile");
        };
        let directory = artifact.directory().unwrap();
        let original_compilation = std::fs::read(directory.join("compilation.json")).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&original_compilation).unwrap();
        assert_eq!(manifest["schema_version"], COMPILATION_SCHEMA_VERSION);
        assert_eq!(
            manifest["compilation_id"],
            artifact.compilation.compilation_id
        );
        assert_eq!(
            manifest["source"]["steps"][0]["control_groups"]["left"]["gripper_opening"],
            0.8
        );
        assert_eq!(
            manifest["targets"]["left"]["configuration_identity"],
            "configuration-a"
        );
        let execution = JobRun {
            continuation: None,
            compilation_id: Some(artifact.compilation.compilation_id.clone()),
            id: "execution-a".into(),
            control_groups: vec!["left".into()],
            requested_steps: artifact.compilation.source.steps.clone(),
            phase: JobRunPhase::Stopped {
                failure: hebbian_contracts::ExecutionFailure::Cancellation {
                    step: 0,
                    detail: "Canceled before admission".into(),
                },
            },
            steps: vec![],
        };
        artifact.save_execution(&execution).unwrap();
        artifact
            .record_prepared_step(
                &execution.id,
                0,
                &[
                    hebbian_rua_controller::action_step::PreparedControlGroupAction::gripper(
                        "left".into(),
                        hebbian_rua_controller::action_step::PreparedGripper {
                            angle: hebbian_contracts::JawAngle::try_from(0.6).unwrap(),
                            joint_speed: None,
                        },
                    ),
                ],
            )
            .unwrap();
        let prepared_path = directory.join("executions/execution-a/step-0.prepared.json");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !prepared_path.is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let prepared: serde_json::Value =
            serde_json::from_slice(&std::fs::read(prepared_path).unwrap()).unwrap();
        assert_eq!(
            prepared["compilation_id"],
            artifact.compilation.compilation_id
        );
        assert_eq!(prepared["job_run_id"], "execution-a");
        assert_eq!(prepared["source_step"], 0);
        assert_eq!(prepared["prepared_actions"][0]["control_group"], "left");
        assert_eq!(prepared["prepared_actions"][0]["gripper"]["angle"], 0.6);

        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(directory.join("executions/execution-a/record.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["compilation_id"], artifact.compilation.compilation_id);
        assert_eq!(saved["execution"]["id"], "execution-a");
        assert_eq!(saved["execution"]["steps"], serde_json::json!([]));
        assert_eq!(
            std::fs::read(directory.join("compilation.json")).unwrap(),
            original_compilation
        );
        std::fs::remove_dir_all(std::env::temp_dir().join(format!("rua-compiler-{instance}")))
            .unwrap();
    }

    #[test]
    fn inspection_retention_survives_in_memory_compilation_and_external_cleanup() {
        let instance = uuid::Uuid::new_v4().to_string();
        let store = CompiledJobStore::default();
        let (source, targets) = inputs();
        let compile_with_files = |opening| {
            let mut source = source.clone();
            source.steps[0].control_groups.insert(
                "left".into(),
                ControlGroupCommand::Gripper {
                    gripper_opening: opening,
                    max_joint_speed: None,
                },
            );
            store.compile(
                &instance,
                &targets,
                source,
                CompilationRetention::WithInspectionFiles,
            )
        };
        let JobCompilation::Ready(active) = compile_with_files(0.1).unwrap() else {
            panic!("valid source must compile");
        };
        let JobCompilation::Ready(expiring) = compile_with_files(0.2).unwrap() else {
            panic!("valid source must compile");
        };
        let expired = expiring.directory().unwrap().to_owned();
        let expired_id = expiring.compilation.compilation_id.clone();
        drop(expiring);
        std::fs::remove_dir_all(&expired).unwrap();
        let JobCompilation::Ready(oldest_retained) = compile_with_files(0.3).unwrap() else {
            panic!("valid source must compile");
        };
        let oldest_retained_id = oldest_retained.compilation.compilation_id.clone();
        drop(oldest_retained);
        for index in 0..126 {
            compile_with_files(0.4 + f64::from(index) * 0.001).unwrap();
        }
        assert!(
            active
                .directory()
                .unwrap()
                .join("compilation.json")
                .is_file()
        );
        assert!(!expired.exists());
        assert!(matches!(
            store.lookup(&active.compilation.compilation_id, &targets),
            ArtifactLookup::Found(_)
        ));
        assert!(matches!(
            store.lookup(&expired_id, &targets),
            ArtifactLookup::Missing
        ));

        let workspace = active.directory().unwrap().parent().unwrap();
        let displaced_workspace = workspace.with_extension("moved");
        std::fs::rename(workspace, &displaced_workspace).unwrap();
        assert!(compile_with_files(0.7).is_err());
        assert!(matches!(
            store.lookup(&oldest_retained_id, &targets),
            ArtifactLookup::Found(_)
        ));
        let implicit = store.compile(&instance, &targets, source, CompilationRetention::InMemory);
        if workspace.exists() {
            std::fs::remove_dir_all(workspace).unwrap();
        }
        std::fs::rename(displaced_workspace, workspace).unwrap();
        let JobCompilation::Ready(implicit) = implicit.unwrap() else {
            panic!("valid source must compile even when inspection files are unavailable");
        };
        assert!(matches!(
            store.lookup(&implicit.compilation.compilation_id, &targets),
            ArtifactLookup::Found(_)
        ));
        assert!(matches!(
            store.lookup(&oldest_retained_id, &targets),
            ArtifactLookup::Found(_)
        ));

        let mut incompatible = targets.clone();
        incompatible.get_mut("left").unwrap().configuration_identity = "changed".into();
        assert!(matches!(
            store.lookup(&active.compilation.compilation_id, &incompatible),
            ArtifactLookup::Incompatible
        ));
        let mut changed_topology = targets.clone();
        changed_topology.get_mut("left").unwrap().controller_group = Some("new-controller".into());
        assert!(matches!(
            store.lookup(&active.compilation.compilation_id, &changed_topology),
            ArtifactLookup::Incompatible
        ));
        std::fs::remove_file(active.directory().unwrap().join("compilation.json")).unwrap();
        assert!(matches!(
            store.lookup(&active.compilation.compilation_id, &targets),
            ArtifactLookup::Found(_)
        ));
        std::fs::remove_dir_all(std::env::temp_dir().join(format!("rua-compiler-{instance}")))
            .unwrap();
    }
}
