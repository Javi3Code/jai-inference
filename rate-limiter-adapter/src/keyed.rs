//! Keyed rate limiting (R1): one independent [`RateLimiter`] per key, held
//! in a bounded, sharded key table with lazy idle eviction.
//!
//! [`KeyedRateLimiter`] maps string keys (a tenant, a model, a caller
//! identity) to independent [`RateLimiter`] pools built from the same
//! [`Config`]: exhausting one key's capacity or rate budget never touches
//! another key's. The table itself is **bounded** — it never holds more than
//! [`KeyedOptions::max_keys`] entries — so a flood of distinct keys cannot
//! grow memory without limit:
//!
//! - A key is *idle* when it has no active lease, no parked waiter, and has
//!   not been touched for [`KeyedOptions::idle_ttl`]. "Touched" means an
//!   acquire-path call ([`KeyedRateLimiter::acquire`],
//!   [`KeyedRateLimiter::try_acquire`],
//!   [`KeyedRateLimiter::try_acquire_for`]) for that key, successful or not;
//!   reads ([`KeyedRateLimiter::stats`], [`KeyedRateLimiter::len`]) do not
//!   touch, so an observed-but-unused key can still be reclaimed.
//! - On a miss when the table is full, the limiter evicts one idle key —
//!   the least recently used — and inserts the new key. When every entry is
//!   live, the request is refused immediately with
//!   [`AcquireError::Overloaded`] and nothing is allocated for it: the table
//!   never grows past `max_keys`.
//! - [`KeyedRateLimiter::evict_idle`] sweeps every key idle beyond
//!   `idle_ttl`. Eviction is lazy — on access and on `evict_idle` — and
//!   never runs on a background thread, like every other reclamation in this
//!   crate.
//!
//! An evicted key's budget does **not** survive: [`KeyedRateLimiter::stats`]
//! returns `None` for an unknown or evicted key, and a later access to an
//! evicted key starts from a fresh limiter.
//!
//! # Sharding
//!
//! The table is spread across a fixed number of interior mutex shards
//! (constant [`SHARDS`]), selected by the key's hash, so unrelated keys do
//! not contend on one global lock: the hot path (an existing key) takes one
//! shard lock briefly, clones the key's [`RateLimiter`] (an `Arc` clone),
//! and releases it before any blocking acquire. A global atomic counter
//! tracks the table size so the `max_keys` bound holds exactly across
//! shards; no external crates are involved.
//!
//! # Identity discipline
//!
//! Keys must come from an **authenticated principal** — a verified
//! credential, tenant id or model id the server itself resolved — never from
//! a raw client-supplied header (`X-Forwarded-For`, `Forwarded`,
//! `X-Request-Id`, body fields). A client-chosen key lets one client mint
//! unlimited keys and walk around the bound, or pin another tenant's key.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::{AcquireError, Config, ConfigError, OverloadedError, RateLimiter, Slot, Stats};

/// Fixed number of interior mutex shards the key table is spread across.
/// Unrelated keys hash to different shards and do not contend; the constant
/// is deliberately small and fixed — the table is bounded by `max_keys`
/// anyway, and a fixed shard count keeps the memory layout predictable.
const SHARDS: usize = 16;

/// Options for [`KeyedRateLimiter::try_new`].
///
/// Both fields are validated by [`KeyedRateLimiter::try_new`]:
/// `max_keys` must be at least 1 and `idle_ttl` must be greater than zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyedOptions {
    /// Maximum number of keys the table holds at once. Must be at least 1:
    /// a zero bound would hold no keys at all. The table never exceeds this
    /// many entries, whatever the access pattern.
    pub max_keys: usize,
    /// How long a key may go untouched before it counts as idle and can be
    /// evicted. Must be greater than zero: a zero TTL would make every key
    /// idle the instant it was created.
    pub idle_ttl: Duration,
}

/// One key's entry: its independent limiter plus the last time an
/// acquire-path call touched it. Mutated only under the owning shard lock.
struct Entry {
    limiter: RateLimiter,
    last_touched: Instant,
}

/// One shard of the key table: a mutex-guarded map of keys to entries.
struct Shard {
    entries: Mutex<HashMap<String, Entry>>,
}

