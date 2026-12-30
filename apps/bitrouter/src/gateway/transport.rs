//! Bounded HTTP transport, separate from execution custody.
//!
//! Local tenancy reuses connections and admits the next HTTP/1 request after
//! the previous response has flushed.
//! Optional HTTP/2 multiplexes bounded streams through the same Router.

mod body;
#[cfg(feature = "http2")]
mod http2;
mod io;
pub(super) mod owned;
mod reuse;

#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body::Body as _;
use hyper::server::conn::http1 as hyper_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use self::body::{Ingress, Output};
use self::io::WriteDeadline;

// This is a buffering threshold, not an exact allocation/RSS bound. Hyper can
// retain read capacity and queue a final frame/framing beyond its threshold.
const CHUNK_BYTES: usize = 65_536;
const HEADER_VALUES: usize = 100;
const METADATA_BYTES: usize = 65_536;

#[derive(Clone, Copy)]
pub(super) struct Limits {
    connections: Option<usize>,
    requests: Option<usize>,
    reuse: bool,
    request_bytes: usize,
    header_timeout: Duration,
    request_timeout: Duration,
    write_timeout: Duration,
    #[cfg(test)]
    drain_timeout: Duration,
}

impl Limits {
    pub(crate) fn for_tenancy(config: &crate::config::tenancy::TenancyConfig) -> Self {
        Self {
            connections: config.capacity.transport.connections,
            requests: config.capacity.ingress.requests,
            reuse: true,
            request_bytes: super::http::MAX_BODY_BYTES,
            header_timeout: Duration::from_millis(config.capacity.transport.header_timeout_ms),
            request_timeout: Duration::from_secs(config.submission_timeout_secs),
            write_timeout: Duration::from_secs(config.stream_idle_timeout_secs),
            #[cfg(test)]
            drain_timeout: Duration::from_secs(5),
        }
    }
}

/// Keep all HTTP roots owned through local graceful shutdown, as with axum's
/// local server. The host fences dispatch before triggering this drain.
pub(super) async fn serve_local<S>(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: S,
) -> std::io::Result<()>
where
    S: Future<Output = ()>,
{
    let owner = owned::Transport::start(listener, router, limits).map_err(std::io::Error::other)?;
    tokio::pin!(shutdown);
    tokio::select! {
        () = &mut shutdown => {},
        result = owner.wait_driver() => { result.map_err(std::io::Error::other)?; },
    }
    let report = owner.drain().await.map_err(std::io::Error::other)?;
    if !report.is_clean() {
        return Err(std::io::Error::other(
            "local HTTP transport failed to drain cleanly",
        ));
    }
    Ok(())
}

