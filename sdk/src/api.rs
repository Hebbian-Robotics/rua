//! The RUA API root: accounts, workspaces and the directory of robots. Every
//! robot operation goes through a [`RuaClient`] for one robot, under
//! `/v1/robots/{robot_id}`.

use std::future::Future;

use hebbian_contracts::{Robot, RobotSelectionFailure, RobotWanted, select_robot};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use reqwest::{Method, Response, Url};
use serde::Serialize;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::authentication::ServerAuthentication;
use crate::error::{Error, Result};
use crate::transport::endpoint;

/// Which robot a client operates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RobotSelector {
    /// The API must offer exactly one robot.
    Only,
    /// A robot ID, as `GET /v1/robots` lists it.
    Id(uuid::Uuid),
    /// Your personal alias for a robot, or its location name.
    Alias(String),
}

impl RobotSelector {
    /// A robot ID or alias, or [`RobotSelector::Only`] for none.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None => Self::Only,
            Some(value) => uuid::Uuid::parse_str(value)
                .map_or_else(|_| Self::Alias(value.to_owned()), Self::Id),
        }
    }

    /// Pick the selected robot from the robots the caller can use.
    ///
    /// # Errors
    /// [`Error::RobotSelection`] when no robot, or more than one, matches.
    pub fn select(&self, robots: &[Robot]) -> Result<Robot> {
        let described = || {
            robots
                .iter()
                .map(|robot| match &robot.alias {
                    Some(alias) => format!("{alias} ({})", robot.id),
                    None => robot.id.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let id;
        let wanted = match self {
            Self::Only => RobotWanted::Only,
            Self::Id(uuid) => {
                id = uuid.to_string();
                RobotWanted::Id(&id)
            }
            Self::Alias(alias) => RobotWanted::Alias(alias),
        };
        select_robot(robots, wanted)
            .cloned()
            .map_err(|failure| match failure {
                RobotSelectionFailure::NoneAvailable => {
                    Error::RobotSelection("No robot is available to this account".into())
                }
                RobotSelectionFailure::NoMatch => Error::RobotSelection(format!(
                    "No robot matches {self}. Available: {}",
                    described()
                )),
                RobotSelectionFailure::SeveralMatch => Error::RobotSelection(format!(
                    "Choose a robot with --robot, RUA_ROBOT or `rua select`. Available: {}",
                    described()
                )),
            })
    }
}

impl std::fmt::Display for RobotSelector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Only => formatter.write_str("the only robot"),
            Self::Id(id) => write!(formatter, "robot {id}"),
            Self::Alias(alias) => write!(formatter, "alias {alias}"),
        }
    }
}

/// A client for the API root. Cheap to clone.
#[derive(Clone)]
pub struct RuaApi {
    url: Url,
    http: reqwest::Client,
    authentication: ServerAuthentication,
}

impl RuaApi {
    /// Open the API at its base URL, such as `http://127.0.0.1:8792`.
    ///
    /// # Errors
    /// The URL is not http(s), the token is invalid, or the HTTP client could not be built.
    pub fn open(api_url: &str, bearer_token: Option<&str>) -> Result<Self> {
        let url = parse_api_url(api_url)?;
        let authentication = ServerAuthentication::new(&url, bearer_token)?;
        Self::with_authentication(url, authentication)
    }

    /// Open the API with a credential provider that runs before each request.
    ///
    /// # Errors
    /// The URL is not http(s) or the HTTP client could not be built.
    pub fn open_with_token_provider<F, Fut>(api_url: &str, provider: F) -> Result<Self>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String>> + Send + 'static,
    {
        let url = parse_api_url(api_url)?;
        let authentication = ServerAuthentication::refreshing(url.clone(), provider)?;
        Self::with_authentication(url, authentication)
    }

