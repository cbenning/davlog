//! HTTP front end: health check, Basic auth, the write gate while a person has git
//! state in `.git`, early size rejection, the WebDAV handler, and waiting for the
//! commit before answering when the config says so.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;

use anyhow::{Context, Result};
use dav_server::body::Body;
use dav_server::memls::MemLs;
use dav_server::{DavConfig, DavHandler};
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{debug, error, warn};

use crate::auth::Authenticator;
use crate::brand;
use crate::committer::Committer;
use crate::config::{CommitMode, Config};
use crate::davfs::GitFs;
use crate::disk::DiskGuard;
use crate::repo::{ForeignState, Repo};
use crate::status::Status;

const RETRY_AFTER_SECS: &str = "30";
/// Largest PROPFIND answer we will hold in memory to quote its ETags.
const MAX_PROPFIND_RESPONSE: usize = 128 * 1024 * 1024;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

struct Ctx {
    handler: DavHandler,
    /// The file system every request uses, each with a sink of its own (see `Scope`).
    fs: GitFs,
    auth: Arc<Authenticator>,
    failed_login_delay: Duration,
    committer: Committer,
    repo: Repo,
    status: Arc<Status>,
    max_file_size: Option<u64>,
    body_idle_timeout: Duration,
    disk: Arc<DiskGuard>,
    /// Answer only after the commit finished (per_request mode with `wait_for_commit`).
    wait_for_commit: bool,
}

pub struct Server {
    listener: TcpListener,
    ctx: Arc<Ctx>,
    max_connections: usize,
    header_read_timeout: Duration,
    write_timeout: Duration,
}

impl Server {
    /// Bind `cfg.server.listen` and build the WebDAV handler over the repo's working tree.
    pub async fn bind(
        cfg: &Config,
        repo: Repo,
        committer: Committer,
        status: Arc<Status>,
    ) -> Result<Server> {
        // Uploads are staged in `.git` and renamed into the working tree, so it must be a real
        // folder on the same filesystem, not a gitfile or a symlink to a git dir elsewhere.
        let dot_git = repo.workdir().join(".git");
        if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_dir()) {
            anyhow::bail!(
                "{} is not a folder (a gitfile or a symlink to a separate git directory); {} needs the git directory inside the working tree",
                dot_git.display(),
                brand::NAME
            );
        }
        let listener = TcpListener::bind(cfg.server.listen)
            .await
            .with_context(|| format!("bind {}", cfg.server.listen))?;
        let fs = GitFs::new(
            repo.workdir().to_path_buf(),
            cfg.limits.max_file_size,
            Arc::new(committer.clone()),
        );
        // No file system here: each request brings its own, which reports to its own scope.
        let handler = DavHandler::builder()
            .locksystem(MemLs::new())
            .build_handler();
        // With a size cap, the guard walks the whole tree, which can take a while on a big
        // repository: keep it off the runtime's threads.
        let (workdir, min_free, max_repo) = (
            repo.workdir().to_path_buf(),
            cfg.limits.min_free_space,
            cfg.limits.max_repo_size,
        );
        let disk = Arc::new(
            tokio::task::spawn_blocking(move || DiskGuard::new(workdir, min_free, max_repo))
                .await
                .context("measure the repository")?,
        );
        let ctx = Arc::new(Ctx {
            handler,
            fs,
            auth: Arc::new(Authenticator::new(cfg.auth.clone())),
            failed_login_delay: cfg.auth.failed_login_delay,
            committer,
            repo,
            status,
            max_file_size: cfg.limits.max_file_size,
            body_idle_timeout: cfg.limits.body_idle_timeout,
            disk,
            wait_for_commit: cfg.commit.mode == CommitMode::PerRequest
                && cfg.commit.wait_for_commit,
        });
        Ok(Server {
            listener,
            ctx,
            max_connections: cfg.limits.max_connections,
            header_read_timeout: cfg.limits.header_read_timeout,
            write_timeout: cfg.limits.body_idle_timeout,
        })
    }

    /// The disk-space guard, so the caller can keep it fresh and watch it.
    pub fn disk(&self) -> Arc<DiskGuard> {
        self.ctx.disk.clone()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("listener has an address")
    }

    /// Serve until `shutdown` resolves, then stop accepting and let in-flight requests finish.
    pub async fn serve(self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let graceful = GracefulShutdown::new();
        let slots =
            (self.max_connections > 0).then(|| Arc::new(Semaphore::new(self.max_connections)));
        tokio::pin!(shutdown);
        loop {
            // Take a slot before accepting, so a flood waits in the kernel's queue instead.
            let permit = match &slots {
                Some(slots) => tokio::select! {
                    permit = slots.clone().acquire_owned() => permit.ok(),
                    _ = &mut shutdown => break,
                },
                None => None,
            };
            tokio::select! {
                accepted = self.listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            warn!(error = %e, "accept failed");
                            // out of file descriptors, say: do not spin while it lasts
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    // hyper writes the headers and the body separately: without this, Nagle's
                    // algorithm plus the client's delayed ACK adds about 40 ms to each response
                    let _ = stream.set_nodelay(true);
                    let ctx = self.ctx.clone();
                    let service = service_fn(move |req| {
                        let ctx = ctx.clone();
                        async move { Ok::<_, std::convert::Infallible>(handle(ctx, peer, req).await) }
                    });
                    let mut http = hyper::server::conn::http1::Builder::new();
                    http.timer(TokioTimer::new());
                    http.header_read_timeout(
                        (!self.header_read_timeout.is_zero()).then_some(self.header_read_timeout),
                    );
                    let stream = crate::net::WriteTimeout::new(stream, self.write_timeout);
                    let conn = http.serve_connection(TokioIo::new(stream), service);
                    let conn = graceful.watch(conn);
                    tokio::spawn(async move {
                        let _slot = permit;
                        if let Err(e) = conn.await {
                            debug!(%peer, error = %e, "connection ended with error");
                        }
                    });
                }
                _ = &mut shutdown => break,
            }
        }
        drop(self.listener);
        tokio::select! {
            _ = graceful.shutdown() => {}
            _ = tokio::time::sleep(SHUTDOWN_GRACE) => warn!("gave up waiting for in-flight requests"),
        }
        Ok(())
    }
}

