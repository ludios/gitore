use std::sync::Arc;

use axum::{Extension, Json, response::IntoResponse};
use serde::Serialize;

use crate::{IndexStatus, ScanProgressSnapshot};

#[derive(Debug, Serialize, PartialEq)]
struct ScanStatusResponse {
    #[serde(flatten)]
    progress: ScanProgressSnapshot,
    repositories_percentage: Option<f64>,
    current_reference_commits_percentage: Option<f64>,
}

impl From<ScanProgressSnapshot> for ScanStatusResponse {
    fn from(progress: ScanProgressSnapshot) -> Self {
        let repositories_percentage =
            percentage(progress.repositories_completed, progress.repositories_total);
        let current_reference_commits_percentage = match (
            progress.current_reference_commits_processed,
            progress.current_reference_commits_total,
        ) {
            (Some(processed), Some(total)) => percentage(processed, total),
            _ => None,
        };

        Self {
            progress,
            repositories_percentage,
            current_reference_commits_percentage,
        }
    }
}

pub async fn scan_status(
    Extension(index_status): Extension<Arc<IndexStatus>>,
) -> impl IntoResponse {
    Json(ScanStatusResponse::from(index_status.snapshot()))
}

fn percentage(completed: u64, total: u64) -> Option<f64> {
    if total == 0 {
        None
    } else {
        Some((completed as f64 / total as f64) * 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::ScanStatusResponse;
    use crate::ScanProgressSnapshot;

    #[test]
    fn response_reports_percentages() {
        let response = ScanStatusResponse::from(ScanProgressSnapshot {
            in_progress: true,
            phase: "reflog",
            repositories_total: 4,
            repositories_completed: 1,
            current_repository: Some("repo.git".to_string()),
            current_reference: Some("main".to_string()),
            current_reference_commits_total: Some(10),
            current_reference_commits_processed: Some(3),
            current_reference_commits_written: Some(2),
        });

        assert_eq!(response.repositories_percentage, Some(25.0));
        assert_eq!(response.current_reference_commits_percentage, Some(30.0));
    }

    #[test]
    fn response_omits_percentages_without_totals() {
        let response = ScanStatusResponse::from(ScanProgressSnapshot::default());

        assert_eq!(response.repositories_percentage, None);
        assert_eq!(response.current_reference_commits_percentage, None);
    }
}
