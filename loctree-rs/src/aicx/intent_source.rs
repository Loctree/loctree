//! Lookup interface for intent records and search results.

use super::{AicxClient, AicxIntent, AicxSearchResult, AicxSteerResult, SteerFilters};

/// Retrieve intents, steering records and indexed search results.
pub trait IntentSource: Send + Sync {
    fn intents(&self, window_hours: u64, limit: usize) -> Vec<AicxIntent>;

    fn steer(&self, filters: SteerFilters) -> Vec<AicxSteerResult>;

    fn search(&self, query: &str, hours: u64, limit: usize) -> Vec<AicxSearchResult>;
}

/// CLI-backed intent source.
pub type CliIntentSource = AicxClient;

impl IntentSource for AicxClient {
    fn intents(&self, window_hours: u64, limit: usize) -> Vec<AicxIntent> {
        AicxClient::intents(self, window_hours, limit)
    }

    fn steer(&self, filters: SteerFilters) -> Vec<AicxSteerResult> {
        AicxClient::steer(self, filters)
    }

    fn search(&self, query: &str, hours: u64, limit: usize) -> Vec<AicxSearchResult> {
        AicxClient::search(self, query, hours, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(crate) struct CannedIntentSource {
        intents: Mutex<Vec<AicxIntent>>,
    }

    impl CannedIntentSource {
        pub(crate) fn new(intents: Vec<AicxIntent>) -> Self {
            Self {
                intents: Mutex::new(intents),
            }
        }
    }

    impl IntentSource for CannedIntentSource {
        fn intents(&self, _window_hours: u64, _limit: usize) -> Vec<AicxIntent> {
            self.intents.lock().map(|v| v.clone()).unwrap_or_default()
        }

        fn steer(&self, _filters: SteerFilters) -> Vec<AicxSteerResult> {
            Vec::new()
        }

        fn search(&self, _query: &str, _hours: u64, _limit: usize) -> Vec<AicxSearchResult> {
            Vec::new()
        }
    }

    #[test]
    fn canned_intent_source_returns_canned_rows() {
        let intent = AicxIntent {
            kind: "decision".to_string(),
            text: "trait smoke test".to_string(),
            agent: "claude".to_string(),
            date: "2026-05-17".to_string(),
            timestamp: Some("2026-05-17T10:00:00Z".to_string()),
            session_id: "s0".to_string(),
            project: "loctree".to_string(),
            source_chunk_path: "/tmp/aicx/s0.md".to_string(),
            frame_kind: None,
            oracle_status: None,
        };
        let src = CannedIntentSource::new(vec![intent.clone()]);
        let got = src.intents(168, 10);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, intent.text);
        // Steer/search are empty stubs.
        assert!(src.steer(SteerFilters::default()).is_empty());
        assert!(src.search("anything", 0, 10).is_empty());
    }

    #[test]
    fn aicx_client_impls_intent_source_trait() {
        // Compile-time witness: the trait object is constructible
        // from a real `AicxClient`. Runtime behaviour exercised by
        // the existing `aicx::tests` module — this only proves the
        // trait surface stays in lockstep with the concrete type.
        fn assert_impl<T: IntentSource + ?Sized>(_: &T) {}

        // Use the test-mode kill switch so this never spawns a
        // subprocess even if the harness has `LOCT_AICX_BINARY` set.
        let client = AicxClient::new("loctree");
        let as_trait: &dyn IntentSource = &client;
        assert_impl(as_trait);
    }
}
