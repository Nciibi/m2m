/// M2M — Reconnection Metadata
///
/// Stores metadata from a peer connection that can be used to check
/// reachability after a drop. Secure reconnection is currently refused until
/// the protocol can deliver a fresh prekey bundle.
///
/// ## Design
///
/// When a TCP connection drops, we save peer metadata and the UI may check the
/// last-known address with exponential backoff. TCP reachability does not
/// establish a session: replaying the original invite would reuse its
/// single-use one-time prekey, while the protocol has no prekey-refresh packet.
/// The user must exchange a fresh invite to establish a new X3DH session.
/// Pending offline messages are flushed only after a new authenticated
/// connection succeeds.
///
/// ## Privacy
///
/// We do not claim that saved metadata is sufficient to reconnect. The
/// fail-closed behavior avoids an unauthenticated or downgraded replacement
/// session until prekey refresh is implemented.
use std::time::Duration;

/// Maximum number of reconnection attempts before giving up.
pub const MAX_RECONNECT_ATTEMPTS: u32 = 5;

/// Initial backoff delay in seconds (doubles each attempt).
pub const INITIAL_BACKOFF_SECS: u64 = 1;

/// Maximum backoff delay in seconds.
pub const MAX_BACKOFF_SECS: u64 = 30;

/// Metadata needed to reconnect to a peer.
#[derive(Debug, Clone)]
pub struct ReconnectInfo {
    /// Peer's Ed25519 identity public key (already hex-encoded).
    pub peer_key_hex: String,
    /// Peer's fingerprint (for display in reconnecting badge).
    pub peer_fingerprint: String,
    /// The connection strategy that worked before.
    pub strategy_name: String,
    /// Peer's last-known address for reconnect.
    pub peer_address_hint: String,
    pub peer_verified: bool,
    pub ratchet_interval: u64,
}

/// Compute exponential backoff delay for a given attempt.
/// Attempt 0 → 1s, 1 → 2s, 2 → 4s, ..., capped at MAX_BACKOFF_SECS.
pub fn compute_backoff(attempt: u32) -> Duration {
    let multiplier = 2u64.saturating_pow(attempt);
    let secs = INITIAL_BACKOFF_SECS.saturating_mul(multiplier);
    Duration::from_secs(secs.min(MAX_BACKOFF_SECS))
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    #[test]
    fn test_compute_backoff_exponential() {
        assert_eq!(compute_backoff(0), Duration::from_secs(1));
        assert_eq!(compute_backoff(1), Duration::from_secs(2));
        assert_eq!(compute_backoff(2), Duration::from_secs(4));
        assert_eq!(compute_backoff(3), Duration::from_secs(8));
        assert_eq!(compute_backoff(4), Duration::from_secs(16));
    }

    #[test]
    fn test_compute_backoff_capped() {
        assert_eq!(compute_backoff(5), Duration::from_secs(30));
        assert_eq!(compute_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn test_compute_backoff_zero_attempt() {
        assert_eq!(compute_backoff(0), Duration::from_secs(1));
    }
}