/// A request body that fails if the client stops sending for `timeout` (zero disables).
/// The clock runs only while the handler is waiting for the client: it starts when the
/// handler asks for the next chunk, so a slow but steady upload is fine, and so is time
/// the server spends writing the previous chunk to a slow disk.
struct IdleTimeout<B> {
    inner: B,
    timeout: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    /// The handler asked for a chunk and has not had one since.
    waiting: bool,
}

impl<B> IdleTimeout<B> {
    fn new(inner: B, timeout: Duration) -> Self {
        IdleTimeout {
            inner,
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
            waiting: false,
        }
    }

    fn restart_clock(&mut self) {
        if !self.timeout.is_zero() {
            self.sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + self.timeout);
        }
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug)]
enum BodyError {
    Read(BoxError),
    Stalled,
    WrongLength,
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::Read(e) => write!(f, "{e}"),
            BodyError::Stalled => f.write_str("the client stopped sending the request body"),
            BodyError::WrongLength => {
                f.write_str("the request body is not as long as the request said")
            }
        }
    }
}

impl std::error::Error for BodyError {}

impl<B> http_body::Body for IdleTimeout<B>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = bytes::Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        if !this.waiting {
            // Time spent before the handler asks for this chunk (before the first read, or
            // while it wrote the last chunk) is not the client's fault.
            this.waiting = true;
            this.restart_clock();
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                this.waiting = false;
                Poll::Ready(frame.map(|f| f.map_err(|e| BodyError::Read(e.into()))))
            }
            Poll::Pending => {
                if !this.timeout.is_zero() && this.sleep.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Some(Err(BodyError::Stalled)))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// An upload body that must be exactly `expected` bytes long (no check when `None`).
