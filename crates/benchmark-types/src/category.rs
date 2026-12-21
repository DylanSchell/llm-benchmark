//! Benchmark categories.
//!
//! A category isolates a benchmark family so its results never collide with
//! another family's. The Exercism/polyglot set is the default (`Polyglot`); the
//! Advent of Code 2015 puzzles are a separate category (`Aoc2015`); SWE-bench
//! Lite instances are a separate category (`Sweb`); MMLU questions are a
//! separate category (`Mmlu`). GPQA Diamond, MMLU-Pro and AIME are the further
//! correctness-only QA categories (`Gpqa`, `MmluPro`, `Aime`): like `Mmlu`
//! they run through the direct LLM endpoint under the synthetic `direct`
//! agent, rank on their own accuracy page, and are excluded from the
//! Exercism compare/scoring views ([`Category::is_qa`]).

use serde::{Deserialize, Serialize};

/// The benchmark family a result / run belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Category {
    /// The existing Exercism exercise set (default).
    #[default]
    Polyglot,
    /// The Advent of Code 2015 puzzle set.
    Aoc2015,
    /// The SWE-bench Lite instance set.
    Sweb,
    /// The MMLU (Hendrycks) multiple-choice question set, run via direct
    /// LLM endpoint calls under the synthetic `direct` agent.
    Mmlu,
    /// The GPQA Diamond graduate-level multiple-choice question set (198
    /// questions), run via direct LLM endpoint calls under the synthetic
    /// `direct` agent.
    Gpqa,
    /// The MMLU-Pro multiple-choice question set (up to ten choices over
    /// fourteen subjects), run via direct LLM endpoint calls under the
    /// synthetic `direct` agent.
    MmluPro,
    /// The AIME 1983–2025 competition-math problem set (integer answers),
    /// run via direct LLM endpoint calls under the synthetic `direct` agent.
    Aime,
}

impl std::fmt::Display for Category {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Category::Polyglot => write!(f, "polyglot"),
            Category::Aoc2015 => write!(f, "aoc2015"),
            Category::Sweb => write!(f, "sweb"),
            Category::Mmlu => write!(f, "mmlu"),
            Category::Gpqa => write!(f, "gpqa"),
            Category::MmluPro => write!(f, "mmlupro"),
            Category::Aime => write!(f, "aime"),
        }
    }
}

impl Category {
    /// All known categories.
    pub const ALL: &[Category] = &[
        Category::Polyglot,
        Category::Aoc2015,
        Category::Sweb,
        Category::Mmlu,
        Category::Gpqa,
        Category::MmluPro,
        Category::Aime,
    ];

