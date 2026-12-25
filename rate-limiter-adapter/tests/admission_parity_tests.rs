//! Cross-language admission parity conformance (S2, ODD audit-hardening-wave
//! T3): the Rust core and the Go bucket
//! (`providers/nan/internal/ratelimit/bucket.go`) implement admission
//! independently. The shared fixture `contracts/admission-parity-v1.json` is
//! the single source of truth — this file and the Go conformance test
//! (`providers/nan/internal/ratelimit/admission_parity_test.go`) both read it
//! and neither hardcodes the vectors, following the established loop-guard /
//! usage-v1 tripwire pattern.
//!
//! Scenarios marked `"stacks": ["rust", "go"]` pin the semantics BOTH stacks
//! express (weighted sliding-window RPM accounting — window slide, exact
//! edge, weight sum vs limit — and the FIFO expiry order observable through
//! the reported wait); they must produce identical observable outcomes in
//! both stacks. Scenarios marked `"stacks": ["rust"]` pin Rust-only
//! semantics the Go bucket cannot express (weighted costs above 1,
//! max-concurrency slots, TTL reclaim) — they are not cross-stack parity
//! claims and the Go test never runs them.
//!
//! The crate has zero runtime dependencies and no JSON facility (the same
//! constraint the loop-guard fixture reader works under), so the fixture is
//! parsed with the small std-only reader below. Timing is deterministic:
//! every scenario runs on the injectable [`FakeClock`] (S4/T2), never on
//! real-clock sleeps.

use jai_inference_rate_limiter_adapter::test_clock::FakeClock;
use jai_inference_rate_limiter_adapter::{Config, RateLimiter, Slot};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

// ── Minimal std-only JSON reader ──
//
// The fixture schema is owned by this contract: objects, arrays, strings,
// numbers, booleans and null. The reader is deliberately small — it parses
// the whole document into a `Json` tree and the accessors below panic with
// the scenario/step context on any shape violation.

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

struct Parser<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            b: text.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self
            .peek()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) {
        assert_eq!(
            self.peek(),
            Some(byte),
            "unexpected end of input at byte {}",
            self.pos
        );
        self.pos += 1;
    }

    fn value(&mut self) -> Json {
        self.skip_ws();
        match self.peek().expect("a JSON value") {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Json::Str(self.string()),
            b't' => {
                self.literal("true");
                Json::Bool(true)
            }
            b'f' => {
                self.literal("false");
                Json::Bool(false)
            }
            b'n' => {
                self.literal("null");
                Json::Null
            }
            _ => self.number(),
        }
    }

    fn literal(&mut self, word: &str) {
        assert!(
            self.b[self.pos..].starts_with(word.as_bytes()),
            "expected {word:?} at byte {}",
            self.pos
        );
        self.pos += word.len();
    }

    fn object(&mut self) -> Json {
        self.expect(b'{');
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Json::Obj(entries);
        }
        loop {
            self.skip_ws();
            let key = self.string();
            self.skip_ws();
            self.expect(b':');
            let value = self.value();
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Json::Obj(entries);
                }
                _ => panic!("expected ',' or '}}' in object at byte {}", self.pos),
            }
        }
    }

    fn array(&mut self) -> Json {
        self.expect(b'[');
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Json::Arr(items);
        }
        loop {
            items.push(self.value());
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Json::Arr(items);
                }
                _ => panic!("expected ',' or ']' in array at byte {}", self.pos),
            }
        }
    }

    fn string(&mut self) -> String {
        self.expect(b'"');
        let mut out = String::new();
        loop {
            let byte = self.peek().expect("unterminated string");
            self.pos += 1;
            match byte {
                b'"' => return out,
                b'\\' => {
                    let escape = self.peek().expect("unterminated escape");
                    self.pos += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        other => panic!("unsupported escape \\{} at byte {}", other, self.pos),
                    }
                }
                // The fixture is ASCII; multi-byte UTF-8 passes through.
                _ => out.push(byte as char),
            }
        }
    }

    fn number(&mut self) -> Json {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.b[start..self.pos]).expect("ascii number");
        Json::Num(
            text.parse()
                .unwrap_or_else(|err| panic!("invalid number {text:?}: {err}")),
        )
    }
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn require(&self, key: &str, ctx: &str) -> &Json {
        self.get(key)
            .unwrap_or_else(|| panic!("{ctx}: missing key {key:?}"))
    }

    fn as_arr(&self) -> &[Json] {
        match self {
            Json::Arr(items) => items,
            other => panic!("expected an array, got {other:?}"),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Json::Str(text) => text,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    fn as_u64(&self) -> u64 {
        match self {
            Json::Num(n) if *n >= 0.0 && n.fract() == 0.0 => *n as u64,
            other => panic!("expected a non-negative integer, got {other:?}"),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Json::Bool(value) => *value,
            other => panic!("expected a boolean, got {other:?}"),
        }
    }
}

// ── Fixture loading ──

fn load_fixture() -> Json {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts/admission-parity-v1.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing shared admission-parity fixture {}: {err}",
            path.display()
        )
    });
    let mut parser = Parser::new(&text);
    let value = parser.value();
    parser.skip_ws();
    assert_eq!(
        parser.pos,
        text.as_bytes().len(),
        "trailing content after the fixture JSON"
    );
    value
}

