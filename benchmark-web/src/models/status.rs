//! RunStatus enum — the wire format for run/session status.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Status of a benchmark run / queue item.
///
/// The SCREAMING_CASE variants are the wire format: serde derives them verbatim and
/// every stored result file plus the dashboard templates/JS read that spelling, so
/// `upper_case_acronyms` cannot be honoured here without breaking every stored
/// result and template.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    PENDING,
    RUNNING,
    COMPLETED,
    FAILED,
    CANCELLED,
}

impl RunStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::PENDING | Self::RUNNING)
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PENDING => write!(f, "PENDING"),
            Self::RUNNING => write!(f, "RUNNING"),
            Self::COMPLETED => write!(f, "COMPLETED"),
            Self::FAILED => write!(f, "FAILED"),
            Self::CANCELLED => write!(f, "CANCELLED"),
        }
    }
}
