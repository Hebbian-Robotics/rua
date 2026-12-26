use std::sync::Arc;

use hebbian_rua::{
    RetainedJobSubmissionOptions, RobotSelector, RuaApi, RuaClient, RunUpdate,
    contracts::ServerMessage,
};
use pyo3::{
    exceptions::{PyConnectionError, PyRuntimeError},
    prelude::*,
};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use pythonize::{depythonize, pythonize};
use serde::Serialize;
use tokio::sync::{Mutex, broadcast, watch};

use crate::error::server_error;

#[pyclass(module = "hebbian_rua.bindings._native")]
pub struct NativeRuaClient {
    api: RuaApi,
    server: Option<RuaClient>,
    closed: watch::Sender<bool>,
    initial_telemetry: Option<broadcast::Receiver<RunUpdate>>,
}

impl NativeRuaClient {
    pub(crate) fn current(&self) -> PyResult<RuaClient> {
        self.server
            .clone()
            .ok_or_else(|| PyConnectionError::new_err("Server connection closed"))
    }

    fn operation<'py, T, F, Fut>(
        &self,
        py: Python<'py>,
        operation: F,
    ) -> PyResult<Bound<'py, PyAny>>
    where
        T: Serialize + Send,
        F: FnOnce(RuaClient) -> Fut + Send + 'static,
        Fut: Future<Output = hebbian_rua::Result<T>> + Send + 'static,
    {
        let server = self.current()?;
        Self::guarded(py, self.closed.subscribe(), operation(server))
    }

    fn api_operation<'py, T, F, Fut>(
        &self,
        py: Python<'py>,
        operation: F,
    ) -> PyResult<Bound<'py, PyAny>>
    where
        T: Serialize + Send,
        F: FnOnce(RuaApi) -> Fut + Send + 'static,
        Fut: Future<Output = hebbian_rua::Result<T>> + Send + 'static,
    {
        // INVARIANT: A closed client starts no request, for the API as for its robot.
        self.current()?;
        Self::guarded(py, self.closed.subscribe(), operation(self.api.clone()))
    }

    fn guarded<T, Fut>(
        py: Python<'_>,
        mut closed: watch::Receiver<bool>,
        request: Fut,
    ) -> PyResult<Bound<'_, PyAny>>
    where
        T: Serialize + Send,
        Fut: Future<Output = hebbian_rua::Result<T>> + Send + 'static,
    {
        future_into_py(py, async move {
            tokio::select! {
                result = request => {
                    let value = result.map_err(server_error)?;
                    Python::attach(|py| Ok(pythonize(py, &value)?.unbind()))
                }
                _ = closed.changed() => Err(PyConnectionError::new_err("Server connection closed")),
            }
        })
    }
}

#[pyclass(module = "hebbian_rua.bindings._native")]
pub struct NativeInteractiveJob {
    id: String,
    motion: Arc<Mutex<Option<hebbian_rua::InteractiveJob>>>,
    closed: watch::Receiver<bool>,
}

#[pymethods]
impl NativeInteractiveJob {
    fn update<'py>(
        &self,
        py: Python<'py>,
        target: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let target = depythonize(target)?;
        let mut guard = Arc::clone(&self.motion)
            .try_lock_owned()
            .map_err(|_| PyRuntimeError::new_err("Wait for the pending target acknowledgement"))?;
        NativeRuaClient::guarded(py, self.closed.clone(), async move {
            let motion = guard
                .as_mut()
                .ok_or_else(|| hebbian_rua::Error::Connection("Interactive job ended".into()))?;
            motion.update(target).await
        })
    }

    #[getter]
    fn id(&self) -> &str {
        &self.id
    }

    fn hold<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let motion = Arc::clone(&self.motion);
        NativeRuaClient::guarded(py, self.closed.clone(), async move {
            let mut guard = motion.lock().await;
            guard
                .as_mut()
                .ok_or_else(|| hebbian_rua::Error::Connection("Interactive job ended".into()))?
                .hold()
                .await
        })
    }
    fn finish<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let motion = Arc::clone(&self.motion);
        NativeRuaClient::guarded(py, self.closed.clone(), async move {
            if let Some(active) = motion.lock().await.take() {
                active.finish().await?;
            }
            Ok(())
        })
    }
}

