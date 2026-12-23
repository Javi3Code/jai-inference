//! End-to-end route test for `omlx-client serve`: the real binary behind a
//! real TCP connection, with an in-process stub upstream on loopback. No
//! external network and no sleeps: the proxy's readiness barrier is its own
//! startup line on stderr, and the streamed-flush proof is a channel barrier
//! between the stub and the test — the second SSE chunk only goes out after
//! the test signals it, so receiving the first chunk at all proves the proxy
//! flushed it mid-stream instead of buffering the answer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_omlx-client");
/// The proxy refuses bodies past this limit before reading them; the test
/// announces one byte more.
const OVERSIZED: usize = 64 * 1024 * 1024 + 1;
/// Safety net on the stub's gate wait: a correctly flushed stream never
/// reaches it. On timeout the stub injects a marker event the test asserts
/// absent, which turns a buffering proxy into a failure instead of a hang.
const GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// One request the stub upstream saw: the request line, its headers and the
/// request body (the forwarding tests assert what the proxy forwarded).
#[derive(Debug)]
struct SeenRequest {
    line: String,
    headers: Vec<(String, String)>,
    body: String,
}

/// Starts the stub upstream on an ephemeral loopback port. Every request is
/// recorded on a channel; the chat route answers with a two-chunk SSE stream
/// whose second chunk waits for the test's signal.
fn start_stub() -> (u16, Receiver<SeenRequest>, Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
    let port = listener.local_addr().expect("the stub port").port();
    let (requests_tx, requests_rx) = channel::<SeenRequest>();
    let (gate_tx, gate_rx) = channel::<()>();
    // The gate receiver is shared behind a mutex: exactly one chat request
    // ever reaches the stub, and `recv` takes `&self`.
    let gate = Arc::new(Mutex::new(gate_rx));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let requests_tx = requests_tx.clone();
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                serve_stub_connection(stream, &requests_tx, &gate);
            });
        }
    });
    (port, requests_rx, gate_tx)
}

fn serve_stub_connection(
    mut stream: TcpStream,
    requests: &Sender<SeenRequest>,
    gate: &Mutex<Receiver<()>>,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
    // The request head: one request line plus headers up to the blank line.
    let mut line = String::new();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut request_line = String::new();
    let mut first = true;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            request_line = trimmed;
            first = false;
        } else if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    // The body, by Content-Length: the proxy forwards it and the stub must
    // consume it or the write side can fail.
    let mut body = Vec::new();
    if let Some(length) = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
    {
        body = vec![0u8; length];
        let _ = reader.read_exact(&mut body);
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let body_text = String::from_utf8_lossy(&body).to_string();
    let _ = requests.send(SeenRequest {
        line: request_line,
        headers,
        body: body_text.clone(),
    });

    if path.ends_with("/chat/completions") && body_text.contains("flood-stream") {
        // S11 (F8), ODD resilience-efficiency-2 T8: the write-bound test —
        // a long body with no usage block and no gate, streamed while the
        // test client stops reading.
        serve_flood(&mut stream);
    } else if path.ends_with("/chat/completions") {
        serve_stream(&mut stream, gate);
    } else {
        // Never expected: local routes and refusals must not reach here.
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        let _ = stream.flush();
    }
}

fn serve_stream(stream: &mut TcpStream, gate: &Mutex<Receiver<()>>) {
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head);
    let _ = stream.flush();
    // Chunk 1: a content delta. It must arrive at the test BEFORE the gate
    // signal — that arrival is the flush proof. Every event carries its own
    // SSE line terminators ("\n\n"), because the chunk framing's CRLF is the
    // chunk delimiter, not part of the payload: without them the decoded
    // stream is one newline-free line and no reader can delimit events.
    let _ = write_chunk(
        stream,
        b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
    );
    // The gate: chunk 2 waits for the test. A timeout injects a marker the
    // test asserts absent, so a buffering proxy fails instead of hanging.
    let gated = gate
        .lock()
        .expect("the gate lock")
        .recv_timeout(GATE_TIMEOUT)
        .is_ok();
    if !gated {
        let _ = write_chunk(stream, b"data: {\"gate\":\"timeout\"}\n\n");
    }
    let _ = write_chunk(
        stream,
        b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
    );
    let _ = write_chunk(
        stream,
        b"data: [DONE]

",
    );
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

fn write_chunk(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    stream.write_all(format!("{:x}\r\n", payload.len()).as_bytes())?;
    stream.write_all(payload)?;
    stream.write_all(b"\r\n")
}

