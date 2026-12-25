//! The browser UIs served with the API docs: GraphiQL on the GraphQL
//! endpoint and the Scalar API reference on the REST base path. Their
//! scripts are served by rumble itself (`<page>/_assets/<file>`), so the
//! pages load nothing from a CDN. They come from the npm packages pinned in
//! the repository's package.json: natively `build.rs` compiles them in
//! (feature `ui`, on by default); the wasm host reads them from the package.

use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::http::HttpResponse;

/// Reads a UI file (gzipped) by name, e.g. `scalar.js`.
pub type Assets = Arc<dyn Fn(String) -> BoxFuture<'static, Option<Vec<u8>>> + Send + Sync>;

/// The files the pages use.
pub const FILES: [&str; 5] = ["graphiql.js", "graphiql.css", "react.js", "react-dom.js", "scalar.js"];

#[cfg(feature = "ui")]
pub(crate) fn embedded() -> Option<Assets> {
    fn bytes(name: &str) -> Option<&'static [u8]> {
        Some(match name {
            "graphiql.js" => include_bytes!(concat!(env!("OUT_DIR"), "/graphiql.js.gz")),
            "graphiql.css" => include_bytes!(concat!(env!("OUT_DIR"), "/graphiql.css.gz")),
            "react.js" => include_bytes!(concat!(env!("OUT_DIR"), "/react.js.gz")),
            "react-dom.js" => include_bytes!(concat!(env!("OUT_DIR"), "/react-dom.js.gz")),
            "scalar.js" => include_bytes!(concat!(env!("OUT_DIR"), "/scalar.js.gz")),
            _ => return None,
        })
    }

    Some(Arc::new(|name: String| {
        let found = bytes(&name).map(<[u8]>::to_vec);
        Box::pin(async move { found })
    }))
}

#[cfg(not(feature = "ui"))]
pub(crate) fn embedded() -> Option<Assets> {
    None
}

/// Answers `GET <page>/_assets/<name>`.
pub(crate) async fn serve(assets: &Assets, name: &str) -> HttpResponse {
    if !FILES.contains(&name) {
        return HttpResponse::new(404, "text/plain", "no such file".to_owned());
    }

    let Some(bytes) = assets(name.to_owned()).await else {
        return HttpResponse::new(404, "text/plain", "no such file".to_owned());
    };

    let ty = if name.ends_with(".css") { "text/css; charset=utf-8" } else { "text/javascript; charset=utf-8" };
    let mut res = HttpResponse::new(200, ty, String::new());
    res.body = crate::http::Body::Bytes(bytes);
    // every browser takes gzip
    res.headers.push(("content-encoding".into(), "gzip".into()));
    res.headers.push(("cache-control".into(), "public, max-age=86400".into()));
    res
}

/// The asset name of a request path, if it asks for one.
pub(crate) fn asset_name(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next()?;
    let (_, name) = path.rsplit_once("/_assets/")?;
    (!name.contains('/')).then_some(name)
}

/// The path of a request URL (which may be a full URL), without its query.
pub(crate) fn path_of(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or("/");
    match path.find("://") {
        Some(i) => path[i + 3..].find('/').map_or("/", |j| &path[i + 3 + j..]),
        None => path,
    }
}

/// The Content-Security-Policy of the pages: only this server's files (and
/// their inline setup), only requests to this server, never framed.
pub(crate) const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; worker-src 'self' blob:; frame-ancestors 'none'; \
base-uri 'none'; form-action 'self'; object-src 'none'";

/// GraphiQL for the endpoint at `path`.
pub(crate) fn graphiql(path: &str) -> String {
    let base = path.trim_end_matches('/');

    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>GraphiQL</title>
<link rel="stylesheet" href="{base}/_assets/graphiql.css" />
<style>body {{ margin: 0; height: 100vh; }} #graphiql {{ height: 100vh; }}</style>
</head>
<body>
<div id="graphiql"></div>
<script src="{base}/_assets/react.js"></script>
<script src="{base}/_assets/react-dom.js"></script>
<script src="{base}/_assets/graphiql.js"></script>
<script>
  const fetcher = GraphiQL.createFetcher({{ url: location.pathname }});
  ReactDOM.createRoot(document.getElementById("graphiql")).render(
    React.createElement(GraphiQL, {{ fetcher, defaultEditorToolbarOpen: true }}),
  );
</script>
</body>
</html>"##
    )
}

/// The Scalar API reference for the REST API under `base`.
pub(crate) fn explorer(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let spec = serde_json::to_string(&format!("{base}/openapi.json")).unwrap_or_default();

    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>API reference</title>
</head>
<body>
<div id="app"></div>
<script src="{base}/_assets/scalar.js"></script>
<script>
  // everything stays on this server: no telemetry, proxy or web fonts
  Scalar.createApiReference("#app", {{ url: {spec}, telemetry: false, proxyUrl: "", withDefaultFonts: false }});
</script>
</body>
</html>"##
    )
}

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serves_compiled_in_files() {
        let assets = embedded().unwrap();
        for name in FILES {
            let res = serve(&assets, name).await;
            assert_eq!(res.status, 200, "{name}");
        }

        assert_eq!(serve(&assets, "../Cargo.toml").await.status, 404);
        assert_eq!(asset_name("http://x/api/_assets/scalar.js?v=1"), Some("scalar.js"));
        assert!(!explorer("/api").contains("://") && !graphiql("/graphql").contains("://"));
    }
}
