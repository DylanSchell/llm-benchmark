//! Read-only access to the SWE-bench Lite instance suite.
//!
//! Implementations must **not** expose absolute host paths. Callers work purely in
//! relative-path space:
//!
//! ```text
//! <instance_id>/<asset>       e.g. astropy__astropy-6938/eval.sh
//! ```
//!
//! The production implementation is the embedded bundle ([`EmbeddedSource`] in the
//! `benchmark-sweb` crate). Keeping this a trait lets the domain logic stay free of
//! filesystem and build concerns.
//!
//! [`EmbeddedSource`]: https://docs.rs/benchmark-sweb

/// Access to SWE-bench Lite instances and their runtime assets, with no host paths.
pub trait SwebSource: Send + Sync {
    /// Instance ids in the bundle, sorted and de-duplicated.
    fn instance_ids(&self) -> Vec<String>;

    /// All staged files for an instance as instance-relative paths, sorted.
    fn list_files(&self, instance: &str) -> Vec<String>;

    /// Raw bytes for an instance-relative path, or `None` if it does not exist.
    fn read(&self, instance: &str, relative: &str) -> Option<Vec<u8>>;

    /// Whether an instance exists. Defaults to probing its files.
    fn has_instance(&self, instance: &str) -> bool {
        !self.list_files(instance).is_empty()
    }
}
