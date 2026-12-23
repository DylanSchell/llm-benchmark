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
//!   It never commits that lock and never rewrites a family lock. `publish` is
//!   deliberately absent: it needs explicit operator approval.
//! * `verify` — re-derive the three bundles and diff them against the three
//!   committed locks, reporting drift. It never rewrites a lock and exits
//!   non-zero on drift.
//!
//! Offline mode reuses the established per-family environment variables
//! (`LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE`); no new ones are invented.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod bundle;
mod collect;
mod fingerprint;
mod lockfile;
mod verify;

#[derive(Parser)]
#[command(
    name = "dataset-collect",
    version,
    about = "Collect and verify the embed-ready dataset bundles",
    long_about = "Thin CLI over the benchmark-*-build crates: `collect` stages and tars the \
three dataset families and prints a digest/count manifest; `verify` re-derives them and diffs \
against the committed locks. Neither subcommand rewrites a lock."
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
        /// `datasets.lock.yaml` is a separate act.
        #[arg(long, value_name = "PATH")]
        lock: Option<PathBuf>,
    },
    /// Re-derive the three bundles and diff them against the committed locks.
    /// Reports drift; never rewrites a lock; exits non-zero on drift.
    Verify {
        /// Re-derive from caches only (the per-family
        /// LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE env vars also apply).
        #[arg(long)]
        offline: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Collect { offline, lock } => collect::run(offline, lock.as_deref()),
        Command::Verify { offline } => verify::run(offline),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dataset-collect failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}
