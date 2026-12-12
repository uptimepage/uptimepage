use std::time::Duration;

use anyhow::Context;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{ACCEPT, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::error::{AppError, Result};
use crate::http_client::{H1_MAX_HEADERS, H2_MAX_HEADER_LIST_SIZE};
use crate::security::{SsrfGuard, SsrfHttpConnector};

/// Shared HTTPS client used by outbound non-check traffic (notification
/// transports, RDAP lookups). Uses [`SsrfHttpConnector`] so a webhook URL
/// pointing at a private IP (loopback, RFC1918, link-local, cloud metadata,
/// 6to4 / NAT64-embedded private v4) is dropped at DNS-filter time before
/// any TCP open — DNS-rebinding safe by construction.
///
/// Distinct from `HttpClients` (the check-path client): that one wraps a
/// custom connector that records DNS/connect/TLS/TTFB histograms and uses
/// the shared Hickory resolver, both of which would poison check metrics
/// when called from non-check paths.
pub type OutboundHttpClient = Client<HttpsConnector<SsrfHttpConnector>, Full<Bytes>>;

// Cap outbound response bodies at 1 MiB: IANA RDAP bootstrap is ~50 KiB, RDAP
// per-domain responses are <10 KiB, Slack/webhook ack bodies are tiny. Anything
// larger is a misconfigured or hostile endpoint, and we want a streamed limit
// so we never allocate a multi-MB buffer just to reject it.
const MAX_RESPONSE_BYTES: usize = 1 << 20;

/// One outbound exchange: connect, headers and body together. Per-phase budgets
/// would let an endpoint slow at each hold a task for twice this long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Together well inside `REQUEST_TIMEOUT`, so a caller that retries still has
/// time to do it on a new connection.
const PING_EVERY: Duration = Duration::from_secs(10);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
const _: () = assert!(PING_EVERY.as_secs() + PING_TIMEOUT.as_secs() < REQUEST_TIMEOUT.as_secs());

/// `hyper_util`'s error prints only its kind; the cause sits in `source()`.
pub fn error_chain(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> String {
    let e: Box<dyn std::error::Error + Send + Sync> = e.into();
    format!("{:#}", anyhow::anyhow!(e))
}

pub fn build_outbound_client(guard: SsrfGuard) -> OutboundHttpClient {
    client_builder(PING_EVERY, PING_TIMEOUT).build(https_connector(guard))
}

/// One connection per request: hyper cannot replay a POST whose body it has
/// already written to a pooled connection the far side dropped.
pub fn build_single_use_outbound_client(guard: SsrfGuard) -> OutboundHttpClient {
    client_builder(PING_EVERY, PING_TIMEOUT)
        .pool_max_idle_per_host(0)
        .build(https_connector(guard))
}

pub fn build_control_plane_client(guard: SsrfGuard) -> OutboundHttpClient {
    control_plane_builder(PING_EVERY, PING_TIMEOUT).build(https_connector(guard))
}

/// An agent's calls home ping while idle too, so a dead connection is gone
/// before the next call would wait on it.
fn control_plane_builder(
    every: Duration,
    timeout: Duration,
) -> hyper_util::client::legacy::Builder {
    let mut builder = client_builder(every, timeout);
    builder.http2_keep_alive_while_idle(true);
    builder
}

/// Same header limits as the probe: the free header and security checkers
/// fetch through here to show what the monitor sees.
///
/// When a path goes silent, a timed-out HTTP/2 request leaves its connection
/// pooled, so later requests hang on it until the kernel gives up about 16
/// minutes on. Pings during a request close it in seconds.
fn client_builder(every: Duration, timeout: Duration) -> hyper_util::client::legacy::Builder {
    let mut builder = Client::builder(TokioExecutor::new());
    builder
        .http1_max_headers(H1_MAX_HEADERS)
        .http2_max_header_list_size(H2_MAX_HEADER_LIST_SIZE)
        .timer(TokioTimer::new())
        .pool_timer(TokioTimer::new())
        .http2_keep_alive_interval(every)
        .http2_keep_alive_timeout(timeout);
    builder
}

fn https_connector(guard: SsrfGuard) -> HttpsConnector<SsrfHttpConnector> {
    crate::http_client::connector::install_default_crypto_provider();
    // Native trust store first; fall back to the bundled webpki roots when
    // it can't be read (an empty/broken store, or a macOS keychain I/O
    // hiccup under load) rather than panicking the process. Same rule as
    // `http_client::client::server_roots`, which needs an owned store.
    let trusting = match hyper_rustls::HttpsConnectorBuilder::new().with_native_roots() {
        Ok(b) => b,
        Err(_) => hyper_rustls::HttpsConnectorBuilder::new().with_webpki_roots(),
    };
    offering_http2(trusting, guard)
}

fn offering_http2(
    trusting: hyper_rustls::HttpsConnectorBuilder<hyper_rustls::builderstates::WantsSchemes>,
    guard: SsrfGuard,
) -> HttpsConnector<SsrfHttpConnector> {
    trusting
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(SsrfHttpConnector::new(guard))
}

pub async fn post_json<T: Serialize>(
    client: &OutboundHttpClient,
    url: &Url,
    body: &T,
) -> Result<()> {
    post_json_with_headers(client, url, body, &std::collections::BTreeMap::new()).await
}

/// Like [`post_json`] but adds caller-supplied request headers (generic
/// webhook channels let users attach e.g. an `Authorization` header). A
/// header whose name or value is not valid HTTP is skipped rather than
/// failing the whole delivery — the receiver still gets the payload.
pub async fn post_json_with_headers<T: Serialize>(
    client: &OutboundHttpClient,
    url: &Url,
    body: &T,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let payload = serde_json::to_vec(body).context("serializing request payload")?;
    post_bytes_with_headers(client, url, payload, headers).await
}

/// POST pre-serialized JSON bytes with caller-supplied headers. Lets a signed
/// transport hash the exact bytes it sends (the signature must cover the wire
/// body verbatim, so serialization can't happen twice). Same header-skip and
/// bounded-error-body behaviour as [`post_json_with_headers`].
pub async fn post_bytes_with_headers(
    client: &OutboundHttpClient,
    url: &Url,
    payload: Vec<u8>,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    post_bytes_ct(client, url, "application/json", payload, headers).await
}

/// POST a `application/x-www-form-urlencoded` body with caller-supplied
/// headers — for gateways whose send API is form-encoded (Twilio). Same
/// header-skip and bounded-error-body behaviour as [`post_bytes_with_headers`].
pub async fn post_form_with_headers(
    client: &OutboundHttpClient,
    url: &Url,
    payload: Vec<u8>,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    post_bytes_ct(
        client,
        url,
        "application/x-www-form-urlencoded",
        payload,
        headers,
    )
    .await
}

/// Send JSON with `method` and hand back the status and the bounded body,
/// whatever the status: for a caller that decides on it, such as one honouring
/// a rate limit. Only a request that got no answer is an error.
pub async fn send_json_for_status<T: Serialize>(
    client: &OutboundHttpClient,
    method: Method,
    url: &Url,
    body: &T,
) -> Result<(StatusCode, Bytes)> {
    let payload = serde_json::to_vec(body).context("serializing request payload")?;
    let req = Request::builder()
        .method(method)
        .uri(url.as_str())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::from(payload)))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    let body = read_body_within(url, at, resp.into_body(), MAX_RESPONSE_BYTES)
        .await?
        .unwrap_or_default();
    Ok((status, body))
}

