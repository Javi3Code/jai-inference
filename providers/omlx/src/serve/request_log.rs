//! The append-only JSONL request log: rotation, failure accounting and the
//! usage/v1 row construction.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::json;

use super::streaming::Usage;
use super::telemetry::utc_rfc3339;

/// The durable default request-log file name (S2b): the usage/v1 source
/// exists at `~/.omlx/omlx-requests.jsonl` without configuration.
pub(super) const DEFAULT_REQUEST_LOG_FILE: &str = "omlx-requests.jsonl";

/// The default request-log ceiling (S2): the same cap nan's usage log keeps
/// (`DefaultMaxBytes` in `providers/nan/internal/telemetry`), so both
/// durable logs rotate under one discipline.
pub(super) const DEFAULT_REQUEST_LOG_MAX_BYTES: u64 = 64 << 20; // 64 MiB

/// The request-log path in effect: the explicit `--request-log` value wins
/// (S4: the flag keeps working unchanged); otherwise the durable default
/// under `~/.omlx` (S2b). `None` when neither is available — no flag and no
/// `HOME` — so the log stays opt-in and no path is ever fabricated.
pub(super) fn resolve_request_log_path(
    explicit: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".omlx").join(DEFAULT_REQUEST_LOG_FILE)))
}

/// The append-only JSONL request log: one line per request the proxy
/// answers — forwarded requests, interrupted streams, admission refusals and
/// dead-upstream 502s (nan logs the same set: "a refusal is a failure with
/// no tokens") — bounded by rotation (S2, nan's usage-log discipline): when
/// the next line
/// would pass the cap, the file moves aside to `<path>.1` (replacing any
/// previous rotated file) and a fresh one opens. A rotation that cannot
/// complete keeps the log writable through the existing file — the line
/// still lands, the failure is counted (`rotation_failures`) and the next
/// write retries, so the rotation completes once the condition clears.
/// While rotation keeps failing, though, the log must not grow past the cap
/// without bound (R1-001): every failed rotation after the first sheds its
/// line instead of appending it — counted in `rotation_failures` and
/// `write_failures` — so the file stays bounded, and every write still
/// retries, so logging resumes once the condition clears. A rotation that
/// completed is never counted as a failure, even when the retired file's
/// close fails — that is not a failed rotation (S13b). An append that fails
/// loses its line: it is counted (`write_failures`, visible on `/stats`) and
/// warned once per failure episode — never silent, never a per-line spam.
/// Bodies, headers and credentials never enter it.
pub(super) struct RequestLog {
    path: PathBuf,
    /// The open file and its size, guarded together: the size drives the
    /// rotation decision and must never disagree with the descriptor.
    pub(super) state: Mutex<RequestLogFile>,
    max_bytes: u64,
    /// One warning per failure episode (S2): set on the first failed append,
    /// cleared by the first success that follows — a flaky disk warns per
    /// episode, never per line and never once forever.
    pub(super) warned: AtomicBool,
    write_failures: AtomicU64,
    rotation_failures: AtomicU64,
}

/// The request log's open state: the descriptor, the bytes written through it
/// since the last rotation, and the rotation-failure streak.
pub(super) struct RequestLogFile {
    file: std::fs::File,
    pub(super) size: u64,
    /// Consecutive rotation failures since the last completed rotation or
    /// open (R1-001): drives the shed decision — the first failed rotation
    /// absorbs the line (S2), while rotation keeps failing the log stops
    /// appending past the cap. Guarded by the state mutex like the rest.
    rotation_fail_streak: u64,
}

/// The outcome of one append attempt under the state lock: the line landed,
/// the line was shed to keep the log bounded while rotation keeps failing
/// (R1-001), or the append failed and the line was lost (S2).
pub(super) enum AppendOutcome {
    Landed,
    Shed,
    Failed(std::io::Error),
}

