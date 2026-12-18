//! One-off parity check: grade the real SWE-bench validation logs with the Rust
//! port and print `{sub}|{iid} -> verdict` lines for diffing against grade.py.
//!
//! Usage:
//!   SWEB_TESTS_ROOT=... SWEB_LOGS_ROOT=... cargo run -p benchmark-core --example sweb_grade_compare

use benchmark_core::sweb_grade::{grade_instance, SwebTests};
use std::fs;
use std::path::Path;

fn main() {
    let tests_root = std::env::var("SWEB_TESTS_ROOT").expect("SWEB_TESTS_ROOT");
    let logs_root = std::env::var("SWEB_LOGS_ROOT").expect("SWEB_LOGS_ROOT");
    let tests_root = Path::new(&tests_root);
    let logs_root = Path::new(&logs_root);

    let mut rows: Vec<(String, String)> = Vec::new();
    for (sub, dir) in [
        ("", logs_root.to_path_buf()),
        ("negative", logs_root.join("negative")),
    ] {
        let Ok(entries) = fs::read_dir(&dir) else {
            eprintln!("read_dir failed for {}", dir.display());
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(iid) = name.strip_suffix(".eval.log") else {
                continue;
            };
            let tests_path = tests_root.join(iid).join("tests.json");
            let Ok(tests_text) = fs::read_to_string(&tests_path) else {
                rows.push((format!("{sub}|{iid}"), "ERROR:no tests.json".to_string()));
                continue;
            };
            let tests: SwebTests = match serde_json::from_str(&tests_text) {
                Ok(t) => t,
                Err(e) => {
                    rows.push((format!("{sub}|{iid}"), format!("ERROR:bad tests.json: {e}")));
                    continue;
                }
            };
            let log = fs::read_to_string(entry.path()).unwrap_or_default();
            match grade_instance(iid, &tests, &log) {
                Ok(v) => rows.push((format!("{sub}|{iid}"), v.verdict)),
                Err(e) => rows.push((format!("{sub}|{iid}"), format!("ERROR:{e}"))),
            }
        }
    }
    rows.sort();
    let map: std::collections::BTreeMap<String, String> = rows.into_iter().collect();
    println!("{}", serde_json::to_string_pretty(&map).unwrap());
}
