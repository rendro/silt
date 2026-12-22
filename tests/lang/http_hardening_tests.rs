//! Regression tests for HTTP builtin security hardening.
//!
//! Locks four fixes in `src/builtins/http.rs`:
//!
//! - HIGH-1: `http.serve` caps request bodies at 10,000,000 bytes and returns 413
//!   Payload Too Large for anything larger (or for a Content-Length that
//!   advertises more than the cap).
//! - HIGH-2: a client that sends part of a request's head and then
//!   nothing (slowloris) holds up nobody: every connection has a task
//!   of its own, and a request on another connection is answered. (The
//!   silent client itself is closed after the time for a head: see
//!   `http_server_tests`, where the clock is the test's.) The handlers
//!   that are called at a time are bounded, and a request beyond the
//!   bound is answered 503.
//! - HIGH-3: `http.get` / `http.request` configure `timeout_connect` and
//!   `timeout_global` on the ureq Agent so a bogus / black-holed peer
//!   does not hang forever.
//! - MED-1: When a handler returns a VmError, the 500 response body is a
//!   generic "Internal Server Error" — the VmError details (message, line
//!   number, call stack) are logged to stderr but never leaked to the
//!   client.
//!
//! All tests bind to `127.0.0.1` and use an OS-assigned port.

#![cfg(feature = "http")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::port_file::PortFile;

fn silt_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_silt") {
        return PathBuf::from(p);
    }
    let mut p = std::env::current_exe().unwrap();
    p.pop();
    if p.ends_with("deps") {
        p.pop();
    }
    p.push("silt");
    p
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn tmp_silt_file(stem: &str, src: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!(
        "silt_http_hardening_{}_{}_{}_{}.silt",
        stem,
        std::process::id(),
        ts,
        n
    ));
    std::fs::write(&tmp, src).unwrap();
    tmp
}

/// A port that nobody listens on: one the OS gave and that was given
/// back. (The servers of these tests listen on port 0 themselves and
/// tell the test their port: see `PortFile`.)
fn unbound_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().unwrap().port();
    drop(l);
    port
}

/// Connect to the silt subprocess. Its listener is bound when the test
/// has its port, so the connection is queued at once; `ConnectionRefused`
/// is still retried for a moment, any other error is surfaced.
fn connect_with_retry(port: u16) -> TcpStream {
    let addr = format!("127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut backoff = Duration::from_millis(20);
    loop {
        match TcpStream::connect(&addr) {
            Ok(s) => return s,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                if Instant::now() >= deadline {
                    panic!("connect to {addr}: exhausted retries; last error: {e}");
                }
                std::thread::sleep(backoff);
                backoff = std::cmp::min(backoff * 2, Duration::from_millis(200));
            }
            Err(e) => panic!("connect to {addr}: {e}"),
        }
    }
}

