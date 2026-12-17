//! Origin-scoped credentials shared by HTTP requests and the event stream.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Method, RequestBuilder, Url};

use crate::error::{Error, Result};

type TokenFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;
type TokenProvider = Arc<dyn Fn() -> TokenFuture + Send + Sync>;

#[derive(Clone)]
pub(crate) enum BearerCredential {
    Fixed(HeaderValue),
    Refreshing(TokenProvider),
}

#[derive(Clone, Default)]
pub(crate) enum ServerAuthentication {
    #[default]
    Unauthenticated,
    Bearer {
        server_url: Url,
        credential: BearerCredential,
    },
}

/// Credentials travel only over HTTPS, or HTTP to this computer.
fn require_private_transport(server: &Url) -> Result<()> {
    let private = match server.scheme() {
        "https" => server.host().is_some(),
        "http" => server
            .host_str()
            .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    };
    if private {
        Ok(())
    } else {
        Err(Error::Connection(
            "RUA sends credentials only to an HTTPS or loopback HTTP API".into(),
        ))
    }
}

impl ServerAuthentication {
    pub(crate) fn new(server: &Url, token: Option<&str>) -> Result<Self> {
        let Some(token) = token else {
            return Ok(Self::Unauthenticated);
        };
        require_private_transport(server)?;
        Ok(Self::Bearer {
            server_url: server.clone(),
            credential: BearerCredential::Fixed(Self::bearer_header(token)?),
        })
    }

    pub(crate) fn refreshing<F, Fut>(server_url: Url, provider: F) -> Result<Self>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String>> + Send + 'static,
    {
        require_private_transport(&server_url)?;
        Ok(Self::Bearer {
            server_url,
            credential: BearerCredential::Refreshing(Arc::new(move || Box::pin(provider()))),
        })
    }

    fn bearer_header(token: &str) -> Result<HeaderValue> {
        let unpadded = token.trim_end_matches('=');
        if unpadded.is_empty()
            || !unpadded.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'-')
            })
        {
            return Err(Error::Connection("invalid RUA bearer token".into()));
        }
        let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Connection("invalid RUA bearer token".into()))?;
        header.set_sensitive(true);
        Ok(header)
    }

    pub(crate) fn configure(&self, client: ClientBuilder) -> ClientBuilder {
        match self {
            Self::Unauthenticated => client,
            Self::Bearer { server_url, .. } => {
                let origin = server_url.origin();
                let default_policy = Policy::default();
                client.redirect(Policy::custom(move |attempt| {
                    if attempt
                        .previous()
                        .first()
                        .is_some_and(|url| url.origin() == origin)
                    {
                        attempt.error("authenticated RUA requests do not follow redirects")
                    } else {
                        default_policy.redirect(attempt)
                    }
                }))
            }
        }
    }

    pub(crate) async fn request(
        &self,
        client: &Client,
        method: Method,
        url: Url,
    ) -> Result<RequestBuilder> {
        let header = match self {
            Self::Bearer {
                server_url,
                credential,
            } if url.origin() == server_url.origin() => {
                let header = match credential {
                    BearerCredential::Fixed(header) => header.clone(),
                    BearerCredential::Refreshing(provider) => {
                        Self::bearer_header(&provider().await?)?
                    }
                };
                Some(header)
            }
            Self::Unauthenticated | Self::Bearer { .. } => None,
        };
        let request = client
            .request(method, url)
            .header("x-rua-client-version", env!("CARGO_PKG_VERSION"));
        Ok(if let Some(header) = header {
            request.header(AUTHORIZATION, header)
        } else {
            request
        })
    }
}
