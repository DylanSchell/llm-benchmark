//! Startup sweep of the exercise Jobs a previous process crashed and left behind.
//!
//! Grading-overlap detaches phase B (grading) from the queue worker: the detached task owns the
//! sandbox handle, and pod teardown relies on `PodSandbox`'s `Drop`. When the web process crashes
//! `Drop` never runs, so the exercise Jobs it owned stay behind in the cluster. This sweep is the
//! backstop: at web startup it lists the exercise-labelled Jobs in the benchmark namespace and
//! deletes the ones older than [`ORPHAN_SWEEP_MAX_AGE`], naming every deletion.
//!
//! Why age works as the orphan test: live runs are tracked in-process only, so under the
//! single-server assumption (one benchmark-web instance owns this namespace) every labelled Job
//! found at startup belongs to a previous process. The threshold guards only the pathological
//! cases — a second server sharing the cluster, or a hand-started Job — and bounds how long a
//! crash-loop leak survives, because the sweep runs at every startup.
//!
//! Deleting the Job is also what collects its pod: the Job controller's pods carry an
//! ownerReference to the Job, and the sweep deletes with background propagation.

use crate::cluster::job::{EXERCISE_LABEL_KEY, EXERCISE_LABEL_VALUE};
use anyhow::{Context, Result};
use benchmark_types::config::{Config, SandboxMode};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, DeleteParams, ListParams};
use kube::Client;
use std::time::Duration;
use tracing::{debug, info, warn};

/// A labelled Job older than this at startup is an orphan of a previous process and is deleted.
///
/// 30 minutes (docs/specs/grading-overlap-plan.md, architecture decision 6) is far above
/// anything a startup sweep can confuse: this process owns no Jobs yet, and the worst-case
/// lifetime of a real exercise (agent 3600 s + eval 1800 s) is unreachable for a Job that
/// predates this process. It is short enough to bound the leak duration when the server
/// crash-loops, since the sweep runs at every startup.
pub const ORPHAN_SWEEP_MAX_AGE: Duration = Duration::from_secs(1800);

/// Upper bound on the whole sweep. The API calls are fast in the deployed shape, but a hung
/// API server must not hold startup hostage: the sweep is a backstop, not a prerequisite.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(30);

/// Sweep the exercise Jobs orphaned by a previous process crash. Runs once, at web startup,
/// before the server accepts traffic.
///
/// Only active in cluster sandbox mode — local mode has no cluster Jobs to sweep. Returns the
/// number of Jobs deleted. The caller is expected to treat an error as non-fatal: the sweep is
/// a backstop, and a leaked Job is still bounded by its own `activeDeadlineSeconds` and TTL
/// until the next startup sweeps again.
pub async fn sweep_orphaned_exercise_jobs(config_path: &str) -> Result<usize> {
    let (config, _from_file) = Config::load_or_default(config_path)
        .with_context(|| format!("failed to load {config_path} for the orphan sweep"))?;
    if config.sandbox.mode != SandboxMode::Cluster {
        debug!("Orphan sweep skipped: sandbox mode is not cluster");
        return Ok(0);
    }

    let sweep = async {
        let client = Client::try_default()
            .await
            .context("failed to build the Kubernetes client for the orphan sweep")?;
        let namespace = &config.sandbox.namespace;
        let jobs: Api<Job> = Api::namespaced(client, namespace);
        let selector = format!("{EXERCISE_LABEL_KEY}={EXERCISE_LABEL_VALUE}");
        let list = jobs
            .list(&ListParams::default().labels(&selector))
            .await
            .with_context(|| format!("failed to list {selector} Jobs in namespace {namespace}"))?;
        let checked = list.items.len();
        let deleted = delete_orphans(&jobs, &list.items, ORPHAN_SWEEP_MAX_AGE).await;
        if deleted > 0 {
            info!(
                "Orphan sweep: deleted {deleted} of {checked} labelled exercise Job(s) in \
                 namespace {namespace} (threshold {}s)",
                ORPHAN_SWEEP_MAX_AGE.as_secs()
            );
        } else {
            debug!(
                "Orphan sweep: no orphaned exercise Jobs in namespace {namespace} \
                 ({checked} labelled Job(s) checked, threshold {}s)",
                ORPHAN_SWEEP_MAX_AGE.as_secs()
            );
        }
        Ok(deleted)
    };

    match tokio::time::timeout(SWEEP_TIMEOUT, sweep).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "orphan sweep did not complete within {}s",
            SWEEP_TIMEOUT.as_secs()
        ),
    }
}

