//! Alert events and the sink that carries them out of the server.
//! (Notifiers, the rate limiter and the dispatcher are added with the email channel.)

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::FutureExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, error, warn};

pub mod email;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Error,
    Recovered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    PushPaused,
    PushFailing,
    CommitFailed,
    RepoBadState,
    ForeignGitState,
    DiskLow,
    MaintenanceFailed,
    /// A core part of the server (the committer, the HTTP server, a background task) died.
    ComponentStopped,
    Recovered(Box<EventKind>),
}

impl EventKind {
    pub fn key(&self) -> &'static str {
        match self {
            EventKind::PushPaused => "push_paused",
            EventKind::PushFailing => "push_failing",
            EventKind::CommitFailed => "commit_failed",
            EventKind::RepoBadState => "repo_bad_state",
            EventKind::ForeignGitState => "foreign_git_state",
            EventKind::DiskLow => "disk_low",
            EventKind::MaintenanceFailed => "maintenance_failed",
            EventKind::ComponentStopped => "component_stopped",
            EventKind::Recovered(_) => "recovered",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub kind: EventKind,
    pub severity: Severity,
    pub summary: String,
    pub details: String,
    pub at: SystemTime,
}

impl Event {
    pub fn new(
        kind: EventKind,
        severity: Severity,
        summary: impl Into<String>,
        details: impl Into<String>,
    ) -> Self {
        Event {
            kind,
            severity,
            summary: summary.into(),
            details: details.into(),
            at: SystemTime::now(),
        }
    }
}

/// Where the server sends alerts. Must never block the caller.
pub trait AlertSink: Send + Sync {
    fn alert(&self, event: Event);
}

/// Longest a single notifier gets to deliver one event.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// How many events one notifier may have waiting. The rate limiter keeps this far from
/// being reached unless a notifier hangs; then the oldest events stay queued and newer
/// ones are dropped with a warning, so the queue cannot grow without bound.
const QUEUE_LIMIT: usize = 64;

/// Longest `Dispatcher::drain` waits, for all notifiers together: one send timeout, and a
/// little more for the reply.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(SEND_TIMEOUT.as_secs() + 5);

/// A channel that can deliver an alert (email, webhook, ...).
pub trait Notifier: Send + Sync {
    fn name(&self) -> &str;

    fn send<'a>(
        &'a self,
        event: &'a Event,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
}

/// A problem that comes back within this long of the last alert for it (sent before its
/// recovery) is held back instead of being reported again straight away, so a condition that
/// flaps around a threshold sends at most one alert and one recovery per hour instead of an
/// email every few seconds. Callers raise an alert on every check while a problem lasts, so
/// one that is held back goes out once the guard has passed.
pub const FLAP_GUARD: Duration = Duration::from_secs(3600);

struct KeyState {
    last_sent: Instant,
    /// True from an alert until its recovery.
    active: bool,
}

/// Lets the first event for a key through at once, then at most one reminder per period
/// while the problem lasts. A recovery is reported only for an alert that went out.
pub struct RateLimiter {
    period: Duration,
    guard: Duration,
    keys: HashMap<String, KeyState>,
}

impl RateLimiter {
    pub fn new(period: Duration) -> Self {
        RateLimiter {
            period,
            guard: period.min(FLAP_GUARD),
            keys: HashMap::new(),
        }
    }

    pub fn allow(&mut self, key: &str, now: Instant) -> bool {
        if let Some(state) = self.keys.get(key) {
            let wait = if state.active {
                self.period
            } else {
                self.guard
            };
            if now.duration_since(state.last_sent) < wait {
                return false;
            }
        }
        self.keys.insert(
            key.to_string(),
            KeyState {
                last_sent: now,
                active: true,
            },
        );
        true
    }

