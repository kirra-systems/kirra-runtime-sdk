//! Mick's freshness client.
//!
//! Same boundary as ExplainClient: a base URL and a subject name,
//! nothing else. The world service answers and hands back resolved text.

use std::time::Duration;

use kirra_explain_types::{FreshnessOutcome, FRESHNESS_PATH};

/// Client for the freshness endpoint.
pub struct FreshnessClient {
    base_url: String,
    timeout: Duration,
}

impl FreshnessClient {
    /// Build from `KIRRA_FRESHNESS_URL` (or fall back to the explain URL).
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let url = std::env::var("KIRRA_FRESHNESS_URL")
            .or_else(|_| std::env::var("KIRRA_EXPLAIN_URL"))
            .ok()?;
        Some(Self {
            base_url: url.trim_end_matches('/').to_string(),
            timeout: Duration::from_secs(2),
        })
    }

    /// Ask for freshness and return a spoken sentence.
    #[must_use]
    pub fn check(&self, subject_id: &str) -> String {
        match self.fetch(subject_id) {
            FreshnessOutcome::Fresh {
                subject_id,
                validity,
                age_ms,
                policy,
            } => {
                format!("{subject_id} is {validity} (age {age_ms} ms, policy {policy}).")
            }
            FreshnessOutcome::NothingRecorded => {
                format!("Nothing is recorded about {subject_id}.")
            }
            FreshnessOutcome::Unavailable { reason } => {
                format!("I could not check freshness. The reason was: {reason}.")
            }
        }
    }

    fn fetch(&self, subject_id: &str) -> FreshnessOutcome {
        let url = format!("{}{FRESHNESS_PATH}", self.base_url);
        let body = format!(r#"{{"subject_id":"{subject_id}"}}"#);
        let client = match reqwest::blocking::Client::builder()
            .timeout(self.timeout)
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return FreshnessOutcome::Unavailable {
                    reason: e.to_string(),
                }
            }
        };
        match client.post(&url).body(body).send() {
            Ok(resp) if resp.status().is_success() => {
                resp.json().unwrap_or(FreshnessOutcome::Unavailable {
                    reason: "decode failed".to_string(),
                })
            }
            Ok(resp) => FreshnessOutcome::Unavailable {
                reason: format!("status {}", resp.status()),
            },
            Err(e) => FreshnessOutcome::Unavailable {
                reason: e.to_string(),
            },
        }
    }
}
