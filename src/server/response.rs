//! Building and adjusting responses: the probes, plain-text answers, the security
//! headers, and quoting ETags in a PROPFIND listing.

use dav_server::body::Body;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use hyper::body::Incoming;

use tracing::error;

use super::Ctx;
use super::body::BoxError;
use crate::brand;
use crate::repo::ForeignState;

const RETRY_AFTER_SECS: &str = "30";

/// `/healthz` and `/readyz`, which need no login.
pub(super) fn answer_probe(ctx: &Ctx, req: &Request<Incoming>) -> Option<Response<Body>> {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return None;
    }
    match req.uri().path() {
        "/healthz" => {
            let json =
                serde_json::to_string(&ctx.status.snapshot()).unwrap_or_else(|_| "{}".into());
            let mut res = Response::new(Body::from(json));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Some(res)
        }
        "/readyz" => Some(readiness(ctx)),
        _ => None,
    }
}

/// `/readyz`: 200 when nothing needs attention, 503 with the reasons when something does.
/// Unlike `/healthz` (is the process alive), this is for monitoring. It needs no login and
/// shows no file names.
fn readiness(ctx: &Ctx) -> Response<Body> {
    let mut snapshot = ctx.status.snapshot();
    // look at the repository now rather than waiting for the next background check
    snapshot.foreign_git_state = ctx.repo.foreign_state() != ForeignState::None;
    snapshot.disk_low = ctx.disk.check().is_err();
    let mut problems = snapshot.problems();
    if !ctx.committer.is_running() {
        problems.push("the committer has stopped".to_string());
    }
    let ok = problems.is_empty();
    let json = serde_json::json!({ "ok": ok, "problems": problems }).to_string();
    let mut res = Response::new(Body::from(json));
    *res.status_mut() = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    res
}

pub(super) fn text_response(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut res = Response::new(Body::from(text));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// 503 with `Retry-After`, for writes while a person has git state in `.git`.
pub(super) fn busy_response(text: &'static str) -> Response<Body> {
    let mut res = text_response(StatusCode::SERVICE_UNAVAILABLE, text);
    res.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECS),
    );
    res
}

/// `dav-server` writes `<D:getetag>` without the quotes RFC 4918 requires (its `ETag`
/// header has them). Strict clients treat an unquoted value as weak and refuse to
/// overwrite or delete on it, so quote every plain value.
fn quote_getetag_values(xml: &str) -> String {
    const OPEN: &str = "<D:getetag>";
    const CLOSE: &str = "</D:getetag>";
    let mut out = String::with_capacity(xml.len() + 16);
    let mut rest = xml;
    while let Some(start) = rest.find(OPEN) {
        let value_start = start + OPEN.len();
        let Some(len) = rest[value_start..].find(CLOSE) else {
            break;
        };
        let value = &rest[value_start..value_start + len];
        out.push_str(&rest[..value_start]);
        if value.is_empty() || value.starts_with('"') || value.starts_with("W/") {
            out.push_str(value);
        } else {
            out.push('"');
            out.push_str(value);
            out.push('"');
        }
        rest = &rest[value_start + len..];
    }
    out.push_str(rest);
    out
}

pub(super) async fn quote_getetags<B>(res: Response<B>, limit: usize) -> Response<Body>
where
    B: http_body::Body<Data = bytes::Bytes>,
    B::Error: Into<BoxError>,
{
    let (mut parts, body) = res.into_parts();
    let bytes = match http_body_util::Limited::new(body, limit).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            error!(
                limit,
                "the PROPFIND response is too large to hold in memory"
            );
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the listing is too large; list subfolders one at a time\n",
            );
        }
        Err(e) => {
            error!(error = %e, "could not read the PROPFIND response");
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the listing could not be read\n",
            );
        }
    };
    // Hold at most two copies (the listing and its quoted rewrite): converting `Bytes` that
    // own their buffer into a `Vec` does not copy, and the input is dropped as soon as the
    // rewrite exists.
    let fixed = match String::from_utf8(Vec::from(bytes)) {
        Ok(text) => quote_getetag_values(&text).into_bytes(),
        Err(not_utf8) => not_utf8.into_bytes(),
    };
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(fixed.len()));
    Response::from_parts(parts, Body::from(bytes::Bytes::from(fixed)))
}