async fn post_bytes_ct(
    client: &OutboundHttpClient,
    url: &Url,
    content_type: &str,
    payload: Vec<u8>,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let answer = post_for_answer(client, url, content_type, payload, headers).await?;
    if !answer.status.is_success() {
        // Losing the body costs a diagnostic; losing the status costs the
        // retry decision the escalation engine reads from it.
        return Err(AppError::Other(anyhow::anyhow!(
            "endpoint returned {}: {}",
            answer.status,
            answer.body
        )));
    }
    Ok(())
}

/// The wait a `Retry-After` asks for in seconds, fractions allowed. A date,
/// garbage or a number no `Duration` holds reads as no wait asked.
pub fn retry_after(headers: &hyper::HeaderMap) -> Option<Duration> {
    let secs: f64 = headers
        .get(hyper::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

/// How an endpoint answered a POST: its status, the wait a `Retry-After`
/// asked for, and for a non-2xx a bounded body for the log.
#[derive(Debug)]
pub struct PostAnswer {
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
    pub body: String,
}

/// POST JSON with caller-supplied headers and hand back the answer whatever
/// its status, for a caller that decides on it. Only a request that got no
/// answer is an error.
pub async fn post_json_for_answer(
    client: &OutboundHttpClient,
    url: &Url,
    payload: Vec<u8>,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<PostAnswer> {
    post_for_answer(client, url, "application/json", payload, headers).await
}

async fn post_for_answer(
    client: &OutboundHttpClient,
    url: &Url,
    content_type: &str,
    payload: Vec<u8>,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<PostAnswer> {
    use hyper::header::{HeaderName, HeaderValue};
    let mut builder = Request::post(url.as_str()).header(CONTENT_TYPE, content_type);
    for (k, v) in headers {
        match (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            (Ok(name), Ok(value)) => builder = builder.header(name, value),
            _ => tracing::warn!(header = %k, "skipping invalid webhook header"),
        }
    }
    let req = builder
        .body(Full::new(Bytes::from(payload)))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    let retry_after = retry_after(resp.headers());
    let body = if status.is_success() {
        String::new()
    } else {
        let bytes = diagnostic_body(url, at, resp.into_body(), MAX_RESPONSE_BYTES).await;
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(PostAnswer {
        status,
        retry_after,
        body,
    })
}

/// POST JSON and parse a `2xx` response body into `R`. Like [`post_json`] but
/// keeps the reply — transports that return an id to track later (Pushover's
/// emergency `receipt`) need it. Same bounded-body and error shape.
pub async fn post_json_capture<T: Serialize, R: DeserializeOwned>(
    client: &OutboundHttpClient,
    url: &Url,
    body: &T,
) -> Result<R> {
    let payload = serde_json::to_vec(body).context("serializing request payload")?;
    let req = Request::post(url.as_str())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::from(payload)))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    let collected = read_body_within(url, at, resp.into_body(), MAX_RESPONSE_BYTES).await;
    if !status.is_success() {
        let bytes = collected
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or_default();
        let snippet = String::from_utf8_lossy(&bytes);
        return Err(AppError::Other(anyhow::anyhow!(
            "endpoint returned {status}: {snippet}"
        )));
    }
    let bytes = collected?.unwrap_or_default();
    serde_json::from_slice(&bytes).map_err(|e| AppError::Other(anyhow::anyhow!("{url}: {e}")))
}

fn exchange_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + REQUEST_TIMEOUT
}

async fn with_request_timeout<F, T, E>(url: &Url, at: tokio::time::Instant, fut: F) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout_at(at, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(AppError::Other(anyhow::anyhow!(
            "sending request to {url}: {}",
            error_chain(e)
        ))),
        Err(_) => Err(AppError::Other(anyhow::anyhow!(
            "request to {url} exceeded {REQUEST_TIMEOUT:?}"
        ))),
    }
}

/// The status already answered the caller, so neither a stall nor a read
/// failure may replace it.
async fn diagnostic_body(
    url: &Url,
    at: tokio::time::Instant,
    body: hyper::body::Incoming,
    max_bytes: usize,
) -> Bytes {
    read_body_within(url, at, body, max_bytes)
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .unwrap_or_default()
}

/// `Limited` bounds bytes, not seconds, so without a clock an endpoint that
/// answers and then stalls mid-body holds the caller forever — and some of
/// these callers hold one of sixteen global paging permits.
///
/// Outer `Err` is that timeout and is fatal; inner is the size or read failure
/// each caller already handles.
async fn read_body_within(
    url: &Url,
    at: tokio::time::Instant,
    body: hyper::body::Incoming,
    max_bytes: usize,
) -> Result<std::result::Result<Bytes, String>> {
    match tokio::time::timeout_at(at, Limited::new(body, max_bytes).collect()).await {
        Ok(Ok(collected)) => Ok(Ok(collected.to_bytes())),
        Ok(Err(e)) => Ok(Err(error_chain(e))),
        Err(_) => Err(AppError::Other(anyhow::anyhow!(
            "reading the response from {url} exceeded {REQUEST_TIMEOUT:?}"
        ))),
    }
}

/// GET a URL and succeed on any 2xx, discarding the body. For fire-and-check
/// pings (e.g. an external heartbeat snitch) where only reachability + status
/// matter. The body is bounded-drained so a hostile endpoint can't OOM us.
/// The returned error embeds `url`; callers whose URL carries a secret token
/// must not log it verbatim.
pub async fn get_ok(client: &OutboundHttpClient, url: &Url) -> Result<()> {
    let req = Request::get(url.as_str())
        .body(Full::new(Bytes::new()))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    // Drained so the connection can be pooled; only status was promised.
    diagnostic_body(url, at, resp.into_body(), MAX_RESPONSE_BYTES).await;
    if !status.is_success() {
        return Err(AppError::Other(anyhow::anyhow!("{url} returned {status}")));
    }
    Ok(())
}

/// GET a plain-text document, bounded by an explicit `max_bytes` rather than
/// the shared [`MAX_RESPONSE_BYTES`]. Feeds are legitimately larger than any
/// notification payload — the disposable-domain corpus is over a megabyte — so
/// the caller states the ceiling it is prepared to hold in memory.
pub async fn get_text(client: &OutboundHttpClient, url: &Url, max_bytes: usize) -> Result<String> {
    let req = Request::get(url.as_str())
        .header(ACCEPT, "text/plain")
        .body(Full::new(Bytes::new()))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    let collected = read_body_within(url, at, resp.into_body(), max_bytes).await;
    if !status.is_success() {
        return Err(AppError::Other(anyhow::anyhow!("{url} returned {status}")));
    }
    let bytes = collected?.map_err(|e| {
        AppError::Other(anyhow::anyhow!(
            "{url} body exceeded {max_bytes} bytes or read failed: {e}"
        ))
    })?;
    String::from_utf8(bytes.to_vec())
        .map_err(|e| AppError::Other(anyhow::anyhow!("{url}: body is not UTF-8: {e}")))
}

pub async fn get_json<T: DeserializeOwned>(client: &OutboundHttpClient, url: &Url) -> Result<T> {
    let req = Request::get(url.as_str())
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::new()))
        .context("building request")?;
    let at = exchange_deadline();
    let resp = with_request_timeout(url, at, client.request(req)).await?;
    let status = resp.status();
    let collected = read_body_within(url, at, resp.into_body(), MAX_RESPONSE_BYTES).await;

    // Report a non-2xx from the status alone: an unframed body (no
    // Content-Length, closed mid-read) or one that stalls must not mask it.
    if !status.is_success() {
        let detail = collected
            .ok()
            .and_then(std::result::Result::ok)
            .map(|b| error_body_summary(&b))
            .filter(|s| !s.is_empty())
            .map(|s| format!(": {s}"))
            .unwrap_or_default();
        return Err(AppError::Other(anyhow::anyhow!(
            "{url} returned {status}{detail}"
        )));
    }

    let bytes = collected?.map_err(|e| {
        AppError::Other(anyhow::anyhow!(
            "{url} body exceeded {MAX_RESPONSE_BYTES} bytes or read failed: {e}"
        ))
    })?;
    serde_json::from_slice(&bytes).map_err(|e| AppError::Other(anyhow::anyhow!("{url}: {e}")))
}

