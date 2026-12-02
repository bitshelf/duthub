//! Startup capture pre-warm state.
//!
//! When `tools.capture.preWarmOnStart` is enabled, the Workbench opens the
//! active DUT's first bound capture source ahead of the first monitor click so
//! the `DirectShow` device is already locked. This module only holds the pure
//! ownership state; the async RPC lives in the Workbench.

/// One pre-warm attempt, bound to the target incarnation and capture source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrewarmKey {
    /// `CoreHandle::generation` at request time.
    pub target_epoch: u64,
    /// Local/remote target id at request time.
    pub target_id: String,
    pub dut_id: String,
    pub source: String,
}

/// Pending, in-flight and warm capture owned by the Workbench.
#[derive(Debug, Default)]
pub(crate) struct PrewarmState {
    /// A pre-warm was requested (startup, DUT switch, or settings change).
    pub pending: bool,
    /// The attempt currently waiting for `media.start`.
    pub inflight: Option<PrewarmKey>,
    /// A capture this client opened ahead of the monitor.
    pub warm: Option<PrewarmKey>,
}

impl PrewarmState {
    /// Request one attempt unless another is already in flight.
    pub fn request(&mut self) {
        if self.inflight.is_none() {
            self.pending = true;
        }
    }

    /// Drop all ownership; the caller releases the daemon lease separately.
    pub fn clear(&mut self) {
        self.pending = false;
        self.inflight = None;
        self.warm = None;
    }

    /// Whether `(dut_id, source)` is the stream this client pre-warmed.
    #[must_use]
    pub fn is_warm(&self, key: &(String, String)) -> bool {
        self.warm
            .as_ref()
            .is_some_and(|warm| warm.dut_id == key.0 && warm.source == key.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(dut: &str, source: &str) -> PrewarmKey {
        PrewarmKey {
            target_epoch: 3,
            target_id: "local".to_owned(),
            dut_id: dut.to_owned(),
            source: source.to_owned(),
        }
    }

    #[test]
    fn request_is_ignored_while_an_attempt_is_in_flight() {
        let mut state = PrewarmState {
            inflight: Some(key("dut-a", "hdmi")),
            ..PrewarmState::default()
        };
        state.request();
        assert!(!state.pending);
    }

    #[test]
    fn is_warm_matches_both_dut_and_source() {
        let state = PrewarmState {
            warm: Some(key("dut-a", "hdmi")),
            ..PrewarmState::default()
        };
        assert!(state.is_warm(&("dut-a".to_owned(), "hdmi".to_owned())));
        assert!(!state.is_warm(&("dut-a".to_owned(), "camera".to_owned())));
        assert!(!state.is_warm(&("dut-b".to_owned(), "hdmi".to_owned())));
    }
}
