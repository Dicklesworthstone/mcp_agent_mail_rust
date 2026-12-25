//! GH#184 e2e regression: a non-`/mcp` request (e.g. the `/mail` web UI, or a
//! bogus 404 path) must never wedge the MCP surface.
//!
//! On v0.3.20 a single unauthenticated `GET /mail` against a live
//! `am serve-http` permanently starved the whole HTTP runtime — accept loop,
//! timers, and every `/mcp` request — until the process was restarted. The
//! mail UI's synchronous DB work (per-request pool bootstrap on the live
//! database) ran inline on the async workers and could block indefinitely
//! while holding the global pool-registry write lock.
//!
//! This test drives the reported sequence end-to-end against a real spawned
//! `am serve-http` process:
//!   1. baseline `POST /mcp` answers,
//!   2. `GET /mail` (and a bogus 404 path) are issued,
//!   3. `POST /mcp` must still answer — including WHILE a `/mail` request is
//!      in flight — and the `/mail` request itself must complete.

#![forbid(unsafe_code)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Bind an ephemeral port, remember it, and release it for the server to use.
/// Racy in principle, but retried by the caller.
fn pick_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .expect("pick a free port")
}

/// Issue one HTTP/1.1 request with `Connection: close` and read to EOF.
///
/// Returns `Some(status)` when a status line was received within `deadline`,
/// `None` on connect failure, timeout, or a malformed response. A `None` from
/// a request that should have been answered is exactly the GH#184 wedge.
fn http_status(port: u16, request_head: &str, body: &str, deadline: Duration) -> Option<u16> {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).ok()?;
    stream.set_read_timeout(Some(deadline)).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let request = format!(
        "{request_head}Host: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;

    let start = Instant::now();
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                // The status line is all we need; stop early once present.
                if buf.contains(&b'\n') {
                    break;
                }
            }
            Err(_) => break,
        }
        if start.elapsed() > deadline {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status_line = text.lines().next()?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next()?;
    if !proto.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn post_mcp_status(port: u16, token: &str, deadline: Duration) -> Option<u16> {
    http_status(
        port,
        &format!(
            "POST /mcp HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\n"
        ),
        "{}",
        deadline,
    )
}

fn get_status(port: u16, token: &str, path: &str, deadline: Duration) -> Option<u16> {
    http_status(
        port,
        &format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n"),
        "",
        deadline,
    )
}

fn isolated_command(am_bin: &Path, work: &Path) -> std::io::Result<Command> {
    for leaf in ["home/.config", "home/.cache", "home/.local/share", "tmp"] {
        std::fs::create_dir_all(work.join(leaf))?;
    }
    let mut command = Command::new(am_bin);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", work.join("home"))
        .env("XDG_CONFIG_HOME", work.join("home/.config"))
        .env("XDG_CACHE_HOME", work.join("home/.cache"))
        .env("XDG_DATA_HOME", work.join("home/.local/share"))
        .env("TMPDIR", work.join("tmp"))
        .env("AM_INTERFACE_MODE", "cli")
        .env("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")
        .current_dir(work);
    Ok(command)
}

fn spawn_server(am_bin: &Path, work: &Path, port: u16, token: &str) -> std::io::Result<Child> {
    let db_path = work.join("storage.sqlite3");
    let storage_root = work.join("archive");
    std::fs::create_dir_all(&storage_root)?;
    let log = std::fs::File::create(work.join(format!("server-{port}.log")))?;
    isolated_command(am_bin, work)?
        .args(["serve-http", "--no-tui"])
        .current_dir(work)
        // Authenticate the test requests so GET /mail reaches the blocking UI
        // dispatch under test instead of passing through a fast 401 guard.
        .env("HTTP_BEARER_TOKEN", token)
        .env_remove("HTTP_JWT_ENABLED")
        .env("DATABASE_URL", format!("sqlite:///{}", db_path.display()))
        .env("STORAGE_ROOT", &storage_root)
        .env("HTTP_HOST", "127.0.0.1")
        .env("HTTP_PORT", port.to_string())
        .env("HTTP_PATH", "/mcp/")
        .env("TUI_ENABLED", "false")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Build interleaved recipient histories offline. Both the cursors and the
/// expected message IDs come from the ledger populated by the insert trigger.
fn seed_poll_histories(
    work: &Path,
    agents: &[&str],
    events_per_agent: usize,
) -> Vec<Vec<(i64, i64)>> {
    use mcp_agent_mail_db::{CanonicalDbConn, schema};
    use sqlmodel_core::Value;

    let path = work.join("storage.sqlite3");
    let conn = CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
    let cx = asupersync::Cx::for_testing();
    let rt = asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .unwrap();
    rt.block_on(schema::migrate_to_latest_base(&cx, &conn))
        .into_result()
        .unwrap();
    conn.execute_raw(
        "BEGIN;
         INSERT INTO projects (id, slug, human_key, created_at)
         VALUES (1, 'polling', '/polling', unixepoch()*1000000);
         INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
         VALUES (1, 1, 'RedFox', 'test', 'test', unixepoch()*1000000, unixepoch()*1000000);",
    )
    .unwrap();
    for name in agents {
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, ?, 'test', 'test', unixepoch()*1000000, unixepoch()*1000000)",
            &[Value::Text((*name).to_owned())],
        )
        .unwrap();
    }
    // Each message is private to one recipient. Offset message IDs so a
    // client that confuses a message ID for a delivery cursor fails.
    conn.execute_raw(&format!(
        "WITH RECURSIVE numbers(n) AS (
             VALUES(0) UNION ALL SELECT n+1 FROM numbers WHERE n+1 < {messages}
         )
         INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
         SELECT 100001+n, 1, 1, 'poll ' || n, 'body', unixepoch()*1000000+n FROM numbers;
         INSERT INTO message_recipients (message_id, agent_id, kind)
         SELECT id, 2 + ((id-100001) % {count}), 'to' FROM messages ORDER BY id;
         COMMIT;",
        count = agents.len(),
        messages = agents.len() * events_per_agent,
    ))
    .unwrap();
    agents
        .iter()
        .map(|name| {
            let rows = conn
                .query_sync(
                    "SELECT e.seq, e.message_id FROM inbox_delivery_events e
                     JOIN agents a ON a.id=e.agent_id WHERE a.name=? ORDER BY e.seq",
                    &[Value::Text((*name).to_owned())],
                )
                .unwrap();
            assert_eq!(rows.len(), events_per_agent, "{name} seeded history");
            rows.iter()
                .map(|row| {
                    (
                        row.get_named("seq").unwrap(),
                        row.get_named("message_id").unwrap(),
                    )
                })
                .collect()
        })
        .collect()
}

