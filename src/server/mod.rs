//! HTTP front end: health check, Basic auth, the write gate while a person has git
//! state in `.git`, early size rejection, the WebDAV handler, and waiting for the
//! commit before answering when the config says so.

mod body;
mod guards;
mod response;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use dav_server::body::Body;
use dav_server::memls::MemLs;
use dav_server::{DavConfig, DavHandler};
use http::{HeaderValue, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{debug, error, warn};

use body::{ExactLength, IdleTimeout};
use guards::{Effect, refuse_before_serving, refuse_unauthenticated, upload_length};
use response::{answer_probe, busy_response, quote_getetags, text_response};

use crate::auth::Authenticator;
use crate::brand;
use crate::committer::Committer;
use crate::config::{CommitMode, Config};
use crate::davfs::GitFs;
use crate::disk::DiskGuard;
use crate::repo::{ForeignState, Repo};
use crate::status::Status;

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

async fn handle(ctx: Arc<Ctx>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let mut res = route(&ctx, peer, req).await;
    response::add_security_headers(&mut res);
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
    let body = ExactLength::new(
        IdleTimeout::new(body, ctx.body_idle_timeout),
        expected,
        wrong_length.clone(),
    );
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
