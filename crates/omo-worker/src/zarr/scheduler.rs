//! Shared concurrency and retry policy for native-Zarr remote requests.
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

// T032 fair comparison on fixed live 50x360h samples: concurrency 8 with range merge enabled
// had the lowest median (6,776 ms) and P95 (6,999 ms) among eligible profiles (all 20/20 ok).
const INITIAL_CONCURRENCY: usize = 8;
const MAX_CONCURRENCY: usize = 8;
const MAX_RETRIES: usize = 3;
const DEFAULT_DEADLINE: Duration = Duration::from_secs(120);
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// A cooperative cancellation handle. Clones cancel the same work.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<CancellationState>);
#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    notify: Notify,
}
impl CancellationToken {
    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::AcqRel) {
            self.0.notify.notify_waiters();
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
    async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Error classification from an individual HTTP/object request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestFailure {
    /// Connection failures and HTTP 500, 502, 503, or 504.
    Temporary,
    /// HTTP 429, optionally with a parsed Retry-After delay.
    RateLimited { retry_after: Option<Duration> },
    /// Any response that must not be retried (including authorization and validation errors).
    Permanent(String),
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ScheduleError {
    #[error("request was cancelled")]
    Cancelled,
    #[error("request deadline exceeded")]
    Deadline,
    #[error("request failed permanently: {0}")]
    Permanent(String),
    #[error("temporary request failure after retries were exhausted")]
    RetryExhausted,
}

/// Supplies a value in `[0, 1]` for deterministic, injectable backoff jitter.
pub trait Jitter: Send + Sync {
    fn sample(&self) -> f64;
}

struct DefaultJitter;
impl Jitter for DefaultJitter {
    fn sample(&self) -> f64 {
        let mut bytes = [0_u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            return 0.5;
        }
        let value = u64::from_ne_bytes(bytes) >> 11;
        value as f64 / ((1_u64 << 53) - 1) as f64
    }
}

struct State {
    active: usize,
    limit: usize,
    max_limit: usize,
    successes_since_increase: usize,
}
#[derive(Default)]
struct Counters {
    attempts: AtomicU64,
    retries: AtomicU64,
}
struct Shared {
    state: std::sync::Mutex<State>,
    changed: Notify,
    jitter: Arc<dyn Jitter>,
    counters: Counters,
    listener: std::sync::Mutex<Option<Arc<dyn Fn(SchedulerNotice) + Send + Sync>>>,
}

/// Progress notices emitted when a scheduled request enters or leaves bounded backoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerNotice {
    RateLimited { retry_after_ms: u64 },
    Retrying,
    Resumed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScheduleStats {
    pub attempts: u64,
    pub retries: u64,
}

/// A cloneable scheduler shared by directory, station, and map object requests.
#[derive(Clone)]
pub struct Scheduler {
    shared: Arc<Shared>,
    deadline: Duration,
}

struct ActivePermit<'a> {
    scheduler: &'a Scheduler,
}

impl Drop for ActivePermit<'_> {
    fn drop(&mut self) {
        self.scheduler.release();
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        let limit = std::env::var("OMOBENCH_ZARR_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| (1..=MAX_CONCURRENCY).contains(value));
        match limit {
            Some(limit) => Self::with_limits(Arc::new(DefaultJitter), DEFAULT_DEADLINE, limit, limit),
            None => Self::new(Arc::new(DefaultJitter)),
        }
    }
}
impl Scheduler {
    pub fn new(jitter: Arc<dyn Jitter>) -> Self {
        Self::with_deadline(jitter, DEFAULT_DEADLINE)
    }

    /// `deadline` is the total wall-clock budget, including queueing, requests, and backoff.
    pub fn with_deadline(jitter: Arc<dyn Jitter>, deadline: Duration) -> Self {
        Self::with_limits(jitter, deadline, INITIAL_CONCURRENCY, MAX_CONCURRENCY)
    }

    fn with_limits(
        jitter: Arc<dyn Jitter>,
        deadline: Duration,
        limit: usize,
        max_limit: usize,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: std::sync::Mutex::new(State {
                    active: 0,
                    limit,
                    max_limit,
                    successes_since_increase: 0,
                }),
                changed: Notify::new(),
                jitter,
                counters: Counters::default(),
                listener: std::sync::Mutex::new(None),
            }),
            deadline,
        }
    }

    pub fn concurrency_limit(&self) -> usize {
        self.shared
            .state
            .lock()
            .expect("scheduler state poisoned")
            .limit
    }

    pub fn stats(&self) -> ScheduleStats {
        ScheduleStats {
            attempts: self.shared.counters.attempts.load(Ordering::Relaxed),
            retries: self.shared.counters.retries.load(Ordering::Relaxed),
        }
    }

    pub fn set_listener(&self, listener: Option<Arc<dyn Fn(SchedulerNotice) + Send + Sync>>) {
        *self
            .shared
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }

    fn notify(&self, notice: SchedulerNotice) {
        let listener = self
            .shared
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener(notice);
        }
    }

    /// Runs one logical request, retrying only temporary failures and 429 responses.
    /// The closure is invoked at most four times (initial attempt plus three retries).
    pub async fn run<T, F, Fut>(
        &self,
        cancellation: &CancellationToken,
        mut request: F,
    ) -> Result<T, ScheduleError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, RequestFailure>>,
    {
        let deadline = tokio::time::Instant::now() + self.deadline;
        let mut waiting = false;
        for retry in 0..=MAX_RETRIES {
            if let Err(error) = self.acquire(cancellation, deadline).await {
                if waiting {
                    self.notify(SchedulerNotice::Resumed);
                }
                return Err(error);
            }
            // RAII guard returns the slot even if a caller's outer `select!` drops this future
            // while suspended at `request().await` (e.g. cancellation of an in-flight store call).
            let permit = ActivePermit { scheduler: self };
            self.shared.counters.attempts.fetch_add(1, Ordering::Relaxed);
            let attempt = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Attempt::Failed(ScheduleError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => Attempt::Failed(ScheduleError::Deadline),
                result = request() => match result {
                    Ok(value) => {
                        self.success();
                        Attempt::Success(value)
                    }
                    Err(RequestFailure::RateLimited { retry_after }) => {
                        self.rate_limited();
                        Attempt::Retry {
                            retry_after,
                            rate_limited: true,
                        }
                    }
                    Err(RequestFailure::Temporary) => Attempt::Retry {
                        retry_after: None,
                        rate_limited: false,
                    },
                    Err(RequestFailure::Permanent(message)) => Attempt::Failed(ScheduleError::Permanent(message)),
                }
            };
            drop(permit);
            match attempt {
                Attempt::Success(value) => {
                    if waiting {
                        self.notify(SchedulerNotice::Resumed);
                    }
                    return Ok(value);
                }
                Attempt::Failed(error) => {
                    if waiting {
                        self.notify(SchedulerNotice::Resumed);
                    }
                    return Err(error);
                }
                Attempt::Retry { .. } if retry == MAX_RETRIES => {
                    if waiting {
                        self.notify(SchedulerNotice::Resumed);
                    }
                    return Err(ScheduleError::RetryExhausted);
                }
                Attempt::Retry {
                    retry_after,
                    rate_limited,
                } => {
                    self.shared.counters.retries.fetch_add(1, Ordering::Relaxed);
                    let delay = retry_after.unwrap_or_else(|| self.backoff(retry));
                    if rate_limited {
                        self.notify(SchedulerNotice::RateLimited {
                            retry_after_ms: delay.as_millis().min(u64::MAX as u128) as u64,
                        });
                    } else {
                        self.notify(SchedulerNotice::Retrying);
                    }
                    waiting = true;
                    if let Err(error) = self.wait(delay, deadline, cancellation).await {
                        self.notify(SchedulerNotice::Resumed);
                        return Err(error);
                    }
                }
            }
        }
        if waiting {
            self.notify(SchedulerNotice::Resumed);
        }
        Err(ScheduleError::RetryExhausted)
    }

    async fn acquire(
        &self,
        cancellation: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<(), ScheduleError> {
        loop {
            let changed = self.shared.changed.notified();
            {
                let mut state = self.shared.state.lock().expect("scheduler state poisoned");
                if state.active < state.limit {
                    state.active += 1;
                    return Ok(());
                }
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(ScheduleError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => return Err(ScheduleError::Deadline),
                _ = changed => {}
            }
        }
    }

    fn release(&self) {
        let mut state = self.shared.state.lock().expect("scheduler state poisoned");
        state.active -= 1;
        drop(state);
        self.shared.changed.notify_one();
    }

    fn rate_limited(&self) {
        let mut state = self.shared.state.lock().expect("scheduler state poisoned");
        state.limit = (state.limit / 2).max(1);
        state.successes_since_increase = 0;
        drop(state);
        self.shared.changed.notify_one();
    }

    fn success(&self) {
        let mut state = self.shared.state.lock().expect("scheduler state poisoned");
        state.successes_since_increase += 1;
        if state.successes_since_increase == 8 {
            state.limit = (state.limit + 1).min(state.max_limit);
            state.successes_since_increase = 0;
            drop(state);
            self.shared.changed.notify_one();
        }
    }

    async fn wait(
        &self,
        duration: Duration,
        deadline: tokio::time::Instant,
        cancellation: &CancellationToken,
    ) -> Result<(), ScheduleError> {
        let end = tokio::time::Instant::now() + duration;
        if end > deadline {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(ScheduleError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => Err(ScheduleError::Deadline),
            }
        } else {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(ScheduleError::Cancelled),
                _ = tokio::time::sleep_until(end) => Ok(()),
            }
        }
    }

    fn backoff(&self, retry: usize) -> Duration {
        let base_ms = INITIAL_BACKOFF
            .as_millis()
            .saturating_mul(1_u128 << retry)
            .min(u64::MAX as u128) as u64;
        let jitter = self.shared.jitter.sample().clamp(0.0, 1.0);
        Duration::from_millis(base_ms + (base_ms as f64 * jitter).round() as u64)
    }
}