/// The sweep decision for one listed Job: the Job's age when it is an orphan to delete — it
/// carries the exercise label and is **strictly** older than `max_age` — and `None` when it must
/// be kept:
///
/// - no exercise label (a foreign Job in the namespace is not ours to delete);
/// - no creation timestamp (the age is unknowable; keeping is the safe side for a backstop);
/// - a future timestamp (clock skew, not an orphan);
/// - young enough that a second server or a hand-started Job could still own it.
fn orphan_age(job: &Job, now: Timestamp, max_age: Duration) -> Option<Duration> {
    let labels = job.metadata.labels.as_ref()?;
    if labels.get(EXERCISE_LABEL_KEY).map(String::as_str) != Some(EXERCISE_LABEL_VALUE) {
        return None;
    }
    let created = job.metadata.creation_timestamp.as_ref()?.0;
    let age_seconds = now.as_second() - created.as_second();
    if age_seconds < 0 {
        return None;
    }
    let age = Duration::from_secs(age_seconds as u64);
    (age > max_age).then_some(age)
}

/// A Job already collected between the list and the delete (TTL, manual cleanup) is exactly the
/// end state the sweep wants, not a failure.
fn is_not_found(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(status) if status.code == 404)
}

/// Delete every Job in `items` that [`orphan_age`] flags, logging each deletion at info level
/// with the Job name and the reason (batch rule: every item named, never aggregate counts only).
/// Per-Job failures are logged and skipped: the sweep is a best-effort backstop, and one stuck
/// Job must not hide the rest. Returns the number deleted.
async fn delete_orphans(jobs: &Api<Job>, items: &[Job], max_age: Duration) -> usize {
    let now = Timestamp::now();
    let mut deleted = 0;
    for job in items {
        let Some(age) = orphan_age(job, now, max_age) else {
            continue;
        };
        let Some(name) = job.metadata.name.as_deref() else {
            warn!("Orphan sweep: skipping an unnamed orphaned exercise Job (no name to delete)");
            continue;
        };
        match jobs.delete(name, &DeleteParams::background()).await {
            Ok(_) => {
                info!(
                    "Orphan sweep: deleting exercise Job {name} — \
                     {EXERCISE_LABEL_KEY}={EXERCISE_LABEL_VALUE} with age {age}s exceeding the \
                     {threshold}s threshold; it was owned by a previous server process (live runs \
                     are tracked in-process only), and deleting the Job collects its pod",
                    age = age.as_secs(),
                    threshold = max_age.as_secs()
                );
                deleted += 1;
            }
            Err(e) if is_not_found(&e) => {
                debug!("Orphan sweep: exercise Job {name} was already gone");
            }
            Err(e) => {
                warn!(
                    "Orphan sweep: failed to delete orphaned exercise Job {name} (age {}s): {e}",
                    age.as_secs()
                );
            }
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use std::collections::BTreeMap;

    /// A fixed "now" so the age arithmetic in these tests is exact and deterministic.
    fn test_now() -> Timestamp {
        Timestamp::from_second(1_700_000_000).expect("fixed test timestamp")
    }

    fn secs_ago(seconds: i64) -> Timestamp {
        Timestamp::from_second(test_now().as_second() - seconds).expect("valid timestamp")
    }

    fn labelled_job(name: &str, created: Option<Timestamp>) -> Job {
        let mut job = Job::default();
        job.metadata.name = Some(name.to_string());
        job.metadata.labels = Some(BTreeMap::from([(
            EXERCISE_LABEL_KEY.to_string(),
            EXERCISE_LABEL_VALUE.to_string(),
        )]));
        job.metadata.creation_timestamp = created.map(Time::from);
        job
    }

    #[test]
    fn a_stale_labelled_job_is_an_orphan_and_reports_its_age() {
        let job = labelled_job("bench-old", Some(secs_ago(1801)));
        assert_eq!(
            orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE),
            Some(Duration::from_secs(1801)),
            "the age is what the deletion log names"
        );
    }

    #[test]
    fn a_job_exactly_at_the_threshold_is_kept() {
        // "Older than 30 min" is strict: the sweep only deletes what it can prove is stale.
        let job = labelled_job("bench-edge", Some(secs_ago(1800)));
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);
    }

    #[test]
    fn a_young_labelled_job_is_kept() {
        let job = labelled_job("bench-young", Some(secs_ago(60)));
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);
    }

    #[test]
    fn an_unlabelled_job_is_never_an_orphan() {
        // No labels at all, however old.
        let mut job = labelled_job("bench-other", Some(secs_ago(99_999)));
        job.metadata.labels = None;
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);

        // The same key with a different value is not the exercise label either.
        let mut job = labelled_job("bench-other", Some(secs_ago(99_999)));
        job.metadata.labels = Some(BTreeMap::from([(
            "app.kubernetes.io/name".to_string(),
            "some-other-app".to_string(),
        )]));
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);
    }

    #[test]
    fn a_labelled_job_without_a_creation_timestamp_is_kept() {
        // No timestamp means the age is unknowable; keeping is the safe side for a backstop.
        let job = labelled_job("bench-unknown", None);
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);
    }

    #[test]
    fn a_job_stamped_in_the_future_is_kept() {
        // Clock skew between the app and the API server, not an orphan.
        let job = labelled_job("bench-future", Some(secs_ago(-60)));
        assert_eq!(orphan_age(&job, test_now(), ORPHAN_SWEEP_MAX_AGE), None);
    }

    /// Deletes the Jobs a live sweep test created, by name. Unlike the module's `LiveJobsCleanup`
    /// (which deletes the whole labelled collection), this is exact by construction: the test
    /// knows every name up front, so cleanup can never touch a real exercise Job that happens to
    /// be running — these ignored tests must stay safe against a live cluster.
    struct LiveSweepCleanup {
        job_names: Vec<String>,
    }

    impl Drop for LiveSweepCleanup {
        fn drop(&mut self) {
            let names = self.job_names.clone();
            let _ = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("cleanup runtime");
                runtime.block_on(async move {
                    let client = Client::try_default().await.expect("kube client");
                    let jobs: Api<Job> = Api::namespaced(client, "llm-benchmark");
                    for name in &names {
                        let _ = jobs.delete(name, &DeleteParams::background()).await;
                    }
                });
            })
            .join();
        }
    }

    /// Build a minimal exercise-shaped Job for the sweep test. It never needs to run
    /// successfully — the sweep only reads labels and creationTimestamp — but it must be a valid
    /// batch/v1 Job the API server accepts.
    fn sweep_test_job(name: &str, labelled: bool) -> Job {
        let labels = if labelled {
            serde_json::json!({ EXERCISE_LABEL_KEY: EXERCISE_LABEL_VALUE })
        } else {
            serde_json::json!({})
        };
        let value = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": name, "labels": labels },
            "spec": {
                "backoffLimit": 0,
                "ttlSecondsAfterFinished": 600,
                "template": {
                    "spec": {
                        "restartPolicy": "Never",
                        "containers": [{
                            "name": "noop",
                            "image": "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.2",
                            "command": ["sh", "-c", "sleep 60"]
                        }]
                    }
                }
            }
        });
        serde_json::from_value(value).expect("sweep test Job manifest must serialize")
    }

    /// Poll until the API server confirms the Job is gone (background deletion is asynchronous).
    async fn job_is_gone(jobs: &Api<Job>, name: &str) -> bool {
        for _ in 0..20 {
            if jobs.get(name).await.is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        false
    }

    /// End-to-end against the real cluster: the sweep deletes stale labelled Jobs (each one named
    /// in an info log), keeps younger labelled Jobs, and never touches unlabelled Jobs. The
    /// delete decisions below are fed explicit item lists — never a whole-namespace list — so a
    /// real run sharing the namespace can never be touched by this test. Network-gated: needs a
    /// kubeconfig and a reachable API server. Run with:
    ///   KUBECONFIG=~/.kube/config-k3s cargo test -p benchmark-web --lib live_orphan_sweep -- --ignored
    #[tokio::test]
    #[ignore = "requires a kubeconfig and a reachable cluster"]
    async fn live_orphan_sweep_deletes_stale_labelled_jobs_and_keeps_the_rest() {
        use kube::api::PostParams;

        let client = Client::try_default().await.expect("kube client");
        let jobs: Api<Job> = Api::namespaced(client, "llm-benchmark");

        let suffix: String = uuid::Uuid::new_v4()
            .to_string()
            .replace('-', "")
            .chars()
            .take(8)
            .collect();
        let stale_a = format!("llmb-sweep-stale-a-{suffix}");
        let stale_b = format!("llmb-sweep-stale-b-{suffix}");
        let fresh = format!("llmb-sweep-fresh-{suffix}");
        let unlabelled = format!("llmb-sweep-plain-{suffix}");

        // Registered before anything is created, so even a partial failure cleans up.
        let _cleanup = LiveSweepCleanup {
            job_names: vec![
                stale_a.clone(),
                stale_b.clone(),
                fresh.clone(),
                unlabelled.clone(),
            ],
        };

        let job_a = sweep_test_job(&stale_a, true);
        let job_b = sweep_test_job(&stale_b, true);
        let job_fresh = sweep_test_job(&fresh, true);
        let job_plain = sweep_test_job(&unlabelled, false);
        for job in [&job_a, &job_b, &job_fresh, &job_plain] {
            jobs.create(&PostParams::default(), job)
                .await
                .expect("sweep test Job must be created");
        }

        // The label selector matches the labelled Jobs and nothing else. Read-only.
        let selector = format!("{EXERCISE_LABEL_KEY}={EXERCISE_LABEL_VALUE}");
        let listed = jobs
            .list(&ListParams::default().labels(&selector))
            .await
            .expect("labelled Jobs must list");
        let listed_names: Vec<&str> = listed
            .items
            .iter()
            .filter_map(|job| job.metadata.name.as_deref())
            .collect();
        for name in [&stale_a, &stale_b, &fresh] {
            assert!(
                listed_names.contains(&name.as_str()),
                "the label selector must match {name}"
            );
        }
        assert!(
            !listed_names.contains(&unlabelled.as_str()),
            "the label selector must not match the unlabelled Job"
        );

        // Let the creation timestamps settle so "stale" is unambiguous under a 1s threshold.
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Stale labelled Jobs are deleted — each one named in an info log by the sweep itself.
        let deleted = delete_orphans(&jobs, &[job_a, job_b], Duration::from_secs(1)).await;
        assert_eq!(
            deleted, 2,
            "both ~3s-old labelled Jobs exceed the 1s threshold"
        );
        for name in [&stale_a, &stale_b] {
            assert!(
                job_is_gone(&jobs, name).await,
                "orphaned Job {name} must be gone"
            );
        }

        // A younger labelled Job is kept under the real 30-minute threshold.
        let deleted = delete_orphans(&jobs, &[job_fresh], ORPHAN_SWEEP_MAX_AGE).await;
        assert_eq!(
            deleted, 0,
            "a fresh labelled Job must survive the real threshold"
        );
        assert!(
            jobs.get(&fresh).await.is_ok(),
            "the fresh labelled Job must still exist"
        );

        // The unlabelled Job is untouched.
        assert!(
            jobs.get(&unlabelled).await.is_ok(),
            "the unlabelled Job must survive the sweep"
        );
    }
}