#[pymethods]
impl NativeRuaClient {
    #[new]
    #[pyo3(signature = (server, robot=None, run_after=None, bearer_token=None))]
    fn new(
        server: &str,
        robot: Option<&str>,
        run_after: Option<u64>,
        bearer_token: Option<&str>,
    ) -> PyResult<Self> {
        let _runtime = get_runtime().enter();
        let api = RuaApi::open(server, bearer_token).map_err(server_error)?;
        let server = RuaClient::open_selected_robot_with_diagnostic_reporter(
            &api,
            RobotSelector::parse(robot),
            run_after,
            |message| {
                Python::attach(|py| {
                    let result = py
                        .import("logging")
                        .and_then(|logging| {
                            logging.call_method1("getLogger", ("hebbian_rua.client",))
                        })
                        .and_then(|logger| logger.call_method1("warning", (message,)));
                    if let Err(error) = result {
                        error.write_unraisable(py, None);
                    }
                });
            },
        )
        .map_err(server_error)?;
        let initial_telemetry = run_after.map(|_| server.run_updates());
        Ok(Self {
            api,
            server: Some(server),
            closed: watch::channel(false).0,
            initial_telemetry,
        })
    }

    fn close(&mut self) {
        self.closed.send_replace(true);
        if let Some(server) = self.server.take() {
            server.close_event_stream();
        }
        self.initial_telemetry.take();
    }

    fn telemetry(&mut self) -> PyResult<Telemetry> {
        let _runtime = get_runtime().enter();
        let server = self.current()?;
        let receiver = self
            .initial_telemetry
            .take()
            .unwrap_or_else(|| server.run_updates());
        Ok(Telemetry {
            receiver: Arc::new(Mutex::new(receiver)),
            closed: self.closed.subscribe(),
        })
    }