/// Fixture compatibility wrapper. Production supplies one process deadline to
/// the retained transport owner instead of creating a relative drain timeout.
#[cfg(test)]
pub(super) async fn serve<S>(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: S,
) -> std::io::Result<()>
where
    S: Future<Output = ()>,
{
    let owner = owned::Transport::start(listener, router, limits).map_err(std::io::Error::other)?;
    tokio::pin!(shutdown);
    tokio::select! {
        () = &mut shutdown => {},
        result = owner.wait_driver() => { result.map_err(std::io::Error::other)?; },
    }
    let mut report = owner
        .drain_until(Instant::now() + limits.drain_timeout)
        .await
        .map_err(std::io::Error::other)?;
    if !report.is_quiescent() {
        owner.request_force();
        report = owner.join_forced().await.map_err(std::io::Error::other)?;
    }
    if report.driver.failed || report.driver.panicked {
        return Err(std::io::Error::other("shared HTTP accept driver failed"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum IngressState {
    Headers,
    Body(Instant),
    Complete,
}

async fn ingress_expired(mut state: watch::Receiver<IngressState>) {
    loop {
        let current = *state.borrow_and_update();
        match current {
            IngressState::Body(deadline) => {
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => return,
                    changed = state.changed() => {
                        if changed.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                }
            }
            IngressState::Complete | IngressState::Headers => {
                if state.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
    }
}

#[cfg(test)]
async fn connection<I>(socket: I, router: Router, limits: Limits, stop: CancellationToken)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_http1(
        socket,
        router,
        limits,
        stop,
        limits.requests.map(|n| Arc::new(Semaphore::new(n))),
        Instant::now() + limits.header_timeout,
    )
    .await;
}

async fn serve_http1<I>(
    socket: I,
    router: Router,
    limits: Limits,
    stop: CancellationToken,
    slots: Option<Arc<Semaphore>>,
    first_head: Instant,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (ingress, observed) = watch::channel(IngressState::Headers);
    let exchange = Arc::new(reuse::Exchange::default());
    let closed = CancellationToken::new();
    let socket = reuse::Flushed::new(socket, exchange.clone(), closed.clone().drop_guard());
    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
        let router = router.clone();
        let ingress = ingress.clone();
        let exchange = exchange.clone();
        let slots = slots.clone();
        async move {
            if limits.reuse {
                exchange.ready().await;
                let Ok(permit) = slots.map(Semaphore::try_acquire_owned).transpose() else {
                    ingress.send_replace(IngressState::Complete);
                    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
                    response.headers_mut().insert(
                        http::header::CONNECTION,
                        http::HeaderValue::from_static("close"),
                    );
                    return Ok::<_, Infallible>(bounded_response(response, false));
                };
                exchange.start(permit);
            }
            // Reject a known oversized length without letting a collector use
            // it as an allocation hint or entering application admission.
            if request.body().size_hint().lower() > limits.request_bytes as u64 {
                ingress.send_replace(IngressState::Complete);
                let mut response = StatusCode::PAYLOAD_TOO_LARGE.into_response();
                response.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
                return Ok::<_, Infallible>(
                    bounded_response(response, false).map(|body| body.completed(exchange)),
                );
            }
            let upgradable = request
                .extensions()
                .get::<hyper::upgrade::OnUpgrade>()
                .is_some();
            let request = request.map(|body| {
                Body::new(Ingress::new(
                    body,
                    limits.request_bytes,
                    ingress.clone(),
                    limits.request_timeout,
                ))
            });
            let response = if request.method() == Method::CONNECT {
                StatusCode::METHOD_NOT_ALLOWED.into_response()
            } else {
                // Request admission belongs inside the Router before consuming
                // extractors. Router readiness alone is not admission control.
                match router.oneshot(request).await {
                    Ok(response) => response,
                    Err(error) => match error {},
                }
            };
            let mut response = response;
            // An ignored or rejected upload cannot become the next request on
            // a persistent connection. Its permit stays owned through flush.
            if !matches!(*ingress.borrow(), IngressState::Complete) {
                response.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
            }
            Ok::<_, Infallible>(
                bounded_response(response, upgradable).map(|body| body.completed(exchange)),
            )
        }
    });
    // Official HTTP/1 builder contract:
    // https://docs.rs/hyper/1.10.1/hyper/server/conn/http1/struct.Builder.html
    let mut builder = hyper_http1::Builder::new();
    builder
        .keep_alive(limits.reuse)
        .pipeline_flush(false)
        .max_buf_size(CHUNK_BYTES)
        .max_headers(HEADER_VALUES)
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_timeout);
    let connection = builder
        .serve_connection(
            TokioIo::new(WriteDeadline::new(socket, limits.write_timeout)),
            service,
        )
        .with_upgrades();
    drive_http1(connection, observed, first_head, stop).await;
    // An upgraded protocol took the socket out of the connection. Keep this
    // task, and with it the connection slot and drain custody, until it closes.
    closed.cancelled().await;
}

async fn drive_http1<I, S>(
    connection: hyper_http1::UpgradeableConnection<TokioIo<I>, S>,
    observed: watch::Receiver<IngressState>,
    first_head: Instant,
    stop: CancellationToken,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: hyper::service::HttpService<hyper::body::Incoming, ResBody = Output, Error = Infallible>,
{
    tokio::pin!(connection);
    let mut headers = observed.clone();
    let first_header_expired = async move {
        if matches!(*headers.borrow_and_update(), IngressState::Headers)
            && tokio::time::timeout_at(first_head, headers.changed())
                .await
                .is_err()
        {
            return;
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        result = &mut connection => trace_connection(result),
        () = ingress_expired(observed) => {},
        () = first_header_expired => {},
        () = stop.cancelled() => {
            connection.as_mut().graceful_shutdown();
            // The serving owner enforces the total drain deadline and joins
            // cancellation. Do not timeout healthy inference during serving.
            trace_connection(connection.await);
        }
    }
}

fn trace_connection(result: Result<(), hyper::Error>) {
    if let Err(error) = result {
        tracing::debug!(%error, "shared HTTP connection closed");
    }
}

/// `upgradable` requests asked an HTTP/1 connection to switch protocols.
fn bounded_response(mut response: Response, upgradable: bool) -> Response<Output> {
    if (response.status() == StatusCode::SWITCHING_PROTOCOLS && !upgradable)
        || !body::valid_metadata(response.headers())
    {
        response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // A custom reason phrase can bypass header size accounting.
    response
        .extensions_mut()
        .remove::<hyper::ext::ReasonPhrase>();
    response.map(Output::new)
}