impl RequestLog {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|err| format!("cannot open the request log {}: {err}", path.display()))?;
        // The size starts at the existing file's length (nan's discipline): a
        // log opened fresh and one already near the cap rotate on the same
        // rule, and a reopened log never restarts the count.
        let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            state: Mutex::new(RequestLogFile {
                file,
                size,
                rotation_fail_streak: 0,
            }),
            max_bytes: DEFAULT_REQUEST_LOG_MAX_BYTES,
            warned: AtomicBool::new(false),
            write_failures: AtomicU64::new(0),
            rotation_failures: AtomicU64::new(0),
        })
    }

    /// Set the size cap (test seam): the default equals nan's usage-log cap;
    /// the tests inject a small one to exercise rotation without writing
    /// 64 MiB.
    #[cfg(test)]
    pub(super) fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub(super) fn record(&self, line: &str) {
        let outcome = match self.state.lock() {
            Ok(mut state) => self.append_locked(&mut state, line),
            Err(_) => AppendOutcome::Failed(std::io::Error::other("request log lock poisoned")),
        };
        match outcome {
            AppendOutcome::Landed => self.note_append_result(Ok(())),
            // A shed line is counted inside the append (R1-001): both
            // counters move, the line is never appended, and the
            // append-failure episode state stays untouched — a shed is not
            // an append success.
            AppendOutcome::Shed => {}
            AppendOutcome::Failed(err) => self.note_append_result(Err(err)),
        }
    }

    /// The outcome of one append attempt (S2): a failure counts and warns
    /// once per episode — the warning re-arms on the first success — and the
    /// counter is what `/stats` reports, so a loss is never silent even
    /// between warnings. A success never uncounts a failure.
    pub(super) fn note_append_result(&self, result: std::io::Result<()>) {
        match result {
            Ok(()) => self.warned.store(false, Ordering::Relaxed),
            Err(err) => {
                self.write_failures.fetch_add(1, Ordering::Relaxed);
                if !self.warned.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "omlx-client: request log append failed ({err}); continuing without it"
                    );
                }
            }
        }
    }

    /// Lost lines (S2, R1-001): failed appends plus the lines shed while
    /// rotation keeps failing past the cap — the counter `/stats` reports
    /// under `request_log.write_failures`.
    pub(super) fn write_failures(&self) -> u64 {
        self.write_failures.load(Ordering::Relaxed)
    }

    /// Rotations the logger could not complete (S2, nan's discipline; S13b):
    /// a rename that failed or an open that failed. The first such rotation
    /// absorbed the line — the log stayed writable through the existing
    /// file; while rotation keeps failing, further ones shed the line to keep
    /// the file bounded (counted here and in `write_failures` as the lost
    /// line). A rotation that completed is never counted, even when the
    /// retired file's close fails.
    pub(super) fn rotation_failures(&self) -> u64 {
        self.rotation_failures.load(Ordering::Relaxed)
    }

    /// One append attempt under the state lock: rotate first when the line
    /// would pass the cap, then append. The `size > 0` guard is nan's: a
    /// file that opened empty grows past the cap only when the line itself
    /// is larger than the cap — a line never splits. A rotation the logger
    /// cannot complete must not silence the log (S2, nan's discipline): the
    /// existing file stays open, the line lands through it, and the failure
    /// is counted. While rotation keeps failing, though, the log must not
    /// grow past the cap without bound (R1-001): every failed rotation after
    /// the first sheds its line — counted, never appended — until a rotation
    /// completes again.
    pub(super) fn append_locked(&self, state: &mut RequestLogFile, line: &str) -> AppendOutcome {
        if state.size > 0 && state.size + line.len() as u64 > self.max_bytes {
            match self.rotate_locked(state) {
                Ok(()) => state.rotation_fail_streak = 0,
                Err(_) => {
                    self.rotation_failures.fetch_add(1, Ordering::Relaxed);
                    state.rotation_fail_streak += 1;
                    if state.rotation_fail_streak > 1 {
                        // R1-001: rotation keeps failing — appending would
                        // grow the file past the cap without bound. The line
                        // is shed: the rotation failure counted above, the
                        // lost line counted here, and the next write still
                        // retries, so logging resumes once the condition
                        // clears.
                        self.write_failures.fetch_add(1, Ordering::Relaxed);
                        return AppendOutcome::Shed;
                    }
                }
            }
        }
        if let Err(err) = state.file.write_all(line.as_bytes()) {
            return AppendOutcome::Failed(err);
        }
        if let Err(err) = state.file.flush() {
            return AppendOutcome::Failed(err);
        }
        state.size += line.len() as u64;
        AppendOutcome::Landed
    }

    /// Rotate at the cap (S2, nan's discipline): move the file aside to
    /// `<path>.1` — replacing any previous rotated file — and open a fresh
    /// one. The caller holds the state lock. A rotation that cannot complete
    /// leaves the open descriptor pointing at the log's own path: when the
    /// rename fails the file is still there and the descriptor still points
    /// at it, and when the open fails after a successful rename the rotated
    /// file is moved back. The next write retries, so a later rotation
    /// completes once the condition clears. The rotation's outcome is the
    /// rename and the fresh open alone: the retired descriptor drops on its
    /// own and a close failure there is not a failed rotation (S13b).
    pub(super) fn rotate_locked(&self, state: &mut RequestLogFile) -> std::io::Result<()> {
        let mut aside_name = self.path.as_os_str().to_os_string();
        aside_name.push(".1");
        let aside = PathBuf::from(aside_name);
        let mut renamed = false;
        match std::fs::rename(&self.path, &aside) {
            Ok(()) => renamed = true,
            // The log file is gone: start a fresh one, as before.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // The file could not be moved aside: keep the open descriptor and
            // let the caller count the failure.
            Err(err) => return Err(err),
        }
        let file = match std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(err) => {
                if renamed {
                    // Put the old file back so the open descriptor keeps
                    // pointing at the log's own path (nan's discipline).
                    let _ = std::fs::rename(&aside, &self.path);
                }
                return Err(err);
            }
        };
        state.file = file;
        state.size = 0;
        Ok(())
    }
}

