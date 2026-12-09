//! The documentation site (Astro Starlight, `docs-site/dist`), served under `/docs/`.
//!
//! Embedded with rust-embed like the SPA (`spa.rs`): release builds carry the files, so the
//! docs always match the binary and there's nothing to install or configure; debug builds
//! read them from disk. Without a docs build (no Node on the machine that built labd),
//! `/docs/` explains how to build it and everything else under `/docs/` is a 404.
//!
//! Starlight builds one `index.html` per folder (`/docs/machines/console/`), with
//! `trailingSlash: 'always'`: a path without the slash is redirected to it, so relative
//! links in the pages resolve the same way Astro generated them.

use axum::extract::Path;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../docs-site/dist"]
#[allow_missing = true]
struct Docs;

const NOT_BUILT: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Testlab docs</title>
<style>body{font-family:system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem;color:#222}
code{background:#eee;padding:.1rem .3rem;border-radius:4px}</style></head>
<body><h1>Testlab docs</h1>
<p>The docs weren't built into this labd: run <code>npm ci &amp;&amp; npm run build</code> in
<code>docs-site/</code>, then rebuild labd (<code>deploy/install.sh</code> does both).</p>
<p><a href="/">Back to Testlab</a></p>
</body></html>"#;

/// `/docs` → `/docs/`.
pub async fn redirect_root() -> Redirect {
    Redirect::permanent("/docs/")
}

/// `/docs/`: the docs home.
pub async fn index() -> Response {
    file("index.html").unwrap_or_else(|| {
        let mut r = Html(NOT_BUILT).into_response();
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        r
    })
}

/// `/docs/{*path}`.
pub async fn serve(Path(path): Path<String>) -> Response {
    let path = path.trim_start_matches('/');
    if path.is_empty() {
        return index().await;
    }
    if path.split('/').any(|seg| seg == "..") {
        return not_found();
    }
    if let Some(dir) = path.strip_suffix('/') {
        return file(&format!("{dir}/index.html")).unwrap_or_else(not_found);
    }
    if let Some(r) = file(path) {
        return r;
    }
    // A page asked for without its trailing slash.
    if Docs::get(&format!("{path}/index.html")).is_some() {
        return Redirect::permanent(&format!("/docs/{path}/")).into_response();
    }
    not_found()
}

/// Starlight's own 404 page when there is one, with a 404 status.
fn not_found() -> Response {
    match file("404.html") {
        Some(mut r) => {
            *r.status_mut() = StatusCode::NOT_FOUND;
            r
        }
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

fn file(path: &str) -> Option<Response> {
    let f = Docs::get(path)?;
    // Astro's bundles have content hashes in their names; pages and the search index don't.
    let immutable = path.starts_with("_astro/");
    Some(crate::spa::respond(path, f, immutable))
}