const POLL_LIMIT: usize = 100;

/// GH#424. Let the real CLI finish negotiating the route, then hold only
/// the tool response. A timed-out poll must not send the cursor a second
/// time on the alternate route. A longer deadline must get the same page.
#[test]
fn inbox_events_waits_for_one_poll_with_the_selected_deadline() {
    use std::io::{BufRead as _, BufReader};

    let am = Path::new(env!("CARGO_BIN_EXE_am"));
    for (path, timeout, delay_ms, success) in
        [("/mcp/", "1", 1800, false), ("/api/", "8", 3500, true)]
    {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut child = ChildGuard(
            isolated_command(am, dir.path())
                .unwrap()
                .env("HTTP_PATH", path)
                .args(["inbox-events", "--json", "--host", "127.0.0.1"])
                .args(["--port", &port.to_string(), "--project", "polling"])
                .args(["--agent", "BlueLake", "--after", "42"])
                .args(["--timeout-seconds", timeout])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        for method in ["ping", "tools/call"] {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "missing {method}");
                        assert!(child.0.try_wait().unwrap().is_none(), "CLI exited early");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, format!("POST {path} HTTP/1.1\r\n"));
            let mut length = None;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], method);
            let result = if method == "ping" {
                serde_json::json!({})
            } else {
                assert_eq!(request["params"]["name"], "fetch_inbox_events");
                assert_eq!(request["params"]["arguments"]["after"], 42);
                std::thread::sleep(Duration::from_millis(delay_ms));
                let page = serde_json::json!({
                    "events": [], "next_cursor": 43, "tail_cursor": 43, "has_more": false
                });
                serde_json::json!({"content":[{"type":"text", "text":page.to_string()}]})
            };
            let reply = serde_json::json!({
                "jsonrpc":"2.0", "id":request["id"], "result":result
            })
            .to_string();
            let sent = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            if method == "ping" || success {
                sent.unwrap();
            }
        }
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "poll hung");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let response: serde_json::Value =
            serde_json::from_reader(child.0.stdout.take().unwrap()).unwrap();
        assert_eq!(status.success(), success, "{response}");
        if success {
            assert_eq!(response["next_cursor"], 43);
        } else {
            assert_eq!(response["code"], "inbox_events_unavailable");
            assert!(response["message"].as_str().unwrap().contains("timed out"));
            assert!(response.get("next_cursor").is_none());
        }
    }
}

fn run_poll(
    mut command: Command,
    stdout: &Path,
    stderr: &Path,
    actor: &str,
    after: i64,
) -> serde_json::Value {
    let mut child = ChildGuard(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "{actor} after {after}: CLI hung");
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = std::fs::read_to_string(stdout).unwrap();
    assert!(
        status.success(),
        "{actor} after {after}: {output} {}",
        std::fs::read_to_string(stderr).unwrap()
    );
    serde_json::from_str(&output)
        .unwrap_or_else(|error| panic!("{actor} after {after}: {error}: {output}"))
}

