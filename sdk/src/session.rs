//! A client's connection to a robot session.

use std::time::Duration;

use hebbian_contracts::server_sent_events::ServerSentEventDecoder;
use hebbian_contracts::{
    ConnectRequest, ConnectionId, DisconnectRequest, EndSessionRequest, RobotSession, SessionPhase,
};
use reqwest::{Method, StatusCode, Url};
use tokio::sync::watch;

use crate::authentication::ServerAuthentication;
use crate::error::{Error, Result};
use crate::transport::endpoint;
use crate::{RuaClient, server::http::checked};

pub(crate) const CONNECTION_HEADER: &str = "x-rua-connection";
const LIVE_READ_TIMEOUT: Duration = Duration::from_secs(30);
const LIVE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const LIVE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The connection whose commands and jobs a client sends.
#[derive(Clone)]
enum ClientConnection {
    /// Another process keeps it alive.
    Borrowed(ConnectionId),
    /// This client keeps it alive. The session is updated until the client is removed.
    Held {
        id: ConnectionId,
        session: RobotSession,
        is_connected: bool,
    },
}

impl ClientConnection {
    const fn id(&self) -> &ConnectionId {
        match self {
            Self::Borrowed(id) | Self::Held { id, .. } => id,
        }
    }
}

/// The one connection that a client and its clones share.
pub(crate) struct ConnectionSlot {
    current: watch::Sender<Option<ClientConnection>>,
    // INVARIANT: Concurrent connects must not create a second connection.
    connecting: tokio::sync::Mutex<()>,
}

impl Default for ConnectionSlot {
    fn default() -> Self {
        Self {
            current: watch::Sender::new(None),
            connecting: tokio::sync::Mutex::default(),
        }
    }
}

impl ConnectionSlot {
    pub(crate) fn id(&self) -> Option<ConnectionId> {
        self.current
            .borrow()
            .as_ref()
            .map(|connection| connection.id().clone())
    }

    fn held_session(&self) -> Option<RobotSession> {
        match &*self.current.borrow() {
            Some(ClientConnection::Held {
                session,
                is_connected: true,
                ..
            }) => Some(session.clone()),
            _ => None,
        }
    }
}

/// Keeps one connection's live stream open until the server removes the client.
struct LiveStream {
    http: reqwest::Client,
    authentication: ServerAuthentication,
    url: Url,
}

enum LiveStreamEnd {
    /// Open it again to stay connected.
    Interrupted,
    ClientRemoved,
}

impl LiveStream {
    async fn run(&self, on_session: &mut impl FnMut(RobotSession)) -> LiveStreamEnd {
        let opened = async {
            let request = self
                .authentication
                .request(&self.http, Method::GET, self.url.clone())
                .await?;
            Ok::<_, Error>(crate::telemetry::send(request).await?)
        };
        let Ok(Ok(response)) = tokio::time::timeout(LIVE_HANDSHAKE_TIMEOUT, opened).await else {
            return LiveStreamEnd::Interrupted;
        };
        if response.status() == StatusCode::GONE {
            return LiveStreamEnd::ClientRemoved;
        }
        let Ok(mut response) = checked(response).await else {
            return LiveStreamEnd::Interrupted;
        };
        let mut decoder = ServerSentEventDecoder::default();
        while let Ok(Some(chunk)) = response.chunk().await {
            decoder.push(&chunk);
            while let Ok(Some(event)) = decoder.next_event() {
                if event.kind == "session"
                    && let Ok(session) = serde_json::from_str(&event.data)
                {
                    on_session(session);
                }
            }
        }
        LiveStreamEnd::Interrupted
    }
}

async fn keep_connected(
    stream: LiveStream,
    id: ConnectionId,
    current: watch::Sender<Option<ClientConnection>>,
) {
    let update = |change: &dyn Fn(&mut RobotSession, &mut bool)| {
        current.send_if_modified(|current| match current {
            Some(ClientConnection::Held {
                id: held,
                session,
                is_connected,
            }) if *held == id => {
                change(session, is_connected);
                true
            }
            _ => false,
        });
    };
    let mut on_session = |latest: RobotSession| update(&|session, _| session.clone_from(&latest));
    loop {
        let opened_at = tokio::time::Instant::now();
        let end = tokio::select! {
            end = stream.run(&mut on_session) => end,
            // WHY: Every clone of the client is gone, or it connected again.
            () = replaced(current.subscribe(), &id) => return,
        };
        match end {
            LiveStreamEnd::ClientRemoved => {
                update(&|_, is_connected| *is_connected = false);
                return;
            }
            // WHY: A healthy stream ends regularly. Wait only after a failure.
            LiveStreamEnd::Interrupted if opened_at.elapsed() < LIVE_RETRY_INTERVAL => {
                tokio::time::sleep(LIVE_RETRY_INTERVAL).await;
            }
            LiveStreamEnd::Interrupted => {}
        }
    }
}

