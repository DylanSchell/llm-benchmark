//! Embedded SWE-bench Lite bundle, compiled into the binary.
//!
//! The bundle is assembled at build time from the pinned SWE-bench task repo (see
//! `swe-bench.manifest.yaml` and `docs/specs/swe-bench-lite.md`). No third-party task
//! content is committed to this repository; it is fetched into `target/`, staged, and
//! embedded by [`rust_embed`].
//!
//! [`EmbeddedSource`] is the production [`SwebSource`]. It exposes only relative-path
//! space — no host paths leak into the domain.

use benchmark_types::SwebSource;
use rust_embed::Embed;

/// The staged SWE-bench bundle produced by `build.rs`.
///
/// The folder is a *relative* path because `rust-embed`'s `compression` feature rejects
/// absolute paths; it resolves relative to this crate (where `Cargo.toml` lives), so
/// this points at `<repo>/target/sweb-bundle`.
#[derive(Embed)]
#[folder = "../../target/sweb-bundle"]
struct Sweb;

/// Instance source backed by the compiled-in bundle.
#[derive(Debug, Default)]
pub struct EmbeddedSource;

impl EmbeddedSource {
    pub fn new() -> Self {
        Self
    }
}

fn instance_of(path: &str) -> Option<&str> {
    path.split('/').next().filter(|segment| !segment.is_empty())
}

fn instance_prefix(instance: &str) -> String {
    format!("{instance}/")
}

impl SwebSource for EmbeddedSource {
    fn instance_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Sweb::iter()
            .filter_map(|path| instance_of(&path).map(str::to_string))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn list_files(&self, instance: &str) -> Vec<String> {
        let prefix = instance_prefix(instance);
        let mut files: Vec<String> = Sweb::iter()
            .filter_map(|path| path.strip_prefix(&prefix).map(str::to_string))
            .collect();
        files.sort();
        files
    }

    fn read(&self, instance: &str, relative: &str) -> Option<Vec<u8>> {
        let key = format!("{}{}", instance_prefix(instance), relative);
        Sweb::get(&key).map(|file| file.data.into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_instances() {
        let source = EmbeddedSource::new();
        let ids = source.instance_ids();
        assert_eq!(ids.len(), 323, "the Lite set is 323 instances");
        assert!(ids.contains(&"astropy__astropy-6938".to_string()));
        assert!(ids.contains(&"sympy__sympy-20590".to_string()));
    }

    #[test]
    fn reads_the_runtime_assets_for_an_instance() {
        let source = EmbeddedSource::new();
        let files = source.list_files("astropy__astropy-6938");
        assert!(files.contains(&"problem_statement.md".to_string()));
        assert!(files.contains(&"eval.sh".to_string()));
        assert!(files.contains(&"tests.json".to_string()));
        assert!(files.contains(&"gold.patch".to_string()));

        let tests = source
            .read("astropy__astropy-6938", "tests.json")
            .expect("tests.json is embedded");
        let text = String::from_utf8_lossy(&tests);
        assert!(text.contains("FAIL_TO_PASS"), "{text}");
        assert!(source
            .read("astropy__astropy-6938", "does-not-exist")
            .is_none());
    }

    #[test]
    fn has_instance_uses_the_bundle() {
        let source = EmbeddedSource::new();
        assert!(source.has_instance("sympy__sympy-20590"));
        assert!(!source.has_instance("not-a-real-instance"));
    }
}
