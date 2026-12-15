//! Checks a request must pass before dav-server sees it, and what they need to read from
//! it: the login, the path and destination, the effect of the method, the upload length.

use std::net::SocketAddr;

use dav_server::body::Body;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use tracing::warn;

use super::Ctx;
use super::response::{busy_response, text_response};
use crate::brand;
use crate::repo::ForeignState;

/// What a request method does to the tree, decided once per request. Each kind includes
/// the ones before it: an upload adds data, and adding data is a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Effect {
    /// Reads, listings, OPTIONS, UNLOCK and anything dav-server refuses on its own.
    Read,
    /// Changes the tree or its locks, so it waits while a person has git state in `.git`.
    Change,
    /// Can make the repository bigger, so it is refused while the disk is too full.
    AddData,
    /// Sends a file body (PUT, PATCH): size limit and declared length apply.
    Upload,
}

impl Effect {
    pub(super) fn of(method: &Method) -> Effect {
        match method.as_str() {
            "PUT" | "PATCH" => Effect::Upload,
            "COPY" | "MKCOL" => Effect::AddData,
            "DELETE" | "MOVE" | "PROPPATCH" | "LOCK" => Effect::Change,
            _ => Effect::Read,
        }
    }

    pub(super) fn changes(self) -> bool {
        self >= Effect::Change
    }

    pub(super) fn adds_data(self) -> bool {
        self >= Effect::AddData
    }

    pub(super) fn is_upload(self) -> bool {
        self == Effect::Upload
    }
}

/// The body length an upload declares, read the way dav-server reads it: `Content-Length`,
/// or else `X-Expected-Entity-Length` (macOS Finder sends it with a chunked body).
fn declared_length(req: &Request<Incoming>) -> Option<u64> {
    let number = |name: header::HeaderName| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    if req.headers().contains_key(header::CONTENT_LENGTH) {
        number(header::CONTENT_LENGTH)
    } else {
        number(header::HeaderName::from_static("x-expected-entity-length"))
    }
}

/// Request path, percent-decoded, is valid UTF-8. Works on bytes: the raw path may hold
/// non-ASCII characters, and slicing the `&str` could cut one in half.
fn path_is_utf8(path: &str) -> bool {
    std::str::from_utf8(&percent_decode(path.as_bytes())).is_ok()
}

/// A request path or Destination as dav-server resolves it: query cut off, segments
/// percent-decoded, and empty, `.` and `..` segments resolved. `None` where dav-server
/// refuses the path itself.
fn dav_segments(path: &str) -> Option<Vec<Vec<u8>>> {
    if !path.starts_with('/') || path.bytes().any(|b| !(32..=126).contains(&b)) {
        return None;
    }
    let path = match path.find(['?', '#']) {
        Some(i) if path.as_bytes()[i] == b'#' => return None,
        Some(i) => &path[..i],
        None => path,
    };
    let mut segments = Vec::new();
    for raw in path.split('/') {
        let segment = percent_decode(raw.as_bytes());
        match segment.as_slice() {
            b"" | b"." => {}
            b".." => {
                segments.pop()?;
            }
            s if s.contains(&0) || s.contains(&b'/') => return None,
            _ => segments.push(segment),
        }
    }
    Some(segments)
}

