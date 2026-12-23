//! `dataset-collect` — collect and verify the embed-ready dataset bundles.
//!
//! This is the collect flow of docs/specs/dataset-bundle-mirroring.md §4: the
//! place that owns everything that talks to the internet and everything that
//! transforms. It is a thin CLI over the same entry points the build scripts
//! already call — `benchmark-exercises-build::fetch_language`/`assemble_from`,
//! `benchmark-sweb-build::fetch_tasks`/`assemble_from` and
//! `benchmark-qa-build::repin::stage_dataset` — so no fetching, downloading,
//! decryption, parquet decoding or verification logic is reimplemented here.
//!
//! Excluded from the root workspace (root `Cargo.toml`, `exclude = ["tools"]`)
//! so the app build does not compile the sourcing stack (parquet, arrow, zip,
//! csv); it has its own committed `Cargo.lock`.
//!
//! Subcommands:
//!
//! * `collect` — fetch, convert, verify every pin, stage and tar the three
//!   families, print a reviewable digest/count manifest, and emit the
//!   `datasets.lock.yaml` transport lock (§3.5) to stdout or to `--lock PATH`.
//!   It never commits that lock and never rewrites a family lock.
//! * `verify` — re-derive the three bundles and diff them against the three
//!   committed locks, reporting drift. It never rewrites a lock and exits
//!   non-zero on drift.
//! * `publish` / `unpublish` — move bytes to and from the Forgejo package
//!   registry. Both are dry runs unless `--execute` is passed, and `publish`
//!   refuses to upload an artifact whose sha256 is not the one the lock
//!   records. See `publish.rs` for why the registry's missing listing API makes
//!   a careful default necessary.
//!
//! Offline mode reuses the established per-family environment variables
//! (`LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE`); no new ones are invented.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};

mod bundle;
mod collect;
mod fingerprint;
mod lockfile;
mod publish;
mod verify;

#[derive(Parser)]
#[command(
    name = "dataset-collect",
    version,
    about = "Collect and verify the embed-ready dataset bundles",
    long_about = "Thin CLI over the benchmark-*-build crates: `collect` stages and tars the \
three dataset families and prints a digest/count manifest; `verify` re-derives them and diffs \
against the committed locks; `publish`/`unpublish` move those bytes to and from the mirror. \
No subcommand rewrites a lock, and `publish`/`unpublish` are dry runs unless --execute is given."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch, convert, verify every pin, stage and tar the three families, then
    /// print a digest/count manifest of what was produced.
    Collect {
        /// Forbid network access for every family (the per-family
        /// LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE env vars also apply).
        #[arg(long)]
        offline: bool,

        /// Also write the transport lock to this path instead of only printing
        /// it. Nothing here commits it: reviewing and committing
        /// `datasets.lock.yaml` is a separate act. Mutually exclusive with
        /// `--family`, which cannot produce a complete lock.
        #[arg(long, value_name = "PATH")]
        lock: Option<PathBuf>,

        /// Collect one family only (exercism, swebench or qa). Used by a build
        /// script that has to fall back to upstream for exactly one family.
        #[arg(long, value_name = "NAME")]
        family: Option<String>,
    },
    /// Re-derive the three bundles and diff them against the committed locks.
    /// Reports drift; never rewrites a lock; exits non-zero on drift.
    Verify {
        /// Re-derive from caches only (the per-family
        /// LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE env vars also apply).
        #[arg(long)]
        offline: bool,
    },
    /// Upload the bundles described by the transport lock to the mirror.
    ///
    /// Dry run unless --execute is given. Each local artifact's sha256 is
    /// checked against the lock before anything is uploaded, in both modes.
    Publish {
        /// Transport lock to read (default: datasets.lock.yaml at the repo root).
        #[arg(long, value_name = "PATH")]
        lock: Option<PathBuf>,

        /// Publish one family only. Defaults to every family in the lock.
        #[arg(long, value_name = "NAME")]
        family: Option<String>,

        /// Actually upload. Without this the command validates and prints its
        /// plan and touches nothing.
        #[arg(long)]
        execute: bool,

        /// Environment variable holding the registry token (default: FORGEJO_TOKEN).
        #[arg(long, value_name = "NAME", default_value = crate::publish::DEFAULT_TOKEN_ENV)]
        token_env: String,
    },
    /// Delete one published version from the mirror.
    ///
    /// Deletion is version-level only: this registry has no package-level
    /// delete, so reversing an N-version publish takes N calls.
    Unpublish {
        #[arg(long)]
        package: String,

        #[arg(long)]
        version: String,

        /// Base URL of the registry (default: the one in the transport lock).
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,

        /// Transport lock to read the base URL from (default: datasets.lock.yaml).
        #[arg(long, value_name = "PATH")]
        lock: Option<PathBuf>,

        /// Actually delete. Without this the command prints the URL only.
        #[arg(long)]
        execute: bool,

        #[arg(long, value_name = "NAME", default_value = crate::publish::DEFAULT_TOKEN_ENV)]
        token_env: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dataset-collect failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Collect {
            offline,
            lock,
            family,
        } => collect::run(offline, lock.as_deref(), family.as_deref()),
        Command::Verify { offline } => verify::run(offline),
        Command::Publish {
            lock,
            family,
            execute,
            token_env,
        } => {
            let lock_path = lock.unwrap_or_else(|| bundle::repo_root().join("datasets.lock.yaml"));
            publish::run(publish::Request {
                lock_path: &lock_path,
                family: family.as_deref(),
                execute,
                token_env: &token_env,
            })
        }
        Command::Unpublish {
            package,
            version,
            base_url,
            lock,
            execute,
            token_env,
        } => {
            // Without an explicit --base-url the lock is the authority for what
            // "the mirror" means, so the two commands cannot disagree about it.
            let base = unpublish_base(base_url, lock)?;
            publish::unpublish(&base, &package, &version, execute, &token_env)
        }
    }
}

/// Resolve where "the mirror" means for `unpublish`: an explicit `--base-url`
/// wins, otherwise the transport lock is the authority.
fn unpublish_base(base_url: Option<String>, lock: Option<PathBuf>) -> anyhow::Result<String> {
    if let Some(url) = base_url {
        return Ok(url);
    }
    let lock_path = lock.unwrap_or_else(|| bundle::repo_root().join("datasets.lock.yaml"));
    Ok(publish::load_lock(&lock_path)
        .context("reading the transport lock for its base URL")?
        .mirror
        .base_url)
}
