//! Static pages/assets embedded in the binary (no build step, one binary).

use axum::{
    extract::Path,
    http::{header::CONTENT_TYPE, StatusCode},
    response::{Html, IntoResponse, Response},
};

const INDEX: &str = include_str!("static/index.html");
const LOGIN: &str = include_str!("static/login.html");
const APP_JS: &str = include_str!("static/app.js");
const STYLE: &str = include_str!("static/style.css");
const HTMX: &str = include_str!("static/htmx.min.js");
const MANIFEST: &str = include_str!("static/manifest.webmanifest");
const ICON: &str = include_str!("static/icon.svg");

pub(crate) async fn index() -> Html<&'static str> {
    Html(INDEX)
}

pub(crate) async fn login() -> Html<&'static str> {
    Html(LOGIN)
}

pub(crate) fn login_failed() -> Response {
    login_failed_msg("wrong password")
}

pub(crate) fn login_failed_msg(msg: &str) -> Response {
    let body = LOGIN.replace(
        "</form>",
        &format!("<p class=\"err\" role=\"alert\">{msg}</p></form>"),
    );
    (StatusCode::UNAUTHORIZED, Html(body)).into_response()
}

pub(crate) async fn asset(Path(file): Path<String>) -> Response {
    let (data, ctype) = match file.as_str() {
        "app.js" => (APP_JS, "text/javascript"),
        "style.css" => (STYLE, "text/css"),
        "htmx.min.js" => (HTMX, "text/javascript"),
        "manifest.webmanifest" => (MANIFEST, "application/manifest+json"),
        "icon.svg" => (ICON, "image/svg+xml"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(CONTENT_TYPE, ctype)], data).into_response()
}
