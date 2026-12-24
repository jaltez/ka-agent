//! Whether an engine error's card offers the ↻ Retry (and the text
//! surfaces' `/retry` hint): the engine's own `retryable` flag, or a class
//! a manual re-send can still fix after the engine has given up — it
//! retries on its own, then reports `retryable: false`, so the flag alone
//! never showed the button.

/// `retryable` as the engine said it, widened by class: `rate_limit`,
/// `network` and `overflow` offer the retry once the engine stops.
pub fn retry_offered(class: &str, retryable: bool) -> bool {
    retryable || matches!(class, "rate_limit" | "network" | "overflow")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_or_a_class_a_manual_resend_can_fix() {
        assert!(retry_offered("network", true));
        assert!(retry_offered("rate_limit", false));
        assert!(retry_offered("network", false));
        assert!(retry_offered("overflow", false));
        assert!(retry_offered("anything", true));
        assert!(!retry_offered("auth", false));
        assert!(!retry_offered("internal", false));
        assert!(!retry_offered("protocol", false));
        assert!(!retry_offered("unsupported", false));
    }
}
