//! Transport supervision: run a transport, and when it stops for any reason
//! (error, panic, or an unexpected clean return) start a fresh instance after
//! an exponentially growing, jittered delay.
//!
//! Design notes:
//!
//! * The supervisor is handed a *factory* returning a future that builds **and**
//!   runs one transport instance. Every attempt therefore starts from clean
//!   state (new sockets, caches, bus subscriptions), and construction failures
//!   are retried just like runtime failures.
//! * Each attempt runs in its own tokio task, so a panic is contained and
//!   reported instead of silently killing the transport for good.
//! * Backoff resets once an attempt has stayed up for `stable_after`, so a
//!   transport that flaps rapidly keeps backing off, while one that ran fine
//!   for hours and then hit a blip retries quickly.
//! * Transports are expected to run forever; returning `Ok(())` is treated as
//!   a failure ("exited unexpectedly") and logged as such.
//! * Dropping/aborting the supervisor task aborts the running attempt.

use std::{
    fmt::Display,
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{task::JoinHandle, time::Instant};

#[derive(Clone, Copy, Debug)]
pub(crate) struct BackoffPolicy {
    /// Delay before the first restart.
    pub initial: Duration,
    /// Upper bound for the delay (before jitter is applied).
    pub max: Duration,
    /// Multiplier applied per consecutive failure.
    pub factor: u32,
    /// Fraction (0.0..=1.0) of the delay randomly shaved off, so that several
    /// transports failing together don't retry in lockstep.
    pub jitter: f64,
    /// An attempt that stays up this long is considered healthy and resets the
    /// failure count.
    pub stable_after: Duration,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(300),
            factor: 2,
            jitter: 0.25,
            stable_after: Duration::from_secs(60),
        }
    }
}

impl BackoffPolicy {
    /// Delay before restart number `consecutive_failures` (1-based).
    /// `jitter_unit` is a value in 0.0..1.0 selecting where in the jitter
    /// window the result lands (injected so this stays deterministic).
    pub(crate) fn delay(&self, consecutive_failures: u32, jitter_unit: f64) -> Duration {
        let exponent = consecutive_failures.saturating_sub(1).min(32);
        let scaled = self
            .initial
            .checked_mul(self.factor.max(1).saturating_pow(exponent))
            .unwrap_or(self.max);
        let capped = scaled.min(self.max);
        let jitter = self.jitter.clamp(0.0, 1.0) * jitter_unit.clamp(0.0, 1.0);
        capped.mul_f64(1.0 - jitter)
    }
}

/// How one attempt ended.
#[derive(Debug)]
enum Outcome {
    Error(anyhow::Error),
    Panicked(String),
    ReturnedOk,
    Cancelled,
}

impl Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Error(e) => write!(f, "failed with error: {:#}", e),
            Outcome::Panicked(msg) => write!(f, "panicked: {}", msg),
            Outcome::ReturnedOk => write!(f, "returned Ok unexpectedly (transports should run forever)"),
            Outcome::Cancelled => write!(f, "task was cancelled"),
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Aborts the wrapped task when dropped, so cancelling the supervisor also
/// stops the transport it is currently running.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn log(level: &str, name: &str, msg: impl Display) {
    eprintln!(
        "{} {:5} supervisor[{}] {}",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
        level,
        name,
        msg
    );
}

/// Cheap jitter source; quality doesn't matter, it only has to differ between
/// transports and between attempts.
fn jitter_unit() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // Scramble the low bits, which are the only ones that vary much.
    let mixed = nanos.wrapping_mul(2654435761) >> 7;
    (mixed % 10_000) as f64 / 10_000.0
}