/// Spawn `silt run <tmp>` with stdout/stderr piped.
fn spawn_silt(tmp: &PathBuf) -> Child {
    Command::new(silt_bin())
        .arg("run")
        .arg(tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn silt")
}

/// Kill + wait; collect stdout/stderr. Used for all test teardown.
fn shutdown(mut child: Child) -> (String, String) {
    let _ = child.kill();
    let out = child.wait_with_output().ok();
    let (stdout, stderr) = out
        .map(|o| {
            (
                String::from_utf8_lossy(&o.stdout).to_string(),
                String::from_utf8_lossy(&o.stderr).to_string(),
            )
        })
        .unwrap_or_default();
    (stdout, stderr)
}

/// Minimal echo-ish silt server: always returns 200 OK with a short body,
/// regardless of input. Used by HIGH-1 and HIGH-2 tests.
fn echo_server_src(port_path: &str) -> String {
    format!(
        r#"
import bytes
import http
import io
import tcp

-- Listen on a port the system chooses, and tell the test which.
fn bound(port_file) {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  when let Ok(_) = io.write_file(port_file, "{{tcp.local_port(listener)}}\n") else {{
    panic("cannot write the port")
  }}
  listener
}}
fn main() {{
  http.serve(bound("{port_path}")) {{ _req ->
    http.Response {{ status: 200, body: bytes.from_string("ok"), headers: #{{}} }}
  }}
}}
"#
    )
}

// ────────────────────────────────────────────────────────────────────────
// HIGH-1: body cap — server rejects oversized uploads with 413.
// ────────────────────────────────────────────────────────────────────────

#[test]
fn high1_http_serve_rejects_oversized_body_with_413() {
    let port_file = PortFile::new();
    let port_path = port_file.path();
    let tmp = tmp_silt_file("high1_body_cap", &echo_server_src(&port_path));
    let child = spawn_silt(&tmp);

    let port = port_file.wait();

    // 50 MiB body, well above the 10,000,000-byte cap. We send a real (honest)
    // Content-Length so the server knows to reject up front, but we also
    // start writing the body — the server should close the socket or
    // respond 413 quickly, long before we finish streaming 50 MiB.
    let body_len: usize = 50 * 1024 * 1024;
    let mut sock = connect_with_retry(port);
    sock.set_write_timeout(Some(Duration::from_secs(10))).ok();
    sock.set_read_timeout(Some(Duration::from_secs(15))).ok();

    let req_head = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {body_len}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(req_head.as_bytes()).expect("write headers");

    // Stream body in chunks; tolerate ErrorKind::BrokenPipe / ConnectionReset
    // — the server is allowed to close on us once it decides to 413.
    let start = Instant::now();
    let chunk = vec![b'A'; 64 * 1024];
    let mut written: usize = 0;
    while written < body_len && start.elapsed() < Duration::from_secs(15) {
        let take = std::cmp::min(chunk.len(), body_len - written);
        match sock.write_all(&chunk[..take]) {
            Ok(()) => written += take,
            Err(_) => break, // server closed
        }
    }
    // Read whatever the server sent back (if anything). A 413 is the
    // expected response; connection reset is also acceptable (some
    // implementations drop instead of responding cleanly when they
    // already know the request is bad).
    let mut resp = Vec::new();
    let _ = sock.read_to_end(&mut resp);
    let resp_str = String::from_utf8_lossy(&resp);
    let elapsed = start.elapsed();

    let (_stdout, _stderr) = shutdown(child);
    let _ = std::fs::remove_file(&tmp);

    // Must not take anywhere near the full 50 MiB upload time.
    assert!(
        elapsed < Duration::from_secs(15),
        "oversized POST took {elapsed:?} — server did not short-circuit"
    );
    // Either we got a 413, OR the server reset the connection (also fine).
    let got_413 = resp_str.starts_with("HTTP/1.1 413")
        || resp_str.starts_with("HTTP/1.0 413")
        || resp_str.contains(" 413 ");
    let got_close = resp.is_empty();
    assert!(
        got_413 || got_close,
        "expected 413 or connection close; got:\n{resp_str}"
    );
}

// ────────────────────────────────────────────────────────────────────────
// HIGH-2: legitimate requests are served while an attacker is sitting
// on a connection with half a head.
// ────────────────────────────────────────────────────────────────────────

#[test]
fn high2_http_serve_legitimate_request_works_alongside_slow_attacker() {
    // An attacker writes `GET / HTTP/1.1\r\n` and stops. Its connection
    // waits in a task of its own; a request on a fresh connection gets
    // its response.

    let port_file = PortFile::new();
    let port_path = port_file.path();
    let tmp = tmp_silt_file("high2_slowloris", &echo_server_src(&port_path));
    let child = spawn_silt(&tmp);

    let port = port_file.wait();

    // Attacker: open a connection, send partial headers, then sit there.
    let mut attacker = connect_with_retry(port);
    attacker
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n")
        .expect("attacker partial write");
    // DO NOT send the terminating \r\n — just hold the connection.

    // Legitimate client: full request on a new connection, expect 200.
    // (A server wedged by the attacker gives no answer: the read ends
    // at its limit with nothing.)
    let mut client = connect_with_retry(port);
    client.set_read_timeout(Some(Duration::from_secs(60))).ok();
    client
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("client write");

    let mut buf = Vec::new();
    let _ = client.read_to_end(&mut buf);
    let resp = String::from_utf8_lossy(&buf);

    // Drop attacker connection (clean shutdown of the test).
    drop(attacker);

    let (_stdout, _stderr) = shutdown(child);
    let _ = std::fs::remove_file(&tmp);

    assert!(
        resp.starts_with("HTTP/1.1 200") || resp.contains(" 200 "),
        "expected 200 OK for legitimate request; got:\n{resp}"
    );
}

/// The answer to a request on a connection of its own. One that is not
/// whole ends with what the client saw: how its connection ended, after how
/// many bytes and how long (at most 20 s).
#[cfg(unix)]
fn answer_to_a_new_client(port: u16) -> String {
    let began = Instant::now();
    let mut client = connect_with_retry(port);
    client.set_read_timeout(Some(Duration::from_secs(20))).ok();
    let sent = client.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut answer = Vec::new();
    let read = client.read_to_end(&mut answer);
    let text = String::from_utf8_lossy(&answer).into_owned();
    if sent.is_ok() && read.is_ok() && !answer.is_empty() {
        return text;
    }
    format!(
        "{text}[{} bytes after {:?}; sent: {:?}, end: {:?}]",
        answer.len(),
        began.elapsed(),
        sent.map_err(|e| e.kind()),
        read.map_err(|e| e.kind())
    )
}

/// What each of `clients`, which sent nothing, sees now: `.` an open
/// connection, `x` its end, `r` an error (a reset).
#[cfg(unix)]
fn seen_by(clients: &[TcpStream]) -> String {
    let see = |mut client: &TcpStream| {
        client.set_nonblocking(true).expect("non-blocking");
        match client.read(&mut [0; 16]) {
            Ok(_) => 'x',
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => '.',
            Err(_) => 'r',
        }
    };
    clients.iter().map(see).collect()
}

/// What the system does with a client that an accept finds no descriptor
/// for: `true` if the client is still in the queue. Said by the system
/// itself, with no silt: in a process of its own, which may have 40
/// descriptors and has used them up.
#[cfg(unix)]
#[test]
fn an_accept_without_a_descriptor_loses_its_client_on_macos_only() {
    const NAME: &str = "an_accept_without_a_descriptor_loses_its_client_on_macos_only";
    const CHILD: &str = "SILT_TEST_USES_UP_ITS_DESCRIPTORS";
    if std::env::var_os(CHILD).is_none() {
        let child = Command::new("sh")
            .arg("-c")
            .arg(r#"ulimit -n 40 && exec "$0" "$1" --nocapture --test-threads=1"#)
            .arg(std::env::current_exe().expect("this test"))
            .arg(NAME)
            .env(CHILD, "1")
            .output()
            .expect("run this test in a child");
        let said = String::from_utf8_lossy(&child.stdout);
        let lost = said.contains("the client is lost");
        let kept = said.contains("the client is there");
        assert!(
            lost != kept,
            "{said}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(lost, cfg!(target_vendor = "apple"), "{said}");
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut used = Vec::new();
    while let Ok(one) = listener.try_clone() {
        used.push(one);
    }
    let failed = listener.accept().map(|_| ()).map_err(|e| e.raw_os_error());
    used.truncate(used.len() - 4);
    listener.set_nonblocking(true).expect("non-blocking");
    let again = listener.accept().map(|_| ()).map_err(|e| e.kind());
    let seen = client.read(&mut [0; 1]).map_err(|e| e.kind());
    println!(
        "without a descriptor: {failed:?}; with one again: {again:?}; the client read {seen:?}"
    );
    assert_eq!(failed, Err(Some(libc::EMFILE)));
    println!(
        "the client is {}",
        if again.is_ok() { "there" } else { "lost" }
    );
}

/// A client that waits in the queue of a listener is not lost to a
/// `tcp.accept` that fails for want of a descriptor: the next one, with a
/// descriptor again, gives it. (On macOS the system closed the client.)
#[test]
#[cfg(unix)]
fn a_tcp_accept_without_a_descriptor_leaves_its_client_in_the_queue() {
    let port_file = PortFile::new();
    let src = format!(
        r#"
import bytes
import io
import list
import tcp
import time

-- (A listener takes one descriptor, a connect some more for a moment.)
fn fill(held: List(tcp.TcpListener)) -> List(tcp.TcpListener) {{
  match tcp.listen("127.0.0.1:0") {{
    Ok(one) -> fill([one, ..held])
    Err(_) -> held
  }}
}}

-- What an accept gives while the program's listeners hold every
-- descriptor. (They are closed when it returns.)
fn accept_without(listener: tcp.TcpListener) -> String {{
  let held = fill([])
  match tcp.accept(listener) {{
    Ok(_) -> "accepted"
    Err(e) -> "{{e}}, {{list.length(held) > 0}}"
  }}
}}

fn main() {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  when let Ok(_) = io.write_file("{}", "{{tcp.local_port(listener)}}\n") else {{ panic("no file") }}
  -- (The client has come when the descriptors are used up.)
  time.sleep(time.ms(300))
  let first = accept_without(listener)
  when let Ok(client) = tcp.accept(listener) else {{ panic("not accepted") }}
  let _ = tcp.write(client, bytes.from_string("first: {{first}}; then accepted"))
  tcp.close(client)
}}
"#,
        port_file.path()
    );
    let (mut child, tmp, log) = spawn_with_descriptors("tcp_accept", &src, 64);
    let mut client = connect_with_retry(port_file.wait());
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut got = String::new();
    let end = client.read_to_string(&mut got).map_err(|e| e.kind());
    let _ = child.kill();
    let _ = child.wait();
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&log);
    assert!(
        got.contains("Too many open files") && got.ends_with(", true; then accepted"),
        "{got:?} {end:?}\n{said}"
    );
}

/// Run the program `src` in a process that may have `descriptors` open,
/// its stderr in the file given back.
#[cfg(unix)]
fn spawn_with_descriptors(stem: &str, src: &str, descriptors: u32) -> (Child, PathBuf, PathBuf) {
    let tmp = tmp_silt_file(stem, src);
    let log = tmp.with_extension("stderr");
    // (The limit is the child's: `ulimit` sets it in the shell that
    // becomes silt.)
    let child = Command::new("sh")
        .arg("-c")
        .arg(format!(
            r#"ulimit -n {descriptors} && exec "$0" run "$1" 2> "$2""#
        ))
        .arg(silt_bin())
        .arg(&tmp)
        .arg(&log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn silt");
    (child, tmp, log)
}

/// Clients that connect and send nothing, or a part of a request, hold no
/// server whose process may have fewer descriptors than the servers may
/// have connections: a new client is answered while they are there, and
/// its handler can open a file. FAILS on 0.62.0: the limit of 1,024
/// connections was never reached, the accept failed for want of a
/// descriptor, and nobody was served until the others had waited 30 s.
#[test]
#[cfg(unix)]
fn silent_clients_hold_no_server_with_few_descriptors() {
    let port_file = PortFile::new();
    let port_path = port_file.path();
    // The handler answers with what it reads from a file.
    let src = echo_server_src(&port_path).replace(
        r#"body: bytes.from_string("ok")"#,
        &format!(
            r#"body: match io.read_file("{port_path}") {{
      Ok(_) -> bytes.from_string("read")
      Err(e) -> bytes.from_string("not read: {{e}}")
    }}"#
        ),
    );
    let (mut child, tmp, log) = spawn_with_descriptors("few_descriptors", &src, 64);
    let port = port_file.wait();
    let mut answers = Vec::new();
    for part in ["", "GET / HTTP/1.1\r\nHo"] {
        let held: Vec<TcpStream> = (0..120)
            .map(|_| {
                let mut conn = connect_with_retry(port);
                // (One that was closed for room already.)
                let _ = conn.write_all(part.as_bytes());
                conn
            })
            .collect();
        for _ in 0..3 {
            answers.push((part, answer_to_a_new_client(port)));
        }
        drop(held);
    }
    let _ = child.kill();
    let _ = child.wait();
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&log);
    for (part, answer) in answers {
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.ends_with("\r\n\r\nread"),
            "after clients that sent {part:?}: {answer:?}\n{said}"
        );
    }
}