/// State shared between clones of a [`KeyedRateLimiter`].
struct KeyedState {
    /// The config every per-key limiter is built from (same budget, same
    /// limits for every key).
    config: Config,
    /// The table bound: never more than this many entries.
    max_keys: usize,
    /// The idle threshold: a key untouched for this long, with no active
    /// lease and no parked waiter, is idle.
    idle_ttl: Duration,
    /// The fixed shard array.
    shards: Vec<Shard>,
    /// Number of entries currently in the table. Maintained so the `max_keys`
    /// bound holds exactly across shards: an insert takes a ticket with
    /// `fetch_add` before it inserts (and releases it if a concurrent insert
    /// of the same key won the race), an eviction releases one after removing
    /// the entry. The counter is therefore always >= the real table size, and
    /// an insert only proceeds while it stays <= `max_keys` — the bound can
    /// never be exceeded, and a transient overcount only ever refuses early.
    entries: AtomicUsize,
    /// S4/T2: the monotonic clock the idle clock reads — `last_touched`
    /// stamps and the idle comparisons. [`crate::SystemClock`] by default;
    /// a test can inject a manually advanced clock
    /// ([`KeyedRateLimiter::try_new_with_clock`]).
    clock: Arc<dyn crate::MonoClock>,
}

/// Acquire the shard lock, recovering the guard even if the mutex was
/// poisoned: one panic while locked must not brick every later call (same
/// poison-tolerance rule as the pool lock in `semaphore.rs`).
fn lock_shard(entries: &Mutex<HashMap<String, Entry>>) -> MutexGuard<'_, HashMap<String, Entry>> {
    entries.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Is this entry idle right now — untouched for `idle_ttl`, with no active
/// lease and no parked waiter? Takes the key's pool lock briefly (shard lock
/// -> pool lock is the only lock order in this module; the pool never takes
/// a shard lock, so no deadlock is possible).
fn is_idle(entry: &Entry, now: Instant, idle_ttl: Duration) -> bool {
    if now.saturating_duration_since(entry.last_touched) < idle_ttl {
        return false;
    }
    let stats = entry.limiter.stats();
    stats.active == 0 && stats.waiting == 0
}

/// A rate limiter that maps string keys to independent [`RateLimiter`]
/// pools, with a bounded key table and lazy idle eviction (R1).
///
/// Every key owns an independent [`RateLimiter`] built from the same
/// [`Config`]: same budget, same limits, fully separate state. The table
/// never holds more than [`KeyedOptions::max_keys`] entries; on a miss with
/// the table full it evicts one idle key (least recently used) and inserts
/// the new key, and when every entry is live it refuses immediately with
/// [`AcquireError::Overloaded`] without allocating anything. Eviction is
/// lazy — on access and on [`KeyedRateLimiter::evict_idle`] — never on a
/// background thread.
///
/// An evicted key's budget does not survive: [`KeyedRateLimiter::stats`]
/// returns `None` for an unknown or evicted key, and a later access to an
/// evicted key starts from a fresh limiter.
///
/// Thread-safe: `Send + Sync`, and cheap to clone — clones share the same
/// state (see the compile-time assertion in the crate root).
///
/// **Identity discipline:** keys must come from an authenticated principal,
/// never a raw client header (see the module docs).
///
/// ```no_run
/// use jai_inference_rate_limiter_adapter::{Config, KeyedOptions, KeyedRateLimiter};
/// use std::time::Duration;
///
/// let config = Config::builder()
///     .max_concurrent(5)
///     .slot_ttl(Duration::from_secs(300))
///     .max_requests_per_minute(60)
///     .try_build()
///     .expect("valid configuration");
/// let keyed = KeyedRateLimiter::try_new(
///     config,
///     KeyedOptions {
///         max_keys: 1024,
///         idle_ttl: Duration::from_secs(300),
///     },
/// )
/// .expect("valid keyed options");
///
/// // Each tenant gets an independent budget from the same config.
/// let slot = keyed.acquire("tenant-42").expect("acquired for tenant-42");
/// // … make the inference request …
/// drop(slot);
///
/// assert!(keyed.stats("tenant-42").is_some());
/// assert!(keyed.stats("nobody").is_none());
/// assert_eq!(keyed.len(), 1);
/// keyed.evict_idle(); // sweeps keys idle beyond idle_ttl
/// ```
#[derive(Clone)]
pub struct KeyedRateLimiter {
    state: Arc<KeyedState>,
}

impl std::fmt::Debug for KeyedRateLimiter {
    /// Renders the table size and the bound; cheap, no per-key reads.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedRateLimiter")
            .field("len", &self.len())
            .field("max_keys", &self.state.max_keys)
            .field("idle_ttl", &self.state.idle_ttl)
            .finish()
    }
}

impl KeyedRateLimiter {
    /// Build a keyed limiter from a [`Config`] and [`KeyedOptions`].
    ///
    /// # Errors
    ///
    /// - [`ConfigError::ZeroMaxKeys`] — `max_keys` was 0: the table would
    ///   hold no keys at all.
    /// - [`ConfigError::ZeroIdleTtl`] — `idle_ttl` was zero: every key would
    ///   be idle the instant it was created.
    ///
    /// The [`Config`] itself is not re-validated here: build it with
    /// [`Config::builder`] (its `try_build` validates the fields).
    pub fn try_new(config: Config, options: KeyedOptions) -> Result<Self, ConfigError> {
        Self::try_new_with_clock(config, options, Arc::new(crate::SystemClock))
    }

