//! Token refreshes as jobs of the daemon, not of the request that needs one.
//!
//! A provider retires the old refresh token the moment it answers a grant.
//! From then on the new one exists only in the answer, so the way from the
//! grant to the pool and the config file must not end early: not because the
//! client hung up ([`RefreshCoalescer`] runs it as its own task), not because
//! the daemon stops ([`RefreshCoalescer::settle`]).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::forward::RefreshOutcome;
use crate::scheduler::{AccountFingerprint, AccountId};

/// A failed refresh answers later callers with the same credential for this
/// long, so requests do not each send their own to a broken token endpoint.
const FAILURE_REUSE_WINDOW: Duration = Duration::from_secs(60);

/// How long the background pass leaves an account alone after a failed
/// refresh: this long at first, twice as long after each further failure, at
/// most [`RETRY_WAIT_MAX`]. Between one and two ticks of the pass, so the next
/// tick always belongs to another account.
const RETRY_WAIT_FIRST: Duration = Duration::from_secs(15 * 60);
const RETRY_WAIT_MAX: Duration = Duration::from_secs(2 * 60 * 60);

/// One refresh per refresh token at a time, for every provider: the first
/// caller starts a job, later ones wait for the same outcome. The job covers the
/// token grant, the pool update and the config write, and runs to its end
/// even if every caller is gone.
#[derive(Default)]
pub struct RefreshCoalescer {
    /// The Anthropic token endpoint; the others are in the config or on the
    /// account. `None` = the real one.
    token_url: Option<String>,
    jobs: Mutex<Jobs>,
}

#[derive(Default)]
struct Jobs {
    /// Set by [`RefreshCoalescer::settle`]: the daemon is about to exit and
    /// would not see the end of a new refresh.
    closed: bool,
    /// Running jobs, and failed ones within [`FAILURE_REUSE_WINDOW`].
    list: Vec<Job>,
}

/// No `Debug`: it holds the token.
struct Job {
    account: AccountId,
    /// The refresh token it spends, and not the whole credential: an account
    /// that changes in another way while the job runs still has this one, and
    /// a second grant would get the login revoked.
    refresh_token: String,
    /// The credential it was started with. Its success is good for everybody
    /// with the token; anything else only for callers with this credential.
    credential: AccountFingerprint,
    done: watch::Receiver<Option<Done>>,
    task: AbortHandle,
}

struct Done {
    at: tokio::time::Instant,
    outcome: RefreshOutcome,
}

impl Job {
    /// An error means the job died without an outcome.
    fn is_running(&self) -> bool {
        self.done.borrow().is_none() && self.done.has_changed().is_ok()
    }

    /// Whether the job failed a moment ago. A success is over once it is in
    /// the pool: whoever asks later holds a retired credential.
    fn just_failed(&self) -> bool {
        self.done.borrow().as_ref().is_some_and(|done| {
            let failed = matches!(
                done.outcome,
                RefreshOutcome::Permanent { .. } | RefreshOutcome::Failed { .. }
            );
            failed && done.at.elapsed() < FAILURE_REUSE_WINDOW
        })
    }
}

