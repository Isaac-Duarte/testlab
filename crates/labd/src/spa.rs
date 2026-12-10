//! The SvelteKit SPA (`web/build`), embedded with rust-embed. Release builds embed the files;
//! debug builds read them from disk. Unknown non-file paths fall back to `index.html` so
//! client-side routes work.

use std::sync::OnceLock;

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use rust_embed::RustEmbed;
use sha2::{Digest, Sha256};

#[derive(RustEmbed)]
#[folder = "../../web/build"]
#[allow_missing = true]
struct Assets;

static INDEX_SCRIPT_HASHES: OnceLock<Vec<String>> = OnceLock::new();

/// SHA-256 CSP source expressions (`'sha256-...'`) for every inline `<script>` tag in the
/// embedded `web/build/index.html`, computed once at startup.
pub(crate) fn index_inline_script_hashes() -> &'static [String] {
    INDEX_SCRIPT_HASHES.get_or_init(|| {
        let Some(f) = Assets::get("index.html") else {
            return Vec::new();
        };
        let Ok(html) = std::str::from_utf8(f.data.as_ref()) else {
            return Vec::new();
        };
        extract_inline_script_hashes(html)
    })
}

/// Parse all inline `<script>...</script>` blocks (ignoring `<script src="...">`) in `html`
/// and return their `'sha256-<base64>'` CSP hashes in document order.
pub(crate) fn extract_inline_script_hashes(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut hashes = Vec::new();
    let mut pos = 0;

    while let Some(rel_start) = lower[pos..].find("<script") {
        let tag_start = pos + rel_start;
        let after_name = tag_start + "<script".len();
        // Ensure `<script` is followed by whitespace, `>`, or `/` (not e.g. `<scripting>`).
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')) {
            pos = after_name;
            continue;
        }
        let Some(rel_tag_end) = lower[after_name..].find('>') else {
            break;
        };
        let body_start = after_name + rel_tag_end + 1;
        let attrs = &lower[after_name..body_start - 1];
        let Some(rel_close) = lower[body_start..].find("</script") else {
            break;
        };
        let body_end = body_start + rel_close;
        let close_gt = lower[body_end..]
            .find('>')
            .map_or(html.len(), |i| body_end + i + 1);

        // Skip external `<script src="...">` tags; only hash inline script bodies.
        if !has_src_attribute(attrs) {
            let body = &html[body_start..body_end];
            if !body.is_empty() {
                let digest = Sha256::digest(body.as_bytes());
                hashes.push(format!("'sha256-{}'", B64.encode(digest)));
            }
        }
        pos = close_gt;
    }

    hashes
}

fn has_src_attribute(lower_attrs: &str) -> bool {
    let bytes = lower_attrs.as_bytes();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"src" {
            let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let mut j = i + 3;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if before_ok && bytes.get(j) == Some(&b'=') {
                return true;
            }
        }
        i += 1;
    }
    false
}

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
    if let Ok(etag) = HeaderValue::from_str(&format!(
        "\"{}\"",
        hex::encode(&f.metadata.sha256_hash()[..8])
    )) {
        r.headers_mut().insert(header::ETAG, etag);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_inline_script_hashes_skips_external_and_hashes_inline() {
        let html = r#"<!doctype html><html><head>
            <script src="/theme-init.js"></script>
            <script type="module" src="/app.js"></script>
        </head><body>
            <script>console.log("hi");</script>
        </body></html>"#;
        let hashes = extract_inline_script_hashes(html);
        assert_eq!(hashes.len(), 1);
        let expected = format!(
            "'sha256-{}'",
            B64.encode(Sha256::digest(br#"console.log("hi");"#))
        );
        assert_eq!(hashes[0], expected);
    }
}