/// Streams a long body with no usage block and no gate: the write-bound
/// test needs the stub to keep pushing bytes while the test client stops
/// reading, so the proxy's client writes fill the socket buffers and block.
/// 32 MiB in 64 KiB chunks — far past any socket buffer pair. Once the
/// proxy's frame ends (the write bound interrupted it), these writes fail
/// and the stub thread ends; every error is ignored by design.
fn serve_flood(stream: &mut TcpStream) {
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head);
    let _ = stream.flush();
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..512 {
        if write_chunk(stream, &chunk).is_err() {
            break;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

/// The port range the proxy-port allocator hands out: 20000..=29999.
/// Below the macOS ephemeral range (49152+) so the OS never assigns one
/// of these to an outbound connection, above the well-known service
/// ports. A port already held by an external process is never probed or
/// skipped: the child binds its allocated port directly, and the startup
/// retry ([`STARTUP_ATTEMPTS`]) covers the collision.
const PROXY_PORT_BASE: u32 = 20_000;
const PROXY_PORT_RANGE: u32 = 10_000;

/// The process-global port counter. Every allocation hands out the next
/// port in the range (wrapping), so each proxy spawn within this test
/// binary gets a distinct port: parallel tests can never be handed the
/// same port. This is what closed the old probe-and-bind race structurally
/// (ODD serve-proxy-free-port-flake S4): the old `free_port` bound
/// 127.0.0.1:0, read the OS-assigned port, dropped the listener and handed
/// the number to the child — a parallel test probing inside that window
/// could be handed the same port and its child could bind first, killing
/// the loser with «cannot listen on». The proxy binary cannot take an
/// OS-assigned port (its CLI rejects `--port 0` and the config layer
/// ignores it) nor inherit a pre-bound listener, so the test-side fix is
/// to remove the probe entirely: the child binds its allocated port and
/// there is no window for a parallel test to win.
static NEXT_PROXY_PORT: AtomicU32 = AtomicU32::new(PROXY_PORT_BASE);

/// The next proxy port: unique per allocation within this process. The
/// child binds it directly — no probe-and-release window exists.
fn next_proxy_port() -> u16 {
    let index = NEXT_PROXY_PORT.fetch_add(1, Ordering::Relaxed) % PROXY_PORT_RANGE;
    (PROXY_PORT_BASE + index) as u16
}

/// Startup attempts for the proxy child. The allocator hands every spawn a
/// distinct port and the child binds it directly, so the attempts are a
/// safety net for an externally held port (the child dies with a bind
/// failure; the next attempt takes the next allocated port) — no longer
/// the primary mechanism. Any other startup failure reports on the first
/// attempt.
const STARTUP_ATTEMPTS: usize = 5;

/// The reaping guard for a proxy child (ODD test-reap-proxy-servers T1,
/// S1/S2): the harness used to hand the live `Child` to every test and rely
/// on each test's own teardown to kill + wait it — a contract honored only on
/// the happy path, so a panicking or early-returning test leaked its child
/// (42 leaked `target/debug/omlx-client serve` fixtures were observed on the
/// host). The guard owns the child and reaps it unconditionally: its `Drop`
/// kills and waits the child unless the test reaped it explicitly with
/// [`ProxyGuard::reap`], so a child is reaped even when its test never
/// reaches a teardown.
struct ProxyGuard {
    child: Child,
    port: u16,
    stderr: Arc<Mutex<Vec<String>>>,
    reaped: bool,
}

impl ProxyGuard {
    fn new(child: Child, port: u16, stderr: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            child,
            port,
            stderr,
            reaped: false,
        }
    }

    /// The port the proxy is listening on.
    fn port(&self) -> u16 {
        self.port
    }

    /// The collected stderr lines, shared with the harness's collector thread.
    fn stderr(&self) -> &Arc<Mutex<Vec<String>>> {
        &self.stderr
    }

    /// The proxy child's process id (for failure messages).
    fn child_pid(&self) -> u32 {
        self.child.id()
    }

    /// Explicitly reaps the child (kill + wait) and marks the guard reaped so
    /// the `Drop` is a no-op. Idempotent: a second call does nothing. The
    /// tests' teardowns call this in place of their own kill + wait.
    fn reap(&mut self) {
        if self.reaped {
            return;
        }
        self.reaped = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        // Unconditional reaping: kill + wait the child unless the test reaped
        // it explicitly with `reap`, so a panicking or early-returning test
        // cannot leak the proxy child.
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Starts the real `serve` binary against the stub, fully isolated: an
/// emptied environment, a temp HOME, and the stub as the configured upstream
/// with the proxy's own API key. The startup line on stderr is the readiness
/// barrier — it prints once the listener is bound, so no sleep is needed.
/// The stderr stream keeps being collected afterwards for failure messages.
fn start_proxy(stub_port: u16, home: &std::path::Path) -> ProxyGuard {
    start_proxy_with_env(stub_port, home, &[])
}

/// Like `start_proxy`, with extra environment variables layered on top (a
/// later `env` wins over the defaults): the S9/S10 tests need different
/// limits or a `serve` object. The readiness barrier and the stderr
/// collector are the same code path as `start_proxy`.
// The child is reaped unconditionally by the `ProxyGuard` this harness
// returns: its `Drop` kills + waits the child unless the test reaped it
// explicitly, so a panicking or early-returning test can no longer leak it
// (the old contract — every test reaps its own child in its teardown — was
// honored only on the happy path). The child must outlive this function, so
// waiting here instead would break the harness.
fn start_proxy_with_env(
    stub_port: u16,
    home: &std::path::Path,
    extra_env: &[(&str, String)],
) -> ProxyGuard {
    for attempt in 1..=STARTUP_ATTEMPTS {
        let proxy_port = next_proxy_port();
        let mut command = Command::new(BIN);
        command
            .env_clear()
            .env("HOME", home)
            .env("OMLX_SETTINGS_PATH", home.join("missing-settings.json"))
            .env("OMLX_BASE_URL", format!("http://127.0.0.1:{stub_port}/v1"))
            .env("OMLX_API_KEY", "proxy-key")
            .env("OMLX_LIMITS_JSON", r#"{"max_concurrent": 4}"#);
        for (name, value) in extra_env {
            command.env(name, value);
        }
        let mut child = command
            .args(["serve", "--port", &proxy_port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the proxy spawns");

        // Readiness barrier plus a permanent collector: the startup line prints
        // once the listener is bound, and later stderr lines (per-request errors)
        // ride the same pipe. The reader thread keeps the pipe open for the
        // child's lifetime, so it never sees a broken pipe.
        let stderr = child.stderr.take().expect("the proxy stderr");
        let collected = Arc::new(Mutex::new(Vec::new()));
        let collector = Arc::clone(&collected);
        let mut lines = BufReader::new(stderr).lines();
        let mut started = false;
        for line in lines.by_ref().take(10) {
            match line {
                Ok(line) => {
                    collector.lock().expect("stderr lock").push(line.clone());
                    if line.contains("proxying") {
                        started = true;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if started {
            std::thread::spawn(move || {
                for line in lines.map_while(Result::ok) {
                    collector.lock().expect("stderr lock").push(line);
                }
            });
            return ProxyGuard::new(child, proxy_port, collected);
        }
        let observed = collector.lock().expect("stderr lock").clone();
        // The bind-failure safety net: the allocator hands every spawn a
        // distinct port, so this only fires when an external process
        // already holds the allocated port. Reap the child and retry with
        // the next allocated port.
        if attempt < STARTUP_ATTEMPTS
            && observed
                .iter()
                .any(|line| line.contains("cannot listen on"))
        {
            // The child died on the bind failure: reap it before the next
            // attempt, so the retry cannot leave a zombie behind.
            let _ = child.wait();
            continue;
        }
        // The proxy never announced itself: it may be hung or dead. Reap it
        // before panicking, so the startup failure cannot leak the child.
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "the proxy never announced itself; stderr so far: {:?}",
            observed
        );
    }
    unreachable!("every attempt returns or panics")
}

/// The reaping guarantee (ODD test-reap-proxy-servers T1, S1/S2): a proxy
/// child is reaped even when its test never reaches an explicit teardown —
/// a panicking or early-returning test drops the guard, and the guard's
/// `Drop` kills and waits the child. This test pins the guarantee directly:
/// the guard is dropped WITHOUT an explicit reap, and the child must be dead
/// — its port stops answering. Before the guard, the harness returned the
/// live child and a test that never reached its teardown leaked it (the 42
/// leaked `target/debug/omlx-client serve` fixtures).
#[test]
fn serve_reaps_the_proxy_child_when_the_guard_is_dropped_without_a_reap() {
    let (stub_port, _requests, _gate_tx) = start_stub();
    let home = temp_home("reap-guard");
    let proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let pid = proxy.child_pid();

    // The proxy is alive: its port answers.
    TcpStream::connect(("127.0.0.1", proxy_port)).expect("the live proxy accepts");

    // Drop WITHOUT an explicit reap: from here the guard's `Drop` owns the
    // reaping — that is the guarantee under test.
    drop(proxy);

    // The child is dead: the port stops answering. The kill + wait is
    // synchronous inside `Drop`, so a single connect attempt decides it — a
    // child the guard failed to reap would still accept.
    assert!(
        TcpStream::connect(("127.0.0.1", proxy_port)).is_err(),
        "the guard reaped the child (pid {pid}) on drop: its port stopped answering"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// Reads a whole response (close-delimited) into status, headers and body.
fn read_response(stream: &TcpStream) -> (u16, Vec<(String, String)>, String) {
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones for reading"));
    let mut line = String::new();
    let mut status = 0u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        } else if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let mut body = String::new();
    let _ = reader.read_to_string(&mut body);
    (status, headers, body)
}

fn header_of<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// POST one chat-completions body to the proxy and read the whole response.
fn post_chat(proxy_port: u16, body: &str) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    read_response(&stream)
}

/// S2 (ODD jai-inference-audit-2026-12-20): the proxy carries NO
/// model-specific context logic. A request naming a qwen4 model — even with a
/// prompt past the old 300k cap and an explicit `max_tokens` — is forwarded
/// byte-for-byte: no 400 refusal, no `max_tokens` rewrite. OMLX enforces its
/// own context limit internally. This is the RED test for the cap removal: it
/// fails while the cap is in place (the over-cap prompt is refused 400, and
/// the large `max_tokens` is clamped) and passes once the cap is gone.
#[test]
fn serve_forwards_qwen4_requests_byte_for_byte_without_a_context_cap() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-no-cap-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let mut proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // Phase 1: a qwen4 request whose prompt is past the old 300k cap
    // (~1.3M chars ≈ 325k tokens) and carries an explicit max_tokens. The old
    // proxy refused it with 400 before the upstream; now it must be forwarded
    // unchanged — status 200 and the exact bytes the client sent.
    let filler = "x".repeat(1_300_000);
    let body = format!(
        r#"{{"model":"qwen4","messages":[{{"role":"user","content":"{filler}"}}],"max_tokens":512}}"#
    );
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, resp) = post_chat(proxy_port, &body);
    assert_eq!(
        status, 200,
        "an over-cap prompt is forwarded, not refused: {resp}"
    );
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the proxy forwarded the request");
    assert_eq!(
        seen.body, body,
        "the over-cap request is forwarded byte-for-byte, with no body edit"
    );

    // Phase 2: a qwen4 request with a small prompt but an explicit max_tokens
    // past the old remaining-context clamp. The old proxy clamped it; now
    // max_tokens must survive untouched — the body passes through byte-for-byte.
    let body =
        r#"{"model":"qwen4","messages":[{"role":"user","content":"hi"}],"max_tokens":300000}"#
            .to_string();
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, resp) = post_chat(proxy_port, &body);
    assert_eq!(status, 200, "the request is forwarded: {resp}");
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the proxy forwarded the request");
    assert_eq!(
        seen.body, body,
        "max_tokens is never rewritten: the body passes through byte-for-byte"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// The per-connection outcome of the bounded-waiter probe (S9/F3).
#[derive(Debug)]
enum WaiterProbe {
    /// The request reached the upstream and holds the only slot.
    Held,
    /// The proxy parked the request: no response within the read timeout.
    Parked,
    /// The proxy shed the request: the 503 overload shape.
    Shed(Vec<(String, String)>),
}

/// One parked-waiter probe: POST a small chat body and read the response
/// head. A timeout means the proxy parked the request (no lease, no shed);
/// 503 means the bounded queue shed it; anything else means it reached the
/// stub. Connection-level failures fold into `Parked` — loopback connects
/// to a live listener do not fail, and the strict counts validate the whole
/// shape anyway.
fn waiter_probe(port: u16) -> WaiterProbe {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return WaiterProbe::Parked;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let body = r#"{"model":"fake-small","messages":[{"role":"user","content":"hi"}]}"#;
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    if stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .is_err()
    {
        return WaiterProbe::Parked;
    }
    let mut reader = BufReader::new(stream.try_clone().expect("the probe clones"));
    let mut line = String::new();
    let mut first = true;
    let mut status = 0u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return WaiterProbe::Parked,
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        } else if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    if first {
        // Closed before the head: no answer, treat as parked.
        return WaiterProbe::Parked;
    }
    if status == 503 {
        WaiterProbe::Shed(headers)
    } else {
        WaiterProbe::Held
    }
}

/// S9 (F3), ODD resilience-efficiency-2 T7: the parked waiter queue is
/// bounded by default. `max_concurrent` 1 with the test holding the only
/// slot (a gated chat stream whose client stays connected for the whole
/// phase): every further request parks — up to the proxy's documented
/// default bound (128 parked waiters, mirroring `config::DEFAULT_MAX_WAITERS`
/// in `src/serve.rs`) — and the callers beyond it are shed with 503 +
/// `Retry-After: 1` instead of parking an unbounded number of threads.
/// The holder is a live client waiting for the upstream, so this test also
/// pins the ODD omlx-cancellation preservation (S4): the idle watch must
/// NOT interrupt a live client — a spurious interruption would release the
/// slot, admit a probe and turn it into a holder (`held == 0` fails).
/// The old holder — a probe that read its head and dropped the socket —
/// is gone on purpose: a client that leaves mid-stream now ends the
/// upstream wait eagerly (S4), so a dropped-socket holder no longer holds
/// the slot.
#[test]
fn serve_bounds_the_parked_waiter_queue_by_default() {
    let (stub_port, _requests, _gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-waiter-bound-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_LIMITS_JSON", r#"{"max_concurrent": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // The test holds the only slot: a gated stream whose client reads the
    // head and keeps the connection open for the whole probe phase (the
    // stub's gate holds chunk 2 well past it — the phase runs ~4 s, the
    // gate safety net fires at 10 s).
    let holder_body = r#"{"model":"fake-small","messages":[{"role":"user","content":"hi"}]}"#;
    let (holder_status, holder) = post_chat_keep(proxy_port, holder_body);
    assert_eq!(holder_status, 200, "the slot holder passes through");

    // The default bound parked + the callers beyond it.
    const BOUND: usize = 128;
    const TOTAL: usize = BOUND + 3;
    let (tx, rx) = channel::<WaiterProbe>();
    for _ in 0..TOTAL {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(waiter_probe(proxy_port));
        });
    }
    drop(tx);

    let mut held = 0;
    let mut parked = 0;
    let mut shed = 0;
    for _ in 0..TOTAL {
        match rx
            .recv_timeout(Duration::from_secs(30))
            .expect("every probe reports")
        {
            WaiterProbe::Held => held += 1,
            WaiterProbe::Parked => parked += 1,
            WaiterProbe::Shed(headers) => {
                shed += 1;
                assert_eq!(
                    header_of(&headers, "retry-after"),
                    Some("1"),
                    "the shed carries the retry hint"
                );
            }
        }
    }
    assert_eq!(
        held, 0,
        "no probe is admitted: the live holder keeps the only slot — a spurious interruption of the live client would release it and admit a probe here"
    );
    assert_eq!(parked, BOUND, "the queue parks exactly the default bound");
    assert_eq!(
        shed,
        TOTAL - BOUND,
        "the callers beyond the bound are shed, not parked"
    );
    drop(holder);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// A chat body padded to exactly `total` bytes: the budget arithmetic is
/// byte-exact, so the test pins the sizes instead of eyeballing them.
fn padded_chat_body(total: usize) -> String {
    let shell = r#"{"model":"fake-small","messages":[{"role":"user","content":""}]}"#;
    let body = format!(
        r#"{{"model":"fake-small","messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(total - shell.len())
    );
    assert_eq!(body.len(), total, "the padding arithmetic is exact");
    body
}

/// POST a chat body and read the response head, keeping the connection
/// open: the gated-stream phases need the frame (and its budget hold) alive
/// while a later request probes the bound.
fn post_chat_keep(port: u16, body: &str) -> (u16, TcpStream) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the read timeout applies");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones"));
    let mut line = String::new();
    let mut status = 0u16;
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the response head"),
            Ok(_) => {}
            Err(err) => panic!("reading the response head: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        }
    }
    (status, stream)
}

/// S10 (F10), ODD resilience-efficiency-2 T7: the aggregate in-flight
/// request-body budget, shrunk to 300 bytes. A body beyond the whole budget
/// is refused 503 before it is read (a single small request still passes —
/// one request within the caps is unchanged); two concurrent bodies that
/// each fit the whole budget but not the aggregate are refused while the
/// first holds its bytes. The default (256 MiB — four concurrent bodies at
/// the 64 MiB cap) keeps today's single-large-request behaviour.
#[test]
fn serve_refuses_bodies_beyond_the_inflight_budget() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-body-budget-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"max_inflight_body_bytes": 300}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // Phase 1: a 400-byte body — beyond the whole 300-byte budget — is
    // refused 503 before it is read, and never reaches the upstream.
    let (status, _headers, resp) = post_chat(proxy_port, &padded_chat_body(400));
    assert_eq!(status, 503, "the over-budget body is refused: {resp}");
    assert!(
        resp.contains("in-flight body budget"),
        "the refusal names the budget: {resp}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused body never reaches the upstream"
    );

    // Phase 2: a 100-byte body fits the budget — a single request within
    // the caps is unchanged: the answer head is 200.
    let (status, stream) = post_chat_keep(proxy_port, &padded_chat_body(100));
    assert_eq!(status, 200, "a body within the budget passes");
    drop(stream);
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the phase-2 request was forwarded");
    assert!(
        seen.line.starts_with("POST /v1/chat/completions"),
        "{}",
        seen.line
    );

    // Phase 3: the aggregate. A 200-byte body fits the whole budget but
    // holds 200 bytes for its whole frame (its stub stream is gated); a
    // second 200-byte body — it would fit an empty budget — is refused 503
    // while the first holds the aggregate.
    let (status_a, stream_a) = post_chat_keep(proxy_port, &padded_chat_body(200));
    assert_eq!(status_a, 200, "the first body takes the budget and passes");
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the first body was forwarded");
    assert!(
        seen.body.contains("fake-small"),
        "the first body passes through unchanged"
    );
    let (status_b, _headers, resp_b) = post_chat(proxy_port, &padded_chat_body(200));
    assert_eq!(
        status_b, 503,
        "the aggregate refuses the second body: {resp_b}"
    );
    assert!(
        resp_b.contains("in-flight body budget"),
        "the refusal names the budget: {resp_b}"
    );
    assert!(
        requests.try_recv().is_err(),
        "the refused second body never reaches the upstream"
    );
    drop(stream_a);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// The generous deadline for the interrupted stream's row: the write bound is
/// 30 s (`CLIENT_WRITE_TIMEOUT` in `src/serve.rs`) and the row lands right
/// after the bound fires, but under load scheduling can push the firing past
/// it — the wait carries 3× headroom and fails only after the deadline.
const INTERRUPTED_ROW_DEADLINE: Duration = Duration::from_secs(90);

/// Polls the request log until it carries at least one row, returning the
/// parsed rows. The proxy appends the row before it closes the interrupted
/// connection, so the row is the completion signal; the bounded poll turns
/// a never-interrupting proxy into a failure instead of a hang. A line that
/// cannot parse yet (mid-append) is picked up by the next poll. Failure
/// happens only after the deadline, and reports what was observed: the log
/// file's state and content, the elapsed wait, and the proxy's stderr.
fn wait_for_log_rows(
    path: &std::path::Path,
    timeout: Duration,
    stderr: &Mutex<Vec<String>>,
) -> Vec<serde_json::Value> {
    let start = std::time::Instant::now();
    let deadline = start + timeout;
    loop {
        let raw = std::fs::read_to_string(path).ok();
        let rows: Vec<serde_json::Value> = raw
            .as_deref()
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect()
            })
            .unwrap_or_default();
        if !rows.is_empty() {
            return rows;
        }
        if std::time::Instant::now() >= deadline {
            let observed = match raw {
                None => "<the log file does not exist>".to_string(),
                Some(ref text) if text.is_empty() => "<the log file is empty>".to_string(),
                Some(ref text) => {
                    let truncated: String = text.chars().take(2000).collect();
                    format!("{:?} ({} bytes)", truncated, text.len())
                }
            };
            panic!(
                "the request log never carried the interrupted stream's row after \n\
                 {:?} of {:?} wait;\n\
                 observed: {observed};\n\
                 proxy stderr: {:?}",
                start.elapsed(),
                timeout,
                stderr.lock().expect("stderr lock")
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// S11 (F8), ODD resilience-efficiency-2 T8: the client write is bounded
/// and the interrupted stream reaches the usage/v1 log. Phase 1: the stub
/// streams 32 MiB with no usage block while the client reads the response
/// head and then stops reading — its socket buffers fill, the proxy's next
/// client write blocks, and the finite client-write bound (30 s,
/// `CLIENT_WRITE_TIMEOUT` in `src/serve.rs`) interrupts it: the proxy
/// finishes the request — releasing the only lease, `max_concurrent` 1 —
/// and logs one row with the status the wire already carried and
/// `usage_seen` false with the token keys absent, never zero-invented.
/// Phase 2: a healthy request passes right after it, unchanged.
#[test]
fn serve_bounds_client_writes_and_logs_interrupted_streams() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-write-bound-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    // One slot: a lease leaked by the interrupted request would park the
    // healthy phase-2 request instead of answering it.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_LIMITS_JSON", r#"{"max_concurrent": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();
    // The durable default request log (S2b): HOME is the temp home.
    let log_path = home.join(".omlx").join("omlx-requests.jsonl");

    // Phase 1: the flood. The client reads the response head — 200, the
    // status the wire carries — and then stops reading, keeping the
    // connection open so the write bound (not a disconnect) is what
    // interrupts the request.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the head read is bounded");
    let body = r#"{"model":"flood-stream","messages":[{"role":"user","content":"hi"}]}"#;
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the flood request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the flood request body is sent");
    // Read the head, then stop: the proxy's writes fill the socket buffers
    // and block. Nothing reads the socket again — a read would consume and
    // unblock the very write under test.
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones for the head"));
    let mut line = String::new();
    let mut head_status = 0u16;
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the response head"),
            Ok(_) => {}
            Err(err) => panic!("reading the flood response head: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            head_status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        }
    }
    assert_eq!(head_status, 200, "the flood head passes through");
    drop(reader);

    // The row is the completion signal: the proxy logs before it closes the
    // interrupted connection. The bounded poll turns a never-interrupting
    // proxy into a failure instead of a hang, with a generous deadline so a
    // loaded machine cannot eat the margin over the 30 s write bound.
    let rows = wait_for_log_rows(&log_path, INTERRUPTED_ROW_DEADLINE, &proxy_stderr);
    assert_eq!(rows.len(), 1, "exactly one row: the interrupted request");
    let row = &rows[0];
    assert_eq!(
        row["status"], 200,
        "the row carries the status the wire already carried"
    );
    assert_eq!(
        row["usage_seen"], false,
        "no usage block ever rode the flood"
    );
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert_eq!(row["model"], "flood-stream");
    assert!(
        row["wait_time_ms"].as_u64().is_some(),
        "the row carries the admission wait"
    );
    assert!(
        matches!(row["ts"].as_str(), Some(ts) if ts.ends_with('Z')),
        "the row carries a UTC timestamp"
    );
    drop(stream);

    // Phase 2: the interrupted request released the only lease — a healthy
    // request passes right after it, unchanged (a leaked lease would park
    // this request: the bounded head read fails instead of answering 200).
    gate_tx.send(()).expect("the gate is signalled");
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    let body = padded_chat_body(100);
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the healthy request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the healthy request body is sent");
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 200,
        "a healthy request passes right after the interruption"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the healthy answer carries its usage"
    );
    drop(stream);

    // The upstream saw the flood and the healthy request, in order, and
    // nothing else.
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the flood reached the upstream");
    assert!(seen.body.contains("flood-stream"), "{}", seen.body);
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the healthy request was forwarded");
    assert!(seen.body.contains("fake-small"), "{}", seen.body);
    assert!(requests.try_recv().is_err(), "no further upstream request");

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// What the disconnect stub saw on its own connection after streaming the
/// first chunk (ODD omlx-cancellation T1, S5).
#[derive(Debug)]
enum DisconnectObservation {
    /// The proxy closed the upstream connection — the stub's read hit EOF
    /// or a socket error: the client disconnect was noticed while the proxy
    /// waited for the upstream.
    UpstreamClosed,
    /// The bounded read timed out: the proxy never closed its end — the
    /// disconnect was not noticed (the lazy behaviour this test removes).
    StillOpen,
    /// Data appeared where none can come from: a framing fault.
    UnexpectedData,
}

/// Starts the disconnect stub (ODD omlx-cancellation T1, S5): a
/// "disconnect-stream" body gets a two-chunk SSE answer whose second chunk
/// never goes out — the proxy's forwarding thread waits for it — and the
/// stub then observes its own connection: when the proxy notices the test
/// client's disconnect it closes the upstream, and the read returns EOF (or
/// an error). A bounded read timeout turns a proxy that never closes into a
/// failure instead of a hang. Any other body gets a complete stream with a
/// usage block — the same shape the gated stub streams, minus the gate — so
/// the healthy follow-up request rides the same stub.
fn start_disconnect_stub() -> (u16, Receiver<DisconnectObservation>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
    let port = listener.local_addr().expect("the stub port").port();
    let (events_tx, events_rx) = channel::<DisconnectObservation>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let events_tx = events_tx.clone();
            std::thread::spawn(move || {
                serve_disconnect_connection(stream, &events_tx);
            });
        }
    });
    (port, events_rx)
}

fn serve_disconnect_connection(mut stream: TcpStream, events: &Sender<DisconnectObservation>) {
    // Consume the request (head lines + the body by Content-Length) so the
    // write side stays healthy, exactly like the main stub does.
    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
    let mut line = String::new();
    let mut content_length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);
    let body_text = String::from_utf8_lossy(&body).to_string();

    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    if body_text.contains("disconnect-stream") {
        // The head + the first chunk: the proxy forwards them and then waits
        // for the second — the wait the client disconnect must end eagerly.
        let _ = stream.write_all(head);
        let _ = write_chunk(
            &mut stream,
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
        );
        let _ = stream.flush();
        // Observe the connection: EOF or an error means the proxy closed it
        // (the disconnect was noticed); the bounded timeout turns a proxy
        // that never closes into a failure instead of a hang.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let mut byte = [0u8; 1];
        let observation = match stream.read(&mut byte) {
            Ok(0) => DisconnectObservation::UpstreamClosed,
            Ok(_) => DisconnectObservation::UnexpectedData,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                DisconnectObservation::StillOpen
            }
            Err(_) => DisconnectObservation::UpstreamClosed,
        };
        let _ = events.send(observation);
    } else {
        // The healthy mode: a complete stream with the usage block, so the
        // follow-up request only has to prove the lease was released.
        let _ = stream.write_all(head);
        let _ = write_chunk(
            &mut stream,
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
        );
        let _ = write_chunk(
            &mut stream,
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
        );
        let _ = write_chunk(&mut stream, b"data: [DONE]\n\n");
        let _ = stream.write_all(b"0\r\n\r\n");
        let _ = stream.flush();
    }
}