fn assert_poll_page(
    page: &serde_json::Value,
    actor: &str,
    after: i64,
    history: &[(i64, i64)],
) -> i64 {
    let start = history.partition_point(|&(seq, _)| seq <= after);
    let end = (start + POLL_LIMIT).min(history.len());
    let expected = &history[start..end];
    let actual: Vec<_> = page["events"]
        .as_array()
        .unwrap_or_else(|| panic!("{actor} after {after}: {page}"))
        .iter()
        .map(|event| {
            (
                event["cursor"].as_i64().unwrap(),
                event["message_id"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(actual, expected, "{actor} after {after}");
    assert_eq!(page["has_more"], end < history.len(), "{actor}");
    assert_eq!(page["oldest_available_cursor"], history[0].0, "{actor}");
    assert_eq!(page["tail_cursor"], history.last().unwrap().0, "{actor}");
    let next = page["next_cursor"].as_i64().unwrap();
    assert_eq!(
        next,
        expected.last().map_or(after, |&(seq, _)| seq),
        "{actor}"
    );
    next
}

/// Regression for `mcp_agent_mail#286`: synchronized monitors exhausted the CLI response
/// deadline. Exercise the normal HTTP path, with its own deadline and no retries.
#[test]
fn concurrent_inbox_event_polls_resume_each_recipients_cursor() {
    check_concurrent_polls(1024);
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "run with --release for the 67,100-delivery HTTP load regression"
)]
fn concurrent_inbox_event_polls_at_reported_delivery_volume() {
    check_concurrent_polls(6100);
}

fn check_concurrent_polls(events_per_agent: usize) {
    const AGENTS: [&str; 11] = [
        "BlueLake",
        "GreenPeak",
        "GoldHawk",
        "SilverWolf",
        "BlackStone",
        "WhitePine",
        "PinkHill",
        "PurpleFox",
        "OrangeCat",
        "YellowBird",
        "GrayBear",
    ];
    let am = Path::new(env!("CARGO_BIN_EXE_am"));
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path();
    let histories = seed_poll_histories(work, &AGENTS, events_per_agent);
    let token = mcp_agent_mail_core::setup::generate_token().unwrap();
    let (_server, port) =
        spawn_database_ready_server(am, work, &token, Duration::from_secs(120)).unwrap();
    let poll = |cursors: &[i64]| {
        // Prepare every command before starting a worker. The barrier releases
        // immediately before spawn, and setup errors cannot strand other workers.
        let commands: Vec<_> = cursors
            .iter()
            .enumerate()
            .map(|(index, &after)| {
                let actor = AGENTS[index];
                let stdout = work.join(format!("{actor}.json"));
                let stderr = work.join(format!("{actor}.stderr"));
                let mut command = isolated_command(am, work).unwrap();
                command
                    .env("HTTP_BEARER_TOKEN", &token)
                    .args(["inbox-events", "--json", "--host", "127.0.0.1"])
                    .args(["--port", &port.to_string(), "--project", "polling"])
                    .args(["--agent", actor, "--after", &after.to_string()])
                    .args(["--limit", &POLL_LIMIT.to_string()])
                    .stdin(Stdio::null())
                    .stdout(std::fs::File::create(&stdout).unwrap())
                    .stderr(std::fs::File::create(&stderr).unwrap());
                (command, stdout, stderr, actor, after, &histories[index])
            })
            .collect();
        let barrier = std::sync::Barrier::new(cursors.len());
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for (command, stdout, stderr, actor, after, history) in commands {
                let barrier = &barrier;
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    let page = run_poll(command, &stdout, &stderr, actor, after);
                    assert_poll_page(&page, actor, after, history)
                }));
            }
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        })
    };

    let after: Vec<_> = histories
        .iter()
        .enumerate()
        .map(|(index, events)| {
            let behind = [0, 550, 1][index % 3];
            events[events.len() - 1 - behind].0
        })
        .collect();
    let four = poll(&after[..4]);
    let eleven = poll(&after);
    assert_eq!(
        four,
        eleven[..4],
        "replaying a poll must give the same continuation"
    );
    poll(&eleven);
}