#[derive(Debug)]
enum Attempt<T> {
    Success(T),
    Retry {
        retry_after: Option<Duration>,
        rate_limited: bool,
    },
    Failed(ScheduleError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixedJitter(f64);
    impl Jitter for FixedJitter {
        fn sample(&self) -> f64 {
            self.0
        }
    }
    fn scheduler(deadline: Duration) -> Scheduler {
        Scheduler::with_deadline(Arc::new(FixedJitter(0.0)), deadline)
    }
    async fn ok() -> Result<usize, RequestFailure> {
        Ok(1)
    }

    #[tokio::test]
    async fn zarr_scheduler_reports_rate_limit_wait_and_resume() {
        use std::sync::Mutex;

        let scheduler = scheduler(Duration::from_secs(10));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&notices);
        scheduler.set_listener(Some(Arc::new(move |notice| {
            captured.lock().unwrap().push(notice);
        })));

        let calls = AtomicUsize::new(0);
        scheduler
            .run(&CancellationToken::default(), || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(RequestFailure::RateLimited {
                        retry_after: Some(Duration::from_millis(25)),
                    })
                } else {
                    Ok(7)
                }
            })
            .await
            .unwrap();

        assert_eq!(
            *notices.lock().unwrap(),
            vec![
                SchedulerNotice::RateLimited { retry_after_ms: 25 },
                SchedulerNotice::Resumed,
            ]
        );

        // Steady-state requests must not emit spurious progress transitions.
        scheduler.run(&CancellationToken::default(), ok).await.unwrap();
        assert_eq!(notices.lock().unwrap().len(), 2);
        scheduler.set_listener(None);
    }

    #[tokio::test]
    async fn zarr_scheduler_enforces_initial_limit_and_recovers_after_eight_successes() {
        let scheduler = scheduler(Duration::from_secs(10));
        assert_eq!(scheduler.concurrency_limit(), INITIAL_CONCURRENCY);

        let calls = AtomicUsize::new(0);
        let result = scheduler
            .run(&CancellationToken::default(), || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(RequestFailure::RateLimited {
                        retry_after: Some(Duration::ZERO),
                    })
                } else {
                    Ok(1)
                }
            })
            .await;
        assert_eq!(result, Ok(1));
        assert_eq!(scheduler.concurrency_limit(), INITIAL_CONCURRENCY / 2);

        for _ in 0..7 {
            scheduler
                .run(&CancellationToken::default(), ok)
                .await
                .unwrap();
        }
        assert_eq!(scheduler.concurrency_limit(), INITIAL_CONCURRENCY / 2 + 1);
    }

    #[tokio::test]
    async fn zarr_scheduler_dropped_inflight_future_releases_permit() {
        use super::Scheduler;
        let scheduler = Scheduler::with_limits(Arc::new(FixedJitter(0.0)), Duration::from_secs(10), 2, 2);
        // Mimic the outer cancellation select in GcsStore dropping `run` mid-HTTP attempt.
        for _ in 0..2 {
            let timed = tokio::time::timeout(
                Duration::from_millis(60),
                scheduler.run(&CancellationToken::default(), || async {
                    std::future::pending::<Result<usize, RequestFailure>>().await
                }),
            )
            .await;
            assert!(timed.is_err(), "never-resolving attempt must hit outer timeout");
        }
        let third = tokio::time::timeout(
            Duration::from_millis(500),
            scheduler.run(&CancellationToken::default(), ok),
        )
        .await;
        assert!(
            matches!(third, Ok(Ok(1))),
            "dropping in-flight attempts leaked scheduler permits: {third:?}"
        );
    }

    #[tokio::test]
    async fn zarr_scheduler_enforces_initial_in_flight_limit() {
        use std::sync::atomic::AtomicUsize;
        let scheduler = scheduler(Duration::from_secs(2));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..9 {
            let scheduler = scheduler.clone();
            let active = active.clone();
            let peak = peak.clone();
            tasks.push(tokio::spawn(async move {
                scheduler
                    .run(&CancellationToken::default(), || {
                        let active = active.clone();
                        let peak = peak.clone();
                        async move {
                            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok::<_, RequestFailure>(())
                        }
                    })
                    .await
                    .unwrap()
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), INITIAL_CONCURRENCY);
    }

    #[tokio::test]
    async fn zarr_scheduler_retries_at_most_three_times() {
        let scheduler = scheduler(Duration::from_secs(10));
        let calls = AtomicUsize::new(0);
        let result = scheduler
            .run(&CancellationToken::default(), || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<usize, _>(RequestFailure::Temporary) }
            })
            .await;
        assert_eq!(result, Err(ScheduleError::RetryExhausted));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(scheduler.stats(), ScheduleStats { attempts: 4, retries: 3 });
    }

    #[test]
    fn zarr_scheduler_profile_limits_do_not_grow_past_requested_cap() {
        for limit in [4, 6, 8] {
            let scheduler = Scheduler::with_limits(
                Arc::new(FixedJitter(0.0)),
                Duration::from_secs(1),
                limit,
                limit,
            );
            assert_eq!(scheduler.concurrency_limit(), limit);
            assert_eq!(scheduler.shared.state.lock().unwrap().max_limit, limit);
        }
    }

    #[tokio::test]
    async fn zarr_scheduler_recovers_to_but_never_above_eight() {
        let scheduler = scheduler(Duration::from_secs(10));
        let calls = AtomicUsize::new(0);
        scheduler
            .run(&CancellationToken::default(), || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(RequestFailure::RateLimited {
                        retry_after: Some(Duration::ZERO),
                    })
                } else {
                    Ok(1)
                }
            })
            .await
            .unwrap();
        assert_eq!(scheduler.concurrency_limit(), INITIAL_CONCURRENCY / 2);

        for _ in 0..16 {
            for _ in 0..8 {
                scheduler
                    .run(&CancellationToken::default(), ok)
                    .await
                    .unwrap();
            }
            assert!(scheduler.concurrency_limit() <= MAX_CONCURRENCY);
        }
        assert_eq!(scheduler.concurrency_limit(), MAX_CONCURRENCY);
    }

    #[tokio::test]
    async fn zarr_scheduler_cancels_while_waiting_for_capacity() {
        let scheduler = scheduler(Duration::from_secs(2));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let mut tasks = Vec::new();

        for _ in 0..INITIAL_CONCURRENCY {
            let scheduler = scheduler.clone();
            let started_tx = started_tx.clone();
            let release = release.clone();
            tasks.push(tokio::spawn(async move {
                scheduler
                    .run(&CancellationToken::default(), || {
                        let started_tx = started_tx.clone();
                        let release = release.clone();
                        async move {
                            let notified = release.notified();
                            let _ = started_tx.send(());
                            notified.await;
                            Ok::<_, RequestFailure>(())
                        }
                    })
                    .await
            }));
        }
        drop(started_tx);
        for _ in 0..INITIAL_CONCURRENCY {
            started_rx.recv().await.unwrap();
        }

        let token = CancellationToken::default();
        let cancel = token.clone();
        let queued = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.run(&token, ok).await })
        };
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(queued.await.unwrap(), Err(ScheduleError::Cancelled));

        release.notify_waiters();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(()));
        }
    }

    #[tokio::test]
    async fn zarr_scheduler_honors_retry_after() {
        let scheduler = scheduler(Duration::from_secs(1));
        let calls = AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let result = scheduler
            .run(&CancellationToken::default(), || async {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err::<usize, _>(RequestFailure::RateLimited {
                        retry_after: Some(Duration::from_millis(40)),
                    })
                } else {
                    ok().await
                }
            })
            .await;
        assert_eq!(result.unwrap(), 1);
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn zarr_scheduler_backoff_is_exponential_and_jittered() {
        let scheduler =
            Scheduler::with_deadline(Arc::new(FixedJitter(1.0)), Duration::from_secs(10));
        assert_eq!(scheduler.backoff(0), Duration::from_secs(1));
        assert_eq!(scheduler.backoff(1), Duration::from_secs(2));
        assert_eq!(scheduler.backoff(2), Duration::from_secs(4));
    }

    #[tokio::test]
    async fn zarr_scheduler_deadline_bounds_request_and_backoff() {
        let scheduler = scheduler(Duration::from_millis(25));
        let result = scheduler
            .run(&CancellationToken::default(), || async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                ok().await
            })
            .await;
        assert_eq!(result, Err(ScheduleError::Deadline));
    }

    #[tokio::test]
    async fn zarr_scheduler_wait_is_cancellable() {
        let scheduler = scheduler(Duration::from_secs(2));
        let token = CancellationToken::default();
        let cancel = token.clone();
        let task = tokio::spawn(async move {
            scheduler
                .run(&token, || async {
                    Err::<usize, _>(RequestFailure::RateLimited {
                        retry_after: Some(Duration::from_secs(1)),
                    })
                })
                .await
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(task.await.unwrap(), Err(ScheduleError::Cancelled));
    }

    #[tokio::test]
    async fn zarr_scheduler_returns_permanent_failures_without_retry() {
        let scheduler = scheduler(Duration::from_secs(1));
        let calls = AtomicUsize::new(0);
        let result = scheduler
            .run(&CancellationToken::default(), || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<usize, _>(RequestFailure::Permanent("forbidden".into())) }
            })
            .await;
        assert_eq!(result, Err(ScheduleError::Permanent("forbidden".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