/// The descriptors that are kept for the program are so with several
/// servers too: what the listeners have taken for their servers counts
/// once for all of them. FAILS while each listener kept an eighth of the
/// descriptors: some handlers found none for their file.
#[test]
#[cfg(unix)]
fn silent_clients_of_six_servers_leave_descriptors_for_the_program() {
    let port_file = PortFile::new();
    let port_path = port_file.path();
    let src = format!(
        r#"
import bytes
import http
import io
import list
import string
import task
import tcp

fn listener() {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  listener
}}

fn answer(_: http.Request) -> http.Response {{
  let text = match io.read_file("{port_path}") {{
    Ok(_) -> "read"
    Err(e) -> "not read: {{e}}"
  }}
  http.Response {{ status: 200, body: bytes.from_string(text), headers: #{{}} }}
}}

fn main() {{
  let listeners = list.map(1..6) {{ _ -> listener() }}
  let ports = list.map(listeners) {{ l -> "{{tcp.local_port(l)}}" }}
  when let Some(first) = list.get(ports, 0) else {{ panic("no server") }}
  when let Ok(_) = io.write_file("{port_path}.all", string.join(ports, " ")) else {{ panic("no file") }}
  when let Ok(_) = io.write_file("{port_path}", "{{first}}\n") else {{ panic("no file") }}
  task.join(list.map(listeners) {{ l -> {{ -> http.serve(l, answer) }} }})
}}
"#
    );
    let (mut child, tmp, log) = spawn_with_descriptors("six_servers", &src, 128);
    port_file.wait();
    let all = format!("{port_path}.all");
    let ports: Vec<u16> = std::fs::read_to_string(&all)
        .expect("the ports")
        .split(' ')
        .map(|port| port.parse().expect("a port"))
        .collect();
    let _ = std::fs::remove_file(&all);
    let mut answers = Vec::new();
    for _ in 0..3 {
        let held: Vec<TcpStream> = (0..180).map(|i| connect_with_retry(ports[i % 6])).collect();
        let asked: Vec<_> = (0..12)
            .map(|i| {
                let port = ports[i % 6];
                std::thread::spawn(move || answer_to_a_new_client(port))
            })
            .collect();
        answers.extend(asked.into_iter().map(|one| one.join().expect("joined")));
        drop(held);
    }
    let _ = child.kill();
    let _ = child.wait();
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&log);
    for answer in answers {
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.ends_with("\r\n\r\nread"),
            "{answer:?}\n{said}"
        );
    }
}

