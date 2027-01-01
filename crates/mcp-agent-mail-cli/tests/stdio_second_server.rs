//! A second stdio server on one mailbox (br-e7qjn). A stdio server listens on
//! no port, so the free HTTP port that marks an HTTP holder stale proved
//! nothing about it, and a second `am serve-stdio` ended the answering server
//! of another client. A stdio server waiting for the mailbox also did not
//! notice its client leave. These tests run real servers on one private
//! mailbox.
#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);

struct Mailbox {
    tmp: tempfile::TempDir,
    http_port: u16,
}

impl Mailbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        for dir in [
            "storage_root",
            "repo",
            "home/.config",
            "home/.cache",
            "home/.local/share",
        ] {
            std::fs::create_dir_all(tmp.path().join(dir)).expect("create mailbox folders");
        }
        Self {
            tmp,
            http_port: unused_loopback_port(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        let home = self.path("home");
        vec![
            (
                "DATABASE_URL",
                format!("sqlite:///{}", self.path("mailbox.sqlite3").display()),
            ),
            (
                "STORAGE_ROOT",
                self.path("storage_root").display().to_string(),
            ),
            ("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1".to_string()),
            ("HOME", home.display().to_string()),
            (
                "XDG_CONFIG_HOME",
                home.join(".config").display().to_string(),
            ),
            ("XDG_CACHE_HOME", home.join(".cache").display().to_string()),
            (
                "XDG_DATA_HOME",
                home.join(".local/share").display().to_string(),
            ),
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_string()),
            ("LANG", "C.UTF-8".to_string()),
            ("LC_ALL", "C.UTF-8".to_string()),
            ("AGENT_NAME", "RusticGlen".to_string()),
            // Nothing listens on this port: the HTTP route of this mailbox is
            // free, as it is for every client configured for stdio. (A low
            // port such as 1 is not free on Linux: binding it needs root, so
            // the probe reports an error instead.)
            ("HTTP_HOST", "127.0.0.1".to_string()),
            ("HTTP_PORT", self.http_port.to_string()),
            ("HTTP_PATH", "/mcp/".to_string()),
            ("AM_ATC_ENABLED", "false".to_string()),
            ("RETENTION_REPORT_ENABLED", "false".to_string()),
            ("QUOTA_ENABLED", "false".to_string()),
            ("RUST_LOG", "error".to_string()),
        ]
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(self.env())
            .current_dir(self.path("repo"));
        command
    }
}

fn am_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_am"))
}

fn unused_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind unused loopback port");
    listener.local_addr().expect("local addr").port()
}

fn initialize_request() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "stdio-second-server", "version": "1.0"}
        }
    })
}

fn initialized_notification() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

fn has_answer(lines: &[String], id: i64) -> bool {
    lines.iter().any(|line| {
        serde_json::from_str::<Value>(line)
            .is_ok_and(|value| value.get("id") == Some(&json!(id)) && value.get("result").is_some())
    })
}

/// How a client holds its server's standard input: a pipe, as Rust and most
/// programs open one, or a Unix socket pair, as Node.js (libuv) clients do.
#[derive(Clone, Copy, Debug)]
enum Input {
    Pipe,
    Socket,
}

/// A stdio server with its standard streams held by this test, as an MCP
/// client holds them.
struct Server {
    child: Child,
    stdin: Option<Box<dyn Write + Send>>,
    stdout: Arc<Mutex<Vec<String>>>,
    stderr: Arc<Mutex<String>>,
}

impl Server {
    fn start(mailbox: &Mailbox) -> Self {
        Self::start_with(mailbox, Input::Pipe, &[])
    }