/// Reads `limiter.in_use` from `/stats` once; `None` when the surface does
/// not answer (the poll keeps going until the deadline).
fn get_in_use(port: u16) -> Option<u64> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream
        .write_all(b"GET /stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .ok()?;
    let (status, _headers, body) = read_response(&stream);
    if status != 200 {
        return None;
    }
    let stats: serde_json::Value = serde_json::from_str(&body).ok()?;
    stats["limiter"]["in_use"].as_u64()
}

/// Polls `/stats` until `limiter.in_use` reads 0. The disconnected frame's
/// teardown (the lease release, the in_use decrement) races the upstream
/// close by instructions; the bounded poll turns that race into a
/// deterministic observation instead of a flaky read — failure happens only
/// after the deadline, reporting the last value seen and the proxy stderr.
fn wait_for_in_use_zero(port: u16, timeout: Duration, stderr: &Mutex<Vec<String>>) {
    let start = std::time::Instant::now();
    let deadline = start + timeout;
    let mut last = "<no answer>".to_string();
    while std::time::Instant::now() < deadline {
        match get_in_use(port) {
            Some(0) => return,
            Some(value) => last = value.to_string(),
            // No answer yet: the sentinel stays, and the loop keeps polling.
            None => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "limiter.in_use never returned to 0 after {:?} (last: {last}); \
         proxy stderr: {:?}",
        start.elapsed(),
        stderr.lock().expect("stderr lock")
    );
}

/// ODD omlx-cancellation T1 (S4/S5): a real client disconnect mid-stream —
/// the client closes its socket while the stub holds the second chunk and
/// the proxy's forwarding thread waits for the upstream. The proxy must
/// notice the FIN while waiting — bounded by the poll interval, orders of
/// magnitude below the 600 s read timeout, and never dependent on the
/// upstream producing another byte: the stub observes its connection closed,
/// the interrupted stream lands in the usage/v1 log (the status the wire
/// carried, `usage_seen` honest), and the lease and the reservation are
/// released — `/stats` `in_use` back to 0, and a healthy request passes right
/// after it under `max_concurrent` 1, where a leaked lease would park it.
/// No sleeps: every wait is a channel barrier or a bounded poll with a
/// deadline.
#[test]
fn serve_notices_a_client_disconnect_while_waiting_for_the_upstream() {
    let (stub_port, events) = start_disconnect_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-disconnect-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    // One slot: the disconnected request must release it — a leaked lease
    // would park the healthy follow-up instead of answering it.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_LIMITS_JSON", r#"{"max_concurrent": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();
    // The durable default request log (S2b): HOME is the temp home.
    let log_path = home.join(".omlx").join("omlx-requests.jsonl");

    // Phase 1: the client sends a chat request, reads the response head and
    // the first SSE event — proof the stream is flowing — and then closes its
    // socket mid-stream. The stub holds its second chunk, so the proxy's
    // forwarding thread waits for the upstream: this is the wait the
    // disconnect must end eagerly.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the head read is bounded");
    let body = r#"{"model":"disconnect-stream","messages":[{"role":"user","content":"hi"}]}"#;
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    // Read the response head and the first event: both arrive while the stub
    // still holds chunk 2 (this stub has no gate).
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones"));
    let mut line = String::new();
    let mut head_status = 0u16;
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the response head"),
            Ok(_) => {}
            Err(err) => panic!("reading the response head: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            head_status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        }
    }
    assert_eq!(head_status, 200, "the stream head passes through");
    let mut saw_event = false;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the first event"),
            Ok(_) => {}
            Err(err) => panic!("reading the first event: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.starts_with("data:") {
            assert!(
                trimmed.contains("Hola"),
                "the first delta arrived: {trimmed}"
            );
            saw_event = true;
        } else if trimmed.is_empty() && saw_event {
            break;
        }
    }
    // The client is gone mid-stream: FIN. The proxy's forwarding thread is
    // now blocked waiting for the stub's second chunk.
    drop(reader);
    drop(stream);

    // The stub observed its connection closed: the proxy noticed the
    // disconnect while waiting — the latency is bounded by the poll
    // interval, orders of magnitude below the 600 s read timeout. A lazy
    // proxy never closes: the stub's bounded read times out and the
    // observation fails the test instead of hanging it.
    match events
        .recv_timeout(Duration::from_secs(30))
        .expect("the stub reports its observation")
    {
        DisconnectObservation::UpstreamClosed => {}
        other => panic!(
            "the proxy did not close the upstream connection eagerly: {other:?}; \
             proxy stderr: {:?}",
            *proxy_stderr.lock().expect("stderr lock")
        ),
    }

    // The interrupted stream reached the usage/v1 log — the same row shape
    // the write-bound interruption lands: the status the wire carried, an
    // honest `usage_seen` false with the token keys absent, never
    // zero-invented.
    let rows = wait_for_log_rows(&log_path, Duration::from_secs(10), &proxy_stderr);
    assert_eq!(rows.len(), 1, "exactly one row: the interrupted request");
    let row = &rows[0];
    assert_eq!(
        row["status"], 200,
        "the row carries the status the wire already carried"
    );
    assert_eq!(
        row["usage_seen"], false,
        "no usage block rode the interrupted stream"
    );
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert_eq!(row["model"], "disconnect-stream");

    // The lease and the reservation are released: /stats reports in_use 0,
    // and the healthy follow-up passes right after it — under
    // `max_concurrent` 1 a leaked lease would park it (the bounded head read
    // fails instead of answering 200).
    wait_for_in_use_zero(proxy_port, Duration::from_secs(10), &proxy_stderr);
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    let body = padded_chat_body(100);
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the healthy request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the healthy request body is sent");
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 200,
        "a healthy request passes right after the disconnect"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the healthy answer carries its usage"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S2 (B2), ODD audit-backlog-impl T2: the dedicated inbound header
/// deadline. The client trickles an INCOMPLETE request head — headers with
/// no blank line yet — and then waits for the proxy's answer. Without a
/// header deadline the proxy waits for the rest of the head forever (the
/// historical `read_timeout` default is `None`); the proxy must answer 408
/// within the configured deadline instead. The bounded read below turns a
/// hanging proxy into a failure instead of a hang, and the client never
/// completes its head before reading — any answer at all proves the proxy
/// did not wait for the head.
#[test]
fn serve_bounds_the_inbound_header_wait() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-header-deadline-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    // The deadline under test: 2 s. The client's read timeout is the safety
    // net — a proxy without the deadline hangs past it and the read fails.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"header_timeout_secs": 2}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .expect("the read timeout applies");
    // The incomplete head: no blank line, so `read_request_head` keeps
    // waiting for the rest of it. The client sends nothing more before
    // reading the answer.
    stream
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
              Content-Type: application/json\r\nContent-Length: 2\r\n",
        )
        .expect("the partial head is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(
        status,
        408,
        "the header deadline answers 408 instead of hanging: {body}; \
         proxy stderr: {:?}",
        *proxy_stderr.lock().expect("stderr lock")
    );
    assert!(
        body.contains("request head"),
        "the refusal names the head wait: {body}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a timed-out head never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S2 (B2) scope pin: the header deadline bounds the head wait only — the
/// body keeps the historical `read_timeout` bound (unset = unbounded). A
/// client that sends a complete head and then takes longer than the header
/// deadline to send its body is served, not interrupted.
#[test]
fn serve_does_not_bound_the_body_with_the_header_deadline() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-header-body-scope-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    // The deadline under test: 2 s — the slow body below takes 3 s.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"header_timeout_secs": 2}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("the read timeout applies");
    let body = r#"{"model":"fake-small","messages":[{"role":"user","content":"hi"}]}"#;
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    // The body waits past the header deadline: the head is complete, so the
    // deadline has fired its course and the body read is unbounded again.
    std::thread::sleep(Duration::from_secs(3));
    stream
        .write_all(body.as_bytes())
        .expect("the slow body is sent");
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status,
        200,
        "the slow body is served, not interrupted: {resp}; \
         proxy stderr: {:?}",
        *proxy_stderr.lock().expect("stderr lock")
    );
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the request reached the upstream");
    assert!(seen.body.contains("fake-small"), "{}", seen.body);
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S7 (ODD jai-inference-audit-2026-12-20 T6): the finite body-read
/// deadline leaves a prompt client untouched. Under the DEFAULT config (no
/// `read_timeout_secs` override) a small body that arrives in one write is
/// served exactly as before — the bound only bites a client that stalls.
#[test]
fn serve_serves_a_prompt_body_under_the_default_body_deadline() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = temp_home("body-deadline-prompt");
    let mut proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, resp) = post_chat(proxy_port, &chat_body("fake-small"));
    assert_eq!(
        status,
        200,
        "the prompt body is served under the default bound: {resp}; \
         proxy stderr: {:?}",
        *proxy_stderr.lock().expect("stderr lock")
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the healthy answer carries its usage: {resp}"
    );
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the request reached the upstream");
    assert!(seen.body.contains("fake-small"), "{}", seen.body);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S7 (ODD jai-inference-audit-2026-12-20 T6): a client that sends an