    /// True if a recovery for `key` should be sent now.
    pub fn recovered(&mut self, key: &str, _now: Instant) -> bool {
        match self.keys.get_mut(key) {
            Some(state) if state.active => {
                state.active = false;
                true
            }
            _ => false,
        }
    }
}

/// Fans events out to every notifier without ever blocking the caller. Each notifier
/// has its own bounded queue and worker, so a slow or hanging one delays only itself.
pub struct Dispatcher {
    limiter: std::sync::Mutex<RateLimiter>,
    workers: Vec<(String, mpsc::Sender<WorkerMsg>)>,
}

enum WorkerMsg {
    Event(Event),
    /// Answered once everything queued before it has been handled.
    Sync(tokio::sync::oneshot::Sender<()>),
}

impl Dispatcher {
    pub fn spawn(notifiers: Vec<Arc<dyn Notifier>>, rate_limit: Duration) -> Dispatcher {
        let workers = notifiers
            .into_iter()
            .map(|notifier| {
                let (tx, mut rx) = mpsc::channel::<WorkerMsg>(QUEUE_LIMIT);
                let name = notifier.name().to_string();
                tokio::spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        let event = match msg {
                            WorkerMsg::Event(event) => event,
                            WorkerMsg::Sync(done) => {
                                let _ = done.send(());
                                continue;
                            }
                        };
                        // A panic in a notifier costs this one event. Without the catch it
                        // would end the worker, and the channel would lose every later alert.
                        let send = AssertUnwindSafe(notifier.send(&event)).catch_unwind();
                        match tokio::time::timeout(SEND_TIMEOUT, send).await {
                            Ok(Ok(Ok(()))) => {
                                debug!(notifier = notifier.name(), "alert delivered")
                            }
                            Ok(Ok(Err(e))) => {
                                warn!(notifier = notifier.name(), error = %e, "alert delivery failed")
                            }
                            Ok(Err(_)) => {
                                error!(notifier = notifier.name(), "the notifier panicked; alert lost")
                            }
                            Err(_) => warn!(notifier = notifier.name(), "alert delivery timed out"),
                        }
                    }
                });
                (name, tx)
            })
            .collect();
        Dispatcher {
            limiter: std::sync::Mutex::new(RateLimiter::new(rate_limit)),
            workers,
        }
    }
}

impl AlertSink for Dispatcher {
    fn alert(&self, event: Event) {
        let pass = {
            let mut limiter = self.limiter.lock().unwrap_or_else(|p| p.into_inner());
            match &event.kind {
                EventKind::Recovered(inner) => limiter.recovered(inner.key(), Instant::now()),
                kind => limiter.allow(kind.key(), Instant::now()),
            }
        };
        if !pass {
            debug!(kind = event.kind.key(), "alert suppressed by rate limit");
            return;
        }
        for (name, worker) in &self.workers {
            if worker.try_send(WorkerMsg::Event(event.clone())).is_err() {
                warn!(
                    notifier = name.as_str(),
                    kind = event.kind.key(),
                    "the notifier's queue is full or closed; alert dropped"
                );
            }
        }
    }
}

impl Dispatcher {
    /// Wait until every event queued so far has been delivered, failed or timed out.
    /// Call before exiting so a last alert is not lost. All notifiers are waited for side
    /// by side, for at most `DRAIN_TIMEOUT` in total.
    pub async fn drain(&self) {
        // Queueing the marker can itself wait, behind a full queue, so it is inside the
        // deadline too.
        let waits = self.workers.iter().map(|(_, worker)| async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if worker.send(WorkerMsg::Sync(tx)).await.is_ok() {
                let _ = rx.await;
            }
        });
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, futures_util::future::join_all(waits)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Mock {
        name: &'static str,
        behaviour: Behaviour,
        events: Mutex<Vec<Event>>,
    }

    enum Behaviour {
        Ok,
        Fail,
        Hang,
        /// Panics on the first event, then delivers.
        PanicOnce(std::sync::atomic::AtomicBool),
    }

    impl Mock {
        fn new(name: &'static str, behaviour: Behaviour) -> Arc<Self> {
            Arc::new(Mock {
                name,
                behaviour,
                events: Mutex::new(Vec::new()),
            })
        }

        fn count(&self) -> usize {
            self.events.lock().unwrap().len()
        }
    }

    impl Notifier for Mock {
        fn name(&self) -> &str {
            self.name
        }

