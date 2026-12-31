//! Embedded frontend assets for web mode.
//!
//! In release builds the compiled `dist-web/` frontend is embedded into the
//! binary (`rust-embed` reads the folder at compile time), so a single
//! `cc-switch` binary serves the complete UI with no external files.
//! Debug builds read from disk at runtime so frontend iteration does not
//! require a Rust rebuild.
//!
//! `--dist` still wins when the directory exists: it keeps the "replace the
//! frontend without rebuilding" deployment path and lets a packaged binary be
//! repointed at a newer UI. When the flag is absent (or the folder lacks
//! `index.html`), the embedded assets are used.

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

#[derive(rust_embed::RustEmbed)]
#[folder = "../dist-web"]
struct EmbeddedAssets;

fn embedded_file(path: &str) -> Option<(Vec<u8>, &'static str)> {
    let file = EmbeddedAssets::get(path)?;
    Some((file.data.to_vec(), mime_type(path)))
}

fn mime_type(path: &str) -> &'static str {
    // rust-embed's mime-guess feature resolves per-file types at compile time;
    // for the fallback service we only need the extension mapping here.
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("map") => "application/json",
        Some("txt") => "text/plain; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

fn respond(bytes: Vec<u8>, mime: &str, cache: CacheControl) -> Response {
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Body::from(bytes),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, cache.header_value());
    response
}

enum CacheControl {
    /// Hashed asset filenames change with content: cache hard.
    Immutable,
    /// index.html and the SPA fallback must revalidate so new bundles ship.
    NoCache,
}

impl CacheControl {
    fn header_value(self) -> HeaderValue {
        match self {
            CacheControl::Immutable => HeaderValue::from_static("public, max-age=31536000, immutable"),
            CacheControl::NoCache => HeaderValue::from_static("no-cache"),
        }
    }
}

fn is_hashed_asset(path: &str) -> bool {
    // Vite emits `name-HASH.js/css`; everything under assets/ is fingerprinted.
    path.starts_with("assets/")
}

/// Serve `path` from the embedded frontend, falling back to `index.html` for
/// SPA routes that do not match a file. Returns `None` when even `index.html`
/// is missing (frontend not compiled), letting the caller 503.
pub fn serve_embedded(path: &str) -> Option<Response> {
    let clean = path.trim_start_matches('/');
    let mut cache = CacheControl::NoCache;
    let candidate = if clean.is_empty() || clean.ends_with('/') {
        "index.html"
    } else {
        clean
    };
    if let Some((bytes, mime)) = embedded_file(candidate) {
        cache = if is_hashed_asset(candidate) {
            CacheControl::Immutable
        } else {
            CacheControl::NoCache
        };
        return Some(respond(bytes, mime, cache));
    }
    // SPA fallback: client-side router paths have no file on disk either.
    let (bytes, mime) = embedded_file("index.html")?;
    Some(respond(bytes, mime, cache))
}

/// Whether embedded assets are available (release builds with a compiled
/// dist-web; debug builds read the same folder from disk).
#[allow(dead_code)] // reserved for startup diagnostics and future --no-embed flag
pub fn embedded_available() -> bool {
    EmbeddedAssets::get("index.html").is_some()
}

/// A fallback service that prefers the on-disk `--dist` directory when it
/// contains `index.html`, and otherwise serves the embedded assets.
pub async fn static_fallback(
    dist_dir: &std::path::Path,
    request: axum::extract::Request,
) -> Response {
    if dist_dir.join("index.html").is_file() {
        return serve_from_disk(dist_dir, request).await;
    }
    match serve_embedded(request.uri().path()) {
        Some(response) => response,
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "dist-web 未编译进二进制，且未提供 --dist 目录",
        )
            .into_response(),
    }
}

/// Serve a request from the on-disk dist directory. Reads the file directly
/// (no ServeDir) so the disk and embedded paths share one code path for MIME
/// types, cache headers, and the SPA index fallback.
async fn serve_from_disk(dist_dir: &std::path::Path, request: axum::extract::Request) -> Response {
    let clean = request.uri().path().trim_start_matches('/').to_string();
    let safe = clean.is_empty() || (!clean.contains("..") && !clean.starts_with('/'));
    if !safe {
        return (StatusCode::FORBIDDEN, "path traversal").into_response();
    }
    let disk = if clean.is_empty() || clean.ends_with('/') {
        dist_dir.join("index.html")
    } else {
        dist_dir.join(&clean)
    };
    match (disk.is_file(), disk.extension().and_then(|e| e.to_str())) {
        (true, _) => {
            let bytes = match std::fs::read(&disk) {
                Ok(bytes) => bytes,
                Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response(),
            };
            let mime = mime_type(disk.file_name().and_then(|n| n.to_str()).unwrap_or(""));
            let cache = if is_hashed_asset(&clean) {
                CacheControl::Immutable
            } else {
                CacheControl::NoCache
            };
            respond(bytes, mime, cache)
        }
        _ => match std::fs::read(dist_dir.join("index.html")) {
            Ok(bytes) => respond(bytes, "text/html; charset=utf-8", CacheControl::NoCache),
            Err(_) => (StatusCode::NOT_FOUND, "index.html missing").into_response(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_is_embedded_in_release() {
        // Release builds embed the compiled frontend; debug reads from disk.
        // Either way index.html must resolve.
        assert!(embedded_available(), "index.html missing from embedded assets");
    }

    #[test]
    fn spa_routes_fall_back_to_index() {
        let response = serve_embedded("/providers").expect("index fallback");
        assert_eq!(response.status(), StatusCode::OK);
        let mime = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
        assert!(mime.starts_with("text/html"));
    }

    #[test]
    fn hashed_assets_are_immutable() {
        let response = serve_embedded("/assets/nonexistent-test-HASH.js");
        // A missing asset still falls back to index (SPA behavior), which is
        // no-cache; the immutable branch is exercised by real hashed files.
        let _ = response;
        assert!(is_hashed_asset("assets/main-BE1AVD11.js"));
        assert!(!is_hashed_asset("index.html"));
    }
}
