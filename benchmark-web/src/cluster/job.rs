//! The exercise Job manifest.
//!
//! One Job per exercise: an initContainer copies pi and its extensions out of the agent image
//! into two emptyDirs, the sandbox container is a bounded `sleep`, and the app drives it with the
//! kube exec API. The harness is never injected: it stays in the app pod.

use k8s_openapi::api::batch::v1::Job;
use std::collections::HashMap;

/// The label contract every exercise Job carries (the pod template copies it too).
/// The startup orphan sweep (`cluster::sweep`) selects on it — the test at the bottom of this
/// file pins the manifest to these constants, so a drift fails the suite instead of silently
/// blinding the sweep.
pub const EXERCISE_LABEL_KEY: &str = "app.kubernetes.io/name";
pub const EXERCISE_LABEL_VALUE: &str = "llm-benchmark-exercise";

/// Everything the Job template needs, already resolved by the factory.
pub struct JobSpec<'a> {
    pub name: &'a str,
    pub namespace: &'a str,
    pub sandbox_image: &'a str,
    pub agent_image: &'a str,
    pub service_account: &'a str,
    pub image_pull_secret: Option<&'a str>,
    pub job_timeout_secs: u32,
    pub job_ttl_secs: u32,
    pub environment: &'a HashMap<String, String>,
    /// `Some` maps the tests' httpbin host to the pinned stand-in through the pod's
    /// `hostAliases`; `None` emits no hostAliases entry.
    pub httpbin: Option<&'a benchmark_core::httpbin::HttpbinMapping>,
}

/// Build the typed Job object the kube client creates.
pub fn build_job(spec: &JobSpec<'_>) -> Result<Job, serde_json::Error> {
    // Start from the configured environment and override the variables the pod shape owns.
    // Using a map (rather than appending to the list) means a stale PATH or HOME in config
    // cannot appear twice in the manifest with the last value winning by accident.
    let mut env_map = spec.environment.clone();
    // The sandbox image's own PATH plus the injected agent. Keeping the toolchain entries is what
    // makes the test command work; `/agent` is where pi lands.
    env_map.insert(
        "PATH".to_string(),
        "/agent:/agent-ext/bin:/usr/local/go/bin:/home/runner/.cargo/bin:\
         /home/runner/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            .to_string(),
    );
    // pi's extension resolver reads this instead of hardcoding /usr/lib/node_modules, which the
    // sandbox image uses for the JavaScript track's own global packages.
    env_map.insert(
        "LLMB_PI_NPM_GLOBAL".to_string(),
        "/agent-ext/lib/node_modules".to_string(),
    );
    // pi looks for ~/.pi; an explicit HOME is safer than relying on the image's user entry.
    env_map.insert("HOME".to_string(), "/home/runner".to_string());
    env_map.insert("PI_SKIP_VERSION_CHECK".to_string(), "1".to_string());

    let mut pairs: Vec<(String, String)> = env_map.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let env: Vec<serde_json::Value> = pairs
        .into_iter()
        .map(|(name, value)| serde_json::json!({"name": name, "value": value}))
        .collect();

    let pull_secrets = spec
        .image_pull_secret
        .filter(|s| !s.is_empty())
        .map(|name| vec![serde_json::json!({"name": name})])
        .unwrap_or_default();

    let host_aliases: Vec<serde_json::Value> = spec
        .httpbin
        .map(|mapping| {
            vec![serde_json::json!({
                "ip": mapping.address,
                "hostnames": [mapping.host]
            })]
        })
        .unwrap_or_default();

    let value = serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": spec.name,
            "namespace": spec.namespace,
            "labels": {
                EXERCISE_LABEL_KEY: EXERCISE_LABEL_VALUE,
                "app.kubernetes.io/part-of": "llm-benchmark"
            }
        },
        "spec": {
            // A lost app must not leave a pod behind: backoffLimit 0, a bounded sleep, a hard
            // deadline and a TTL are the four independent bounds.
            "backoffLimit": 0,
            "activeDeadlineSeconds": spec.job_timeout_secs,
            "ttlSecondsAfterFinished": spec.job_ttl_secs,
            "template": {
                "metadata": {
                    "labels": {
                        EXERCISE_LABEL_KEY: EXERCISE_LABEL_VALUE,
                        "app.kubernetes.io/part-of": "llm-benchmark"
                    }
                },
                "spec": {
                    "restartPolicy": "Never",
                    // The main container is a bounded sleep; a prompt cancel should not wait out
                    // Kubernetes' default 30s grace period.
                    "terminationGracePeriodSeconds": 1,
                    "serviceAccountName": spec.service_account,
                    "imagePullSecrets": pull_secrets,
                    "hostAliases": host_aliases,
                    "initContainers": [{
                        "name": "agent",
                        "image": spec.agent_image,
                        "imagePullPolicy": "IfNotPresent",
                        "command": [
                            "sh",
                            "-c",
                            "cp -a /opt/pi/. /agent/ && mkdir -p /agent-ext && cp -a /opt/agent-ext/. /agent-ext/"
                        ],
                        "volumeMounts": [
                            {"name": "agent", "mountPath": "/agent"},
                            {"name": "agent-ext", "mountPath": "/agent-ext"}
                        ]
                    }],
                    "containers": [{
                        "name": "sandbox",
                        "image": spec.sandbox_image,
                        "imagePullPolicy": "IfNotPresent",
                        // Bounded on purpose: if the app loses the Job, the pod exits on its own
                        // and the TTL collects it. `sleep infinity` would leak forever.
                        "command": ["sh", "-c", "sleep 3600"],
                        "env": env,
                        "volumeMounts": [
                            {"name": "agent", "mountPath": "/agent", "readOnly": true},
                            {"name": "agent-ext", "mountPath": "/agent-ext", "readOnly": true},
                            {"name": "workspace", "mountPath": "/workspace"}
                        ],
                        "resources": {
                            "requests": {"cpu": "1", "memory": "2Gi"},
                            "limits": {"cpu": "4", "memory": "4Gi"}
                        }
                    }],
                    "volumes": [
                        {"name": "agent", "emptyDir": {}},
                        {"name": "agent-ext", "emptyDir": {}},
                        {"name": "workspace", "emptyDir": {}}
                    ]
                }
            }
        }
    });

    serde_json::from_value(value)
}