fn percent_decode(raw: &[u8]) -> Vec<u8> {
    let hex = |b: u8| (b as char).to_digit(16);
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                raw.get(i + 1).and_then(|&b| hex(b)),
                raw.get(i + 2).and_then(|&b| hex(b)),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

/// The path part of a Destination header, read the way dav-server reads it.
fn destination_path(value: &str) -> Option<String> {
    if value.starts_with('/') {
        return Some(value.to_string());
    }
    value.parse::<url::Url>().ok().map(|u| u.path().to_string())
}

/// dav-server deletes an existing COPY or MOVE destination before it asks the filesystem
/// to copy or move, and empties a folder before it removes the folder, so the
/// filesystem's own refusal to touch the root comes too late: the tree is gone by then.
/// Refuse here instead: deleting the root, and a COPY or MOVE whose source and
/// destination overlap (the same path, the root, or one inside the other).
fn refuse_overlap(req: &Request<Incoming>) -> Option<Response<Body>> {
    let method = req.method().as_str();
    if !matches!(method, "DELETE" | "COPY" | "MOVE") {
        return None;
    }
    let bad_path = || text_response(StatusCode::BAD_REQUEST, "the path is not valid\n");
    let Some(source) = dav_segments(req.uri().path()) else {
        return Some(bad_path());
    };
    if method == "DELETE" {
        return source
            .is_empty()
            .then(|| text_response(StatusCode::FORBIDDEN, "the root folder cannot be deleted\n"));
    }
    // A missing Destination is dav-server's to refuse (400).
    let value = req.headers().get("destination")?;
    let Some(dest) = value
        .to_str()
        .ok()
        .and_then(destination_path)
        .and_then(|p| dav_segments(&p))
    else {
        return Some(text_response(
            StatusCode::BAD_REQUEST,
            "the Destination header is not valid\n",
        ));
    };
    let overlap = source.starts_with(&dest) || dest.starts_with(&source);
    overlap.then(|| {
        text_response(
            StatusCode::FORBIDDEN,
            "the source and the destination overlap\n",
        )
    })
}

/// dav-server deletes a folder one visible entry at a time and removes the folder last. A
/// folder that holds entries WebDAV never shows (a symlink or a `.git` lookalike, which only
/// a person can put there) cannot be removed at the end, so the request would fail after
/// everything else in it had been deleted and committed. Refuse such a DELETE before it
/// starts, and a COPY or MOVE that would first delete such a folder as its destination.
async fn refuse_hidden_entries(ctx: &Ctx, req: &Request<Incoming>) -> Option<Response<Body>> {
    let path = match req.method().as_str() {
        "DELETE" => req.uri().path().to_string(),
        "COPY" | "MOVE" => {
            let overwrite = req.headers().get("overwrite").map(|v| v.as_bytes());
            if overwrite.is_some_and(|v| v.eq_ignore_ascii_case(b"F")) {
                return None;
            }
            destination_path(req.headers().get("destination")?.to_str().ok()?)?
        }
        _ => return None,
    };
    let segments = dav_segments(&path)?;
    let root = ctx.repo.workdir().to_path_buf();
    let hidden = tokio::task::spawn_blocking(move || {
        use std::os::unix::ffi::OsStrExt;
        let mut dir = root;
        for segment in &segments {
            dir.push(std::ffi::OsStr::from_bytes(segment));
            // a symlink on the way is refused by the filesystem anyway; do not walk it
            match std::fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => {}
                _ => return false,
            }
        }
        crate::davfs::holds_hidden_entries(&dir)
    })
    .await
    .unwrap_or(false);
    hidden.then(|| {
        text_response(
            StatusCode::FORBIDDEN,
            "the folder holds a symlink or a .git lookalike, which WebDAV cannot remove; remove it on the server first\n",
        )
    })
}

/// A 401 unless the request carries the right login. A wrong one is logged and delayed.
pub(super) async fn refuse_unauthenticated(
    ctx: &Ctx,
    peer: SocketAddr,
    req: &Request<Incoming>,
) -> Option<Response<Body>> {
    let authorization = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if ctx.auth.check(authorization).await {
        return None;
    }
    if authorization.is_some() {
        // Never log what was typed: a password may have landed in the username field.
        warn!(%peer, "failed login");
        if !ctx.failed_login_delay.is_zero() {
            tokio::time::sleep(ctx.failed_login_delay).await;
        }
    }
    let mut res = text_response(StatusCode::UNAUTHORIZED, "authentication required\n");
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&format!("Basic realm=\"{}\"", brand::NAME))
            .expect("realm is a valid header value"),
    );
    Some(res)
}

/// The checks that can refuse a request before dav-server sees it.
pub(super) async fn refuse_before_serving(
    ctx: &Ctx,
    req: &Request<Incoming>,
) -> Option<Response<Body>> {
    if !path_is_utf8(req.uri().path()) {
        return Some(text_response(
            StatusCode::BAD_REQUEST,
            "path is not valid UTF-8\n",
        ));
    }
    if let Some(refused) = refuse_overlap(req) {
        return Some(refused);
    }
    let effect = Effect::of(req.method());
    if effect.changes() {
        let foreign = ctx.repo.foreign_state();
        ctx.status.set_foreign_state(foreign);
        if foreign != ForeignState::None {
            return Some(busy_response(
                "the repository is being worked on; try again shortly\n",
            ));
        }
        if let Some(refused) = refuse_hidden_entries(ctx, req).await {
            return Some(refused);
        }
    }
    if effect.adds_data()
        && let Err(problem) = ctx.disk.check()
    {
        warn!(%problem, "refusing a write: the disk is too full");
        return Some(text_response(
            StatusCode::INSUFFICIENT_STORAGE,
            "the server is out of space for new data; deletes still work\n",
        ));
    }
    refuse_upload(ctx, req, effect)
}

