//! Per-key token buckets, a port of `src/ratelimit.ts` (BACKEND_DESIGN.md
//! §7.2): per-user on the contribution POSTs, per-IP on sign-in and
//! notifications, on the public GETs, and on the admin endpoints.
//! In-process and per-instance; the farm runs as one process. An answered
//! 429 carries `Retry-After`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// An address or CIDR range from `TRUSTED_PROXIES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyRange {
    pub v6: bool,
    pub bytes: Vec<u8>,
    pub prefix: u32,
}

/// Parses one `TRUSTED_PROXIES` entry: an IPv4 or IPv6 address, optionally
/// with a `/prefix`. `None` when it is neither. An IPv4-mapped IPv6 address
/// counts as IPv4, as everywhere else here.
pub fn parse_proxy_range(text: &str) -> Option<ProxyRange> {
    let trimmed = text.trim();
    let mut parts = trimmed.splitn(2, '/');
    let addr = parts.next().unwrap_or("");
    let prefix_text = parts.next();
    if trimmed.matches('/').count() > 1 {
        return None;
    }
    let ip = parse_ip(addr)?;
    let (v6, max) = match &ip {
        Ip::V4(_) => (false, 32),
        Ip::V6(_) => (true, 128),
    };
    let prefix = match prefix_text {
        None => max,
        Some(text) => {
            if text.is_empty() || text.len() > 3 || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let prefix: u32 = text.parse().ok()?;
            if prefix > max {
                return None;
            }
            prefix
        }
    };
    Some(ProxyRange {
        v6,
        bytes: ip.bytes(),
        prefix,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ip {
    V4([u8; 4]),
    V6([u8; 16]),
}

impl Ip {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Ip::V4(bytes) => bytes.to_vec(),
            Ip::V6(bytes) => bytes.to_vec(),
        }
    }

    fn is_loopback(&self) -> bool {
        match self {
            // `startsWith("127.")`, as in the TypeScript.
            Ip::V4(bytes) => bytes[0] == 127,
            Ip::V6(bytes) => bytes[..15].iter().all(|b| *b == 0) && bytes[15] == 1,
        }
    }

    /// The bucket key: the IPv4 address, or the IPv6 /64 prefix — one host
    /// commonly holds a whole /64 and could otherwise take a fresh bucket
    /// per address.
    fn bucket_key(&self) -> String {
        match self {
            Ip::V4(bytes) => format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]),
            Ip::V6(bytes) => {
                let groups: Vec<u16> = bytes
                    .chunks_exact(2)
                    .take(4)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                format!(
                    "{:x}:{:x}:{:x}:{:x}::/64",
                    groups[0], groups[1], groups[2], groups[3]
                )
            }
        }
    }
}

fn parse_ip(addr: &str) -> Option<Ip> {
    // A zone id (`fe80::1%eth0`) is stripped, as Node's parser does.
    let addr = addr.split('%').next().unwrap_or("");
    if let Ok(v4) = Ipv4Addr::from_str(addr) {
        return Some(Ip::V4(v4.octets()));
    }
    if let Ok(v6) = Ipv6Addr::from_str(addr) {
        if let Some(v4) = v6.to_ipv4_mapped() {
            return Some(Ip::V4(v4.octets()));
        }
        return Some(Ip::V6(v6.octets()));
    }
    None
}

fn in_range(ip: &Ip, range: &ProxyRange) -> bool {
    let (v6, bytes) = match ip {
        Ip::V4(bytes) => (false, bytes.as_slice()),
        Ip::V6(bytes) => (true, bytes.as_slice()),
    };
    if v6 != range.v6 {
        return false;
    }
    let mut bits = range.prefix;
    let mut i = 0;
    while bits > 0 {
        let mask: u8 = if bits >= 8 { 0xff } else { (0xffu16 << (8 - bits)) as u8 };
        if bytes[i] & mask != range.bytes[i] & mask {
            return false;
        }
        i += 1;
        bits = bits.saturating_sub(8);
    }
    true
}

fn is_trusted(ip: &Ip, trusted: &[ProxyRange]) -> bool {
    ip.is_loopback() || trusted.iter().any(|range| in_range(ip, range))
}