/// Bounded, operator-facing summary of an error body: prefers a JSON error
/// field (RDAP `description`, or `title`/`message`/`error`) so ToS boilerplate
/// doesn't drown the reason; else truncated raw text.
fn error_body_summary(bytes: &[u8]) -> String {
    const CAP: usize = 300;
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
        for key in [
            "description",
            "title",
            "message",
            "error",
            "error_description",
        ] {
            let text = match value.get(key) {
                Some(serde_json::Value::String(s)) => s.trim().to_owned(),
                Some(serde_json::Value::Array(items)) => items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("; "),
                _ => continue,
            };
            if !text.is_empty() {
                return crate::text::truncate_bytes(&text, CAP);
            }
        }
    }
    crate::text::truncate_bytes(String::from_utf8_lossy(bytes).trim(), CAP)
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

    use super::*;

    /// Drops each 202 unread, as a caller that ignores success bodies does,
    /// over one fixed connection so a GOAWAY cannot hide behind a reconnect.
    /// `split` ends the stream with an empty frame after the body instead of
    /// on the body frame itself.
    async fn drop_small_replies_on_one_connection(split: bool) {
        const BODY: &[u8] = br#"{"accepted":1,"dropped":0,"duplicate":false}"#;
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let mut conn = h2::server::handshake(server_io).await.unwrap();
            while let Some(request) = conn.accept().await {
                let (_, mut respond) = request.expect("connection stays open");
                let response = hyper::Response::builder()
                    .status(StatusCode::ACCEPTED)
                    .body(())
                    .unwrap();
                let mut stream = respond.send_response(response, false).unwrap();
                stream.send_data(Bytes::from_static(BODY), !split).unwrap();
                if split {
                    stream.send_data(Bytes::new(), true).unwrap();
                }
            }
        });
        let (mut client, connection) = hyper::client::conn::http2::handshake(
            TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(client_io),
        )
        .await
        .unwrap();
        let driver = tokio::spawn(connection);

        tokio::time::timeout(Duration::from_secs(30), async {
            for _ in 0..5000 {
                let request = Request::post("https://localhost/results")
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let response = client.send_request(request).await.expect("results POST");
                assert_eq!(response.status(), StatusCode::ACCEPTED);
            }
        })
        .await
        .expect("small replies must keep working on the same connection");

        driver.abort();
        server.abort();
    }

    #[tokio::test]
    async fn unread_replies_ending_on_the_body_frame_keep_the_connection() {
        drop_small_replies_on_one_connection(false).await;
    }

    #[tokio::test]
    async fn unread_replies_ending_on_an_empty_frame_keep_the_connection() {
        drop_small_replies_on_one_connection(true).await;
    }

    /// Answers the first connection's first request, then keeps that socket
    /// open unread, as a dead path would. Later connections are served. Speaks
    /// only HTTP/2 over TLS, so a client has to negotiate it.
    async fn server_that_goes_silent() -> (String, CertificateDer<'static>) {
        crate::http_client::connector::install_default_crypto_provider();
        let leaf = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = leaf.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(leaf.signing_key.serialize_der());
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut goes_silent = true;
            while let Ok((sock, _)) = listener.accept().await {
                let silent_after_one = std::mem::take(&mut goes_silent);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let tls = acceptor.accept(sock).await.unwrap();
                    let mut conn = h2::server::handshake(tls).await.unwrap();
                    while let Some(Ok((_, mut respond))) = conn.accept().await {
                        respond
                            .send_response(hyper::Response::new(()), true)
                            .unwrap();
                        if silent_after_one {
                            let flush = Duration::from_millis(50);
                            let _ = tokio::time::timeout(flush, conn.accept()).await;
                            std::future::pending::<()>().await;
                        }
                    }
                });
            }
        });
        (format!("https://localhost:{port}/"), cert)
    }

    const FAST_PING: Duration = Duration::from_millis(100);

    fn trusting_only(
        root: CertificateDer<'static>,
        builder: hyper_util::client::legacy::Builder,
    ) -> OutboundHttpClient {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(root).unwrap();
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let trusting = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls);
        builder.build(offering_http2(
            trusting,
            crate::security::SsrfGuard::relaxed_for_tests(),
        ))
    }

    fn get(url: &str) -> Request<Full<Bytes>> {
        Request::get(url).body(Full::new(Bytes::new())).unwrap()
    }

    #[tokio::test]
    async fn a_connection_that_stops_answering_pings_is_replaced() {
        let (url, root) = server_that_goes_silent().await;
        let client = trusting_only(root, client_builder(FAST_PING, FAST_PING));
        let deadline = Duration::from_secs(5);

        let first = client.request(get(&url)).await.expect("first request");
        assert_eq!(first.status(), StatusCode::OK);

        tokio::time::timeout(deadline, client.request(get(&url)))
            .await
            .expect("a silent connection must fail its request, not hang it")
            .expect_err("nothing answers on the silent connection");

        let replaced = tokio::time::timeout(deadline, client.request(get(&url)))
            .await
            .expect("the next request must not reuse the silent connection")
            .expect("served on a new connection");
        assert_eq!(replaced.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_idle_connection_that_stops_answering_pings_is_replaced() {
        let (url, root) = server_that_goes_silent().await;
        let client = trusting_only(root, control_plane_builder(FAST_PING, FAST_PING));

        let status = client.request(get(&url)).await.expect("first").status();
        assert_eq!(status, StatusCode::OK);

        tokio::time::sleep(Duration::from_secs(1)).await;

        let replaced = tokio::time::timeout(Duration::from_secs(5), client.request(get(&url)))
            .await
            .expect("the silent connection must already be gone")
            .expect("served on a new connection");
        assert_eq!(replaced.status(), StatusCode::OK);
    }

    /// One byte of a much longer declared body, then nothing.
    async fn stalling_body_server() -> Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut scratch = [0u8; 1024];
                    let _ = sock.read(&mut scratch).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nx")
                        .await;
                    let _ = sock.flush().await;
                    std::future::pending::<()>().await;
                });
            }
        });
        Url::parse(&format!("http://{addr}/list.txt")).unwrap()
    }

    /// Real clock, short deadline: a paused clock races the server's headers
    /// and fires the *header* timeout instead, which passes an assertion that
    /// only looks for a timeout.
    #[tokio::test]
    async fn a_body_that_never_finishes_is_cut_off() {
        let url = stalling_body_server().await;
        let client = build_outbound_client(crate::security::SsrfGuard::relaxed_for_tests());
        let req = Request::get(url.as_str())
            .body(Full::new(Bytes::new()))
            .unwrap();

        let resp = tokio::time::timeout(Duration::from_secs(5), client.request(req))
            .await
            .expect("headers are answered at once")
            .expect("request");

        let at = tokio::time::Instant::now() + Duration::from_millis(100);
        let err = read_body_within(&url, at, resp.into_body(), MAX_RESPONSE_BYTES)
            .await
            .expect_err("a body that never finishes must not be waited on forever");

        assert!(
            err.to_string().contains("reading the response from"),
            "want the body-read timeout, got: {err}"
        );
    }

    #[test]
    fn error_summary_prefers_rdap_description_over_tos_notices() {
        let body = br#"{
            "errorCode": 400,
            "title": "Bad Request",
            "description": ["app.example.dev is not a valid domain name: Domain name must have exactly one part above the TLD"],
            "notices": [{"description": ["By querying our Domain Database you agree to the terms ..."]}]
        }"#;
        let summary = error_body_summary(body);
        assert!(summary.contains("not a valid domain name"));
        assert!(!summary.contains("terms"));
    }

    #[test]
    fn error_summary_reads_generic_message_fields() {
        assert_eq!(error_body_summary(br#"{"message":"boom"}"#), "boom");
        assert_eq!(error_body_summary(br#"{"error":"nope"}"#), "nope");
    }

    #[test]
    fn error_summary_falls_back_to_raw_text() {
        assert_eq!(
            error_body_summary(b"plain text failure"),
            "plain text failure"
        );
    }

    #[test]
    fn error_summary_caps_long_body() {
        let out = error_body_summary(&vec![b'x'; 500]);
        assert!(out.len() <= 300);
        assert!(out.ends_with('…'));
    }
}