/// incomplete body and then stalls is shed with the proxy's own classified
/// refusal within the configured body-read bound — not held on a serving
/// thread until the header deadline (which no longer applies once the head
/// is complete) or forever (the historical unbounded default). The bound
/// under test is 1 s; the refusal must name the body wait and the bound,
/// arrive well inside the safety net, and never reach the upstream.
#[test]
fn serve_sheds_a_client_that_stalls_mid_body() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = temp_home("body-deadline-stall");
    // The bound under test: 1 s. The header deadline stays at its 60 s
    // default — the head below is complete, so only the body bound bites.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", r#"{"read_timeout_secs": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    // The safety net: a proxy that never sheds hangs past it and the read
    // fails instead of hanging the suite.
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    // A complete head announcing 64 body bytes, then 8 of them — the rest
    // never arrives.
    stream
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
              Content-Type: application/json\r\nContent-Length: 64\r\n\r\n",
        )
        .expect("the request head is sent");
    stream
        .write_all(b"partial-")
        .expect("the partial body is sent");
    let start = Instant::now();
    let (status, _headers, body) = read_response(&stream);
    let elapsed = start.elapsed();
    assert_eq!(
        status,
        408,
        "the stalled body is shed with the proxy's own 408, not a raw \
         read error or a hang: {body}; proxy stderr: {:?}",
        *proxy_stderr.lock().expect("stderr lock")
    );
    assert!(
        body.contains("request body"),
        "the refusal names the body wait: {body}"
    );
    assert!(
        body.contains("within 1 seconds"),
        "the refusal names the configured bound: {body}"
    );
    assert!(
        body.contains("\"error\""),
        "the refusal is the proxy's classified error shape: {body}"
    );
    assert!(
        elapsed >= Duration::from_millis(500),
        "the bound fired, it was not an instant refusal: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "the shed lands within the bound plus margin: {elapsed:?}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a stalled body never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S7 scope pin: the body-read bound never preempts the header deadline.
/// With both configured, an incomplete head is still classified by the
/// header deadline — 408 naming the head wait — because the body bound is
/// only restored after the head is complete.
#[test]
fn serve_header_deadline_still_answers_408_with_a_body_bound_set() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = temp_home("body-deadline-header-scope");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"header_timeout_secs": 2, "read_timeout_secs": 1}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .expect("the read timeout applies");
    // The incomplete head: no blank line, so the head wait is still open
    // when the header deadline fires.
    stream
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
              Content-Type: application/json\r\nContent-Length: 2\r\n",
        )
        .expect("the partial head is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(
        status,
        408,
        "the header deadline still answers 408: {body}; \
         proxy stderr: {:?}",
        *proxy_stderr.lock().expect("stderr lock")
    );
    assert!(
        body.contains("request head"),
        "the refusal is classified by the header deadline, not the body \
         bound: {body}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a timed-out head never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// What the header-wait stub observed on its own connection after receiving
/// the request and holding the response head (S4, ODD audit-backlog-impl
/// T3).
#[derive(Debug)]
enum HeaderWaitObservation {
    /// The proxy closed the upstream connection — the stub's read hit EOF
    /// or a socket error: the client disconnect was noticed while the proxy
    /// waited for the upstream's response head.
    UpstreamClosed,
    /// The bounded read timed out: the proxy never closed its end — the
    /// disconnect was not noticed.
    StillOpen,
    /// Data appeared where none can come from: a framing fault.
    UnexpectedData,
}

/// What the header-wait stub sent the test: the request arrival (the proxy
/// forwarded it and is now waiting for the response head) and the stub's
/// own connection observation.
#[derive(Debug)]
enum HeaderWaitEvent {
    RequestSeen,
    Observation(HeaderWaitObservation),
}

/// Starts the header-wait stub (S4, ODD audit-backlog-impl T3): a
/// "header-wait-stream" body gets NO response head — the stub receives the
/// request, announces it, holds, and then observes its own connection: when
/// the proxy notices the client's disconnect it closes the upstream, and
/// the read returns EOF (or an error). A bounded read timeout turns a proxy
/// that never closes into a failure instead of a hang. Any other body gets
/// a complete stream with a usage block — the same shape the disconnect
/// stub streams — so the healthy follow-up request rides the same stub.
fn start_header_wait_stub() -> (u16, Receiver<HeaderWaitEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
    let port = listener.local_addr().expect("the stub port").port();
    let (events_tx, events_rx) = channel::<HeaderWaitEvent>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let events_tx = events_tx.clone();
            std::thread::spawn(move || {
                serve_header_wait_connection(stream, &events_tx);
            });
        }
    });
    (port, events_rx)
}

fn serve_header_wait_connection(mut stream: TcpStream, events: &Sender<HeaderWaitEvent>) {
    // Consume the request (head lines + the body by Content-Length) so the
    // write side stays healthy, exactly like the disconnect stub does.
    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
    let mut line = String::new();
    let mut content_length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);
    let body_text = String::from_utf8_lossy(&body).to_string();

    if body_text.contains("header-wait-stream") {
        // The request arrived: the proxy is now waiting for the response
        // head. Announce it, then hold — send nothing — and observe the
        // connection: EOF or an error means the proxy closed it (the client
        // disconnect was noticed while waiting for the head); the bounded
        // timeout turns a proxy that never closes into a failure instead of
        // a hang.
        let _ = events.send(HeaderWaitEvent::RequestSeen);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let mut byte = [0u8; 1];
        let observation = match stream.read(&mut byte) {
            Ok(0) => HeaderWaitObservation::UpstreamClosed,
            Ok(_) => HeaderWaitObservation::UnexpectedData,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                HeaderWaitObservation::StillOpen
            }
            Err(_) => HeaderWaitObservation::UpstreamClosed,
        };
        let _ = events.send(HeaderWaitEvent::Observation(observation));
    } else {
        // The healthy mode: a complete stream with the usage block, so the
        // follow-up request only has to prove the lease was released.
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head);
        let _ = write_chunk(
            &mut stream,
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
        );
        let _ = write_chunk(
            &mut stream,
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
        );
        let _ = write_chunk(&mut stream, b"data: [DONE]\n\n");
        let _ = stream.write_all(b"0\r\n\r\n");
        let _ = stream.flush();
    }
}

/// Polls the proxy stderr until it carries a line containing `needle`. The
/// disconnect error prints right after the proxy closes the upstream
/// connection, so it can lag the stub's observation by instructions; the
/// bounded poll turns that race into a deterministic observation. Failure
/// happens only after the deadline, and reports what was observed.
fn wait_for_stderr(stderr: &Mutex<Vec<String>>, needle: &str, timeout: Duration) {
    let start = std::time::Instant::now();
    let deadline = start + timeout;
    while std::time::Instant::now() < deadline {
        if stderr
            .lock()
            .expect("stderr lock")
            .iter()
            .any(|line| line.contains(needle))
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "the proxy stderr never carried {needle:?} within {timeout:?} after {:?}; \
         observed: {:?}",
        start.elapsed(),
        stderr.lock().expect("stderr lock")
    );
}

/// Sends a complete chat request to the proxy and waits for the stub to
/// announce it — the proxy has forwarded it and is now waiting for the
/// upstream's response head. Returns the client stream, still open.
fn send_request_and_wait_for_upstream_arrival(
    proxy_port: u16,
    events: &Receiver<HeaderWaitEvent>,
    model: &str,
) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    let body = format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#);
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    // The stub received the request: the disconnect must land inside the
    // head wait, not before the request went upstream.
    match events
        .recv_timeout(Duration::from_secs(10))
        .expect("the stub reports the request arrival")
    {
        HeaderWaitEvent::RequestSeen => {}
        other => panic!("expected the request arrival, got {other:?}"),
    }
    stream
}