///
/// dav-server compares an upload's length with the one the request declared only after the
/// filesystem's `flush` has put the file in place, so a body that is too long or too short
/// would be committed while the client is told 400. Failing the body instead makes
/// dav-server stop before `flush`, and the temp file is thrown away. `wrong` records that
/// this happened, so the answer can say why.
struct ExactLength<B> {
    inner: B,
    expected: Option<u64>,
    seen: u64,
    wrong: Arc<AtomicBool>,
}

impl<B> http_body::Body for ExactLength<B>
where
    B: http_body::Body<Data = bytes::Bytes, Error = BodyError> + Unpin,
{
    type Data = bytes::Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        let frame = ready!(Pin::new(&mut this.inner).poll_frame(cx));
        let Some(expected) = this.expected else {
            return Poll::Ready(frame);
        };
        let wrong = match &frame {
            Some(Ok(frame)) => {
                this.seen += frame.data_ref().map_or(0, |d| d.len() as u64);
                this.seen > expected
            }
            Some(Err(_)) => false,
            None => this.seen < expected,
        };
        if wrong {
            this.wrong.store(true, Ordering::Relaxed);
            return Poll::Ready(Some(Err(BodyError::WrongLength)));
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream() && self.expected.is_none_or(|n| self.seen == n)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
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

fn text_response(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut res = Response::new(Body::from(text));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// 503 with `Retry-After`, for writes while a person has git state in `.git`.
fn busy_response(text: &'static str) -> Response<Body> {
    let mut res = text_response(StatusCode::SERVICE_UNAVAILABLE, text);
    res.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECS),
    );
    res
}

/// What a request method does to the tree, decided once per request. Each kind includes
/// the ones before it: an upload adds data, and adding data is a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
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
    fn of(method: &Method) -> Effect {
        match method.as_str() {
            "PUT" | "PATCH" => Effect::Upload,
            "COPY" | "MKCOL" => Effect::AddData,
            "DELETE" | "MOVE" | "PROPPATCH" | "LOCK" => Effect::Change,
            _ => Effect::Read,
        }
    }

    fn changes(self) -> bool {
        self >= Effect::Change
    }

    fn adds_data(self) -> bool {
        self >= Effect::AddData
    }

    fn is_upload(self) -> bool {
        self == Effect::Upload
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

async fn quote_getetags<B>(res: Response<B>, limit: usize) -> Response<Body>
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

async fn handle(ctx: Arc<Ctx>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let mut res = route(&ctx, peer, req).await;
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
    res
}

/// The path of a request through the server: the probes, the login, the checks that need
/// no WebDAV handling, then the handler itself.
async fn route(ctx: &Ctx, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    if let Some(res) = answer_probe(ctx, &req) {
        return res;
    }
    if let Some(res) = refuse_unauthenticated(ctx, peer, &req).await {
        return res;
    }
    if let Some(res) = refuse_before_serving(ctx, &req).await {
        return res;
    }
    serve(ctx, req).await
}

/// `/healthz` and `/readyz`, which need no login.
fn answer_probe(ctx: &Ctx, req: &Request<Incoming>) -> Option<Response<Body>> {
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

/// A 401 unless the request carries the right login. A wrong one is logged and delayed.
async fn refuse_unauthenticated(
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
async fn refuse_before_serving(ctx: &Ctx, req: &Request<Incoming>) -> Option<Response<Body>> {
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
fn upload_length(req: &Request<Incoming>, effect: Effect) -> Option<u64> {
    effect.is_upload().then(|| declared_length(req)).flatten()
}

/// Hand the request to dav-server, with its changes recorded in a scope of their own, then
/// correct what dav-server gets wrong and wait for the commit.
async fn serve(ctx: &Ctx, req: Request<Incoming>) -> Response<Body> {
    let effect = Effect::of(req.method());
    let propfind = req.method().as_str() == "PROPFIND";
    let create_only = effect.is_upload()
        && req
            .headers()
            .get(header::IF_NONE_MATCH)
            .is_some_and(|v| v.as_bytes().trim_ascii() == b"*");
    let wrong_length = Arc::new(AtomicBool::new(false));
    let expected = upload_length(&req, effect);
    let (parts, body) = req.into_parts();
    let body = ExactLength {
        inner: IdleTimeout::new(body, ctx.body_idle_timeout),
        expected,
        seen: 0,
        wrong: wrong_length.clone(),
    };
    let req = Request::from_parts(parts, body);
    // The request's changes are recorded through its own scope, so that waiting for the
    // commit below waits for those changes and no others.
    let scope = ctx.committer.scope();
    let fs = ctx.fs.with_sink(Arc::new(scope.clone()));
    let config = DavConfig::new().filesystem(Box::new(fs));
    let mut res = ctx.handler.handle_with(config, req).await;
    if wrong_length.load(Ordering::Relaxed) {
        let mut res = text_response(
            StatusCode::BAD_REQUEST,
            "the request body is not as long as the request said; nothing was changed\n",
        );
        res.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        return res;
    }
    if create_only && res.status() == StatusCode::METHOD_NOT_ALLOWED {
        // A create-only upload whose file appeared while it was being sent fails in the
        // filesystem with "exists", which dav-server reports as 405. The precondition
        // failed, as it would have if the file had existed from the start.
        *res.status_mut() = StatusCode::PRECONDITION_FAILED;
    }
    if propfind && res.status().as_u16() == 207 {
        res = quote_getetags(res, MAX_PROPFIND_RESPONSE).await;
    }
    if effect.changes()
        && res.status().is_success()
        && ctx.wait_for_commit
        && let Err(e) = scope.flush().await
    {
        return commit_failed(ctx, &e);
    }
    res
}

/// The answer for a change that was saved but whose commit did not happen.
fn commit_failed(ctx: &Ctx, error: &dyn std::fmt::Display) -> Response<Body> {
    // A person may have started a rebase or merge after this request passed the gate. That
    // is the same situation the gate answers with 503, not a failure.
    let foreign = ctx.repo.foreign_state();
    if foreign != ForeignState::None {
        ctx.status.set_foreign_state(foreign);
        warn!(
            ?foreign,
            "a change waits for the work in .git to finish before its commit"
        );
        return busy_response(
            "the change was saved, but the repository is being worked on; it is committed once that is finished\n",
        );
    }
    error!(%error, "commit failed after a successful request");
    text_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the change was saved but could not be committed\n",
    )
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

    #[test]
    fn text_without_getetag_is_unchanged() {
        let xml = "<D:multistatus><D:href>/a</D:href></D:multistatus>";
        assert_eq!(quote_getetag_values(xml), xml);
    }
}

#[cfg(test)]
mod size_limit_tests {
    use super::*;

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

#[cfg(test)]
mod idle_timeout_tests {
    use super::*;
    use bytes::Bytes;

    /// A request body fed by the test, one chunk per message.
    struct Fed(tokio::sync::mpsc::Receiver<Bytes>);

    impl http_body::Body for Fed {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
            self.0
                .poll_recv(cx)
                .map(|chunk| chunk.map(|b| Ok(http_body::Frame::data(b))))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn time_the_server_spends_on_a_chunk_does_not_count_against_the_client() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut body = IdleTimeout::new(Fed(rx), Duration::from_millis(100));
        tx.send(Bytes::from_static(b"a")).await.unwrap();
        assert!(body.frame().await.unwrap().is_ok());
        // the handler spends a while writing that chunk to a slow disk
        tokio::time::advance(Duration::from_millis(500)).await;
        // and the client sends the next one promptly once asked
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(Bytes::from_static(b"b")).await.unwrap();
            tx
        });
        let second = body.frame().await.unwrap();
        assert!(second.is_ok(), "{:?}", second.err());
        drop(sender.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_sending_is_still_cut_off() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut body = IdleTimeout::new(Fed(rx), Duration::from_millis(100));
        tx.send(Bytes::from_static(b"a")).await.unwrap();
        assert!(body.frame().await.unwrap().is_ok());
        let stalled = body.frame().await.unwrap();
        assert!(matches!(stalled, Err(BodyError::Stalled)));
        drop(tx);
    }
}