// ── Scenario model ──

struct Scenario {
    id: String,
    stacks: Vec<String>,
    rpm_limit: Option<u64>,
    window_seconds: u64,
    max_concurrent: Option<u64>,
    slot_ttl_seconds: Option<u64>,
    steps: Vec<Json>,
}

fn parse_scenarios(fixture: &Json) -> Vec<Scenario> {
    fixture
        .require("scenarios", "fixture")
        .as_arr()
        .iter()
        .map(|scenario| {
            let id = scenario.require("id", "scenario").as_str().to_string();
            let stacks = scenario
                .require("stacks", &id)
                .as_arr()
                .iter()
                .map(|value| value.as_str().to_string())
                .collect();
            let config = scenario.require("config", &id);
            let window_seconds = config.require("window_seconds", &id).as_u64();
            let rpm_limit = config.get("rpm_limit").map(Json::as_u64);
            let max_concurrent = config.get("max_concurrent").map(Json::as_u64);
            let slot_ttl_seconds = config.get("slot_ttl_seconds").map(Json::as_u64);
            let steps = scenario.require("steps", &id).as_arr().to_vec();
            Scenario {
                id,
                stacks,
                rpm_limit,
                window_seconds,
                max_concurrent,
                slot_ttl_seconds,
                steps,
            }
        })
        .collect()
}

fn is_shared(scenario: &Scenario) -> bool {
    scenario.stacks.iter().any(|stack| stack == "go")
}

fn cost(units: u64) -> NonZeroU32 {
    NonZeroU32::new(u32::try_from(units).expect("fixture weights fit u32"))
        .expect("weights are non-zero")
}

fn build_limiter(scenario: &Scenario, clock: Arc<FakeClock>) -> RateLimiter {
    let mut builder = Config::builder()
        .max_concurrent(scenario.max_concurrent.unwrap_or(4) as usize)
        .slot_ttl(Duration::from_secs(scenario.slot_ttl_seconds.unwrap_or(30)))
        .rate_window(Duration::from_secs(scenario.window_seconds));
    if let Some(limit) = scenario.rpm_limit {
        builder = builder.max_requests_per_minute(limit as usize);
    }
    RateLimiter::new_with_clock(
        builder.try_build().expect("the fixture config is valid"),
        clock,
    )
}

/// Run one fixture scenario against the Rust core on the fake clock. Every
/// step's observable outcome is asserted; a divergence from the fixture is a
/// test failure naming the scenario and the step.
fn run_scenario(scenario: &Scenario) {
    let clock = Arc::new(FakeClock::new());
    let limiter = build_limiter(scenario, clock.clone());
    let mut held: Vec<Slot> = Vec::new();

    for (index, step) in scenario.steps.iter().enumerate() {
        let ctx = format!("scenario {} step {index}", scenario.id);
        let op = step.require("op", &ctx).as_str();
        match op {
            "advance" => clock.advance(Duration::from_millis(step.require("ms", &ctx).as_u64())),
            "attempt" => {
                let weight = step.get("weight").map(Json::as_u64).unwrap_or(1);
                let hold = step.get("hold").map(Json::as_bool).unwrap_or(false);
                let expect = step.require("expect", &ctx).as_str();
                let result = if weight == 1 {
                    limiter.try_acquire()
                } else {
                    limiter.try_acquire_cost(cost(weight))
                };
                match expect {
                    "admit" => {
                        let slot = result
                            .unwrap_or_else(|| panic!("{ctx}: expected admission, got refusal"));
                        if hold {
                            held.push(slot);
                        }
                    }
                    "reject" => assert!(result.is_none(), "{ctx}: expected refusal, got admission"),
                    other => panic!("{ctx}: unknown expect {other:?}"),
                }
            }
            "release" => {
                let slot = held
                    .pop()
                    .unwrap_or_else(|| panic!("{ctx}: release with no held slot"));
                drop(slot);
            }
            "expect_retry_after_ms" => {
                let want = Duration::from_millis(step.require("ms", &ctx).as_u64());
                let snapshot = limiter
                    .rate_limit_snapshot()
                    .unwrap_or_else(|| panic!("{ctx}: RPM limiting is off"));
                let got = snapshot
                    .reset_after
                    .unwrap_or_else(|| panic!("{ctx}: the window holds no grant"));
                assert_eq!(got, want, "{ctx}: retry-after mismatch");
            }
            "expect_state" => {
                let stats = limiter.stats();
                if let Some(value) = step.get("active") {
                    assert_eq!(stats.active, value.as_u64() as usize, "{ctx}: active");
                }
                if let Some(value) = step.get("available") {
                    assert_eq!(stats.available, value.as_u64() as usize, "{ctx}: available");
                }
                if let Some(value) = step.get("rpm_used") {
                    assert_eq!(
                        stats.rpm_used,
                        Some(value.as_u64() as usize),
                        "{ctx}: rpm_used"
                    );
                }
                if let Some(value) = step.get("rpm_remaining") {
                    assert_eq!(
                        stats.rpm_remaining,
                        Some(value.as_u64() as usize),
                        "{ctx}: rpm_remaining"
                    );
                }
                if let Some(value) = step.get("expired_total") {
                    assert_eq!(
                        stats.expired_total,
                        value.as_u64() as usize,
                        "{ctx}: expired_total"
                    );
                }
            }
            "reclaim" => {
                let want = step.require("expect_reclaimed", &ctx).as_u64();
                let got = limiter.reclaim() as u64;
                assert_eq!(got, want, "{ctx}: reclaimed count");
            }
            other => panic!("{ctx}: unknown op {other:?}"),
        }
    }
}