/// S4 (B4), ODD audit-backlog-impl T3: a client disconnect while the proxy
/// waits for the UPSTREAM's response head. The client sends a complete
/// request; the stub receives it and holds the head; the client then closes
/// its socket. The proxy must cancel the upstream request — the stub
/// observes its connection closed — and record the disconnect the way the
/// existing IdleWatch path does: the named client-disconnect error on the
/// proxy's stderr. The lease and the reservation are released: `/stats`
/// `in_use` back to 0 and a healthy request passes right after it under
/// `max_concurrent` 1, where a leaked lease would park it.
#[test]
fn serve_cancels_the_upstream_when_the_client_disconnects_while_waiting_for_response_headers() {
    let (stub_port, events) = start_header_wait_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-head-disconnect-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    // One slot: the disconnected request must release it — a leaked lease
    // would park the healthy follow-up instead of answering it.
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_LIMITS_JSON", r#"{"max_concurrent": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    // Phase 1: the client sends a complete request, then disconnects while
    // the stub holds the response head.
    let stream =
        send_request_and_wait_for_upstream_arrival(proxy_port, &events, "header-wait-stream");
    drop(stream);

    // The proxy cancelled the upstream request: the stub observed its
    // connection closed. A proxy that never notices the disconnect keeps the
    // upstream open: the stub's bounded read times out and the observation
    // fails the test instead of hanging it.
    match events
        .recv_timeout(Duration::from_secs(30))
        .expect("the stub reports its observation")
    {
        HeaderWaitEvent::Observation(HeaderWaitObservation::UpstreamClosed) => {}
        other => panic!(
            "the proxy did not cancel the upstream request eagerly: {other:?}; \
             proxy stderr: {:?}",
            *proxy_stderr.lock().expect("stderr lock")
        ),
    }

    // The disconnect is recorded the way the existing IdleWatch path does:
    // the named client-disconnect error on the proxy's stderr.
    wait_for_stderr(
        &proxy_stderr,
        "client disconnected while waiting for the upstream",
        Duration::from_secs(10),
    );

    // Phase 2: the lease and the reservation are released — /stats reports
    // in_use 0, and the healthy follow-up passes right after it.
    wait_for_in_use_zero(proxy_port, Duration::from_secs(10), &proxy_stderr);
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    let body = padded_chat_body(100);
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the healthy request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the healthy request body is sent");
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 200,
        "a healthy request passes right after the disconnect"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the healthy answer carries its usage"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S4 (B4) half-close pin: a client that half-closes its socket (FIN on the
/// write side, read side kept open) after sending a complete request is
/// treated as a disconnect while the proxy waits for the upstream's response
/// head — the current, pinned behaviour. The proxy cancels the upstream
/// request and records the disconnect exactly like the full-disconnect case.
/// Only change this if the behaviour is shown clearly wrong.
#[test]
fn serve_treats_a_half_close_as_a_disconnect_while_waiting_for_response_headers() {
    let (stub_port, events) = start_header_wait_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-head-half-close-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_LIMITS_JSON", r#"{"max_concurrent": 1}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    // The client sends a complete request, then half-closes: FIN on the
    // write side, the read side stays open. The current behaviour treats it
    // as a disconnect — the probe's `peek` sees the FIN with nothing
    // buffered.
    let stream =
        send_request_and_wait_for_upstream_arrival(proxy_port, &events, "header-wait-stream");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("the half-close applies");

    // The proxy cancelled the upstream request: the stub observed its
    // connection closed, exactly like the full-disconnect case.
    match events
        .recv_timeout(Duration::from_secs(30))
        .expect("the stub reports its observation")
    {
        HeaderWaitEvent::Observation(HeaderWaitObservation::UpstreamClosed) => {}
        other => panic!(
            "the half-close was not treated as a disconnect: {other:?}; \
             proxy stderr: {:?}",
            *proxy_stderr.lock().expect("stderr lock")
        ),
    }
    wait_for_stderr(
        &proxy_stderr,
        "client disconnected while waiting for the upstream",
        Duration::from_secs(10),
    );

    // The lease is released: the healthy follow-up passes right after it.
    wait_for_in_use_zero(proxy_port, Duration::from_secs(10), &proxy_stderr);
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    let body = padded_chat_body(100);
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the healthy request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the healthy request body is sent");
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 200,
        "a healthy request passes right after the half-close"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the healthy answer carries its usage"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn serve_routes_end_to_end() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-proxy-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let mut proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    // Phase 1: the local routes answer without ever reaching the upstream.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(
            b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer client-key\r\n\r\n",
        )
        .expect("the healthz request is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(status, 200, "healthz answers locally: {body}");
    let health: serde_json::Value = serde_json::from_str(&body).expect("healthz JSON");
    assert_eq!(health["ok"], true);
    drop(stream);

    // One request per connection: the proxy closes each one after answering.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(b"GET /stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .expect("the stats request is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(status, 200, "stats answers locally: {body}");
    let stats: serde_json::Value = serde_json::from_str(&body).expect("stats JSON");
    assert_eq!(stats["requests_served"], 0, "nothing forwarded yet");
    drop(stream);

    assert!(
        requests.try_recv().is_err(),
        "healthz and stats must never reach the upstream"
    );

    // Phase 2: an oversized request is refused with 413, body unread. The
    // client announces the size and sends nothing else; the proxy must answer
    // before touching the body, the lease or the upstream.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {OVERSIZED}\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("the oversized head is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(status, 413, "oversized bodies are refused: {body}");
    assert!(
        body.contains("exceeds"),
        "the refusal names the limit: {body}"
    );
    drop(stream);
    assert!(
        requests.try_recv().is_err(),
        "a refused request must never reach the upstream"
    );

    // Phase 3: a streamed answer passes through, flushed per chunk, and the
    // client's own key never reaches the upstream.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    let body =
        br#"{"model":"fake-small","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Authorization: Bearer client-key\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the stream request head is sent");
    stream
        .write_all(body)
        .expect("the stream request body is sent");

    // Read the response head, then wait for the FIRST SSE event. Arriving
    // here before the gate signal is the flush proof: the stub has not sent
    // chunk 2 yet (it is blocked on the gate).
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones"));
    let mut head_status = 0u16;
    let mut response_headers: Vec<(String, String)> = Vec::new();
    let mut line = String::new();
    let mut first = true;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            panic!("the proxy closed before the response head");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            head_status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        } else if let Some((name, value)) = trimmed.split_once(':') {
            response_headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    assert_eq!(head_status, 200, "the streamed answer passes through");
    assert_eq!(
        header_of(&response_headers, "content-type"),
        Some("text/event-stream"),
        "the upstream content type passes through"
    );
    assert!(
        header_of(&response_headers, "x-omlx-queue-wait-ms").is_some(),
        "limiter responses carry the backpressure headers"
    );

    // First SSE event, read line by line until its terminating blank line.
    let mut first_event = String::new();
    let mut saw_data = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            panic!(
                "the proxy closed before the first event; proxy stderr: {:?}",
                *proxy_stderr.lock().expect("stderr lock")
            );
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            if saw_data {
                break;
            }
            continue;
        }
        if trimmed.starts_with("data:") {
            saw_data = true;
            first_event = trimmed.to_string();
        }
    }
    assert!(
        first_event.contains("Hola"),
        "the first delta arrived: {first_event}"
    );

    // Only now may chunk 2 go out: the first chunk was flushed mid-stream.
    gate_tx.send(()).expect("the gate is signalled");

    // The rest of the stream, to the close.
    let mut rest = String::new();
    let _ = reader.read_to_string(&mut rest);
    let full = format!("{first_event}\n{rest}");
    assert!(
        full.contains("prompt_tokens"),
        "the usage event rides the stream"
    );
    assert!(
        full.contains("[DONE]"),
        "the terminal sentinel passes through"
    );
    assert!(
        !full.contains("\"gate\":\"timeout\""),
        "the stream must never hit the gate safety net: {full}"
    );
    drop(stream);

    // The upstream saw exactly one request, with the proxy's own key only.
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the proxy forwarded exactly one request");
    assert!(
        seen.line.starts_with("POST /v1/chat/completions"),
        "{}",
        seen.line
    );
    let authorization = seen
        .headers
        .iter()
        .find(|(name, _)| name == "authorization")
        .map(|(_, value)| value.as_str())
        .expect("the upstream request carries an Authorization header");
    assert_eq!(
        authorization, "Bearer proxy-key",
        "the proxy's own key goes upstream"
    );
    let all_headers = seen
        .headers
        .iter()
        .map(|(_, value)| value.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !all_headers.contains("client-key"),
        "the client's inbound key must never be forwarded: {all_headers}"
    );
    assert!(requests.try_recv().is_err(), "no further upstream request");

    // Phase 4: the forwarded request is counted.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(b"GET /stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .expect("the stats request is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(status, 200);
    let stats: serde_json::Value = serde_json::from_str(&body).expect("stats JSON");
    assert_eq!(
        stats["requests_served"], 1,
        "the forwarded request is counted"
    );
    assert_eq!(stats["limiter"]["max_concurrent"], 4);
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

// ── The bounded retry policy (ODD omlx-retry-backoff T1, S1/S3/S4/S6) ──
//
// The retry stub answers chosen statuses and simulates transport failures
// on loopback, dispatching on the request's model name and keeping a
// per-model attempt counter: `flaky-502` answers 502 on the first attempt
// and streams on the second, `fixed-501` always answers 501, and so on.
// Every S6 observable is pinned here: the retry triggers and exclusions,
// the no-retry-after-first-byte rule, Retry-After honoured and capped, the
// lease release/re-acquire, the disconnect abort, and the /stats counters.
//
// The retry path is OFF by default (S1, review-external-0.2.0): every test
// that pins the mechanism carries the explicit opt-in below.
const RETRY_ENABLED_ENV: &str = r#"{"retry": {"enabled": true}}"#;

/// What the retry stub did with one request the proxy forwarded.
#[derive(Debug, Clone, PartialEq)]
enum RetryStubAction {
    /// Answered the status named for this attempt, with an optional
    /// `Retry-After` (seconds).
    Status(u16, Option<u64>),
    /// Closed the connection without answering: a transport failure.
    TransportFailure,
    /// Answered 200 with a complete healthy stream.
    Streamed,
    /// Sent the head and the first chunk, then closed mid-body: an
    /// interrupted stream — the first upstream byte was already forwarded.
    Interrupted,
    /// Received the request and sent nothing: the connection is held, so
    /// the proxy's frame holds its lease while it waits for a head.
    Held,
}

/// One request the retry stub saw: the model, the attempt number for that
/// model, what the stub did with it, and the `Idempotency-Key` header the
/// proxy forwarded (None when the request carried none).
#[derive(Debug)]
struct RetryStubEvent {
    model: String,
    attempt: u32,
    action: RetryStubAction,
    idempotency_key: Option<String>,
}

/// The model name out of a chat body: the stubs dispatch on it, and the
/// bodies are small and well-formed.
fn stub_model_of(body: &str) -> String {
    body.split("\"model\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_string()
}

/// Starts the retry stub on an ephemeral loopback port. Every request is
/// recorded on a channel with the attempt number and the action taken; the
/// per-model attempt counter lives in the stub's shared state.
fn start_retry_stub() -> (u16, Receiver<RetryStubEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
    let port = listener.local_addr().expect("the stub port").port();
    let (events_tx, events_rx) = channel::<RetryStubEvent>();
    let attempts = Arc::new(Mutex::new(std::collections::HashMap::<String, u32>::new()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let events_tx = events_tx.clone();
            let attempts = Arc::clone(&attempts);
            std::thread::spawn(move || {
                serve_retry_connection(stream, &events_tx, &attempts);
            });
        }
    });
    (port, events_rx)
}

fn serve_retry_connection(
    mut stream: TcpStream,
    events: &Sender<RetryStubEvent>,
    attempts: &Mutex<std::collections::HashMap<String, u32>>,
) {
    // Consume the request (head lines + the body by Content-Length) so the
    // write side stays healthy, exactly like the main stub does.
    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
    let mut line = String::new();
    let mut content_length = 0usize;
    let mut idempotency_key: Option<String> = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            if name.trim().eq_ignore_ascii_case("idempotency-key") {
                idempotency_key = Some(value.trim().to_string());
            }
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);
    let model = stub_model_of(&String::from_utf8_lossy(&body));
    let attempt = {
        let mut attempts = attempts.lock().expect("the attempts lock");
        let next = attempts.get(&model).copied().unwrap_or(0) + 1;
        attempts.insert(model.clone(), next);
        next
    };

    // The action table, keyed on the model name.
    let action = if model == "hold-head" {
        // The request arrived: hold the connection — send nothing — so the
        // proxy's frame holds its lease while it waits for a head. The
        // connection ends when the test drops its side or the child dies.
        RetryStubAction::Held
    } else if model == "transport-once" {
        if attempt == 1 {
            RetryStubAction::TransportFailure
        } else {
            RetryStubAction::Streamed
        }
    } else if model == "interrupted-after-retry" {
        if attempt == 1 {
            RetryStubAction::Status(502, None)
        } else {
            RetryStubAction::Interrupted
        }
    } else if let Some(status) = model
        .strip_prefix("flaky-")
        .and_then(|rest| rest.parse::<u16>().ok())
    {
        if attempt == 1 {
            RetryStubAction::Status(status, None)
        } else {
            RetryStubAction::Streamed
        }
    } else if let Some(status) = model
        .strip_prefix("fixed-")
        .and_then(|rest| rest.parse::<u16>().ok())
    {
        RetryStubAction::Status(status, None)
    } else if model == "always-502" {
        RetryStubAction::Status(502, None)
    } else if let Some(secs) = model
        .strip_prefix("retry-after-")
        .and_then(|rest| rest.parse::<u64>().ok())
    {
        if attempt == 1 {
            RetryStubAction::Status(503, Some(secs))
        } else {
            RetryStubAction::Streamed
        }
    } else {
        // The healthy default: a complete stream with a usage block.
        RetryStubAction::Streamed
    };

    let _ = events.send(RetryStubEvent {
        model: model.clone(),
        attempt,
        action: action.clone(),
        idempotency_key,
    });

    match &action {
        RetryStubAction::Status(status, retry_after) => {
            let body = format!(r#"{{"error":{{"message":"stub {status}"}}}}"#);
            let mut head = format!(
                "HTTP/1.1 {status} Stub\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            if let Some(secs) = retry_after {
                head.push_str(&format!("Retry-After: {secs}\r\n"));
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.flush();
        }
        RetryStubAction::TransportFailure => {
            // Close without answering: the proxy's head read hits EOF — a
            // transport failure the retry path must classify and retry.
            let _ = stream.flush();
        }
        RetryStubAction::Streamed => {
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head);
            let _ = write_chunk(
                &mut stream,
                b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
            );
            let _ = write_chunk(
                &mut stream,
                b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
            );
            let _ = write_chunk(&mut stream, b"data: [DONE]\n\n");
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        }
        RetryStubAction::Interrupted => {
            // The head and the first chunk — the first upstream byte the
            // proxy forwards — then an abrupt close: the stream is
            // interrupted after the first byte, and no retry may follow.
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head);
            let _ = write_chunk(
                &mut stream,
                b"data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
            );
            let _ = stream.flush();
        }
        RetryStubAction::Held => {
            // Send nothing: hold until the test drops its side.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        }
    }
}

/// A chat body for the named model: the stubs dispatch on the model name.
fn chat_body(model: &str) -> String {
    format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#)
}

/// POST a chat body and read the whole response, measuring the elapsed
/// wall time: the Retry-After tests pin the wait the proxy honoured.
fn post_chat_timed(proxy_port: u16, body: &str) -> (u16, Vec<(String, String)>, String, Duration) {
    post_chat_timed_with_headers(proxy_port, body, &[])
}

/// Like `post_chat_timed`, with extra request header lines (the idempotency
/// gate tests carry `Idempotency-Key`).
fn post_chat_timed_with_headers(
    proxy_port: u16,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, Vec<(String, String)>, String, Duration) {
    let start = std::time::Instant::now();
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("the read timeout applies");
    let mut head = "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Content-Type: application/json\r\n"
        .to_string();
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream
        .write_all(head.as_bytes())
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    let (status, headers, resp) = read_response(&stream);
    (status, headers, resp, start.elapsed())
}

/// Reads one counter out of `/stats`.
fn stats_counter(port: u16, name: &str) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the read timeout applies");
    stream
        .write_all(b"GET /stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .expect("the stats request is sent");
    let (status, _headers, body) = read_response(&stream);
    assert_eq!(status, 200, "stats answers: {body}");
    let stats: serde_json::Value = serde_json::from_str(&body).expect("stats JSON");
    stats[name].clone()
}

/// A fresh temp home for one test: the proxy's HOME, its request log and
/// its settings all live there.
fn temp_home(tag: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    home
}

/// S1 (review-external-0.2.0): the retry path is OFF by default. With the
/// default config a retryable 5XX stays a single attempt even when the
/// request carries a valid Idempotency-Key: the client gets the raw
/// upstream response, the stub saw exactly one request, and no retry
/// counter moved. Retries require `serve.retry.enabled: true`.
#[test]
fn serve_keeps_the_retry_path_off_by_default() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-default-off");
    let mut proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("always-502"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 502,
        "the default config keeps the single attempt: {resp}"
    );
    assert!(
        resp.contains("stub 502"),
        "the raw upstream body rides through: {resp}"
    );

    let mut attempts = 0;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        assert_eq!(event.model, "always-502");
        attempts += 1;
    }
    assert_eq!(attempts, 1, "no retry decision fired: one attempt");
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(0),
        "the retry path never opened"
    );
    assert_eq!(
        stats_counter(proxy_port, "retry_exhausted"),
        serde_json::json!(0),
        "nothing was exhausted: the budget was never opened"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3/S6: a retryable 5XX (502, 503, 504) is retried before the first
/// upstream byte is forwarded — the client gets the next attempt's answer,
/// the stub saw the failed attempt and the retry, and `/stats` carries the
/// `upstream_retries` decision. 501 and 505 are never retried: the client
/// gets the upstream's answer and the stub saw exactly one request.
#[test]
fn serve_retries_retryable_5xx_and_never_retries_501_or_505() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-5xx");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // The retryable statuses: 502, 503, 504 — each retried once, the second
    // attempt answers, the client gets 200.
    for status in [502u16, 503, 504] {
        let model = format!("flaky-{status}");
        let (resp_status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
            proxy_port,
            &chat_body(&model),
            &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
        );
        assert_eq!(
            resp_status, 200,
            "the {status} attempt is retried and the next answer reaches the client: {resp}"
        );
        assert!(
            resp.contains("prompt_tokens"),
            "the retried answer carries its usage: {resp}"
        );
    }

    // The terminal statuses: 501 and 505 — never retried, the client gets
    // the upstream's answer verbatim.
    for status in [501u16, 505] {
        let model = format!("fixed-{status}");
        let (resp_status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
            proxy_port,
            &chat_body(&model),
            &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
        );
        assert_eq!(
            resp_status, status,
            "the {status} answer passes through un-retried: {resp}"
        );
        assert!(
            resp.contains(&format!("stub {status}")),
            "the upstream's own body rides through: {resp}"
        );
    }

    // The stub saw exactly one attempt per terminal status and two per
    // retryable one — no hidden extra attempts.
    let mut seen: Vec<RetryStubEvent> = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }
    for status in [502u16, 503, 504] {
        let model = format!("flaky-{status}");
        let attempts: Vec<u32> = seen
            .iter()
            .filter(|event| event.model == model)
            .map(|event| event.attempt)
            .collect();
        assert_eq!(
            attempts,
            vec![1, 2],
            "the {status} model retried once: {seen:?}"
        );
    }
    for status in [501u16, 505] {
        let model = format!("fixed-{status}");
        let attempts: Vec<u32> = seen
            .iter()
            .filter(|event| event.model == model)
            .map(|event| event.attempt)
            .collect();
        assert_eq!(
            attempts,
            vec![1],
            "the {status} model was never retried: {seen:?}"
        );
    }

    // The counters: three retry decisions fired (one per retryable status),
    // nothing exhausted — every retry succeeded on its second attempt.
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(3),
        "one retry decision per retryable status"
    );
    assert_eq!(
        stats_counter(proxy_port, "retry_exhausted"),
        serde_json::json!(0),
        "no request ended with its retry budget spent"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3/S6: a transport failure (the upstream closes without answering) is
/// retried exactly like a retryable status — the client gets the next
/// attempt's answer and the stub saw the dead attempt and the retry.
#[test]
fn serve_retries_a_transport_failure() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-transport");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("transport-once"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 200,
        "the dead attempt is retried and the next answer reaches the client: {resp}"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the retried answer carries usage"
    );

    let seen: Vec<RetryStubEvent> = events.try_recv().into_iter().collect();
    assert_eq!(
        seen.len(),
        1,
        "the first attempt reached the stub: {seen:?}"
    );
    assert_eq!(seen[0].action, RetryStubAction::TransportFailure);
    // The second attempt: the stub streams it (the event follows).
    let second = events
        .recv_timeout(Duration::from_secs(5))
        .expect("the retry reached the upstream");
    assert_eq!(second.attempt, 2);
    assert_eq!(second.action, RetryStubAction::Streamed);
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(1),
        "the transport failure fired one retry decision"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S4/S6: a retry fires only BEFORE the first upstream byte is forwarded.