/// One request-log row: ts (UTC RFC3339), status, wait_time_ms always; model
/// and the usage tokens only when they could be obtained cheaply. The row is
/// a `usage/v1` record (provider-contract §5): `usage_seen` is the honesty
/// flag — false when the upstream carried no usage block, in which case the
/// token keys stay absent, never zero-invented (S3). The optional breakdowns
/// (`cached_tokens`, `reasoning_tokens`) are emitted only when the upstream
/// reported them; a 0 breakdown is indistinguishable from not reported.
pub(super) fn request_log_row(
    model: Option<&str>,
    status: u16,
    wait_time_ms: u64,
    usage: Option<Usage>,
) -> String {
    let mut row = serde_json::Map::new();
    row.insert("ts".to_string(), json!(utc_rfc3339(SystemTime::now())));
    row.insert("status".to_string(), json!(status));
    row.insert("wait_time_ms".to_string(), json!(wait_time_ms));
    if let Some(model) = model {
        row.insert("model".to_string(), json!(model));
    }
    row.insert("usage_seen".to_string(), json!(usage.is_some()));
    if let Some(usage) = usage {
        row.insert("prompt_tokens".to_string(), json!(usage.prompt_tokens));
        row.insert(
            "completion_tokens".to_string(),
            json!(usage.completion_tokens),
        );
        if usage.cached_tokens > 0 {
            row.insert("cached_tokens".to_string(), json!(usage.cached_tokens));
        }
        if usage.reasoning_tokens > 0 {
            row.insert(
                "reasoning_tokens".to_string(),
                json!(usage.reasoning_tokens),
            );
        }
    }
    format!("{}\n", serde_json::Value::Object(row))
}

/// The model id of a parsed request body — a read-only peek, the body
/// itself is forwarded untouched. S6: the serve request path parses the body
/// once and reads the model from that parse. A body without a parse
/// (unparseable), a non-object root or a non-string `model`: no model.
pub(super) fn model_of_value(value: Option<&serde_json::Value>) -> Option<String> {
    value?.get("model")?.as_str().map(str::to_string)
}

/// The model id of a request body, for the log only — a read-only peek, the
/// body itself is forwarded untouched. Unparseable or absent: no model key.
/// S6: the request path no longer parses here — it reads the model from its
/// one parse ([`model_of_value`]); this byte-level entry point pins the
/// detection contract for the tests.
#[cfg(test)]
pub(super) fn model_of(body: Option<&[u8]>) -> Option<String> {
    model_of_value(
        body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
            .as_ref(),
    )
}
