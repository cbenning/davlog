# Changelog

All notable changes are listed here. Versions follow [Semantic Versioning](https://semver.org/); while the major version is 0, anything may change.

## 1.1.0 - 2026-12-15

Fixes from a full code review of 1.0.2 (issues #30 to #57), and a round of CI and code cleanup. Read the upgrade note under "Security" if you send alert email through a relay on another host without TLS.

### Data safety

- **A COPY, MOVE or DELETE aimed at the root or at a folder containing the source no longer empties the tree** (#30). `dav-server` deletes an existing destination before it asks the file system to copy or move, and empties a folder before it removes the folder itself, so davlog's own refusal came too late. `DELETE /`, a COPY or MOVE to `/`, and `MOVE /d/x.md` to `/d` each deleted and committed every file under the target while the client was told the request failed. These requests, and any COPY or MOVE whose source and destination overlap, are now refused with 403 before anything is touched.
- **A person's rebase or merge is always detected** (#31). The check used to be skipped whenever the server was busy, so some writes got past the 503 and a commit could land on the rebase. The check and the commit now happen together under the repository lock.
- **A person's `.git/index.lock` is never deleted** (#33). davlog used to delete any lock older than 5 minutes, including one held by `git commit -a` with its editor open. Now it removes only a lock it left itself when it was killed mid-commit, at the next start.
- **A write is no longer acknowledged as committed when its file could not be staged** (#32), for example when the disk is full or file descriptors run out. The path stays pending and is retried, the request gets an error, and a commit-failure alert is sent until it commits.
- **A `.gitattributes` written by a client no longer changes what is committed** (#40). Line endings, `$Id$` keywords and filters are applied only as `[git.config]` says, so the history holds the bytes that were uploaded.
- **Uploads of the wrong length are discarded** (#39). An upload longer or shorter than its declared length used to be committed while the client got 400. An upload with `Content-Range` but no declared length is refused with 411.
- **A SabreDAV `PATCH` with `X-Update-Range: append` appends** (#38) instead of overwriting the start of the file.
- **Commits wait while HEAD is off its branch** (#50). If someone switches the repository to another branch or commit while davlog runs, writes get 503 and commits and pushes wait until HEAD is back. davlog refuses to start on a detached HEAD in every mode.
- **The final commit is made even if the HTTP server task crashed** (#44), and queued alerts are still delivered. A core part that stops unexpectedly now raises an alert.
- **Changes found on disk at startup go through the normal commit path** (#41), so a failure there is retried and reported.
- **WebDAV file system hardening** (#52):
  - ETags include the inode, so quick same-size overwrites are told apart.
  - COPY, and the renames of PUT and COPY, are flushed to disk.
  - Two racing create-only uploads (`If-None-Match: *`) give one file and one 412.
  - Reads no longer follow a symlink swapped in during a request.
  - Names with control characters or backslashes can no longer be created.
  - Moving a folder into itself is 403 instead of 500.
  - Deleting or overwriting a folder that holds a symlink or `.git` lookalike is refused up front, not done halfway.
  - The server refuses to start when `.git` is a gitfile or a symlink.

### Security

- **Every response except PDFs, images (not SVG), audio, video and plain text carries `Content-Security-Policy: sandbox`** (#37). Before, `*+xml` files such as Atom and RSS feeds could run script on davlog's origin. Markdown, JSON and unknown types are now sandboxed too.
- HTTP layer (#51):
  - A crafted raw path no longer crashes the connection.
  - The password check no longer leaks the password's length.
  - The PROPFIND rewrite keeps fewer copies of the listing in memory.
  - Error bodies are labelled `text/plain`.
  - The `Server` header no longer includes the version.
- Credentials in the config are checked more strictly (#48, #53):
  - The SMTP login is optional, and is refused over plain SMTP unless the relay is on localhost. **Upgrade note:** a `[[notify.email]]` entry with `tls = "none"` and a relay on another host no longer starts with a username and password. Remove them if the relay accepts mail without a login, or switch to `starttls` or `tls`.
  - A password in `push.url` is refused.
  - An SSH remote needs `ssh_key` and a `known_hosts`, and is never checked against the home directory's `known_hosts`.

### Alerts

- **Alerts for a full disk, failing commits and a person's rebase or merge repeat once per `rate_limit` while the problem lasts** (#35). A problem that comes back shortly after its recovery is reported once the flap guard ends; before, it could go unreported for good.
- `/readyz` no longer reports "pushes are failing" forever after a divergence (#36).
- A notifier that panics no longer loses every later alert.
- **A notifier that hangs holds at most 64 queued alerts** (#54). The queue was unbounded; alerts beyond the limit are dropped with a warning in the log.
- A person's rebase is logged when it starts and ends, not every second.

### Startup, shutdown and configuration

- **Signal handlers are installed before startup** (#43), so a stop request during startup shuts davlog down cleanly instead of killing it mid-commit. A second signal exits at once.
- **Shutdown has one shared deadline** (#46). Background tasks stop and notifiers drain in parallel. The compose files give davlog 60 seconds to stop, and the README gives `--stop-timeout 60` for `docker run`.
- **The config is checked more strictly at startup** (#42, #53, #54). These now exit with code 2:
  - a commit author git can't use;
  - an invalid push branch or remote name;
  - `include` keys in `[git.config]`;
  - secret files inside `repo_path`;
  - a zero `notify.rate_limit`;
  - `DAVLOG_SMTP_PASSWORD` with several email entries that need it.

  Secrets from environment variables lose a trailing line ending. `DAVLOG_PASSWORD` overriding `auth.password_hash` is logged.
- **Unknown command-line arguments exit with code 2** (#54). `hash-password` prompts on a terminal without echoing the password, and `maintain-worker` logs its warnings.
- **The first-start question offers only answers that can work** (#45). `clone` is offered only for an empty directory. An `init` answer is remembered, so a repository with unrelated history no longer asks on every start. Checking the remote no longer writes refs, so `abort` leaves the repository as it was.
- Background tasks start only after the port is bound (#54). While commits are failing, uploads get the error at once instead of each starting another attempt.

### Repository upkeep and pushing

- **Disk space from replaced packs is freed right after a repack** (#34). Before, the server kept the deleted packs open until it restarted.
- Maintenance does not run while a person has a rebase, merge, lock or `git gc` in progress, and never deletes a pack that has no index yet (#53).
- The divergence check no longer holds up commits while it walks the history (#49).
- **A repack that was killed no longer leaves its partial pack on disk.** When the kernel's out-of-memory killer (or anything else) ended the repack process while it wrote its pack, the half-written `pack_git2_*` file stayed in `.git/objects/pack`. git reports it as garbage and never removes it, and after a full repack it can be as large as the repository, so every killed attempt used that much disk again. The next maintenance run now removes such a file once it has not been written to for an hour.

### Packaging and CI

- Release images move `:latest` only for the highest full release, are built only from commits on `main`, and carry SLSA provenance, an SBOM and a cosign keyless signature (#47, #55).
- GitHub Actions are pinned by commit SHA, and workflow permissions are set per job (#55).
- Every dependency is at its latest version again (#92). `chrono` and `humantime` are still reported as unmaintained; see #26.
- The Caddyfile logs client IPs for fail2ban, and the README creates secret files with mode 0400 (#55).
- **CI builds with a fixed Rust version** (`rust-toolchain.toml`, also the version of the Docker build image), so a new Rust release cannot break the build through new lints. CI also builds the documentation with warnings as errors, checks licenses, duplicate versions and sources with `cargo deny`, looks for unused dependencies with `cargo machete`, and checks spelling with `typos`. Dependabot proposes the next Rust version, and groups compatible Cargo updates into one pull request a week.
- **CI checks the container and the workflows.** Every pull request now builds the Docker image, runs it the way `compose.yaml` does (read-only, no capabilities, as an ordinary user) and checks that a file can be written, read and committed and that `docker stop` exits cleanly. It also runs the existing rclone smoke test, lints the Dockerfile with hadolint, validates the Compose files, and checks the workflow files with actionlint and zizmor and the shell scripts with ShellCheck. Checkouts no longer keep the GitHub token in the working copy.

### Internal

- Request methods are classified in one place (#56).
- The project name comes from the brand constants everywhere (#56).
- The repack worker program can no longer be chosen through `DAVLOG_WORKER_EXE`, which was meant only for tests (#56).
- The longest functions and files are split into steps and modules, with no change in behavior: the config (now a `config/` module with one builder per section), the committer's `commit_now`, the server's `route` (now a `server/` module), and the application's `start`.

## 1.0.2 - 2026-11-26

Security and dependency fixes:

- **SMTP fixes from `lettre` 0.11.24.** davlog sends alert email through `lettre`. 0.11.23 had six advisories (RUSTSEC-2026-0560 to 0565): a man-in-the-middle could forge replies to `STARTTLS`, a message to an address with a quoted local part could go to a different address, SMTP command injection through a bare LF or CR in a message, two panics (an `EHLO` reply of only white space, a display name containing CR or LF), and unbounded buffering of an SMTP reply.
- **`libz-sys` 1.1.33** fixes a heap buffer overflow in zlib's `gz_vacate()` (RUSTSEC-2026-0544). It is built into libgit2.
- **`url` 2.5.9** fixes a stack overflow in `Url::origin()` on deeply nested `blob:` URLs (RUSTSEC-2026-0592).
- **`lru` is no longer a dependency** (RUSTSEC-2026-0253, unsound `LruCache::pop()`). It came from the `localfs` feature of `dav-server`, which davlog does not use, so `dav-server` is now built without its default features.
- Every other dependency is at its latest version, including `dav-server` 0.12, `toml` 1, `sha2` 0.11, `base64` 0.23 and `reqwest` 0.13. `chrono` and `humantime` are still reported as unmaintained; see #26.

Other changes:

- **The Docker image is built on and runs on Debian 13 (trixie)**, not Debian 12 (bookworm). The image has not had a soak test on trixie yet.
- The crate uses Rust edition 2024.
- GitHub Actions are updated to their latest major versions.
- The README describes the 43-hour soak test and what it found.
- The README's "Known limits" notes that a container close to its memory limit can occasionally have the server killed instead of the repack, and that the restart loses nothing.

## 1.0.1 - 2026-11-04

Found by running the soak test for 11 hours:

- **Changes written just before a crash are committed once a stale lock clears.** If davlog was killed while a request was in flight, the file could be on disk but not committed, and the stale `.git/index.lock` the kill left behind made the startup check skip it. After the lock was removed nothing looked again, so the file stayed uncommitted until a later write happened to touch it (35 minutes in the soak test). Whenever the repository stops being blocked, any uncommitted changes are now committed.
- **The repack process is the preferred out-of-memory victim from its first instruction.** 1.0.0 set this after the process started, which left a brief window after the fork in which the kernel could pick the server instead. It is now set before the program starts.

## 1.0.0 - 2026-11-03

The first stable release. It is the last release candidate (RC9) plus documentation:

- The README's "Known limits" now explains how much memory a repack needs and what to do when it is killed.

Since RC1 the release candidates were tested with rclone and the HelixNotes CLI, by running it as the real notes backend for HelixNotes, and by a soak test that wrote hundreds of thousands of commits through concurrent clients while killing the server, starting a rebase in its repository, taking the backup remote away and changing it behind davlog's back. That test found, and RC4 to RC9 fixed, memory growth with every commit, a repack that could run the container out of memory in a loop, a stale `index.lock` that blocked writes after a crash, and a deletion that could be lost when a request was abandoned.

## 1.0.0-RC9 - 2026-11-03

- **A repack that runs out of memory is killed in preference to the server.** The repack process now asks the kernel to pick it first when a container hits its memory limit. Without that the kernel picks the largest process, which can be the server. In a 13-hour soak test with a 2 GB repository in a 256 MiB container, the container restarted 7 times, most likely for this reason.
- **A deletion could be lost, leaving the file in git forever.** When a folder is deleted, `dav-server` removes its children one by one and drops the ones still in flight if one fails. A dropped request never reached the code that reports the change, although the file had already been removed from disk. The deletion was then never committed, so the file stayed in git (and would come back if the working tree were ever restored from it). Every file system change and its report now run as one task that a dropped request cannot cancel. Found by the soak test failing about 1 run in 60 on CI.
- **The commit log line says what changed.** `committed update notes/a.md oid=b7bdfcc` replaces `committed oid=<40 hex digits> changes=1`. When several writes are committed together it lists the first five.
- **The push and repack log lines say what they did.** `pushed 4 commits branch=main`, `packed 9 loose objects into a new pack`, and `repacked everything into one pack (26 objects)`.

## 1.0.0-RC8 - 2026-11-03

Found by a soak test that wrote about 80,000 commits into a container with 256 MiB of memory:

- **A big repack can no longer kill the server.** Repacking needs memory in proportion to what it packs. In a repository that was large for its memory limit, it ran the whole container out of memory, which restarted, repacked, and ran out again. The repack now runs in a separate process (`davlog maintain-worker`), so running out of memory fails only the repack: the server keeps serving, and you get a "maintenance failed" email.
- **Most repacks are much smaller.** They pack only the loose objects. Everything is rewritten into one pack only once there are more than `pack_limit` packs.
- **A crash no longer leaves the server stuck.** If davlog was killed in the middle of a commit, it left `.git/index.lock` behind, and every write then returned 503 until someone deleted the file. A lock older than 5 minutes is now removed (with a warning in the log). A newer one is still treated as a person's git command.
- Repacking and pushing use less memory: one packing thread, freed memory handed back to the system, and the commit handle refreshed after a repack so it stops holding the replaced packs open.

## 1.0.0-RC7 - 2026-11-02

- **Memory no longer grows with every commit.** libgit2 kept every tree and commit it read in an in-memory cache, up to 256 MiB. Each commit reads back the trees it has just written, and nothing reads them again, so memory grew by several KB per commit until the process reached the cache limit. A container with a low memory limit was killed for it. These objects are no longer cached. Memory now stays flat: in a 13-minute test with six clients writing at once, it grew from 4 to 6 MiB over about 4,000 commits, where it used to grow by about 8 KB per commit. Commit and read times are unchanged.
- A new test, `tests/memory.rs`, fails if memory grows with the number of commits.

## 1.0.0-RC6 - 2026-11-02

- **Overwriting a file keeps its permissions.** A save is written to a temp file and renamed over the original, and the temp file had default permissions, so saving an executable script over WebDAV dropped its execute bit and git recorded a mode change. The replaced file's permissions are now kept.
- The README is shorter, with fewer long paragraphs.

## 1.0.0-RC5 - 2026-10-31

Two speed fixes, found by measuring request times for the README:

- **Reads and other responses no longer wait 40 ms.** Connections now use `TCP_NODELAY`. Without it, a response sent in two parts (headers, then the body) waited for the client's delayed acknowledgement, so every file download took about 40 ms instead of well under a millisecond.
- **Commits are about ten times faster in a large repository.** RC3 reloaded the whole index from disk before every commit, which cost about 40 ms with 5,000 files. The index is now reloaded only when the file on disk changed, so a commit made outside davlog is still picked up. A save in a 5,000-file repository commits in about 4 ms.
- The README has a new Performance section with the measurements.

## 1.0.0-RC4 - 2026-10-30

A new endpoint for monitoring, and a second round of fixes, found by reviewing failure modes and by a new soak test that has several clients upload, delete, move and copy at once:

- **`GET /readyz`** answers 200 when nothing needs attention and 503, with a list of what is wrong, when pushing is paused, a person has a rebase or merge going, the disk is too full, commits or pushes are failing, or the committer has stopped. `/healthz` still only says the process is alive, and now also shows `commit_failing` and `push_failing`. Neither needs a login, and neither shows file names.
- **Commits no longer fail when files change underneath them.** With several clients writing, staging a folder could race with another request deleting or replacing a file in it, and the request got a 500 even though its change had saved. Staging now retries a few times, and anything still changing is left for the next commit.
- **Logins are cheaper and can no longer stall the server.** An argon2 hash was checked on a core request thread for every request. It is now checked off those threads, at most four at a time, and a good login is remembered for five minutes. A wrong password is never remembered, so every guess still pays the full cost.
- **An empty password or username is rejected at startup** (`DAVLOG_PASSWORD=""` used to let anyone in).
- **A flapping problem no longer floods your inbox.** A condition that kept crossing a threshold (free disk, say) sent an alert and a recovery every few seconds. A recovery is now sent only for an alert that went out, and a problem that returns within an hour of recovering is held back.
- **A client that stops reading a download is cut off** after `limits.body_idle_timeout` instead of holding its connection slot forever.
- **davlog exits if a core part dies.** If the committer, pusher or another background task stopped unexpectedly, the server kept accepting uploads that were never committed. It now exits so the container restarts.
- **Cherry-picks and reverts in progress** now count as a person working in the repository, like rebases and merges.
- A failing `accept()` (out of file descriptors) no longer spins.

## 1.0.0-RC3 - 2026-10-30

Fixes from a review of the code:

- **A commit made outside davlog is no longer undone.** davlog kept its own copy of git's index and never reloaded it, so after a person used git in the repository (a rebase to fix a diverged remote, say), the next davlog commit could record their changes as deletions. It now reloads the index before every commit.
- **A short upload no longer replaces the file.** A chunked upload that announced a length (as macOS Finder does) but sent fewer bytes could replace the real file with the partial data before the error was reported. The upload is now refused and the old file kept.
- **One unreadable file no longer blocks every commit.** A path davlog cannot read is skipped with a warning and the rest of the batch is committed.
- **Shutdown makes its final commit first.** A push stuck on an unresponsive remote could delay or prevent it. Background tasks now get five seconds to stop afterwards.
- **Startup no longer waits on an unresponsive remote.** The check against the remote for an existing repository gives up after five seconds.
- **Repacking no longer fails a commit now and then.** It removed empty object directories that a commit could be writing into.
- **Zero intervals and an empty commit author are rejected** at startup instead of panicking or hanging.
- **The alert for a stuck `.git` state** now mentions a stale `index.lock` or rebase directory.

## 1.0.0-RC2 - 2026-10-29

First release candidate. It has been tested with rclone, the litmus suites and a strict notes-sync client, but not widely used, so please report anything that breaks.

- WebDAV server over a git working tree. Every upload, delete, move and copy becomes a commit, with `per_request`, `debounce` and `interval` commit modes.
- Uploads are written atomically through a temp file, so a commit never sees half a file. `.git` and names that imitate it are hidden, and symlinks are never followed.
- Optional push to a backup remote on a timer. davlog never rebases, merges or force-pushes. If the remote has changes it doesn't know about, it stops pushing, emails you the commands to fix it, and resumes by itself once a push would be a fast-forward.
- Email alerts through a pluggable `Notifier` trait, rate-limited, with "recovered" notices.
- It stands down (writes get `503`) while you have a rebase or merge in progress in its repository.
- Sets itself up: creates the repository on first start, and asks (or exits with code 10 in a container) when the right answer isn't obvious.
- Limits against abuse: file size, free disk and repository size, connections, slow headers and stalled uploads. Failed logins are logged, and the delay on a wrong password is configurable.
- Repacks its own repository in the background without ever deleting an object.
- A Docker image for linux/amd64 on `ghcr.io/cbenning/davlog` (arm64 is not published yet), with Compose files for trying it on localhost and for running it behind Caddy with automatic HTTPS.