async fn replaced(mut current: watch::Receiver<Option<ClientConnection>>, id: &ConnectionId) {
    let _ = current
        .wait_for(|current| current.as_ref().map(ClientConnection::id) != Some(id))
        .await;
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        // INVARIANT: The live stream closes with its last client, and the server
        // removes the client after its grace period.
        self.current.send_replace(None);
    }
}

impl RuaClient {
    /// Connect to the robot, starting a session if none is active. This client,
    /// its clones and its robot tools share the connection, which stays up until
    /// [`RuaClient::disconnect_from_robot`] or the last clone is dropped. A client
    /// that is already connected returns its session. The session also ends after
    /// 30 minutes without use.
    ///
    /// # Errors
    /// [`Error::Http`] with status 409 when the session cannot start, for example
    /// because recording is unavailable. Connect without recording to continue.
    pub async fn connect_to_robot(&self, request: &ConnectRequest) -> Result<RobotSession> {
        let _connecting = self.connection.connecting.lock().await;
        if let Some(session) = self.connection.held_session() {
            return Ok(session);
        }
        let observations = self.reader.observations();
        let authentication = observations.authentication.clone();
        let http = authentication
            .configure(reqwest::Client::builder().read_timeout(LIVE_READ_TIMEOUT))
            .build()?;
        let robot_url = observations.url.url().await?.to_owned();
        let connected = self.connect_to_robot_http(request).await?;
        let id = connected.connection_id;
        let stream = LiveStream {
            url: endpoint(&robot_url, &["session", "connections", id.as_str(), "live"])?,
            http,
            authentication,
        };
        self.connection
            .current
            .send_replace(Some(ClientConnection::Held {
                id: id.clone(),
                session: connected.session.clone(),
                is_connected: true,
            }));
        tokio::spawn(keep_connected(stream, id, self.connection.current.clone()));
        Ok(connected.session)
    }

    /// Send commands and jobs through a connection that another process keeps alive.
    pub fn use_connection(&self, id: ConnectionId) {
        self.connection
            .current
            .send_replace(Some(ClientConnection::Borrowed(id)));
    }

    /// The connection whose commands this client sends.
    #[must_use]
    pub fn connection_id(&self) -> Option<ConnectionId> {
        self.connection.id()
    }

    /// Disconnect this client. The session ends when the last client disconnects.
    /// Returns the robot's latest session.
    ///
    /// # Errors
    /// The server cannot be reached.
    pub async fn disconnect_from_robot(&self) -> Result<Option<RobotSession>> {
        let _connecting = self.connection.connecting.lock().await;
        let Some(connection_id) = self.connection.id() else {
            return self.get_session().await;
        };
        let session = self
            .disconnect_from_robot_http(&DisconnectRequest { connection_id })
            .await?;
        self.connection.current.send_replace(None);
        Ok(session)
    }

    /// Disconnect every client and end the active session, if there is one.
    ///
    /// # Errors
    /// The server cannot be reached.
    pub async fn disconnect_everyone(&self) -> Result<Option<RobotSession>> {
        match self.get_session().await? {
            Some(session) if session.phase == SessionPhase::Active => {
                self.end_session(&EndSessionRequest {
                    session_id: session.id,
                })
                .await
            }
            latest => Ok(latest),
        }
    }

    /// Wait until the server removes this client, or it disconnects. Returns at
    /// once for a client that holds no connection.
    pub async fn wait_until_disconnected(&self) {
        let mut current = self.connection.current.subscribe();
        let _ = current
            .wait_for(|current| {
                !matches!(
                    current,
                    Some(ClientConnection::Held {
                        is_connected: true,
                        ..
                    })
                )
            })
            .await;
    }

    /// The robot's base URL, which identifies it across processes.
    ///
    /// # Errors
    /// No single robot matches, or the API cannot be reached.
    pub async fn robot_url(&self) -> Result<String> {
        Ok(self.reader.observations().url.url().await?.to_owned())
    }
}