    /// Build a keyed limiter from a [`Config`], [`KeyedOptions`] and an
    /// injectable monotonic clock (S4/T2, mirroring the Go bucket's
    /// `NewWithClock`): the idle clock — `last_touched` stamps and the
    /// idle comparisons behind [`KeyedRateLimiter::evict_idle`] — reads
    /// `clock` instead of `Instant::now`, so a
    /// [`clock::test_clock::FakeClock`] makes idle eviction deterministic
    /// without real-clock sleeps.
    ///
    /// # Errors
    ///
    /// Same cases as [`KeyedRateLimiter::try_new`]:
    /// [`ConfigError::ZeroMaxKeys`] and [`ConfigError::ZeroIdleTtl`].
    pub fn try_new_with_clock(
        config: Config,
        options: KeyedOptions,
        clock: Arc<dyn crate::MonoClock>,
    ) -> Result<Self, ConfigError> {
        if options.max_keys == 0 {
            return Err(ConfigError::ZeroMaxKeys);
        }
        if options.idle_ttl.is_zero() {
            return Err(ConfigError::ZeroIdleTtl);
        }
        let shards = (0..SHARDS)
            .map(|_| Shard {
                entries: Mutex::new(HashMap::new()),
            })
            .collect();
        Ok(Self {
            state: Arc::new(KeyedState {
                config,
                max_keys: options.max_keys,
                idle_ttl: options.idle_ttl,
                shards,
                entries: AtomicUsize::new(0),
                clock,
            }),
        })
    }

    /// Acquire a slot for `key`, blocking until its independent pool admits
    /// one. A miss inserts the key's limiter (evicting one idle key when the
    /// table is full); when every entry is live the request is refused at
    /// once with [`AcquireError::Overloaded`] and nothing is allocated.
    ///
    /// The call touches the key (restarts its idle clock) whether it is
    /// granted or refused. Blocking happens on the key's own pool, outside
    /// any shard lock: one key's wait never blocks another key's access.
    pub fn acquire(&self, key: &str) -> Result<Slot, AcquireError> {
        self.limiter_for(key)?.acquire()
    }

    /// Try to acquire a slot for `key` without blocking. Same miss/insert
    /// and table-full rules as [`KeyedRateLimiter::acquire`]; a table-full
    /// refusal is reported as `None` (the `Option` channel cannot carry the
    /// [`AcquireError::Overloaded`] detail — use `acquire` or
    /// `try_acquire_for` when the refusal reason matters).
    pub fn try_acquire(&self, key: &str) -> Option<Slot> {
        self.limiter_for(key).ok()?.try_acquire()
    }

    /// Acquire a slot for `key`, blocking at most `timeout` on its own pool.
    /// Same miss/insert and table-full rules as [`KeyedRateLimiter::acquire`].
    pub fn try_acquire_for(&self, key: &str, timeout: Duration) -> Result<Slot, AcquireError> {
        self.limiter_for(key)?.try_acquire_for(timeout)
    }

    /// Snapshot of `key`'s limiter counters, or `None` when the key is
    /// unknown or was evicted. A read: it does not touch the key, so an
    /// observed-but-unused key can still go idle and be evicted.
    pub fn stats(&self, key: &str) -> Option<Stats> {
        self.lookup(key, false).map(|limiter| limiter.stats())
    }

    /// Number of keys currently in the table (live or idle; idle keys stay
    /// until evicted). Never exceeds [`KeyedOptions::max_keys`].
    pub fn len(&self) -> usize {
        self.state
            .shards
            .iter()
            .map(|shard| lock_shard(&shard.entries).len())
            .sum()
    }

    /// Whether the table holds no keys. Companion of [`KeyedRateLimiter::len`].
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Sweep every key idle beyond [`KeyedOptions::idle_ttl`] — no active
    /// lease, no parked waiter, untouched for `idle_ttl` — and drop it.
    /// Returns the number of keys swept. Lazy, like every other reclamation
    /// in this crate: no background thread. An evicted key's budget does not
    /// survive; a later access starts from a fresh limiter.
    pub fn evict_idle(&self) -> usize {
        let now = self.state.clock.now();
        let mut swept = 0;
        for shard in &self.state.shards {
            let mut entries = lock_shard(&shard.entries);
            let before = entries.len();
            entries.retain(|_, entry| !is_idle(entry, now, self.state.idle_ttl));
            swept += before - entries.len();
        }
        if swept > 0 {
            self.state.entries.fetch_sub(swept, Ordering::SeqCst);
        }
        swept
    }

