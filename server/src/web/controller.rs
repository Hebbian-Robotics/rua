use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;

use crate::web_types::{Refusal, refusal};

// INVARIANT: One shared set per controller; a committed edit replaces it, so
// requests, status and plans never disagree about which control groups belong.
pub type Membership = Arc<std::sync::RwLock<BTreeSet<String>>>;

#[derive(Clone)]
pub struct ControllerScope {
    path: String,
    membership: Membership,
}

impl ControllerScope {
    #[must_use]
    pub fn new(id: &str, control_groups: BTreeSet<String>) -> Self {
        Self {
            path: format!("/v1/controllers/{id}"),
            membership: Arc::new(std::sync::RwLock::new(control_groups)),
        }
    }

    #[must_use]
    pub fn membership(&self) -> &Membership {
        &self.membership
    }

    // INVARIANT: A required membership rejects requests that do not state the
    // provisioned control groups they expect.
    pub fn nest(&self, listener: Router, routes: Router, require_membership: bool) -> Router {
        listener.nest(
            &self.path,
            self.check_membership(routes, require_membership),
        )
    }

    fn check_membership(&self, routes: Router, required: bool) -> Router {
        let membership = if required {
            ControllerMembership::Required(Arc::clone(&self.membership))
        } else {
            ControllerMembership::Optional(Arc::clone(&self.membership))
        };
        routes.layer(middleware::from_fn_with_state(
            membership,
            check_expected_control_groups,
        ))
    }
}

#[derive(Clone)]
enum ControllerMembership {
    Optional(Membership),
    Required(Membership),
}

async fn check_expected_control_groups(
    State(membership): State<ControllerMembership>,
    request: Request,
    next: Next,
) -> Result<Response, Refusal> {
    // INVARIANT: Historical data spans the full membership even when only a
    // subset is running. Bind the gateway grant to that complete set.
    let expected_memberships = request.headers().get_all("x-rua-expected-control-groups");
    let mut expected_memberships = expected_memberships.iter();
    let controller_control_groups = match &membership {
        ControllerMembership::Optional(control_groups)
        | ControllerMembership::Required(control_groups) => control_groups
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    };
    let matches_membership = match expected_memberships.next() {
        None => matches!(membership, ControllerMembership::Optional(_)),
        Some(expected) => {
            expected_memberships.next().is_none()
                && serde_json::from_slice::<Vec<String>>(expected.as_bytes()).is_ok_and(
                    |control_groups| {
                        control_groups.len() == controller_control_groups.len()
                            && control_groups.into_iter().collect::<BTreeSet<_>>()
                                == controller_control_groups
                    },
                )
        }
    };
    if !matches_membership {
        return Err(refusal(
            StatusCode::CONFLICT,
            "Controller membership changed",
        ));
    }
    Ok(next.run(request).await)
}

#[derive(Clone)]
pub struct TelemetrySource {
    address: SocketAddr,
    scope: Option<ControllerScope>,
    credential: Option<Arc<str>>,
}

impl TelemetrySource {
    #[must_use]
    pub fn new(address: SocketAddr, scope: Option<ControllerScope>) -> Self {
        Self {
            address: super::connectable_local_address(address),
            scope,
            credential: None,
        }
    }

    // WHY: The recorder consumes only its own group's event stream. Its identity
    // must not grant a public client, operator or another controller access.
    #[must_use]
    pub fn restrict_to_recorder(&mut self) -> Arc<str> {
        let credential = Arc::<str>::from(uuid::Uuid::new_v4().to_string());
        self.credential = Some(Arc::clone(&credential));
        credential
    }

    #[must_use]
    pub fn environment(&self) -> Option<(&'static str, String)> {
        self.credential
            .as_ref()
            .map(|credential| ("RUA_TELEMETRY_TOKEN", credential.to_string()))
    }

    #[must_use]
    pub fn arguments(&self) -> Vec<String> {
        let mut url = format!("http://{}", self.address);
        if let Some(scope) = &self.scope {
            url.push_str(&scope.path);
            if self.credential.is_some() {
                url.push_str("/internal/telemetry");
            }
        }
        let mut arguments = vec!["--server-url".to_owned(), url];
        if let Some(scope) = &self.scope {
            for control_group in scope
                .membership
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
            {
                arguments.push(format!("--expected-control-group={control_group}"));
            }
        }
        arguments
    }
}