/// A server whose program holds nearly every descriptor of the process
/// cannot accept: it says so, once, and closes a connection that waits
/// for its next request, as at the limit of connections, so that a new
/// client is served while the silent ones are there. (An accept that
/// failed used to end the server for good, without a word; then it was
/// tried again every 100 ms, with nothing closed.)
#[test]
#[cfg(unix)]
fn a_server_without_a_descriptor_left_makes_room_and_serves() {
    let port_file = PortFile::new();
    let src = echo_server_src(&port_file.path())
        .replace(
            "fn main() {\n",
            r#"
fn main() {
  -- Connections of the program's own: most of its descriptors.
  when let Ok(own) = tcp.listen("127.0.0.1:0") else { panic("cannot listen") }
  let held = list.map(1..40) { _ -> tcp.connect("127.0.0.1:{tcp.local_port(own)}") }
"#,
        )
        .replace("import http\n", "import http\nimport list\n")
        .replace(
            "headers: #{} }\n  }\n}",
            "headers: #{} }\n  }\n  println(\"{list.length(held)}\")\n}",
        );
    let (mut child, tmp, log) = spawn_with_descriptors("no_descriptor", &src, 64);
    let port = port_file.wait();
    // More connections than the server has descriptors for, fewer than it
    // may have connections.
    let held: Vec<TcpStream> = (0..40).map(|_| connect_with_retry(port)).collect();
    let answers = [(); 3].map(|()| answer_to_a_new_client(port));
    let silent = seen_by(&held);
    let _ = child.kill();
    let _ = child.wait();
    drop(held);
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&log);
    for answer in &answers {
        assert!(
            answer.starts_with("HTTP/1.1 200"),
            "{answers:#?}\nthe silent clients, in their order: {silent}\n{said}"
        );
    }
    let times = said
        .matches("http.serve: cannot accept a connection")
        .count();
    assert!(
        times == 1 && said.contains("trying again"),
        "said {times} times: {said:?}"
    );
}