    /// The shard a key maps to: its hash modulo the fixed shard count.
    fn shard_index(key: &str) -> usize {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() % SHARDS as u64) as usize
    }

    /// Test-only hook (S4 audit hardening): poison the shard mutex that
    /// owns `key` by panicking while holding its guard, so the recovery
    /// tests (`tests/poison_tests.rs`) can pin the `PoisonError::into_inner`
    /// tolerance in [`lock_shard`]. Never called by the crate itself; the
    /// panic is the mechanism, not a bug.
    #[doc(hidden)]
    pub(crate) fn poison_shard_lock_for_tests(&self, key: &str) -> ! {
        let shard = &self.state.shards[Self::shard_index(key)];
        let _guard = lock_shard(&shard.entries);
        panic!("rate-limiter test hook: poisoned the keyed shard lock");
    }

    /// Look up `key`'s limiter, optionally touching it (restarting its idle
    /// clock). Takes the shard lock only; the returned limiter is an `Arc`
    /// clone, so the lock is released before any pool work.
    fn lookup(&self, key: &str, touch: bool) -> Option<RateLimiter> {
        let shard = &self.state.shards[Self::shard_index(key)];
        let mut entries = lock_shard(&shard.entries);
        let entry = entries.get_mut(key)?;
        if touch {
            entry.last_touched = self.state.clock.now();
        }
        Some(entry.limiter.clone())
    }

    /// Resolve `key` to its limiter: an existing key is touched and returned;
    /// a miss inserts a fresh limiter, evicting one idle key when the table
    /// is full, or refuses with [`AcquireError::Overloaded`] when every
    /// entry is live.
    fn limiter_for(&self, key: &str) -> Result<RateLimiter, AcquireError> {
        if let Some(limiter) = self.lookup(key, true) {
            return Ok(limiter);
        }
        self.insert(key)
    }

    /// Insert a fresh limiter for `key` under the `max_keys` bound: take a
    /// ticket with the table counter, evicting one idle key when the table
    /// is full, then insert under the target shard lock. A concurrent insert
    /// of the same key releases this caller's ticket and shares the winner's
    /// limiter.
    fn insert(&self, key: &str) -> Result<RateLimiter, AcquireError> {
        loop {
            let prev = self.state.entries.fetch_add(1, Ordering::SeqCst);
            if prev < self.state.max_keys {
                break;
            }
            // The table is full: release the ticket and try to evict one
            // idle key. When every entry is live, refuse at once — nothing
            // is allocated for the new key.
            self.state.entries.fetch_sub(1, Ordering::SeqCst);
            if self.evict_one_idle().is_none() {
                return Err(AcquireError::Overloaded(OverloadedError::key_table_full(
                    self.state.max_keys,
                )));
            }
        }
        let shard = &self.state.shards[Self::shard_index(key)];
        let mut entries = lock_shard(&shard.entries);
        if let Some(entry) = entries.get_mut(key) {
            // A concurrent insert of the same key won the race: release our
            // ticket and share their limiter.
            entry.last_touched = self.state.clock.now();
            self.state.entries.fetch_sub(1, Ordering::SeqCst);
            return Ok(entry.limiter.clone());
        }
        // The key's pool inherits the keyed clock (S4/T2): its TTL and
        // window timing read the same clock as the idle clock.
        let limiter =
            RateLimiter::new_with_clock(self.state.config.clone(), Arc::clone(&self.state.clock));
        entries.insert(
            key.to_string(),
            Entry {
                limiter: limiter.clone(),
                last_touched: self.state.clock.now(),
            },
        );
        Ok(limiter)
    }

    /// Evict one idle key — the least recently used — returning its key, or
    /// `None` when no entry is idle. Scans every shard for idle candidates
    /// (one shard lock at a time, never two at once), then revalidates the
    /// chosen candidate under its shard lock: an entry touched or evicted
    /// since the scan is skipped. The safe direction is always taken — a
    /// candidate that turned live is refused, never evicted.
    fn evict_one_idle(&self) -> Option<String> {
        let now = self.state.clock.now();
        let mut candidates: Vec<(usize, String, Instant)> = Vec::new();
        for (index, shard) in self.state.shards.iter().enumerate() {
            let entries = lock_shard(&shard.entries);
            for (key, entry) in entries.iter() {
                if is_idle(entry, now, self.state.idle_ttl) {
                    candidates.push((index, key.clone(), entry.last_touched));
                }
            }
        }
        // Least recently used first.
        candidates.sort_by_key(|(_, _, last_touched)| *last_touched);
        for (index, key, _) in candidates {
            let shard = &self.state.shards[index];
            let mut entries = lock_shard(&shard.entries);
            let evicted = match entries.get(&key) {
                Some(entry) if is_idle(entry, self.state.clock.now(), self.state.idle_ttl) => {
                    entries.remove(&key);
                    true
                }
                _ => false,
            };
            if evicted {
                self.state.entries.fetch_sub(1, Ordering::SeqCst);
                return Some(key);
            }
        }
        None
    }
}