fn spawn_database_ready_server(
    am_bin: &Path,
    work: &Path,
    token: &str,
    readiness_timeout: Duration,
) -> Result<(ChildGuard, u16), String> {
    let mut failures = Vec::new();
    for _attempt in 0..3 {
        let port = pick_free_port();
        let mut guard = ChildGuard(
            spawn_server(am_bin, work, port, token)
                .map_err(|error| format!("spawn private server: {error}"))?,
        );
        let deadline = Instant::now() + readiness_timeout;
        while Instant::now() < deadline
            && guard
                .0
                .try_wait()
                .map_err(|error| format!("inspect private server: {error}"))?
                .is_none()
        {
            if get_status(port, token, "/health", Duration::from_secs(2)) == Some(200) {
                return Ok((guard, port));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(guard);
        failures.push(
            std::fs::read_to_string(work.join(format!("server-{port}.log")))
                .map_err(|error| format!("read private server log: {error}"))?,
        );
    }
    Err(format!("private server must become ready: {failures:?}"))
}

/// Call one MCP tool over HTTP and return the decoded text payload.
#[cfg(unix)]
fn call_tool(
    port: u16,
    token: &str,
    name: &str,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    })
    .to_string();
    let mut raw = Vec::new();
    TcpStream::connect(("127.0.0.1", port))
        .and_then(|mut stream| {
            stream.set_read_timeout(Some(Duration::from_secs(60)))?;
            write!(
                stream,
                "POST /mcp/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
                 Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
                 Accept: application/json\r\nConnection: close\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
            stream.read_to_end(&mut raw)
        })
        .map_err(|error| format!("{name}: {error}"))?;
    let text = String::from_utf8_lossy(&raw);
    let json = text
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| body.find('{').map(|start| &body[start..]))
        .ok_or_else(|| format!("{name} returned no JSON body: {text}"))?;
    // A chunked body leaves its terminator after the document.
    let reply: serde_json::Value = serde_json::Deserializer::from_str(json)
        .into_iter()
        .next()
        .and_then(Result::ok)
        .ok_or_else(|| format!("{name} returned malformed JSON: {text}"))?;
    if reply.get("error").is_some() || reply["result"]["isError"] == true {
        return Err(format!("{name} failed: {reply}"));
    }
    reply["result"]["content"][0]["text"]
        .as_str()
        .and_then(|payload| serde_json::from_str(payload).ok())
        .ok_or_else(|| format!("{name} returned no JSON payload: {reply}"))
}