// ────────────────────────────────────────────────────────────────────────
// HIGH-3: http.get returns Err bounded in time for a black-holed peer.
// ────────────────────────────────────────────────────────────────────────

#[test]
fn high3_http_get_bogus_address_returns_err_in_bounded_time() {
    // Pick an OS-assigned port, then drop the listener. No one is
    // listening on it. Connecting should fail fast (ECONNREFUSED on
    // loopback). The key guard is that the silt subprocess exits within
    // the 10s timeout_connect budget we set — not that it hangs forever.
    let port = unbound_port();
    let src = format!(
        r#"
import http
import url
fn main() {{
  match url.parse("http://127.0.0.1:{port}/") {{
    Ok(u) -> match http.get(u) {{
      Ok(_) -> println("unexpected-ok")
      Err(_) -> println("expected-err")
    }}
    Err(e) -> println("not a URL: {{e}}")
  }}
}}
"#
    );
    let tmp = tmp_silt_file("high3_bogus_addr", &src);

    let start = Instant::now();
    let output = Command::new(silt_bin())
        .arg("run")
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn silt");
    let elapsed = start.elapsed();
    let _ = std::fs::remove_file(&tmp);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Must return Err (not hang) in far less than the 60s global cap.
    assert!(
        elapsed < Duration::from_secs(15),
        "http.get took {elapsed:?} against unreachable peer — timeouts not applied\n\
         stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("expected-err"),
        "expected http.get to return Err(_); got\nstdout: {stdout}\nstderr: {stderr}"
    );
}