    fn wait_until_connected<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.wait_until_connected().await
        })
    }

    fn list_workspaces<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.api_operation(py, |api| async move { api.list_workspaces().await })
    }

    fn list_workspace_assignments<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.api_operation(
            py,
            |api| async move { api.list_workspace_assignments().await },
        )
    }

    fn list_robots<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.api_operation(py, |api| async move { api.list_robots().await })
    }

    fn list_workspace_control_groups<'py>(
        &self,
        py: Python<'py>,
        workspace_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.api_operation(py, move |api| async move {
            api.list_workspace_control_groups(&workspace_id).await
        })
    }

    fn set_robot_alias<'py>(
        &self,
        py: Python<'py>,
        robot_id: String,
        alias: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.api_operation(py, move |api| async move {
            api.set_robot_alias(
                &robot_id,
                &hebbian_rua::contracts::SetRobotAliasRequest { alias },
            )
            .await
        })
    }

    fn describe_robot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(
            py,
            move |server| async move { server.describe_robot().await },
        )
    }

    fn camera_names<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move { server.camera_names().await })
    }

    fn connect_to_robot<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.connect_to_robot(&request).await
        })
    }

    fn disconnect_from_robot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.disconnect_from_robot().await
        })
    }

    fn disconnect_everyone<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.disconnect_everyone().await
        })
    }

    fn get_session<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move { server.get_session().await })
    }

    fn search_sessions<'py>(
        &self,
        py: Python<'py>,
        query: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let query = depythonize(query)?;
        self.operation(py, move |server| async move {
            server.search_sessions(&query).await
        })
    }

    fn get_server_capabilities<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.get_server_capabilities().await
        })
    }

    fn recording_status<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(
            py,
            move |server| async move { server.recording_status().await },
        )
    }

    fn list_traces<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move { server.list_traces().await })
    }

    fn get_operation<'py>(
        &self,
        py: Python<'py>,
        identifier: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.get_operation(&identifier).await
        })
    }

    fn inspect_run<'py>(&self, py: Python<'py>, identifier: String) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.inspect_run(&identifier).await
        })
    }

    fn inspect_execution_trace<'py>(
        &self,
        py: Python<'py>,
        id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.inspect_execution_trace(&id).await
        })
    }

    fn record_agent_history_event<'py>(
        &self,
        py: Python<'py>,
        event: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let event = depythonize(event)?;
        self.operation(py, move |server| async move {
            server.record_agent_history_event(&event).await
        })
    }

    fn read_task_history_events<'py>(
        &self,
        py: Python<'py>,
        task_id: String,
        after: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.read_task_history_events(&task_id, &after).await
        })
    }

    fn search_history<'py>(
        &self,
        py: Python<'py>,
        query: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let query = depythonize(query)?;
        self.operation(py, move |server| async move {
            server.search_history(&query).await
        })
    }

    fn wait_for_job_run<'py>(
        &self,
        py: Python<'py>,
        identifier: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.wait_for_job_run(&identifier).await
        })
    }

    fn cancel_job_run<'py>(
        &self,
        py: Python<'py>,
        identifier: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.cancel_job_run(&identifier).await
        })
    }

    fn start_job_execution<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
        purpose: String,
        options: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        let options = depythonize(options)?;
        self.operation(py, move |server| async move {
            let execution = server
                .start_job_execution_with(request, purpose, options)
                .await?;
            Ok(execution.id().to_owned())
        })
    }
    fn continue_job_execution<'py>(
        &self,
        py: Python<'py>,
        prior_job_run_id: String,
        remaining: &Bound<'_, PyAny>,
        purpose: String,
        options: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let remaining = depythonize(remaining)?;
        let options: hebbian_rua::JobContinuationOptions = depythonize(options)?;
        self.operation(py, move |server| async move {
            let execution = server
                .continue_job_execution(&prior_job_run_id, remaining, options, purpose)
                .await?;
            Ok(execution.id().to_owned())
        })
    }
    fn start_compiled_job_execution<'py>(
        &self,
        py: Python<'py>,
        identifier: String,
        revisions: &Bound<'_, PyAny>,
        prior_job_run_id: Option<String>,
        purpose: String,
        options: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let revisions = depythonize(revisions)?;
        let options: RetainedJobSubmissionOptions = depythonize(options)?;
        self.operation(py, move |server| async move {
            let execution = server
                .start_compiled_job_execution_with_options(
                    &identifier,
                    revisions,
                    prior_job_run_id,
                    purpose,
                    options,
                )
                .await?;
            Ok(execution.id().to_owned())
        })
    }
    fn inspect_compiled_job<'py>(
        &self,
        py: Python<'py>,
        identifier: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.inspect_compiled_job(&identifier).await
        })
    }

    fn compile_job<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.compile_job(&request).await
        })
    }

    fn import_compiled_job<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.import_compiled_job(&request).await
        })
    }

    fn capture_observation_http<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.capture_observation_http(&request).await
        })
    }

    fn start_interactive_job<'py>(
        &self,
        py: Python<'py>,
        control_group: String,
        revision: u64,
        speed: &Bound<'_, PyAny>,
        cameras: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let server = self.current()?;
        let speed = depythonize(speed)?;
        let required_cameras = depythonize(cameras)?;
        let closed = self.closed.subscribe();
        future_into_py(py, async move {
            let motion = server
                .start_interactive_job_with(
                    &control_group,
                    speed,
                    hebbian_rua::JobSubmissionOptions {
                        required_cameras,
                        expected_revisions: [(control_group.clone(), revision)].into(),
                        ..Default::default()
                    },
                )
                .await
                .map_err(server_error)?;
            Ok(NativeInteractiveJob {
                id: motion.run.id().to_owned(),
                motion: Arc::new(Mutex::new(Some(motion))),
                closed,
            })
        })
    }

    fn preview_poses<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.preview_poses(&request).await
        })
    }

    fn camera_invite<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.camera_invite(&request).await
        })
    }

    fn record_run_event<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.record_run_event(request).await
        })
    }

    fn record_run_spans<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let request = depythonize(request)?;
        self.operation(py, move |server| async move {
            server.record_run_spans(request).await
        })
    }

    fn wait_for_outcome<'py>(
        &self,
        py: Python<'py>,
        command_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.wait_for_outcome(&command_id).await
        })
    }

    fn run_command<'py>(
        &self,
        py: Python<'py>,
        control_group: String,
        command: &Bound<'_, PyAny>,
        options: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let command = depythonize(command)?;
        let options = depythonize(options)?;
        self.operation(py, move |server| async move {
            server.run_control(&control_group, command, options).await
        })
    }
    fn observation_cursor(&self) -> PyResult<(u64, u64)> {
        Ok(self.current()?.observation_cursor())
    }

    fn wait_for_observation<'py>(
        &self,
        py: Python<'py>,
        cursor: (u64, u64),
    ) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.wait_for_observation(cursor).await;
            Ok(())
        })
    }

    fn next_job_run<'py>(&self, py: Python<'py>, revision: u64) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, move |server| async move {
            server.next_job_run(revision).await
        })
    }

    fn camera_jpeg<'py>(
        &self,
        py: Python<'py>,
        name: String,
        maximum_bytes: Option<usize>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let server = self.current()?;
        future_into_py(py, async move {
            let frame = server
                .camera_jpeg_bounded(&name, maximum_bytes)
                .await
                .map_err(server_error)?;
            Python::attach(|py| {
                Ok((
                    pyo3::types::PyBytes::new(py, &frame.jpeg).unbind(),
                    frame.captured_at_unix_ns,
                ))
            })
        })
    }

    fn download_trace<'py>(
        &self,
        py: Python<'py>,
        trace_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let server = self.current()?;
        future_into_py(py, async move {
            let bytes = server
                .download_trace(&trace_id)
                .await
                .map_err(server_error)?;
            Python::attach(|py| Ok(pyo3::types::PyBytes::new(py, &bytes).unbind()))
        })
    }

    fn state<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.operation(py, |server| async move {
            server.wait_until_connected().await?;
            server.state().await
        })
    }
}

