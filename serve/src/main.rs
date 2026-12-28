// src/main.rs
use std::path::PathBuf;

use warp::Filter;

/// Static files first, then a real 404 for missing `/assets/*`, then the SPA shell.
///
/// `warp::fs::dir` rejects when a file is missing, and the SPA fallback answers
/// that rejection with `index.html` and HTTP 200. That is correct for app routes
/// (`/mine`). It is not correct for `/assets/`: a CDN that caches hashed wasm for
/// a month will store that HTML under the wasm URL if an old instance is hit
/// during a deploy overlap.
fn routes(
    public_dir: PathBuf,
) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    let index_html = public_dir.join("index.html");

    // 1. Serve every file in /public exactly as-is, including existing /assets files.
    let static_files = warp::fs::dir(public_dir);

    // 2. GET/HEAD for a missing /assets/* file → HTTP 404 (plain text, not index.html).
    //    Other methods never reach a file lookup (`fs::dir` allows only GET and HEAD)
    //    and must keep falling through to the SPA shell, as they do today.
    let missing_asset = warp::path("assets")
        .and(warp::path::tail())
        .and(warp::get().or(warp::head()).unify())
        .map(|_tail: warp::path::Tail| {
            warp::reply::with_status("Not Found", warp::http::StatusCode::NOT_FOUND)
        });

    // 3. SPA fallback: any other unknown route → index.html (HTTP 200).
    let spa_fallback = warp::any().and(warp::fs::file(index_html));

    static_files.or(missing_asset).or(spa_fallback)
}

#[tokio::main]
async fn main() {
    let public_dir = PathBuf::from("../target/dx/ore-app/release/web/public");
    let routes = routes(public_dir.clone());

    println!("Ore Supply web UI → http://0.0.0.0:8080");
    println!(
        "Serving folder: {}",
        std::fs::canonicalize(&public_dir).unwrap().display()
    );

    // 4. Bind
    warp::serve(routes).run(([0, 0, 0, 0], 8080)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const INDEX_HTML: &str = "<!doctype html><title>spa</title>";
    const WASM_BYTES: &[u8] = b"\0asm-existing-wasm";

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct PublicDir(PathBuf);

    impl PublicDir {
        fn new() -> Self {
            let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("ore-serve-{nanos}-{n}"));
            fs::create_dir_all(dir.join("assets/nested")).unwrap();
            fs::write(dir.join("index.html"), INDEX_HTML).unwrap();
            fs::write(dir.join("assets/app.wasm"), WASM_BYTES).unwrap();
            fs::write(dir.join("assets/nested/icon.png"), b"png").unwrap();
            fs::write(dir.join("favicon.ico"), b"ico").unwrap();
            Self(dir)
        }
    }

    impl Drop for PublicDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn content_type(headers: &warp::http::HeaderMap) -> &str {
        headers
            .get(warp::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    #[tokio::test]
    async fn existing_asset_is_served_unchanged() {
        let dir = PublicDir::new();
        let direct = warp::fs::dir(dir.0.clone());
        let via = routes(dir.0.clone());

        for method in ["GET", "HEAD"] {
            for path in [
                "/assets/app.wasm",
                "/assets/nested/icon.png",
                "/favicon.ico",
            ] {
                let expected = warp::test::request()
                    .method(method)
                    .path(path)
                    .reply(&direct)
                    .await;
                let res = warp::test::request()
                    .method(method)
                    .path(path)
                    .reply(&via)
                    .await;
                assert_eq!(res.status(), expected.status(), "{method} {path}");
                assert_eq!(res.status(), 200, "{method} {path}");
                assert_eq!(res.body(), expected.body(), "{method} {path}");
                assert_eq!(
                    content_type(res.headers()),
                    content_type(expected.headers()),
                    "{method} {path}"
                );
            }
        }

        let filter = routes(dir.0.clone());
        let wasm = warp::test::request()
            .path("/assets/app.wasm")
            .reply(&filter)
            .await;
        assert_eq!(wasm.body().as_ref(), WASM_BYTES);
    }

    #[tokio::test]
    async fn missing_asset_is_404_not_index_html() {
        let dir = PublicDir::new();

        let filter = routes(dir.0.clone());
        for path in [
            "/assets/ore-app_bg-dxh-new-build.wasm",
            "/assets/ore-app_bg-dxh-new-build.wasm?v=1",
            "/assets/missing.js",
            "/assets/nested/missing.png",
            "/assets/",
            "/assets",
        ] {
            let res = warp::test::request().path(path).reply(&filter).await;
            assert_eq!(res.status(), 404, "{path}");
            assert_eq!(res.body().as_ref(), b"Not Found", "{path}");
            let ct = content_type(res.headers());
            assert!(!ct.contains("text/html"), "{path} content-type was {ct}");
            assert_ne!(res.body().as_ref(), INDEX_HTML.as_bytes(), "{path}");
        }

        let head = warp::test::request()
            .method("HEAD")
            .path("/assets/ore-app_bg-dxh-new-build.wasm")
            .reply(&filter)
            .await;
        assert_eq!(head.status(), 404);
    }

    #[tokio::test]
    async fn unknown_app_route_falls_back_to_index_html() {
        let dir = PublicDir::new();
        let index = warp::fs::file(dir.0.join("index.html"));

        let filter = routes(dir.0.clone());
        for path in [
            "/mine",
            "/explore/reserve",
            "/asset",
            "/assets-old/file.wasm",
            "/",
        ] {
            let expected = warp::test::request()
                .path("/index.html")
                .reply(&index)
                .await;
            // `/` is served by fs::dir as the directory index. Other paths use the fallback.
            // Both must be HTTP 200 with the SPA document.
            let res = warp::test::request().path(path).reply(&filter).await;
            assert_eq!(res.status(), 200, "{path}");
            assert_eq!(res.body(), expected.body(), "{path}");
            assert!(content_type(res.headers()).contains("text/html"), "{path}");
        }
    }

    #[tokio::test]
    async fn other_methods_still_fall_back_to_index_html() {
        let dir = PublicDir::new();
        let filter = routes(dir.0.clone());
        let index = warp::fs::file(dir.0.join("index.html"));
        let expected = warp::test::request().reply(&index).await;

        // fs::dir does not serve POST, so these stay on the SPA shell.
        for path in ["/mine", "/assets/missing.wasm", "/assets/app.wasm"] {
            let res = warp::test::request()
                .method("POST")
                .path(path)
                .reply(&filter)
                .await;
            assert_eq!(res.status(), 200, "{path}");
            assert_eq!(res.body(), expected.body(), "{path}");
        }
    }
}