// ────────────────────────────────────────────────────────────────────────
// MED-1: 500 response body does not leak VmError contents.
// ────────────────────────────────────────────────────────────────────────

#[test]
fn med1_handler_error_does_not_leak_vm_error_details() {
    // Handler calls panic("secret-internal-info") inside a
    // named helper so VmError carries both a distinctive message AND a
    // call stack. We assert:
    //   - response body is generic ("Internal Server Error"),
    //   - response body does NOT contain "secret-internal-info",
    //     "call stack", or "at line",
    //   - silt stderr DOES contain the VmError detail (so ops can
    //     debug — the info isn't silently swallowed).
    let port_file = PortFile::new();
    let port_path = port_file.path();
    let src = format!(
        r#"
import bytes
import http
import io
import tcp

-- Listen on a port the system chooses, and tell the test which.
fn bound(port_file) {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  when let Ok(_) = io.write_file(port_file, "{{tcp.local_port(listener)}}\n") else {{
    panic("cannot write the port")
  }}
  listener
}}

fn private_helper() {{
  panic("secret-internal-info")
}}

fn main() {{
  http.serve(bound("{port_path}")) {{ _req ->
    private_helper()
    http.Response {{ status: 200, body: bytes.from_string("never"), headers: #{{}} }}
  }}
}}
"#
    );
    let tmp = tmp_silt_file("med1_info_leak", &src);
    let child = spawn_silt(&tmp);

    let port = port_file.wait();

    // Poke the server; read whatever 500 it returns.
    let mut sock = connect_with_retry(port);
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
    sock.write_all(
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .expect("write");
    let mut resp = Vec::new();
    let _ = sock.read_to_end(&mut resp);
    let resp_str = String::from_utf8_lossy(&resp).to_string();

    // Give the server a moment to flush stderr before we kill it.
    std::thread::sleep(Duration::from_millis(200));

    let (_stdout, stderr) = shutdown(child);
    let _ = std::fs::remove_file(&tmp);

    // Response must be 500 and must NOT leak VmError internals.
    assert!(
        resp_str.starts_with("HTTP/1.1 500") || resp_str.contains(" 500 "),
        "expected 500 status; got:\n{resp_str}"
    );
    assert!(
        resp_str.contains("Internal Server Error"),
        "expected generic 500 body; got:\n{resp_str}"
    );
    for leak in &["secret-internal-info", "call stack", "at line", "VM error"] {
        assert!(
            !resp_str.contains(leak),
            "response leaks {leak:?} to client; full response:\n{resp_str}"
        );
    }

    // Operator-side logging must still contain the details. The Display
    // impl of VmError starts with "VM error:" and includes the message.
    assert!(
        stderr.contains("secret-internal-info"),
        "expected VmError detail on stderr for operator debugging; got stderr:\n{stderr}"
    );
}

// ────────────────────────────────────────────────────────────────────────
// Long poll: handlers are tasks. A handler that waits holds no thread.
// ────────────────────────────────────────────────────────────────────────

/// 20 requests wait in their handlers for a value on a channel, far
/// more than the I/O pool has threads. Each `/post` then releases one
/// of them, and every waiter gets its answer.
#[test]
fn long_poll_handlers_wait_without_holding_a_thread() {
    const WAITERS: usize = 20;
    let port_file = PortFile::new();
    let port_path = port_file.path();
    let src = format!(
        r#"
import bytes
import channel
import http
import url
import io
import tcp

-- Listen on a port the system chooses, and tell the test which.
fn bound(port_file) {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  when let Ok(_) = io.write_file(port_file, "{{tcp.local_port(listener)}}\n") else {{
    panic("cannot write the port")
  }}
  listener
}}
fn main() {{
  let mailbox = channel.new(0)
  http.serve(bound("{port_path}")) {{ req ->
    match url.path(req.url) {{
      "/wait" -> match channel.receive(mailbox) {{
        Some(text) -> http.Response {{ status: 200, body: bytes.from_string(text), headers: #{{}} }}
        None -> http.Response {{ status: 500, body: bytes.from_string("closed"), headers: #{{}} }}
      }}
      _ -> {{
        channel.send(mailbox, "released")
        http.Response {{ status: 200, body: bytes.from_string("posted"), headers: #{{}} }}
      }}
    }}
  }}
}}
"#
    );
    let tmp = tmp_silt_file("long_poll", &src);
    let child = spawn_silt(&tmp);
    let port = port_file.wait();

    let request = |path: &str| {
        let mut conn = connect_with_retry(port);
        conn.set_read_timeout(Some(Duration::from_secs(20))).ok();
        conn.write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("request write");
        conn
    };
    let answer = |mut conn: TcpStream| {
        let mut buf = Vec::new();
        let _ = conn.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    };

    let waiters: Vec<TcpStream> = (0..WAITERS).map(|_| request("/wait")).collect();
    // Every `/post` is answered when a waiter has taken its value, so
    // the posts get through while all the waiters are still parked.
    let posted: Vec<String> = (0..WAITERS).map(|_| answer(request("/post"))).collect();
    let released: Vec<String> = waiters.into_iter().map(answer).collect();

    let (_stdout, stderr) = shutdown(child);
    let _ = std::fs::remove_file(&tmp);

    for (i, resp) in posted.iter().enumerate() {
        assert!(resp.ends_with("posted"), "post {i}: {resp:?}\n{stderr}");
    }
    for (i, resp) in released.iter().enumerate() {
        assert!(resp.ends_with("released"), "waiter {i}: {resp:?}\n{stderr}");
    }
}

/// Under load: 168 long polls at once against a server that runs at
/// most 128 handlers. 128 wait in their handlers (tasks: none holds a
/// thread), the 40 over the cap are turned away with 503 at once, and
/// when the mailbox is closed every waiter gets its answer.
#[test]
fn the_handler_cap_turns_away_what_is_over_it_and_the_waiters_get_their_answers() {
    const CAP: usize = 128;
    const OVER: usize = 40;
    let port_file = PortFile::new();
    let port_path = port_file.path();
    let control_file = PortFile::new();
    let control_path = control_file.path();
    let src = format!(
        r#"
import bytes
import channel
import http
import io
import task
import tcp

-- Listen on a port the system chooses, and tell the test which.
fn bound(port_file) {{
  when let Ok(listener) = tcp.listen("127.0.0.1:0") else {{ panic("cannot listen") }}
  when let Ok(_) = io.write_file(port_file, "{{tcp.local_port(listener)}}\n") else {{
    panic("cannot write the port")
  }}
  listener
}}

fn main() {{
  let mailbox = channel.new(0)
  -- A second server, with handlers of its own, to end the wait: the
  -- first one is at its cap and would turn the request away.
  let control = {{ ->
    http.serve(bound("{control_path}")) {{ _req ->
      channel.close(mailbox)
      http.Response {{ status: 200, body: bytes.from_string("closed"), headers: #{{}} }}
    }}
  }}
  task.background([control]) {{ ->
    http.serve(bound("{port_path}")) {{ _req ->
      let _ = channel.receive(mailbox)
      http.Response {{ status: 200, body: bytes.from_string("released"), headers: #{{}} }}
    }}
  }}
}}
"#
    );
    let tmp = tmp_silt_file("handler_cap", &src);
    let child = spawn_silt(&tmp);
    let port = port_file.wait();
    let control = control_file.wait();

    let request = |port: u16| {
        let mut conn = connect_with_retry(port);
        conn.set_read_timeout(Some(Duration::from_secs(60))).ok();
        conn.write_all(
            format!("GET /wait HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("request write");
        conn
    };
    let answer = |mut conn: TcpStream| {
        let mut buf = Vec::new();
        let _ = conn.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    };

    let polls: Vec<TcpStream> = (0..CAP + OVER).map(|_| request(port)).collect();
    // Each on a thread of its own: those over the cap answer at once,
    // the others when the mailbox is closed.
    let answers: Vec<std::thread::JoinHandle<String>> = polls
        .into_iter()
        .map(|conn| std::thread::spawn(move || answer(conn)))
        .collect();
    // The 40 refusals show that 128 handlers are in their wait.
    let mut waiting = Vec::new();
    let mut turned_away = Vec::new();
    let limit = Instant::now() + Duration::from_secs(30);
    let mut pending = answers;
    while turned_away.len() < OVER && Instant::now() < limit {
        let (done, rest): (Vec<_>, Vec<_>) = pending.into_iter().partition(|h| h.is_finished());
        turned_away.extend(done.into_iter().map(|h| h.join().expect("answer")));
        pending = rest;
        std::thread::sleep(Duration::from_millis(10));
    }
    waiting.append(&mut pending);
    assert_eq!(turned_away.len(), OVER, "refusals while the cap is reached");
    assert_eq!(waiting.len(), CAP);

    let closed = answer(request(control));
    let released: Vec<String> = waiting
        .into_iter()
        .map(|h| h.join().expect("answer"))
        .collect();

    let (_stdout, stderr) = shutdown(child);
    let _ = std::fs::remove_file(&tmp);

    assert!(closed.ends_with("closed"), "{closed:?}\n{stderr}");
    for (i, resp) in turned_away.iter().enumerate() {
        assert!(
            resp.starts_with("HTTP/1.1 503"),
            "over the cap {i}: {resp:?}\n{stderr}"
        );
    }
    for (i, resp) in released.iter().enumerate() {
        assert!(resp.ends_with("released"), "waiter {i}: {resp:?}\n{stderr}");
    }
}