/// Content types a browser shows without running anything from the file: PDFs, images
/// other than SVG, audio, video and plain text. Everything else gets a sandbox. A list of
/// the dangerous types instead would always be missing some: browsers render any `*+xml`
/// type (Atom, RSS, MathML and many more) as a document that can run script, and a stored
/// page served from our origin could read other files with the browser's cached login.
fn is_inert_content(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence.ends_with("+xml") || essence.contains("svg") {
        return false;
    }
    match essence.split_once('/') {
        Some(("image" | "audio" | "video", _)) => true,
        _ => matches!(essence.as_str(), "application/pdf" | "text/plain"),
    }
}

/// Headers every answer carries, whatever produced it.
pub(super) fn add_security_headers(res: &mut Response<Body>) {
    let headers = res.headers_mut();
    // The name only: a version would tell a scanner which known bugs to try, and this
    // header also goes out on unauthenticated answers.
    headers.insert(header::SERVER, HeaderValue::from_static(brand::NAME));
    // Never let a browser guess a more dangerous type than the one we declared.
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let inert = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_inert_content);
    if !inert {
        // Pages stay viewable but get a unique origin and no scripts. Not applied to PDFs
        // or images, where `sandbox` would switch off the browser's viewers.
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getetag_values_get_quotes() {
        let xml = "<D:response><D:getetag>6-abc</D:getetag></D:response><D:getetag>def</D:getetag>";
        assert_eq!(
            quote_getetag_values(xml),
            "<D:response><D:getetag>\"6-abc\"</D:getetag></D:response><D:getetag>\"def\"</D:getetag>"
        );
    }

    #[test]
    fn already_quoted_weak_and_empty_values_are_left_alone() {
        let xml = "<D:getetag>\"q\"</D:getetag><D:getetag>W/\"w\"</D:getetag><D:getetag></D:getetag><D:getetag/>";
        assert_eq!(quote_getetag_values(xml), xml);
    }

    #[test]
    fn only_inert_types_go_without_a_sandbox() {
        for inert in [
            "application/pdf",
            "image/png",
            "IMAGE/JPEG",
            "audio/mpeg",
            "video/mp4",
            "text/plain; charset=utf-8",
        ] {
            assert!(is_inert_content(inert), "{inert}");
        }
        for active in [
            "text/html",
            "image/svg+xml",
            "application/atom+xml",
            "application/rss+xml",
            "application/mathml+xml",
            "text/xsl",
            "text/xml",
            "text/markdown",
            "application/json",
            "application/octet-stream",
            "image/x-foo+xml",
            "",
        ] {
            assert!(!is_inert_content(active), "{active}");
        }
    }

    #[test]
    fn text_without_getetag_is_unchanged() {
        let xml = "<D:multistatus><D:href>/a</D:href></D:multistatus>";
        assert_eq!(quote_getetag_values(xml), xml);
    }

    #[tokio::test]
    async fn a_response_over_the_limit_becomes_a_500() {
        let big = Response::new(Body::from("x".repeat(1000)));
        let res = quote_getetags(big, 100).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_failed_read_is_not_reported_as_a_listing_that_is_too_large() {
        let failing = http_body_util::StreamBody::new(futures_util::stream::iter([Err::<
            http_body::Frame<bytes::Bytes>,
            std::io::Error,
        >(
            std::io::Error::other("disk on fire"),
        )]));
        let res = quote_getetags(Response::new(failing), 1000).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = res.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&text);
        assert!(!text.contains("too large"), "{text}");
    }

    #[tokio::test]
    async fn a_response_over_the_limit_says_so() {
        let big = Response::new(Body::from("x".repeat(1000)));
        let res = quote_getetags(big, 100).await;
        let text = res.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&text).contains("too large"));
    }

    #[tokio::test]
    async fn a_response_under_the_limit_passes_through_quoted() {
        let small = Response::new(Body::from("<D:getetag>a</D:getetag>"));
        let res = quote_getetags(small, 1000).await;
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"<D:getetag>\"a\"</D:getetag>");
    }
}