/// Uploads whose declared length is missing where it is needed, or over the limit.
fn refuse_upload(ctx: &Ctx, req: &Request<Incoming>, effect: Effect) -> Option<Response<Body>> {
    let expected = upload_length(req, effect);
    if effect.is_upload() && expected.is_none() && req.headers().contains_key(header::CONTENT_RANGE)
    {
        // dav-server takes such a body's length from the range alone and would only notice
        // a short body after the partial content had replaced the file.
        return Some(text_response(
            StatusCode::LENGTH_REQUIRED,
            "an upload with Content-Range needs a Content-Length\n",
        ));
    }
    match (ctx.max_file_size, expected) {
        (Some(max), Some(declared)) if declared > max => Some(text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file is too large\n",
        )),
        _ => None,
    }
}

/// The length an upload says it has, if the request is an upload and says.
pub(super) fn upload_length(req: &Request<Incoming>, effect: Effect) -> Option<u64> {
    effect.is_upload().then(|| declared_length(req)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(path: &str) -> Option<Vec<String>> {
        dav_segments(path).map(|v| {
            v.into_iter()
                .map(|s| String::from_utf8(s).unwrap())
                .collect()
        })
    }

    #[test]
    fn dav_segments_resolve_like_dav_server() {
        assert_eq!(segs("/"), Some(vec![]));
        assert_eq!(segs("//./d/../"), Some(vec![]));
        assert_eq!(
            segs("/%2e/a%20b/c?x=/.."),
            Some(vec!["a b".into(), "c".into()])
        );
        assert_eq!(segs("/a/../.."), None, "above the root");
        assert_eq!(segs("/a#f"), None, "fragment");
        assert_eq!(segs("/a%2fb"), None, "encoded slash");
        assert_eq!(segs("/a%00"), None, "NUL");
        assert_eq!(segs("relative"), None);
    }

    #[test]
    fn destination_path_reads_urls_like_dav_server() {
        let root = |v: &str| destination_path(v).and_then(|p| dav_segments(&p));
        for value in [
            "http://h",
            "http://h/",
            "http://h/#frag",
            "http://h/?q",
            "http://h/\t",
            "HTTP://user@h:8080/a/..",
            "http:/x", // the url crate reads "x" as the host
            "/",
        ] {
            assert_eq!(root(value), Some(vec![]), "{value:?}");
        }
        assert_eq!(destination_path("not a url"), None);
    }

    #[test]
    fn path_is_utf8_reads_bytes_and_never_splits_a_character() {
        // a raw multi-byte character right after '%' used to panic on a char boundary
        assert!(path_is_utf8("/%a\u{e9}"));
        assert!(path_is_utf8("/%\u{e9}"));
        assert!(path_is_utf8("/caf%C3%A9/%e2%82%ac"));
        assert!(path_is_utf8("/100%"));
        assert!(!path_is_utf8("/%ff%fe"));
        assert!(!path_is_utf8("/a%c3"));
    }

    #[test]
    fn methods_are_classified_once_and_consistently() {
        let of = |m: &str| Effect::of(&Method::from_bytes(m.as_bytes()).unwrap());
        for m in ["PUT", "PATCH"] {
            assert!(
                of(m).is_upload() && of(m).adds_data() && of(m).changes(),
                "{m}"
            );
        }
        for m in ["COPY", "MKCOL"] {
            assert!(
                !of(m).is_upload() && of(m).adds_data() && of(m).changes(),
                "{m}"
            );
        }
        for m in ["DELETE", "MOVE", "PROPPATCH", "LOCK"] {
            assert!(!of(m).adds_data() && of(m).changes(), "{m}");
        }
        for m in ["GET", "HEAD", "PROPFIND", "OPTIONS", "UNLOCK", "BREW"] {
            assert_eq!(of(m), Effect::Read, "{m}");
        }
    }
}