// ── Conformance tests ──

/// The fixture is versioned, its scenarios are well formed, and every
/// scenario marked for Go uses only ops the Go bucket can express — a
/// vector the Go side cannot run must never sneak into a shared scenario.
#[test]
fn admission_parity_fixture_shape() {
    let fixture = load_fixture();
    assert_eq!(
        fixture.require("contract", "fixture").as_str(),
        "admission-parity"
    );
    assert_eq!(fixture.require("version", "fixture").as_str(), "v1");
    assert_eq!(
        fixture.require("window_seconds", "fixture").as_u64(),
        60,
        "the Go window is fixed at 60 s"
    );

    let scenarios = parse_scenarios(&fixture);
    assert!(!scenarios.is_empty(), "the fixture carries no scenarios");

    let mut ids: Vec<&str> = Vec::new();
    let mut shared = 0usize;
    let mut rust_only = 0usize;
    for scenario in &scenarios {
        assert!(
            !ids.contains(&scenario.id.as_str()),
            "duplicate scenario id {}",
            scenario.id
        );
        ids.push(&scenario.id);
        assert!(!scenario.stacks.is_empty(), "{}: no stacks", scenario.id);
        for stack in &scenario.stacks {
            assert!(
                stack == "rust" || stack == "go",
                "{}: unknown stack {stack:?}",
                scenario.id
            );
        }
        assert_eq!(
            scenario.window_seconds,
            fixture.require("window_seconds", "fixture").as_u64(),
            "{}: the window must be the fixture window",
            scenario.id
        );
        assert!(!scenario.steps.is_empty(), "{}: no steps", scenario.id);

        if is_shared(scenario) {
            shared += 1;
            assert!(
                scenario.rpm_limit.is_some_and(|limit| limit >= 1),
                "{}: a shared scenario needs an RPM limit",
                scenario.id
            );
            assert!(
                scenario.max_concurrent.is_none() && scenario.slot_ttl_seconds.is_none(),
                "{}: a shared scenario must not configure capacity",
                scenario.id
            );
            for (index, step) in scenario.steps.iter().enumerate() {
                let ctx = format!("{} step {index}", scenario.id);
                match step.require("op", &ctx).as_str() {
                    "advance" => {
                        step.require("ms", &ctx);
                    }
                    "attempt" => {
                        let weight = step.get("weight").map(Json::as_u64).unwrap_or(1);
                        assert_eq!(
                            weight, 1,
                            "{ctx}: the Go bucket cannot express weight > 1"
                        );
                        assert!(
                            step.get("hold").is_none(),
                            "{ctx}: the Go bucket cannot hold slots"
                        );
                        let expect = step.require("expect", &ctx).as_str();
                        assert!(
                            expect == "admit" || expect == "reject",
                            "{ctx}: unknown expect {expect:?}"
                        );
                    }
                    "expect_retry_after_ms" => {
                        step.require("ms", &ctx);
                    }
                    other => panic!(
                        "{ctx}: op {other:?} is not Go-expressible and must not be in a shared scenario"
                    ),
                }
            }
        } else {
            rust_only += 1;
            assert_eq!(
                scenario.stacks,
                vec!["rust".to_string()],
                "{}: a non-shared scenario must be marked rust-only",
                scenario.id
            );
        }
    }
    assert!(shared >= 1, "no shared (rust+go) scenarios");
    assert!(rust_only >= 1, "no rust-only scenarios");
}

/// The shared scenarios — the actual cross-language parity vectors — produce
/// the fixture's observable outcomes on the Rust core. The Go conformance
/// test asserts the same outcomes for the same scenarios.
#[test]
fn admission_parity_shared_scenarios() {
    let fixture = load_fixture();
    for scenario in parse_scenarios(&fixture) {
        if is_shared(&scenario) {
            run_scenario(&scenario);
        }
    }
}

/// The Rust-only scenarios (weighted cost above 1, concurrency slots, TTL
/// reclaim) match the fixture. The Go bucket cannot express them, so these
/// are pinned here alone — they are not cross-stack parity claims.
#[test]
fn admission_parity_rust_only_scenarios() {
    let fixture = load_fixture();
    for scenario in parse_scenarios(&fixture) {
        if !is_shared(&scenario) {
            run_scenario(&scenario);
        }
    }
}