/// The client address a per-IP bucket is keyed on (BACKEND_DESIGN.md §7.2).
/// Behind a reverse proxy the socket peer is the proxy, so when the peer is
/// trusted (loopback, or inside one of `trusted`) the client comes from
/// X-Forwarded-For instead. Each proxy appends the address it saw, so the
/// entries are read from the last one back, skipping trusted proxies; the
/// first other address is the client. Whatever a client sends itself sits
/// to the left of that, out of reach. A missing or malformed entry stops the
/// walk at the last trusted address. From any other peer the header is
/// ignored. A loopback entry is skipped like any trusted proxy: a proxy
/// appends it only for a host-local request, and a host-local process can
/// already set its own address by connecting to the farm directly.
pub fn client_address(
    peer: Option<&str>,
    forwarded_for: Option<&str>,
    trusted: &[ProxyRange],
) -> String {
    let Some(peer) = peer else {
        return "unknown".to_string();
    };
    let Some(mut client) = parse_ip(peer) else {
        return peer.to_string();
    };
    if let Some(forwarded_for) = forwarded_for {
        let entries: Vec<&str> = forwarded_for.split(',').collect();
        for i in (0..entries.len()).rev() {
            if !is_trusted(&client, trusted) {
                break;
            }
            let Some(hop) = parse_ip(entries[i].trim()) else {
                break;
            };
            client = hop;
        }
    }
    client.bucket_key()
}

/// Milliseconds since the Unix epoch, the way `Date.now()` reads.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy)]
struct BucketState {
    tokens: f64,
    updated_at_ms: u64,
}

struct TokenBucketInner {
    capacity: f64,
    refill_per_minute: f64,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    state: Mutex<HashMap<String, BucketState>>,
}

/// A token bucket keyed by an arbitrary string, shared across tasks.
#[derive(Clone)]
pub struct TokenBucket(Arc<TokenBucketInner>);

impl TokenBucket {
    pub fn new(capacity: u64, refill_per_minute: u64) -> Self {
        Self::with_clock(capacity, refill_per_minute, Arc::new(now_ms))
    }

    pub fn with_clock(
        capacity: u64,
        refill_per_minute: u64,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        TokenBucket(Arc::new(TokenBucketInner {
            capacity: capacity as f64,
            refill_per_minute: refill_per_minute as f64,
            now,
            state: Mutex::new(HashMap::new()),
        }))
    }

    fn refilled(&self, state: &BucketState, now: u64) -> f64 {
        // A backward or reordered `now` must refill nothing, never panic.
        (self.0.capacity).min(
            state.tokens
                + ((now.saturating_sub(state.updated_at_ms)) as f64 * self.0.refill_per_minute)
                    / 60_000.0,
        )
    }

    /// Consumes one token for `key`; false when the bucket is empty.
    pub fn take(&self, key: &str) -> bool {
        // Recover a poisoned lock instead of panicking on it: the bucket
        // state stays usable, so one panic elsewhere can never take the
        // rate limiter (and every connection) down with it.
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Read `now` under the lock: two tasks racing here must see a
        // monotonic `now`, or a task that read `now` first and took the
        // lock second could meet an `updated_at_ms` the other task just
        // stored from a later `now`.
        let now = (self.0.now)();
        let mut bucket = state.get(key).copied().unwrap_or(BucketState {
            tokens: self.0.capacity,
            updated_at_ms: now,
        });
        bucket.tokens = self.refilled(&bucket, now);
        bucket.updated_at_ms = now;
        if bucket.tokens < 1.0 {
            state.insert(key.to_string(), bucket);
            return false;
        }
        bucket.tokens -= 1.0;
        state.insert(key.to_string(), bucket);
        self.prune(&mut state, now);
        true
    }

    /// Seconds until one token is available; 0 when `take()` would succeed.
    pub fn retry_after_secs(&self, key: &str) -> u64 {
        // As in `take`: recover a poisoned lock, never panic on it.
        let state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(bucket) = state.get(key) else {
            return 0;
        };
        let now = (self.0.now)();
        let tokens = self.refilled(bucket, now);
        if tokens >= 1.0 {
            return 0;
        }
        (((1.0 - tokens) / self.0.refill_per_minute) * 60.0)
            .ceil()
            .max(1.0) as u64
    }