impl RefreshCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Anthropic refreshes go to another token endpoint (staging, tests).
    pub fn with_token_url(token_url: impl Into<String>) -> Self {
        Self {
            token_url: Some(token_url.into()),
            ..Self::default()
        }
    }

    /// Where Anthropic refresh tokens are sent.
    pub fn token_url(&self) -> &str {
        let url = self.token_url.as_deref();
        url.unwrap_or(crate::auth::oauth::TOKEN_URL)
    }

    /// The outcome of spending `refresh_token`: of the job that is already
    /// doing it, or of the one `start` begins now. Dropping this future stops
    /// the waiting, not the job.
    ///
    /// `credential` is the whole credential the caller holds. A job that was
    /// started with another one and brought no tokens says nothing about this
    /// one (the token endpoint may have been corrected since), so this one is
    /// tried after it.
    pub(crate) async fn run<F>(
        &self,
        account: &AccountId,
        refresh_token: &str,
        credential: &AccountFingerprint,
        start: impl Fn() -> F,
    ) -> RefreshOutcome
    where
        F: Future<Output = RefreshOutcome> + Send + 'static,
    {
        loop {
            let (mut done, same) = {
                let mut jobs = self.jobs();
                jobs.list
                    .retain(|job| job.is_running() || job.just_failed());
                let spends_it =
                    |job: &&Job| job.account == *account && job.refresh_token == refresh_token;
                let mut same_token = jobs.list.iter().filter(spends_it);
                // A running job first: its tokens are worth more than the
                // failure that another one left.
                let known = same_token.clone().find(|job| job.is_running());
                let known = known.or_else(|| same_token.find(|job| job.credential == *credential));
                if let Some(job) = known {
                    (job.done.clone(), job.credential == *credential)
                } else if jobs.closed {
                    return RefreshOutcome::Failed { status: None };
                } else {
                    let (sender, done) = watch::channel(None);
                    let work = start();
                    let task = tokio::spawn(async move {
                        let outcome = work.await;
                        let at = tokio::time::Instant::now();
                        sender.send_replace(Some(Done { at, outcome }));
                    });
                    jobs.list.push(Job {
                        account: account.clone(),
                        refresh_token: refresh_token.to_string(),
                        credential: credential.clone(),
                        done: done.clone(),
                        task: task.abort_handle(),
                    });
                    (done, true)
                }
            };
            // No outcome: the job died, and nothing is known about the token.
            let _ = done.wait_for(Option::is_some).await;
            let outcome = done.borrow().as_ref().map(|done| done.outcome.clone());
            let outcome = outcome.unwrap_or(RefreshOutcome::Failed { status: None });
            if same || matches!(outcome, RefreshOutcome::Refreshed(_)) {
                return outcome;
            }
        }
    }

    /// Start no refresh any more and wait for the running ones. Only then may
    /// the process exit: a grant may have rotated its token already.
    pub(crate) async fn settle(&self) {
        let running: Vec<_> = {
            let mut jobs = self.jobs();
            jobs.closed = true;
            jobs.list.iter().map(|job| job.done.clone()).collect()
        };
        for mut done in running {
            // An error means the job died: nothing left to wait for.
            let _ = done.wait_for(Option::is_some).await;
        }
    }

    /// Stop the jobs that outlasted the wait for [`Self::settle`].
    pub(crate) fn abort(&self) {
        for job in &self.jobs().list {
            job.task.abort();
        }
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Which accounts the background pass leaves alone after a failed refresh.
/// It refreshes one account per tick, the one that expires first; without
/// this, one that cannot be refreshed would take every tick. Requests do not
/// ask here: they refresh an expiring token whenever they need it.
#[derive(Default)]
pub struct RefreshRetries {
    waiting: Mutex<HashMap<AccountId, Retry>>,
}

struct Retry {
    /// The failures are this credential's. Any other one starts fresh.
    credential: AccountFingerprint,
    wait: Duration,
    not_before: Instant,
}

impl RefreshRetries {
    pub(crate) fn is_waiting(
        &self,
        account: &AccountId,
        credential: &AccountFingerprint,
        now: Instant,
    ) -> bool {
        self.waiting()
            .get(account)
            .is_some_and(|retry| retry.credential == *credential && now < retry.not_before)
    }

    /// Note a failed refresh; returns how long the account now waits.
    pub(crate) fn failed(
        &self,
        account: &AccountId,
        credential: &AccountFingerprint,
        now: Instant,
    ) -> Duration {
        let mut waiting = self.waiting();
        let wait = waiting
            .get(account)
            .filter(|retry| retry.credential == *credential)
            .map_or(RETRY_WAIT_FIRST, |retry| {
                (retry.wait * 2).min(RETRY_WAIT_MAX)
            });
        waiting.insert(
            account.clone(),
            Retry {
                credential: credential.clone(),
                wait,
                not_before: now + wait,
            },
        );
        wait
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<AccountId, Retry>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    fn account() -> AccountId {
        AccountId("a".into())
    }

    fn credential(digest: &str) -> AccountFingerprint {
        AccountFingerprint {
            identity: "a".into(),
            generation: 1,
            digest: digest.into(),
        }
    }

    /// Runs `outcome` after 50 ms and counts how often it was started.
    async fn refresh(
        refresher: &RefreshCoalescer,
        token: &str,
        starts: &Arc<AtomicUsize>,
        outcome: RefreshOutcome,
    ) -> RefreshOutcome {
        refresh_with(refresher, token, "same", starts, outcome).await
    }

    async fn refresh_with(
        refresher: &RefreshCoalescer,
        token: &str,
        digest: &str,
        starts: &Arc<AtomicUsize>,
        outcome: RefreshOutcome,
    ) -> RefreshOutcome {
        let job = || {
            let (starts, outcome) = (Arc::clone(starts), outcome.clone());
            async move {
                starts.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                outcome
            }
        };
        let credential = credential(digest);
        refresher.run(&account(), token, &credential, job).await
    }

    fn refreshed() -> RefreshOutcome {
        RefreshOutcome::Refreshed(crate::config::AccountCredential::Apikey {
            api_key: "stands for any credential".into(),
        })
    }

    const OUTAGE: RefreshOutcome = RefreshOutcome::Failed {
        status: Some(http::StatusCode::SERVICE_UNAVAILABLE),
    };

    #[tokio::test]
    async fn callers_with_one_token_share_one_job() {
        let refresher = RefreshCoalescer::new();
        let starts = Arc::default();
        let (a, b, other) = tokio::join!(
            refresh(&refresher, "one", &starts, RefreshOutcome::Superseded),
            refresh(&refresher, "one", &starts, OUTAGE),
            refresh(&refresher, "two", &starts, OUTAGE),
        );
        assert!(matches!(a, RefreshOutcome::Superseded));
        assert!(matches!(b, RefreshOutcome::Superseded));
        assert!(matches!(other, RefreshOutcome::Failed { .. }));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    /// The outcome of one account is never another one's, whatever the tokens.
    #[tokio::test]
    async fn accounts_do_not_share_a_job() {
        let refresher = RefreshCoalescer::new();
        let refresh = |name: &str, outcome: RefreshOutcome| {
            let (refresher, account) = (&refresher, AccountId(name.into()));
            async move {
                let job = || {
                    let outcome = outcome.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        outcome
                    }
                };
                let credential = credential("same");
                refresher.run(&account, "token", &credential, job).await
            }
        };
        let (a, b) = tokio::join!(refresh("a", refreshed()), refresh("b", OUTAGE));
        assert!(matches!(a, RefreshOutcome::Refreshed(_)));
        assert!(matches!(b, RefreshOutcome::Failed { .. }));
    }

    /// Two callers have the same refresh token and otherwise not the same
    /// credential. They never spend it at the same time. New tokens are good
    /// for both; a failure, or a job that found its own credential retired and
    /// sent nothing, leaves the other one to try.
    #[tokio::test]
    async fn a_caller_with_another_credential_shares_only_new_tokens() {
        for (first, expected_starts) in [
            (refreshed(), 1),
            (OUTAGE, 2),
            (RefreshOutcome::Superseded, 2),
        ] {
            let refresher = RefreshCoalescer::new();
            let starts = Arc::default();
            let (_, other) = tokio::join!(
                refresh_with(&refresher, "token", "old", &starts, first),
                refresh_with(&refresher, "token", "new", &starts, refreshed()),
            );
            assert!(matches!(other, RefreshOutcome::Refreshed(_)));
            assert_eq!(starts.load(Ordering::SeqCst), expected_starts);
        }
        // The same after the fact: only the same credential shares a failure.
        let refresher = RefreshCoalescer::new();
        let starts = Arc::default();
        refresh_with(&refresher, "token", "old", &starts, OUTAGE).await;
        let other = refresh_with(&refresher, "token", "new", &starts, refreshed()).await;
        assert!(matches!(other, RefreshOutcome::Refreshed(_)));
        let again = refresh_with(&refresher, "token", "old", &starts, refreshed()).await;
        assert!(matches!(again, RefreshOutcome::Failed { .. }));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    /// The token endpoint was corrected after a failure, and a refresh with it
    /// is running. A request from before the correction waits for its tokens
    /// instead of taking the failure that is still kept.
    #[tokio::test]
    async fn a_running_job_comes_before_a_kept_failure() {
        let refresher = RefreshCoalescer::new();
        let starts = Arc::default();
        refresh_with(&refresher, "token", "old", &starts, OUTAGE).await;
        let (_, old) = tokio::join!(
            refresh_with(&refresher, "token", "new", &starts, refreshed()),
            refresh_with(&refresher, "token", "old", &starts, refreshed()),
        );
        assert!(matches!(old, RefreshOutcome::Refreshed(_)));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    /// A failure answers the callers of the next minute too; a success does
    /// not, because it belongs to a credential the pool no longer has.
    #[tokio::test(start_paused = true)]
    async fn only_a_failure_is_reused_after_the_job() {
        let refresher = RefreshCoalescer::new();
        let starts = Arc::default();
        for _ in 0..2 {
            let failed = refresh(&refresher, "bad", &starts, OUTAGE).await;
            assert!(matches!(failed, RefreshOutcome::Failed { status: Some(s) } if s == 503));
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        tokio::time::advance(FAILURE_REUSE_WINDOW).await;
        refresh(&refresher, "bad", &starts, OUTAGE).await;
        assert_eq!(
            starts.load(Ordering::SeqCst),
            2,
            "a minute later it is tried"
        );
        for _ in 0..2 {
            refresh(&refresher, "good", &starts, RefreshOutcome::Superseded).await;
        }
        assert_eq!(starts.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn settle_waits_for_a_job_nobody_waits_for_and_starts_no_other() {
        let refresher = Arc::new(RefreshCoalescer::new());
        let ended = Arc::new(AtomicUsize::new(0));
        let (started, running) = tokio::sync::oneshot::channel();
        let caller = {
            let (refresher, ended) = (Arc::clone(&refresher), Arc::clone(&ended));
            tokio::spawn(async move {
                let started = Mutex::new(Some(started));
                let job = || {
                    let (ended, started) = (Arc::clone(&ended), started.lock().unwrap().take());
                    async move {
                        let _ = started.expect("one start").send(());
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        ended.fetch_add(1, Ordering::SeqCst);
                        RefreshOutcome::Superseded
                    }
                };
                let credential = credential("same");
                refresher.run(&account(), "one", &credential, job).await
            })
        };
        running.await.expect("the job runs");
        caller.abort();
        refresher.settle().await;
        assert_eq!(ended.load(Ordering::SeqCst), 1, "the job ran to its end");

        let starts = Arc::default();
        let late = refresh(&refresher, "two", &starts, RefreshOutcome::Superseded).await;
        assert!(matches!(late, RefreshOutcome::Failed { status: None }));
        assert_eq!(starts.load(Ordering::SeqCst), 0);
    }

    /// A hung token endpoint: the daemon stops waiting, and what is left of
    /// the job must not write after that.
    #[tokio::test]
    async fn a_job_that_outlasts_the_wait_is_stopped() {
        let refresher = Arc::new(RefreshCoalescer::new());
        let caller = {
            let refresher = Arc::clone(&refresher);
            tokio::spawn(async move {
                refresher
                    .run(&account(), "one", &credential("same"), std::future::pending)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waited = tokio::time::timeout(Duration::from_millis(50), refresher.settle()).await;
        assert!(waited.is_err(), "still running");
        refresher.abort();
        let outcome = tokio::time::timeout(Duration::from_secs(5), caller).await;
        let outcome = outcome.expect("the job is stopped").expect("caller");
        assert!(matches!(outcome, RefreshOutcome::Failed { status: None }));
    }

    #[tokio::test]
    async fn a_job_that_panics_fails_its_callers_and_blocks_nobody() {
        let refresher = RefreshCoalescer::new();
        let died = refresher
            .run(&account(), "one", &credential("same"), || async {
                panic!("test")
            })
            .await;
        assert!(matches!(died, RefreshOutcome::Failed { status: None }));
        let starts = Arc::default();
        refresh(&refresher, "one", &starts, RefreshOutcome::Superseded).await;
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        refresher.settle().await;
    }

    #[test]
    fn a_failing_account_waits_longer_each_time_until_its_credential_changes() {
        let retries = RefreshRetries::default();
        let (a, old, new) = (account(), credential("old"), credential("new"));
        let mut now = Instant::now();
        assert!(!retries.is_waiting(&a, &old, now));
        for minutes in [15, 30, 60, 120, 120] {
            let wait = retries.failed(&a, &old, now);
            assert_eq!(wait, Duration::from_secs(minutes * 60));
            assert!(retries.is_waiting(&a, &old, now + wait - Duration::from_secs(1)));
            assert!(!retries.is_waiting(&a, &old, now + wait));
            assert!(
                !retries.is_waiting(&a, &new, now),
                "a new login starts over"
            );
            now += wait;
        }
        assert_eq!(retries.failed(&a, &new, now), RETRY_WAIT_FIRST);
    }
}
