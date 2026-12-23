//! Router-level per-client-IP rate limiting — a Rust port of Go's
//! `globalRateLimitMiddleware`/`globalRateAllow`
//! (`internal/api/middleware.go`, #119). Distinct from
//! [`crate::rate_limit::RateLimiter`]'s existing per-*subject* buckets
//! (#118, `registryQueryAllow`/`analyticsQueryAllow`): this wraps the
//! *entire* router, keyed by client IP rather than an authenticated
//! subject, so it gates every request regardless of auth outcome —
//! including `job_handlers`/`workflow_handlers`, which have no
//! per-subject limiter of their own and rely on this one in Go as their
//! only protection.
//!
//! Composed once around the whole app router via `axum::middleware::from_fn`
//! in `helion-coordinator`'s `main.rs`, the same pattern as
//! [`crate::mtls::enforce_client_cert_tier`] — see that module's doc
//! comment for why this isn't threaded through `AuthState` instead.
//! Requires the router to be served via
//! `Router::into_make_service_with_connect_info::<SocketAddr>()` (both the
//! plaintext `axum::serve` and TLS `axum_server` listeners) so
//! [`ConnectInfo`] is present on every request's extensions.
//!
//! Go's `webauthnLoginRateLimitMiddleware` (a second, stricter per-IP
//! limiter scoped to the WebAuthn login ceremony) is a distinct, narrower
//! gate the original issue flagged as "worth doing alongside" but not
//! required by it — left as a follow-up rather than folded in here.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::rate_limit::RateLimiter;

/// Sized off Go's "1000 req / 15 min" target (~1.1 req/s sustained);
/// burst is generous because the limiter is keyed per client IP, so a
/// single legitimate operator's whole browser session (dashboard polling
/// and parallel widget loads) shares one bucket. Mirrors Go's
/// `globalRate`/`globalBurst`.
pub const GLOBAL_RATE: f64 = 2.0;
pub const GLOBAL_BURST: f64 = 200.0;

/// `axum::middleware::from_fn`-compatible check: rejects with 429 once the
/// calling IP exceeds `limiter`'s bucket, otherwise forwards the request
/// unchanged. Missing `ConnectInfo` (a router not served with
/// `into_make_service_with_connect_info`) fails open rather than panicking
/// — same "don't crash the server over a rate-limit bookkeeping gap" call
/// as Go's `clientIP` falling back to the raw `RemoteAddr` on a parse
/// failure, but logged since it means the limiter isn't actually applying.
pub async fn global_rate_limit(limiter: &RateLimiter, req: Request, next: Next) -> Response {
    match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) if !limiter.allow(&addr.ip().to_string()) => {
            (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response()
        }
        Some(_) => next.run(req).await,
        None => {
            // #164 — loud on purpose: this means the whole-router DoS
            // backstop is silently inert (e.g. a listener regressed back
            // to plain `into_make_service()`), not a per-request hiccup.
            tracing::error!("global_rate_limit: no ConnectInfo on request — router not served with connect info; limiter not applied");
            next.run(req).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    async fn handler() -> &'static str {
        "ok"
    }

    fn app_with_limiter(limiter: &'static RateLimiter) -> Router {
        Router::new()
            .route("/", get(handler))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| async move {
                    global_rate_limit(limiter, req, next).await
                },
            ))
    }

    fn request_from(ip: &str) -> Request<Body> {
        let mut req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let addr: SocketAddr = format!("{ip}:12345").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        req
    }

    #[tokio::test]
    async fn allows_requests_within_burst() {
        let limiter: &'static RateLimiter = Box::leak(Box::new(RateLimiter::new(1.0, 3.0)));
        let app = app_with_limiter(limiter);
        for _ in 0..3 {
            let res = app.clone().oneshot(request_from("10.0.0.1")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn rejects_once_burst_exhausted() {
        let limiter: &'static RateLimiter = Box::leak(Box::new(RateLimiter::new(1.0, 1.0)));
        let app = app_with_limiter(limiter);
        let first = app.clone().oneshot(request_from("10.0.0.2")).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let second = app.clone().oneshot(request_from("10.0.0.2")).await.unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn different_ips_have_independent_buckets() {
        let limiter: &'static RateLimiter = Box::leak(Box::new(RateLimiter::new(1.0, 1.0)));
        let app = app_with_limiter(limiter);
        let a = app.clone().oneshot(request_from("10.0.0.3")).await.unwrap();
        assert_eq!(a.status(), StatusCode::OK);
        let b = app.clone().oneshot(request_from("10.0.0.4")).await.unwrap();
        assert_eq!(b.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_connect_info_fails_open() {
        let limiter: &'static RateLimiter = Box::leak(Box::new(RateLimiter::new(1.0, 1.0)));
        let app = app_with_limiter(limiter);
        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    /// #164 — a regression guard for the actual failure mode the issue
    /// flags: a future refactor of `helion-coordinator`'s listener setup
    /// reverting `into_make_service_with_connect_info::<SocketAddr>()` back
    /// to plain `into_make_service()`. Unlike the `oneshot`-based tests
    /// above (which insert `ConnectInfo` by hand and only exercise the
    /// middleware's own logic), this binds a real `TcpListener` and serves
    /// through `axum::serve` + `into_make_service_with_connect_info`, the
    /// exact wiring `main.rs` uses for both its plaintext and TLS
    /// listeners — so it fails loudly (burst never exhausts, no 429) if
    /// that wiring ever regresses.
    #[tokio::test]
    async fn real_listener_propagates_connect_info() {
        let limiter: &'static RateLimiter = Box::leak(Box::new(RateLimiter::new(0.001, 1.0)));
        let app = Router::new()
            .route("/", get(handler))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| async move {
                    global_rate_limit(limiter, req, next).await
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let first = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let second = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(second.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    }
}
