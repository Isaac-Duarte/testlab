//! The SvelteKit SPA (`web/build`), embedded with rust-embed. Release builds embed the files;
//! debug builds read them from disk. Unknown non-file paths fall back to `index.html` so
//! client-side routes work.

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../web/build"]
#[allow_missing = true]
struct Assets;

const NOT_BUILT: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Testlab</title>
<style>body{font-family:system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem;color:#222}
code{background:#eee;padding:.1rem .3rem;border-radius:4px}</style></head>
<body><h1>Testlab</h1>
<p>UI not built yet: run <code>npm run build</code> in <code>web/</code>, then rebuild labd.</p>
<p>The API is up: try <a href="/api/me">/api/me</a> or <a href="/api/openapi.json">/api/openapi.json</a>.</p>
</body></html>"#;

pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if let Some(resp) = file(path) {
        return resp;
    }
    // Paths that look like files (have an extension) are real 404s; others are SPA routes.
    let last = path.rsplit('/').next().unwrap_or("");
    if last.contains('.') && path != "index.html" {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    file("index.html").unwrap_or_else(|| {
        let mut r = Html(NOT_BUILT).into_response();
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        r
    })
}

fn file(path: &str) -> Option<Response> {
    let f = Assets::get(path)?;
    // index.html, version.json etc. must be revalidated so deploys show up.
    Some(respond(path, f, path.starts_with("_app/immutable/")))
}

/// An embedded file as a response: content type from the name, an ETag from its hash, and
/// either a year of caching (`immutable`: the name has a content hash) or `no-cache`. Shared
/// with the docs (`docs.rs`).
pub(crate) fn respond(path: &str, f: rust_embed::EmbeddedFile, immutable: bool) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let cache = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut r = (
        [
            (header::CONTENT_TYPE, mime.as_ref().to_owned()),
            (header::CACHE_CONTROL, cache.to_owned()),
        ],
        f.data.into_owned(),
    )
        .into_response();
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{}\"", hex(&f.metadata.sha256_hash()[..8])))
    {
        r.headers_mut().insert(header::ETAG, etag);
    }
    r
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
