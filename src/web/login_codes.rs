//! One-time web login codes (Phase 11 SSO): issued by the `!weblogin` chat
//! command, redeemed once at `/login?code=…`, short lived, in memory only.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Ambiguous characters (0/O, 1/I/L) removed; dash and case ignored on redeem.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

pub struct CodeStore {
    ttl: Duration,
    codes: Mutex<HashMap<String, Instant>>,
}

impl CodeStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            codes: Mutex::new(HashMap::new()),
        }
    }

    /// Issue a fresh code like `K7M2-9QXP`.
    pub fn issue(&self) -> String {
        use rand::Rng as _;
        let mut rng = rand::rng();
        let mut s = String::with_capacity(9);
        for i in 0..8 {
            if i == 4 {
                s.push('-');
            }
            let c = ALPHABET[rng.random_range(0..ALPHABET.len())];
            s.push(c as char);
        }
        let mut map = self.codes.lock().expect("code store poisoned");
        let now = Instant::now();
        map.retain(|_, at| now.duration_since(*at) < self.ttl);
        map.insert(s.clone(), now);
        s
    }

    /// Redeem a code exactly once. Accepts lowercase, spaces and dashes.
    pub fn redeem(&self, code: &str) -> bool {
        let norm: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if norm.len() != 8 {
            return false;
        }
        let mut map = self.codes.lock().expect("code store poisoned");
        let now = Instant::now();
        map.retain(|_, at| now.duration_since(*at) < self.ttl);
        // Compare against both dashed and undashed keys.
        let dashed = format!("{}-{}", &norm[..4], &norm[4..]);
        map.remove(&dashed).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_redeem_once() {
        let store = CodeStore::new(Duration::from_secs(60));
        let code = store.issue();
        assert_eq!(code.len(), 9);
        assert_eq!(code.as_bytes()[4], b'-');
        assert!(store.redeem(&code));
        assert!(!store.redeem(&code), "codes are single use");
        // Formatting leniency.
        let c2 = store.issue();
        let loose = c2.to_lowercase().replace('-', " ");
        assert!(store.redeem(&loose));
        assert!(!store.redeem("nope"));
    }

    #[test]
    fn expired_codes_are_rejected() {
        let store = CodeStore::new(Duration::from_millis(1));
        let code = store.issue();
        std::thread::sleep(Duration::from_millis(10));
        assert!(!store.redeem(&code));
    }
}