    /// Parse from a string, case-insensitive. Unknown values default to `Polyglot`.
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "aoc2015" | "aoc" | "advent" => Category::Aoc2015,
            "sweb" | "swebench" | "swe-bench" => Category::Sweb,
            "mmlu" | "hendrycks" => Category::Mmlu,
            "gpqa" | "gpqa-diamond" => Category::Gpqa,
            "mmlupro" | "mmlu-pro" | "mmlu_pro" => Category::MmluPro,
            "aime" => Category::Aime,
            _ => Category::Polyglot,
        }
    }

    /// Whether this category belongs to the correctness-only QA family: the
    /// four direct-endpoint benchmark categories (`Mmlu`, `Gpqa`, `MmluPro`,
    /// `Aime`). QA categories are graded inline by correctness alone, rank on
    /// their own accuracy pages, and are excluded from the Exercism
    /// compare/scoring views — see [`AgentResult::is_qa`]
    /// (`crate::agent::AgentResult::is_qa`).
    ///
    /// [`AgentResult::is_qa`]: crate::agent::AgentResult::is_qa
    pub fn is_qa(&self) -> bool {
        matches!(
            self,
            Category::Mmlu | Category::Gpqa | Category::MmluPro | Category::Aime
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_polyglot() {
        assert_eq!(Category::default(), Category::Polyglot);
    }

    #[test]
    fn serde_round_trips_lowercase() {
        assert_eq!(
            serde_json::to_string(&Category::Aoc2015).unwrap(),
            "\"aoc2015\""
        );
        assert_eq!(
            serde_json::from_str::<Category>("\"aoc2015\"").unwrap(),
            Category::Aoc2015
        );
        assert_eq!(
            serde_json::from_str::<Category>("\"polyglot\"").unwrap(),
            Category::Polyglot
        );
    }

    #[test]
    fn unknown_strings_default_to_polyglot() {
        assert_eq!(Category::parse("garbage"), Category::Polyglot);
        assert_eq!(Category::parse("aoc2015"), Category::Aoc2015);
        assert_eq!(Category::parse("AOC"), Category::Aoc2015);
    }

    #[test]
    fn display_is_lowercase() {
        assert_eq!(Category::Aoc2015.to_string(), "aoc2015");
        assert_eq!(Category::Polyglot.to_string(), "polyglot");
        assert_eq!(Category::Sweb.to_string(), "sweb");
    }

    #[test]
    fn mmlu_round_trips_and_parses() {
        assert_eq!(serde_json::to_string(&Category::Mmlu).unwrap(), "\"mmlu\"");
        assert_eq!(
            serde_json::from_str::<Category>("\"mmlu\"").unwrap(),
            Category::Mmlu
        );
        assert_eq!(Category::parse("mmlu"), Category::Mmlu);
        assert_eq!(Category::parse("MMLU"), Category::Mmlu);
        assert_eq!(Category::parse("hendrycks"), Category::Mmlu);
        assert_eq!(Category::Mmlu.to_string(), "mmlu");
    }

    #[test]
    fn swb_round_trips_and_parses() {
        assert_eq!(serde_json::to_string(&Category::Sweb).unwrap(), "\"sweb\"");
        assert_eq!(
            serde_json::from_str::<Category>("\"sweb\"").unwrap(),
            Category::Sweb
        );
        assert_eq!(Category::parse("sweb"), Category::Sweb);
        assert_eq!(Category::parse("SWE-BENCH"), Category::Sweb);
        assert_eq!(Category::parse("swebench"), Category::Sweb);
    }

    /// The three new QA categories round-trip through their frozen wire
    /// strings (`gpqa`/`mmlupro`/`aime`, spec decision 3) and parse their
    /// settled aliases case-insensitively, exactly like the existing
    /// categories' aliases (`hendrycks`, `swe-bench`).
    #[test]
    fn qa_categories_round_trip_and_parse() {
        // GPQA Diamond
        assert_eq!(serde_json::to_string(&Category::Gpqa).unwrap(), "\"gpqa\"");
        assert_eq!(
            serde_json::from_str::<Category>("\"gpqa\"").unwrap(),
            Category::Gpqa
        );
        assert_eq!(Category::parse("gpqa"), Category::Gpqa);
        assert_eq!(Category::parse("GPQA"), Category::Gpqa);
        assert_eq!(Category::parse("gpqa-diamond"), Category::Gpqa);
        assert_eq!(Category::parse("GPQA-Diamond"), Category::Gpqa);
        assert_eq!(Category::Gpqa.to_string(), "gpqa");

        // MMLU-Pro
        assert_eq!(
            serde_json::to_string(&Category::MmluPro).unwrap(),
            "\"mmlupro\""
        );
        assert_eq!(
            serde_json::from_str::<Category>("\"mmlupro\"").unwrap(),
            Category::MmluPro
        );
        assert_eq!(Category::parse("mmlupro"), Category::MmluPro);
        assert_eq!(Category::parse("MMLU-PRO"), Category::MmluPro);
        assert_eq!(Category::parse("mmlu-pro"), Category::MmluPro);
        assert_eq!(Category::parse("mmlu_pro"), Category::MmluPro);
        assert_eq!(Category::MmluPro.to_string(), "mmlupro");

        // AIME
        assert_eq!(serde_json::to_string(&Category::Aime).unwrap(), "\"aime\"");
        assert_eq!(
            serde_json::from_str::<Category>("\"aime\"").unwrap(),
            Category::Aime
        );
        assert_eq!(Category::parse("aime"), Category::Aime);
        assert_eq!(Category::parse("AIME"), Category::Aime);
        assert_eq!(Category::Aime.to_string(), "aime");
    }

    /// The alias strings are parse-only, not wire format: serde accepts just
    /// the compact names, mirroring how `hendrycks` is a `parse` alias for
    /// `mmlu` and never a serde representation.
    #[test]
    fn qa_alias_strings_are_not_wire_format() {
        // The serde strings are rejected by the deserializer...
        assert!(serde_json::from_str::<Category>("\"mmlu-pro\"").is_err());
        assert!(serde_json::from_str::<Category>("\"mmlu_pro\"").is_err());
        assert!(serde_json::from_str::<Category>("\"gpqa-diamond\"").is_err());
        // ...exactly like the pre-existing `hendrycks` alias.
        assert!(serde_json::from_str::<Category>("\"hendrycks\"").is_err());
        // ...while every alias still parses.
        assert_eq!(Category::parse("mmlu-pro"), Category::MmluPro);
        assert_eq!(Category::parse("mmlu_pro"), Category::MmluPro);
        assert_eq!(Category::parse("gpqa-diamond"), Category::Gpqa);
    }

    /// The QA variants join `ALL` exactly like every other category: they are
    /// ordinary members whose `parse`/`Display` round-trip like their
    /// siblings. No use of `ALL` in the workspace treats it as "the Exercism
    /// full set" — it is the registry of every family — so the QA categories
    /// belong in it (verified by grep at task time: the constant had no use
    /// sites beyond its own definition).
    #[test]
    fn all_contains_every_category_including_qa() {
        for category in Category::ALL {
            assert_eq!(
                Category::parse(&category.to_string()),
                *category,
                "{category} must round-trip through parse/Display like every member"
            );
        }
        assert!(Category::ALL.contains(&Category::Mmlu));
        assert!(Category::ALL.contains(&Category::Gpqa));
        assert!(Category::ALL.contains(&Category::MmluPro));
        assert!(Category::ALL.contains(&Category::Aime));
        assert_eq!(Category::ALL.len(), 7, "every family is one member each");
    }

    /// The QA family is exactly {Mmlu, Gpqa, MmluPro, Aime}; every other
    /// category is not QA.
    #[test]
    fn is_qa_covers_the_four_qa_categories_only() {
        assert!(Category::Mmlu.is_qa());
        assert!(Category::Gpqa.is_qa());
        assert!(Category::MmluPro.is_qa());
        assert!(Category::Aime.is_qa());
        assert!(!Category::Polyglot.is_qa());
        assert!(!Category::Aoc2015.is_qa());
        assert!(!Category::Sweb.is_qa());
    }
}