    pub(crate) fn with_authentication(
        url: Url,
        authentication: ServerAuthentication,
    ) -> Result<Self> {
        let http = authentication
            .configure(reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)))
            .build()?;
        Ok(Self {
            url,
            http,
            authentication,
        })
    }

    pub(crate) fn authentication(&self) -> &ServerAuthentication {
        &self.authentication
    }

    /// The API base URL.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The base URL of one robot's operations.
    ///
    /// # Errors
    /// The API URL cannot be a base URL.
    pub fn robot_url(&self, robot_id: &str) -> Result<Url> {
        endpoint(self.url.as_str(), &["v1", "robots", robot_id])
    }

    /// Find the selected robot among those the caller can use.
    ///
    /// # Errors
    /// The API is unreachable, or no single robot matches.
    pub async fn find_robot(&self, selector: &RobotSelector) -> Result<Robot> {
        if let RobotSelector::Id(id) = selector {
            return match self.get_robot(&id.to_string()).await {
                Err(Error::Http { status: 404, .. }) => Err(Error::RobotSelection(format!(
                    "{selector} is not available"
                ))),
                result => result,
            };
        }
        selector.select(&self.list_robots().await?)
    }

    /// Send a JSON request to an API path that has no typed method, such as a
    /// host's own account routes. Returns the JSON reply, or `None` for no content.
    ///
    /// # Errors
    /// The request fails, or the API answers with an error status.
    pub async fn send_json(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        let response = self.request(method, segments, body).await?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        Ok(Some(response.json().await?))
    }

    /// Create a controller or replace the reviewed revision.
    ///
    /// # Errors
    /// Returns a request error if the revision changed or provisioning failed.
    pub async fn apply_controller(
        &self,
        controller_id: &str,
        expected_revision: Option<u64>,
        provisioning: &hebbian_contracts::ControllerProvisioning,
    ) -> Result<hebbian_contracts::ControllerProvisioningRevision> {
        self.change_controller(controller_id, expected_revision, Some(provisioning))
            .await
    }

    /// Retire the reviewed controller revision.
    ///
    /// # Errors
    /// Returns a request error if the revision changed or retirement failed.
    pub async fn retire_controller(
        &self,
        controller_id: &str,
        expected_revision: u64,
    ) -> Result<hebbian_contracts::ControllerProvisioningRevision> {
        self.change_controller(controller_id, Some(expected_revision), None)
            .await
    }

    async fn change_controller(
        &self,
        controller_id: &str,
        expected_revision: Option<u64>,
        provisioning: Option<&hebbian_contracts::ControllerProvisioning>,
    ) -> Result<hebbian_contracts::ControllerProvisioningRevision> {
        let url = endpoint(
            self.url.as_str(),
            &["v1", "fleet", "controllers", controller_id],
        )?;
        let method = if provisioning.is_some() {
            Method::PUT
        } else {
            Method::DELETE
        };
        let request = self.authentication.request(&self.http, method, url).await?;
        let request = match expected_revision {
            Some(revision) => request.header(reqwest::header::IF_MATCH, format!("\"{revision}\"")),
            None => request.header(reqwest::header::IF_NONE_MATCH, "*"),
        };
        let request = match provisioning {
            Some(body) => request.json(body),
            None => request,
        };
        Ok(
            crate::server::http::checked(self.http.execute(request.build()?).await?)
                .await?
                .json()
                .await?,
        )
    }

    /// Replace a registered camera, if it is still at `expected_revision`.
    ///
    /// # Errors
    /// [`crate::Error::Http`] with status 412 when the camera changed since it
    /// was read, or another refusal; [`crate::Error::Connection`].
    pub async fn replace_registered_camera(
        &self,
        camera_id: &str,
        expected_revision: u64,
        body: &hebbian_contracts::CameraRecord,
    ) -> Result<hebbian_contracts::CameraRevision> {
        let url = endpoint(self.url.as_str(), &["v1", "cameras", camera_id])?;
        let request = self
            .authentication
            .request(&self.http, Method::PUT, url)
            .await?
            .header(
                reqwest::header::IF_MATCH,
                format!("\"{expected_revision}\""),
            )
            .json(body)
            .build()?;
        Ok(
            crate::server::http::checked(self.http.execute(request).await?)
                .await?
                .json()
                .await?,
        )
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&(impl Serialize + ?Sized)>,
    ) -> Result<Response> {
        self.request_with_query(method, segments, body, &[]).await
    }

    pub(crate) async fn request_with_query(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&(impl Serialize + ?Sized)>,
        query: &[(&str, Option<&str>)],
    ) -> Result<Response> {
        let mut url = endpoint(self.url.as_str(), segments)?;
        for &(key, value) in query {
            if let Some(value) = value {
                url.query_pairs_mut().append_pair(key, value);
            }
        }
        let request = self.authentication.request(&self.http, method, url).await?;
        let request = match body {
            Some(body) => request.json(body),
            None => request,
        };
        let mut request = request.build()?;
        TraceContextPropagator::new().inject_context(
            &tracing::Span::current().context(),
            &mut HeaderInjector(request.headers_mut()),
        );
        crate::server::http::checked(self.http.execute(request).await?).await
    }
}

fn parse_api_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|error| Error::Connection(format!("{value}: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Connection(
            "expected an http:// or https:// URL".into(),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn robot(id: &str, alias: Option<&str>) -> Robot {
        Robot {
            id: id.to_owned(),
            workspace_id: "workspace".to_owned(),
            alias: alias.map(str::to_owned),
            location_name: None,
            arms: Vec::new(),
            cameras: None,
            readiness: hebbian_contracts::RobotReadiness::Ready,
            reservation: hebbian_contracts::RobotReservation::Available,
            can_control: true,
        }
    }

    #[test]
    fn a_single_robot_is_selected_without_naming_it() -> Result<()> {
        let only = RobotSelector::parse(None).select(&[robot("a", None)])?;
        assert_eq!(only.id, "a");
        let ambiguous =
            RobotSelector::parse(None).select(&[robot("a", None), robot("b", Some("left"))]);
        assert!(
            matches!(ambiguous, Err(Error::RobotSelection(message)) if message.contains("left (b)"))
        );
        Ok(())
    }

    #[test]
    fn an_alias_selects_its_robot_and_an_unknown_alias_lists_the_choices() -> Result<()> {
        let robots = || vec![robot("a", Some("left")), robot("b", Some("right"))];
        assert_eq!(
            RobotSelector::parse(Some("right")).select(&robots())?.id,
            "b"
        );
        assert!(matches!(
            RobotSelector::parse(Some("middle")).select(&robots()),
            Err(Error::RobotSelection(message)) if message.contains("right (b)")
        ));
        Ok(())
    }
}