        fn send<'a>(
            &'a self,
            event: &'a Event,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                match self.behaviour {
                    Behaviour::Ok => {
                        self.events.lock().unwrap().push(event.clone());
                        Ok(())
                    }
                    Behaviour::Fail => anyhow::bail!("boom"),
                    Behaviour::Hang => std::future::pending().await,
                    Behaviour::PanicOnce(ref panicked) => {
                        if !panicked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            panic!("a bug in a notifier");
                        }
                        self.events.lock().unwrap().push(event.clone());
                        Ok(())
                    }
                }
            })
        }
    }

    fn event(kind: EventKind) -> Event {
        Event::new(kind, Severity::Error, "summary", "details")
    }

    async fn wait_for(mut cond: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if cond() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("condition not met");
    }

    #[test]
    fn rate_limiter_first_passes_then_blocks_until_period() {
        let mut rl = RateLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(rl.allow("k", t0));
        assert!(!rl.allow("k", t0 + Duration::from_secs(59)));
        assert!(rl.allow("k", t0 + Duration::from_secs(60)));
        assert!(!rl.allow("k", t0 + Duration::from_secs(61)));
    }

    #[test]
    fn rate_limiter_is_per_key() {
        let mut rl = RateLimiter::new(Duration::from_secs(24 * 3600));
        let t0 = Instant::now();
        assert!(rl.allow("a", t0));
        assert!(rl.allow("b", t0));
        assert!(!rl.allow("a", t0));
    }

    #[test]
    fn recovery_is_only_reported_for_an_alert_that_was_sent() {
        let mut rl = RateLimiter::new(Duration::from_secs(3600));
        let t0 = Instant::now();
        assert!(!rl.recovered("k", t0), "nothing was alerted");
        assert!(rl.allow("k", t0));
        assert!(rl.recovered("k", t0 + Duration::from_secs(5)));
        assert!(
            !rl.recovered("k", t0 + Duration::from_secs(6)),
            "already reported"
        );
    }

    #[test]
    fn a_new_problem_right_after_recovery_waits_out_the_flap_guard() {
        let mut rl = RateLimiter::new(Duration::from_secs(24 * 3600));
        let t0 = Instant::now();
        assert!(rl.allow("k", t0));
        assert!(rl.recovered("k", t0 + Duration::from_secs(30)));
        assert!(
            !rl.allow("k", t0 + Duration::from_secs(60)),
            "flapping: held back"
        );
        assert!(
            rl.allow("k", t0 + FLAP_GUARD + Duration::from_secs(1)),
            "a later problem is reported"
        );
    }

    #[test]
    fn the_guard_never_exceeds_the_configured_period() {
        let mut rl = RateLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(rl.allow("k", t0));
        assert!(rl.recovered("k", t0 + Duration::from_secs(1)));
        assert!(rl.allow("k", t0 + Duration::from_secs(61)));
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_follows_an_alert_and_a_later_problem_is_reported_again() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(24 * 3600));
        d.alert(event(EventKind::PushPaused));
        wait_for(|| mock.count() == 1).await;
        d.alert(event(EventKind::PushPaused)); // suppressed: same problem, inside the period
        d.alert(event(EventKind::Recovered(Box::new(EventKind::PushPaused))));
        wait_for(|| mock.count() == 2).await;
        tokio::time::advance(FLAP_GUARD + Duration::from_secs(1)).await;
        d.alert(event(EventKind::PushPaused)); // a real new problem, long after
        wait_for(|| mock.count() == 3).await;
        let kinds: Vec<_> = mock
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.kind.clone())
            .collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::PushPaused,
                EventKind::Recovered(Box::new(EventKind::PushPaused)),
                EventKind::PushPaused
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_problem_does_not_flood_the_inbox() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(24 * 3600));
        for _ in 0..20 {
            d.alert(event(EventKind::DiskLow));
            d.alert(event(EventKind::Recovered(Box::new(EventKind::DiskLow))));
            tokio::time::advance(Duration::from_secs(30)).await;
        }
        d.drain().await;
        assert_eq!(
            mock.count(),
            2,
            "one alert and one recovery, not forty emails"
        );
    }

    /// The case that went unreported: a problem, its recovery, and the problem again soon
    /// after. Raised again on every check (as the callers do), it is held back only until
    /// the guard has passed, then sent, and its later recovery is sent too.
    #[tokio::test(start_paused = true)]
    async fn a_problem_that_returns_soon_after_its_recovery_is_reported_once_the_guard_passes() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(24 * 3600));
        d.alert(event(EventKind::DiskLow));
        d.alert(event(EventKind::Recovered(Box::new(EventKind::DiskLow))));
        // back 15 minutes later, and still there at every 30 s check after that
        tokio::time::advance(Duration::from_secs(15 * 60)).await;
        let mut waited = Duration::ZERO;
        while waited <= FLAP_GUARD {
            d.alert(event(EventKind::DiskLow));
            tokio::time::advance(Duration::from_secs(30)).await;
            waited += Duration::from_secs(30);
        }
        d.drain().await;
        assert_eq!(mock.count(), 3, "alert, recovery, and the alert again");
        d.alert(event(EventKind::Recovered(Box::new(EventKind::DiskLow))));
        d.drain().await;
        assert_eq!(mock.count(), 4, "and its recovery");
    }

    /// Every kind gets a reminder once per period while the problem lasts, when the caller
    /// raises it on every check.
    #[tokio::test(start_paused = true)]
    async fn a_lasting_problem_of_any_kind_gets_a_reminder_each_period() {
        let period = Duration::from_secs(3600);
        for kind in [
            EventKind::DiskLow,
            EventKind::CommitFailed,
            EventKind::ForeignGitState,
            EventKind::PushPaused,
            EventKind::PushFailing,
            EventKind::MaintenanceFailed,
        ] {
            let mock = Mock::new("m", Behaviour::Ok);
            let d = Dispatcher::spawn(vec![mock.clone()], period);
            // checked every 30 s for 2.5 periods
            for _ in 0..(5 * 60) {
                d.alert(event(kind.clone()));
                tokio::time::advance(Duration::from_secs(30)).await;
            }
            d.drain().await;
            assert_eq!(mock.count(), 3, "{kind:?}: the alert and two reminders");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_recovery_for_an_alert_that_never_went_out_is_not_sent() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(3600));
        d.alert(event(EventKind::Recovered(Box::new(
            EventKind::CommitFailed,
        ))));
        d.drain().await;
        assert_eq!(mock.count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reminder_passes_after_the_rate_limit_period() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(3600));
        d.alert(event(EventKind::PushPaused));
        wait_for(|| mock.count() == 1).await;
        tokio::time::advance(Duration::from_secs(3601)).await;
        d.alert(event(EventKind::PushPaused));
        wait_for(|| mock.count() == 2).await;
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_never_blocks_caller_and_sends_to_all_notifiers() {
        let slow = Mock::new("slow", Behaviour::Hang);
        let fast = Mock::new("fast", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![slow.clone(), fast.clone()], Duration::from_secs(1));
        // alert() is synchronous: it returns at once even though one notifier hangs
        d.alert(event(EventKind::CommitFailed));
        wait_for(|| fast.count() == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_survives_failing_notifier() {
        let bad = Mock::new("bad", Behaviour::Fail);
        let good = Mock::new("good", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![bad, good.clone()], Duration::from_secs(1));
        d.alert(event(EventKind::CommitFailed));
        d.alert(event(EventKind::RepoBadState));
        wait_for(|| good.count() == 2).await;
    }

    #[tokio::test(start_paused = true)]
    async fn drain_waits_until_queued_events_were_delivered() {
        let mock = Mock::new("m", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![mock.clone()], Duration::from_secs(1));
        d.alert(event(EventKind::CommitFailed));
        d.alert(event(EventKind::RepoBadState));
        d.drain().await;
        assert_eq!(
            mock.count(),
            2,
            "everything queued before drain() was delivered"
        );
    }

    /// A notifier that panics loses that one event, not every later one.
    #[tokio::test(start_paused = true)]
    async fn a_notifier_that_panics_still_gets_later_events() {
        let flaky = Mock::new("flaky", Behaviour::PanicOnce(false.into()));
        let d = Dispatcher::spawn(vec![flaky.clone()], Duration::from_secs(1));
        d.alert(event(EventKind::CommitFailed));
        d.alert(event(EventKind::RepoBadState));
        d.drain().await;
        assert_eq!(flaky.count(), 1, "the event after the panic was delivered");
        d.alert(event(EventKind::DiskLow));
        d.drain().await;
        assert_eq!(flaky.count(), 2);
    }

    /// Notifiers are drained side by side against one deadline, so two stuck ones do not
    /// add up their timeouts at shutdown.
    #[tokio::test(start_paused = true)]
    async fn drain_waits_for_all_notifiers_at_once() {
        let a = Mock::new("a", Behaviour::Hang);
        let b = Mock::new("b", Behaviour::Hang);
        let d = Dispatcher::spawn(vec![a, b], Duration::from_secs(1));
        // two events each: each worker needs two send timeouts to get through its queue
        d.alert(event(EventKind::CommitFailed));
        d.alert(event(EventKind::RepoBadState));
        let started = Instant::now();
        d.drain().await;
        assert_eq!(started.elapsed(), DRAIN_TIMEOUT);
    }

    /// A notifier that hangs holds a bounded number of events; the rest are dropped, and
    /// the caller and the other notifiers are unaffected.
    #[tokio::test(start_paused = true)]
    async fn a_hung_notifier_has_a_bounded_queue() {
        let hang = Mock::new("hang", Behaviour::Hang);
        let good = Mock::new("good", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![hang, good.clone()], Duration::from_millis(1));
        let sent = QUEUE_LIMIT * 3;
        for _ in 0..sent {
            d.alert(event(EventKind::CommitFailed));
            // step past the rate limit so that every alert reaches the queues
            tokio::time::advance(Duration::from_millis(2)).await;
        }
        wait_for(|| good.count() == sent).await;
        let queued = d.workers[0].1.max_capacity() - d.workers[0].1.capacity();
        assert_eq!(queued, QUEUE_LIMIT, "the queue filled and no more");
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_send_times_out() {
        let hang = Mock::new("hang", Behaviour::Hang);
        let good = Mock::new("good", Behaviour::Ok);
        let d = Dispatcher::spawn(vec![hang, good.clone()], Duration::from_secs(1));
        d.alert(event(EventKind::CommitFailed));
        wait_for(|| good.count() == 1).await;
        // the hanging send is abandoned after the timeout, so later events still flow
        tokio::time::advance(SEND_TIMEOUT + Duration::from_secs(1)).await;
        d.alert(event(EventKind::RepoBadState));
        wait_for(|| good.count() == 2).await;
    }
}
