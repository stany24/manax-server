//! The files the pages load, embedded in the binary: the stylesheet, the reader's and the live updates' scripts and the vendored htmx (its licence is
//! `static/htmx-LICENSE`). They are served under a path that carries a version taken from their content, so a browser
//! may keep them for good and a new build is fetched anew.

use std::sync::OnceLock;

use axum::extract::Path;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

struct Asset {
    name: &'static str,
    content_type: &'static str,
    bytes: &'static [u8],
}

const CSS: &str = "app.css";
const HTMX: &str = "htmx-2.0.11.min.js";
const READER: &str = "reader.js";
const LIVE: &str = "live.js";

const ASSETS: [Asset; 4] = [
    Asset {
        name: CSS,
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("static/app.css"),
    },
    Asset {
        name: HTMX,
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("static/htmx-2.0.11.min.js"),
    },
    Asset {
        name: READER,
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("static/reader.js"),
    },
    Asset {
        name: LIVE,
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("static/live.js"),
    },
];

/// The first characters of a digest of every asset.
fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let mut digest = Sha256::new();
        for asset in &ASSETS {
            digest.update(asset.name.as_bytes());
            digest.update(asset.bytes);
        }
        digest
            .finalize()
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

fn url(name: &str) -> String {
    format!("/web/static/{}/{name}", version())
}

/// Where the stylesheet, htmx and the scripts are served.
pub struct Urls {
    pub css: String,
    pub htmx: String,
    pub reader: String,
    pub live: String,
}

pub fn urls() -> &'static Urls {
    static URLS: OnceLock<Urls> = OnceLock::new();
    URLS.get_or_init(|| Urls {
        css: url(CSS),
        htmx: url(HTMX),
        reader: url(READER),
        live: url(LIVE),
    })
}

pub async fn serve(Path((requested, name)): Path<(String, String)>) -> Response {
    let Some(asset) = ASSETS
        .iter()
        .find(|asset| asset.name == name)
        .filter(|_| requested == version())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        asset.bytes,
    )
        .into_response()
}
