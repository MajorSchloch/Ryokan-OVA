//! Same-origin diagnostics for Library and Wanted in the browser's Network tab.
//! `ryokan` spans session validation through HTML response construction.
//! Body compression, proxy buffering and transfer happen after this boundary.

use axum::{extract::Request, http::Method, middleware::Next, response::Response};
use std::{cell::RefCell, fmt::Write};
use tokio::time::Instant;

tokio::task_local! {
    // One clock per request. Shared helpers called from other pages have no
    // scope, and background tasks do not inherit the request's measurements.
    static TIMING: RefCell<Timing>;
}

struct Timing {
    start: Instant,
    previous_ms: u128,
    phases: String,
}

impl Timing {
    fn mark(&mut self, phase: &'static str) {
        // Difference cumulative times so rounded phases still sum to the total.
        let now = self.start.elapsed().as_millis();
        let duration = now - self.previous_ms;
        self.previous_ms = now;
        write!(self.phases, ", {phase};dur={duration}").unwrap();
    }
}

/// Mark a completed phase on the request's critical path. For concurrent
/// work mark the join once, never add the individual futures' durations.
pub(super) fn mark(phase: &'static str) {
    let _ = TIMING.try_with(|timer| timer.borrow_mut().mark(phase));
}

pub async fn apply(req: Request, next: Next) -> Response {
    if req.method() != Method::GET
        || !matches!(req.uri().path(), "/" | "/library/table" | "/wanted")
    {
        return next.run(req).await;
    }
    let timer = RefCell::new(Timing {
        start: Instant::now(),
        previous_ms: 0,
        phases: String::new(),
    });
    TIMING
        .scope(timer, async {
            let mut response = next.run(req).await;
            TIMING.with(|timer| {
                let mut timer = timer.borrow_mut();
                // Auth and landing-view redirects can be 200 for HTMX. Neither
                // reaches a page's first mark. Never expose a login duration.
                if response.status().is_success() && !timer.phases.is_empty() {
                    timer.mark("render");
                    let value = format!("ryokan;dur={}{}", timer.previous_ms, timer.phases);
                    if let Ok(header) = value.parse() {
                        response.headers_mut().append("server-timing", header);
                    }
                }
            });
            response
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::{auth, library, security_headers, wanted};
    use crate::test_support::{in_memory_pool, logged_in_session, seed_series};
    use axum::{Router, body::Body, http::header, middleware, routing::get};
    use tower::ServiceExt;
    use tower_http::compression::CompressionLayer;

    async fn fixture() -> (Router, String) {
        let db = in_memory_pool().await;
        let (state, cookie) = logged_in_session(&db).await;
        seed_series(&db, 101, "Private title").await;
        let app = Router::new()
            .route("/", get(library::pages::index))
            .route("/library/table", get(library::table::page))
            .route("/wanted", get(wanted::page))
            .route(
                "/another",
                get(|| async {
                    mark("unrelated");
                    "ok"
                }),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                auth::require_auth,
            ))
            .layer(middleware::from_fn(apply))
            .layer(CompressionLayer::new().br(true))
            .layer(middleware::from_fn_with_state(
                security_headers::SecurityHeaders::from_env(),
                security_headers::apply,
            ))
            .with_state(state);
        (app, cookie)
    }

    async fn fetch(app: &Router, path: &str, cookie: &str, boosted: Option<bool>) -> Response {
        let mut req = Request::builder().uri(path).header(header::COOKIE, cookie);
        if let Some(boosted) = boosted {
            req = req.header("hx-request", "true");
            if boosted {
                req = req.header("hx-boosted", "true");
            }
        } else {
            req = req.header(header::ACCEPT_ENCODING, "br");
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn check(response: &Response, phases: &[&str]) {
        assert_eq!(response.status(), 200);
        let headers = response.headers();
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(!headers.contains_key("timing-allow-origin"));
        assert_eq!(headers.get_all("server-timing").iter().count(), 1);
        let mut metrics = headers["server-timing"]
            .to_str()
            .unwrap()
            .split(", ")
            .map(|part| {
                let (name, value) = part.split_once(";dur=").unwrap();
                (name, value.parse::<u128>().unwrap())
            });
        let (name, total) = metrics.next().unwrap();
        assert_eq!(name, "ryokan");
        let (labels, times): (Vec<_>, Vec<_>) = metrics.unzip();
        assert_eq!(labels, phases);
        assert_eq!(total, times.into_iter().sum::<u128>());
    }

    #[tokio::test]
    async fn concurrent_pages_keep_separate_timings_through_compression() {
        let (app, cookie) = fixture().await;
        let (posters, table, missing, cutoff) = tokio::join!(
            fetch(&app, "/?search=private&individual=0", &cookie, None),
            fetch(&app, "/library/table", &cookie, None),
            fetch(&app, "/wanted", &cookie, Some(true)),
            fetch(&app, "/wanted?tab=cutoff", &cookie, Some(false)),
        );
        let cards = [
            "setup",
            "catalog",
            "inventory",
            "summary",
            "cards",
            "recycle",
            "render",
        ];
        check(&posters, &cards);
        assert_eq!(posters.headers()[header::CONTENT_ENCODING], "br");
        assert_eq!(
            posters.headers().get_all(header::SET_COOKIE).iter().count(),
            2
        );
        check(
            &fetch(&app, "/?individual=1", &cookie, Some(true)).await,
            &cards,
        );
        check(
            &table,
            &["setup", "catalog", "inventory", "summary", "rows", "render"],
        );
        for (response, full_page) in [(missing, true), (cutoff, false)] {
            check(
                &response,
                &["setup", "catalog", "inventory", "recovery", "render"],
            );
            let body = axum::body::to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert_eq!(html.contains("id=\"wanted-page\""), full_page);
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test(start_paused = true)]
    async fn phases_measure_elapsed_time_up_to_the_response() {
        use tokio::time::{Duration, advance};
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    advance(Duration::from_millis(12)).await;
                    mark("setup");
                    advance(Duration::from_millis(7)).await;
                    "ok"
                }),
            )
            .layer(middleware::from_fn(apply));
        let response = fetch(&app, "/", "", None).await;
        assert_eq!(
            response.headers()["server-timing"],
            "ryokan;dur=19, setup;dur=12, render;dur=7"
        );
    }

    #[tokio::test]
    async fn no_timing_on_redirects_or_other_routes() {
        let (app, cookie) = fixture().await;
        let table = format!("{cookie}; library_view=table");
        for (path, session, hx) in [
            ("/wanted", "", None),
            ("/", "", Some(true)),
            ("/", table.as_str(), Some(true)),
        ] {
            let response = fetch(&app, path, session, hx).await;
            assert!(
                response.status().is_redirection()
                    || response.headers().contains_key("hx-redirect")
            );
            assert!(!response.headers().contains_key("server-timing"));
        }
        let other = fetch(&app, "/another", &cookie, None).await;
        assert_eq!(other.status(), 200);
        assert!(!other.headers().contains_key("server-timing"));
    }
}
