pub mod claude;
pub mod claude_message_processor;
pub mod exercise_files;
pub mod pi;
pub mod pi_message_processor;
pub mod reference;
pub mod test_patches;

pub use claude::ClaudeAgent;
pub use claude_message_processor::ClaudeMessageProcessor;
pub use exercise_files::{create_temp_work_dir, materialize_exercise};
pub use pi::PiAgent;
pub use pi_message_processor::PiMessageProcessor;
pub use reference::ReferenceAgent;
pub use test_patches::{
    run_patch_tests, run_remove_disabled_annotations, run_remove_ignore_annotations,
    run_replace_xtest,
};

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{DockerClient, DockerConfig};
    use benchmark_types::agent::Agent;
    use benchmark_types::util::recover_poisoned;
    use std::collections::HashMap;

    fn create_test_docker_client() -> DockerClient {
        let config = DockerConfig {
            image: "test-image:latest".to_string(),
            memory: "1g".to_string(),
            timeout: 300,
            pull_timeout: 1800,
            work_dir: "/workspace".to_string(),
            environment: HashMap::new(),
            per_command_timeout: 600,
            dependency_mirror: None,
            agent_image: None,
            httpbin: None,
        };
        DockerClient::new(config)
    }

    #[test]
    fn test_create_reference_agent() {
        let docker_client = create_test_docker_client();
        let agent = ReferenceAgent::new(docker_client);
        assert_eq!(agent.get_name(), "reference");
    }

    #[test]
    fn test_create_claude_agent() {
        let docker_client = create_test_docker_client();
        let agent = ClaudeAgent::new(docker_client);
        assert_eq!(agent.get_name(), "claude");
    }

    #[test]
    fn test_create_pi_agent() {
        let docker_client = create_test_docker_client();
        let agent = PiAgent::new(docker_client);
        assert_eq!(agent.get_name(), "pi");
    }

    #[test]
    fn test_reference_agent_has_output_consumer() {
        let docker_client = create_test_docker_client();
        let agent = ReferenceAgent::new(docker_client);
        // Setting output consumer should not panic
        agent.set_output_consumer(|msg: &str| {
            let _ = msg;
        });
    }

    #[test]
    fn test_reference_agent_emit_output_with_consumer() {
        let docker_client = create_test_docker_client();
        let agent = ReferenceAgent::new(docker_client);

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_clone = captured.clone();
        agent.set_output_consumer(move |msg: &str| {
            recover_poisoned(captured_clone.lock()).push(msg.to_string());
        });

        // emit_output is internal, but we can verify the consumer was set
        // by checking the internal state
    }

    #[test]
    fn test_agent_trait_is_object_safe() {
        // Verify that Agent trait can be used as a trait object
        let docker_client = create_test_docker_client();
        let agent: Box<dyn Agent + Send + Sync> = Box::new(ReferenceAgent::new(docker_client));
        assert_eq!(agent.get_name(), "reference");
    }
}

/// The phased API's default impls must keep adapters without a verification
/// split (`claude`, the CLI path) on today's monolithic flow: `run_phased_*`
/// wraps the monolithic result as `Complete`, and `finish_verification`
/// delegates to the handle.
#[cfg(test)]
mod phased_defaults_tests {
    use benchmark_types::agent::{Agent, AgentResult, PhasedOutcome, VerificationHandle};
    use benchmark_types::exercise::Exercise;
    use benchmark_types::ExerciseSource;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Minimal agent relying on the trait defaults for the phased methods.
    struct MonolithicAgent {
        exercise_marker: &'static str,
        sweb_marker: &'static str,
    }

    #[async_trait::async_trait]
    impl Agent for MonolithicAgent {
        async fn run_exercise(
            &self,
            _exercise: &Exercise,
            _source: &dyn ExerciseSource,
            _model: &str,
            _thinking_level: Option<&str>,
            _results_dir: &std::path::Path,
        ) -> Result<AgentResult, benchmark_types::agent::AgentError> {
            unreachable!("run_exercise delegates to run_exercise_with_timeout")
        }

        async fn run_exercise_with_timeout(
            &self,
            _exercise: &Exercise,
            _source: &dyn ExerciseSource,
            _model: &str,
            _thinking_level: Option<&str>,
            _results_dir: &std::path::Path,
            _timeout_override_secs: Option<u64>,
        ) -> Result<AgentResult, benchmark_types::agent::AgentError> {
            Ok(AgentResult::builder()
                .exercise_name(self.exercise_marker.to_string())
                .language("rust".to_string())
                .success(true)
                .build())
        }

