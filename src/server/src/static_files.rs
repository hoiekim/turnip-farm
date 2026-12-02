//! Serving the built web client, a port of `serveClientFile` in
//! `src/app.ts`: a `GET` for a non-API, non-auth path serves a file from the
//! client directory, with an SPA fallback to `index.html` when built, else
//! 404. `/api/*` and `/auth/*` never fall through to the client (the router
//! enforces that before calling here).
//!
//! Pinned Bun behaviour (conformance/README.md): Bun normalizes `..` and
//! `%2e%2e` segments in the request target before the handler sees them, so
//! `/../package.json` answers like `/package.json` (the SPA shell).
//! Encoded-slash (`/..%2f…`) and NUL (`/..%00…`) escapes DO reach the
//! handler and answer 404. The router (`server::normalize_path`) does the
//! first normalization; this module does the second half: it fully
//! percent-decodes the path (so `%2f` becomes a real slash, which can then
//! only escape the client directory and 404) and rejects NUL bytes.

use std::path::{Component, Path, PathBuf};

use bytes::Bytes;
use hyper::Response;

use crate::errors::{Body, full};

/// The content type for a client file, the way `Bun.file(path).type`
/// detects it from the extension.
pub fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html;charset=utf-8",
        Some("js" | "mjs") => "text/javascript;charset=utf-8",
        Some("css") => "text/css;charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt") => "text/plain;charset=utf-8",
        Some("xml") => "application/xml",
        _ => "application/octet-stream",
    }
}

/// Every `%` in `path` starts a two-hex-digit escape.
fn valid_percent_escapes(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|meta| meta.is_file())
}

async fn file_response(path: &Path) -> Option<Response<Body>> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let mut response = Response::new(full(Bytes::from(bytes)));
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static(content_type_for(path)),
    );
    Some(response)
}

/// Serves one file from the built client, or the SPA shell, or `None`
/// (the caller answers 404). `normalized_path` is the router-normalized
/// request path, still percent-encoded.
pub async fn serve_client_file(client_dir: &Path, normalized_path: &str) -> Option<Response<Body>> {
    // `decodeURIComponent` throws on a malformed escape (`%zz`, `%2`) and
    // on invalid UTF-8, so either 404s here too.
    if !valid_percent_escapes(normalized_path) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(normalized_path)
        .decode_utf8()
        .ok()?;
    if decoded.contains('\0') {
        return None;
    }
    let base = client_dir;
    let relative = if decoded == "/" { "index.html" } else { decoded.strip_prefix('/').unwrap_or(&decoded) };
    // Resolve lexically, refusing to escape the client directory: a
    // decoded `..` (from `%2f`) can only pop back to the base, never past it.
    let mut candidate = PathBuf::from(base);
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => candidate.push(part),
            Component::ParentDir => {
                if !candidate.pop() || candidate.as_os_str().is_empty() {
                    return None;
                }
                if !candidate.starts_with(base) {
                    return None;
                }
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    if is_file(&candidate).await {
        return file_response(&candidate).await;
    }
    // SPA fallback: unknown paths serve the shell so client-side routes load.
    let index = base.join("index.html");
    if index != candidate && is_file(&index).await {
        return file_response(&index).await;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn body_text(response: Response<Body>) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// A client directory with an index and one asset.
    async fn client_dir() -> TempDir {
        // (Implemented with std::env::temp_dir to avoid a dev-dependency.)
        let dir = std::env::temp_dir().join(format!(
            "turnip-farm-static-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(dir.join("assets")).await.unwrap();
        tokio::fs::write(dir.join("index.html"), "<!DOCTYPE html><div id=\"root\">").await.unwrap();
        tokio::fs::write(dir.join("assets").join("app.js"), "console.log(1);").await.unwrap();
        TempDir(dir)
    }

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    #[tokio::test]
    async fn serves_index_and_files_with_detected_types() {
        let dir = client_dir().await;
        let index = serve_client_file(&dir, "/").await.unwrap();
        assert_eq!(
            index.headers().get(http::header::CONTENT_TYPE).unwrap(),
            "text/html;charset=utf-8"
        );
        assert!(body_text(index).await.contains("<div id=\"root\">"));

        let asset = serve_client_file(&dir, "/assets/app.js").await.unwrap();
        assert_eq!(
            asset.headers().get(http::header::CONTENT_TYPE).unwrap(),
            "text/javascript;charset=utf-8"
        );
    }

    #[tokio::test]
    async fn unknown_paths_fall_back_to_the_spa_shell() {
        let dir = client_dir().await;
        let shell = serve_client_file(&dir, "/admin").await.unwrap();
        assert_eq!(shell.status(), 200);
        assert!(body_text(shell).await.contains("<div id=\"root\">"));
        // The normalized form of the dot-segment escape answers the same way.
        let escaped = serve_client_file(&dir, "/package.json").await.unwrap();
        assert_eq!(escaped.status(), 200);
    }

    #[tokio::test]
    async fn encoded_slash_and_nul_escapes_answer_none() {
        let dir = client_dir().await;
        // `%2f` decodes to a real slash, so `..` escapes the client dir.
        assert!(serve_client_file(&dir, "/..%2fpackage.json").await.is_none());
        assert!(serve_client_file(&dir, "/..%2f..%2fpackage.json").await.is_none());
        // A NUL byte never reaches a file.
        assert!(serve_client_file(&dir, "/..%00/package.json").await.is_none());
        // A bad percent escape is not decodable, so it 404s too.
        assert!(serve_client_file(&dir, "/%zz").await.is_none());
    }

    #[tokio::test]
    async fn no_client_build_means_no_file() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-farm-static-empty-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        assert!(serve_client_file(&dir, "/").await.is_none());
        assert!(serve_client_file(&dir, "/admin").await.is_none());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn content_types() {
        assert_eq!(content_type_for(Path::new("index.html")), "text/html;charset=utf-8");
        assert_eq!(content_type_for(Path::new("app.js")), "text/javascript;charset=utf-8");
        assert_eq!(content_type_for(Path::new("app.css")), "text/css;charset=utf-8");
        assert_eq!(content_type_for(Path::new("data.json")), "application/json");
        assert_eq!(content_type_for(Path::new("icon.png")), "image/png");
        assert_eq!(content_type_for(Path::new("font.woff2")), "font/woff2");
        assert_eq!(content_type_for(Path::new("blob.bin")), "application/octet-stream");
    }
}