    // The map grows with distinct keys; drop buckets idle long enough to be
    // full again, so a long-lived process doesn't leak memory.
    fn prune(&self, state: &mut HashMap<String, BucketState>, now: u64) {
        if state.len() < 100_000 {
            return;
        }
        let full_after_ms = ((self.0.capacity / self.0.refill_per_minute) * 60_000.0) as u64;
        // As in `refilled`: a backward or reordered `now` must not panic.
        state.retain(|_, bucket| now.saturating_sub(bucket.updated_at_ms) <= full_after_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn clock(start: u64) -> (Arc<dyn Fn() -> u64 + Send + Sync>, Arc<AtomicU64>) {
        let time = Arc::new(AtomicU64::new(start));
        let read = Arc::clone(&time);
        (Arc::new(move || read.load(Ordering::SeqCst)), time)
    }

    #[test]
    fn allows_capacity_requests_then_refuses_until_refill() {
        let (now, t) = clock(0);
        let bucket = TokenBucket::with_clock(3, 60, now);
        assert!(bucket.take("u"));
        assert!(bucket.take("u"));
        assert!(bucket.take("u"));
        assert!(!bucket.take("u"));
        // One minute later the bucket is full again (60/min).
        t.store(60_000, Ordering::SeqCst);
        assert!(bucket.take("u"));
    }

    #[test]
    fn keys_are_independent() {
        let (now, _) = clock(0);
        let bucket = TokenBucket::with_clock(1, 60, now);
        assert!(bucket.take("a"));
        assert!(!bucket.take("a"));
        assert!(bucket.take("b"));
    }

    #[test]
    fn retry_after_secs_estimates_the_wait_for_the_next_token() {
        let (now, t) = clock(0);
        let bucket = TokenBucket::with_clock(1, 60, now);
        assert_eq!(bucket.retry_after_secs("u"), 0);
        assert!(bucket.take("u"));
        assert_eq!(bucket.retry_after_secs("u"), 1);
        t.store(30_000, Ordering::SeqCst);
        assert_eq!(bucket.retry_after_secs("u"), 0);
    }

    #[test]
    fn partial_refill_accrues_proportionally() {
        let (now, t) = clock(0);
        let bucket = TokenBucket::with_clock(2, 60, now);
        assert!(bucket.take("u"));
        assert!(bucket.take("u"));
        assert!(!bucket.take("u"));
        t.store(30_000, Ordering::SeqCst); // half a minute → 30 tokens at 60/min, capped at 2
        assert!(bucket.take("u"));
        assert!(bucket.take("u"));
        assert!(!bucket.take("u"));
    }

    #[test]
    fn a_backward_clock_jump_refills_nothing_and_does_not_panic() {
        // A `now` behind `updated_at_ms` must refill nothing, never panic.
        let (now, t) = clock(60_000);
        let bucket = TokenBucket::with_clock(1, 60, now);
        assert!(bucket.take("u"));
        assert!(!bucket.take("u"));
        t.store(0, Ordering::SeqCst); // clock jumps backward a minute
        assert!(!bucket.take("u")); // no refill, no panic
        t.store(120_000, Ordering::SeqCst);
        assert!(bucket.take("u"));
    }

    #[test]
    fn client_address_cases() {
        // From the loopback peer, X-Forwarded-For wins.
        assert_eq!(client_address(Some("127.0.0.1"), Some("203.0.113.7"), &[]), "203.0.113.7");
        assert_eq!(client_address(Some("127.1.2.3"), Some("203.0.113.7"), &[]), "203.0.113.7");
        assert_eq!(client_address(Some("::1"), Some("203.0.113.7"), &[]), "203.0.113.7");
        assert_eq!(
            client_address(Some("0:0:0:0:0:0:0:1"), Some("203.0.113.7"), &[]),
            "203.0.113.7"
        );
        // IPv4-mapped loopback.
        assert_eq!(
            client_address(Some("::ffff:127.0.0.1"), Some("203.0.113.7"), &[]),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("::FFFF:127.0.0.1"), Some("203.0.113.7"), &[]),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("::ffff:7f00:1"), Some("203.0.113.7"), &[]),
            "203.0.113.7"
        );
        // Missing or empty X-Forwarded-For falls back to the peer.
        assert_eq!(client_address(Some("127.0.0.1"), None, &[]), "127.0.0.1");
        assert_eq!(client_address(Some("::ffff:127.0.0.1"), None, &[]), "127.0.0.1");
        assert_eq!(client_address(Some("127.0.0.1"), Some(""), &[]), "127.0.0.1");
        assert_eq!(client_address(Some("127.0.0.1"), Some("  "), &[]), "127.0.0.1");
        assert_eq!(client_address(Some("127.0.0.1"), Some("203.0.113.7, "), &[]), "127.0.0.1");
        // A malformed entry stops the walk at the last trusted address.
        assert_eq!(client_address(Some("127.0.0.1"), Some("unknown"), &[]), "127.0.0.1");
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("203.0.113.7:443"), &[]),
            "127.0.0.1"
        );
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("[2001:db8::7]"), &[]),
            "127.0.0.1"
        );
        // The last entry is the one the proxy appended.
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("198.51.100.66, 10.0.0.1 , 203.0.113.7 "), &[]),
            "203.0.113.7"
        );
        // X-Forwarded-For is ignored from an untrusted peer.
        assert_eq!(
            client_address(Some("198.51.100.2"), Some("203.0.113.7"), &[]),
            "198.51.100.2"
        );
        assert_eq!(
            client_address(Some("2001:db8::2"), Some("203.0.113.7"), &[]),
            "2001:db8:0:0::/64"
        );
        assert_eq!(
            client_address(Some("::ffff:198.51.100.2"), Some("203.0.113.7"), &[]),
            "198.51.100.2"
        );
        // IPv6 clients are keyed on their /64.
        assert_eq!(client_address(Some("2001:db8:1:2::7"), None, &[]), "2001:db8:1:2::/64");
        assert_eq!(
            client_address(Some("2001:0db8:0001:0002:ffff:ffff:ffff:ffff"), None, &[]),
            "2001:db8:1:2::/64"
        );
        assert_ne!(client_address(Some("2001:db8:1:3::7"), None, &[]), "2001:db8:1:2::/64");
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("2001:db8:1:2::8"), &[]),
            "2001:db8:1:2::/64"
        );
        assert_eq!(client_address(Some("2001:db8::1%en0"), None, &[]), "2001:db8:0:0::/64");
        // IPv4-mapped clients are keyed on their IPv4 address.
        assert_eq!(
            client_address(Some("::ffff:198.51.100.2"), None, &[]),
            "198.51.100.2"
        );
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("::ffff:203.0.113.7"), &[]),
            "203.0.113.7"
        );
        // No peer address at all.
        assert_eq!(client_address(None, Some("203.0.113.7"), &[]), "unknown");
    }

    #[test]
    fn client_address_with_trusted_proxies() {
        let ranges = |entries: &[&str]| {
            entries
                .iter()
                .map(|e| parse_proxy_range(e).unwrap())
                .collect::<Vec<_>>()
        };
        let docker = ranges(&["172.16.0.0/12"]);
        assert_eq!(
            client_address(Some("172.18.0.2"), Some("203.0.113.7"), &docker),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("::ffff:172.18.0.2"), Some("203.0.113.7"), &docker),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("203.0.113.7"), &docker),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("172.32.0.2"), Some("203.0.113.7"), &docker),
            "172.32.0.2"
        );
        // Trusted hops are skipped, last entry first; the client's own
        // forged first entry is never reached.
        let trusted = ranges(&["172.16.0.0/12", "104.16.0.0/13"]);
        assert_eq!(
            client_address(
                Some("172.18.0.2"),
                Some("198.51.100.66, 203.0.113.7, 104.16.0.5"),
                &trusted
            ),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(
                Some("172.18.0.2"),
                Some("198.51.100.66, 203.0.113.7, 104.16.0.5"),
                &docker
            ),
            "104.16.0.5"
        );
        // A malformed entry stops the walk.
        assert_eq!(
            client_address(
                Some("172.18.0.2"),
                Some("203.0.113.7, unknown, 104.16.0.5"),
                &trusted
            ),
            "104.16.0.5"
        );
        assert_eq!(
            client_address(Some("172.18.0.2"), Some("unknown"), &trusted),
            "172.18.0.2"
        );
        assert_eq!(
            client_address(Some("172.18.0.2"), Some("203.0.113.7, "), &trusted),
            "172.18.0.2"
        );
        // A loopback entry is skipped like any trusted proxy.
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("203.0.113.7, 127.0.0.1"), &[]),
            "203.0.113.7"
        );
        // The first entry, when every hop is trusted.
        assert_eq!(
            client_address(Some("127.0.0.1"), Some("172.18.0.5"), &docker),
            "172.18.0.5"
        );
        assert_eq!(
            client_address(Some("172.18.0.2"), Some("127.0.0.1, 172.18.0.5"), &docker),
            "127.0.0.1"
        );
        // IPv6 ranges, keyed on the /64.
        let trusted_v6 = ranges(&["fd00::/8"]);
        assert_eq!(
            client_address(Some("fd12::2"), Some("2001:db8:1:2::8"), &trusted_v6),
            "2001:db8:1:2::/64"
        );
        assert_eq!(
            client_address(Some("fe00::2"), Some("2001:db8:1:2::8"), &trusted_v6),
            "fe00:0:0:0::/64"
        );
        // Never across address families.
        assert_eq!(
            client_address(Some("2001:db8::2"), Some("203.0.113.7"), &ranges(&["0.0.0.0/0"])),
            "2001:db8:0:0::/64"
        );
        assert_eq!(
            client_address(Some("198.51.100.2"), Some("203.0.113.7"), &ranges(&["::/0"])),
            "198.51.100.2"
        );
        // An address without a prefix trusts only itself.
        let single = ranges(&["172.18.0.2"]);
        assert_eq!(
            client_address(Some("172.18.0.2"), Some("203.0.113.7"), &single),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("172.18.0.3"), Some("203.0.113.7"), &single),
            "172.18.0.3"
        );
        // Prefixes that don't end on a byte.
        assert_eq!(
            client_address(Some("172.31.255.255"), Some("203.0.113.7"), &docker),
            "203.0.113.7"
        );
        assert_eq!(
            client_address(Some("172.15.255.255"), Some("203.0.113.7"), &docker),
            "172.15.255.255"
        );
    }

    #[test]
    fn parse_proxy_range_cases() {
        for entry in [
            "10.0.0.0/8",
            "10.0.0.1",
            " 172.16.0.0/12 ",
            "0.0.0.0/0",
            "fd00::/8",
            "::1",
            "2001:db8::/32",
            "::ffff:10.0.0.1",
        ] {
            assert!(parse_proxy_range(entry).is_some(), "{entry}");
        }
        for entry in [
            "",
            "10.0.0.0/",
            "10.0.0.0/33",
            "10.0.0.0/-1",
            "10.0.0.0/a",
            "10.0.0.0/8/1",
            "fd00::/129",
            "example.com",
            "10.0.0",
            "::ffff:10.0.0.0/104",
        ] {
            assert!(parse_proxy_range(entry).is_none(), "{entry}");
        }
        assert_eq!(
            parse_proxy_range("172.16.0.0/12"),
            Some(ProxyRange {
                v6: false,
                bytes: vec![172, 16, 0, 0],
                prefix: 12
            })
        );
        assert_eq!(
            parse_proxy_range("::1"),
            Some(ProxyRange {
                v6: true,
                bytes: vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                prefix: 128
            })
        );
        // An IPv4-mapped address counts as IPv4.
        assert_eq!(
            parse_proxy_range("::ffff:10.0.0.1"),
            Some(ProxyRange {
                v6: false,
                bytes: vec![10, 0, 0, 1],
                prefix: 32
            })
        );
    }
}
