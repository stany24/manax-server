//! What every request goes through around the routes, as the C# server's middlewares: refusals as status plus
//! `ErrorCode`, whatever layer refuses; panics as 500 with a trace id; cross-origin requests blocked. Also what the C#
//! server does not have: a time limit on requests.

use std::any::Any;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use tower_http::catch_panic::CatchPanicLayer;
use tower_http::timeout::{RequestBodyTimeoutLayer, TimeoutLayer};
use tower_http::trace::TraceLayer;

use crate::error::{Answered, ApiError};
use crate::logging::sanitize;

pub const TRACE_ID_HEADER: HeaderName = HeaderName::from_static("x-trace-id");

/// Most of a refusal's text kept for the log.
const REFUSAL_TEXT_LIMIT: usize = 4096;

/// How long most requests have to answer, their body read included (see [`time_limit`]).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a request body may go without sending anything: past it, reading it fails.
pub const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Gives the routes `limit` to answer, until the response headers (a streamed body is not timed): past it, 503
/// `ServerBusy`, and the handler is dropped. Work it handed to a blocking thread (`Database::run`,
/// `spawn_blocking`) still runs to its end, a transaction included: the client may find it done.
pub fn time_limit<S: Clone + Send + Sync + 'static>(routes: Router<S>, limit: Duration) -> Router<S> {
    routes.layer(TimeoutLayer::with_status_code(StatusCode::SERVICE_UNAVAILABLE, limit))
}

/// Puts the routes behind the pipeline. From the outside in: the trace, [`refusals`], [`panicked`],
/// [`no_cross_origin`] and the request body's idle timeout ([`BODY_IDLE_TIMEOUT`]). The routes bring their own
/// [`time_limit`], inside [`refusals`].
pub fn wrap(routes: Router) -> Router {
    routes
        .layer(RequestBodyTimeoutLayer::new(BODY_IDLE_TIMEOUT))
        .layer(axum::middleware::from_fn(no_cross_origin))
        .layer(CatchPanicLayer::custom(panicked))
        .layer(axum::middleware::from_fn(refusals))
        .layer(TraceLayer::new_for_http())
}

/// A panic caught by [`panicked`], logged by [`refusals`], which knows the request.
#[derive(Debug, Clone)]
struct Panicked {
    trace_id: String,
    message: String,
}

/// The refusals of the framework (a body that cannot be read, a method a route does not take...) answer the
/// `ErrorCode` of their status, like the C# server's status code pages; what was refused is logged. The answers of an
/// `ApiError` are left as they are.
pub async fn refusals(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = sanitize(request.uri().path());
    let response = next.run(request).await;
    if let Some(panic) = response.extensions().get::<Panicked>() {
        tracing::error!(
            "An unhandled error occurred {} on {method} {path}: {}",
            panic.trace_id,
            panic.message
        );
        return response;
    }
    if !(response.status().is_client_error() || response.status().is_server_error())
        || response.extensions().get::<Answered>().is_some()
    {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let text = axum::body::to_bytes(body, REFUSAL_TEXT_LIMIT).await.unwrap_or_default();
    let text = sanitize(&String::from_utf8_lossy(&text));
    if text.is_empty() {
        tracing::warn!("Refused request {method} {path}: {}", parts.status);
    } else {
        tracing::warn!("Unreadable request {method} {path}: {text}");
    }
    let refusal = ApiError::for_status(parts.status).into_response();
    // The rest of the headers stay, such as the methods a route takes (`Allow`) with a 405.
    parts.headers.remove(header::CONTENT_LENGTH);
    let (refusal_parts, body) = refusal.into_parts();
    parts.status = refusal_parts.status;
    parts.headers.extend(refusal_parts.headers);
    parts.extensions.extend(refusal_parts.extensions);
    Response::from_parts(parts, body)
}

/// A panic in a request answers 500 `InternalServerError` instead of closing the connection. What failed stays in the
/// logs: the caller only gets the trace id to find it there.
pub fn panicked(payload: Box<dyn Any + Send + 'static>) -> Response {
    let message = payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_owned());
    let trace_id = trace_id();
    let mut response = ApiError::internal().into_response();
    if let Ok(value) = HeaderValue::from_str(&trace_id) {
        response.headers_mut().insert(TRACE_ID_HEADER, value);
    }
    response.extensions_mut().insert(Panicked { trace_id, message });
    response
}

/// Cross-origin requests are blocked, as the C# server's `StrictNoCrossOrigin` policy: no origin is allowed, so no
/// answer carries `Access-Control-Allow-*` headers and a browser keeps it from the page. A preflight is answered 204
/// without them, as ASP.NET does.
pub async fn no_cross_origin(request: Request, next: Next) -> Response {
    let headers = request.headers();
    if request.method() == Method::OPTIONS
        && headers.contains_key(header::ORIGIN)
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return (StatusCode::NO_CONTENT, Body::empty()).into_response();
    }
    next.run(request).await
}

// A random GUID, as the C# server's.
fn trace_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("no random source");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_ids_are_guids() {
        let id = trace_id();
        let groups: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(groups, [8, 4, 4, 4, 12]);
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, trace_id());
    }
}
