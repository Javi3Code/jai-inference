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
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_omlx-client");
/// The proxy refuses bodies past this limit before reading them; the test
/// announces one byte more.
const OVERSIZED: usize = 64 * 1024 * 1024 + 1;
/// Safety net on the stub's gate wait: a correctly flushed stream never
/// reaches it. On timeout the stub injects a marker event the test asserts
/// absent, which turns a buffering proxy into a failure instead of a hang.
const GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// One request the stub upstream saw: the request line, its headers and the
/// request body (the context-cap tests assert what the proxy forwarded).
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
    let _ = requests.send(SeenRequest {
        line: request_line,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    });

    if path.ends_with("/chat/completions") {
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

/// A free loopback port, taken and released for the proxy.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the port probe binds");
    let port = listener.local_addr().expect("the port probe addr").port();
    drop(listener);
    port
}

/// Starts the real `serve` binary against the stub, fully isolated: an
/// emptied environment, a temp HOME, and the stub as the configured upstream
/// with the proxy's own API key. The startup line on stderr is the readiness
/// barrier — it prints once the listener is bound, so no sleep is needed.
/// The stderr stream keeps being collected afterwards for failure messages.
fn start_proxy(stub_port: u16, home: &std::path::Path) -> (Child, u16, Arc<Mutex<Vec<String>>>) {
    let proxy_port = free_port();
    let mut child = Command::new(BIN)
        .env_clear()
        .env("HOME", home)
        .env("OMLX_SETTINGS_PATH", home.join("missing-settings.json"))
        .env("OMLX_BASE_URL", format!("http://127.0.0.1:{stub_port}/v1"))
        .env("OMLX_API_KEY", "proxy-key")
        .env("OMLX_LIMITS_JSON", r#"{"max_concurrent": 4}"#)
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
    assert!(
        started,
        "the proxy never announced itself; stderr so far: {:?}",
        *collector.lock().expect("stderr lock")
    );
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            collector.lock().expect("stderr lock").push(line);
        }
    });
    (child, proxy_port, collected)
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

/// The qwen4 context cap is enforced at the proxy: an over-cap request is
/// refused with 400 before the upstream is touched, an under-cap request
/// passes with `max_tokens` clamped to the remaining context, and a non-qwen4
/// model is never touched no matter how large its body. The cap is a module
/// constant (300000 tokens, chars/4 estimate), so no configuration is needed.
#[test]
fn serve_enforces_the_qwen4_context_cap() {
    let (stub_port, requests, gate_tx) = start_stub();
    let home = std::env::temp_dir().join(format!(
        "omlx-serve-cap-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).expect("the temp home is created");
    let (mut child, proxy_port, _proxy_stderr) = start_proxy(stub_port, &home);

    // Phase 1: an over-cap qwen4 request — refused 400, never forwarded.
    // 1.3M chars estimate at ~325k tokens, past the 300k cap.
    let filler = "x".repeat(1_300_000);
    let body =
        format!(r#"{{"model":"qwen4","messages":[{{"role":"user","content":"{filler}"}}]}}"#);
    let (status, _headers, resp) = post_chat(proxy_port, &body);
    assert_eq!(status, 400, "the over-cap request is refused: {resp}");
    assert!(
        resp.contains("capped at 300000 context tokens"),
        "the refusal names the cap: {resp}"
    );
    assert!(
        resp.contains("qwen4"),
        "the refusal names the model: {resp}"
    );
    assert!(
        resp.contains("chars/4"),
        "the refusal documents the estimate: {resp}"
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused request must never reach the upstream"
    );

    // Phase 2: an under-cap qwen4 request whose max_tokens (300000) exceeds
    // the remaining context — forwarded with max_tokens clamped to
    // cap - prompt estimate, computed here from the original body bytes.
    let body =
        r#"{"model":"qwen4","messages":[{"role":"user","content":"hi"}],"max_tokens":300000}"#
            .to_string();
    let expected = 300_000 - (body.len() as u64 / 4);
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, _resp) = post_chat(proxy_port, &body);
    assert_eq!(status, 200, "the under-cap request is forwarded");
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the proxy forwarded the request");
    let forwarded: serde_json::Value =
        serde_json::from_str(&seen.body).expect("the stub parses the forwarded body");
    assert_eq!(
        forwarded["max_tokens"], expected,
        "max_tokens is clamped to the remaining context"
    );
    assert_eq!(forwarded["model"], "qwen4");

    // Phase 3: a non-qwen4 model with an over-cap-sized body is untouched.
    let filler = "x".repeat(1_300_000);
    let body =
        format!(r#"{{"model":"fake-small","messages":[{{"role":"user","content":"{filler}"}}]}}"#);
    gate_tx.send(()).expect("the gate is signalled");
    let (status, _headers, _resp) = post_chat(proxy_port, &body);
    assert_eq!(status, 200, "non-qwen4 models are never capped");
    let seen = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the proxy forwarded the request");
    assert!(
        seen.body.contains("fake-small"),
        "the non-qwen4 body passes through unchanged"
    );

    // Teardown: the test owns the child and its own temp directory.
    let _ = child.kill();
    let _ = child.wait();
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
    let (mut child, proxy_port, proxy_stderr) = start_proxy(stub_port, &home);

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
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
}