        async fn run_sweb(
            &self,
            _instance_id: &str,
            _work_dir: &std::path::Path,
            _image: &str,
            _model: &str,
            _thinking_level: Option<&str>,
            _results_dir: &std::path::Path,
            _eval_timeout_secs: u64,
        ) -> Result<AgentResult, benchmark_types::agent::AgentError> {
            Ok(AgentResult::builder()
                .exercise_name(self.sweb_marker.to_string())
                .language("python".to_string())
                .success(true)
                .build())
        }

        fn get_name(&self) -> &str {
            "monolithic-mock"
        }
    }

    /// A handle whose `complete` returns a fixed result — stands in for an
    /// adapter's private handle to prove `finish_verification` delegates.
    struct SentinelHandle {
        marker: &'static str,
    }

    #[async_trait::async_trait]
    impl VerificationHandle for SentinelHandle {
        async fn complete(&self) -> Result<AgentResult, benchmark_types::agent::AgentError> {
            Ok(AgentResult::builder()
                .exercise_name(self.marker.to_string())
                .language("rust".to_string())
                .success(true)
                .grading_duration_ms(Some(7))
                .build())
        }
    }

    fn test_exercise() -> Exercise {
        Exercise {
            name: "two-fer".to_string(),
            language: "rust".to_string(),
            source_file: None,
            test_file: None,
            reference_dir: None,
            metadata: None,
            example_files: vec![],
            solution_files: vec![],
            test_files: vec![],
        }
    }

    struct NullSource;

    impl ExerciseSource for NullSource {
        fn languages(&self) -> Vec<String> {
            vec![]
        }
        fn exercise_names(&self, _language: &str) -> Vec<String> {
            vec![]
        }
        fn list_files(&self, _language: &str, _exercise: &str) -> Vec<String> {
            vec![]
        }
        fn read(&self, _language: &str, _exercise: &str, _relative: &str) -> Option<Vec<u8>> {
            None
        }
    }

    /// The default `run_phased_exercise` runs today's monolithic flow and
    /// wraps the result as `Complete` — zero behavior change for adapters
    /// without a verification split.
    #[tokio::test]
    async fn default_run_phased_exercise_wraps_monolithic_as_complete() {
        let agent = MonolithicAgent {
            exercise_marker: "exercise-ran",
            sweb_marker: "unused",
        };
        let dir = PathBuf::from("/tmp");
        let outcome = agent
            .run_phased_exercise(
                &test_exercise(),
                Arc::new(NullSource),
                "m",
                None,
                &dir,
                None,
            )
            .await
            .expect("default phased exercise must succeed");
        match outcome {
            PhasedOutcome::Complete(result) => {
                assert_eq!(result.exercise_name, "exercise-ran");
                assert!(result.grading_duration_ms.is_none());
            }
            PhasedOutcome::Pending(_) => panic!("default impl must not return Pending"),
        }
    }

    /// The default `run_phased_sweb` likewise wraps the monolithic `run_sweb`.
    #[tokio::test]
    async fn default_run_phased_sweb_wraps_monolithic_as_complete() {
        let agent = MonolithicAgent {
            exercise_marker: "unused",
            sweb_marker: "sweb-ran",
        };
        let dir = PathBuf::from("/tmp");
        let outcome = agent
            .run_phased_sweb("inst-1", &dir, "image", "m", None, &dir, 60)
            .await
            .expect("default phased sweb must succeed");
        match outcome {
            PhasedOutcome::Complete(result) => {
                assert_eq!(result.exercise_name, "sweb-ran");
            }
            PhasedOutcome::Pending(_) => panic!("default impl must not return Pending"),
        }
    }

    /// `finish_verification` delegates to the handle's `complete`.
    #[tokio::test]
    async fn finish_verification_delegates_to_handle() {
        let agent = MonolithicAgent {
            exercise_marker: "unused",
            sweb_marker: "unused",
        };
        let handle: Arc<dyn VerificationHandle> = Arc::new(SentinelHandle { marker: "graded" });
        let result = agent.finish_verification(handle).await.unwrap();
        assert_eq!(result.exercise_name, "graded");
        assert_eq!(result.grading_duration_ms, Some(7));
    }
}