/// The first attempt answers 502 (retried); the second attempt starts a
/// stream — the head and the first chunk reach the client — and then dies
/// mid-body. The interrupted stream must NOT trigger another attempt: the
/// stub saw exactly two requests, and the client got the truncated stream.
#[test]
fn serve_never_retries_after_the_first_upstream_byte() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-after-first-byte");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("interrupted-after-retry"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 200,
        "the retried attempt's head reaches the client: {resp}"
    );
    assert!(
        resp.contains("Hola"),
        "the first chunk was forwarded before the stream died: {resp}"
    );

    // Exactly two upstream requests: the 502 attempt and the interrupted
    // stream. The mid-stream failure fired no third attempt.
    let mut attempts = 0;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        assert_eq!(event.model, "interrupted-after-retry");
        attempts += 1;
    }
    assert_eq!(attempts, 2, "the interrupted stream was never re-asked");
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(1),
        "only the 502 fired a retry decision"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3/S6: an upstream `Retry-After` is honoured and capped. Phase 1: a
/// `Retry-After: 1` on the 503 makes the proxy wait ~1 s before the retry —
/// well past the 250 ms backoff base, so the header (not the backoff) shaped
/// the wait. Phase 2: with `retry_after_cap_secs: 1`, a `Retry-After: 5` is
/// capped at 1 s — the retry lands far below the stated 5 s.
#[test]
fn serve_honours_and_caps_the_upstream_retry_after() {
    // Phase 1: honoured.
    let (stub_port, _events) = start_retry_stub();
    let home = temp_home("retry-after-honoured");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();
    let (status, _headers, resp, elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("retry-after-1"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(status, 200, "the retried answer reaches the client: {resp}");
    assert!(
        elapsed >= Duration::from_millis(700),
        "the Retry-After: 1 wait was honoured, not the 250 ms backoff: {elapsed:?}"
    );
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);

    // Phase 2: capped.
    let (stub_port, _events) = start_retry_stub();
    let home = temp_home("retry-after-capped");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"retry": {"enabled": true, "retry_after_cap_secs": 1}}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();
    let (status, _headers, resp, elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("retry-after-5"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 200,
        "the capped retry still reaches the client: {resp}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "the Retry-After: 5 was capped at the configured 1 s, not honoured: {elapsed:?}"
    );
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S4/S6: the admission lease is released during the backoff wait and
/// re-acquired before the next attempt. `max_concurrent` 1 with the waiter
/// queue at 0 ("never park"): the retrying request holds the only slot on
/// its first attempt, answers 503 with `Retry-After: 2`, RELEASES the lease
/// and waits. A healthy request sent inside the wait window is admitted —
/// it could only be, if the lease was released (a held lease sheds it 503
/// at once). The retrying request then re-acquires and answers 200.
#[test]
fn serve_releases_the_lease_during_the_backoff_wait() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-lease-release");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[
            (
                "OMLX_LIMITS_JSON",
                r#"{"max_concurrent": 1, "max_waiters": 0}"#.to_string(),
            ),
            ("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string()),
        ],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // The retrying request, on its own thread: 503 + Retry-After: 2, then
    // the re-acquired second attempt.
    let (b_tx, b_rx) = channel::<(u16, String)>();
    let body = chat_body("retry-after-2");
    std::thread::spawn(move || {
        let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
            proxy_port,
            &body,
            &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
        );
        let _ = b_tx.send((status, resp));
    });

    // The stub saw the first attempt: the proxy is now in its 2 s wait,
    // the lease released.
    let first = events
        .recv_timeout(Duration::from_secs(10))
        .expect("the first attempt reached the stub");
    assert_eq!(first.model, "retry-after-2");
    assert_eq!(first.action, RetryStubAction::Status(503, Some(2)));

    // Inside the wait window: a healthy request is admitted — a held lease
    // would shed it 503 at once (the queue never parks).
    let (status, _headers, resp) = post_chat(proxy_port, &chat_body("fake-small"));
    assert_eq!(
        status, 200,
        "the healthy request was admitted during the backoff wait — the lease was released: {resp}"
    );

    // The retrying request re-acquired the lease and answered.
    let (status, resp) = b_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the retrying request completed");
    assert_eq!(status, 200, "the re-acquired attempt answered: {resp}");

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S4/S6: when the re-acquire fails under the gates (the bounded queue is
/// full at re-acquire time), the retry does not sneak past the gate: the
/// request is answered with the proxy's classified upstream-failure error
/// and `retry_exhausted` counts it. `max_concurrent` 1, `max_waiters` 0:
/// the retrying request releases its lease and waits; a held request takes
/// the only slot; the re-acquire is shed.
#[test]
fn serve_answers_a_classified_error_when_the_retry_cannot_reacquire() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-reacquire-failed");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[
            (
                "OMLX_LIMITS_JSON",
                r#"{"max_concurrent": 1, "max_waiters": 0}"#.to_string(),
            ),
            ("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string()),
        ],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // The retrying request: 503 + Retry-After: 2 on the first attempt.
    let (b_tx, b_rx) = channel::<(u16, String)>();
    let body = chat_body("retry-after-2");
    std::thread::spawn(move || {
        let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
            proxy_port,
            &body,
            &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
        );
        let _ = b_tx.send((status, resp));
    });
    let first = events
        .recv_timeout(Duration::from_secs(10))
        .expect("the first attempt reached the stub");
    assert_eq!(first.action, RetryStubAction::Status(503, Some(2)));

    // The holder: takes the only slot while the retrying request waits —
    // the stub holds the connection, so the holder's frame holds the lease.
    let holder = {
        let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("the read timeout applies");
        let body = chat_body("hold-head");
        stream
            .write_all(
                format!(
                    "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                     Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .expect("the holder head is sent");
        stream
            .write_all(body.as_bytes())
            .expect("the holder body is sent");
        stream
    };
    // The stub saw the holder: its frame now holds the only lease.
    let held = events
        .recv_timeout(Duration::from_secs(10))
        .expect("the holder reached the stub");
    assert_eq!(held.model, "hold-head");
    assert_eq!(held.action, RetryStubAction::Held);

    // The retrying request's re-acquire (2 s into its wait) finds the gate
    // full: the classified error, never a sneak past.
    let (status, resp) = b_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the retrying request completed");
    assert_eq!(
        status, 502,
        "the re-acquire failure is answered with the classified error: {resp}"
    );
    assert!(
        resp.contains("re-acquired"),
        "the error names the re-acquire failure: {resp}"
    );
    assert_eq!(
        stats_counter(proxy_port, "retry_exhausted"),
        serde_json::json!(1),
        "the re-acquire failure counts as exhausted"
    );
    drop(holder);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// Polls `/stats` until `name` reads at least `target`. The retry decision
/// counter is the barrier: it moves the moment the proxy decides to retry —
/// before the backoff wait — so the test knows the wait has started without
/// a sleep. Failure happens only after the deadline, reporting the last
/// value seen and the proxy stderr.
fn wait_for_stats_counter(
    port: u16,
    name: &str,
    target: u64,
    timeout: Duration,
    stderr: &Mutex<Vec<String>>,
) {
    let start = std::time::Instant::now();
    let deadline = start + timeout;
    let mut last = serde_json::json!(null);
    while std::time::Instant::now() < deadline {
        last = stats_counter(port, name);
        if last.as_u64().unwrap_or(0) >= target {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "/stats {name} never reached {target} within {timeout:?} (last: {last}); \
         proxy stderr: {:?}",
        stderr.lock().expect("stderr lock")
    );
}

/// S4/S6: a client disconnect during the backoff wait aborts the retry.
/// The first attempt answers 503 with `Retry-After: 3`; the client stays
/// connected until the retry decision fires (the `upstream_retries`
/// counter — the barrier that the proxy is now in its wait), then leaves.
/// The proxy must end the request: the stub never sees a second attempt,
/// and the frame's lease is released (`in_use` back to 0).
#[test]
fn serve_aborts_the_retry_when_the_client_disconnects_during_the_backoff() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-disconnect-abort");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[
            ("OMLX_LIMITS_JSON", r#"{"max_concurrent": 4}"#.to_string()),
            ("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string()),
        ],
    );
    let proxy_port = proxy.port();
    let proxy_stderr = proxy.stderr().clone();

    // The client sends the whole request and stays connected while the
    // first attempt goes upstream.
    let body = chat_body("retry-after-3");
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nIdempotency-Key: {TEST_IDEMPOTENCY_KEY}\r\n\
                 Content-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");

    // The stub saw the first attempt and answered 503 + Retry-After: 3.
    let first = events
        .recv_timeout(Duration::from_secs(10))
        .expect("the first attempt reached the stub");
    assert_eq!(first.action, RetryStubAction::Status(503, Some(3)));

    // The retry decision fired — the proxy is now in its 3 s backoff wait
    // (the counter moves before the wait, exactly like nan's decision
    // count). This is the barrier: the wait has started.
    wait_for_stats_counter(
        proxy_port,
        "upstream_retries",
        1,
        Duration::from_secs(10),
        &proxy_stderr,
    );

    // The client leaves: the FIN lands inside the backoff wait.
    drop(stream);

    // The abort ended the frame: the lease is released. A retry that was
    // NOT aborted would still be waiting (or on its second attempt) here.
    wait_for_in_use_zero(proxy_port, Duration::from_secs(10), &proxy_stderr);

    // No second attempt ever reached the stub.
    assert!(
        events.try_recv().is_err(),
        "the retry was aborted: no second attempt may reach the upstream"
    );
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(1),
        "the retry decision fired before the wait aborted it"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S4/S6: the retry budget is spent — every attempt answers a retryable
/// 5XX. The client gets the LAST upstream response (its status and body,
/// unchanged), the stub saw exactly `max_retries + 1` attempts, and
/// `retry_exhausted` counts the request.
#[test]
fn serve_answers_the_last_upstream_response_when_the_retry_budget_is_spent() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-budget-spent");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("always-502"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 502,
        "the spent budget answers the last upstream response: {resp}"
    );
    assert!(
        resp.contains("stub 502"),
        "the last upstream body rides through unchanged: {resp}"
    );

    // Exactly three attempts: the first plus the two retries.
    let mut attempts = 0;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        assert_eq!(event.model, "always-502");
        attempts += 1;
    }
    assert_eq!(attempts, 3, "max_retries 2 means three attempts");
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(2),
        "two retry decisions fired"
    );
    assert_eq!(
        stats_counter(proxy_port, "retry_exhausted"),
        serde_json::json!(1),
        "the spent budget counts as exhausted"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

// ── The idempotency gate (ODD jai-inference-audit-2026-12-20 T3, S3) ──
//
// The retry path opens only for a request that carries a syntactically
// valid Idempotency-Key header; the header itself travels upstream
// unchanged. A missing or invalid key means a single attempt even on a
// normally retryable failure, answered with the proxy's own classified
// error, never the raw upstream body.

/// The syntactically valid key the gate-open tests carry: 24 bytes, every
/// one visible ASCII (0x21..=0x7E).
const TEST_IDEMPOTENCY_KEY: &str = "test-idempotency-key-001";

/// S3: the gate's core case — a retryable 5XX with NO Idempotency-Key is a
/// single attempt. The client gets the proxy's own classified error (never
/// the raw upstream body), the stub saw exactly one request, and no retry
/// decision fired: the budget was never opened.
#[test]
fn serve_stays_single_attempt_without_an_idempotency_key() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-gate-no-key");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed(proxy_port, &chat_body("flaky-503"));
    assert_eq!(
        status, 502,
        "the gate-closed 5XX is answered with the proxy's classified error: {resp}"
    );
    assert!(
        resp.contains("Idempotency-Key"),
        "the error names the gate: {resp}"
    );
    assert!(
        !resp.contains("stub 503"),
        "the raw upstream body never rides through: {resp}"
    );

    // Exactly one upstream attempt: the gate never opened the retry path.
    let mut attempts = 0;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        assert_eq!(event.model, "flaky-503");
        attempts += 1;
    }
    assert_eq!(attempts, 1, "no Idempotency-Key means a single attempt");
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(0),
        "the gate never fired a retry decision"
    );
    assert_eq!(
        stats_counter(proxy_port, "retry_exhausted"),
        serde_json::json!(1),
        "the classified answer counts as exhausted"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3: the gate-open case — a valid Idempotency-Key keeps the existing
/// multi-attempt behavior: the retryable 5XX is retried, the next attempt's
/// answer reaches the client, and the key reaches the upstream on every
/// attempt.
#[test]
fn serve_retries_with_a_valid_idempotency_key() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-gate-valid-key");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("flaky-503"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(
        status, 200,
        "the valid key keeps the retry path open: {resp}"
    );
    assert!(
        resp.contains("prompt_tokens"),
        "the retried answer carries usage: {resp}"
    );

    let mut attempts = 0;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        assert_eq!(event.model, "flaky-503");
        attempts += 1;
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some(TEST_IDEMPOTENCY_KEY),
            "the key reaches the upstream on every attempt"
        );
    }
    assert_eq!(attempts, 2, "the 5XX is retried once");
    assert_eq!(
        stats_counter(proxy_port, "upstream_retries"),
        serde_json::json!(1),
        "one retry decision fired"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3: the header reaches the upstream byte for byte — never consumed,
/// renamed or rewritten (ADR 0003: caller parameters are preserved). A
/// healthy request carrying a valid key is answered, and the stub saw the
/// exact header value.
#[test]
fn serve_forwards_the_idempotency_key_byte_for_byte() {
    let (stub_port, events) = start_retry_stub();
    let home = temp_home("retry-gate-forward");
    let mut proxy = start_proxy(stub_port, &home);
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
        proxy_port,
        &chat_body("fake-small"),
        &[("Idempotency-Key", TEST_IDEMPOTENCY_KEY)],
    );
    assert_eq!(status, 200, "the healthy request is answered: {resp}");

    let event = events
        .recv_timeout(Duration::from_secs(5))
        .expect("the request reached the stub");
    assert_eq!(event.model, "fake-small");
    assert_eq!(
        event.idempotency_key.as_deref(),
        Some(TEST_IDEMPOTENCY_KEY),
        "the header reaches the upstream byte for byte"
    );

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3: an invalid Idempotency-Key is a single attempt, exactly like a
/// missing key — over the 255-byte bound, a space, non-ASCII. The values
/// here are the ones a real HTTP client can put on the wire; CR/LF cannot
/// arrive through a server's own parser and control characters are refused
/// by the client stack, so the validity rule's full shape is pinned by the
/// unit test in serve.rs.
#[test]
fn serve_stays_single_attempt_with_an_invalid_idempotency_key() {
    for (tag, key) in [
        ("over-bound", "k".repeat(256)),
        ("space", "test key with a space".to_string()),
        ("non-ascii", "ключ-001".to_string()),
    ] {
        let (stub_port, events) = start_retry_stub();
        let home = temp_home(&format!("retry-gate-invalid-{tag}"));
        let mut proxy = start_proxy_with_env(
            stub_port,
            &home,
            &[("OMLX_SERVE_JSON", RETRY_ENABLED_ENV.to_string())],
        );
        let proxy_port = proxy.port();
        let _proxy_stderr = proxy.stderr().clone();

        let (status, _headers, resp, _elapsed) = post_chat_timed_with_headers(
            proxy_port,
            &chat_body("flaky-503"),
            &[("Idempotency-Key", key.as_str())],
        );
        assert_eq!(
            status, 502,
            "the {tag} key is invalid: the classified error answers, got {status}: {resp}"
        );
        assert!(
            resp.contains("Idempotency-Key"),
            "the error names the gate: {resp}"
        );

        let mut attempts = 0;
        while let Ok(_event) = events.recv_timeout(Duration::from_secs(5)) {
            attempts += 1;
        }
        assert_eq!(attempts, 1, "the {tag} key is a single attempt");

        // Teardown: the test owns the child and its own temp directory.
        proxy.reap();
        let _ = std::fs::remove_dir_all(&home);
    }
}

// ── The refusal drain fix (ODD omlx-retry-backoff T2, S2/S5/S6) ──
//
// A refusal path that rejects a request body without reading it (the
// in-flight-budget 503 and the size 413) used to close with the announced
// bytes unread in the kernel buffer: the close sent an RST, which discarded
// the well-formed refusal body the client had not read yet — the
// `serve_refuses_bodies_beyond_the_inflight_budget` flake. The fix drains
// the announced body up to a bounded cap before closing, so the close is a
// clean FIN and the client receives the refusal body. These tests pin the
// fix: the client waits past the RST window before reading, so a proxy that
// does not drain loses the body (empty answer) instead of delivering it.

/// S5/S6: the in-flight-budget refusal delivers a well-formed 503 body.
/// The client announces a body beyond the whole budget and sends it; the
/// proxy refuses it unread. The client waits past the RST window (the close
/// with the bytes unread would have reset the connection by then) before
/// reading: it must receive the 503 and its budget message, not an
/// RST-truncated empty answer.
#[test]
fn serve_delivers_a_well_formed_refusal_when_the_budget_refuses_an_unread_body() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = temp_home("refusal-drain-budget");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"max_inflight_body_bytes": 300}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // A 400-byte body — beyond the whole 300-byte budget — is refused 503
    // before it is read. The client sends it, then waits past the RST
    // window before reading: a proxy that closes with the bytes unread has
    // reset the connection by now and the body is gone.
    let body = padded_chat_body(400);
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    std::thread::sleep(Duration::from_millis(400));
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 503,
        "the budget refusal delivers its body, not an RST-truncated empty one: {resp:?}"
    );
    assert!(
        resp.contains("in-flight body budget"),
        "the refusal names the budget: {resp}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused body never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S5/S6: the size refusal (413) delivers a well-formed body when the
/// client actually sends the oversized body — the same unread-body close
/// that truncated the budget refusal's 503 truncates this one too. The
/// client waits past the RST window before reading.
#[test]
fn serve_delivers_a_well_formed_413_when_the_oversized_body_is_sent() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = temp_home("refusal-drain-413");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[("OMLX_SERVE_JSON", r#"{"max_body_bytes": 100}"#.to_string())],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    // A 200-byte body — beyond the 100-byte cap — is refused 413 before it
    // is read. The client sends it, waits past the RST window, then reads.
    let body = padded_chat_body(200);
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    std::thread::sleep(Duration::from_millis(400));
    let (status, _headers, resp) = read_response(&stream);
    assert_eq!(
        status, 413,
        "the size refusal delivers its body, not an RST-truncated empty one: {resp:?}"
    );
    assert!(
        resp.contains("exceeds"),
        "the refusal names the limit: {resp}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused body never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S5/S6 (the drain fix): a refusal drains the announced body before it
/// closes. When the body is announced but never sent, the drain waits for it
/// (bounded by the drain deadline) instead of closing with the announced body
/// unread — so the refusal answer arrives only after that drain window. The
/// unfixed proxy closes with the body unread and answers at once. The wait is
/// the observable the drain fix adds: it is what consumes the announced body
/// so the close is a clean FIN and the client receives the well-formed 503
/// instead of an RST-truncated empty one.
#[test]
fn serve_drains_the_announced_body_before_closing_a_refusal() {
    let (stub_port, requests, _gate_tx) = start_stub();
    let home = temp_home("refusal-drain-wait");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_SERVE_JSON",
            r#"{"max_inflight_body_bytes": 300}"#.to_string(),
        )],
    );
    let proxy_port = proxy.port();
    let _proxy_stderr = proxy.stderr().clone();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    // Announce a 100000-byte body — beyond the 300-byte budget — but never
    // send it. The refusal must drain the announced body before closing: it
    // waits for the body (bounded by the drain deadline) instead of closing
    // with the announced body unread.
    stream
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
Content-Type: application/json\r\nContent-Length: 100000\r\n\r\n",
        )
        .expect("the request head is sent");

    let start = std::time::Instant::now();
    let (status, _headers, resp) = read_response(&stream);
    let elapsed = start.elapsed();

    assert_eq!(
        status, 503,
        "the budget refusal delivers its body: {resp:?}"
    );
    assert!(
        resp.contains("in-flight body budget"),
        "the refusal names the budget: {resp}"
    );
    // The drain waited for the announced body instead of closing with it
    // unread: the answer arrives only after the drain window, not at once.
    // The unfixed proxy answers in well under this (it closes immediately).
    assert!(
        elapsed >= Duration::from_millis(50),
        "the refusal drained the announced body before closing: the answer \
         waited for the body (got {elapsed:?}, expected >= 50ms)"
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused body never reaches the upstream"
    );
    drop(stream);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// POST one JSON body to an admin path and read the whole response as
/// JSON: the admin surface answers locally, so the read never blocks on a
/// gated stream.
fn post_admin_json(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the read timeout applies");
    stream
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        )
        .expect("the admin request is sent");
    let (status, _headers, text) = read_response(&stream);
    (
        status,
        serde_json::from_str(&text).expect("the admin response is JSON"),
    )
}