/// Spawn a supervisor for the transport produced by `factory`. The returned
/// handle never completes on its own; abort it to stop the transport.
pub(crate) fn spawn_supervised<F, Fut>(
    name: impl Into<String>,
    policy: BackoffPolicy,
    mut factory: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let name = name.into();

    tokio::spawn(async move {
        let mut attempt: u64 = 0;
        let mut consecutive_failures: u32 = 0;

        loop {
            attempt += 1;
            log("INFO", &name, format_args!("starting attempt #{}", attempt));
            let started = Instant::now();
            let mut handle = AbortOnDrop(tokio::spawn(factory()));
            let stable_timer = tokio::time::sleep(policy.stable_after);
            tokio::pin!(stable_timer);
            let mut marked_stable = false;

            let result = loop {
                tokio::select! {
                    result = &mut handle.0 => break result,
                    _ = &mut stable_timer, if !marked_stable => {
                        marked_stable = true;
                        if consecutive_failures > 0 {
                            log("INFO", &name, format_args!(
                                "attempt #{} has been up for {:?}; recovered after {} consecutive failure(s), backoff reset",
                                attempt, policy.stable_after, consecutive_failures
                            ));
                        }
                        consecutive_failures = 0;
                    }
                }
            };

            let outcome = match result {
                Ok(Ok(())) => Outcome::ReturnedOk,
                Ok(Err(e)) => Outcome::Error(e),
                Err(join_err) if join_err.is_panic() => {
                    Outcome::Panicked(panic_message(join_err.into_panic()))
                }
                Err(_) => Outcome::Cancelled,
            };

            consecutive_failures += 1;
            let delay = policy.delay(consecutive_failures, jitter_unit());
            log(
                "ERROR",
                &name,
                format_args!(
                    "attempt #{} {} after {:?} (consecutive failures: {}); restarting in {:?}",
                    attempt,
                    outcome,
                    started.elapsed(),
                    consecutive_failures,
                    delay
                ),
            );
            tokio::time::sleep(delay).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    };

    fn policy() -> BackoffPolicy {
        BackoffPolicy {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(8),
            factor: 2,
            jitter: 0.0,
            stable_after: Duration::from_secs(30),
        }
    }

    #[test]
    fn delay_grows_exponentially_and_caps() {
        let p = policy();
        let secs: Vec<u64> = (1..=6).map(|n| p.delay(n, 0.0).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 8, 8]);
        // No overflow with absurd failure counts.
        assert_eq!(p.delay(u32::MAX, 0.0), Duration::from_secs(8));
    }

    #[test]
    fn jitter_only_shortens_and_stays_bounded() {
        let p = BackoffPolicy {
            jitter: 0.25,
            ..policy()
        };
        assert_eq!(p.delay(3, 0.0), Duration::from_secs(4));
        assert_eq!(p.delay(3, 1.0), Duration::from_secs(3));
        for i in 0..100 {
            let d = p.delay(3, i as f64 / 100.0);
            assert!(d >= Duration::from_secs(3) && d <= Duration::from_secs(4));
        }
        assert!(jitter_unit() >= 0.0 && jitter_unit() < 1.0);
    }

    /// Records the (paused-clock) instant of every attempt start.
    fn recording_factory(
        starts: Arc<Mutex<Vec<Instant>>>,
        behaviour: impl Fn(u32) -> Box<dyn FnOnce() -> anyhow::Result<()> + Send> + Send + Sync + 'static,
    ) -> impl FnMut() -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + 'static
    {
        let n = Arc::new(AtomicU32::new(0));
        move || {
            let i = n.fetch_add(1, Ordering::SeqCst) + 1;
            starts.lock().unwrap().push(Instant::now());
            let run = behaviour(i);
            Box::pin(async move { run() })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_after_error_panic_and_ok_return_with_growing_delay() {
        let starts = Arc::new(Mutex::new(vec![]));
        let factory = recording_factory(starts.clone(), |i| match i {
            1 => Box::new(|| Err(anyhow::anyhow!("boom"))),
            2 => Box::new(|| panic!("kaboom")),
            3 => Box::new(|| Ok(())),
            _ => Box::new(|| Err(anyhow::anyhow!("still failing"))),
        });
        let sup = spawn_supervised("test", policy(), factory);
        tokio::time::sleep(Duration::from_secs(40)).await;
        sup.abort();

        let starts = starts.lock().unwrap();
        let gaps: Vec<u64> = starts.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        // error -> 1s, panic -> 2s, Ok -> 4s, then 8s cap.
        assert_eq!(&gaps[..5], &[1, 2, 4, 8, 8]);
    }

    #[tokio::test(start_paused = true)]
    async fn stable_run_resets_backoff() {
        let starts = Arc::new(Mutex::new(vec![]));
        let factory = recording_factory(starts.clone(), |i| match i {
            // Fail fast three times to push the delay up...
            1..=3 => Box::new(|| Err(anyhow::anyhow!("flap"))),
            // ...then (attempt 4) stay up well past `stable_after` before failing.
            _ => Box::new(|| Err(anyhow::anyhow!("late failure"))),
        });
        // Attempt 4 must actually stay up: wrap the factory so it sleeps first.
        let mut inner = factory;
        let n = Arc::new(AtomicU32::new(0));
        let wrapped = move || {
            let i = n.fetch_add(1, Ordering::SeqCst) + 1;
            let fut = inner();
            async move {
                if i == 4 {
                    tokio::time::sleep(Duration::from_secs(45)).await;
                }
                fut.await
            }
        };
        let sup = spawn_supervised("test", policy(), wrapped);
        tokio::time::sleep(Duration::from_secs(120)).await;
        sup.abort();

        let starts = starts.lock().unwrap();
        let gaps: Vec<u64> = starts.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        // 1, 2, 4 after the flaps; attempt 4 runs 45s (> 30s stable) and then the
        // delay is back to 1s rather than 8s.
        assert_eq!(&gaps[..4], &[1, 2, 4, 45 + 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn construction_errors_are_retried() {
        let ok = Arc::new(AtomicBool::new(false));
        let ok2 = ok.clone();
        let n = Arc::new(AtomicU32::new(0));
        let sup = spawn_supervised("test", policy(), move || {
            let i = n.fetch_add(1, Ordering::SeqCst) + 1;
            let ok = ok2.clone();
            async move {
                if i < 3 {
                    return Err(anyhow::anyhow!("db not ready"));
                }
                ok.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
                Ok(())
            }
        });
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(ok.load(Ordering::SeqCst));
        sup.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_supervisor_stops_running_transport() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let d = dropped.clone();
        let sup = spawn_supervised("test", policy(), move || {
            let flag = Flag(d.clone());
            async move {
                let _flag = flag;
                std::future::pending::<anyhow::Result<()>>().await
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!dropped.load(Ordering::SeqCst));
        sup.abort();
        let _ = sup.await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(dropped.load(Ordering::SeqCst));
    }
}