#[pyclass(module = "hebbian_rua.bindings._native")]
pub struct Telemetry {
    receiver: Arc<Mutex<broadcast::Receiver<RunUpdate>>>,
    closed: watch::Receiver<bool>,
}

#[pymethods]
impl Telemetry {
    fn receive<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let receiver = self.receiver.clone();
        let mut closed = self.closed.clone();
        future_into_py(py, async move {
            if *closed.borrow() {
                return Ok(None);
            }
            let mut receiver = receiver.lock().await;
            let update = tokio::select! {
                result = receiver.recv() => match result {
                    Ok(update) => update,
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                    Err(error) => return Err(PyRuntimeError::new_err(error.to_string())),
                },
                _ = closed.changed() => return Ok(None),
            };
            let message = match update {
                RunUpdate::Event {
                    seq,
                    received_unix_nano,
                    event,
                } => ServerMessage::RunEvent {
                    seq,
                    received_unix_nano,
                    event,
                },
                RunUpdate::Span {
                    seq,
                    received_unix_nano,
                    span,
                } => ServerMessage::RunSpan {
                    seq,
                    received_unix_nano,
                    span: *span,
                },
                RunUpdate::Resync {
                    oldest_retained,
                    newest,
                } => ServerMessage::RunResync {
                    oldest_retained,
                    newest,
                },
                RunUpdate::Snapshot(run) => ServerMessage::Run { run },
            };
            Python::attach(|py| Ok(Some(pythonize(py, &message)?.unbind())))
        })
    }
}
