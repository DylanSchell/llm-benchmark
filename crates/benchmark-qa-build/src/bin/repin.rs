//! `repin` — regenerate `qa.lock.yaml` deterministically from verified inputs.
//!
//! Usage:
//!
//! ```text
//! cargo run -p benchmark-qa-build --bin repin -- [OPTIONS]
//!
//!   --lock <PATH>    lock file to read and rewrite   [default: qa.lock.yaml]
//!   --cache <DIR>    download cache root             [default: target/qa-cache]
//!   --bundle <DIR>   staging root for artifacts      [default: target/qa-bundle]
//!   --offline        forbid network access (also enabled by LLM_BENCHMARK_QA_OFFLINE=1)
//!   --help           print this message
//! ```
//!
//! Every pin is re-verified before the lock is rewritten; on drift the tool
//! fails with a re-pin instruction and leaves the lock untouched. A re-run
//! over unchanged inputs is byte-identical.

use std::path::PathBuf;
use std::process::ExitCode;

use benchmark_qa_build::offline_from_env;
use benchmark_qa_build::repin::{repin, RepinOptions};

const HELP: &str = "\
repin — regenerate qa.lock.yaml deterministically from verified inputs.

Usage:
  cargo run -p benchmark-qa-build --bin repin -- [OPTIONS]

Options:
  --lock <PATH>    lock file to read and rewrite   [default: qa.lock.yaml]
  --cache <DIR>    download cache root             [default: target/qa-cache]
  --bundle <DIR>   staging root for artifacts      [default: target/qa-bundle]
  --offline        forbid network access (also enabled by LLM_BENCHMARK_QA_OFFLINE=1)
  -h, --help       print this message

Every pin is re-verified before the lock is rewritten; on drift the tool fails
with a re-pin instruction and leaves the lock untouched.
";

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("repin failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let mut opts = RepinOptions {
        lock_path: PathBuf::from("qa.lock.yaml"),
        cache_root: benchmark_qa_build::default_cache_root(),
        bundle_root: benchmark_qa_build::default_bundle_root(),
        offline: offline_from_env(),
    };

    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lock" => opts.lock_path = PathBuf::from(next_value(&mut args, &arg)?),
            "--cache" => opts.cache_root = PathBuf::from(next_value(&mut args, &arg)?),
            "--bundle" => opts.bundle_root = PathBuf::from(next_value(&mut args, &arg)?),
            "--offline" => opts.offline = true,
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument `{other}` (see --help)"),
        }
    }

    repin(&opts)
}

fn next_value<I: Iterator<Item = String>>(
    args: &mut std::iter::Peekable<I>,
    flag: &str,
) -> anyhow::Result<String> {
    args.next()
        .ok_or_else(|| anyhow::anyhow!("`{flag}` requires a value"))
}