    fn start_with(mailbox: &Mailbox, input: Input, env: &[(&str, &str)]) -> Self {
        let mut command = mailbox.command(&am_bin());
        command
            .envs(env.iter().copied())
            .arg("serve-stdio")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let socket = match input {
            Input::Pipe => {
                command.stdin(Stdio::piped());
                None
            }
            Input::Socket => {
                let (ours, theirs) = UnixStream::pair().expect("socket pair");
                command.stdin(Stdio::from(OwnedFd::from(theirs)));
                Some(ours)
            }
        };
        let mut child = command.spawn().expect("start am serve-stdio");
        drop(command);
        let stdin: Option<Box<dyn Write + Send>> = match socket {
            Some(ours) => Some(Box::new(ours)),
            None => child
                .stdin
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Write + Send>),
        };
        let out = child.stdout.take().expect("server stdout");
        let err = child.stderr.take().expect("server stderr");
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stdout_sink = Arc::clone(&stdout);
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                stdout_sink.lock().expect("stdout lock").push(line);
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let mut sink = stderr_sink.lock().expect("stderr lock");
                sink.push_str(&line);
                sink.push('\n');
            }
        });
        Self {
            child,
            stdin,
            stdout,
            stderr,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("server stdin is open");
        writeln!(stdin, "{message}").expect("write to server");
        stdin.flush().expect("flush server stdin");
    }

    fn initialize(&mut self) -> bool {
        self.send(&initialize_request());
        self.send(&initialized_notification());
        self.answers(1)
    }

    /// Whether the server answers request `id` before it exits or times out.
    fn answers(&mut self, id: i64) -> bool {
        let started = Instant::now();
        while started.elapsed() < ANSWER_TIMEOUT {
            if has_answer(&self.stdout.lock().expect("stdout lock"), id) {
                return true;
            }
            if !self.running() {
                thread::sleep(Duration::from_millis(200));
                return has_answer(&self.stdout.lock().expect("stdout lock"), id);
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn exit_within(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if let Ok(Some(status)) = self.child.try_wait() {
                // Let the reader threads take the last lines.
                thread::sleep(Duration::from_millis(200));
                return Some(status);
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// End of input, as when the client goes away.
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr lock").clone()
    }

    /// Returns once the server reports that it waits for the mailbox.
    fn wait_for_the_mailbox(&mut self, input: Input) {
        let started = Instant::now();
        while !self
            .stderr()
            .contains("startup_mailbox_activity_lock_waiting")
        {
            assert!(
                self.running(),
                "{input:?}: the server exited instead of waiting for the mailbox: {}",
                self.stderr()
            );
            assert!(
                started.elapsed() < ANSWER_TIMEOUT,
                "{input:?}: the server never reported waiting for the mailbox: {}",
                self.stderr()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Holds the mailbox's activity lock, as a direct CLI writer does, so that a
/// starting server waits for it.
fn hold_mailbox(mailbox: &Mailbox) -> std::fs::File {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(mailbox.path("storage_root/.mailbox.activity.lock"))
        .expect("open the mailbox activity lock");
    fs2::FileExt::try_lock_exclusive(&lock).expect("hold the mailbox activity lock");
    lock
}

/// A server that waits at mailbox admission (not in the integrity probe) and
/// logs its startup steps on standard error.
const WAITING_SERVER: &[(&str, &str)] = &[
    ("INTEGRITY_CHECK_ON_STARTUP", "false"),
    ("LOG_LEVEL", "info"),
];

const CLIENT_LEFT: &str = "stdio client closed standard input before startup finished";

impl Drop for Server {
    fn drop(&mut self) {
        self.stdin = None;
        if self.running() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn process_exists(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn parent_of(pid: u32) -> String {
    Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

#[test]
fn a_second_stdio_server_leaves_the_serving_one_running_and_refuses() {
    let mailbox = Mailbox::new();
    let mut first = Server::start(&mailbox);
    assert!(
        first.initialize(),
        "the first server never answered: {}",
        first.stderr()
    );

    let mut second = Server::start(&mailbox);
    let Some(status) = second.exit_within(ANSWER_TIMEOUT) else {
        panic!(
            "the second server neither refused nor ended within {ANSWER_TIMEOUT:?}; first server running: {}; second stderr: {}",
            first.running(),
            second.stderr()
        );
    };
    let refusal = second.stderr();
    assert!(!status.success(), "the second server exited 0: {refusal}");
    assert!(
        refusal.contains(&first.pid().to_string()) && refusal.contains("am serve-http"),
        "the refusal must name PID {} and the HTTP alternative: {refusal}",
        first.pid()
    );

    assert!(
        first.running(),
        "the second server ended the first: {refusal}"
    );
    first.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert!(
        first.answers(2),
        "the first server stopped answering: {}",
        first.stderr()
    );
}

#[test]
fn a_client_that_reconnects_gets_a_working_server() {
    let mailbox = Mailbox::new();
    let mut old = Server::start(&mailbox);
    assert!(
        old.initialize(),
        "the first server never answered: {}",
        old.stderr()
    );

    // A reconnecting client closes the old server's input and starts the new
    // server at once, while the old one is still shutting down.
    old.close_stdin();
    let mut new = Server::start(&mailbox);
    assert!(
        new.initialize(),
        "the reconnecting client got no server: {}",
        new.stderr()
    );
    assert!(
        old.exit_within(Duration::from_secs(30)).is_some(),
        "the old server did not exit after its client closed its input: {}",
        old.stderr()
    );
}

#[test]
fn a_stdio_server_left_by_a_dead_client_is_replaced() {
    let mailbox = Mailbox::new();
    let fifo = mailbox.path("orphan.stdin");
    let made = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo failed");
    // This test keeps the input open, so the orphan never sees its end.
    let mut input = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open the orphan's input");
    let out = mailbox.path("orphan.stdout");
    let err = mailbox.path("orphan.stderr");
    // The shell that starts the server exits at once, as a dead client does,
    // and the server is left to init or the session's service manager.
    let launched = mailbox
        .command(Path::new("/bin/sh"))
        .arg("-c")
        .arg(r#""$0" serve-stdio <"$1" >"$2" 2>"$3" & echo $!"#)
        .arg(am_bin())
        .arg(&fifo)
        .arg(&out)
        .arg(&err)
        .output()
        .expect("start the orphaned server");
    let orphan: u32 = String::from_utf8_lossy(&launched.stdout)
        .trim()
        .parse()
        .expect("the shell prints the server's PID");
    let killed_at_end = KillOnDrop(orphan);

    writeln!(input, "{}", initialize_request()).expect("write initialize");
    writeln!(input, "{}", initialized_notification()).expect("write initialized");
    input.flush().expect("flush the orphan's input");
    let started = Instant::now();
    let read_lines = || -> Vec<String> {
        std::fs::read_to_string(&out)
            .unwrap_or_default()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    };
    while !has_answer(&read_lines(), 1) && started.elapsed() < ANSWER_TIMEOUT {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        has_answer(&read_lines(), 1),
        "the orphaned server never answered: {}",
        std::fs::read_to_string(&err).unwrap_or_default()
    );
    let orphan_parent = parent_of(orphan);

    let mut new = Server::start(&mailbox);
    assert!(
        new.initialize(),
        "a server whose client died blocked the new one (its parent: {orphan_parent}): {}",
        new.stderr()
    );
    let gone_by = Instant::now() + Duration::from_secs(10);
    while process_exists(orphan) && Instant::now() < gone_by {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !process_exists(orphan),
        "the orphaned server {orphan} (parent {orphan_parent}) still runs beside the new one: {}",
        new.stderr()
    );
    drop(killed_at_end);
}

/// Kills the orphan if the test ends early; this test started it.
struct KillOnDrop(u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if process_exists(self.0) {
            let _ = Command::new("kill")
                .args(["-KILL", &self.0.to_string()])
                .status();
        }
    }
}

#[test]
fn a_stdio_server_waiting_for_the_mailbox_ends_when_its_client_leaves() {
    for input in [Input::Pipe, Input::Socket] {
        let mailbox = Mailbox::new();
        let _held = hold_mailbox(&mailbox);
        let mut server = Server::start_with(&mailbox, input, WAITING_SERVER);
        server.wait_for_the_mailbox(input);

        server.close_stdin();
        let Some(status) = server.exit_within(Duration::from_secs(15)) else {
            panic!(
                "{input:?}: the waiting server outlived its client: {}",
                server.stderr()
            );
        };
        let log = server.stderr();
        assert!(
            status.success() && log.contains(CLIENT_LEFT),
            "{input:?}: a server whose client left must say so and exit 0, exited {status}: {log}"
        );
    }
}

#[test]
fn a_waiting_stdio_server_keeps_what_its_client_sent_before_leaving() {
    for input in [Input::Pipe, Input::Socket] {
        let mailbox = Mailbox::new();
        let held = hold_mailbox(&mailbox);
        let mut server = Server::start_with(&mailbox, input, WAITING_SERVER);
        server.wait_for_the_mailbox(input);

        // A client may write its requests and close its end at once.
        server.send(&initialize_request());
        server.close_stdin();
        // Several times the wait's one-second backoff: a server that took the
        // closed input alone for a departed client would have exited by now.
        thread::sleep(Duration::from_secs(4));
        assert!(
            server.running(),
            "{input:?}: the server discarded the request its client sent before leaving: {}",
            server.stderr()
        );

        drop(held);
        // The transport ends at end of input without draining, so whether the
        // request is answered is not this test's subject: the server takes
        // the mailbox and reaches its transport.
        assert!(
            server.exit_within(ANSWER_TIMEOUT).is_some(),
            "{input:?}: the server never finished once the mailbox was free: {}",
            server.stderr()
        );
        let log = server.stderr();
        assert!(
            log.contains("startup_mailbox_activity_lock_acquired") && !log.contains(CLIENT_LEFT),
            "{input:?}: the server did not take the mailbox for its client's request: {log}"
        );
    }
}
