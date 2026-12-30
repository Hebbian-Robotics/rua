use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{
    ControllerFleet, ControllerFleetStatus, ControllerProvisioning, ControllerRunState,
    ProvisionedControllerStatus,
};

use super::ControllerSource;
use super::groups::{ControllerLifecycleManager, RetirementOutcome};

pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(1);

// WHY: Operators read what the server did with each record, including why a
// controller listener failed to start, beside the record itself.
#[derive(Default)]
pub(super) struct FleetStatus(std::sync::Mutex<BTreeMap<String, ControllerRunState>>);

impl FleetStatus {
    fn set(&self, controller: &str, state: ControllerRunState) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(controller.to_owned(), state);
    }

    pub(super) fn report(&self, fleet: ControllerFleet) -> ControllerFleetStatus {
        let states = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ControllerFleetStatus {
            generation: fleet.generation,
            controllers: fleet
                .controllers
                .into_iter()
                .map(|record| {
                    let run = if record.retired_unix_millis.is_some()
                        && !matches!(
                            states.get(record.controller.as_str()),
                            Some(
                                ControllerRunState::Draining
                                    | ControllerRunState::Running
                                    | ControllerRunState::Starting
                            )
                        ) {
                        ControllerRunState::Retired
                    } else {
                        states
                            .get(record.controller.as_str())
                            .cloned()
                            .unwrap_or(ControllerRunState::Starting)
                    };
                    ProvisionedControllerStatus { record, run }
                })
                .collect(),
        }
    }
}

// INVARIANT: Brings the running controllers to the store's records. A change
// to one controller never stops, restarts or renames another.
pub(super) struct Reconciler {
    source: Arc<dyn ControllerSource>,
    controllers: Arc<ControllerLifecycleManager>,
    status: Arc<FleetStatus>,
    generation: Option<u64>,
    running: BTreeMap<String, ControllerProvisioning>,
    draining: BTreeMap<String, ControllerDrainPlan>,
}

enum ControllerDrainPlan {
    Retire,
    ReplaceWith(Box<ControllerProvisioning>),
}

impl ControllerDrainPlan {
    fn for_desired(desired: Option<&ControllerProvisioning>) -> Self {
        desired.cloned().map_or(Self::Retire, |provisioning| {
            Self::ReplaceWith(Box::new(provisioning))
        })
    }
}

impl Reconciler {
    pub(super) fn new(
        source: Arc<dyn ControllerSource>,
        controllers: Arc<ControllerLifecycleManager>,
        status: Arc<FleetStatus>,
    ) -> Self {
        Self {
            source,
            controllers,
            status,
            generation: None,
            running: BTreeMap::new(),
            draining: BTreeMap::new(),
        }
    }

    pub(super) fn step(&mut self) {
        let fleet = match self.source.fleet() {
            Ok(fleet) => fleet,
            Err(error) => {
                tracing::warn!(%error, "Could not read the controller fleet");
                return;
            }
        };
        // WHY: A deferred retirement is retried every poll, not only when a
        // record changes, so it completes as soon as the controller is idle.
        if self.generation == Some(fleet.generation) && self.draining.is_empty() {
            return;
        }
        self.generation = Some(fleet.generation);
        let desired: BTreeMap<String, ControllerProvisioning> = fleet
            .controllers
            .into_iter()
            .filter(|record| record.retired_unix_millis.is_none())
            .map(|record| (record.controller.to_string(), record.provisioning))
            .collect();
        for (controller, provisioning) in &self.running {
            // INVARIANT: Only a different provisioning replaces a controller; a
            // new revision with the same content leaves it running.
            if desired.get(controller) != Some(provisioning) {
                self.draining
                    .insert(controller.clone(), ControllerDrainPlan::Retire);
            }
        }
        for (controller, target) in &mut self.draining {
            *target = ControllerDrainPlan::for_desired(desired.get(controller));
        }
        self.drain();
        for (controller, provisioning) in desired {
            if self.running.contains_key(&controller) || self.draining.contains_key(&controller) {
                continue;
            }
            self.start(&controller, provisioning);
        }
    }

    fn drain(&mut self) {
        let draining = std::mem::take(&mut self.draining);
        for (controller, target) in draining {
            if self.running.contains_key(&controller) {
                if self.controllers.retire(&controller) == RetirementOutcome::DeferredUntilIdle {
                    self.status.set(&controller, ControllerRunState::Draining);
                    self.draining.insert(controller, target);
                    continue;
                }
                self.running.remove(&controller);
                self.source.release(&controller);
                tracing::info!(controller, "Retired controller");
            }
            match target {
                ControllerDrainPlan::ReplaceWith(provisioning) => {
                    self.start(&controller, *provisioning);
                }
                ControllerDrainPlan::Retire => {
                    self.status.set(&controller, ControllerRunState::Retired);
                }
            }
        }
    }

    fn start(&mut self, controller: &str, provisioning: ControllerProvisioning) {
        let started = self
            .source
            .admit(controller, &provisioning)
            .and_then(|admission| {
                self.controllers
                    .start(admission.deployment, admission.revision)
            });
        match started {
            Ok(()) => {
                tracing::info!(controller, "Started controller listener");
                self.status.set(controller, ControllerRunState::Running);
                self.running.insert(controller.to_owned(), provisioning);
            }
            Err(error) => {
                // INVARIANT: One controller's failure never stops the others.
                tracing::error!(
                    controller,
                    error = format!("{error:#}"),
                    "Could not start controller listener"
                );
                self.generation = None;
                self.source.release(controller);
                self.status.set(
                    controller,
                    ControllerRunState::Failed {
                        error: format!("{error:#}"),
                    },
                );
            }
        }
    }
}
