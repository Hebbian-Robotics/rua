#![expect(
    clippy::unreachable,
    reason = "Session access uses only one catalog method"
)]

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, ControllerDescriptor, SessionEndReason,
    UpdateWorkspaceMemberRequest,
};
use hebbian_rua_server::web::TelemetrySource;
use hebbian_rua_server::workspace_catalog::{
    AccountTokenStore, Actor, CatalogView, CatalogWrite, ViewerGrantJournal, WorkspaceCatalog,
};
use uuid::Uuid;

use super::*;

const CLOSED: &str = "The lab is closed until Monday";

#[derive(Clone, Copy)]
enum Answer {
    Allowed,
    Refused,
    Failed,
    Never,
}

struct OpeningHours(Mutex<Answer>);

impl OpeningHours {
    fn set(&self, answer: Answer) {
        *self.0.lock().unwrap() = answer;
    }
}

#[async_trait]
impl WorkspaceCatalog for OpeningHours {
    async fn robot_access(&self, _workspace: &str) -> anyhow::Result<RobotAccess> {
        let answer = *self.0.lock().unwrap();
        match answer {
            Answer::Allowed => Ok(RobotAccess::Allowed),
            Answer::Refused => Ok(RobotAccess::Refused(CLOSED.into())),
            Answer::Failed => anyhow::bail!("Catalog offline"),
            Answer::Never => std::future::pending().await,
        }
    }

    fn can_create(&self, _: &Actor) -> bool {
        unreachable!()
    }

    fn can_assign(&self, _: &Actor) -> bool {
        unreachable!()
    }

    async fn view(&self, _: &Actor, _: &[ControllerDescriptor]) -> anyhow::Result<CatalogView> {
        unreachable!()
    }

    async fn set_alias(
        &self,
        _: &Actor,
        _: Uuid,
        _: Uuid,
        _: &str,
        _: &[ControllerDescriptor],
    ) -> CatalogWrite {
        unreachable!()
    }

    async fn change_member_as(
        &self,
        _: &Actor,
        _: Uuid,
        _: UpdateWorkspaceMemberRequest,
    ) -> CatalogWrite {
        unreachable!()
    }

    async fn create_workspace_as(&self, _: &Actor, _: &str) -> CatalogWrite<Uuid> {
        unreachable!()
    }

    async fn assign_control_group_as(
        &self,
        _: &Actor,
        _: Uuid,
        _: AssignWorkspaceControlGroupRequest,
        _: &[ControllerDescriptor],
    ) -> CatalogWrite {
        unreachable!()
    }

    fn account_tokens(&self) -> Arc<dyn AccountTokenStore> {
        unreachable!()
    }

    fn viewer_grants(&self) -> anyhow::Result<Arc<dyn ViewerGrantJournal>> {
        unreachable!()
    }
}

struct Lab {
    hours: Arc<OpeningHours>,
    service: SessionService,
}

impl Lab {
    fn new(answer: Answer) -> Self {
        let runtime = tokio::runtime::Handle::current();
        let telemetry = TelemetrySource::new(([127, 0, 0, 1], 0).into(), None);
        let service = SessionService {
            sessions: RobotSessions::default(),
            job_runtime: JobRuntime::new(&runtime, Arc::new(AtomicBool::new(false))),
            recording: RecordingManager::new(None, telemetry, || true),
            recording_required: false,
            group: Weak::new(),
            stored_end: Arc::default(),
            started_by: Arc::default(),
        };
        runtime.spawn(service.clone().watch_workspace_access());
        Self {
            hours: Arc::new(OpeningHours(Mutex::new(answer))),
            service,
        }
    }

    async fn connect(&self) -> Result<impl Sized + use<>, String> {
        let request = ConnectRequest {
            client: "script".to_owned().try_into().unwrap(),
            record: false,
        };
        let caller = SessionCaller {
            workspace_id: "lab".into(),
            account: None,
            catalog: self.hours.clone(),
        };
        let connection = self
            .service
            .connect(request, Some(caller), SessionOrigin::default())
            .await?;
        Ok(self
            .service
            .sessions
            .hold(&connection.connection_id)
            .unwrap())
    }

    async fn after_several_checks(&self) -> Option<SessionPhase> {
        tokio::time::sleep(ACCESS_CHECK_INTERVAL * 3).await;
        self.service.sessions.latest().map(|session| session.phase)
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_starts_only_once_the_catalog_allows_it() {
    let lab = Lab::new(Answer::Refused);
    assert_eq!(lab.connect().await.err().as_deref(), Some(CLOSED));
    for unanswered in [Answer::Failed, Answer::Never] {
        lab.hours.set(unanswered);
        assert!(lab.connect().await.is_err());
    }
    assert!(lab.service.sessions.latest().is_none());

    lab.hours.set(Answer::Allowed);
    assert!(lab.connect().await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn an_open_session_ends_when_access_is_refused_but_not_when_it_is_unknown() {
    let lab = Lab::new(Answer::Allowed);
    let _live = lab.connect().await.unwrap();
    for answer in [Answer::Allowed, Answer::Failed, Answer::Never] {
        lab.hours.set(answer);
        assert_eq!(lab.after_several_checks().await, Some(SessionPhase::Active));
    }

    lab.hours.set(Answer::Refused);
    assert_eq!(
        lab.after_several_checks().await,
        Some(SessionPhase::Ending {
            reason: SessionEndReason::Requested
        })
    );
    assert_eq!(
        lab.service.sessions.require_connection(None),
        Err(CLOSED.to_owned())
    );
}