/// The path a command runs in inside the sandbox. `None` uses `/workspace`.
pub fn pod_work_dir(work_dir: Option<&str>) -> &str {
    work_dir.filter(|w| !w.is_empty()).unwrap_or("/workspace")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(env: &'a HashMap<String, String>, name: &'a str) -> JobSpec<'a> {
        JobSpec {
            name,
            namespace: "llm-benchmark",
            sandbox_image: "sandbox:1",
            agent_image: "agent:1",
            service_account: "llm-benchmark",
            image_pull_secret: Some("forgejo-registry"),
            job_timeout_secs: 3600,
            job_ttl_secs: 300,
            environment: env,
            httpbin: None,
        }
    }

    #[test]
    fn job_is_bounded_and_injects_the_agent() {
        let env = HashMap::new();
        let job = build_job(&spec(&env, "bench-abc")).expect("job manifest must serialize");

        let value = serde_json::to_value(&job).unwrap();
        assert_eq!(value["spec"]["backoffLimit"], serde_json::json!(0));
        assert_eq!(
            value["spec"]["activeDeadlineSeconds"],
            serde_json::json!(3600)
        );
        assert_eq!(
            value["spec"]["ttlSecondsAfterFinished"],
            serde_json::json!(300)
        );

        let pod = &value["spec"]["template"]["spec"];
        assert_eq!(pod["initContainers"][0]["image"], "agent:1");
        assert_eq!(pod["containers"][0]["image"], "sandbox:1");
        assert_eq!(pod["containers"][0]["command"][2], "sleep 3600");
        assert_eq!(pod["imagePullSecrets"][0]["name"], "forgejo-registry");
        assert_eq!(pod["serviceAccountName"], "llm-benchmark");
    }

    #[test]
    fn env_carries_the_agent_path_and_the_pod_home() {
        let mut env = HashMap::new();
        env.insert("OPENAI_BASE_URL".to_string(), "https://llm/v1".to_string());
        let job = build_job(&spec(&env, "bench-abc")).unwrap();
        let value = serde_json::to_value(&job).unwrap();
        let vars = value["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap();

        let by_name = |name: &str| -> Option<String> {
            vars.iter()
                .find(|v| v["name"] == name)
                .and_then(|v| v["value"].as_str().map(str::to_string))
        };

        assert_eq!(
            by_name("OPENAI_BASE_URL").as_deref(),
            Some("https://llm/v1")
        );
        assert_eq!(
            by_name("LLMB_PI_NPM_GLOBAL").as_deref(),
            Some("/agent-ext/lib/node_modules")
        );
        assert!(by_name("PATH")
            .unwrap()
            .starts_with("/agent:/agent-ext/bin"));
        assert_eq!(by_name("HOME").as_deref(), Some("/home/runner"));
    }

    #[test]
    fn the_job_and_its_pod_template_carry_the_sweep_label_contract() {
        // The orphan sweep selects Jobs by these constants; if the manifest stops carrying them,
        // the sweep finds nothing and silently stops being a backstop.
        let env = HashMap::new();
        let job = build_job(&spec(&env, "bench-abc")).expect("job manifest must serialize");
        let value = serde_json::to_value(&job).unwrap();
        for labels in [
            &value["metadata"]["labels"],
            &value["spec"]["template"]["metadata"]["labels"],
        ] {
            assert_eq!(
                labels[EXERCISE_LABEL_KEY].as_str(),
                Some(EXERCISE_LABEL_VALUE),
                "the sweep's label selector must match the manifest"
            );
        }
    }

    #[test]
    fn an_empty_pull_secret_means_no_image_pull_secrets() {
        let env = HashMap::new();
        let mut s = spec(&env, "bench-abc");
        s.image_pull_secret = Some("");
        let value = serde_json::to_value(build_job(&s).unwrap()).unwrap();
        assert_eq!(
            value["spec"]["template"]["spec"]["imagePullSecrets"],
            serde_json::json!([])
        );
    }
}