/// POST a chat body and read the response head and headers only, stopping
/// at the blank line: a refusal answers immediately, and an admitted
/// request whose stream is still gated never blocks the caller on its body.
fn post_chat_head(port: u16, body: &str) -> (u16, Vec<(String, String)>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the proxy accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout applies");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("the request head is sent");
    stream
        .write_all(body.as_bytes())
        .expect("the request body is sent");
    let mut reader = BufReader::new(stream.try_clone().expect("the client clones"));
    let mut line = String::new();
    let mut status = 0u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => panic!("reading the response head: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        } else if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    (status, headers)
}

/// ODD omlx-per-model-limits T2 (S1/S4): a configured model runs on its
/// own pool — the second concurrent request for that model is refused 503
/// (its block names `max_waiters: 0`, "never park") while the default pool
/// still admits another model; `/stats` reports the model pool live;
/// `/admin/limits` with `model` tunes that pool only; an unknown model id
/// is a 400 naming it and changes nothing; reset restores the pool from
/// config. The default pool's own section never moves.
#[test]
fn serve_runs_a_configured_model_on_its_own_pool() {
    let (stub_port, _requests, _gate_tx) = start_stub();
    let home = temp_home("per-model-pools");
    let mut proxy = start_proxy_with_env(
        stub_port,
        &home,
        &[(
            "OMLX_LIMITS_JSON",
            r#"{"max_concurrent": 4, "models": {"rrf-dedicated": {"max_concurrent": 1, "max_waiters": 0}}}"#
                .to_string(),
        )],
    );
    let proxy_port = proxy.port();

    // The holder keeps the model pool's only slot: a gated stream whose
    // client stays connected for the whole phase (the same holder shape
    // the parked-waiter test uses).
    let (holder_status, holder) = post_chat_keep(proxy_port, &chat_body("rrf-dedicated"));
    assert_eq!(holder_status, 200, "the pool holder passes through");

    // The second concurrent request for the same model: its pool is full
    // and its block names `max_waiters: 0` ("never park"), so it is shed
    // 503 with the retry hint — refused against the MODEL pool, at once.
    let (status, headers) = post_chat_head(proxy_port, &chat_body("rrf-dedicated"));
    assert_eq!(
        status, 503,
        "the model pool refuses the second concurrent request"
    );
    assert_eq!(
        header_of(&headers, "retry-after"),
        Some("1"),
        "the shed carries the retry hint"
    );

    // The default pool still admits: another model shares neither the
    // model's cap nor its full queue.
    let (other_status, _other_headers) = post_chat_head(proxy_port, &chat_body("fake-small"));
    assert_eq!(other_status, 200, "the default pool still admits");

    // /stats reports the model pool live: the same limiter fields the
    // top-level section carries, plus the shed the refusal above counted.
    let models = stats_counter(proxy_port, "models");
    let pool = &models["rrf-dedicated"];
    assert_eq!(pool["max_concurrent"], 1, "the configured cap");
    assert_eq!(pool["in_use"], 1, "the holder occupies the model pool");
    assert_eq!(pool["shed_total"], 1, "the refusal counted on the pool");
    assert_eq!(pool["enforced"], true);
    // The default pool's own section is untouched by the model's pool.
    assert_eq!(
        stats_counter(proxy_port, "limiter")["max_concurrent"],
        4
    );

    // /admin/limits with the model tunes THAT pool only, and the response
    // reports the affected pool's live state.
    let (status, resp) = post_admin_json(
        proxy_port,
        "/admin/limits",
        r#"{"model":"rrf-dedicated","max_concurrent":2}"#,
    );
    assert_eq!(status, 200, "the model limits call is answered: {resp}");
    assert_eq!(
        resp["limiter"]["max_concurrent"], 2,
        "the response reports the affected pool"
    );
    assert_eq!(
        stats_counter(proxy_port, "models")["rrf-dedicated"]["max_concurrent"],
        2
    );
    assert_eq!(
        stats_counter(proxy_port, "limiter")["max_concurrent"],
        4,
        "the default pool is untouched"
    );

    // An unknown model id: 400 naming it, nothing changes.
    let (status, resp) = post_admin_json(
        proxy_port,
        "/admin/limits",
        r#"{"model":"no-such-model","max_concurrent":9}"#,
    );
    assert_eq!(status, 400, "the unknown model is refused: {resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("no-such-model"),
        "the refusal names the unknown model: {resp}"
    );
    assert_eq!(
        stats_counter(proxy_port, "models")["rrf-dedicated"]["max_concurrent"],
        2,
        "the refused call changed nothing"
    );

    // Reset restores the model pool from config — only that pool.
    let (status, resp) = post_admin_json(
        proxy_port,
        "/admin/limits/reset",
        r#"{"model":"rrf-dedicated"}"#,
    );
    assert_eq!(status, 200, "the reset is answered: {resp}");
    assert_eq!(resp["limiter"]["max_concurrent"], 1);
    assert_eq!(
        stats_counter(proxy_port, "models")["rrf-dedicated"]["max_concurrent"],
        1
    );
    assert_eq!(
        stats_counter(proxy_port, "limiter")["max_concurrent"],
        4,
        "the default pool is untouched by the model reset"
    );

    drop(holder);
    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}

/// S3 preservation pin (ODD omlx-per-model-limits): with no `models` map
/// configured, `/stats` carries no `models` section, a chat request passes
/// through unchanged, and `/admin/limits` / reset without `model` keep
/// today's default-pool behavior exactly.
#[test]
fn serve_without_models_config_keeps_the_default_surface() {
    let (stub_port, _requests, _gate_tx) = start_stub();
    let home = temp_home("no-models-config");
    // The harness default limits: {"max_concurrent": 4}, no models map.
    let mut proxy = start_proxy_with_env(stub_port, &home, &[]);
    let proxy_port = proxy.port();

    assert!(
        stats_counter(proxy_port, "models").is_null(),
        "no models map: no models section in /stats"
    );
    let (status, _headers) = post_chat_head(proxy_port, &chat_body("fake-small"));
    assert_eq!(status, 200, "the chat request passes through unchanged");

    // /admin/limits without `model` still tunes the default pool ...
    let (status, resp) = post_admin_json(proxy_port, "/admin/limits", r#"{"max_concurrent":8}"#);
    assert_eq!(status, 200, "the limits call is answered: {resp}");
    assert_eq!(resp["limiter"]["max_concurrent"], 8);
    // ... and reset restores the configured default.
    let (status, resp) = post_admin_json(proxy_port, "/admin/limits/reset", "");
    assert_eq!(status, 200, "the reset is answered: {resp}");
    assert_eq!(resp["limiter"]["max_concurrent"], 4);

    // Teardown: the test owns the child and its own temp directory.
    proxy.reap();
    let _ = std::fs::remove_dir_all(&home);
}
