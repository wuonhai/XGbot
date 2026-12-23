//! The web client uses the same public HTTP/SSE API as headless clients.
use axum::{http::header, routing::get, Router};

use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for (path, mime, body) in [
        ("/", "text/html", include_str!("../web/index.html")),
        (
            "/ui/style.css",
            "text/css",
            include_str!("../web/style.css"),
        ),
        (
            "/ui/app.mjs",
            "text/javascript",
            include_str!("../web/app.mjs"),
        ),
        (
            "/ui/view.mjs",
            "text/javascript",
            include_str!("../web/view.mjs"),
        ),
        (
            "/ui/dom.mjs",
            "text/javascript",
            include_str!("../web/dom.mjs"),
        ),
        (
            "/ui/tools.mjs",
            "text/javascript",
            include_str!("../web/tools.mjs"),
        ),
        (
            "/ui/timeline.mjs",
            "text/javascript",
            include_str!("../web/timeline.mjs"),
        ),
        (
            "/ui/events.mjs",
            "text/javascript",
            include_str!("../web/events.mjs"),
        ),
        (
            "/ui/demo.mjs",
            "text/javascript",
            include_str!("../web/demo.mjs"),
        ),
        (
            "/ui/mark.svg",
            "image/svg+xml",
            include_str!("../web/mark.svg"),
        ),
        (
            "/ui/ui/parser.mjs",
            "text/javascript",
            include_str!("../web/ui/parser.mjs"),
        ),
        (
            "/ui/ui/eval.mjs",
            "text/javascript",
            include_str!("../web/ui/eval.mjs"),
        ),
        (
            "/ui/ui/state.mjs",
            "text/javascript",
            include_str!("../web/ui/state.mjs"),
        ),
        (
            "/ui/ui/actions.mjs",
            "text/javascript",
            include_str!("../web/ui/actions.mjs"),
        ),
        (
            "/ui/ui/registry.mjs",
            "text/javascript",
            include_str!("../web/ui/registry.mjs"),
        ),
        (
            "/ui/ui/renderer.mjs",
            "text/javascript",
            include_str!("../web/ui/renderer.mjs"),
        ),
        (
            "/ui/ui/components/layout.mjs",
            "text/javascript",
            include_str!("../web/ui/components/layout.mjs"),
        ),
        (
            "/ui/ui/components/display.mjs",
            "text/javascript",
            include_str!("../web/ui/components/display.mjs"),
        ),
        (
            "/ui/ui/components/data.mjs",
            "text/javascript",
            include_str!("../web/ui/components/data.mjs"),
        ),
        (
            "/ui/ui/components/inputs.mjs",
            "text/javascript",
            include_str!("../web/ui/components/inputs.mjs"),
        ),
        (
            "/ui/ui/components/organize.mjs",
            "text/javascript",
            include_str!("../web/ui/components/organize.mjs"),
        ),
        (
            "/ui/ui/components/actions.mjs",
            "text/javascript",
            include_str!("../web/ui/components/actions.mjs"),
        ),
    ] {
        router = router.route(path, get(move || async move {
            ([
                (header::CONTENT_TYPE, format!("{mime}; charset=utf-8")),
                (header::CACHE_CONTROL, "no-cache".into()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
                (header::CONTENT_SECURITY_POLICY, "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'".into()),
            ], body)
        }));
    }
    router
}
