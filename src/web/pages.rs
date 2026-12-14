//! Static pages/assets embedded in the binary (no build step, one binary).

use axum::{
    extract::Path,
    http::{StatusCode, header::CONTENT_TYPE},
    response::{Html, IntoResponse, Response},
};

const INDEX: &str = include_str!("static/index.html");
const LOGIN: &str = include_str!("static/login.html");
const APP_JS: &str = include_str!("static/app.js");
const STYLE: &str = include_str!("static/style.css");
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
    // Escape: today's callers pass constants, but interpolating a caller
    // string into HTML is a latent XSS footgun (#35).
    let body = LOGIN.replace(
        "</form>",
        &format!(
            "<p class=\"err\" role=\"alert\">{}</p></form>",
            html_escape(msg)
        ),
    );
    (StatusCode::UNAUTHORIZED, Html(body)).into_response()
}

/// Minimal HTML text escaping (attribute- and text-context safe).
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub(crate) async fn asset(Path(file): Path<String>) -> Response {
    let (data, ctype) = match file.as_str() {
        "app.js" => (APP_JS, "text/javascript"),
        "style.css" => (STYLE, "text/css"),
        "manifest.webmanifest" => (MANIFEST, "application/manifest+json"),
        "icon.svg" => (ICON, "image/svg+xml"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(CONTENT_TYPE, ctype)], data).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escape_covers_injection_chars() {
        assert_eq!(
            html_escape("<a href=\"x\"&y'>"),
            "&lt;a href=&quot;x&quot;&amp;y&#39;&gt;"
        );
        assert_eq!(html_escape("plain text"), "plain text");
    }

    #[tokio::test]
    async fn login_error_message_is_escaped() {
        // The msg lands inside a <p> in the login page: markup must not
        // survive (#35).
        let resp = login_failed_msg("<script>alert(1)</script>");
        let (parts, body) = resp.into_parts();
        assert_eq!(parts.status, StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
        let s = String::from_utf8_lossy(&bytes);
        assert!(s.contains("&lt;script&gt;"), "markup must be escaped: {s}");
        assert!(!s.contains("<script>"), "raw script must not survive");
    }
}
