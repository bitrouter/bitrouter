//! A served application and a client for tenant Responses WebSocket sessions.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::{Error, Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::task::AbortOnDropHandle;

use super::Service;

const PATIENCE: Duration = Duration::from_secs(20);

pub(super) struct Gateway {
    pub(super) address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    served: AbortOnDropHandle<crate::gateway::error::Result<()>>,
}

impl Gateway {
    /// Serve the production router and transport. The standalone pipeline has
    /// no route, so a turn that escaped its tenant could not succeed.
    pub(super) async fn start(service: &Service) -> Result<Self> {
        use crate::gateway::pipeline::{executor::MockExecutor, routing::StaticRoutingTable};
        let app = crate::gateway::assembly::App::builder()
            .skip_auth(true)
            .language_model(|builder| {
                builder
                    .routing_table(Arc::new(StaticRoutingTable::new()))
                    .executor(Arc::new(MockExecutor::always_text("escaped its tenant")));
            })
            .build()?
            .with_tenancy(service.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel::<()>();
        let served = AbortOnDropHandle::new(tokio::spawn(async move {
            app.serve_listener_with_router_wrapper_and_shutdown(listener, |router| router, async {
                let _ = stopped.await;
            })
            .await
        }));
        Ok(Self {
            address,
            stop: Some(stop),
            served,
        })
    }

    pub(super) async fn connect(&self, headers: &http::HeaderMap) -> Result<Client> {
        let mut request = format!("ws://{}/v1/responses", self.address).into_client_request()?;
        request.headers_mut().extend(headers.clone());
        Ok(Client(tokio_tungstenite::connect_async(request).await?.0))
    }

    /// The HTTP status of a refused handshake.
    pub(super) async fn refusal(&self, headers: &http::HeaderMap) -> Result<u16> {
        match self.connect(headers).await {
            Ok(_) => bail!("handshake was accepted"),
            Err(error) => match error.downcast::<Error>()? {
                Error::Http(response) => Ok(response.status().as_u16()),
                error => Err(error.into()),
            },
        }
    }

    pub(super) fn begin_shutdown(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    pub(super) async fn finish(mut self) -> Result<()> {
        self.begin_shutdown();
        Ok(tokio::time::timeout(PATIENCE, self.served).await???)
    }
}

pub(super) struct Client(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Client {
    pub(super) async fn send(&mut self, event: &Value) -> Result<()> {
        Ok(self.0.send(Message::Text(event.to_string().into())).await?)
    }

    /// The next event, or `None` once the gateway closes the connection.
    pub(super) async fn event(&mut self) -> Result<Option<Value>> {
        loop {
            return match tokio::time::timeout(PATIENCE, self.0.next()).await? {
                Some(Ok(Message::Text(text))) => Ok(Some(serde_json::from_str(&text)?)),
                Some(Ok(Message::Close(_))) | None => Ok(None),
                Some(Ok(_)) => continue,
                Some(Err(error)) => Err(error.into()),
            };
        }
    }

    pub(super) async fn terminal(&mut self) -> Result<Value> {
        while let Some(event) = self.event().await? {
            if matches!(
                event["type"].as_str(),
                Some("error" | "response.completed" | "response.failed")
            ) {
                return Ok(event);
            }
        }
        bail!("connection closed before the turn finished")
    }

    /// Complete one turn and return the public ID of its response.
    pub(super) async fn ask(&mut self, event: &Value) -> Result<String> {
        self.send(event).await?;
        let event = self.terminal().await?;
        ensure!(event["type"] == "response.completed", "{event}");
        Ok(event["response"]["id"]
            .as_str()
            .context("response has no ID")?
            .to_owned())
    }

    pub(super) async fn refused(&mut self, event: &Value) -> Result<Value> {
        self.send(event).await?;
        let event = self.terminal().await?;
        ensure!(event["type"] == "error", "{event}");
        Ok(event)
    }
}

pub(super) fn create(model: &str, parent: Option<&str>, text: &str) -> Value {
    let mut event = json!({"type": "response.create", "model": model, "store": false,
        "input": [{"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]}]});
    if let Some(parent) = parent {
        event["previous_response_id"] = parent.into();
    }
    event
}
