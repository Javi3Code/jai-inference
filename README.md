# jai-inference

The inference monorepo: the core rate limiter, provider adapters, proxies and
standalone tools of the local AI stack, organized by layer.

## Layout

```
rate-limiter-adapter/       — the core rate limiter crate (Rust workspace root)
providers/
  └── nan/                  — nan (nan.builders) provider rate-limiter adapter
tools/
  ├── omlx/                 — omlx-client: augments the OMLX CLI (chat with
  │                           reasoning control, model discovery, stats, Pi
  │                           config sync); migrated from
  │                           local_llm/scripts/omlx_provider (bf0ae12)
  ├── nan-proxy/            — Go local relay that puts measured limits in front
  │                           of the nan provider; moved in with full history
  │                           via git subtree (e0c0c0a)
  └── smart-retrieval/      — Python smart-retrieval package + Pi extension;
                              moved in with full history via git subtree (e3a4b3f)
.agents/skills/
  └── omlx-provider-master/ — the provider-related omlx skill (moved in adb18e6)
```

`providers/` holds rate-limiter adapters; `tools/` holds standalone tools and
proxies.

## rate-limiter-adapter (core)

Concurrency + requests-per-minute (RPM) adapter for AI inference providers,
with TTL-based slot reclamation.

### Core features

- **Slot-based concurrency control** — bounded number of concurrent requests;
  the pool never grows beyond `max_concurrent`
- **TTL reclamation** — leases held past their TTL are zombies, reclaimed
  lazily on acquire (no background thread); a late `drop` of a reclaimed
  zombie is a no-op
- **RPM limiting** — optional exact sliding window (`max_requests_per_minute`)
  composed with concurrency: a request needs both free capacity and rate budget
- **Zero external dependencies** — pure `std::sync` + `std::time`
- **Provider-agnostic** — any AI provider can plug in

### Usage

```rust
use jai_inference_rate_limiter_adapter::{Config, RateLimiter};

let config = Config::builder()
    .max_concurrent(5)
    .slot_ttl(Duration::from_secs(300))
    .max_requests_per_minute(60)   // optional; omit to disable RPM
    .build();
let rl = RateLimiter::new(config);

// Blocks until capacity AND rate budget are available
let slot = rl.acquire().expect("rate limited");
// … do inference request …
drop(slot); // returns the slot to the pool
```

## providers/nan

The nan provider rate-limiter adapter, built on the core crate:

```rust
use jai_inference_nan_provider::{NanConfig, NanProvider};

let config = NanConfig::builder()
    .api_key(&api_key)
    .max_concurrent(3)
    .max_requests_per_minute(60)
    .build();
let provider = NanProvider::new(config);
let response = provider.chat("model-id", "your prompt").expect("chat failed");
```

## License

MIT