/// Ask a server to stop the way its supervisor does, and require a clean exit
/// and a log without the engine's line about unused WAL-FEC (br-kp1in.26).
#[cfg(unix)]
fn stop_cleanly(mut guard: ChildGuard, stage: &str, log: &Path) {
    let pid = nix::unistd::Pid::from_raw(i32::try_from(guard.0.id()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal own server");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = guard.0.try_wait().expect("inspect own server") {
            let log = std::fs::read_to_string(log).expect("read own server log");
            assert!(
                status.success(),
                "{stage}: server exited with {status}\n{log}"
            );
            assert!(!log.is_empty(), "{stage}: the server logged nothing");
            assert!(
                !log.contains("WAL-FEC requires a caller-owned"),
                "{stage}: {log}"
            );
            return;
        }
        assert!(Instant::now() < deadline, "{stage}: server ignored SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A Python-era mailbox whose rows are still only in the source WAL. The
/// returned connection keeps them there while the import runs.
#[cfg(unix)]
fn seed_live_python_mailbox(path: &Path) -> mcp_agent_mail_db::CanonicalDbConn {
    let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
    conn.query_sync("PRAGMA journal_mode=WAL", &[]).unwrap();
    conn.execute_raw(
        "CREATE TABLE projects(id INTEGER PRIMARY KEY, slug VARCHAR(255) UNIQUE NOT NULL,
             human_key VARCHAR(255) NOT NULL, created_at DATETIME NOT NULL);
         CREATE TABLE agents(id INTEGER PRIMARY KEY,
             project_id INTEGER NOT NULL REFERENCES projects(id), name VARCHAR(128) NOT NULL,
             program VARCHAR(128) NOT NULL, model VARCHAR(128) NOT NULL,
             task_description VARCHAR(2048) NOT NULL DEFAULT '', inception_ts DATETIME NOT NULL,
             last_active_ts DATETIME NOT NULL,
             attachments_policy VARCHAR(16) NOT NULL DEFAULT 'auto',
             contact_policy VARCHAR(16) NOT NULL DEFAULT 'auto',
             retired_at DATETIME DEFAULT NULL,
             CONSTRAINT uq_agent_project_name UNIQUE(project_id, name));
         CREATE TABLE messages(id INTEGER PRIMARY KEY,
             project_id INTEGER NOT NULL REFERENCES projects(id),
             sender_id INTEGER NOT NULL REFERENCES agents(id), thread_id VARCHAR(128),
             reply_to INTEGER REFERENCES messages(id), topic VARCHAR(64),
             subject VARCHAR(512) NOT NULL, body_md TEXT NOT NULL,
             importance VARCHAR(16) NOT NULL DEFAULT 'normal',
             ack_required BOOLEAN NOT NULL DEFAULT 0, created_ts DATETIME NOT NULL,
             attachments JSON NOT NULL DEFAULT '[]');
         CREATE INDEX ix_messages_reply_to ON messages(reply_to);
         CREATE TABLE message_recipients(
             message_id INTEGER NOT NULL REFERENCES messages(id),
             agent_id INTEGER NOT NULL REFERENCES agents(id),
             kind VARCHAR(8) NOT NULL DEFAULT 'to', read_ts DATETIME, ack_ts DATETIME,
             PRIMARY KEY(message_id, agent_id));
         CREATE TABLE file_reservations(id INTEGER PRIMARY KEY,
             project_id INTEGER NOT NULL REFERENCES projects(id),
             agent_id INTEGER NOT NULL REFERENCES agents(id),
             path_pattern VARCHAR(512) NOT NULL, exclusive BOOLEAN NOT NULL DEFAULT 1,
             reason VARCHAR(512) NOT NULL DEFAULT '', created_ts DATETIME NOT NULL,
             expires_ts DATETIME NOT NULL, released_ts DATETIME);
         CREATE TABLE agent_links(id INTEGER PRIMARY KEY,
             a_project_id INTEGER NOT NULL REFERENCES projects(id),
             a_agent_id INTEGER NOT NULL REFERENCES agents(id),
             b_project_id INTEGER NOT NULL REFERENCES projects(id),
             b_agent_id INTEGER NOT NULL REFERENCES agents(id),
             status VARCHAR(16) NOT NULL DEFAULT 'pending',
             reason VARCHAR(512) NOT NULL DEFAULT '', created_ts DATETIME NOT NULL,
             updated_ts DATETIME NOT NULL, expires_ts DATETIME,
             CONSTRAINT uq_agentlink_pair UNIQUE(a_project_id, a_agent_id, b_project_id, b_agent_id));
         INSERT INTO projects VALUES(1, 'data-legacy', '/data/legacy',
             '2026-01-02 03:04:05.000000');
         INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES(1, 1, 'BlueLake', 'python', 'legacy', '2026-01-02 03:04:05.000000',
                    '2026-01-02 03:04:05.000000'),
                   (2, 1, 'RedFox', 'python', 'legacy', '2026-01-02 03:04:05.000000',
                    '2026-01-02 03:04:05.000000');
         INSERT INTO messages(id, project_id, sender_id, thread_id, subject, body_md, created_ts)
             VALUES(1, 1, 1, 'LEG-1', 'legacy one', 'body one', '2026-01-02 03:04:05.000000'),
                   (2, 1, 1, 'LEG-1', 'legacy two', 'body two', '2026-01-02 03:04:06.000000'),
                   (3, 1, 1, 'LEG-1', 'legacy three', 'body three', '2026-01-02 03:04:07.000000');
         UPDATE messages SET reply_to = 1 WHERE id = 2;
         INSERT INTO message_recipients(message_id, agent_id) VALUES(1, 2), (2, 2), (3, 2);",
    )
    .unwrap();
    let wal = std::fs::metadata(format!("{}-wal", path.display())).expect("source WAL");
    assert!(wal.len() > 0, "the rows must still be in the source WAL");
    conn
}

/// GH#268: `am legacy import` exited successfully, and the next `serve-http`
/// could not open the namespace of the database it had just published. Only
/// separate processes see that, so each stage here is its own `am`.
///
/// This guards the handoff. It does not reproduce the report, which came from
/// a Kubernetes volume: v0.3.30, the reported version, passes here as well.
#[cfg(unix)]
#[test]
fn legacy_import_target_serves_mutates_and_reopens_in_later_processes() {
    let am_bin = Path::new(env!("CARGO_BIN_EXE_am"));
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path();
    let token = mcp_agent_mail_core::setup::generate_token().expect("private bearer token");
    let target = work.join("storage.sqlite3");
    std::fs::create_dir_all(work.join("legacy-archive")).unwrap();
    let source = seed_live_python_mailbox(&work.join("legacy.sqlite3"));

    let import = isolated_command(am_bin, work)
        .unwrap()
        .args(["legacy", "import", "--yes", "--json"])
        .arg("--db")
        .arg(work.join("legacy.sqlite3"))
        .arg("--storage-root")
        .arg(work.join("legacy-archive"))
        .arg("--target-db")
        .arg(&target)
        .arg("--target-storage-root")
        .arg(work.join("archive"))
        .output()
        .expect("run the importer");
    assert!(
        import.status.success(),
        "import: {}\n{}",
        String::from_utf8_lossy(&import.stdout),
        String::from_utf8_lossy(&import.stderr)
    );
    drop(source);

    // No sidecar cleanup between any two processes.
    let ready = Duration::from_secs(90);
    let (first, port) =
        spawn_database_ready_server(am_bin, work, &token, ready).expect("first serve after import");
    let project = "/data/legacy";
    call_tool(
        port,
        &token,
        "register_agent",
        &serde_json::json!({"project_key": project, "program": "test", "model": "test",
                            "name": "GreenStone"}),
    )
    .expect("first serve after import");
    let sent = call_tool(
        port,
        &token,
        "send_message",
        &serde_json::json!({"project_key": project, "sender_name": "GreenStone",
                            "to": ["GreenStone"], "subject": "after import",
                            "body_md": "written by the first server"}),
    )
    .expect("first serve after import");
    assert_eq!(sent["count"], 1, "first serve after import: {sent}");
    stop_cleanly(
        first,
        "first serve after import",
        &work.join(format!("server-{port}.log")),
    );

    let (second, port) = spawn_database_ready_server(am_bin, work, &token, ready)
        .expect("second serve after import");
    let inbox = call_tool(
        port,
        &token,
        "fetch_inbox",
        &serde_json::json!({"project_key": project, "agent_name": "GreenStone",
                            "include_bodies": true}),
    )
    .expect("second serve after import");
    let rows = inbox.as_array().expect("inbox rows");
    assert_eq!(rows.len(), 1, "second serve after import: {inbox}");
    assert_eq!(rows[0]["body_md"], "written by the first server");
    stop_cleanly(
        second,
        "second serve after import",
        &work.join(format!("server-{port}.log")),
    );

    // The original engine judges the final file, not the one that wrote it.
    let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(target.to_str().unwrap()).unwrap();
    let integrity = conn.query_sync("PRAGMA integrity_check", &[]).unwrap();
    assert_eq!(integrity.len(), 1, "integrity findings: {integrity:?}");
    assert_eq!(
        integrity[0].get_named::<String>("integrity_check").unwrap(),
        "ok"
    );
    let orphans = conn.query_sync("PRAGMA foreign_key_check", &[]).unwrap();
    assert!(orphans.is_empty(), "foreign key violations: {orphans:?}");
    for (table, expected) in [
        ("projects", 1_i64),
        ("agents", 3),
        ("messages", 4),
        ("message_recipients", 4),
    ] {
        let rows = conn
            .query_sync(&format!("SELECT COUNT(*) AS c FROM {table}"), &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("c").unwrap(), expected, "{table}");
    }
    let archived = walkdir::WalkDir::new(work.join("archive/projects/data-legacy/messages"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
        .filter(|entry| {
            std::fs::read_to_string(entry.path())
                .is_ok_and(|text| text.contains("written by the first server"))
        })
        .count();
    assert_eq!(archived, 1, "the new message must be in the Git archive");
}

/// `am migrate --force`, which the installer runs on a Python mailbox, stopped
/// at the column in which Python 0.3.5 keeps reply parents (v0.3.40, v0.3.41),
/// and left the database half-migrated. It also left a retired agent's Python
/// timestamp as text, which reads as an active agent.
#[cfg(unix)]
#[test]
fn am_migrate_brings_a_python_mailbox_over_in_place() {
    let am_bin = Path::new(env!("CARGO_BIN_EXE_am"));
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path();
    let database = work.join("storage.sqlite3");
    let python = seed_live_python_mailbox(&database);
    python
        .execute_raw("UPDATE agents SET retired_at = '2026-01-03 00:00:00.000000' WHERE id = 1")
        .unwrap();
    drop(python);

    let output = isolated_command(am_bin, work)
        .unwrap()
        .env("DATABASE_URL", format!("sqlite:///{}", database.display()))
        .env("STORAGE_ROOT", work.join("archive"))
        .args(["migrate", "--force"])
        .output()
        .expect("run am migrate");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let migrated =
        mcp_agent_mail_db::CanonicalDbConn::open_file(database.to_str().unwrap()).unwrap();
    let messages = migrated
        .query_sync(
            "SELECT group_concat(id || ':' || COALESCE(archive_metadata_json, 'unknown'), ' ') \
                 AS parents FROM messages",
            &[],
        )
        .unwrap();
    assert_eq!(
        messages[0].get_named::<String>("parents").unwrap(),
        "1:unknown 2:{\"reply_to\":1} 3:unknown"
    );
    let retired = migrated
        .query_sync(
            "SELECT group_concat(name || ':' || typeof(retired_at), ' ') AS agents FROM agents",
            &[],
        )
        .unwrap();
    assert_eq!(
        retired[0].get_named::<String>("agents").unwrap(),
        "BlueLake:integer RedFox:null"
    );
}

/// `am upgrade` said it succeeded, and the next server then opened another
/// mailbox: nothing had told it where the import was. With the Python archive
/// in its usual place it took that archive, the untouched source, for its own:
/// v0.3.41 built a second mailbox in it, and later code refused to start and
/// left recovery files there.
/// The test above names the target for the server, so it could not see this.
#[cfg(unix)]
#[test]
fn am_upgrade_leaves_later_commands_on_the_imported_mail() {
    let am_bin = Path::new(env!("CARGO_BIN_EXE_am"));
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path();
    let clone = work.join("python-clone");
    let archive = work.join("home/.mcp_agent_mail_git_mailbox_repo");
    std::fs::create_dir_all(&clone).unwrap();
    std::fs::create_dir_all(archive.join("projects/data-legacy")).unwrap();
    std::fs::write(archive.join("projects/data-legacy/project.json"), "{}\n").unwrap();
    std::fs::write(
        clone.join(".env"),
        "DATABASE_URL=sqlite+aiosqlite:///./storage.sqlite3\nHTTP_PATH=/api/\n",
    )
    .unwrap();
    let source = seed_live_python_mailbox(&clone.join("storage.sqlite3"));
    // No server runs on this port, so nothing here can reach a real one.
    let port = pick_free_port().to_string();
    let am = |arguments: &[&str]| {
        let output = isolated_command(am_bin, work)
            .unwrap()
            .env("HTTP_PORT", &port)
            .args(arguments)
            .output()
            .expect("run am");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_str::<serde_json::Value>(&stdout)
            .unwrap_or_else(|error| panic!("{arguments:?} must print only JSON: {error}\n{stdout}"))
    };
    let clone_text = clone.to_str().unwrap();

    let upgraded = am(&["upgrade", "--yes", "--json", "--search-root", clone_text]);
    let receipt = &upgraded["import_receipt"];
    assert_eq!(receipt["outcome"], "succeeded", "{upgraded}");
    assert_eq!(receipt["selected_for_server"], true, "{upgraded}");

    let inbox = am(&[
        "mail",
        "inbox",
        "-p",
        "/data/legacy",
        "-a",
        "RedFox",
        "--json",
    ])
    .to_string();
    for subject in ["legacy one", "legacy two", "legacy three"] {
        assert!(inbox.contains(subject), "{subject} is missing: {inbox}");
    }
    assert!(
        !archive.join("storage.sqlite3").exists(),
        "the Python archive is the untouched source"
    );

    let status = am(&["legacy", "status", "--json", "--search-root", clone_text]);
    assert_eq!(status["receipt_count"], 1, "{status}");
    assert_eq!(
        status["latest_receipt"]["target_db"], receipt["target_db"],
        "{status}"
    );
    drop(source);
}

/// GH#184: the full reported wedge sequence, against a real server process.
#[test]
fn non_mcp_requests_do_not_wedge_the_mcp_surface() {
    let am_bin = Path::new(env!("CARGO_BIN_EXE_am"));
    let dir = tempfile::tempdir().expect("tempdir");
    let token = mcp_agent_mail_core::setup::generate_token().expect("private bearer token");

    // Spawn the server, retrying the port pick a few times in case of races.
    let mut spawned = None;
    for _attempt in 0..3 {
        let port = pick_free_port();
        let child = spawn_server(am_bin, dir.path(), port, &token).expect("spawn am serve-http");
        let mut guard = ChildGuard(child);

        // Wait for the listener (bind fast path answers /healthz early).
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut ready = false;
        while Instant::now() < deadline {
            if get_status(port, &token, "/healthz", Duration::from_secs(2)) == Some(200) {
                ready = true;
                break;
            }
            // Bail out early if the process already died (port collision).
            if let Ok(Some(_)) = guard.0.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if ready {
            spawned = Some((guard, port));
            break;
        }
    }
    let (guard, port) = spawned.expect("server did not become ready on any attempted port");

    // 1. Baseline: /mcp answers (authenticated empty JSON body → fast 4xx).
    let rejected_token = mcp_agent_mail_core::setup::generate_token().expect("other fixture token");
    assert_ne!(token, rejected_token);
    assert_eq!(
        post_mcp_status(port, &rejected_token, Duration::from_secs(30)),
        Some(401),
        "another fixture's bearer token must be rejected"
    );
    let baseline = post_mcp_status(port, &token, Duration::from_secs(30))
        .expect("baseline POST /mcp must answer before any /mail traffic");
    assert!(
        (400..500).contains(&baseline),
        "unexpected baseline /mcp status {baseline}"
    );

    // 2. Fire GET /mail and, WHILE it is potentially still in flight, demand
    //    that /mcp keeps answering. Pre-fix, the /mail request could occupy an
    //    async worker in a blocking pool bootstrap while holding the global
    //    pool-registry lock — starving every other request until restart.
    let mail_token = token.clone();
    let mail_thread =
        std::thread::spawn(move || get_status(port, &mail_token, "/mail", Duration::from_secs(90)));
    std::thread::sleep(Duration::from_millis(200));

    for attempt in 1..=3 {
        let status = post_mcp_status(port, &token, Duration::from_secs(30)).unwrap_or_else(|| {
            panic!("POST /mcp attempt {attempt} received no response while GET /mail in flight — GH#184 wedge")
        });
        assert!(
            (400..500).contains(&status),
            "unexpected /mcp status {status} on attempt {attempt}"
        );
    }

    // 3. The authenticated /mail request itself must complete (200 HTML or a
    //    bounded 503 timeout, but never a hang).
    let mail_status = mail_thread
        .join()
        .expect("mail thread panicked")
        .expect("GET /mail received no response at all — GH#184 wedge");
    assert!(
        matches!(mail_status, 200 | 503),
        "authenticated GET /mail did not reach the UI dispatch: status {mail_status}"
    );

    // 4. A bogus 404 path (the other reported trigger) must not wedge either.
    let bogus = get_status(
        port,
        &token,
        "/definitely-not-a-route",
        Duration::from_secs(30),
    )
    .expect("GET on a bogus path received no response — GH#184 wedge");
    assert_eq!(bogus, 404, "unexpected bogus-path status {bogus}");

    // 5. And /mcp still answers afterwards (the reporter's step 3/4).
    for attempt in 1..=2 {
        let status = post_mcp_status(port, &token, Duration::from_secs(30)).unwrap_or_else(|| {
            panic!(
                "POST /mcp attempt {attempt} after /mail+404 received no response — GH#184 wedge"
            )
        });
        assert!(
            (400..500).contains(&status),
            "unexpected post-mail /mcp status {status}"
        );
    }

    drop(guard);
}

#[test]
fn seeded_bench_uses_its_private_database_with_an_inherited_server_endpoint() {
    let am_bin = Path::new(env!("CARGO_BIN_EXE_am"));
    let served = tempfile::tempdir().expect("served mailbox");
    let benchmark = tempfile::tempdir().expect("benchmark workspace");
    let token = mcp_agent_mail_core::setup::generate_token().expect("private bearer token");
    let (_server, port) =
        spawn_database_ready_server(am_bin, served.path(), &token, Duration::from_secs(45))
            .expect("private server must become ready");
    let fixture = benchmark.path().join("fixture");
    let endpoint = format!("http://127.0.0.1:{port}/mcp/");
    let command = || {
        let mut command = isolated_command(am_bin, benchmark.path()).unwrap();
        command
            .env(
                "DATABASE_URL",
                format!(
                    "sqlite:///{}",
                    benchmark.path().join("unused.sqlite3").display()
                ),
            )
            .env("STORAGE_ROOT", served.path().join("archive"))
            .env("HTTP_HOST", "127.0.0.1")
            .env("HTTP_PORT", port.to_string())
            .env("HTTP_PATH", "/mcp/")
            .env("HTTP_BEARER_TOKEN", &token)
            .env("AGENT_MAIL_URL", &endpoint)
            .env("AM_BENCH_WORKSPACE", &fixture);
        command
    };

    // Both inherited settings belong to the other daemon. Parent seeding must
    // avoid its archive owner lock; children must avoid its project lookup.
    let other_mailbox = command()
        .args(["agents", "list", "--project", "/tmp/bench", "--json"])
        .output()
        .unwrap();
    let other_error = String::from_utf8_lossy(&other_mailbox.stderr);
    assert!(!other_mailbox.status.success());
    assert!(other_error.contains("via server failed"), "{other_error}");
    assert!(other_error.contains("NOT_FOUND"), "{other_error}");

    let output = command()
        .args([
            "bench",
            "--filter",
            "agents_list",
            "--warmup",
            "1",
            "--runs",
            "3",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "seeded benchmark must use its own fixture: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["seed_report"]["inserted_agents"], 2);
    assert_eq!(report["seed_report"]["inserted_messages"], 60);
    assert_eq!(report["seeded_database_route"], "local");
    assert_eq!(report["failures"], serde_json::json!([]));
    assert_eq!(report["skipped"], serde_json::json!([]));
    assert_eq!(report["timings"]["agents_list"]["warmup_failures"], 0);
    assert_eq!(report["timings"]["agents_list"]["measurement_failures"], 0);
    assert_eq!(
        report["timings"]["agents_list"]["samples_seconds"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Independently read the fixture through the ordinary local CLI route.
    let local = command()
        .env("AGENT_MAIL_URL", "http://127.0.0.1:0/mcp/")
        .env("HTTP_PORT", "0")
        .env(
            "DATABASE_URL",
            format!("sqlite:///{}", fixture.join("bench.sqlite3").display()),
        )
        .env("STORAGE_ROOT", fixture.join("archive"))
        .args(["agents", "list", "--project", "/tmp/bench", "--json"])
        .output()
        .unwrap();
    assert!(
        local.status.success(),
        "{}",
        String::from_utf8_lossy(&local.stderr)
    );
    let agents: serde_json::Value = serde_json::from_slice(&local.stdout).unwrap();
    let mut names: Vec<_> = agents
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["BlueLake", "RedFox"]);

    let count = command()
        .env("AGENT_MAIL_URL", "http://127.0.0.1:0/mcp/")
        .env("HTTP_PORT", "0")
        .env(
            "DATABASE_URL",
            format!("sqlite:///{}", fixture.join("bench.sqlite3").display()),
        )
        .env("STORAGE_ROOT", fixture.join("archive"))
        .args(["mail", "count", "--project", "/tmp/bench", "--json"])
        .output()
        .unwrap();
    assert!(
        count.status.success(),
        "{}",
        String::from_utf8_lossy(&count.stderr)
    );
    let count: serde_json::Value = serde_json::from_slice(&count.stdout).unwrap();
    assert_eq!(count["count"], 60);

    let count_benchmark = command()
        .args([
            "bench",
            "--filter",
            "message_count",
            "--warmup",
            "1",
            "--runs",
            "3",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        count_benchmark.status.success(),
        "message-count benchmark: {}",
        String::from_utf8_lossy(&count_benchmark.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&count_benchmark.stdout).unwrap();
    assert_eq!(report["failures"], serde_json::json!([]));
    assert_eq!(report["skipped"], serde_json::json!([]));
    assert_eq!(report["seeded_database_route"], "local");
    assert_eq!(report["timings"]["message_count"]["warmup_failures"], 0);
    assert_eq!(
        report["timings"]["message_count"]["measurement_failures"],
        0
    );
    assert_eq!(
        report["timings"]["message_count"]["samples_seconds"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}
