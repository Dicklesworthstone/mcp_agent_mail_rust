#![forbid(unsafe_code)]

use std::collections::{BTreeMap, hash_map::DefaultHasher};
use std::hash::{Hash as _, Hasher as _};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use mcp_agent_mail_db::sqlmodel::Value as SqlValue;
use serde_json::{Value, json};

fn am_bin() -> PathBuf {
    // Cargo sets this for integration tests.
    PathBuf::from(std::env::var("CARGO_BIN_EXE_am").expect("CARGO_BIN_EXE_am must be set"))
}

fn repo_root() -> PathBuf {
    // crates/mcp-agent-mail-cli -> crates -> repo root
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("CARGO_MANIFEST_DIR should be crates/mcp-agent-mail-cli")
        .to_path_buf()
}

fn artifacts_dir() -> PathBuf {
    repo_root().join("tests/artifacts/cli/integration")
}

fn write_artifact(case: &str, args: &[&str], out: &Output) {
    let ts = chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ").to_string();
    let pid = std::process::id();
    let dir = artifacts_dir().join(format!("{ts}_{pid}"));
    std::fs::create_dir_all(&dir).expect("create artifacts dir");
    let path = dir.join(format!("{case}.txt"));

    let exit = out
        .status
        .code()
        .map_or_else(|| "<signal>".to_string(), |c| c.to_string());
    let body = format!(
        "args: {args:?}\nexit_code: {exit}\n\n--- stdout ---\n{stdout}\n\n--- stderr ---\n{stderr}\n",
        stdout = String::from_utf8_lossy(&out.stdout),
        stderr = String::from_utf8_lossy(&out.stderr),
    );
    std::fs::write(&path, body).expect("write artifact");
    eprintln!(
        "cli integration failure artifact saved to {}",
        path.display()
    );
}

#[derive(Debug)]
struct TestEnv {
    tmp: tempfile::TempDir,
    db_path: PathBuf,
    storage_root: PathBuf,
    home_dir: PathBuf,
    xdg_config_home: PathBuf,
    hostile_repo: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("mailbox.sqlite3");
        let storage_root = tmp.path().join("storage_root");
        let home_dir = tmp.path().join("home");
        let xdg_config_home = home_dir.join(".config");
        let hostile_repo = tmp.path().join("hostile_repo");
        std::fs::create_dir_all(&storage_root).expect("create storage root");
        std::fs::create_dir_all(&xdg_config_home).expect("create xdg config home");
        std::fs::create_dir_all(home_dir.join(".cache")).expect("create xdg cache home");
        std::fs::create_dir_all(home_dir.join(".local/share")).expect("create xdg data home");
        std::fs::create_dir_all(&hostile_repo).expect("create hostile repo");
        Self {
            tmp,
            db_path,
            storage_root,
            home_dir,
            xdg_config_home,
            hostile_repo,
        }
    }

    fn database_url(&self) -> String {
        format!("sqlite:///{}", self.db_path.display())
    }

    fn base_env(&self) -> Vec<(String, String)> {
        vec![
            ("DATABASE_URL".to_string(), self.database_url()),
            (
                "STORAGE_ROOT".to_string(),
                self.storage_root.display().to_string(),
            ),
            (
                "AM_ALLOW_EPHEMERAL_PROJECT_ROOTS".to_string(),
                "1".to_string(),
            ),
            // Guard check requires this.
            ("AGENT_NAME".to_string(), "RusticGlen".to_string()),
            // Avoid accidental network calls: force HTTP tool paths to fail fast.
            ("HTTP_HOST".to_string(), "127.0.0.1".to_string()),
            ("HTTP_PORT".to_string(), "1".to_string()),
            ("HTTP_PATH".to_string(), "/mcp/".to_string()),
        ]
    }

    fn hermetic_env(&self) -> Vec<(String, String)> {
        vec![
            ("HOME".to_string(), self.home_dir.display().to_string()),
            (
                "XDG_CONFIG_HOME".to_string(),
                self.xdg_config_home.display().to_string(),
            ),
            (
                "XDG_CACHE_HOME".to_string(),
                self.home_dir.join(".cache").display().to_string(),
            ),
            (
                "XDG_DATA_HOME".to_string(),
                self.home_dir.join(".local/share").display().to_string(),
            ),
            (
                "PATH".to_string(),
                "/usr/local/bin:/usr/bin:/bin".to_string(),
            ),
            ("LANG".to_string(), "C.UTF-8".to_string()),
            ("LC_ALL".to_string(), "C.UTF-8".to_string()),
            ("AGENT_NAME".to_string(), "RusticGlen".to_string()),
            ("HTTP_HOST".to_string(), "127.0.0.1".to_string()),
            ("HTTP_PORT".to_string(), "1".to_string()),
            ("HTTP_PATH".to_string(), "/mcp/".to_string()),
        ]
    }

    fn isolated_env(&self) -> Vec<(String, String)> {
        let mut env = self.base_env();
        env.extend(self.hermetic_env());
        env
    }

    fn user_config_env_path(&self) -> PathBuf {
        self.xdg_config_home.join("mcp-agent-mail/config.env")
    }

    fn write_user_config_env(&self, contents: &str) {
        let path = self.user_config_env_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create user config dir");
        }
        std::fs::write(path, contents).expect("write user config env");
    }

    fn hostile_repo(&self) -> &Path {
        &self.hostile_repo
    }
}

fn run_am(
    env: &[(String, String)],
    cwd: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Output {
    run_am_binary(&am_bin(), env, cwd, args, stdin)
}

fn run_am_binary(
    binary: &Path,
    env: &[(String, String)],
    cwd: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Output {
    let mut cmd = Command::new(binary); // ubs:ignore — integration callers select the Cargo-built am or an explicitly prepared private test candidate, never a request value
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }

    if let Some(stdin_bytes) = stdin {
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn am");
        {
            use std::io::Write;
            let mut handle = child.stdin.take().expect("child stdin");
            handle.write_all(stdin_bytes).expect("write stdin to am");
        }
        child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("wait for {} output: {error}", binary.display())) // ubs:ignore — test helper must fail on candidate process I/O failure
    } else {
        cmd.output()
            .unwrap_or_else(|error| panic!("spawn {}: {error}", binary.display())) // ubs:ignore — test helper must fail if the candidate cannot be spawned
    }
}

#[allow(dead_code)]
#[derive(Debug)]
struct TimedProcessOutput {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    timed_out: bool,
}

#[allow(dead_code)]
fn run_am_with_timeout(
    env: &[(String, String)],
    cwd: Option<&Path>,
    args: &[&str],
    timeout: Duration,
) -> TimedProcessOutput {
    let mut cmd = Command::new(am_bin());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (key, value) in env {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().expect("spawn timed am");
    let mut stdout = child.stdout.take().expect("child stdout");
    let mut stderr = child.stderr.take().expect("child stderr");
    let stdout_thread = thread::spawn(move || {
        let mut buf = String::new();
        stdout.read_to_string(&mut buf).expect("read child stdout");
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = String::new();
        stderr.read_to_string(&mut buf).expect("read child stderr");
        buf
    });

    let started = Instant::now();
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("timed am wait failed: {error}"), // ubs:ignore — integration fixture must fail on process wait errors
        }
    }

    let exit_code = child.wait().expect("wait timed am").code();
    TimedProcessOutput {
        stdout: stdout_thread.join().expect("join stdout thread"),
        stderr: stderr_thread.join().expect("join stderr thread"),
        exit_code,
        timed_out,
    }
}

fn run_am_hermetic(env: &[(String, String)], cwd: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(am_bin());
    cmd.env_clear();
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn hermetic am")
}

#[allow(dead_code)]
#[derive(Debug)]
struct StdioSessionRun {
    responses: Vec<Value>,
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    timed_out: bool,
}

#[allow(dead_code)]
fn initialize_request() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "startup-recovery-crash-replay",
                "version": "1.0"
            }
        }
    })
}

#[allow(dead_code)]
fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
}

#[allow(dead_code)]
fn run_stdio_session(env: &[(String, String)], requests: &[Value]) -> StdioSessionRun {
    let mut cmd = Command::new(am_bin());
    cmd.arg("serve-stdio")
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().expect("spawn `am serve-stdio`");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stderr = child.stderr.take().expect("child stderr");
    let stdout_lines: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stdout_sink = std::sync::Arc::clone(&stdout_lines);
    let stdout_thread = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) => stdout_sink.lock().expect("stdout lines lock").push(line),
                Err(_) => break,
            }
        }
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = String::new();
        stderr.read_to_string(&mut buf).expect("read child stderr");
        buf
    });
    let mut stdin = child.stdin.take().expect("child stdin");
    serde_json::to_writer(&mut stdin, &initialize_request()).expect("serialize initialize");
    stdin.write_all(b"\n").expect("write initialize delimiter");
    // The stdio transport gates operating requests on the standard MCP
    // lifecycle notification (GH#248).
    serde_json::to_writer(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .expect("serialize initialized notification");
    stdin
        .write_all(b"\n")
        .expect("write initialized notification delimiter");
    for request in requests {
        serde_json::to_writer(&mut stdin, request).expect("serialize stdio request");
        stdin.write_all(b"\n").expect("write request delimiter");
    }
    stdin.flush().expect("flush stdio requests");

    let started = Instant::now();
    let timeout = Duration::from_secs(60);
    // Keep stdin open until every expected response arrived: the stdio
    // transport tears the session down on EOF without draining pending
    // requests, so an eager close races the responses away.
    let expected_responses = 1 + requests.iter().filter(|r| r.get("id").is_some()).count();
    while started.elapsed() < timeout {
        if stdout_lines.lock().expect("stdout lines lock").len() >= expected_responses {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    drop(stdin);

    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("stdio wait failed: {error}"), // ubs:ignore — integration fixture must fail on process wait errors
        }
    }

    let exit_code = child.wait().expect("wait stdio child").code();
    stdout_thread.join().expect("join stdout thread");
    let stdout = {
        let lines = stdout_lines.lock().expect("stdout lines lock");
        let mut joined = lines.join("\n");
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined
    };
    let stderr = stderr_thread.join().expect("join stderr thread");
    let responses = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .collect();
    StdioSessionRun {
        responses,
        stdout,
        stderr,
        exit_code,
        timed_out,
    }
}

fn unused_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind unused loopback port");
    listener.local_addr().expect("local addr").port()
}

fn json_check<'a>(value: &'a Value, id: &str) -> &'a Value {
    value["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing check {id}")) // ubs:ignore — missing doctor check is a failed integration assertion
}

fn init_cli_schema(db_path: &Path) {
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open sqlite db");
    conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
        .expect("init schema");
    conn.close_sync().expect("close initialized sqlite db");
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(db_path)
        .expect("checkpoint initialized sqlite db");
}

#[derive(Debug, PartialEq, Eq)]
struct TreeEntry {
    kind: &'static str,
    len: Option<u64>,
    content_hash: Option<u64>,
    symlink_target: Option<PathBuf>,
    mode: Option<u32>,
    modified: Option<std::time::SystemTime>,
}

fn file_snapshot(path: &Path) -> (u64, u64) {
    let bytes =
        std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())); // ubs:ignore — test file witness must fail if it cannot be read
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    (bytes.len() as u64, hasher.finish())
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, TreeEntry> {
    fn visit(root: &Path, current: &Path, out: &mut BTreeMap<PathBuf, TreeEntry>) {
        let mut entries: Vec<_> = std::fs::read_dir(current)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", current.display())) // ubs:ignore — test tree witness must fail on enumeration errors
            .map(|entry| entry.expect("read dir entry"))
            .collect();
        entries.sort_by_key(|entry| entry.path());

        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("entry below snapshot root")
                .to_path_buf();
            let metadata = std::fs::symlink_metadata(&path)
                .unwrap_or_else(|error| panic!("metadata {}: {error}", path.display())); // ubs:ignore — test file witness must fail on metadata errors
            let file_type = metadata.file_type();
            let mode = file_mode(&metadata);
            let modified = metadata.modified().ok();

            if file_type.is_dir() {
                out.insert(
                    rel,
                    TreeEntry {
                        kind: "dir",
                        len: None,
                        content_hash: None,
                        symlink_target: None,
                        mode,
                        modified,
                    },
                );
                visit(root, &path, out);
            } else if file_type.is_file() {
                let (len, content_hash) = file_snapshot(&path);
                out.insert(
                    rel,
                    TreeEntry {
                        kind: "file",
                        len: Some(len),
                        content_hash: Some(content_hash),
                        symlink_target: None,
                        mode,
                        modified,
                    },
                );
            } else if file_type.is_symlink() {
                out.insert(
                    rel,
                    TreeEntry {
                        kind: "symlink",
                        len: None,
                        content_hash: None,
                        symlink_target: Some(std::fs::read_link(&path).unwrap_or_else(|error| {
                            panic!("read_link {}: {error}", path.display()) // ubs:ignore — test symlink witness must fail on read errors
                        })),
                        mode,
                        modified,
                    },
                );
            } else {
                out.insert(
                    rel,
                    TreeEntry {
                        kind: "other",
                        len: None,
                        content_hash: None,
                        symlink_target: None,
                        mode,
                        modified,
                    },
                );
            }
        }
    }

    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

#[cfg(unix)]
fn file_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(metadata.permissions().mode())
}

#[cfg(not(unix))]
fn file_mode(_metadata: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let mut perms = std::fs::metadata(path)
        .unwrap_or_else(|error| panic!("metadata {}: {error}", path.display())) // ubs:ignore — private test shim must have readable metadata
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
        .unwrap_or_else(|error| panic!("chmod {}: {error}", path.display())); // ubs:ignore — private test shim must be executable or the test must fail
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

fn write_version_shim(path: &Path, binary: &str) {
    let contents = format!(
        "#!/bin/sh\nprintf '%s\\n' '{binary} {}'\n",
        env!("CARGO_PKG_VERSION")
    );
    std::fs::write(path, contents)
        .unwrap_or_else(|error| panic!("write shim {}: {error}", path.display())); // ubs:ignore — private test shim creation failure must fail the test
    set_executable(path);
}

fn insert_project(conn: &mcp_agent_mail_db::DbConn, id: i64, slug: &str, human_key: &str) {
    conn.execute_sync(
        "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, ?, ?, ?)",
        &[
            SqlValue::BigInt(id),
            SqlValue::Text(slug.to_string()),
            SqlValue::Text(human_key.to_string()),
            SqlValue::BigInt(1_704_067_200_000_000), // 2024-01-01T00:00:00Z
        ],
    )
    .expect("insert project");
}

fn insert_message(
    conn: &mcp_agent_mail_db::DbConn,
    id: i64,
    project_id: i64,
    sender_id: i64,
    subject: &str,
    body: &str,
) {
    conn.execute_sync(
        "INSERT INTO messages (\
            id, project_id, sender_id, subject, body_md, importance, ack_required, \
            created_ts, thread_id\
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &[
            SqlValue::BigInt(id),
            SqlValue::BigInt(project_id),
            SqlValue::BigInt(sender_id),
            SqlValue::Text(subject.to_string()),
            SqlValue::Text(body.to_string()),
            SqlValue::Text("normal".to_string()),
            SqlValue::Bool(false),
            SqlValue::BigInt(1_704_067_200_000_000),
            SqlValue::Null,
        ],
    )
    .expect("insert message");
}

fn insert_recipient(conn: &mcp_agent_mail_db::DbConn, message_id: i64, agent_id: i64) {
    conn.execute_sync(
        "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?, ?, ?)",
        &[
            SqlValue::BigInt(message_id),
            SqlValue::BigInt(agent_id),
            SqlValue::Text("to".to_string()),
        ],
    )
    .expect("insert recipient");
}

fn seed_startup_recovery_orphan_recipient(env: &TestEnv) {
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    conn.execute_raw("PRAGMA foreign_keys = OFF")
        .expect("disable foreign keys for crash replay fixture");
    insert_project(
        &conn,
        1,
        "startup-recovery",
        &env.tmp.path().join("project").display().to_string(),
    );
    insert_agent(&conn, 1, 1, "Sender", "codex-cli", "gpt-5");
    insert_agent(&conn, 2, 1, "Recipient", "codex-cli", "gpt-5");
    insert_message(&conn, 1, 1, 1, "startup repair replay", "body");
    insert_recipient(&conn, 1, 2);
    insert_recipient(&conn, 999, 2);
    conn.close_sync()
        .expect("close startup recovery orphan fixture");
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path)
        .expect("checkpoint startup recovery orphan fixture");
}

#[test]
fn serve_stdio_reconciles_db_only_mail_without_client_reads() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    insert_project(
        &conn,
        1,
        "idle-recovery",
        &env.hostile_repo.display().to_string(),
    );
    insert_agent(&conn, 1, 1, "BlueLake", "test", "test");
    insert_agent(&conn, 2, 1, "GreenStone", "test", "test");
    insert_message(
        &conn,
        1,
        1,
        1,
        "idle recovery",
        "Retain this accepted message.",
    );
    insert_recipient(&conn, 1, 2);
    conn.execute_raw(
        "UPDATE messages SET recipients_json = '{\"to\":[\"GreenStone\"],\"cc\":[],\"bcc\":[]}', attachments = '[]' WHERE id = 1",
    ).unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();

    assert_idle_stdio_reconciles(
        &env,
        &[(
            "2024/01/2024-01-01T00-00-00Z__idle-recovery__1.md".to_string(),
            1,
        )],
    );
}

#[test]
fn serve_stdio_recovers_accepted_send_after_archive_failure_and_restart() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    insert_project(
        &conn,
        1,
        "idle-recovery",
        &env.hostile_repo.display().to_string(),
    );
    insert_agent(&conn, 1, 1, "BlueLake", "test", "test");
    insert_agent(&conn, 2, 1, "GreenStone", "test", "test");
    conn.execute_raw("UPDATE agents SET contact_policy = 'open'")
        .unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();

    // Real filesystem failures, confined to this private mailbox. Leave the
    // canonical messages directory readable for the ID-floor safety scan;
    // obstruct the outbox so materialization fails after the DB accepts mail.
    let project = env.storage_root.join("projects/idle-recovery");
    std::fs::create_dir_all(project.join("agents/BlueLake")).unwrap();
    let blocked_outbox = project.join("agents/BlueLake/outbox");
    let blocked_journal = env.storage_root.join(".archive_backlog");
    std::fs::write(&blocked_outbox, b"preserve archive obstruction").unwrap();
    std::fs::write(&blocked_journal, b"preserve journal obstruction").unwrap();
    let stdout_path = env.tmp.path().join("failed-send.stdout");
    let stderr_path = env.tmp.path().join("failed-send.stderr");
    let mut child = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("AM_ATC_ENABLED", "false")
        .env("RUST_LOG", "warn")
        .current_dir(env.hostile_repo())
        .arg("serve-stdio")
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&stdout_path).unwrap())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .expect("start server with obstructed archive");
    let input = format!(
        "{}\n{}\n{}\n",
        initialize_request(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        tool_call(
            2,
            "send_message",
            json!({
                "project_key": env.hostile_repo.display().to_string(),
                "sender_name": "BlueLake", "to": ["GreenStone"],
                "subject": "idle recovery", "body_md": "Retain this accepted message."
            })
        )
    );
    let sent = child.stdin.as_mut().unwrap().write_all(input.as_bytes());
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut accepted = None;
    let mut failed_materialization = false;
    while sent.is_ok() && Instant::now() < deadline {
        let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
        accepted = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|response| response["id"] == 2);
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        failed_materialization = stderr.contains("[wbq-drain] op failed after retries");
        if accepted.as_ref().is_some_and(|response| {
            response.get("error").is_some() || response["result"]["isError"] == true
        }) {
            break;
        }
        if accepted.is_some() && failed_materialization || child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    // Abruptly stop the owned process after the accepted reply and observed
    // failed archive write, retaining the DB and both obstruction witnesses.
    let _ = child.kill();
    child.wait().expect("reap failed-archive server");
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(
        sent.is_ok(),
        "send request write failed: {sent:?}; {stderr}"
    );
    assert!(accepted.is_some(), "no send_message response: {stderr}");
    let accepted = accepted.expect("send_message response");
    assert!(accepted.get("error").is_none(), "{accepted}; {stderr}");
    assert_ne!(accepted["result"]["isError"], true, "{accepted}; {stderr}");
    let payload: Value =
        serde_json::from_str(accepted["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["count"], 1, "{payload}");
    let message_id = payload["deliveries"][0]["payload"]["id"].as_i64().unwrap();
    assert!(
        failed_materialization,
        "archive failure was not observed: {stderr}"
    );
    assert_eq!(
        std::fs::read(&blocked_outbox).unwrap(),
        b"preserve archive obstruction"
    );
    assert_eq!(
        std::fs::read(&blocked_journal).unwrap(),
        b"preserve journal obstruction"
    );

    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    let rows = conn
        .query_sync("SELECT id, created_ts, body_md FROM messages", &[])
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "exactly one accepted message survives the stop"
    );
    assert_eq!(rows[0].get_named::<i64>("id").unwrap(), message_id);
    assert_eq!(
        rows[0].get_named::<String>("body_md").unwrap(),
        "Retain this accepted message."
    );
    let created_ts = rows[0].get_named::<i64>("created_ts").unwrap();
    conn.close_sync().unwrap();
    std::fs::rename(
        &blocked_outbox,
        env.tmp.path().join("outbox-obstruction.saved"),
    )
    .unwrap();
    std::fs::rename(
        &blocked_journal,
        env.tmp.path().join("journal-obstruction.saved"),
    )
    .unwrap();

    // Respect the production 30-second grace period; never age or rewrite the
    // accepted DB row just to make the recovery test pass.
    let wait_us = created_ts
        .saturating_add(31_000_000)
        .saturating_sub(mcp_agent_mail_db::now_micros());
    if wait_us > 0 {
        thread::sleep(Duration::from_micros(u64::try_from(wait_us).unwrap()));
    }
    let created = chrono::DateTime::from_timestamp_micros(created_ts).unwrap();
    let filename = format!(
        "{}__idle-recovery__{message_id}.md",
        created.format("%Y/%m/%Y-%m-%dT%H-%M-%SZ")
    );
    assert_idle_stdio_reconciles(&env, &[(filename, message_id)]);
}

struct ArchivePressureServer {
    child: Option<std::process::Child>,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    next_id: i64,
}

impl ArchivePressureServer {
    fn start(env: &TestEnv) -> Self {
        Self::start_with_env(
            env,
            &[
                ("AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED", "false"),
                ("AM_WBQ_CHANNEL_CAPACITY", "256"),
                ("AM_WBQ_DRAIN_BATCH_CAP", "16"),
                ("AM_WBQ_ENQUEUE_TIMEOUT_MS", "10"),
                ("AM_ARCHIVE_BACKLOG_CAP", "1"),
            ],
        )
    }

    fn start_with_env(env: &TestEnv, extra: &[(&str, &str)]) -> Self {
        let stdout_path = env.tmp.path().join("archive-pressure.stdout");
        let stderr_path = env.tmp.path().join("archive-pressure.stderr");
        let child = Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("AM_ATC_ENABLED", "false")
            .env("RETENTION_REPORT_ENABLED", "false")
            .env("QUOTA_ENABLED", "false")
            .env("RUST_LOG", "warn")
            .envs(extra.iter().copied())
            .current_dir(env.hostile_repo())
            .arg("serve-stdio")
            .stdin(Stdio::piped())
            .stdout(std::fs::File::create(&stdout_path).unwrap())
            .stderr(std::fs::File::create(&stderr_path).unwrap())
            .spawn()
            .expect("start private archive-pressure server");
        let mut server = Self {
            child: Some(child),
            stdout_path,
            stderr_path,
            next_id: 2,
        };
        writeln!(
            server.child.as_mut().unwrap().stdin.as_mut().unwrap(),
            "{}",
            initialize_request()
        )
        .unwrap();
        writeln!(
            server.child.as_mut().unwrap().stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        server
    }

    fn request_batch(&mut self, requests: Vec<(&str, Value)>) -> Vec<Value> {
        let ids: Vec<_> = requests
            .into_iter()
            .map(|(name, arguments)| {
                let id = self.next_id;
                self.next_id += 1;
                writeln!(
                    self.child.as_mut().unwrap().stdin.as_mut().unwrap(),
                    "{}",
                    tool_call(id, name, arguments)
                )
                .unwrap();
                id
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let stdout = std::fs::read_to_string(&self.stdout_path).unwrap_or_default();
            let responses: BTreeMap<_, _> = stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter_map(|response| response["id"].as_i64().map(|id| (id, response)))
                .collect();
            if ids.iter().all(|id| responses.contains_key(id)) {
                return ids
                    .iter()
                    .map(|id| {
                        let response = &responses[id];
                        assert!(response.get("error").is_none(), "{response}");
                        assert_ne!(response["result"]["isError"], true, "{response}");
                        serde_json::from_str(
                            response["result"]["content"][0]["text"].as_str().unwrap(),
                        )
                        .expect("tool payload")
                    })
                    .collect();
            }
            assert!(
                Instant::now() < deadline
                    && self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                "pressure request did not complete; stderr={}",
                std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn request(&mut self, name: &str, arguments: Value) -> Value {
        self.request_batch(vec![(name, arguments)])
            .pop()
            .expect("one tool result")
    }

    fn stop(&mut self) -> std::io::Result<()> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait()?;
        }
        Ok(())
    }
}

impl Drop for ArchivePressureServer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(unix)]
#[test]
fn serve_stdio_recovers_released_reservations_after_restart_and_reports_real_progress() {
    use std::os::unix::fs::MetadataExt as _;

    let env = TestEnv::new();
    let second_project = env.tmp.path().join("second-project");
    std::fs::create_dir(&second_project).unwrap();
    git2::Repository::init(env.hostile_repo()).unwrap();
    git2::Repository::init(&second_project).unwrap();
    let project_keys = [
        env.hostile_repo.display().to_string(),
        second_project.display().to_string(),
    ];
    let patterns = ["src/recover.rs", "src/contended.rs"];
    let mut first = ArchivePressureServer::start_with_env(
        &env,
        &[("AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED", "false")],
    );
    let mut artifacts = Vec::new();
    let mut ids = Vec::new();
    for (project_key, pattern) in project_keys.iter().zip(patterns) {
        let project = first.request("ensure_project", json!({"human_key": project_key}));
        first.request(
            "register_agent",
            json!({
                "project_key": project_key, "name": "BlueLake",
                "program": "reservation-recovery-e2e", "model": "test"
            }),
        );
        let granted = first.request(
            "file_reservation_paths",
            json!({
                "project_key": project_key, "agent_name": "BlueLake", "paths": [pattern],
                "ttl_seconds": 3600, "exclusive": true, "reason": "public restart recovery"
            }),
        );
        assert_eq!(granted["granted"].as_array().unwrap().len(), 1, "{granted}");
        assert_eq!(granted["conflicts"], json!([]), "{granted}");
        let id = granted["granted"][0]["id"].as_i64().unwrap();
        let directory = env
            .storage_root
            .join("projects")
            .join(project["slug"].as_str().unwrap())
            .join("file_reservations");
        let paths: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("id-{id}-g"))
            })
            .collect();
        assert_eq!(
            paths.len(),
            1,
            "exactly one current generation artifact: {paths:?}"
        );
        let active: Value = serde_json::from_slice(&std::fs::read(&paths[0]).unwrap()).unwrap();
        assert_eq!(active["id"], id);
        assert_eq!(active["path_pattern"], pattern);
        assert!(active["released_ts"].is_null(), "{active}");
        ids.push(id);
        artifacts.push(paths[0].clone());
    }
    let mut cli_env = env.isolated_env();
    for (key, value) in [
        ("AGENT_MAIL_BYPASS", "0"),
        ("AGENT_MAIL_GUARD_MODE", "block"),
        ("FILE_RESERVATIONS_ENFORCEMENT_ENABLED", "true"),
        ("AM_ATC_ENABLED", "false"),
    ] {
        cli_env.push((key.to_string(), value.to_string()));
    }
    let check_guard = |index: usize, expected: i32| {
        let out = run_am(
            &cli_env,
            Some(env.hostile_repo()),
            &["guard", "check", "--repo", &project_keys[index]],
            Some(format!("{}\n", patterns[index]).as_bytes()),
        );
        assert_eq!(
            out.status.code(),
            Some(expected),
            "guard stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    check_guard(0, 1);
    check_guard(1, 1);

    let before: Vec<_> = artifacts
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    // A real non-directory obstruction fails even for a privileged runner.
    // Preserve both the old ACTIVE artifacts and the obstructing bytes.
    let obstruction = b"retain real reservation archive obstruction";
    let mut blocked_directories = Vec::new();
    for artifact in &artifacts {
        let directory = artifact.parent().unwrap().to_path_buf();
        let saved = directory.with_file_name("file_reservations.before-release");
        let retained = directory.with_file_name("file_reservations.obstruction.saved");
        assert!(!saved.exists() && !retained.exists());
        std::fs::rename(&directory, &saved).unwrap();
        std::fs::write(&directory, obstruction).unwrap();
        let error = std::fs::File::create(directory.join(".release-write-probe"))
            .expect_err("the private archive path must actually reject writes");
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
        blocked_directories.push((directory, saved, retained));
    }
    for (project_key, pattern) in project_keys.iter().zip(patterns) {
        let released = first.request(
            "release_file_reservations",
            json!({
                "project_key": project_key, "agent_name": "BlueLake", "paths": [pattern]
            }),
        );
        assert_eq!(released["released"], 1, "{released}");
    }
    first.stop().unwrap();
    for (directory, saved, retained) in &blocked_directories {
        assert_eq!(std::fs::read(directory).unwrap(), obstruction);
        std::fs::rename(directory, retained).unwrap();
        std::fs::rename(saved, directory).unwrap();
        assert_eq!(std::fs::read(retained).unwrap(), obstruction);
    }
    for (path, bytes) in artifacts.iter().zip(&before) {
        assert_eq!(
            &std::fs::read(path).unwrap(),
            bytes,
            "failed write changed old artifact"
        );
    }
    for path in [&first.stdout_path, &first.stderr_path] {
        let saved = path.with_file_name(format!(
            "{}.before-restart.saved",
            path.file_name().unwrap().to_string_lossy()
        ));
        std::fs::rename(path, saved).unwrap();
    }

    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    let generation = mcp_agent_mail_db::queries::db_generation_id_conn(&conn).unwrap();
    let mut releases = Vec::new();
    for (id, artifact) in ids.iter().zip(&artifacts) {
        assert_eq!(
            artifact.file_name().unwrap().to_str().unwrap(),
            format!("id-{id}-g{generation}.json")
        );
        let rows = conn
            .query_sync(
                "SELECT COALESCE((SELECT released_ts FROM file_reservation_releases l \
             WHERE l.reservation_id=r.id), r.released_ts) AS released_ts \
             FROM file_reservations r WHERE r.id=?",
                &[SqlValue::BigInt(*id)],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        let timestamp = rows[0].get_named::<i64>("released_ts").unwrap();
        assert!(timestamp > 0, "a real committed release is required");
        releases.push(timestamp);
    }
    conn.close_sync().unwrap();
    let mut foreign: Value = serde_json::from_slice(&before[0]).unwrap();
    assert_ne!(generation, "ffff");
    foreign["db_generation"] = json!("ffff");
    foreign["path_pattern"] = json!("foreign/untouched.rs");
    let foreign_path = artifacts[0]
        .parent()
        .unwrap()
        .join(format!("id-{}-gffff.json", ids[0]));
    let foreign_bytes = serde_json::to_vec_pretty(&foreign).unwrap();
    std::fs::write(&foreign_path, &foreign_bytes).unwrap();
    let foreign_metadata = std::fs::metadata(&foreign_path).unwrap();
    let foreign_identity = (
        foreign_metadata.ino(),
        foreign_metadata.modified().unwrap(),
        foreign_metadata.mode(),
    );

    let stalled = run_am(
        &cli_env,
        Some(env.hostile_repo()),
        &["doctor", "health"],
        None,
    );
    let stalled_text = String::from_utf8_lossy(&stalled.stdout);
    assert_eq!(stalled.status.code(), Some(1), "{stalled_text}");
    assert!(!stalled_text.contains("reconciling"), "{stalled_text}");

    let mut busy = mcp_agent_mail_storage::FileLock::new(
        artifacts[1]
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".archive.lock"),
    );
    busy.acquire().unwrap();
    // Default-on production maintenance, not a read or operator repair. The
    // first project must converge while an independent project remains busy.
    let mut restarted = ArchivePressureServer::start_with_env(&env, &[]);
    let committed_release = |index: usize| {
        let path = &artifacts[index];
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return false;
        };
        if value["released_ts"]
            .as_str()
            .and_then(mcp_agent_mail_core::iso_to_micros)
            != Some(releases[index])
        {
            return false;
        }
        let Ok(repo) = git2::Repository::open(&env.storage_root) else {
            return false;
        };
        let Ok(tree) = repo.head().and_then(|head| head.peel_to_tree()) else {
            return false;
        };
        let Ok(entry) = tree.get_path(path.strip_prefix(&env.storage_root).unwrap()) else {
            return false;
        };
        repo.find_blob(entry.id())
            .is_ok_and(|blob| blob.content() == bytes)
    };
    let deadline = Instant::now() + Duration::from_secs(105);
    loop {
        let progress = mcp_agent_mail_storage::recovery::reservation_reconcile::read_progress(
            &env.storage_root,
        );
        if committed_release(0) && progress.is_some_and(|value| value.last_repair_us.is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline
                && restarted
                    .child
                    .as_mut()
                    .unwrap()
                    .try_wait()
                    .unwrap()
                    .is_none(),
            "idle repair did not progress: {}",
            std::fs::read_to_string(&restarted.stderr_path).unwrap()
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read(&artifacts[1]).unwrap(),
        before[1],
        "busy project changed prematurely"
    );
    let converging = run_am(
        &cli_env,
        Some(env.hostile_repo()),
        &["doctor", "health"],
        None,
    );
    let health = String::from_utf8_lossy(&converging.stdout);
    assert!(
        converging.status.success(),
        "health stdout={health} stderr={}",
        String::from_utf8_lossy(&converging.stderr)
    );
    assert!(
        health.contains("reconciling") && health.contains("released reservation"),
        "{health}"
    );
    check_guard(0, 0);
    check_guard(1, 1);
    drop(busy);
    let deadline = Instant::now() + Duration::from_secs(105);
    while !committed_release(1) {
        assert!(
            Instant::now() < deadline
                && restarted
                    .child
                    .as_mut()
                    .unwrap()
                    .try_wait()
                    .unwrap()
                    .is_none(),
            "contended repair did not converge: {}",
            std::fs::read_to_string(&restarted.stderr_path).unwrap()
        );
        thread::sleep(Duration::from_millis(100));
    }
    check_guard(1, 0);
    let healthy = run_am(
        &cli_env,
        Some(env.hostile_repo()),
        &["doctor", "health"],
        None,
    );
    assert!(
        healthy.status.success(),
        "health stdout={} stderr={}",
        String::from_utf8_lossy(&healthy.stdout),
        String::from_utf8_lossy(&healthy.stderr)
    );
    assert!(String::from_utf8_lossy(&healthy.stdout).contains("reservation_parity: ok"));
    assert_eq!(std::fs::read(&foreign_path).unwrap(), foreign_bytes);
    let metadata = std::fs::metadata(&foreign_path).unwrap();
    assert_eq!(
        (
            metadata.ino(),
            metadata.modified().unwrap(),
            metadata.mode()
        ),
        foreign_identity
    );
    restarted.stop().unwrap();
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    let rows = conn
        .query_sync("SELECT COUNT(*) AS total FROM file_reservations", &[])
        .unwrap();
    assert_eq!(rows[0].get_named::<i64>("total").unwrap(), 2);
    for (id, expected) in ids.iter().zip(&releases) {
        let rows = conn
            .query_sync(
                "SELECT COALESCE((SELECT released_ts FROM file_reservation_releases l \
                 WHERE l.reservation_id=r.id), r.released_ts) AS released_ts \
                 FROM file_reservations r WHERE r.id=?",
                &[SqlValue::BigInt(*id)],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("released_ts").unwrap(), *expected);
    }
    conn.close_sync().unwrap();
    eprintln!(
        "public release/restart/guard/health recovery passed: ids={ids:?} generation={generation}"
    );
}

#[cfg(unix)]
#[test]
fn reservation_parity_shell_suite_uses_cargo_built_binary() {
    let env = TestEnv::new();
    let binary = am_bin();
    let target = binary.parent().unwrap().parent().unwrap();
    assert_eq!(
        target.join("debug/am").canonicalize().unwrap(),
        binary.canonicalize().unwrap()
    );
    let out = Command::new("bash")
        .arg(repo_root().join("tests/e2e/test_reservation_parity.sh"))
        .env_clear()
        .envs(env.isolated_env())
        .env("CARGO_TARGET_DIR", target)
        .env("E2E_FORCE_BUILD", "0")
        .env("RCH_REQUIRE_REMOTE", "1")
        .env("E2E_CARGO_REQUIRE_RCH", "1")
        .env("AM_E2E_KEEP_TMP", "1")
        .current_dir(env.hostile_repo())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    eprintln!("reservation parity suite stdout={stdout}\nstderr={stderr}");
    assert!(out.status.success(), "reservation parity suite failed");
    for required in [
        "setup: GoldFox reservation granted through the MCP tool surface",
        "F1: missing artifact was healed back onto disk by reconcile-on-read",
        "F1: compatible artifact advances to the authoritative intent revision",
        "F2: reconcile-on-read preserves conflicting identity byte for byte",
        "F3: second identical release is a clean released=0 no-op",
    ] {
        assert!(
            stdout.contains(required),
            "missing populated case: {required}"
        );
    }
}

#[test]
fn serve_stdio_recovers_journal_failure_and_full_backlog_after_restart() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    insert_project(
        &conn,
        1,
        "idle-recovery",
        env.hostile_repo.to_str().unwrap(),
    );
    insert_agent(&conn, 1, 1, "BlueLake", "test", "test");
    insert_agent(&conn, 2, 1, "GreenStone", "test", "test");
    conn.execute_raw("UPDATE agents SET contact_policy = 'open'")
        .unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();

    let config = mcp_agent_mail_core::Config {
        storage_root: env.storage_root.clone(),
        ..mcp_agent_mail_core::Config::default()
    };
    let archive = mcp_agent_mail_storage::ensure_archive(&config, "idle-recovery").unwrap();
    let unrelated = archive.root.join("operator-note.txt");
    std::fs::write(&unrelated, b"retain unrelated operator content").unwrap();
    // Hold the actual private archive flock, not a mocked write failure. The
    // server remains able to accept DB writes while both archive drains wait.
    let archive_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&archive.lock_path)
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&archive_lock).unwrap();
    let blocked_journal = env.storage_root.join(".archive_backlog");
    std::fs::write(&blocked_journal, b"retain journal obstruction").unwrap();
    let mut server = ArchivePressureServer::start(&env);

    let message_arguments = json!({
        "project_key": env.hostile_repo.display().to_string(),
        "sender_name": "BlueLake", "to": ["GreenStone"],
        "subject": "idle recovery", "body_md": "Retain this accepted message.",
        "topic": "pressure-recovery", "thread_id": "pressure-recovery"
    });
    // First occupy the drain with a real accepted message bundle. The held
    // project flock prevents its archive write from completing.
    let first = server.request("send_message", message_arguments.clone());
    assert_eq!(first["count"], 1, "{first}");
    let mut accepted_ids = vec![first["deliveries"][0]["payload"]["id"].as_i64().unwrap()];

    // Enqueue only the observed free capacity. Profiles fill the WBQ without
    // creating mail rows or consuming the one-entry fallback backlog. The
    // stdio dispatcher admits at most 64 pending requests, so pipeline the
    // profiles in batches well below that bound.
    const PROFILE_BATCH: u64 = 32;
    let mut health = server.request("health_check", json!({}));
    assert_eq!(health["queues"]["wbq"]["capacity"], 256, "{health}");
    for _ in 0..16 {
        let depth = health["queues"]["wbq"]["depth"].as_u64().unwrap();
        if depth == 256 {
            break;
        }
        let profiles = (depth..(depth + PROFILE_BATCH).min(256))
            .map(|_| {
                (
                    "register_agent",
                    json!({
                        "project_key": env.hostile_repo.display().to_string(),
                        "name": "BlueLake", "program": "test", "model": "test",
                        "task_description": "private queue pressure"
                    }),
                )
            })
            .collect();
        server.request_batch(profiles);
        health = server.request("health_check", json!({}));
    }
    assert_eq!(health["queues"]["wbq"]["depth"], 256, "{health}");
    assert_eq!(
        health["queues"]["archive_lag"]["backlog_ephemeral_total"], 0,
        "{health}"
    );
    assert_eq!(
        health["queues"]["archive_lag"]["backlog_dropped_total"], 0,
        "{health}"
    );

    // Six more accepted messages exceed the production four-repair batch
    // bound. Only the first fits the ephemeral backlog; the other five must
    // be recovered from the DB after the process and its queues are gone.
    for index in 0..6 {
        let response = server.request("send_message", message_arguments.clone());
        assert_eq!(response["count"], 1, "{response}");
        accepted_ids.push(response["deliveries"][0]["payload"]["id"].as_i64().unwrap());
        health = server.request("health_check", json!({}));
        assert_eq!(
            health["queues"]["archive_lag"]["backlog_ephemeral_total"], 1,
            "{health}"
        );
        assert_eq!(
            health["queues"]["archive_lag"]["backlog_dropped_total"], index,
            "{health}"
        );
    }
    server
        .stop()
        .expect("reap pressure server before restoring archive access");
    let stderr = std::fs::read_to_string(&server.stderr_path).unwrap();
    assert!(stderr.contains("message archive write project=idle-recovery; WBQ unavailable and archive journal write failed"), "{stderr}");
    assert!(
        stderr.contains(
            "message archive write project=idle-recovery; WBQ unavailable and retry backlog full"
        ),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read(&blocked_journal).unwrap(),
        b"retain journal obstruction"
    );
    std::fs::rename(
        &blocked_journal,
        env.tmp.path().join("pressure-journal.saved"),
    )
    .unwrap();
    drop(archive_lock);

    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    let rows = conn
        .query_sync(
            "SELECT id, created_ts, body_md, topic, thread_id FROM messages ORDER BY id",
            &[],
        )
        .unwrap();
    assert_eq!(
        rows.len(),
        7,
        "every accepted message must survive process death"
    );
    let mut expected = Vec::new();
    let mut newest = 0;
    for (row, accepted_id) in rows.iter().zip(&accepted_ids) {
        let message_id = row.get_named::<i64>("id").unwrap();
        assert_eq!(message_id, *accepted_id);
        assert_eq!(
            row.get_named::<String>("body_md").unwrap(),
            "Retain this accepted message."
        );
        assert_eq!(
            row.get_named::<String>("topic").unwrap(),
            "pressure-recovery"
        );
        assert_eq!(
            row.get_named::<String>("thread_id").unwrap(),
            "pressure-recovery"
        );
        let created_ts = row.get_named::<i64>("created_ts").unwrap();
        newest = newest.max(created_ts);
        let created = chrono::DateTime::from_timestamp_micros(created_ts).unwrap();
        expected.push((
            format!(
                "{}__idle-recovery__{message_id}.md",
                created.format("%Y/%m/%Y-%m-%dT%H-%M-%SZ")
            ),
            message_id,
        ));
    }
    conn.close_sync().unwrap();
    for (filename, _) in &expected {
        for location in [
            "messages",
            "agents/BlueLake/outbox",
            "agents/GreenStone/inbox",
        ] {
            assert!(
                !archive.root.join(location).join(filename).exists(),
                "the pressure phase must leave every accepted archive copy missing"
            );
        }
    }
    let wait_us = newest
        .saturating_add(31_000_000)
        .saturating_sub(mcp_agent_mail_db::now_micros());
    if wait_us > 0 {
        thread::sleep(Duration::from_micros(u64::try_from(wait_us).unwrap()));
    }
    assert_idle_stdio_reconciles(&env, &expected);
    for (filename, message_id) in &expected {
        let path = archive.root.join("messages").join(filename);
        let (metadata, body) = mcp_agent_mail_storage::read_message_file(&path).unwrap();
        assert_eq!(metadata["id"], *message_id);
        assert_eq!(metadata["topic"], "pressure-recovery");
        assert_eq!(metadata["thread_id"], "pressure-recovery");
        assert_eq!(metadata["to"], json!(["GreenStone"]));
        assert_eq!(body, "Retain this accepted message.");
        let canonical_bytes = std::fs::read(&path).unwrap();
        for mailbox in ["agents/BlueLake/outbox", "agents/GreenStone/inbox"] {
            assert_eq!(
                std::fs::read(archive.root.join(mailbox).join(filename)).unwrap(),
                canonical_bytes
            );
        }
    }
    assert_eq!(
        std::fs::read(unrelated).unwrap(),
        b"retain unrelated operator content"
    );
}

fn assert_idle_stdio_reconciles(env: &TestEnv, expected: &[(String, i64)]) {
    let stdout_path = env.tmp.path().join("stdio.stdout");
    let stderr_path = env.tmp.path().join("stdio.stderr");
    let mut child = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("AM_ATC_ENABLED", "false")
        .env("AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED", "true")
        .env("RETENTION_REPORT_ENABLED", "false")
        .env("QUOTA_ENABLED", "false")
        .current_dir(env.hostile_repo())
        .arg("serve-stdio")
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&stdout_path).unwrap())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .expect("start real stdio server");
    // No tool call, resend or read can trigger recovery in this session.
    let input = format!(
        "{}\n{}\n",
        initialize_request(),
        json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        })
    );
    let sent = child.stdin.as_mut().unwrap().write_all(input.as_bytes());
    let project = env.storage_root.join("projects/idle-recovery");
    let paths: Vec<_> = expected
        .iter()
        .flat_map(|(filename, _)| {
            [
                format!("messages/{filename}"),
                format!("agents/BlueLake/outbox/{filename}"),
                format!("agents/GreenStone/inbox/{filename}"),
            ]
        })
        .collect();
    // More than four messages need a second production maintenance tick:
    // ten-second startup delay plus the unchanged sixty-second cadence.
    let timeout_secs = if expected.len() > 4 { 105 } else { 45 };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut committed = false;
    while sent.is_ok() && Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if paths.iter().all(|path| project.join(path).is_file()) {
            committed = paths.iter().all(|path| {
                Command::new("git")
                    .arg("-C")
                    .arg(&project)
                    .args(["show", &format!("HEAD:projects/idle-recovery/{path}")])
                    .output()
                    .is_ok_and(|out| {
                        out.status.success()
                            && String::from_utf8_lossy(&out.stdout)
                                .contains("Retain this accepted message.")
                            && std::fs::read(project.join(path))
                                .is_ok_and(|bytes| bytes == out.stdout)
                    })
            });
            if committed {
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    // Reap our child before assertions, including the regression timeout path.
    drop(child.stdin.take());
    let _ = child.kill();
    child.wait().expect("reap stdio server");
    let stdout = std::fs::read_to_string(stdout_path).unwrap();
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(sent.is_ok(), "initialize write failed: {sent:?}; {stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| serde_json::from_str::<Value>(line)
                .is_ok_and(|response| response["id"] == 1 && response.get("result").is_some())),
        "MCP initialization failed: {stdout}; {stderr}"
    );
    assert!(
        committed,
        "idle stdio did not commit all archive copies: {stderr}"
    );
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string()).unwrap();
    for (_, message_id) in expected {
        let rows = conn
            .query_sync(
                "SELECT read_ts, ack_ts FROM message_recipients WHERE message_id = ?",
                &[SqlValue::BigInt(*message_id)],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
        assert_eq!(rows[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
    }
    conn.close_sync().unwrap();
}

#[test]
fn robot_overview_cold_processes_preserve_project_counts_after_mutations() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    conn.execute_raw("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE")
        .unwrap();
    let now = mcp_agent_mail_db::now_micros();
    for pid in 1..=50_i64 {
        insert_project(
            &conn,
            pid,
            &format!("project-{pid:02}"),
            &format!("/projects/{pid}"),
        );
        insert_agent(&conn, pid, pid, "Reader", "codex-cli", "gpt-5");
        for offset in 0..6_i64 {
            let id = pid * 10 + offset;
            insert_message(&conn, id, pid, pid, "overview fixture", "body");
            insert_recipient(&conn, id, pid);
            conn.execute_sync(
                "UPDATE messages SET importance = ?, ack_required = 1 WHERE id = ?",
                &[
                    SqlValue::Text(if offset < 2 { "urgent" } else { "normal" }.into()),
                    SqlValue::BigInt(id),
                ],
            )
            .unwrap();
            if offset >= 3 {
                conn.execute_sync(
                    "UPDATE message_recipients SET read_ts = ?, ack_ts = ? WHERE message_id = ?",
                    &[
                        SqlValue::BigInt(now),
                        SqlValue::BigInt(now),
                        SqlValue::BigInt(id),
                    ],
                )
                .unwrap();
            }
        }
        conn.execute_sync(
            "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts)
             VALUES (?, ?, ?, 'src/**', 1, 'overview', ?, ?)",
            &[SqlValue::BigInt(pid), SqlValue::BigInt(pid), SqlValue::BigInt(pid),
              SqlValue::BigInt(now), SqlValue::BigInt(now + 3_600_000_000)],
        ).unwrap();
    }
    insert_project(&conn, 51, "empty-project", "/projects/empty");
    // An active reservation alone must keep its missing project visible.
    conn.execute_sync(
        "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts)
         VALUES (100, 100, 1, 'orphan/**', 1, 'orphan', ?, ?)",
        &[SqlValue::BigInt(now), SqlValue::BigInt(now + 3_600_000_000)],
    ).unwrap();
    // Expired and ledger-released orphan leases must not invent projects.
    conn.execute_sync(
        "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts)
         VALUES (101, 101, 1, 'expired/**', 1, 'expired', ?, ?),
                (102, 102, 1, 'released/**', 1, 'released', ?, ?)",
        &[SqlValue::BigInt(now - 2_000_000), SqlValue::BigInt(now - 1_000_000),
          SqlValue::BigInt(now), SqlValue::BigInt(now + 3_600_000_000)],
    ).unwrap();
    conn.execute_sync(
        "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (102, ?)",
        &[SqlValue::BigInt(now)],
    )
    .unwrap();
    conn.execute_raw("COMMIT").unwrap();
    conn.close_sync().unwrap();

    let mut child_env = env.isolated_env();
    child_env.push(("AM_INTERFACE_MODE".into(), "cli".into()));
    let overview = |counts: bool| {
        let args = if counts {
            vec!["robot", "overview", "--counts", "--json"]
        } else {
            vec!["robot", "overview", "--json"]
        };
        let started = Instant::now();
        let out = run_am(&child_env, Some(env.hostile_repo()), &args, None);
        eprintln!(
            "GH274 cold CLI {args:?}: {:?}; binary={}",
            started.elapsed(),
            am_bin().display()
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut payload =
            serde_json::from_slice::<Value>(&out.stdout).expect("one overview JSON envelope");
        let object = payload.as_object_mut().expect("overview object");
        object.remove("_meta");
        object.remove("_alerts");
        object.remove("_actions");
        payload
    };
    let first = overview(false);
    let second = overview(false);
    assert_eq!(first, second, "separate CLI processes must agree");
    assert_eq!(first["project_count"], 52);
    let projects = first["projects"].as_array().unwrap();
    for pid in 1..=50 {
        let slug = format!("project-{pid:02}");
        let row = projects.iter().find(|row| row["slug"] == slug).unwrap();
        assert_eq!(row["unread"], 3);
        assert_eq!(row["urgent"], 2);
        assert_eq!(row["ack_overdue"], 3);
        assert_eq!(row["reservations"], 1);
    }
    let orphan = projects
        .iter()
        .find(|row| row["slug"] == "[unknown-project-100]")
        .unwrap();
    assert_eq!(orphan["reservations"], 1);
    assert_eq!(orphan["unread"], 0);
    let empty = projects
        .iter()
        .find(|row| row["slug"] == "empty-project")
        .unwrap();
    assert_eq!(empty["unread"], 0);
    assert_eq!(empty["reservations"], 0);
    assert_eq!(
        overview(true),
        json!({"project_count": 52, "unread": 150, "urgent": 100, "ack_overdue": 150})
    );

    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    insert_message(&conn, 999, 1, 1, "new message after cold polling", "body");
    insert_recipient(&conn, 999, 1);
    conn.execute_sync(
        "UPDATE message_recipients SET read_ts = ?, ack_ts = ? WHERE message_id = 10",
        &[SqlValue::BigInt(now), SqlValue::BigInt(now)],
    )
    .unwrap();
    conn.execute_sync(
        "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (1, ?)",
        &[SqlValue::BigInt(now)],
    )
    .unwrap();
    conn.close_sync().unwrap();
    let updated = overview(false);
    for row in updated["projects"].as_array().unwrap() {
        if row["slug"] == "project-01" {
            assert_eq!(row["unread"], 3);
            assert_eq!(row["urgent"], 1);
            assert_eq!(row["ack_overdue"], 2);
            assert_eq!(row["reservations"], 0);
        } else {
            let original = projects
                .iter()
                .find(|old| old["slug"] == row["slug"])
                .unwrap();
            assert_eq!(row, original, "unrelated projects must remain unchanged");
        }
    }
    assert_eq!(
        overview(true),
        json!({"project_count": 52, "unread": 150, "urgent": 99, "ack_overdue": 149})
    );
}

fn seed_startup_recovery_archive_only(env: &TestEnv) {
    let project_path = env.tmp.path().join("reconstructed-project");
    std::fs::create_dir_all(&project_path).expect("create reconstruct project path");
    let project_human_key = project_path.display().to_string();
    let project_slug = mcp_agent_mail_db::queries::generate_slug(&project_human_key);
    let project_dir = env.storage_root.join("projects").join(&project_slug);
    let sender_dir = project_dir.join("agents").join("Sender");
    let recipient_dir = project_dir.join("agents").join("Recipient");
    let message_dir = project_dir.join("messages").join("2026").join("05");
    std::fs::create_dir_all(&sender_dir).expect("create sender archive dir");
    std::fs::create_dir_all(&recipient_dir).expect("create recipient archive dir");
    std::fs::create_dir_all(&message_dir).expect("create message archive dir");
    std::fs::write(
        project_dir.join("project.json"),
        format!(
            r#"{{"slug":"{}","human_key":"{}"}}"#,
            project_slug, project_human_key
        ),
    )
    .expect("write reconstruct project metadata");
    std::fs::write(
        sender_dir.join("profile.json"),
        r#"{"name":"Sender","agent_name":"Sender","program":"codex-cli","model":"gpt-5","task_description":"startup reconstruct sender","inception_ts":"2026-05-12T00:00:00Z","last_active_ts":"2026-05-12T00:00:01Z"}"#,
    )
    .expect("write sender profile");
    std::fs::write(
        recipient_dir.join("profile.json"),
        r#"{"name":"Recipient","agent_name":"Recipient","program":"codex-cli","model":"gpt-5","task_description":"startup reconstruct recipient","inception_ts":"2026-05-12T00:00:02Z","last_active_ts":"2026-05-12T00:00:03Z"}"#,
    )
    .expect("write recipient profile");
    std::fs::write(
        message_dir.join("2026-05-12T00-00-04Z__startup-reconstruct__1.md"),
        r#"---json
{
  "id": 1,
  "from": "Sender",
  "from_agent": "Sender",
  "to": ["Recipient"],
  "cc": [],
  "bcc": [],
  "subject": "startup reconstruct replay",
  "importance": "normal",
  "ack_required": false,
  "thread_id": "startup-reconstruct",
  "created_ts": "2026-05-12T00:00:04Z",
  "attachments": []
}
---

reconstruct body
"#,
    )
    .expect("write reconstruct message archive");
}

fn insert_file_reservation(
    conn: &mcp_agent_mail_db::DbConn,
    id: i64,
    project_id: i64,
    agent_id: i64,
    path: &str,
    exclusive: bool,
    expires_ts: i64,
) {
    conn.execute_sync(
        "INSERT INTO file_reservations (\
            id, project_id, agent_id, path_pattern, exclusive, reason, \
            created_ts, expires_ts, released_ts\
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &[
            SqlValue::BigInt(id),
            SqlValue::BigInt(project_id),
            SqlValue::BigInt(agent_id),
            SqlValue::Text(path.to_string()),
            SqlValue::Bool(exclusive),
            SqlValue::Text("test".to_string()),
            SqlValue::BigInt(1_704_067_200_000_000),
            SqlValue::BigInt(expires_ts),
            SqlValue::Null,
        ],
    )
    .expect("insert file reservation");
}

fn insert_agent(
    conn: &mcp_agent_mail_db::DbConn,
    id: i64,
    project_id: i64,
    name: &str,
    program: &str,
    model: &str,
) {
    conn.execute_sync(
        "INSERT INTO agents (\
            id, project_id, name, program, model, task_description, inception_ts, last_active_ts, \
            attachments_policy, contact_policy\
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &[
            SqlValue::BigInt(id),
            SqlValue::BigInt(project_id),
            SqlValue::Text(name.to_string()),
            SqlValue::Text(program.to_string()),
            SqlValue::Text(model.to_string()),
            SqlValue::Text(String::new()),
            SqlValue::BigInt(1_704_067_200_000_000),
            SqlValue::BigInt(1_704_067_200_000_000),
            SqlValue::Text("auto".to_string()),
            SqlValue::Text("auto".to_string()),
        ],
    )
    .expect("insert agent");
}

fn init_git_repo(path: &Path) {
    std::fs::create_dir_all(path).expect("create git repo dir");
    let out = Command::new("git")
        .current_dir(path)
        .args(["init", "-b", "main"])
        .output()
        .expect("git init");
    assert!(
        out.status.success(),
        "git init failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn seed_projects_for_adopt(env: &TestEnv, same_repo: bool) -> (String, String, String, String) {
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");

    let source_slug = "source-proj".to_string();
    let target_slug = "target-proj".to_string();

    let (source_path, target_path) = if same_repo {
        let repo_root = env.tmp.path().join("workspace");
        init_git_repo(&repo_root);
        let src = repo_root.join("source");
        let dst = repo_root.join("target");
        std::fs::create_dir_all(&src).expect("create source path");
        std::fs::create_dir_all(&dst).expect("create target path");
        (src, dst)
    } else {
        let src_repo = env.tmp.path().join("source_repo");
        let dst_repo = env.tmp.path().join("target_repo");
        init_git_repo(&src_repo);
        init_git_repo(&dst_repo);
        (src_repo, dst_repo)
    };

    let source_key = source_path.canonicalize().expect("canonical source path");
    let target_key = target_path.canonicalize().expect("canonical target path");
    let source_key_str = source_key.display().to_string();
    let target_key_str = target_key.display().to_string();
    insert_project(&conn, 1, &source_slug, &source_key_str);
    insert_project(&conn, 2, &target_slug, &target_key_str);

    (source_slug, target_slug, source_key_str, target_key_str)
}

fn assert_success(
    env: &TestEnv,
    case: &str,
    cwd: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
) {
    let out = run_am(&env.base_env(), cwd, args, stdin);
    if out.status.success() {
        return;
    }
    write_artifact(case, args, &out);
    panic!(
        // ubs:ignore — integration helper fails after writing diagnostics for an unsuccessful candidate command
        "expected success for {case} args={args:?}, got status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn startup_recovery_artifacts_dir() -> PathBuf {
    repo_root().join("tests/artifacts/startup_recovery_crash_replay")
}

fn installed_binary_parity_artifacts_dir() -> PathBuf {
    repo_root().join("tests/artifacts/installed_binary_parity")
}

fn support_bundle_redaction_artifacts_dir() -> PathBuf {
    repo_root().join("tests/artifacts/support_bundle_redaction_adversarial")
}

fn stale_handoff_artifacts_dir() -> PathBuf {
    repo_root().join("tests/artifacts/stale_handoff_dashboard")
}

fn write_text_artifact(run_root: &Path, name: &str, content: &str) {
    std::fs::write(run_root.join(name), content).expect("write text artifact");
}

fn write_json_artifact(run_root: &Path, name: &str, value: &Value) {
    let content = serde_json::to_string_pretty(value).expect("serialize JSON artifact");
    write_text_artifact(run_root, name, &format!("{content}\n"));
}

fn robot_search_index_state<'a>(value: &'a Value, context: &str) -> &'a str {
    value
        .get("search_index")
        .or_else(|| value.get("data").and_then(|data| data.get("search_index")))
        .and_then(|search_index| search_index.get("state"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing robot search_index.state in {context}: {value}")) // ubs:ignore — test response assertion must reject missing state
}

fn robot_total_results(value: &Value, context: &str) -> u64 {
    value
        .get("total_results")
        .or_else(|| value.get("data").and_then(|data| data.get("total_results")))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing robot total_results in {context}: {value}")) // ubs:ignore — test response assertion must reject missing result count
}

fn doctor_non_ok_checks(value: &Value) -> Value {
    Value::Array(
        value
            .get("checks")
            .and_then(Value::as_array)
            .map(|checks| {
                checks
                    .iter()
                    .filter(|check| {
                        check
                            .get("status")
                            .and_then(Value::as_str)
                            .is_some_and(|status| status != "ok")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn doctor_non_environment_fail_checks(value: &Value) -> Value {
    Value::Array(
        value
            .get("checks")
            .and_then(Value::as_array)
            .map(|checks| {
                checks
                    .iter()
                    .filter(|check| {
                        check.get("status").and_then(Value::as_str) == Some("fail")
                            && check.get("category").and_then(Value::as_str) != Some("environment")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn doctor_check_status<'a>(value: &'a Value, check_name: &str) -> Option<&'a str> {
    value
        .get("checks")
        .and_then(Value::as_array)?
        .iter()
        .find(|check| check.get("check").and_then(Value::as_str) == Some(check_name))
        .and_then(|check| check.get("status"))
        .and_then(Value::as_str)
}

fn assert_doctor_mailbox_recovered(value: &Value, context: &str) {
    for check_name in [
        "database",
        "db_file_sanity",
        "pool_init",
        "foreign_key_integrity",
    ] {
        assert_eq!(
            doctor_check_status(value, check_name),
            Some("ok"),
            "{context}: expected {check_name} to be ok; non-ok checks:\n{}",
            serde_json::to_string_pretty(&doctor_non_ok_checks(value)).unwrap()
        );
    }

    let non_environment_failures = doctor_non_environment_fail_checks(value);
    assert!(
        non_environment_failures
            .as_array()
            .is_some_and(Vec::is_empty),
        "{context}: doctor reported non-environment failures after recovery:\n{}",
        serde_json::to_string_pretty(&non_environment_failures).unwrap()
    );
}

fn response_by_id(responses: &[Value], id: i64) -> Option<&Value> {
    responses
        .iter()
        .find(|response| response.get("id").and_then(Value::as_i64) == Some(id))
}

fn response_is_error(response: &Value) -> bool {
    response.get("error").is_some()
        || response
            .get("result")
            .and_then(|result| result.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

#[derive(Debug)]
struct InstalledParitySurface {
    id: &'static str,
    args: &'static [&'static str],
    required_paths: &'static [&'static str],
}

const INSTALLED_PARITY_SURFACES: &[InstalledParitySurface] = &[
    InstalledParitySurface {
        id: "doctor_check",
        args: &["doctor", "check", "--json"],
        required_paths: &[
            "forensic_timeline.schema",
            "forensic_timeline.current.binary_version",
            "forensic_timeline.current.schema_version",
            "forensic_timeline.current.storage_root",
            "forensic_timeline.current.database_path",
            "forensic_timeline.current.search_index_generation.state",
            "forensic_timeline.recent_recovery_runs",
            "forensic_timeline.artifacts",
            "forensic_timeline.next_actions",
        ],
    },
    InstalledParitySurface {
        id: "robot_status",
        args: &[
            "robot",
            "status",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        required_paths: &[
            "forensic_timeline.schema",
            "forensic_timeline.current.binary_version",
            "forensic_timeline.current.search_index_generation.state",
        ],
    },
    InstalledParitySurface {
        id: "robot_search",
        args: &["robot", "search", "parity-probe", "--format", "json"],
        required_paths: &["search_index.state"],
    },
];

fn parity_json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    (!current.is_null()).then_some(current)
}

fn redacted_parity_text(text: &str, storage_root: &Path, database_url: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("bearer")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("token")
    {
        return "<redacted>".to_string();
    }

    let mut redacted = text.replace(&repo_root().display().to_string(), "<repo_root>");
    redacted = redacted.replace(&storage_root.display().to_string(), "<storage_root>");
    redacted.replace(database_url, "<database_url>")
}

fn redacted_parity_value(value: Option<&Value>, storage_root: &Path, database_url: &str) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => {
            Value::String(redacted_parity_text(text, storage_root, database_url))
        }
        Some(Value::Array(items)) => Value::Array(
            items
                .iter()
                .map(|item| redacted_parity_value(Some(item), storage_root, database_url))
                .collect(),
        ),
        Some(Value::Object(map)) => Value::Object(
            map.iter()
                .map(|(key, item)| {
                    (
                        key.clone(),
                        redacted_parity_value(Some(item), storage_root, database_url),
                    )
                })
                .collect(),
        ),
        Some(other) => other.clone(),
    }
}

fn parity_version(outputs: &Value) -> Value {
    parity_json_path(
        outputs,
        "doctor_check.forensic_timeline.current.binary_version",
    )
    .cloned()
    .unwrap_or(Value::Null)
}

fn source_git_commit() -> Value {
    let output = Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(repo_root())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if commit.is_empty() {
                Value::Null
            } else {
                Value::String(commit)
            }
        }
        _ => Value::Null,
    }
}

fn installed_binary_parity_report(
    source_binary: &Path,
    installed_binary: &Path,
    storage_root: &Path,
    database_url: &str,
    source_outputs: &Value,
    installed_outputs: &Value,
) -> Value {
    let mut checks = Vec::new();
    for surface in INSTALLED_PARITY_SURFACES {
        let source_surface = source_outputs.get(surface.id).unwrap_or(&Value::Null);
        let installed_surface = installed_outputs.get(surface.id).unwrap_or(&Value::Null);
        for path in surface.required_paths {
            let source_value = parity_json_path(source_surface, path);
            let installed_value = parity_json_path(installed_surface, path);
            let status = match (source_value, installed_value) {
                (Some(source), Some(installed)) if source == installed => "pass",
                (Some(_), Some(_)) => "value_mismatch",
                (Some(_), None) => "installed_missing",
                (None, Some(_)) => "source_missing",
                (None, None) => "missing_both",
            };
            checks.push(json!({
                "surface": surface.id,
                "json_path": path,
                "status": status,
                "source_value": redacted_parity_value(source_value, storage_root, database_url),
                "installed_value": redacted_parity_value(installed_value, storage_root, database_url),
            }));
        }
    }

    let passed = checks
        .iter()
        .all(|check| check.get("status").and_then(Value::as_str) == Some("pass"));
    let commands: Vec<Value> = INSTALLED_PARITY_SURFACES
        .iter()
        .map(|surface| {
            json!({
                "surface": surface.id,
                "source_command": std::iter::once(redacted_parity_text(
                    &source_binary.display().to_string(),
                    storage_root,
                    database_url,
                ))
                .chain(surface.args.iter().map(|arg| (*arg).to_string()))
                .collect::<Vec<_>>(),
                "installed_command": std::iter::once(redacted_parity_text(
                    &installed_binary.display().to_string(),
                    storage_root,
                    database_url,
                ))
                .chain(surface.args.iter().map(|arg| (*arg).to_string()))
                .collect::<Vec<_>>(),
            })
        })
        .collect();

    json!({
        "schema": "installed-binary-parity.v1",
        "bead": "br-idea-wizard-swarm-reliability-2ac6x.4",
        "passed": passed,
        "metadata": {
            "source_binary": redacted_parity_text(
                &source_binary.display().to_string(),
                storage_root,
                database_url,
            ),
            "source_version": parity_version(source_outputs),
            "source_git_commit": source_git_commit(),
            "installed_binary": redacted_parity_text(
                &installed_binary.display().to_string(),
                storage_root,
                database_url,
            ),
            "installed_version": parity_version(installed_outputs),
            "installed_git_commit": Value::Null,
            "storage_root": "<storage_root>",
            "database_url": "<database_url>",
            "database_path": "<database_path>",
        },
        "commands": commands,
        "checks": checks,
    })
}

fn collect_installed_parity_outputs(binary: &Path, env: &TestEnv) -> Value {
    let mut outputs = serde_json::Map::new();
    for surface in INSTALLED_PARITY_SURFACES {
        let out = run_am_binary(
            binary,
            &env.base_env(),
            Some(env.tmp.path()),
            surface.args,
            None,
        );
        assert!(
            out.status.success(),
            "{} parity command failed for {}\nstdout:\n{}\nstderr:\n{}",
            surface.id,
            binary.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
            panic!(
                // ubs:ignore — parity integration helper must fail if a candidate emits invalid JSON
                "{} parity command emitted invalid JSON for {}: {error}\nstdout:\n{}",
                surface.id,
                binary.display(),
                String::from_utf8_lossy(&out.stdout)
            )
        });
        outputs.insert(surface.id.to_string(), parsed);
    }
    Value::Object(outputs)
}

fn run_startup_server_once(env: &TestEnv) -> TimedProcessOutput {
    run_startup_server_once_at(env, env.tmp.path())
}

fn run_startup_server_once_at(env: &TestEnv, cwd: &Path) -> TimedProcessOutput {
    let env_vars = env.isolated_env();
    run_startup_server_once_at_with_env(&env_vars, cwd)
}

fn run_startup_server_once_at_with_env(
    env_vars: &[(String, String)],
    cwd: &Path,
) -> TimedProcessOutput {
    let startup_args = ["serve-stdio"];
    run_am_with_timeout(env_vars, Some(cwd), &startup_args, Duration::from_secs(60))
}

#[test]
fn capabilities_json_exposes_agent_contract() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["capabilities", "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact("capabilities_json", &["capabilities", "--json"], &out);
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["schema_version"].as_str(), Some("am.capabilities.v1"));
    assert_eq!(
        value["primary_agent_surfaces"]["capabilities"].as_str(),
        Some("am capabilities --json")
    );
    assert_eq!(
        value["primary_agent_surfaces"]["agent_cockpit"].as_str(),
        Some("am agent start --json")
    );
    assert_eq!(
        value["primary_agent_surfaces"]["status"].as_str(),
        Some("am status --project /abs/path --agent AGENT_NAME --json")
    );
    let exit_codes = value["exit_codes"]
        .as_array()
        .expect("exit_codes should be an array");
    assert!(
        exit_codes.iter().any(|entry| {
            entry["code"].as_i64() == Some(i64::from(mcp_agent_mail_cli::LEGACY_AM_SERVE_EXIT_CODE))
                && entry["meaning"]
                    .as_str()
                    .is_some_and(|meaning| meaning.contains("legacy CLI subcommand migration"))
        }),
        "capabilities should expose the legacy am serve migration exit code"
    );
    let primary_surfaces = value["primary_agent_surfaces"]
        .as_object()
        .expect("primary_agent_surfaces should be an object");
    assert!(
        primary_surfaces.values().all(|command| {
            let command = command.as_str().unwrap_or_default();
            !command.contains('<') && !command.contains('>')
        }),
        "machine-readable command recipes should avoid shell metacharacter placeholders"
    );
    let commands = value["commands"]
        .as_array()
        .expect("commands should be an array");
    let corrections = value["mcp_tool_cli_corrections"]
        .as_array()
        .expect("mcp_tool_cli_corrections should be an array");
    for expected in mcp_agent_mail_cli::mcp_tool_cli_corrections() {
        let actual = corrections
            .iter()
            .find(|entry| entry["cli"].as_str() == Some(expected.cli))
            .unwrap_or_else(|| panic!("missing correction for {}", expected.cli));
        let attempted_names = actual["attempted_names"]
            .as_array()
            .expect("attempted_names should be an array");
        for attempted in expected.attempted_names {
            assert!(
                attempted_names
                    .iter()
                    .any(|value| value.as_str() == Some(*attempted)),
                "capabilities correction for {} should include attempted name {}",
                expected.cli,
                attempted
            );
        }
        assert_eq!(actual["mcp_tool"].as_str(), expected.mcp_tool);
    }
    assert!(
        commands.iter().any(|command| {
            command["name"].as_str() == Some("robot status")
                && command["recommended_for_agents"].as_bool() == Some(true)
                && command["supports_json_flag"].as_bool() == Some(true)
        }),
        "robot status should be present, agent-recommended, and advertise --json"
    );
    assert!(
        commands.iter().any(|command| {
            command["name"].as_str() == Some("robot")
                && command["supports_json_flag"].as_bool() == Some(true)
                && command["output_formats"].as_array().is_some_and(|formats| {
                    formats == &vec![Value::from("toon"), Value::from("json"), Value::from("md")]
                })
        }),
        "robot parent command should advertise robot formats, not generic table output"
    );
    assert!(
        commands.iter().any(|command| {
            command["name"].as_str() == Some("status")
                && command["recommended_for_agents"].as_bool() == Some(true)
        }),
        "top-level status alias should be present and marked agent-recommended"
    );
    assert!(
        commands
            .iter()
            .any(|command| command["name"].as_str() == Some("robot-docs guide")),
        "robot-docs guide should be present in the command catalog"
    );
}

#[test]
fn root_help_exposes_mcp_tool_correction_catalog() {
    let env = TestEnv::new();
    let out = run_am(&env.base_env(), Some(env.tmp.path()), &["--help"], None);
    if !out.status.success() {
        write_artifact("root_help", &["--help"], &out);
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8(out.stdout).expect("stdout should be utf-8");
    assert!(stdout.contains("MCP tool-name corrections:"));
    let compact_stdout = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    for correction in mcp_agent_mail_cli::mcp_tool_cli_corrections() {
        let compact_cli = correction
            .cli
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            compact_stdout.contains(&compact_cli),
            "root help should expose correction `{}`.\nstdout:\n{}",
            correction.cli,
            stdout
        );
        for attempted in correction.attempted_names {
            assert!(
                stdout.contains(attempted),
                "root help should mention MCP-style attempted name `{attempted}`"
            );
        }
    }
}

#[test]
fn robot_status_accepts_json_shorthand() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["robot", "status", "--json", "--help"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "robot_status_json_help",
            &["robot", "status", "--json", "--help"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8(out.stdout).expect("stdout should be utf-8");
    assert!(
        stdout.contains("--json"),
        "robot status help should document --json shorthand"
    );
}

#[test]
fn tooling_directory_json_exposes_mcp_tool_corrections() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["tooling", "directory", "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "tooling_directory_json",
            &["tooling", "directory", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let corrections = value["mcp_tool_cli_corrections"]
        .as_array()
        .expect("mcp_tool_cli_corrections should be an array");
    for expected in mcp_agent_mail_cli::mcp_tool_cli_corrections() {
        assert!(
            corrections
                .iter()
                .any(|entry| entry["cli"].as_str() == Some(expected.cli)),
            "tooling directory should expose correction `{}`",
            expected.cli
        );
    }
}

#[test]
fn robot_status_markdown_rejection_is_usage_error() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["robot", "status", "--format", "md"],
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "invalid robot format should exit as usage error\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8(out.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("usage error")
            && stderr.contains("--format md is only supported for `am robot thread`"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn agent_start_json_surfaces_first_turn_cockpit() {
    let env = TestEnv::new();
    let project = env.tmp.path().display().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--project",
            &project,
            "--agent",
            "BlueLake",
            "--program",
            "codex-cli",
            "--model",
            "gpt-5.5",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact("agent_start_json", &["agent", "start", "--json"], &out);
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["schema_version"].as_str(), Some("am.agent_start.v1"));
    assert_eq!(value["project"]["key"].as_str(), Some(project.as_str()));
    assert_eq!(value["agent"]["name"].as_str(), Some("BlueLake"));
    assert_eq!(value["readiness"]["agent_ready"].as_bool(), Some(true));
    let expected_status = format!("am status --project {project} --agent BlueLake --json");
    assert_eq!(
        value["commands"]["status"].as_str(),
        Some(expected_status.as_str())
    );
    let next_actions = value["next_actions"]
        .as_array()
        .expect("next_actions should be an array");
    assert!(
        next_actions
            .iter()
            .any(|action| action["id"].as_str() == Some("check_status")),
        "agent start should recommend checking status"
    );
}

#[test]
fn agent_start_json_reports_resolved_runtime_config() {
    let env = TestEnv::new();
    let project = env.tmp.path().display().to_string();
    let mut env_vars = env.base_env();
    env_vars.retain(|(key, _)| {
        !matches!(
            key.as_str(),
            "HTTP_HOST" | "HTTP_PORT" | "HTTP_PATH" | "HTTP_BEARER_TOKEN"
        )
    });
    env_vars.extend([
        ("HTTP_HOST".to_string(), "0.0.0.0".to_string()),
        ("HTTP_PORT".to_string(), "9123".to_string()),
        ("HTTP_PATH".to_string(), "api".to_string()),
        ("HTTP_BEARER_TOKEN".to_string(), "test-token".to_string()),
    ]);

    let out = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--project",
            &project,
            "--agent",
            "BlueLake",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_runtime_config",
            &["agent", "start", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["runtime"]["http_host"].as_str(), Some("0.0.0.0"));
    assert_eq!(value["runtime"]["http_port"].as_str(), Some("9123"));
    assert_eq!(value["runtime"]["http_path"].as_str(), Some("/api/"));
    assert_eq!(
        value["runtime"]["http_url"].as_str(),
        Some("http://127.0.0.1:9123/api/")
    );
    assert_eq!(
        value["runtime"]["bearer_token_configured"].as_bool(),
        Some(true)
    );
    assert_eq!(value["runtime"]["auth_enabled"].as_bool(), Some(true));
    assert_eq!(value["runtime"]["http_jwt_enabled"].as_bool(), Some(false));
    let expected_database_url = env.database_url();
    assert_eq!(
        value["runtime"]["database_url"].as_str(),
        Some(expected_database_url.as_str())
    );
}

#[test]
fn agent_start_json_reports_jwt_auth_mode() {
    let env = TestEnv::new();
    let project = env.tmp.path().display().to_string();
    let mut env_vars = env.hermetic_env();
    env_vars.extend([
        ("DATABASE_URL".to_string(), env.database_url()),
        (
            "STORAGE_ROOT".to_string(),
            env.storage_root.display().to_string(),
        ),
        (
            "AM_ALLOW_EPHEMERAL_PROJECT_ROOTS".to_string(),
            "1".to_string(),
        ),
        ("HTTP_JWT_ENABLED".to_string(), "true".to_string()),
        ("HTTP_JWT_SECRET".to_string(), "test-secret".to_string()),
    ]);

    let out = run_am_hermetic(
        &env_vars,
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--project",
            &project,
            "--agent",
            "BlueLake",
            "--json",
        ],
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_jwt_auth_mode",
            &["agent", "start", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["runtime"]["auth_enabled"].as_bool(), Some(true));
    assert_eq!(value["runtime"]["http_jwt_enabled"].as_bool(), Some(true));
    assert_eq!(
        value["runtime"]["bearer_token_configured"].as_bool(),
        Some(false)
    );
}

#[test]
fn agent_start_json_missing_agent_uses_shell_safe_placeholder() {
    let env = TestEnv::new();
    let project = env.tmp.path().display().to_string();
    let mut env_vars = env.base_env();
    // Empty, not absent: `run_am` inherits the caller's environment, and an
    // agent's shell exports AGENT_NAME (br-3w116).
    env_vars.retain(|(key, _)| !matches!(key.as_str(), "AGENT_NAME" | "AGENT_MAIL_AGENT"));
    env_vars.push(("AGENT_NAME".to_string(), String::new()));
    env_vars.push(("AGENT_MAIL_AGENT".to_string(), String::new()));

    let out = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &["agent", "start", "--project", &project, "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_missing_agent_placeholder",
            &["agent", "start", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["agent"]["source"].as_str(), Some("missing"));
    assert_eq!(value["readiness"]["agent_ready"].as_bool(), Some(false));
    let expected_status = format!("am status --project {project} --agent AGENT_NAME --json");
    assert_eq!(
        value["commands"]["status"].as_str(),
        Some(expected_status.as_str())
    );
    let serialized = serde_json::to_string(&value).expect("serialize agent start JSON");
    assert!(
        !serialized.contains("<AgentName>") && !serialized.contains("<thread_id>"),
        "agent start JSON should avoid shell metacharacter placeholders"
    );
}

#[test]
fn agent_start_fix_idempotently_registers_identity() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    std::fs::create_dir_all(&env.storage_root).expect("create storage root");
    let project_root = env.tmp.path().join("agent-fix-project");
    std::fs::create_dir_all(&project_root).expect("create project root");
    let project_key = project_root.display().to_string();

    for _ in 0..2 {
        let out = run_am(
            &env.base_env(),
            Some(env.tmp.path()),
            &[
                "agent",
                "start",
                "--fix",
                "--project",
                &project_key,
                "--agent",
                "BlueLake",
                "--program",
                "codex-cli",
                "--model",
                "gpt-5",
                "--json",
            ],
            None,
        );
        if !out.status.success() {
            write_artifact(
                "agent_start_fix_registers_identity",
                &["agent", "start", "--fix", "--json"],
                &out,
            );
            panic!(
                "expected success\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        assert_eq!(value["fix"]["requested"].as_bool(), Some(true));
        assert_eq!(value["fix"]["status"].as_str(), Some("applied"));
        let action_ids: Vec<_> = value["fix"]["actions"]
            .as_array()
            .expect("fix actions")
            .iter()
            .filter_map(|action| action["id"].as_str())
            .collect();
        assert_eq!(
            action_ids,
            vec!["ensure_project", "register_agent", "inbox_probe"]
        );
    }

    let list = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["agents", "list", "-p", &project_key, "--json"],
        None,
    );
    if !list.status.success() {
        write_artifact(
            "agent_start_fix_agents_list",
            &["agents", "list", "-p", "--json"],
            &list,
        );
        panic!(
            "expected agents list success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&list.stdout),
            String::from_utf8_lossy(&list.stderr)
        );
    }
    let agents: Value = serde_json::from_slice(&list.stdout).expect("valid agents JSON");
    let rows = agents.as_array().expect("agents list array");
    assert_eq!(
        rows.len(),
        1,
        "re-running --fix should not duplicate agents"
    );
    assert_eq!(rows[0]["name"].as_str(), Some("BlueLake"));
}

#[test]
fn agent_start_fix_blocks_without_safe_prerequisites() {
    let env = TestEnv::new();
    let mut env_vars = env.base_env();
    // Empty, not absent: see agent_start_json_missing_agent_uses_shell_safe_placeholder.
    env_vars.retain(|(key, _)| !matches!(key.as_str(), "AGENT_NAME" | "AGENT_MAIL_AGENT"));
    env_vars.push(("AGENT_NAME".to_string(), String::new()));
    env_vars.push(("AGENT_MAIL_AGENT".to_string(), String::new()));

    let out = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--fix",
            "--project",
            "relative-project",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_fix_blocked_prerequisites",
            &["agent", "start", "--fix", "--json"],
            &out,
        );
        panic!(
            "expected blocked report with success exit\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["fix"]["requested"].as_bool(), Some(true));
    assert_eq!(value["fix"]["status"].as_str(), Some("blocked"));
    assert!(
        value["fix"]["blocked_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("existing absolute path")),
        "blocked fix should explain the project preflight failure"
    );
}

#[test]
fn agent_start_json_reports_stale_mcp_endpoint() {
    let env = TestEnv::new();
    let project = env.tmp.path().display().to_string();
    let port = unused_loopback_port().to_string();
    let mut env_vars = env.base_env();
    env_vars.retain(|(key, _)| key != "HTTP_PORT");
    env_vars.push(("HTTP_PORT".to_string(), port.clone()));

    let out = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--project",
            &project,
            "--agent",
            "BlueLake",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_stale_mcp_endpoint",
            &["agent", "start", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let mcp_check = json_check(&value, "mcp_endpoint");
    let expected_url = format!("http://127.0.0.1:{port}/mcp/");
    assert_eq!(mcp_check["status"].as_str(), Some("fail"));
    assert!(
        mcp_check["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("no listener is present")),
        "stale endpoint check should explain the missing listener"
    );
    assert_eq!(mcp_check["command"].as_str(), Some("am doctor health"));
    assert_eq!(
        value["runtime"]["http_url"].as_str(),
        Some(expected_url.as_str())
    );
}

#[test]
fn bare_am_no_args_noninteractive_emits_status_surface() {
    let env = TestEnv::new();
    let out = run_am(&env.isolated_env(), Some(env.tmp.path()), &[], None);
    if !out.status.success() {
        write_artifact("bare_am_no_args_status_surface", &[], &out);
        panic!(
            "expected bare am success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Missing command") && !stderr.contains("Usage:"),
        "bare am must not emit generic usage/missing-command text; stderr:\n{stderr}"
    );

    let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "bare am stdout must be JSON: {error}\nstdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(value["_meta"]["command"].as_str(), Some("am"));
    assert_eq!(value["schema_version"].as_str(), Some("am.bare_status.v1"));
    assert_eq!(value["mode"].as_str(), Some("cli"));
    assert_eq!(value["binary"]["name"].as_str(), Some("am"));
    assert_eq!(
        value["binary"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(
        value["binary"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("/am") || path.ends_with("\\am.exe")),
        "binary path should identify the resolved am executable: {value}"
    );
    assert_eq!(
        value["runtime"]["storage_root"].as_str(),
        Some(env.storage_root.to_string_lossy().as_ref())
    );
    assert_eq!(
        value["runtime"]["database_path"].as_str(),
        Some(env.db_path.to_string_lossy().as_ref())
    );
    assert_eq!(
        value["service"]["http_url"].as_str(),
        Some("http://127.0.0.1:1/mcp/")
    );
    assert_eq!(
        value["doctor_health"]["command"].as_str(),
        Some("am doctor health")
    );
    assert!(
        value["top_commands"]
            .as_array()
            .is_some_and(|commands| commands.iter().any(|command| command == "am status --json")),
        "top commands should include the obvious status command: {value}"
    );
    assert!(
        value["_actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == "am doctor health")),
        "actions should include doctor health: {value}"
    );
}

#[test]
fn agent_start_json_reports_active_reservation_conflicts() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let project_root = env.tmp.path().join("agent-conflict-project");
    std::fs::create_dir_all(&project_root).expect("create project root");
    let project_key = project_root.display().to_string();
    insert_project(&conn, 1, "agent-conflict-project", &project_key);
    insert_agent(&conn, 1, 1, "BlueLake", "codex-cli", "gpt-5");
    insert_agent(&conn, 2, 1, "GreenCastle", "codex-cli", "gpt-5");
    let far_future = mcp_agent_mail_db::timestamps::now_micros() + 3_600_000_000;
    insert_file_reservation(&conn, 1, 1, 2, "src/**", true, far_future);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "agent",
            "start",
            "--project",
            &project_key,
            "--agent",
            "BlueLake",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agent_start_reservation_conflicts",
            &["agent", "start", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let reservation_check = json_check(&value, "reservation_conflicts");
    assert_eq!(reservation_check["status"].as_str(), Some("warn"));
    assert!(
        reservation_check["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("GreenCastle on src/**")),
        "reservation conflict detail should name the holder and pattern"
    );
    assert!(
        reservation_check["command"]
            .as_str()
            .is_some_and(|command| command.contains("am reservations --project")),
        "reservation conflict check should include the inspection command"
    );
}

#[test]
fn robot_docs_guide_prints_agent_handbook() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["robot-docs", "guide"],
        None,
    );
    if !out.status.success() {
        write_artifact("robot_docs_guide", &["robot-docs", "guide"], &out);
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8(out.stdout).expect("stdout should be utf-8");
    assert!(stdout.contains("am agent start --json"));
    assert!(stdout.contains("am capabilities --json"));
    assert!(stdout.contains("am status --project /abs/path --agent AGENT_NAME"));
    assert!(stdout.contains("am tooling schemas --json"));
    assert!(stdout.contains("Broadcast send_message is intentionally unsupported."));
    assert!(
        !stdout.contains("<AgentName>") && !stdout.contains("<thread_id>"),
        "rendered guide should not emit shell metacharacter placeholders"
    );
}

#[test]
fn robot_docs_guide_json_exposes_precise_schema() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["robot-docs", "guide", "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "robot_docs_guide_json",
            &["robot-docs", "guide", "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        value["schema_version"].as_str(),
        Some("am.robot_docs.guide.v1")
    );
    assert!(
        value["quick_start"]
            .as_array()
            .is_some_and(|commands| commands
                .iter()
                .any(|command| command.as_str() == Some("am agent start --json"))),
        "guide should include the first-turn cockpit in quick_start"
    );
    let serialized = serde_json::to_string(&value).expect("serialize guide JSON");
    assert!(
        !serialized.contains("<AgentName>")
            && !serialized.contains("<thread_id>")
            && !serialized.contains("<query>")
            && !serialized.contains("<id>")
            && !serialized.contains("<iso8601>"),
        "guide JSON should avoid shell metacharacter placeholders"
    );
}

#[test]
fn migrate_then_list_projects_json_smoke() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    assert_success(&env, "migrate", Some(env.tmp.path()), &["migrate"], None);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["list-projects", "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact("list_projects_json", &["list-projects", "--json"], &out);
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(
        value.is_array(),
        "expected JSON array, got: {}",
        serde_json::to_string_pretty(&value).unwrap()
    );
}

#[test]
fn agents_list_json_by_human_key_smoke() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");

    let project_root = env.tmp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("create project root");
    let project_key = project_root.display().to_string();

    insert_project(&conn, 1, "tmp-project", &project_key);
    insert_agent(&conn, 1, 1, "BlueLake", "codex-cli", "gpt-5");
    drop(conn);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["agents", "list", "-p", &project_key, "--json"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "agents_list_json_by_human_key",
            &["agents", "list", "-p", &project_key, "--json"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let rows = value
        .as_array()
        .expect("agents list should be a JSON array");
    assert_eq!(rows.len(), 1, "expected exactly one agent row");
    assert_eq!(rows[0]["name"].as_str(), Some("BlueLake"));
}

#[test]
fn macros_start_session_json_smoke() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    std::fs::create_dir_all(&env.storage_root).expect("create storage root");

    let project_root = env.tmp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("create project root");
    let project_key = project_root.display().to_string();

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "macros",
            "start-session",
            "-p",
            &project_key,
            "--program",
            "codex-cli",
            "--model",
            "gpt-5",
            "--task",
            "integration smoke",
            "--json",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "macros_start_session_json_smoke",
            &[
                "macros",
                "start-session",
                "-p",
                &project_key,
                "--program",
                "codex-cli",
                "--model",
                "gpt-5",
                "--task",
                "integration smoke",
                "--json",
            ],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        value["project"]["human_key"].as_str(),
        Some(project_key.as_str())
    );
    assert!(
        value["agent"]["name"]
            .as_str()
            .is_some_and(|name| !name.is_empty()),
        "expected non-empty agent name"
    );
    assert!(
        value["inbox"].is_array(),
        "expected inbox array in start-session response"
    );
    assert!(value["agent"].get("registration_token").is_none());
    assert_eq!(value["agent"]["registration_token_returned"], false);
}

#[test]
fn macros_save_tokens_privately_before_rendering_all_formats() {
    let env = TestEnv::new();
    let project = env.hostile_repo().to_str().unwrap();
    let vars = env.isolated_env();
    let run = |args: &[&str]| run_am_hermetic(&vars, Some(env.hostile_repo()), args);
    for verb in ["start-session", "prepare-thread"] {
        for format in ["json", "toon", "table"] {
            for show in [false, true] {
                let name = format!("{verb}-{format}-{show}");
                let mut args = vec![
                    "macros",
                    verb,
                    "--project",
                    project,
                    "--program",
                    "codex-cli",
                    "--model",
                    "test",
                    "--agent-name",
                    &name,
                    "--format",
                    format,
                ];
                if verb == "prepare-thread" {
                    args.extend(["--thread-id", "test-thread"]);
                }
                if show {
                    args.push("--show-token");
                }
                let out = run(&args);
                assert!(out.status.success(), "{verb} failed in {format}");
                let token = stored_registration_token(&env, &name);
                assert!(!String::from_utf8_lossy(&out.stderr).contains(&token));
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout).contains(&token),
                    show,
                    "{verb} in {format}"
                );
                if format == "json" && !show {
                    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
                    assert!(value["agent"].get("registration_token").is_none());
                    assert_eq!(value["agent"]["registration_token_returned"], false);
                }
                // A second process must be able to use the privately saved
                // credential even when it was omitted from the macro output.
                let revoked = run(&[
                    "agents",
                    "revoke-token",
                    "--project",
                    project,
                    "--agent",
                    &name,
                    "--json",
                ]);
                assert!(revoked.status.success(), "missing saved token for {name}");
                assert!(!String::from_utf8_lossy(&revoked.stdout).contains(&token));
                assert!(!String::from_utf8_lossy(&revoked.stderr).contains(&token));
            }
        }
    }
}

#[test]
fn guard_install_status_uninstall_smoke() {
    let env = TestEnv::new();
    let repo = env.tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");

    // Guard expects a git repo (hooks dir lives under .git/hooks by default).
    let git = Command::new("git")
        .current_dir(&repo)
        .args(["init", "-b", "main"])
        .output()
        .expect("git init");
    assert!(
        git.status.success(),
        "git init failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&git.stdout),
        String::from_utf8_lossy(&git.stderr)
    );

    let repo_str = repo.to_string_lossy().to_string();

    // Install.
    let install_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["guard", "install", "my-project", &repo_str],
        None,
    );
    assert!(
        install_out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&install_out.stdout),
        String::from_utf8_lossy(&install_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&install_out.stdout).contains("Guard installed successfully."),
        "missing success marker"
    );
    let precommit = repo.join(".git").join("hooks").join("pre-commit");
    assert!(
        precommit.exists(),
        "expected hook at {}",
        precommit.display()
    );
    let precommit_body = std::fs::read_to_string(&precommit).expect("read pre-commit hook");
    assert!(
        precommit_body.contains("mcp-agent-mail chain-runner (pre-commit)"),
        "unexpected pre-commit body:\n{precommit_body}"
    );

    // Status.
    let status_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["guard", "status", &repo_str],
        None,
    );
    assert!(
        status_out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&status_out.stdout).contains("Guard Status:"),
        "expected status header"
    );

    // Uninstall.
    let uninstall_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["guard", "uninstall", &repo_str],
        None,
    );
    assert!(
        uninstall_out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&uninstall_out.stdout),
        String::from_utf8_lossy(&uninstall_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&uninstall_out.stdout).contains("Guard uninstalled successfully."),
        "missing uninstall success marker"
    );
}

#[test]
fn guard_check_conflict_exits_1_when_not_advisory() {
    let env = TestEnv::new();
    let repo_str = guard_repo_with_foreign_reservation(&env);
    let out = run_am(
        &guard_blocking_env(&env),
        Some(env.tmp.path()),
        &["guard", "check", "--repo", &repo_str],
        Some(b"foo.txt\n"),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1 on conflict\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("CONFLICT: pattern"),
        "expected conflict marker in stderr, got:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn guard_check_advisory_does_not_exit_1() {
    let env = TestEnv::new();
    let repo_str = guard_repo_with_foreign_reservation(&env);
    let out = run_am(
        &guard_blocking_env(&env),
        Some(env.tmp.path()),
        &["guard", "check", "--advisory", "--repo", &repo_str],
        Some(b"foo.txt\n"),
    );
    assert!(
        out.status.success(),
        "expected success with --advisory\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("CONFLICT: pattern"),
        "expected conflict marker in stderr, got:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Without an agent identity the guard cannot tell whose reservations are
/// foreign: warn mode (which never blocks) says nothing was checked and
/// exits 0, while enforcing mode still refuses.
#[test]
fn guard_check_without_identity_warns_in_warn_mode_and_fails_when_enforcing() {
    for (mode, warned) in [("warn", true), ("block", false)] {
        let env = TestEnv::new();
        let repo_str = guard_repo_with_foreign_reservation(&env);
        let mut child_env: Vec<_> = guard_blocking_env(&env)
            .into_iter()
            .filter(|(var, _)| var != "AGENT_NAME")
            .collect();
        child_env.push(("AGENT_MAIL_GUARD_MODE".to_string(), mode.to_string()));
        let out = run_am(
            &child_env,
            Some(env.tmp.path()),
            &["guard", "check", "--repo", &repo_str],
            Some(b"foo.txt\n"),
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), warned, "{mode}: stderr:\n{stderr}");
        assert_eq!(
            stderr.contains("no agent identity"),
            warned,
            "{mode}: stderr:\n{stderr}"
        );
    }
}

/// An archive root holding one active exclusive reservation on `foo.txt` by
/// another agent.
fn guard_repo_with_foreign_reservation(env: &TestEnv) -> String {
    let repo = env.tmp.path().join("archive_root");
    std::fs::create_dir_all(repo.join("file_reservations")).expect("create file_reservations dir");
    let reservation = serde_json::json!({
        "path_pattern": "foo.txt",
        "agent_name": "OtherAgent",
        "exclusive": true,
        "expires_ts": "2999-01-01T00:00:00Z",
        "released_ts": serde_json::Value::Null,
    });
    std::fs::write(
        repo.join("file_reservations").join("res.json"),
        serde_json::to_string_pretty(&reservation).unwrap(),
    )
    .expect("write reservation");
    repo.to_string_lossy().to_string()
}

/// The guard switches pinned to "enforce", so a value exported in the shell
/// running the tests (the hook's own refusal suggests
/// AGENT_MAIL_GUARD_MODE=warn) cannot flip these results.
fn guard_blocking_env(env: &TestEnv) -> Vec<(String, String)> {
    let mut child_env = env.base_env();
    for (var, value) in [
        ("AGENT_MAIL_BYPASS", "0"),
        ("AGENT_MAIL_GUARD_MODE", "block"),
        ("FILE_RESERVATIONS_ENFORCEMENT_ENABLED", "true"),
    ] {
        child_env.push((var.to_string(), value.to_string()));
    }
    child_env
}

/// `am guard check` honors the installed hook's switches; without one, the
/// same conflict exits 1 (guard_check_conflict_exits_1_when_not_advisory).
#[test]
fn guard_check_honors_bypass_warn_mode_and_disabled_enforcement() {
    for (var, value, expect_conflict_listed, marker) in [
        ("AGENT_MAIL_BYPASS", "1", false, "AGENT_MAIL_BYPASS is set"),
        ("AGENT_MAIL_GUARD_MODE", "warn", true, "not blocking"),
        (
            "FILE_RESERVATIONS_ENFORCEMENT_ENABLED",
            "false",
            false,
            "enforcement is disabled",
        ),
    ] {
        let env = TestEnv::new();
        let repo_str = guard_repo_with_foreign_reservation(&env);
        // The pinned values first; the switch under test overrides one.
        let mut child_env = guard_blocking_env(&env);
        child_env.push((var.to_string(), value.to_string()));
        let out = run_am(
            &child_env,
            Some(env.tmp.path()),
            &["guard", "check", "--repo", &repo_str],
            Some(b"foo.txt\n"),
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{var}={value}: expected exit 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            stderr.contains("CONFLICT: pattern"),
            expect_conflict_listed,
            "{var}={value}: conflict listing\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains(marker) || stderr.contains(marker),
            "{var}={value}: expected '{marker}'\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

#[test]
fn projects_mark_identity_no_commit_writes_marker_file() {
    let env = TestEnv::new();
    let project = env.tmp.path().join("proj_mark_identity");
    std::fs::create_dir_all(&project).expect("create project dir");

    let project_str = project.to_string_lossy().to_string();
    let mut child_env = env.base_env();
    child_env.push((
        "GIT_CEILING_DIRECTORIES".to_string(),
        env.tmp.path().canonicalize().unwrap().display().to_string(),
    ));
    let out = run_am(
        &child_env,
        Some(env.tmp.path()),
        &["projects", "mark-identity", &project_str, "--no-commit"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_mark_identity_no_commit",
            &["projects", "mark-identity", &project_str, "--no-commit"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let marker = project.join(".agent-mail-project-id");
    assert!(
        marker.exists(),
        "expected marker file at {}",
        marker.display()
    );
    let marker_body = std::fs::read_to_string(&marker).expect("read marker file");
    assert!(
        !marker_body.trim().is_empty(),
        "expected non-empty project UID marker"
    );
}

#[test]
fn projects_mark_identity_default_commit_creates_git_commit() {
    let env = TestEnv::new();
    let project = env.tmp.path().join("proj_mark_identity_commit");
    init_git_repo(&project);

    let project_str = project.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "mark-identity", &project_str],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_mark_identity_default_commit",
            &["projects", "mark-identity", &project_str],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let marker = project.join(".agent-mail-project-id");
    assert!(
        marker.exists(),
        "expected marker file at {}",
        marker.display()
    );

    let log = Command::new("git")
        .current_dir(&project)
        .args(["log", "-1", "--pretty=%s"])
        .output()
        .expect("git log -1");
    assert!(
        log.status.success(),
        "expected git log success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&log.stdout),
        String::from_utf8_lossy(&log.stderr)
    );
    let subject = String::from_utf8_lossy(&log.stdout);
    assert_eq!(
        subject.trim(),
        "chore: add .agent-mail-project-id",
        "unexpected commit subject"
    );
}

#[test]
fn projects_discovery_init_writes_yaml_with_product_uid() {
    let env = TestEnv::new();
    let project = env.tmp.path().join("proj_discovery");
    std::fs::create_dir_all(&project).expect("create project dir");

    let project_str = project.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "projects",
            "discovery-init",
            &project_str,
            "--product",
            "product-xyz",
        ],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_discovery_init_with_product",
            &[
                "projects",
                "discovery-init",
                &project_str,
                "--product",
                "product-xyz",
            ],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let yaml = project.join(".agent-mail.yaml");
    assert!(
        yaml.exists(),
        "expected discovery file at {}",
        yaml.display()
    );
    let body = std::fs::read_to_string(&yaml).expect("read discovery file");
    assert!(
        body.contains("project_uid:"),
        "expected project_uid in discovery file:\n{body}"
    );
    assert!(
        body.contains("product_uid: product-xyz"),
        "expected product_uid in discovery file:\n{body}"
    );
}

#[test]
fn projects_discovery_init_without_product_omits_product_uid() {
    let env = TestEnv::new();
    let project = env.tmp.path().join("proj_discovery_no_product");
    std::fs::create_dir_all(&project).expect("create project dir");

    let project_str = project.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "discovery-init", &project_str],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_discovery_init_without_product",
            &["projects", "discovery-init", &project_str],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let yaml = project.join(".agent-mail.yaml");
    assert!(
        yaml.exists(),
        "expected discovery file at {}",
        yaml.display()
    );
    let body = std::fs::read_to_string(&yaml).expect("read discovery file");
    assert!(
        body.contains("project_uid:"),
        "expected project_uid in discovery file:\n{body}"
    );
    assert!(
        !body.contains("product_uid:"),
        "did not expect product_uid in discovery file:\n{body}"
    );
}

#[test]
fn projects_adopt_dry_run_prints_plan_and_leaves_artifacts_unchanged() {
    let env = TestEnv::new();
    let (source_slug, target_slug, source_key, target_key) = seed_projects_for_adopt(&env, true);
    let source_archive_file = env
        .storage_root
        .join("projects")
        .join(&source_slug)
        .join("messages")
        .join("source-message.md");
    std::fs::create_dir_all(source_archive_file.parent().expect("parent")).expect("create dir");
    std::fs::write(&source_archive_file, "hello").expect("write source archive file");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &target_key],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_adopt_dry_run",
            &["projects", "adopt", &source_key, &target_key],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Projects adopt plan (dry-run)"),
        "missing dry-run marker in stdout:\n{}",
        stdout
    );
    assert!(
        stdout.contains("- Plan status: executable; rerun with --apply to perform it"),
        "expected executable plan status in stdout:\n{stdout}"
    );
    assert!(
        source_archive_file.exists(),
        "dry-run should not move source artifacts"
    );
    let target_archive_file = env
        .storage_root
        .join("projects")
        .join(&target_slug)
        .join("messages")
        .join("source-message.md");
    assert!(
        !target_archive_file.exists(),
        "dry-run should not create target artifacts"
    );
}

#[test]
fn agents_create_offline_validates_policy_and_mints_a_sender_token() {
    let env = TestEnv::new();
    let project_dir = env.tmp.path().join("create-proj");
    std::fs::create_dir_all(&project_dir).expect("project dir");
    let project_key = project_dir.display().to_string();
    let create = |extra: &[&str]| {
        let mut args = vec![
            "agents",
            "create",
            "-p",
            project_key.as_str(),
            "--program",
            "codex-cli",
            "--model",
            "gpt-5",
            "--json",
        ];
        args.extend_from_slice(extra);
        run_am_hermetic(&env.isolated_env(), Some(env.tmp.path()), &args)
    };

    // No daemon answers (HTTP_PORT=1), so this is the local path; it must
    // apply the tool's validation rather than write the row directly.
    let bad = create(&["--attachments-policy", "bogus"]);
    assert!(
        !bad.status.success(),
        "an invalid attachments policy must be refused offline too\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );

    let out = create(&["-n", "BlueLake"]);
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["name"], "BlueLake", "{value}");
    assert!(value.get("registration_token").is_none(), "{value}");
    assert_eq!(value["registration_token_returned"], false);
    let token = stored_registration_token(&env, "BlueLake");
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&token));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&token));

    // The secret is saved even though it never appeared in the command output.
    // A separate fail-closed send proves it can still be used by the CLI.
    let sent = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "true")
        .current_dir(env.tmp.path())
        .args([
            "mail",
            "send",
            "--project",
            &project_key,
            "--from",
            "BlueLake",
            "--to",
            "BlueLake",
            "--subject",
            "private identity",
            "--body",
            "sender credential remains usable",
            "--json",
        ])
        .output()
        .expect("send with privately saved create token");
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let receipt: Value = serde_json::from_slice(&sent.stdout).unwrap();
    assert_eq!(receipt["verified_sender"], true);

    let shown = create(&["-n", "RedPeak", "--show-token"]);
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let value: Value = serde_json::from_slice(&shown.stdout).expect("valid JSON");
    assert!(
        value["registration_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "--show-token explicitly exports an offline-created agent's token: {value}"
    );
    assert_eq!(
        value["registration_token"],
        stored_registration_token(&env, "RedPeak")
    );
}

fn stored_registration_token(env: &TestEnv, agent: &str) -> String {
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap())
        .expect("open isolated mailbox to inspect persisted token");
    let rows = conn
        .query_sync(
            "SELECT registration_token FROM agents WHERE name = ?",
            &[SqlValue::Text(agent.to_string())],
        )
        .expect("read registration token");
    assert_eq!(rows.len(), 1, "fixture has exactly one matching agent");
    let token = rows[0].get_named::<String>("registration_token").unwrap();
    assert!(
        !token.is_empty(),
        "persisted registration token must be usable"
    );
    conn.close_sync()
        .expect("close token inspection connection");
    token
}

#[test]
fn agent_token_lifecycle_offline_preserves_identity_and_rejects_revoked_credentials() {
    let env = TestEnv::new();
    let project = env.hostile_repo().to_str().unwrap();
    let vars = env.isolated_env();
    let run = |args: &[&str]| run_am_hermetic(&vars, Some(env.hostile_repo()), args);
    let registered = run(&[
        "agents",
        "register",
        "--project",
        project,
        "--name",
        "token-worker",
        "--program",
        "codex-cli",
        "--model",
        "test",
        "--task",
        "preserve profile",
        "--json",
    ]);
    assert!(
        registered.status.success(),
        "{}",
        String::from_utf8_lossy(&registered.stderr)
    );
    let original_token = stored_registration_token(&env, "token-worker");
    let original_file = env.tmp.path().join("original-token.txt");
    std::fs::write(&original_file, &original_token).unwrap();
    let show_args = [
        "agents",
        "show",
        "token-worker",
        "--project",
        project,
        "--json",
    ];
    let before = run(&show_args);
    assert!(
        before.status.success(),
        "{}",
        String::from_utf8_lossy(&before.stderr)
    );
    let before: Value = serde_json::from_slice(&before.stdout).unwrap();

    let rotated = run(&[
        "agents",
        "rotate-token",
        "--project",
        project,
        "--agent",
        "TOKEN-WORKER",
        "--json",
    ]);
    assert!(
        rotated.status.success(),
        "{}",
        String::from_utf8_lossy(&rotated.stderr)
    );
    let receipt: Value = serde_json::from_slice(&rotated.stdout).unwrap();
    assert_eq!(receipt["token_status"], "rotated");
    assert_eq!(receipt["registration_token_returned"], false);
    assert!(receipt.get("registration_token").is_none());
    let replacement = stored_registration_token(&env, "token-worker");
    assert_ne!(replacement, original_token);
    for bytes in [&rotated.stdout, &rotated.stderr] {
        let output = String::from_utf8_lossy(bytes);
        assert!(!output.contains(&replacement));
        assert!(!output.contains(&original_token));
    }
    let after = run(&show_args);
    assert!(
        after.status.success(),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    for field in [
        "id",
        "name",
        "program",
        "model",
        "task_description",
        "inception_ts",
        "last_active_ts",
        "attachments_policy",
    ] {
        assert_eq!(
            after[field], before[field],
            "rotation must preserve {field}"
        );
    }

    // A stale explicit token cannot win a second mutation or fall back to the
    // current private credential, even though that valid credential exists.
    for command in ["rotate-token", "revoke-token"] {
        let refused = run(&[
            "agents",
            command,
            "--project",
            project,
            "--agent",
            "token-worker",
            "--sender-token-file",
            original_file.to_str().unwrap(),
            "--json",
        ]);
        assert!(!refused.status.success());
        assert!(refused.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&refused.stderr).contains(&original_token));
        assert_eq!(stored_registration_token(&env, "token-worker"), replacement);
    }
    let send_args = [
        "mail",
        "send",
        "--project",
        project,
        "--from",
        "token-worker",
        "--to",
        "token-worker",
        "--subject",
        "lifecycle history",
        "--body",
        "keep this message",
        "--json",
    ];
    let sent = run(&send_args);
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let sent: Value = serde_json::from_slice(&sent.stdout).unwrap();
    assert_eq!(sent["verified_sender"], true);
    let replacement_file = env.tmp.path().join("replacement-token.txt");
    std::fs::write(&replacement_file, &replacement).unwrap();
    let identity_files: Vec<_> = std::fs::read_dir(env.storage_root.join(".identity"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(identity_files.len(), 1);

    let revoked = run(&[
        "agents",
        "revoke-token",
        "--project",
        project,
        "--agent",
        "token-worker",
        "--json",
    ]);
    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    let receipt: Value = serde_json::from_slice(&revoked.stdout).unwrap();
    assert_eq!(receipt["token_status"], "revoked");
    assert!(receipt.get("registration_token").is_none());
    assert_eq!(receipt["registration_token_returned"], false);
    assert!(
        identity_files[0].is_file(),
        "revocation preserves the identity file"
    );
    let private: Value =
        serde_json::from_slice(&std::fs::read(&identity_files[0]).unwrap()).unwrap();
    assert_eq!(private["sender_token"], "");
    assert_eq!(private["agent_name"], "token-worker");

    // The default profile permits tokenless sends; explicitly presenting the
    // revoked bearer must still fail and must not insert another message.
    let mut stale_send = send_args.to_vec();
    stale_send.extend(["--sender-token-file", replacement_file.to_str().unwrap()]);
    let refused = run(&stale_send);
    assert!(!refused.status.success());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains(&replacement));
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    let rows = conn.query_sync(
        "SELECT COUNT(*) AS n FROM agents WHERE name = ? AND registration_token IS NULL AND retired_at IS NULL",
        &[SqlValue::Text("token-worker".into())],
    ).unwrap();
    assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 1);
    let rows = conn
        .query_sync("SELECT COUNT(*) AS n FROM messages", &[])
        .unwrap();
    assert_eq!(
        rows[0].get_named::<i64>("n").unwrap(),
        1,
        "revocation preserves history and rejected sends write nothing"
    );
    conn.close_sync().unwrap();

    let mut fail_closed_vars = vars.clone();
    fail_closed_vars.push(("MESSAGING_FAIL_CLOSED_SEND_PROFILE".into(), "true".into()));
    let refused = run_am_hermetic(&fail_closed_vars, Some(env.hostile_repo()), &send_args);
    assert!(
        !refused.status.success(),
        "tokenless private state cannot satisfy fail-closed sending"
    );
    let unverified = run(&send_args);
    assert!(
        unverified.status.success(),
        "{}",
        String::from_utf8_lossy(&unverified.stderr)
    );
    let receipt: Value = serde_json::from_slice(&unverified.stdout).unwrap();
    assert_eq!(
        receipt["verified_sender"], false,
        "trusted-local tokenless behavior stays available"
    );
}

#[test]
fn agent_token_lifecycle_real_server_keeps_rotation_private_and_clears_saved_token() {
    let env = TestEnv::new();
    let project = env.hostile_repo().to_str().unwrap();
    let registered = run_am_hermetic(
        &env.isolated_env(),
        Some(env.hostile_repo()),
        &[
            "agents",
            "register",
            "--project",
            project,
            "--name",
            "remote-token-worker",
            "--program",
            "codex-cli",
            "--model",
            "test",
            "--json",
        ],
    );
    assert!(
        registered.status.success(),
        "{}",
        String::from_utf8_lossy(&registered.stderr)
    );
    let mut previous = stored_registration_token(&env, "remote-token-worker");
    let stale_file = env.tmp.path().join("stale-remote-token.txt");
    std::fs::write(&stale_file, &previous).unwrap();
    let port = unused_loopback_port();
    let _server = reservation_read_start_server(&env, port);
    let forbidden_local_db = env.tmp.path().join("token-client-must-not-open.sqlite3");
    let client_env = reservation_read_env(
        &env,
        port,
        &format!("sqlite:///{}", forbidden_local_db.display()),
    );
    let run = |args: &[&str]| run_am_hermetic(&client_env, Some(env.hostile_repo()), args);
    for format in ["table", "json", "toon"] {
        for show_token in [false, true] {
            let mut args = vec![
                "agents",
                "rotate-token",
                "--project",
                project,
                "--agent",
                "remote-token-worker",
                "--format",
                format,
            ];
            if show_token {
                args.push("--show-token");
            }
            let rotated = run(&args);
            assert!(
                rotated.status.success(),
                "{}",
                String::from_utf8_lossy(&rotated.stderr)
            );
            let records: Vec<Value> = std::fs::read_dir(env.storage_root.join(".identity"))
                .unwrap()
                .map(|entry| {
                    serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
                })
                .collect();
            assert_eq!(records.len(), 1);
            let replacement = records[0]["sender_token"].as_str().unwrap();
            assert!(!replacement.is_empty());
            assert_ne!(replacement, previous);
            let stdout = String::from_utf8_lossy(&rotated.stdout);
            assert_eq!(stdout.contains(replacement), show_token, "{format}");
            assert!(!stdout.contains(&previous));
            assert!(!String::from_utf8_lossy(&rotated.stderr).contains(replacement));
            if format == "json" {
                let receipt: Value = serde_json::from_slice(&rotated.stdout).unwrap();
                assert_eq!(receipt["registration_token_returned"], show_token);
                assert_eq!(receipt.get("registration_token").is_some(), show_token);
            }
            previous = replacement.to_string();
        }
    }
    let rejected = run(&[
        "agents",
        "revoke-token",
        "--project",
        project,
        "--agent",
        "remote-token-worker",
        "--sender-token-file",
        stale_file.to_str().unwrap(),
        "--json",
    ]);
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    let send = [
        "mail",
        "send",
        "--project",
        project,
        "--from",
        "remote-token-worker",
        "--to",
        "remote-token-worker",
        "--subject",
        "HTTP token rotation",
        "--body",
        "private replacement works",
        "--json",
    ];
    let sent = run(&send);
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let receipt: Value = serde_json::from_slice(&sent.stdout).unwrap();
    assert_eq!(receipt["verified_sender"], true);
    let revoked_file = env.tmp.path().join("revoked-remote-token.txt");
    std::fs::write(&revoked_file, &previous).unwrap();
    let revoked = run(&[
        "agents",
        "revoke-token",
        "--project",
        project,
        "--agent",
        "remote-token-worker",
        "--json",
    ]);
    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    assert!(!String::from_utf8_lossy(&revoked.stdout).contains(&previous));
    assert!(!String::from_utf8_lossy(&revoked.stderr).contains(&previous));
    let mut stale_send = send.to_vec();
    stale_send.extend(["--sender-token-file", revoked_file.to_str().unwrap()]);
    let refused = run(&stale_send);
    assert!(
        !refused.status.success(),
        "HTTP must reject an explicitly revoked bearer"
    );
    assert!(
        !forbidden_local_db.exists(),
        "live lifecycle requests must never open the local fallback"
    );
}

#[test]
fn agent_token_lifecycle_reports_private_state_failure_after_server_mutation() {
    for command in ["rotate-token", "revoke-token"] {
        let env = TestEnv::new();
        let project = env.hostile_repo().to_str().unwrap();
        let run =
            |args: &[&str]| run_am_hermetic(&env.isolated_env(), Some(env.hostile_repo()), args);
        let registered = run(&[
            "agents",
            "register",
            "--project",
            project,
            "--name",
            "save-failure-worker",
            "--program",
            "codex-cli",
            "--model",
            "test",
            "--json",
        ]);
        assert!(
            registered.status.success(),
            "{}",
            String::from_utf8_lossy(&registered.stderr)
        );
        let token = stored_registration_token(&env, "save-failure-worker");
        let token_file = env.tmp.path().join("current-token.txt");
        std::fs::write(&token_file, &token).unwrap();
        let private_path = env.storage_root.join(".identity");
        std::fs::rename(
            &private_path,
            env.storage_root.join("saved-private-identity"),
        )
        .unwrap();
        std::fs::write(&private_path, b"preserve obstruction").unwrap();
        let failed = run(&[
            "agents",
            command,
            "--project",
            project,
            "--agent",
            "save-failure-worker",
            "--sender-token-file",
            token_file.to_str().unwrap(),
            "--json",
        ]);
        assert!(!failed.status.success());
        assert!(failed.stdout.is_empty());
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(
            error.contains("private identity state could not be updated"),
            "{error}"
        );
        assert!(
            error.contains("previous token no longer authorizes"),
            "{error}"
        );
        assert!(!error.contains(&token));
        assert_eq!(
            std::fs::read(&private_path).unwrap(),
            b"preserve obstruction"
        );
        if command == "rotate-token" {
            let replacement = stored_registration_token(&env, "save-failure-worker");
            assert_ne!(replacement, token);
            assert!(!error.contains(&replacement));
        } else {
            let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
            let rows = conn
                .query_sync(
                    "SELECT COUNT(*) AS n FROM agents WHERE registration_token IS NULL",
                    &[],
                )
                .unwrap();
            assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 1);
            conn.close_sync().unwrap();
        }
    }
}

#[test]
fn agent_registration_reports_private_token_save_failure_without_echoing_the_secret() {
    for command in ["register", "create"] {
        let env = TestEnv::new();
        let project = env.hostile_repo().to_str().unwrap();
        let identity_path = env.storage_root.join(".identity");
        std::fs::write(&identity_path, b"preserve this obstruction").unwrap();
        let mut args = vec![
            "agents",
            command,
            "--project",
            project,
            "-n",
            "private-worker",
            "--program",
            "codex-cli",
            "--model",
            "test",
            "--json",
        ];
        let failed = run_am_hermetic(&env.isolated_env(), Some(env.hostile_repo()), &args);
        assert!(!failed.status.success());
        assert!(
            failed.stdout.is_empty(),
            "failed save must not emit success JSON"
        );
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(
            error.contains("sender credential could not be saved privately"),
            "{error}"
        );
        assert!(
            error.contains("registration completed"),
            "partial effect must be explicit: {error}"
        );
        let token = stored_registration_token(&env, "private-worker");
        assert!(!error.contains(&token));
        assert_eq!(
            std::fs::read(&identity_path).unwrap(),
            b"preserve this obstruction"
        );

        // Repair the fixture without removing the obstruction, then follow the
        // command's recovery guidance. Re-registration replaces the stranded
        // credential with a new one and persists it privately.
        std::fs::rename(
            &identity_path,
            env.storage_root.join("identity-obstruction.saved"),
        )
        .unwrap();
        args[1] = "register";
        let retried = run_am_hermetic(&env.isolated_env(), Some(env.hostile_repo()), &args);
        assert!(
            retried.status.success(),
            "{}",
            String::from_utf8_lossy(&retried.stderr)
        );
        let payload: Value = serde_json::from_slice(&retried.stdout).unwrap();
        assert!(payload.get("registration_token").is_none());
        assert_eq!(payload["registration_token_returned"], false);
        let replacement = stored_registration_token(&env, "private-worker");
        assert_ne!(token, replacement);
        for output in [&retried.stdout, &retried.stderr] {
            let text = String::from_utf8_lossy(output);
            assert!(!text.contains(&token));
            assert!(!text.contains(&replacement));
        }
    }
}

#[test]
fn agent_registration_real_server_keeps_tokens_private_in_all_output_formats() {
    let env = TestEnv::new();
    let project = env.hostile_repo().to_str().unwrap();
    let seed = run_am_hermetic(
        &env.isolated_env(),
        Some(env.hostile_repo()),
        &[
            "agents",
            "register",
            "--project",
            project,
            "-n",
            "seed-worker",
            "--program",
            "codex-cli",
            "--model",
            "test",
            "--json",
        ],
    );
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let port = unused_loopback_port();
    let _server = reservation_read_start_server(&env, port);
    // The daemon owns the real mailbox. A distinct, absent client database
    // proves these CLI requests used HTTP rather than a local fallback.
    let forbidden_local_db = env
        .tmp
        .path()
        .join("registration-client-must-not-open.sqlite3");
    let client_env = reservation_read_env(
        &env,
        port,
        &format!("sqlite:///{}", forbidden_local_db.display()),
    );

    for (family, command) in [
        ("agents", "register"),
        ("agents", "create"),
        ("macros", "start-session"),
        ("macros", "prepare-thread"),
    ] {
        for format in ["table", "json", "toon"] {
            for show_token in [false, true] {
                let name = format!("output-{command}-{format}-{show_token}");
                let mut args = vec![
                    family,
                    command,
                    "--project",
                    project,
                    "-n",
                    &name,
                    "--program",
                    "codex-cli",
                    "--model",
                    "test",
                    "--format",
                    format,
                ];
                if command == "prepare-thread" {
                    args.extend(["--thread-id", "test-thread"]);
                }
                if show_token {
                    args.push("--show-token");
                }
                let out = run_am_hermetic(&client_env, Some(env.hostile_repo()), &args);
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let records: Vec<_> = std::fs::read_dir(env.storage_root.join(".identity"))
                    .expect("private sender state directory")
                    .map(|entry| entry.unwrap().path())
                    .filter_map(|path| {
                        let state: Value =
                            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                        (state["agent_name"] == name).then_some((path, state))
                    })
                    .collect();
                assert_eq!(records.len(), 1, "the CLI persisted this exact identity");
                let (path, state) = &records[0];
                let token = state["sender_token"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .expect("saved nonempty sender token");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
                        0
                    );
                }
                #[cfg(not(unix))]
                let _ = path;
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert_eq!(stdout.contains(token), show_token, "{args:?}");
                assert!(!String::from_utf8_lossy(&out.stderr).contains(token));
                if format == "json" {
                    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
                    let payload = if family == "macros" {
                        &payload["agent"]
                    } else {
                        &payload
                    };
                    if show_token {
                        assert!(
                            payload["registration_token"]
                                .as_str()
                                .is_some_and(|echo| echo == token)
                        );
                    } else {
                        assert!(payload.get("registration_token").is_none());
                        assert_eq!(payload["registration_token_returned"], false);
                    }
                }
                if !show_token && format == "json" {
                    let sent = run_am_hermetic(
                        &client_env,
                        Some(env.hostile_repo()),
                        &[
                            "mail",
                            "send",
                            "--project",
                            project,
                            "--from",
                            &name,
                            "--to",
                            &name,
                            "--subject",
                            "private HTTP credential",
                            "--body",
                            "saved token survives output redaction",
                            "--json",
                        ],
                    );
                    assert!(
                        sent.status.success(),
                        "{}",
                        String::from_utf8_lossy(&sent.stderr)
                    );
                    let receipt: Value = serde_json::from_slice(&sent.stdout).unwrap();
                    assert_eq!(receipt["verified_sender"], true);
                }
            }
        }
    }
    assert!(
        !forbidden_local_db.exists(),
        "HTTP success must never open the local fallback"
    );
}

#[test]
fn projects_adopt_dry_run_accepts_slug_identifiers() {
    let env = TestEnv::new();
    let (source_slug, target_slug, _source_key, _target_key) = seed_projects_for_adopt(&env, true);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_slug, &target_slug],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_adopt_dry_run_slug_identifiers",
            &["projects", "adopt", &source_slug, &target_slug],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Projects adopt plan (dry-run)"),
        "missing dry-run marker in stdout:\n{}",
        stdout
    );
    assert!(
        stdout.contains("- Source: id=1 slug=source-proj"),
        "expected source project plan line in stdout:\n{}",
        stdout
    );
    assert!(
        stdout.contains("- Target: id=2 slug=target-proj"),
        "expected target project plan line in stdout:\n{}",
        stdout
    );
}

#[test]
fn projects_adopt_apply_moves_artifacts_and_writes_aliases() {
    let env = TestEnv::new();
    let (source_slug, target_slug, source_key, target_key) = seed_projects_for_adopt(&env, true);
    let source_archive_file = env
        .storage_root
        .join("projects")
        .join(&source_slug)
        .join("messages")
        .join("source-message.md");
    std::fs::create_dir_all(source_archive_file.parent().expect("parent")).expect("create dir");
    std::fs::write(&source_archive_file, "hello").expect("write source archive file");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &target_key, "--apply"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_adopt_apply",
            &["projects", "adopt", &source_key, &target_key, "--apply"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Adoption apply completed."),
        "missing completion marker in stdout:\n{}",
        stdout
    );
    assert!(
        !source_archive_file.exists(),
        "expected source artifact to be moved on --apply"
    );
    let target_archive_file = env
        .storage_root
        .join("projects")
        .join(&target_slug)
        .join("messages")
        .join("source-message.md");
    assert!(
        target_archive_file.exists(),
        "expected target artifact to exist on --apply"
    );

    let aliases_path = env
        .storage_root
        .join("projects")
        .join(&target_slug)
        .join("aliases.json");
    assert!(
        aliases_path.exists(),
        "expected aliases.json at {}",
        aliases_path.display()
    );
    let aliases: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&aliases_path).expect("read aliases.json"))
            .expect("parse aliases.json");
    let former_slugs = aliases
        .get("former_slugs")
        .and_then(serde_json::Value::as_array)
        .expect("former_slugs array");
    assert!(
        former_slugs
            .iter()
            .any(|v| v.as_str() == Some(source_slug.as_str())),
        "expected source slug in former_slugs: {}",
        serde_json::to_string_pretty(&aliases).unwrap_or_else(|_| aliases.to_string())
    );
}

#[test]
fn projects_adopt_apply_cross_repo_refuses_and_keeps_source_artifacts() {
    let env = TestEnv::new();
    let (source_slug, target_slug, source_key, target_key) = seed_projects_for_adopt(&env, false);
    let source_archive_file = env
        .storage_root
        .join("projects")
        .join(&source_slug)
        .join("messages")
        .join("source-message.md");
    std::fs::create_dir_all(source_archive_file.parent().expect("parent")).expect("create dir");
    std::fs::write(&source_archive_file, "hello").expect("write source archive file");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &target_key, "--apply"],
        None,
    );
    // GH#366: a refused --apply must not exit 0, or a script would read the
    // refusal as a completed move.
    if out.status.code() != Some(1) {
        write_artifact(
            "projects_adopt_apply_cross_repo_refusal",
            &["projects", "adopt", &source_key, &target_key, "--apply"],
            &out,
        );
        panic!(
            "expected exit 1 for a refused adopt, got {:?}\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("- Plan status: refused; nothing was changed"),
        "expected refused plan status in stdout:\n{stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "Refusing to adopt: projects do not appear to belong to the same repository."
        ),
        "expected refusal message in stderr:\n{}",
        stderr
    );
    assert!(
        source_archive_file.exists(),
        "cross-repo refusal should keep source artifacts in place"
    );
    let target_archive_file = env
        .storage_root
        .join("projects")
        .join(&target_slug)
        .join("messages")
        .join("source-message.md");
    assert!(
        !target_archive_file.exists(),
        "cross-repo refusal should not create target artifacts"
    );
}

#[test]
fn projects_adopt_refuses_non_git_keys_in_dry_run_and_apply() {
    // GH#366: two registered keys that are plain directories, not checkouts.
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let tmp_root = env.tmp.path().canonicalize().expect("canonical tmp root");
    let source_dir = tmp_root.join("plain_source");
    let target_dir = tmp_root.join("plain_target");
    std::fs::create_dir_all(&source_dir).expect("create source dir");
    std::fs::create_dir_all(&target_dir).expect("create target dir");
    let source_key = source_dir.display().to_string();
    let target_key = target_dir.display().to_string();
    insert_project(&conn, 1, "plain-source", &source_key);
    insert_project(&conn, 2, "plain-target", &target_key);
    drop(conn);

    // Keep Git discovery inside the temp root, so a checkout that happens to
    // enclose the test's temp directory cannot make the keys look related.
    let mut env_vars = env.base_env();
    env_vars.push((
        "GIT_CEILING_DIRECTORIES".to_string(),
        tmp_root.display().to_string(),
    ));
    for args in [
        vec![
            "projects",
            "adopt",
            source_key.as_str(),
            target_key.as_str(),
        ],
        vec![
            "projects",
            "adopt",
            source_key.as_str(),
            target_key.as_str(),
            "--apply",
        ],
    ] {
        let out = run_am(&env_vars, Some(&tmp_root), &args, None);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "args={args:?}: a refused plan must exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("- Same repo (git-common-dir): no"),
            "args={args:?}: stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("- Plan status: refused; nothing was changed")
                && !stdout.contains("Plan status: executable"),
            "args={args:?}: stdout:\n{stdout}"
        );
        assert!(
            stderr.contains("A project key outside a Git repository cannot be re-keyed"),
            "args={args:?}: stderr:\n{stderr}"
        );
    }
    assert!(
        !env.storage_root
            .join("projects")
            .join("plain-target")
            .join("aliases.json")
            .exists(),
        "a refused adopt must not write aliases.json"
    );
}

#[test]
fn projects_adopt_accepts_keys_at_different_depths_of_one_checkout() {
    // `git rev-parse --git-common-dir` is relative to the directory it ran in,
    // so keys at different depths print different relative paths.
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let tmp_root = env.tmp.path().canonicalize().expect("canonical tmp root");
    let repo_root = tmp_root.join("checkout");
    init_git_repo(&repo_root);
    let nested = repo_root.join("crates").join("app");
    std::fs::create_dir_all(&nested).expect("create nested dir");
    let source_key = repo_root.display().to_string();
    let target_key = nested.display().to_string();
    insert_project(&conn, 1, "checkout-root", &source_key);
    insert_project(&conn, 2, "checkout-nested", &target_key);
    drop(conn);

    let args = [
        "projects",
        "adopt",
        source_key.as_str(),
        target_key.as_str(),
    ];
    let out = run_am(&env.base_env(), Some(env.tmp.path()), &args, None);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "two directories of one checkout must merge\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("- Same repo (git-common-dir): yes")
            && stdout.contains("- Plan status: executable; rerun with --apply to perform it"),
        "expected an executable same-repo plan:\n{stdout}"
    );
}

#[test]
fn projects_adopt_refuses_separate_repositories_nested_in_a_parent_repository() {
    // Keys one level below two different repositories print the same `../.git`.
    // Resolved against the repository root, both landed on the parent's `.git`
    // and an unrelated pair looked like one repository.
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let tmp_root = env.tmp.path().canonicalize().expect("canonical tmp root");
    let parent = tmp_root.join("parent");
    init_git_repo(&parent);
    let first_repo = parent.join("first");
    let second_repo = parent.join("second");
    init_git_repo(&first_repo);
    init_git_repo(&second_repo);
    let source_dir = first_repo.join("src");
    let target_dir = second_repo.join("src");
    std::fs::create_dir_all(&source_dir).expect("create source dir");
    std::fs::create_dir_all(&target_dir).expect("create target dir");
    let source_key = source_dir.display().to_string();
    let target_key = target_dir.display().to_string();
    insert_project(&conn, 1, "first-src", &source_key);
    insert_project(&conn, 2, "second-src", &target_key);
    drop(conn);

    let args = [
        "projects",
        "adopt",
        source_key.as_str(),
        target_key.as_str(),
    ];
    let out = run_am(&env.base_env(), Some(env.tmp.path()), &args, None);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "separate repositories must not merge\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("- Same repo (git-common-dir): no")
            && stdout.contains("- Plan status: refused; nothing was changed"),
        "expected a refused plan:\n{stdout}"
    );
}

#[test]
fn projects_adopt_missing_source_exits_nonzero() {
    let env = TestEnv::new();
    let (_source_slug, _target_slug, _source_key, target_key) = seed_projects_for_adopt(&env, true);
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "projects",
            "adopt",
            "missing-source-slug",
            &target_key,
            "--apply",
        ],
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1 for missing project source\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("project not found"),
        "expected missing project error in stderr:\n{}",
        stderr
    );
}

#[test]
fn projects_adopt_same_project_is_noop_success() {
    let env = TestEnv::new();
    let (_source_slug, _target_slug, source_key, _target_key) = seed_projects_for_adopt(&env, true);
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &source_key, "--apply"],
        None,
    );
    if !out.status.success() {
        write_artifact(
            "projects_adopt_same_project_noop",
            &["projects", "adopt", &source_key, &source_key, "--apply"],
            &out,
        );
        panic!(
            "expected success\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Source and target refer to the same project; nothing to do."),
        "expected no-op message in stdout:\n{}",
        stdout
    );
}

#[test]
fn projects_adopt_apply_duplicate_agent_name_conflict_exits_nonzero() {
    let env = TestEnv::new();
    let (source_slug, target_slug, source_key, target_key) = seed_projects_for_adopt(&env, true);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_agent(&conn, 101, 1, "GreenCastle", "test", "test");
    insert_agent(&conn, 202, 2, "greencastle", "test", "test");
    // Seeding is complete; the child must own schema initialization before it
    // can evaluate the duplicate-name conflict this test exercises.
    drop(conn);

    let source_archive_file = env
        .storage_root
        .join("projects")
        .join(&source_slug)
        .join("messages")
        .join("source-message.md");
    std::fs::create_dir_all(source_archive_file.parent().expect("parent")).expect("create dir");
    std::fs::write(&source_archive_file, "hello").expect("write source archive file");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &target_key, "--apply"],
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1 for duplicate agent-name conflict\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .to_ascii_lowercase()
            .contains("agent name conflicts in target project"),
        "expected duplicate-agent conflict error in stderr:\n{}",
        stderr
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("- Plan status: refused; nothing was changed"),
        "expected the refused status line:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        source_archive_file.exists(),
        "conflict should preserve source artifacts"
    );
    let target_archive_file = env
        .storage_root
        .join("projects")
        .join(&target_slug)
        .join("messages")
        .join("source-message.md");
    assert!(
        !target_archive_file.exists(),
        "conflict should not move artifacts to target"
    );
}

#[test]
fn projects_adopt_dry_run_refuses_duplicate_agent_name_conflict() {
    // --apply refuses this pair, so the dry run must not call it executable.
    let env = TestEnv::new();
    let (_source_slug, _target_slug, source_key, target_key) = seed_projects_for_adopt(&env, true);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_agent(&conn, 101, 1, "GreenCastle", "test", "test");
    insert_agent(&conn, 202, 2, "greencastle", "test", "test");
    drop(conn);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["projects", "adopt", &source_key, &target_key],
        None,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a dry run of a conflicting pair must exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("- Plan status: refused; nothing was changed")
            && !stdout.contains("- Plan status: executable"),
        "expected a refused plan:\n{stdout}"
    );
    assert!(
        stderr
            .to_ascii_lowercase()
            .contains("agent name conflicts in target project"),
        "expected the conflict reason in stderr:\n{stderr}"
    );
}

// ---- Config commands ----

#[test]
fn config_show_port_prints_default() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["config", "show-port"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Default port from config; just ensure it prints a number
    let trimmed = stdout.trim();
    assert!(
        trimmed.parse::<u16>().is_ok(),
        "expected numeric port, got: {trimmed}"
    );
}

#[test]
fn config_set_port_creates_env_file() {
    let env = TestEnv::new();
    let env_path = env.tmp.path().join(".env");
    let env_path_str = env_path.to_string_lossy().to_string();

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["config", "set-port", "9876", "--env-file", &env_path_str],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Port set to 9876"),
        "expected port-set confirmation, got:\n{stdout}"
    );
    let body = std::fs::read_to_string(&env_path).expect("read .env");
    assert!(
        body.contains("HTTP_PORT=9876"),
        "expected canonical port in .env:\n{body}"
    );
    assert!(
        !body.contains("AGENT_MAIL_HTTP_PORT="),
        "legacy AGENT_MAIL_HTTP_PORT should not be written:\n{body}"
    );
}

#[test]
fn config_set_port_updates_existing_env_file() {
    let env = TestEnv::new();
    let env_path = env.tmp.path().join(".env");
    std::fs::write(
        &env_path,
        "SOME_VAR=foo\nAGENT_MAIL_HTTP_PORT=1111\nOTHER=bar\n",
    )
    .expect("write initial .env");
    let env_path_str = env_path.to_string_lossy().to_string();

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["config", "set-port", "5555", "--env-file", &env_path_str],
        None,
    );
    assert!(out.status.success(), "expected success");
    let body = std::fs::read_to_string(&env_path).expect("read .env");
    assert!(
        body.contains("HTTP_PORT=5555"),
        "expected updated canonical port in .env:\n{body}"
    );
    assert!(
        body.contains("SOME_VAR=foo"),
        "expected other vars preserved:\n{body}"
    );
    assert!(
        !body.contains("AGENT_MAIL_HTTP_PORT=1111"),
        "old port should be replaced:\n{body}"
    );
    assert!(
        !body.contains("AGENT_MAIL_HTTP_PORT="),
        "legacy AGENT_MAIL_HTTP_PORT should be removed:\n{body}"
    );
}

// ---- Doctor commands ----

#[test]
fn installed_binary_parity_report_flags_missing_forensic_timeline_fields() {
    let env = TestEnv::new();
    let source_outputs = json!({
        "doctor_check": {
            "healthy": true,
            "forensic_timeline": {
                "schema": "forensic-timeline.v1",
                "current": {
                    "binary_version": "0.2.52",
                    "schema_version": "12",
                    "storage_root": env.storage_root.display().to_string(),
                    "database_path": env.db_path.display().to_string(),
                    "search_index_generation": {
                        "state": "fresh"
                    }
                },
                "recent_recovery_runs": [],
                "artifacts": [],
                "next_actions": ["am doctor support-bundle --bearer-token super-secret"]
            }
        },
        "robot_status": {
            "forensic_timeline": {
                "schema": "forensic-timeline.v1",
                "current": {
                    "binary_version": "0.2.52",
                    "search_index_generation": {
                        "state": "fresh"
                    }
                }
            }
        },
        "robot_search": {
            "search_index": {
                "state": "fresh"
            }
        }
    });
    let installed_outputs = json!({
        "doctor_check": {
            "healthy": true,
            "forensic_timeline": null
        },
        "robot_status": {},
        "robot_search": {
            "search_index": {
                "state": "fresh"
            }
        }
    });

    let report = installed_binary_parity_report(
        &repo_root().join("target/debug/am"),
        Path::new("/usr/local/bin/am"),
        &env.storage_root,
        &env.database_url(),
        &source_outputs,
        &installed_outputs,
    );
    let run_root = installed_binary_parity_artifacts_dir().join(format!(
        "{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::create_dir_all(&run_root).expect("create installed parity artifact root");
    write_json_artifact(&run_root, "missing_forensic_timeline_report.json", &report);

    assert_eq!(report["passed"], false);
    let checks = report["checks"].as_array().expect("checks array");
    assert!(
        checks.iter().any(|check| {
            check["surface"] == "doctor_check"
                && check["json_path"] == "forensic_timeline.schema"
                && check["status"] == "installed_missing"
        }),
        "report should flag missing installed doctor forensic timeline: {report}"
    );
    assert!(
        checks.iter().any(|check| {
            check["surface"] == "robot_status"
                && check["json_path"] == "forensic_timeline.schema"
                && check["status"] == "installed_missing"
        }),
        "report should flag missing installed robot forensic timeline: {report}"
    );
    let report_text = serde_json::to_string(&report).expect("serialize parity report");
    assert!(
        !report_text.contains("super-secret")
            && !report_text.contains(&env.storage_root.display().to_string())
            && !report_text.contains(&env.database_url()),
        "parity report must redact secrets and local paths: {report_text}"
    );
}

#[test]
fn doctor_support_bundle_adversarial_redaction_writes_report() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let forensics = env
        .storage_root
        .join("doctor")
        .join("forensics")
        .join("mailbox.sqlite3")
        .join("repair-20260512_225800_001");
    std::fs::create_dir_all(&forensics).expect("create forensic fixture");
    std::fs::write(
        forensics.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "command": "repair --bearer-token=manifest-command-secret",
            "safe_command": "am doctor support-bundle --bearer-token=manifest-safe-secret --database-url sqlite://user:pass@example.invalid/mail?token=query-secret",
            "env": {
                "HTTP_BEARER_TOKEN": "manifest-token",
                "OpenAi_Api_Key": "sk-manifest-key"
            },
            "subject": "Sensitive forensic subject",
            "body_md": "Private forensic body",
            "attachments": ["private-forensic-screenshot.png"],
            "artifact_path_kind": "raw_forensic_manifest",
            "reason_code": "foreign_key_integrity"
        }))
        .expect("serialize manifest fixture"),
    )
    .expect("write manifest fixture");
    std::fs::write(
        forensics.join("summary.json"),
        serde_json::to_vec_pretty(&json!({
            "command": "repair --token=summary-command-secret",
            "nested": {
                "authorization": "Bearer summary-token",
                "content": "Private summary body"
            },
            "artifact_path_kind": "raw_forensic_summary",
            "reason_code": "repair_completed"
        }))
        .expect("serialize summary fixture"),
    )
    .expect("write summary fixture");

    let stdout_log = env.tmp.path().join("operator_stdout.log");
    let stderr_log = env.tmp.path().join("operator_stderr.log");
    std::fs::write(
        &stdout_log,
        format!(
            "Authorization: Bearer stdout-token\nTOKEN\u{ff1a}stdout-unicode-secret\nDATABASE_URL: sqlite://user:pass@example.invalid/mail\nsubject=Sensitive stdout subject\nbody_md=Private stdout body\nattachments=stdout-secret.png\npath={}\nsource_path_class=operator_supplied_log\ncommand_shape=am doctor support-bundle --json\n",
            env.db_path.display()
        ),
    )
    .expect("write stdout fixture");
    std::fs::write(
        &stderr_log,
        "safe_command=am doctor support-bundle --bearer-token=stderr-secret --json\nreason_code=operator_log\n",
    )
    .expect("write stderr fixture");

    let output_dir = env.tmp.path().join("support-output");
    let output_dir_text = output_dir.display().to_string();
    let stdout_log_text = stdout_log.display().to_string();
    let stderr_log_text = stderr_log.display().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "doctor",
            "support-bundle",
            "--output-dir",
            &output_dir_text,
            "--stdout-log",
            &stdout_log_text,
            "--stderr-log",
            &stderr_log_text,
            "--redact-subjects",
            "--json",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "support-bundle should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let result: Value =
        serde_json::from_slice(&out.stdout).expect("support-bundle JSON should parse");
    let bundle_path = PathBuf::from(result["bundle_path"].as_str().expect("bundle_path string"));
    let mut bundle_text = String::new();
    let mut bundle_files = Vec::new();
    for entry in walkdir::WalkDir::new(&bundle_path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&bundle_path)
            .expect("bundle file under bundle root")
            .display()
            .to_string();
        bundle_files.push(rel);
        bundle_text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
        bundle_text.push('\n');
    }
    bundle_files.sort();
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let searchable = format!("{stdout_text}\n{bundle_text}");
    let forbidden = [
        (
            "manifest_command_secret",
            "manifest-command-secret".to_string(),
        ),
        ("manifest_safe_secret", "manifest-safe-secret".to_string()),
        ("query_secret", "query-secret".to_string()),
        ("manifest_token", "manifest-token".to_string()),
        ("manifest_api_key", "sk-manifest-key".to_string()),
        ("forensic_subject", "Sensitive forensic subject".to_string()),
        ("forensic_body", "Private forensic body".to_string()),
        (
            "forensic_attachment",
            "private-forensic-screenshot.png".to_string(),
        ),
        (
            "summary_command_secret",
            "summary-command-secret".to_string(),
        ),
        ("summary_token", "summary-token".to_string()),
        ("summary_body", "Private summary body".to_string()),
        ("stdout_token", "stdout-token".to_string()),
        ("stdout_unicode_secret", "stdout-unicode-secret".to_string()),
        ("stdout_subject", "Sensitive stdout subject".to_string()),
        ("stdout_body", "Private stdout body".to_string()),
        ("stdout_attachment", "stdout-secret.png".to_string()),
        ("stderr_secret", "stderr-secret".to_string()),
        ("database_credentials", "user:pass".to_string()),
        ("storage_root", env.storage_root.display().to_string()),
        ("database_path", env.db_path.display().to_string()),
    ];
    let leaked: Vec<&str> = forbidden
        .iter()
        .filter_map(|(label, value)| searchable.contains(value).then_some(*label))
        .collect();
    let retained = [
        ("raw_manifest_kind", "raw_forensic_manifest"),
        ("summary_kind", "raw_forensic_summary"),
        ("foreign_key_reason", "foreign_key_integrity"),
        ("operator_log_class", "operator_supplied_log"),
        ("command_shape", "am doctor support-bundle --json"),
        ("redacted_secret_marker", "<redacted-secret>"),
        ("redacted_body_marker", "<redacted-message-body>"),
        ("redacted_path_marker", "<redacted-path>"),
    ];
    let missing_retained: Vec<&str> = retained
        .iter()
        .filter_map(|(label, value)| (!searchable.contains(value)).then_some(*label))
        .collect();
    let forbidden_absent = leaked.is_empty();
    let retained_present = missing_retained.is_empty();

    let run_root = support_bundle_redaction_artifacts_dir().join(format!(
        "{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::create_dir_all(&run_root).expect("create support bundle redaction artifact root");
    let report = json!({
        "schema": "support-bundle-redaction-adversarial.v1",
        "bead": "br-idea-wizard-swarm-reliability-2ac6x.8",
        "bundle_files": bundle_files,
        "forbidden_absent": forbidden_absent,
        "leaked_forbidden_labels": leaked.clone(),
        "retained_present": retained_present,
        "missing_retained_labels": missing_retained.clone(),
        "repro": "rch exec -- cargo test -p mcp-agent-mail-cli --test it integration_runs::doctor_support_bundle_adversarial_redaction_writes_report -- --nocapture"
    });
    write_json_artifact(&run_root, "redaction_report.json", &report);
    write_text_artifact(
        &run_root,
        "support_bundle_stdout.json",
        stdout_text.as_ref(),
    );
    write_text_artifact(
        &run_root,
        "support_bundle_stderr.txt",
        &String::from_utf8_lossy(&out.stderr),
    );
    eprintln!(
        "support bundle redaction artifact root: {}",
        run_root.display()
    );

    assert!(
        leaked.is_empty(),
        "support bundle leaked labels: {leaked:?}"
    );
    assert!(
        missing_retained.is_empty(),
        "support bundle dropped retained labels: {missing_retained:?}"
    );

    // N2 (br-bvq1x.14.2): the reliability snapshot must aggregate the
    // reliability-epic surfaces an incident responder needs in ONE file:
    // runtime identity (J2/J3), host pressure (J1), TUI/runtime loop
    // heartbeats (I1/I2), the unified process-owner model (I4), and the
    // fs-based mailbox-ownership/lock state (D1). Assert each section is
    // present and shaped, with its field_schema documented. HTTP_PORT=1 in
    // the test env makes the liveness/port probes deterministically
    // unreachable, so the snapshot is stable.
    let snapshot: Value = serde_json::from_str(
        &std::fs::read_to_string(bundle_path.join("reports/reliability-snapshot.json"))
            .expect("reliability-snapshot.json present in bundle"),
    )
    .expect("reliability-snapshot.json parses");
    assert_eq!(
        snapshot["schema_version"], "1.1",
        "reliability snapshot schema_version bumped for the I1/I4/D1 sections"
    );
    for section in [
        "runtime_identity",
        "host",
        "tui_liveness",
        "process_owner",
        "process_owner_divergences",
        "mailbox_ownership",
    ] {
        assert!(
            snapshot.get(section).is_some(),
            "reliability snapshot missing section `{section}`: {snapshot:#}"
        );
        assert!(
            snapshot["field_schema"].get(section).is_some(),
            "reliability snapshot field_schema does not document `{section}`"
        );
    }
    // I1/I2: with the server unreachable (HTTP_PORT=1) the loop-liveness
    // probe records an honest `unreachable` source rather than fabricating
    // a verdict.
    assert_eq!(
        snapshot["tui_liveness"]["source"], "unreachable",
        "TUI liveness must report unreachable when no server is up"
    );
    // I4: the five process-owner dimensions are all present.
    for dim in ["expected_service", "actual_processes", "port", "db_path"] {
        assert!(
            snapshot["process_owner"].get(dim).is_some(),
            "process_owner missing dimension `{dim}`"
        );
    }
    assert!(
        snapshot["process_owner_divergences"].is_array(),
        "process_owner_divergences must be an array"
    );
    // D1: the fs-based lock surface exposes the disposition + lock paths.
    assert!(
        snapshot["mailbox_ownership"].get("disposition").is_some(),
        "mailbox_ownership missing disposition"
    );

    // The summary.json quick-triage projection surfaces the new at-a-glance
    // fields so triage does not have to open the full snapshot.
    let summary: Value = serde_json::from_str(
        &std::fs::read_to_string(bundle_path.join("summary.json"))
            .expect("summary.json present in bundle"),
    )
    .expect("summary.json parses");
    for quick_field in [
        "tui_liveness_overall",
        "process_owner_divergence_count",
        "supervisor_respawn_loop",
        "mailbox_ownership_disposition",
    ] {
        assert!(
            summary["reliability_snapshot"].get(quick_field).is_some(),
            "summary.reliability_snapshot missing quick-triage field `{quick_field}`"
        );
    }
}

#[test]
#[ignore = "release gate; set AM_INSTALLED_BINARY_PARITY_BIN to the installed am binary path"]
fn installed_binary_parity_probe_compares_source_and_installed_am() {
    let installed_binary = PathBuf::from(
        std::env::var("AM_INSTALLED_BINARY_PARITY_BIN")
            .expect("set AM_INSTALLED_BINARY_PARITY_BIN to the installed am binary path"),
    );
    assert!(
        installed_binary.is_file(),
        "installed am binary does not exist on this worker: {}",
        installed_binary.display()
    );
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(
        &conn,
        1,
        "installed-parity",
        &env.tmp.path().display().to_string(),
    );
    insert_agent(&conn, 1, 1, "Recipient", "codex-cli", "gpt-5");

    let source_outputs = collect_installed_parity_outputs(&am_bin(), &env);
    let installed_outputs = collect_installed_parity_outputs(&installed_binary, &env);
    let report = installed_binary_parity_report(
        &am_bin(),
        &installed_binary,
        &env.storage_root,
        &env.database_url(),
        &source_outputs,
        &installed_outputs,
    );

    let run_root = installed_binary_parity_artifacts_dir().join(format!(
        "{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::create_dir_all(&run_root).expect("create installed parity artifact root");
    write_json_artifact(&run_root, "source_outputs.json", &source_outputs);
    write_json_artifact(&run_root, "installed_outputs.json", &installed_outputs);
    write_json_artifact(&run_root, "parity_report.json", &report);

    assert_eq!(
        report["passed"],
        true,
        "installed binary parity report failed; see {}: {}",
        run_root.display(),
        report
    );
}

#[test]
fn robot_search_locked_live_index_returns_private_results_with_refresh_alert() {
    let env = TestEnv::new();
    let project_path = env.tmp.path().join("locked-index-project");
    std::fs::create_dir_all(&project_path).unwrap();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    insert_project(
        &conn,
        1,
        "locked-index-project",
        project_path.to_str().unwrap(),
    );
    insert_agent(&conn, 1, 1, "Recipient", "test", "test");
    insert_message(&conn, 1, 1, 1, "original message", "original body");
    insert_recipient(&conn, 1, 1);
    mcp_agent_mail_db::close_db_conn(conn, "seed locked index fixture");
    let index_dir = env.storage_root.join("search_index");
    mcp_agent_mail_db::search_v3::init_or_switch_bridge(&index_dir).unwrap();
    assert_eq!(
        mcp_agent_mail_db::search_v3::backfill_from_db(&env.database_url())
            .unwrap()
            .0,
        1
    );
    // The production backfill retains the actual Tantivy writer in this
    // process while the child CLI attempts its independent refresh.
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    insert_message(&conn, 2, 1, 1, "pending refresh", "private availability");
    insert_recipient(&conn, 2, 1);
    mcp_agent_mail_db::close_db_conn(conn, "commit pending index message");
    let source_bytes = || {
        ["", "-wal", "-shm", "-fsqlite-ns-gate", "-fsqlite-ns-use"]
            .into_iter()
            .map(|suffix| {
                (
                    suffix,
                    std::fs::read(format!("{}{suffix}", env.db_path.display())).ok(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = source_bytes();
    let index_before = snapshot_tree(&index_dir);
    let output = run_am(
        &env.isolated_env(),
        Some(&project_path),
        &[
            "robot",
            "search",
            "pending",
            "--project",
            "locked-index-project",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "private search failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        robot_total_results(&result, "locked index private search"),
        1
    );
    assert_ne!(
        robot_search_index_state(&result, "locked index health"),
        "fresh"
    );
    // br-kp1in.18: a writer held by another process (the running server) is
    // the normal state; the index is stale for a moment, never "unavailable",
    // and nothing is raised as an error on a healthy system.
    assert_ne!(
        robot_search_index_state(&result, "locked index health"),
        "unavailable"
    );
    assert!(
        !result["_alerts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|alert| alert["severity"] == "error"),
        "a writer held elsewhere must not raise an error alert: {result}"
    );
    assert!(
        result["_alerts"].as_array().unwrap().iter().any(|alert| {
            let summary = alert["summary"].as_str().unwrap_or_default();
            summary.contains("Live lexical refresh failed")
                && summary.to_lowercase().contains("writer")
        }),
        "missing explicit writer refusal: {result}"
    );
    assert!(source_bytes() == before, "source family bytes changed");
    assert_eq!(
        snapshot_tree(&index_dir),
        index_before,
        "locked live index changed"
    );
    let replacement = tempfile::TempDir::new().unwrap();
    mcp_agent_mail_db::search_v3::init_or_switch_bridge(replacement.path()).unwrap();
    let recovered = run_am(
        &env.isolated_env(),
        Some(&project_path),
        &[
            "robot",
            "search",
            "pending",
            "--project",
            "locked-index-project",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        recovered.status.success(),
        "refresh after writer release: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let recovered: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(robot_total_results(&recovered, "recovered search"), 1);
    assert_eq!(
        robot_search_index_state(&recovered, "recovered index"),
        "fresh"
    );
    assert!(
        source_bytes() == before,
        "recovery changed source family bytes"
    );
}

#[test]
fn robot_search_sidecarless_canonical_source_stays_private_and_unchanged() {
    let env = TestEnv::new();
    let project_path = env.tmp.path().join("restored-project");
    std::fs::create_dir_all(&project_path).unwrap();
    let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(env.db_path.to_str().unwrap())
        .expect("open canonical recovery fixture");
    conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
        .expect("initialize canonical recovery schema");
    conn.execute_sync(
        "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'restored-project', ?, 0)",
        &[SqlValue::Text(project_path.to_str().unwrap().to_string())],
    ).unwrap();
    conn.execute_raw(
        "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES (1, 1, 'Recipient', 'test', 'test', '', 0, 0);
         INSERT INTO messages (id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts) VALUES (1, 1, 1, 'canonical recovery', 'restored content', 'normal', 0, 1704067200000000);
         INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (1, 1, 'to');",
    ).unwrap();
    drop(conn);
    let before = file_snapshot(&env.db_path);
    let output = run_am(
        &env.isolated_env(),
        Some(&project_path),
        &[
            "robot",
            "search",
            "canonical",
            "--project",
            "restored-project",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "canonical search failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(robot_total_results(&result, "canonical private search"), 1);
    assert_eq!(file_snapshot(&env.db_path), before);
    for suffix in ["-wal", "-shm", "-fsqlite-ns-gate", "-fsqlite-ns-use"] {
        assert!(
            !PathBuf::from(format!("{}{suffix}", env.db_path.display())).exists(),
            "search created source sidecar {suffix}"
        );
    }
    assert!(
        !env.storage_root
            .join("search_index/backfill_state.json")
            .exists()
    );
    let index_dir = result
        .get("search_index")
        .or_else(|| result.get("data").and_then(|data| data.get("search_index")))
        .and_then(|health| health.get("index_dir"))
        .and_then(Value::as_str)
        .expect("search reports its persistent index directory");
    assert!(!Path::new(index_dir).join("backfill_state.json").exists());
}

#[test]
fn startup_recovery_crash_replay_writes_artifacts_and_smokes_repair_and_reconstruct() {
    let env = TestEnv::new();
    let env_vars = env.isolated_env();
    seed_startup_recovery_orphan_recipient(&env);

    let run_root = startup_recovery_artifacts_dir().join(format!(
        "{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::create_dir_all(&run_root).expect("create startup recovery artifact root");
    eprintln!(
        "startup recovery crash replay artifact root: {}",
        run_root.display()
    );
    write_text_artifact(
        &run_root,
        "storage_root.txt",
        &format!(
            "storage_root={}\ndatabase_url={}\n",
            env.storage_root.display(),
            env.database_url()
        ),
    );
    write_text_artifact(
        &run_root,
        "repro.txt",
        "rch exec -- cargo test -p mcp-agent-mail-cli --test it \
         integration_runs::startup_recovery_crash_replay_writes_artifacts_and_smokes_repair_and_reconstruct -- --nocapture\n",
    );
    write_text_artifact(
        &run_root,
        "repro.env",
        "DATABASE_URL=<isolated temp sqlite fixture>\nSTORAGE_ROOT=<isolated temp storage root>\nHOME=<isolated temp home>\nXDG_CONFIG_HOME=<isolated temp config>\nAM_STARTUP_SEARCH_BACKFILL_DELAY_SECS=60 for deterministic reconstruct search transition\n",
    );

    let before = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &["doctor", "check", "--json"],
        None,
    );
    write_text_artifact(
        &run_root,
        "before_doctor.json",
        &String::from_utf8_lossy(&before.stdout),
    );
    write_text_artifact(
        &run_root,
        "before_doctor.stderr.txt",
        &String::from_utf8_lossy(&before.stderr),
    );
    let before_json: Value =
        serde_json::from_slice(&before.stdout).expect("before doctor JSON should parse");
    let before_text = serde_json::to_string(&before_json).expect("serialize before doctor JSON");
    assert!(
        before_text.contains("orphaned message_recipients")
            || before_text.contains("orphaned-recipient"),
        "before doctor output should identify the orphaned-recipient fixture:\n{before_text}"
    );

    let startup = run_startup_server_once(&env);
    write_text_artifact(&run_root, "startup_stdout.txt", &startup.stdout);
    write_text_artifact(&run_root, "startup_stderr.txt", &startup.stderr);
    let startup_combined = format!("{}\n{}", startup.stdout, startup.stderr);
    assert!(
        !startup.timed_out,
        "startup repair should finish before the harness timeout:\n{startup_combined}"
    );
    assert!(
        startup_combined.contains("Automatic mailbox repair completed"),
        "startup output should show automatic repair completion:\n{startup_combined}"
    );
    assert!(
        startup_combined.contains("Forensics:") || startup_combined.contains("forensic bundle:"),
        "startup output should preserve forensic artifact context:\n{startup_combined}"
    );
    assert!(
        !startup_combined.contains("RefCell already borrowed")
            && !startup_combined.contains("panicked at"),
        "startup replay must not panic after repair:\n{startup_combined}"
    );

    let after = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &["doctor", "check", "--json"],
        None,
    );
    assert!(
        after.status.success(),
        "after doctor check should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&after.stdout),
        String::from_utf8_lossy(&after.stderr)
    );
    write_text_artifact(
        &run_root,
        "after_doctor.json",
        &String::from_utf8_lossy(&after.stdout),
    );
    write_text_artifact(
        &run_root,
        "after_doctor.stderr.txt",
        &String::from_utf8_lossy(&after.stderr),
    );
    let after_json: Value =
        serde_json::from_slice(&after.stdout).expect("after doctor JSON should parse");
    assert_doctor_mailbox_recovered(&after_json, "after startup repair");

    let doctor_health = run_am(&env_vars, Some(env.tmp.path()), &["doctor", "health"], None);
    if !doctor_health.status.success() {
        assert!(
            doctor_non_environment_fail_checks(&after_json)
                .as_array()
                .is_some_and(Vec::is_empty),
            "doctor health failed after startup repair with mailbox failures\nstdout:\n{}\nstderr:\n{}\nnon-environment failures:\n{}",
            String::from_utf8_lossy(&doctor_health.stdout),
            String::from_utf8_lossy(&doctor_health.stderr),
            serde_json::to_string_pretty(&doctor_non_environment_fail_checks(&after_json)).unwrap()
        );
    }
    write_text_artifact(
        &run_root,
        "doctor_health.txt",
        &String::from_utf8_lossy(&doctor_health.stdout),
    );

    let robot_status = run_am(
        &env_vars,
        Some(env.tmp.path()),
        &[
            "robot",
            "status",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        robot_status.status.success(),
        "robot status should succeed after startup repair\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&robot_status.stdout),
        String::from_utf8_lossy(&robot_status.stderr)
    );
    write_text_artifact(
        &run_root,
        "robot_status.json",
        &String::from_utf8_lossy(&robot_status.stdout),
    );
    let _: Value =
        serde_json::from_slice(&robot_status.stdout).expect("robot status JSON should parse");

    let stdio = run_stdio_session(&env_vars, &[tool_call(20, "health_check", json!({}))]);
    let stdio_artifact = json!({
        "stdout": stdio.stdout,
        "stderr": stdio.stderr,
        "exit_code": stdio.exit_code,
        "timed_out": stdio.timed_out,
        "responses": stdio.responses,
    });
    write_json_artifact(&run_root, "stdio_smoke.json", &stdio_artifact);
    let stdio_responses = stdio_artifact["responses"]
        .as_array()
        .expect("stdio responses array");
    let health_response = response_by_id(stdio_responses, 20).expect("stdio health_check response");
    assert!(
        !response_is_error(health_response),
        "stdio health_check should succeed: {health_response}"
    );

    let reconstruct_env = TestEnv::new();
    let mut reconstruct_env_vars = reconstruct_env.isolated_env();
    reconstruct_env_vars.push((
        "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS".to_string(),
        "60".to_string(),
    ));
    seed_startup_recovery_archive_only(&reconstruct_env);
    let reconstruct_project_path = reconstruct_env.tmp.path().join("reconstructed-project");
    write_text_artifact(
        &run_root,
        "reconstruct_storage_root.txt",
        &format!(
            "storage_root={}\ndatabase_url={}\n",
            reconstruct_env.storage_root.display(),
            reconstruct_env.database_url()
        ),
    );

    let reconstruct_before = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &["doctor", "check", "--json"],
        None,
    );
    write_text_artifact(
        &run_root,
        "reconstruct_before_doctor.json",
        &String::from_utf8_lossy(&reconstruct_before.stdout),
    );
    write_text_artifact(
        &run_root,
        "reconstruct_before_doctor.stderr.txt",
        &String::from_utf8_lossy(&reconstruct_before.stderr),
    );
    let reconstruct_before_json: Value = serde_json::from_slice(&reconstruct_before.stdout)
        .expect("reconstruct before doctor JSON should parse");
    let reconstruct_before_text =
        serde_json::to_string(&reconstruct_before_json).expect("serialize reconstruct before JSON");
    assert!(
        reconstruct_before_text.contains("Database file does not exist")
            && reconstruct_before_text.contains("doctor reconstruct --dry-run"),
        "before doctor output should identify the archive-backed reconstruct fixture:\n{reconstruct_before_text}"
    );

    let reconstruct_archive_before = snapshot_tree(&reconstruct_env.storage_root.join("projects"));
    let reconstruct_startup =
        run_startup_server_once_at_with_env(&reconstruct_env_vars, &reconstruct_project_path);
    write_text_artifact(
        &run_root,
        "reconstruct_startup_stdout.txt",
        &reconstruct_startup.stdout,
    );
    write_text_artifact(
        &run_root,
        "reconstruct_startup_stderr.txt",
        &reconstruct_startup.stderr,
    );
    let reconstruct_startup_combined = format!(
        "{}\n{}",
        reconstruct_startup.stdout, reconstruct_startup.stderr
    );
    assert!(
        !reconstruct_startup.timed_out && reconstruct_startup.exit_code == Some(1),
        "archive-only startup must refuse before serving:\n{reconstruct_startup_combined}"
    );
    assert!(
        reconstruct_startup_combined.contains("--allow-state-loss")
            && !reconstruct_startup_combined.contains("Automatic mailbox reconstruction completed"),
        "startup must explain the required explicit recovery decision:\n{reconstruct_startup_combined}"
    );
    assert!(
        !reconstruct_startup_combined.contains("RefCell already borrowed")
            && !reconstruct_startup_combined.contains("panicked at"),
        "startup reconstruct replay must not panic:\n{reconstruct_startup_combined}"
    );
    assert!(
        !reconstruct_env.db_path.exists(),
        "refused startup must not publish a database with lost coordination state"
    );
    assert_eq!(
        snapshot_tree(&reconstruct_env.storage_root.join("projects")),
        reconstruct_archive_before,
        "refused startup must preserve authoritative archive evidence"
    );

    // A retry with ordinary mutation confirmation must stay refused, even
    // though startup retained an inspectable reconstruction candidate nearby.
    let reconstruct_refused = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &["doctor", "reconstruct", "--yes", "--json"],
        None,
    );
    write_text_artifact(
        &run_root,
        "reconstruct_refused.json",
        &String::from_utf8_lossy(&reconstruct_refused.stdout),
    );
    write_text_artifact(
        &run_root,
        "reconstruct_refused.stderr.txt",
        &String::from_utf8_lossy(&reconstruct_refused.stderr),
    );
    assert_eq!(reconstruct_refused.status.code(), Some(1));
    let reconstruct_refused_json: Value = serde_json::from_slice(&reconstruct_refused.stdout)
        .expect("refused reconstruct must produce a structured loss disclosure");
    assert_eq!(reconstruct_refused_json["status"], "refused");
    assert!(reconstruct_refused_json["salvage"].is_null());
    assert_eq!(reconstruct_refused_json["salvage_outcome"], "archive_only");
    assert_eq!(
        reconstruct_refused_json["recovery_checkpoint_present"],
        false
    );
    assert_eq!(reconstruct_refused_json["archived_receipts"], 0);
    assert_eq!(reconstruct_refused_json["archived_contacts"], 0);
    assert!(reconstruct_refused_json["delivery_cursor_reset_floor"].is_null());
    assert!(reconstruct_refused_json["recovery_state_limitations"].is_array());
    assert_eq!(reconstruct_refused_json["requires_lossy_recovery"], true);
    assert_eq!(reconstruct_refused_json["allow_state_loss"], false);
    assert_eq!(reconstruct_refused_json["actions_taken"], 0);
    assert!(
        !reconstruct_refused_json["state_loss_risks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(Path::new(reconstruct_refused_json["candidate_path"].as_str().unwrap()).is_file());
    assert!(!reconstruct_env.db_path.exists());
    assert_eq!(
        snapshot_tree(&reconstruct_env.storage_root.join("projects")),
        reconstruct_archive_before
    );

    // Explicit operator acceptance is the recovery path for this fixture;
    // preserve all subsequent native health, search, and transport assertions.
    let reconstruct_operator = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &[
            "doctor",
            "reconstruct",
            "--yes",
            "--allow-state-loss",
            "--json",
        ],
        None,
    );
    write_text_artifact(
        &run_root,
        "reconstruct_operator.json",
        &String::from_utf8_lossy(&reconstruct_operator.stdout),
    );
    write_text_artifact(
        &run_root,
        "reconstruct_operator.stderr.txt",
        &String::from_utf8_lossy(&reconstruct_operator.stderr),
    );
    assert!(
        reconstruct_operator.status.success(),
        "explicit archive-only recovery must succeed:\n{}",
        String::from_utf8_lossy(&reconstruct_operator.stderr)
    );
    let reconstruct_operator_json: Value =
        serde_json::from_slice(&reconstruct_operator.stdout).expect("accepted reconstruct JSON");
    assert_eq!(reconstruct_operator_json["status"], "ok");
    assert_eq!(reconstruct_operator_json["requires_lossy_recovery"], true);
    assert_eq!(reconstruct_operator_json["allow_state_loss"], true);
    assert!(reconstruct_operator_json["salvage"].is_null());
    assert_eq!(reconstruct_operator_json["salvage_outcome"], "archive_only");
    assert_eq!(
        reconstruct_operator_json["recovery_checkpoint_present"],
        false
    );
    assert_eq!(reconstruct_operator_json["archived_receipts"], 0);
    assert_eq!(reconstruct_operator_json["archived_contacts"], 0);
    assert!(reconstruct_operator_json["delivery_cursor_reset_floor"].is_null());
    assert!(reconstruct_operator_json["recovery_state_limitations"].is_array());
    assert!(
        !reconstruct_operator_json["state_loss_risks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(reconstruct_operator_json["recovered"]["messages"], 1);
    assert!(
        String::from_utf8_lossy(&reconstruct_operator.stderr)
            .contains("WARNING: --allow-state-loss")
    );

    let reconstruct_restart =
        run_startup_server_once_at_with_env(&reconstruct_env_vars, &reconstruct_project_path);
    write_text_artifact(
        &run_root,
        "reconstruct_restart_stdout.txt",
        &reconstruct_restart.stdout,
    );
    write_text_artifact(
        &run_root,
        "reconstruct_restart_stderr.txt",
        &reconstruct_restart.stderr,
    );
    assert!(
        !reconstruct_restart.timed_out && reconstruct_restart.exit_code == Some(0),
        "the explicitly recovered mailbox must restart successfully:\n{}\n{}",
        reconstruct_restart.stdout,
        reconstruct_restart.stderr
    );

    let reconstruct_after = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &["doctor", "check", "--json"],
        None,
    );
    assert!(
        reconstruct_after.status.success(),
        "after reconstruct doctor check should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reconstruct_after.stdout),
        String::from_utf8_lossy(&reconstruct_after.stderr)
    );
    write_text_artifact(
        &run_root,
        "reconstruct_after_doctor.json",
        &String::from_utf8_lossy(&reconstruct_after.stdout),
    );
    write_text_artifact(
        &run_root,
        "reconstruct_after_doctor.stderr.txt",
        &String::from_utf8_lossy(&reconstruct_after.stderr),
    );
    let reconstruct_after_json: Value = serde_json::from_slice(&reconstruct_after.stdout)
        .expect("reconstruct after doctor JSON should parse");
    assert_doctor_mailbox_recovered(
        &reconstruct_after_json,
        "after explicit reconstruct and restart",
    );

    let reconstruct_doctor_health = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &["doctor", "health"],
        None,
    );
    if !reconstruct_doctor_health.status.success() {
        assert!(
            doctor_non_environment_fail_checks(&reconstruct_after_json)
                .as_array()
                .is_some_and(Vec::is_empty),
            "doctor health failed after startup reconstruct with mailbox failures\nstdout:\n{}\nstderr:\n{}\nnon-environment failures:\n{}",
            String::from_utf8_lossy(&reconstruct_doctor_health.stdout),
            String::from_utf8_lossy(&reconstruct_doctor_health.stderr),
            serde_json::to_string_pretty(&doctor_non_environment_fail_checks(
                &reconstruct_after_json
            ))
            .unwrap()
        );
    }
    write_text_artifact(
        &run_root,
        "reconstruct_doctor_health.txt",
        &String::from_utf8_lossy(&reconstruct_doctor_health.stdout),
    );

    let reconstruct_robot_status = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &[
            "robot",
            "status",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        reconstruct_robot_status.status.success(),
        "robot status should succeed after startup reconstruct\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reconstruct_robot_status.stdout),
        String::from_utf8_lossy(&reconstruct_robot_status.stderr)
    );
    write_text_artifact(
        &run_root,
        "reconstruct_robot_status.json",
        &String::from_utf8_lossy(&reconstruct_robot_status.stdout),
    );
    let reconstruct_robot_status_json: Value =
        serde_json::from_slice(&reconstruct_robot_status.stdout)
            .expect("reconstruct robot status JSON should parse");
    let reconstruct_search_state_before = robot_search_index_state(
        &reconstruct_robot_status_json,
        "reconstruct robot status before search backfill",
    );
    assert_ne!(
        reconstruct_search_state_before, "fresh",
        "archive-only reconstruct should not claim a fresh Search V3 index before a real backfill"
    );

    let reconstruct_robot_search = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &[
            "robot",
            "search",
            "reconstruct",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        reconstruct_robot_search.status.success(),
        "robot search should refresh Search V3 after startup reconstruct\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reconstruct_robot_search.stdout),
        String::from_utf8_lossy(&reconstruct_robot_search.stderr)
    );
    write_text_artifact(
        &run_root,
        "reconstruct_robot_search.json",
        &String::from_utf8_lossy(&reconstruct_robot_search.stdout),
    );
    let reconstruct_robot_search_json: Value =
        serde_json::from_slice(&reconstruct_robot_search.stdout)
            .expect("reconstruct robot search JSON should parse");
    assert_eq!(
        robot_search_index_state(
            &reconstruct_robot_search_json,
            "reconstruct robot search after backfill"
        ),
        "fresh",
        "robot search should perform the real Search V3 lexical backfill"
    );
    assert!(
        robot_total_results(
            &reconstruct_robot_search_json,
            "reconstruct robot search after backfill"
        ) >= 1,
        "reconstruct robot search should find the archive-reconstructed message: {reconstruct_robot_search_json}"
    );

    let reconstruct_robot_status_after_search = run_am(
        &reconstruct_env_vars,
        Some(&reconstruct_project_path),
        &[
            "robot",
            "status",
            "--agent",
            "Recipient",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        reconstruct_robot_status_after_search.status.success(),
        "robot status should succeed after reconstruct search backfill\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reconstruct_robot_status_after_search.stdout),
        String::from_utf8_lossy(&reconstruct_robot_status_after_search.stderr)
    );
    write_text_artifact(
        &run_root,
        "reconstruct_robot_status_after_search.json",
        &String::from_utf8_lossy(&reconstruct_robot_status_after_search.stdout),
    );
    let reconstruct_robot_status_after_search_json: Value =
        serde_json::from_slice(&reconstruct_robot_status_after_search.stdout)
            .expect("reconstruct robot status after search JSON should parse");
    assert_eq!(
        robot_search_index_state(
            &reconstruct_robot_status_after_search_json,
            "reconstruct robot status after search backfill"
        ),
        "fresh",
        "robot status should report fresh Search V3 health after the real backfill"
    );

    let reconstruct_stdio = run_stdio_session(
        &reconstruct_env_vars,
        &[tool_call(20, "health_check", json!({}))],
    );
    let reconstruct_stdio_artifact = json!({
        "stdout": reconstruct_stdio.stdout,
        "stderr": reconstruct_stdio.stderr,
        "exit_code": reconstruct_stdio.exit_code,
        "timed_out": reconstruct_stdio.timed_out,
        "responses": reconstruct_stdio.responses,
    });
    write_json_artifact(
        &run_root,
        "reconstruct_stdio_smoke.json",
        &reconstruct_stdio_artifact,
    );
    let reconstruct_stdio_responses = reconstruct_stdio_artifact["responses"]
        .as_array()
        .expect("reconstruct stdio responses array");
    let reconstruct_health_response = response_by_id(reconstruct_stdio_responses, 20)
        .expect("reconstruct stdio health_check response");
    assert!(
        !response_is_error(reconstruct_health_response),
        "reconstruct stdio health_check should succeed: {reconstruct_health_response}"
    );

    write_json_artifact(
        &run_root,
        "summary.json",
        &json!({
            "schema": "startup-recovery-crash-replay.v1",
            "bead": "br-idea-wizard-swarm-reliability-2ac6x.3",
            "startup": {
                "exit_code": startup.exit_code,
                "timed_out": startup.timed_out,
                "repair_completed": startup_combined.contains("Automatic mailbox repair completed"),
                "refcell_panic_seen": startup_combined.contains("RefCell already borrowed"),
            },
            "reconstruct_startup": {
                "exit_code": reconstruct_startup.exit_code,
                "timed_out": reconstruct_startup.timed_out,
                "reconstruct_completed": reconstruct_startup_combined.contains("Automatic mailbox reconstruction completed"),
                "state_loss_refused": reconstruct_startup_combined.contains("--allow-state-loss"),
                "refcell_panic_seen": reconstruct_startup_combined.contains("RefCell already borrowed"),
            },
            "reconstruct_operator": {
                "exit_code": reconstruct_operator.status.code(),
                "requires_lossy_recovery": reconstruct_operator_json["requires_lossy_recovery"],
                "allow_state_loss": reconstruct_operator_json["allow_state_loss"],
                "state_loss_risks": reconstruct_operator_json["state_loss_risks"],
            },
            "reconstruct_restart": {
                "exit_code": reconstruct_restart.exit_code,
                "timed_out": reconstruct_restart.timed_out,
            },
            "doctor": {
                "before_healthy": before_json.get("healthy").and_then(Value::as_bool),
                "after_healthy": after_json.get("healthy").and_then(Value::as_bool),
                "doctor_health_exit_code": doctor_health.status.code(),
                "reconstruct_before_healthy": reconstruct_before_json.get("healthy").and_then(Value::as_bool),
                "reconstruct_after_healthy": reconstruct_after_json.get("healthy").and_then(Value::as_bool),
                "reconstruct_doctor_health_exit_code": reconstruct_doctor_health.status.code(),
            },
            "robot_status_exit_code": robot_status.status.code(),
            "reconstruct_robot_status_exit_code": reconstruct_robot_status.status.code(),
            "reconstruct_search_state_before": reconstruct_search_state_before,
            "reconstruct_robot_search_exit_code": reconstruct_robot_search.status.code(),
            "reconstruct_robot_status_after_search_exit_code": reconstruct_robot_status_after_search.status.code(),
            "reconstruct_search_state_after_search": robot_search_index_state(
                &reconstruct_robot_status_after_search_json,
                "summary reconstruct robot status after search backfill"
            ),
            "stdio_health_check_exit_code": stdio_artifact.get("exit_code"),
            "reconstruct_stdio_health_check_exit_code": reconstruct_stdio_artifact.get("exit_code"),
            "frankensqlite_dependency_note": {
                "local_source_path": "/data/projects/frankensqlite/crates/fsqlite-core/src/connection.rs",
                "borrow_boundary": "old schema fingerprint is scoped before self.schema.borrow_mut during reload",
                "binary_under_test": "cargo-built CARGO_BIN_EXE_am, not the installed release binary"
            }
        }),
    );
}

#[test]
fn doctor_check_on_migrated_db_passes() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    // The check reads the client configs in the home folder, so it gets its own.
    let out = run_am(
        &env.isolated_env(),
        Some(env.tmp.path()),
        &["doctor", "check"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Doctor check:"),
        "expected doctor check header:\n{stdout}"
    );
    assert!(
        stdout.contains("All checks passed."),
        "expected all checks passed:\n{stdout}"
    );
}

#[test]
fn doctor_check_and_list_projects_ignore_hostile_repo_dotenv_when_user_config_exists() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(
        &conn,
        1,
        "migrated-mailbox",
        "/Users/tester/projects/mcp_agent_mail",
    );

    env.write_user_config_env(&format!(
        "DATABASE_URL={}\nSTORAGE_ROOT={}\n",
        env.database_url(),
        env.storage_root.display()
    ));

    std::fs::write(
        env.hostile_repo().join(".env"),
        "DATABASE_URL=sqlite:///./storage.sqlite3\nSTORAGE_ROOT=./storage_root\n",
    )
    .expect("write hostile repo .env");
    std::fs::write(
        env.hostile_repo().join("storage.sqlite3"),
        b"this is not a sqlite database",
    )
    .expect("write hostile sqlite placeholder");

    let list_out = run_am_hermetic(
        &env.hermetic_env(),
        Some(env.hostile_repo()),
        &["list-projects", "--json"],
    );
    assert!(
        list_out.status.success(),
        "expected list-projects success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&list_out.stdout),
        String::from_utf8_lossy(&list_out.stderr)
    );
    let projects: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("valid list-projects JSON");
    let projects = projects.as_array().expect("project array");
    assert!(
        projects
            .iter()
            .any(|project| project.get("slug").and_then(|v| v.as_str()) == Some("migrated-mailbox")),
        "expected seeded migrated project, got:\n{}",
        serde_json::to_string_pretty(&projects).unwrap()
    );

    let doctor_out = run_am_hermetic(
        &env.hermetic_env(),
        Some(env.hostile_repo()),
        &["doctor", "check", "--json"],
    );
    assert!(
        doctor_out.status.success(),
        "expected doctor check success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&doctor_out.stdout),
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor: serde_json::Value =
        serde_json::from_slice(&doctor_out.stdout).expect("valid doctor JSON");
    let checks = doctor["checks"].as_array().expect("checks array");
    let database_detail = checks
        .iter()
        .find(|check| check.get("check").and_then(|v| v.as_str()) == Some("database"))
        .and_then(|check| check.get("detail"))
        .and_then(|detail| detail.as_str())
        .expect("database detail");
    assert!(
        database_detail.contains(&env.db_path.display().to_string()),
        "doctor check did not use installer/user-config database:\n{database_detail}"
    );
    assert!(
        !database_detail.contains("./storage.sqlite3"),
        "doctor check incorrectly reported repo-local sqlite path:\n{database_detail}"
    );
}

#[test]
fn doctor_check_json_mode() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.isolated_env(),
        Some(env.tmp.path()),
        &["doctor", "check", "--json"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        value.get("healthy").and_then(|v| v.as_bool()),
        Some(true),
        "expected healthy=true in JSON"
    );
    assert!(
        value.get("summary").and_then(|v| v.as_object()).is_some(),
        "expected summary object"
    );
    let checks = value.get("checks").and_then(|v| v.as_array());
    assert!(checks.is_some(), "expected checks array");
    assert!(!checks.unwrap().is_empty(), "expected non-empty checks");
}

#[test]
fn doctor_read_only_commands_do_not_mutate_fixture_tree() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path)
        .expect("checkpoint read-only doctor fixture");

    let local_bin = env.home_dir.join(".local/bin");
    std::fs::create_dir_all(&local_bin).expect("create local bin");
    write_version_shim(&local_bin.join("am"), "am");
    write_version_shim(&local_bin.join("mcp-agent-mail"), "mcp-agent-mail");

    let mut env_vars = env.isolated_env();
    env_vars.retain(|(key, _)| key != "PATH");
    env_vars.push((
        "PATH".to_string(),
        format!("{}:/usr/local/bin:/usr/bin:/bin", local_bin.display()),
    ));

    let before = snapshot_tree(env.tmp.path());
    for args in [
        &["doctor", "health"][..],
        &["doctor", "check"][..],
        &["doctor", "check", "--json"][..],
    ] {
        let out = run_am_hermetic(&env_vars, Some(env.tmp.path()), args);
        assert!(
            out.status.success(),
            "expected read-only doctor command to succeed for {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if args == &["doctor", "check", "--json"][..] {
            let value: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("valid doctor JSON");
            assert_eq!(
                value.get("healthy").and_then(|v| v.as_bool()),
                Some(true),
                "expected healthy=true in JSON"
            );
        }

        let after = snapshot_tree(env.tmp.path());
        assert_eq!(
            before, after,
            "read-only doctor command mutated the fixture tree: {args:?}"
        );
    }
}

#[test]
fn doctor_check_verbose_shows_details() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.isolated_env(),
        Some(env.tmp.path()),
        &["doctor", "check", "--verbose"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Primary issue:") || stdout.contains("Summary:"),
        "expected operator summary block:\n{stdout}"
    );
    // Verbose mode shows details after the check name
    assert!(
        stdout.contains("SQLite database accessible") || stdout.contains(" - "),
        "expected verbose detail output:\n{stdout}"
    );
}

#[test]
fn doctor_backups_empty_returns_success() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "backups"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("No backups found"),
        "expected empty backups message:\n{stdout}"
    );
}

#[test]
fn doctor_backups_json_empty_returns_array() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "backups", "--json"],
        None,
    );
    assert!(out.status.success(), "expected success");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(value.is_array(), "expected JSON array");
    assert!(
        value.as_array().unwrap().is_empty(),
        "expected empty array for no backups"
    );
}

// ---- Mail status ----

#[test]
fn mail_status_on_seeded_project() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let project_path = env.tmp.path().join("mail_proj");
    std::fs::create_dir_all(&project_path).expect("create project dir");
    let project_path_str = project_path.to_string_lossy().to_string();
    insert_project(&conn, 1, "mail-proj", &project_path_str);
    insert_agent(&conn, 1, 1, "GoldHawk", "test", "test");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["mail", "status", &project_path_str],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Messages") && stdout.contains("Agents"),
        "expected status output with Messages and Agents:\n{stdout}"
    );
}

// ---- File Reservations ----

#[test]
fn file_reservations_list_on_migrated_db() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "fr-list-proj", "/tmp/fr-list-proj");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["file_reservations", "list", "fr-list-proj"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn file_reservations_active_with_seeded_data() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "res-proj", "/tmp/res-proj");
    insert_agent(&conn, 1, 1, "RedLake", "test", "test");
    // Reservation expiring far in the future
    let far_future = 4_102_444_800_000_000i64; // ~2100-01-01
    insert_file_reservation(&conn, 1, 1, 1, "src/*.rs", true, far_future);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["file_reservations", "active", "res-proj"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("src/*.rs") || stdout.contains("RedLake"),
        "expected reservation data in output:\n{stdout}"
    );
}

#[test]
fn file_reservations_soon_returns_expiring() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "soon-proj", "/tmp/soon-proj");
    insert_agent(&conn, 1, 1, "BlueFox", "test", "test");
    // Reservation expiring in 5 minutes from now
    let five_min_from_now = mcp_agent_mail_db::timestamps::now_micros() + 5 * 60 * 1_000_000;
    insert_file_reservation(&conn, 1, 1, 1, "data/*.json", true, five_min_from_now);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["file_reservations", "soon", "soon-proj", "--minutes", "10"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("data/*.json") || stdout.contains("BlueFox"),
        "expected expiring reservation in output:\n{stdout}"
    );
}

// GH#368: the supported server-read mode must use the real MCP resource without
// opening a new local database connection. All state and child servers here are
// private fixtures; these tests never discover or restart an operator's mailbox.
const RESERVATION_READ_TEST_TOKEN: &str = "gh368-private-reservation-read-token"; // ubs:ignore — synthetic credential used only by this private real-server regression fixture

fn reservation_read_fixture() -> (TestEnv, String, String) {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let project = env
        .hostile_repo
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let slug = mcp_agent_mail_core::slugify(&project);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    insert_project(&conn, 1, &slug, &project);
    insert_agent(&conn, 1, 1, "RusticGlen", "test", "test");
    insert_agent(&conn, 2, 1, "BlueLake", "test", "test");
    let future = 4_102_444_800_000_000_i64;
    for (id, agent, path, exclusive, expiry) in [
        (1, 1, "src/**", true, future),
        (2, 2, "src/lib.rs", true, future + 60_000_000),
        (3, 2, "docs/**", false, future + 120_000_000),
        (4, 1, "expired/**", true, 1_704_067_300_000_000),
        (5, 1, "legacy-released/**", true, future),
        (6, 1, "ledger-released/**", true, future),
    ] {
        insert_file_reservation(&conn, id, 1, agent, path, exclusive, expiry);
        conn.execute_sync(
            "UPDATE file_reservations SET created_ts = ? WHERE id = ?",
            &[
                SqlValue::BigInt(1_704_067_200_000_000 + id),
                SqlValue::BigInt(id),
            ],
        )
        .unwrap();
    }
    conn.execute_raw(
        "UPDATE file_reservations SET released_ts = 1704067400000000 WHERE id = 5; \
         INSERT INTO file_reservation_releases (reservation_id, released_ts) \
         VALUES (6, 1704067400000000);",
    )
    .unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();
    (env, project, slug)
}

fn reservation_read_env(env: &TestEnv, port: u16, database_url: &str) -> Vec<(String, String)> {
    let mut vars = env.isolated_env();
    vars.extend([
        ("AM_INTERFACE_MODE".into(), "cli".into()),
        ("DATABASE_URL".into(), database_url.into()),
        ("HTTP_PORT".into(), port.to_string()),
        (
            "HTTP_BEARER_TOKEN".into(),
            RESERVATION_READ_TEST_TOKEN.into(),
        ),
        (
            "HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED".into(),
            "false".into(),
        ),
        ("AM_ATC_ENABLED".into(), "false".into()),
        ("FILE_RESERVATIONS_CLEANUP_ENABLED".into(), "false".into()),
        (
            "AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED".into(),
            "false".into(),
        ),
        ("RUST_LOG".into(), "error".into()),
        ("NO_COLOR".into(), "1".into()),
    ]);
    vars
}

fn reservation_read_success(out: &Output) -> &str {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::str::from_utf8(&out.stdout).expect("UTF-8 CLI output")
}

fn reservation_read_failed_closed(out: &Output) {
    assert!(
        !out.status.success(),
        "read unexpectedly succeeded: {out:?}"
    );
    assert!(
        out.stdout.is_empty(),
        "failed read emitted authoritative-looking data: {out:?}"
    );
    assert!(
        !out.stderr.is_empty(),
        "failed read needs an actionable error"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(RESERVATION_READ_TEST_TOKEN),
        "bearer token must not appear in diagnostics"
    );
}

fn reservation_read_stable_json(mut value: Value) -> Value {
    // Compare all durable output fields. Check, then remove only wall-clock
    // relative values; the two commands run at different instants.
    fn strip_clock(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if map.contains_key("granted_ts") {
                    for key in ["remaining_seconds", "granted_age_seconds"] {
                        assert!(
                            map.get(key).is_some_and(Value::is_i64),
                            "missing {key}: {map:?}"
                        );
                        map.remove(key);
                    }
                    map.remove("remaining");
                    map.remove("granted_at");
                }
                for child in map.values_mut() {
                    strip_clock(child);
                }
            }
            Value::Array(rows) => rows.iter_mut().for_each(strip_clock),
            _ => {}
        }
    }
    let object = value.as_object_mut().unwrap();
    object.remove("_meta");
    object.remove("_alerts");
    object.remove("reservation_read_attestation");
    strip_clock(&mut value);
    value
}

fn reservation_read_stable_text(text: &str) -> String {
    text.lines()
        .filter(|line| !line.starts_with("reservation_read_attestation:"))
        .collect::<Vec<_>>()
        .join("\n")
}

struct ReservationReadServer(std::process::Child);

impl Drop for ReservationReadServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reservation_read_start_server(env: &TestEnv, port: u16) -> ReservationReadServer {
    let log_path = env.tmp.path().join("gh368-private-server.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = Command::new(am_bin())
        .env_clear()
        .envs(reservation_read_env(env, port, &env.database_url()))
        .current_dir(env.hostile_repo())
        .args([
            "serve-http",
            "--no-tui",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("start private MCP server");
    let mut server = ReservationReadServer(child);
    let deadline = Instant::now() + Duration::from_secs(45);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    loop {
        if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            return server;
        }
        assert!(
            Instant::now() < deadline && server.0.try_wait().unwrap().is_none(),
            "private server did not bind: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn reservation_reads_direct_and_real_server_preserve_output_without_local_admission() {
    let (env, project, slug) = reservation_read_fixture();
    let active_uri = format!("resource://file_reservations/{slug}?active_only=true");
    let history_uri =
        format!("resource://file_reservations/{slug}?active_only=false&limit=2&offset=1");
    let cases = [
        vec!["reservations", "--project", &project, "--all", "--json"],
        vec![
            "robot",
            "reservations",
            "--project",
            &project,
            "--agent",
            "BlueLake",
            "--json",
        ],
        vec![
            "robot",
            "navigate",
            &active_uri,
            "--project",
            &project,
            "--json",
        ],
        vec![
            "robot",
            "navigate",
            &history_uri,
            "--project",
            &project,
            "--json",
        ],
        vec!["file_reservations", "active", &project],
        vec!["file_reservations", "active", &project, "--limit", "1"],
        vec!["file_reservations", "list", &project],
        vec!["file_reservations", "list", &project, "--all"],
        vec!["file_reservations", "soon", &project],
        vec!["file_reservations", "conflicts", &project, "src/lib.rs"],
    ];
    let direct_env = reservation_read_env(&env, 1, &env.database_url());
    let before_db = file_snapshot(&env.db_path);
    let direct: Vec<_> = cases
        .iter()
        .map(|args| {
            let out = run_am_hermetic(&direct_env, Some(env.hostile_repo()), args);
            reservation_read_success(&out);
            out
        })
        .collect();
    let data: Value = serde_json::from_slice(&direct[0].stdout).unwrap();
    let paths: Vec<_> = data["all_active"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["src/**", "src/lib.rs", "docs/**"]);
    assert_eq!(data["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(
        file_snapshot(&env.db_path),
        before_db,
        "direct reads changed mailbox bytes"
    );

    let port = unused_loopback_port();
    let mut server = reservation_read_start_server(&env, port);
    // Deliberately unusable local storage: --server has to reach the real MCP
    // resource, not a canonical-SQLite bypass or an accidentally working open.
    let unavailable_db = env.tmp.path().join("unopenable.sqlite3");
    std::fs::write(&unavailable_db, b"GH368: this is not a SQLite database\n").unwrap();
    let unavailable_url = format!("sqlite:///{}", unavailable_db.display());
    let server_env = reservation_read_env(&env, port, &unavailable_url);
    let before_unavailable = file_snapshot(&unavailable_db);
    for (args, direct) in cases.iter().zip(&direct) {
        let mut server_args = args.clone();
        server_args.push("--server");
        let remote = run_am_hermetic(&server_env, Some(env.hostile_repo()), &server_args);
        let remote_text = reservation_read_success(&remote);
        if args.contains(&"--json") {
            let local: Value = serde_json::from_slice(&direct.stdout).unwrap();
            let remote: Value = serde_json::from_str(remote_text).unwrap();
            assert_eq!(remote["_meta"]["project"], slug);
            assert_eq!(
                reservation_read_stable_json(remote),
                reservation_read_stable_json(local),
                "{args:?}"
            );
        } else {
            assert_eq!(
                reservation_read_stable_text(remote_text),
                reservation_read_stable_text(std::str::from_utf8(&direct.stdout).unwrap()),
                "{args:?}"
            );
        }
    }
    assert_eq!(file_snapshot(&unavailable_db), before_unavailable);
    for suffix in ["-wal", "-shm", ".fsqlite-shm", ".fsqlite-wal"] {
        assert!(!PathBuf::from(format!("{}{suffix}", unavailable_db.display())).exists());
    }

    // A failed direct read remains a failure: the CLI never silently changes
    // authority, repairs the local database, or reports an empty reservation set.
    let direct_failure = run_am_hermetic(&server_env, Some(env.hostile_repo()), &cases[0]);
    reservation_read_failed_closed(&direct_failure);
    assert_eq!(file_snapshot(&unavailable_db), before_unavailable);
    for token in ["", "wrong-token"] {
        // Keep a readable local database here: authentication rejection must
        // not be hidden by a successful fallback to that database.
        let mut unauthorized_env = reservation_read_env(&env, port, &env.database_url());
        unauthorized_env.push(("HTTP_BEARER_TOKEN".into(), token.into()));
        let unauthorized = run_am_hermetic(
            &unauthorized_env,
            Some(env.hostile_repo()),
            &[
                "reservations",
                "--project",
                &project,
                "--all",
                "--json",
                "--server",
            ],
        );
        reservation_read_failed_closed(&unauthorized);
        assert!(
            String::from_utf8_lossy(&unauthorized.stderr).contains("authentication failed"),
            "HTTP authentication rejection lost its classification: {}",
            String::from_utf8_lossy(&unauthorized.stderr)
        );
    }
    let unknown = run_am_hermetic(
        &server_env,
        Some(env.hostile_repo()),
        &[
            "reservations",
            "--project",
            "gh368-nonexistent-project",
            "--all",
            "--json",
            "--server",
        ],
    );
    reservation_read_failed_closed(&unknown);
    assert!(
        server.0.try_wait().unwrap().is_none(),
        "read probes stopped the owned server"
    );
    drop(server);
    let offline_env = reservation_read_env(&env, port, &env.database_url());
    let offline = run_am_hermetic(
        &offline_env,
        Some(env.hostile_repo()),
        &[
            "reservations",
            "--project",
            &project,
            "--all",
            "--json",
            "--server",
        ],
    );
    reservation_read_failed_closed(&offline);
}

fn reservation_history_fixture(count: i64, reason: &str) -> (TestEnv, String, String) {
    use std::fmt::Write as _;

    let (env, project, slug) = reservation_read_fixture();
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    insert_agent(&conn, 3, 1, "RetiredVale", "test", "test");
    conn.execute_raw("UPDATE agents SET retired_at=1704067500000000 WHERE id=3; BEGIN")
        .unwrap();
    // Batched inserts keep this real persisted >10,000-row fixture affordable.
    for start in (7..=count).step_by(250) {
        let end = count.min(start + 249);
        let mut sql = String::from(
            "INSERT INTO file_reservations \
             (id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts) VALUES ",
        );
        let mut params = Vec::new();
        for id in start..=end {
            if id != start {
                sql.push(',');
            }
            write!(
                sql,
                "({id}, 1, 3, 'history/{id:05}.rs', 1, ?, {}, 4102444800000000)",
                1_704_067_200_000_000_i64 + id
            )
            .unwrap();
            params.push(SqlValue::Text(reason.to_string()));
        }
        conn.execute_sync(&sql, &params).unwrap();
    }
    conn.execute_raw(
        "UPDATE file_reservations SET released_ts=1704067400000000 WHERE id>=7 AND id%2=0; \
         INSERT INTO file_reservation_releases (reservation_id, released_ts) \
         SELECT id, 1704067400000000 FROM file_reservations WHERE id>=7 AND id%2=1; COMMIT",
    )
    .unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();
    (env, project, slug)
}

fn reservation_read_http_rpc(port: u16, bearer: Option<&str>, request: &Value) -> (u16, Value) {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut socket =
        std::net::TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(45)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = request.to_string();
    write!(
        socket,
        "POST /mcp/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: mcp_agent_mail_rust-agent\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    )
    .unwrap();
    if let Some(bearer) = bearer {
        write!(socket, "Authorization: Bearer {bearer}\r\n").unwrap();
    }
    write!(socket, "\r\n{body}").unwrap();
    let mut response = Vec::new();
    socket
        .take(12 * 1024 * 1024)
        .read_to_end(&mut response)
        .unwrap();
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split]).unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = &response[split + 4..];
    let payload = serde_json::from_slice(body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).into_owned()));
    (status, payload)
}

fn reservation_read_http_resource(port: u16, uri: &str) -> Value {
    let request = json!({
        "jsonrpc": "2.0", "id": "gh377-history", "method": "resources/read",
        "params": {"uri": uri},
    });
    let (status, reply) =
        reservation_read_http_rpc(port, Some(RESERVATION_READ_TEST_TOKEN), &request);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["id"], request["id"]);
    assert!(reply.get("error").is_none(), "{reply}");
    let contents = reply["result"]["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["uri"], uri);
    let text = contents[0]["text"].as_str().unwrap();
    assert!(text.len() <= mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES);
    serde_json::from_str(text).unwrap()
}

fn reservation_read_assert_snapshot_limit(port: u16, slug: &str) {
    let (status, reply) = reservation_read_http_rpc(
        port,
        Some(RESERVATION_READ_TEST_TOKEN),
        &json!({
            "jsonrpc": "2.0", "id": "gh377-limit", "method": "resources/read",
            "params": {"uri": format!(
                "resource://file_reservations/{slug}?snapshot=true&active_only=false&format=json"
            )},
        }),
    );
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply.get("result").is_none(),
        "bounded snapshot unexpectedly fit"
    );
    assert!(
        reply["error"]
            .to_string()
            .contains("FILE_RESERVATION_SNAPSHOT_TOO_LARGE"),
        "snapshot capacity refusal must retain a machine-readable reason: {reply}"
    );
}

fn reservation_read_history_pages(port: u16, slug: &str, first: &Value) -> Vec<Value> {
    let token = first["snapshot_token"].as_str().unwrap();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(first["schema_version"], 1);
    assert_eq!(first["consistency"], "materialized_snapshot");
    assert_eq!(first["supports_release"], true);
    assert_eq!(first["active_only"], false);
    let total = usize::try_from(first["total_count"].as_u64().unwrap()).unwrap();
    let mut rows = Vec::with_capacity(total);
    let mut page = first.clone();
    loop {
        for field in [
            "schema_version",
            "consistency",
            "snapshot_token",
            "supports_release",
            "project",
            "agents",
            "active_only",
            "captured_ts",
            "total_count",
        ] {
            assert_eq!(page[field], first[field], "page authority changed: {field}");
        }
        assert_eq!(page["offset"], rows.len());
        let batch = page["reservations"].as_array().unwrap();
        assert_eq!(page["count"], batch.len());
        assert!(batch.len() <= 250);
        rows.extend(batch.iter().cloned());
        assert!(rows.len() <= total);
        if page["next_offset"].is_null() {
            assert_eq!(rows.len(), total, "terminal page lost reservations");
            return rows;
        }
        assert!(!batch.is_empty(), "nonterminal page must advance");
        assert_eq!(page["next_offset"], rows.len());
        page = reservation_read_http_resource(
            port,
            &format!(
                "resource://file_reservations/{slug}?snapshot_pages=true&snapshot_token={token}&offset={}&active_only=false&format=json",
                rows.len()
            ),
        );
    }
}

fn reservation_read_native_ids(out: &Output) -> Vec<i64> {
    reservation_read_success(out)
        .lines()
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

#[test]
fn reservation_history_real_server_reads_over_snapshot_row_limit_without_local_admission() {
    let (env, project, slug) = reservation_history_fixture(10_001, "retained-history");
    let port = unused_loopback_port();
    let _server = reservation_read_start_server(&env, port);
    reservation_read_assert_snapshot_limit(port, &slug);
    let unavailable = env.tmp.path().join("gh377-unusable-client.sqlite3");
    std::fs::write(
        &unavailable,
        b"History must come from the authenticated server.\n",
    )
    .unwrap();
    let before = file_snapshot(&unavailable);
    let vars = reservation_read_env(&env, port, &format!("sqlite:///{}", unavailable.display()));
    let history_started = Instant::now();
    let history = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &["file_reservations", "list", &project, "--all", "--server"],
    );
    assert_eq!(
        reservation_read_native_ids(&history),
        (1..=10_001).collect::<Vec<_>>()
    );
    let history_text = reservation_read_success(&history);
    for (id, holder) in [
        (7, "RetiredVale"),
        (250, "RetiredVale"),
        (10_001, "RetiredVale"),
    ] {
        let id_text = id.to_string();
        let line = history_text
            .lines()
            .find(|line| line.split_whitespace().next() == Some(id_text.as_str()))
            .unwrap();
        assert!(
            line.contains(holder),
            "retired holder omitted from history: {line}"
        );
        assert!(line.contains(&format!("history/{id:05}.rs")));
    }
    let active = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &["file_reservations", "list", &project, "--server"],
    );
    assert_eq!(reservation_read_native_ids(&active), [1, 2, 3]);
    assert_eq!(file_snapshot(&unavailable), before);
    for suffix in ["-wal", "-shm", ".fsqlite-shm", ".fsqlite-wal"] {
        assert!(!PathBuf::from(format!("{}{suffix}", unavailable.display())).exists());
    }

    // The normal command must select the same authenticated daemon when the
    // configured local mailbox matches, including when its history needs pages.
    let automatic = run_am_hermetic(
        &reservation_read_env(&env, port, &env.database_url()),
        Some(env.hostile_repo()),
        &["file_reservations", "list", &project, "--all"],
    );
    assert_eq!(
        reservation_read_native_ids(&automatic),
        (1..=10_001).collect::<Vec<_>>()
    );
    // These are history reads three through five against the same daemon.
    // Every completed CLI read must release its token: retaining all captures
    // until TTL would exhaust the four-slot cache on the fifth invocation.
    for read_number in 3..=5 {
        let repeated = run_am_hermetic(
            &vars,
            Some(env.hostile_repo()),
            &["file_reservations", "list", &project, "--all", "--server"],
        );
        assert_eq!(
            reservation_read_native_ids(&repeated),
            (1..=10_001).collect::<Vec<_>>(),
            "completed history read {read_number} must not exhaust snapshot slots"
        );
    }
    assert!(
        history_started.elapsed() < Duration::from_secs(300),
        "five history reads must complete inside the cache TTL to distinguish release from expiry"
    );
    assert_eq!(file_snapshot(&unavailable), before);
}

#[test]
fn reservation_history_real_server_byte_pages_remain_immutable_between_requests() {
    let reason = "x".repeat(20_000);
    let (env, project, slug) = reservation_history_fixture(301, &reason);
    let open_writer =
        || mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    // Put the two leases that will change after page zero near the end of the
    // captured order, beyond both the byte boundary and the usual row boundary.
    // Closed again before the server starts: its first start empties the
    // write-ahead file, and the pinned engine then waits for everybody else.
    let preparer = open_writer();
    preparer.execute_raw(
        "BEGIN; UPDATE file_reservations SET agent_id=1, released_ts=NULL WHERE id IN (300,301); \
         DELETE FROM file_reservation_releases WHERE reservation_id IN (300,301); COMMIT",
    ).unwrap();
    preparer.close_sync().unwrap();
    let port = unused_loopback_port();
    let _server = reservation_read_start_server(&env, port);
    reservation_read_assert_snapshot_limit(port, &slug);
    let vars = reservation_read_env(&env, port, &env.database_url());
    let history = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &["file_reservations", "list", &project, "--all", "--server"],
    );
    assert_eq!(
        reservation_read_native_ids(&history),
        (1..=301).collect::<Vec<_>>()
    );
    assert!(history.stdout.len() > 4 * 1024 * 1024);
    assert!(reservation_read_success(&history).contains(&reason));

    let initial_uri = format!(
        "resource://file_reservations/{slug}?snapshot_pages=true&active_only=false&format=json"
    );
    let first = reservation_read_http_resource(port, &initial_uri);
    assert_eq!(first["total_count"], 301);
    let offset = first["next_offset"].as_u64().unwrap();
    assert!(
        offset > 0 && offset < 250,
        "byte-bound page must be short but nonterminal"
    );
    let token = first["snapshot_token"].as_str().unwrap();
    let next_uri = format!(
        "resource://file_reservations/{slug}?snapshot_pages=true&snapshot_token={token}&offset={offset}&active_only=false&format=json"
    );
    let release_uri = format!(
        "resource://file_reservations/{slug}?snapshot_pages=true&snapshot_token={token}&snapshot_release=true&active_only=false&format=json"
    );

    // Same total count, different membership and lease state: a count check or
    // independent offset reads would silently mix these two database versions.
    let writer = open_writer();
    writer.execute_raw(
        "BEGIN IMMEDIATE; \
         INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (300,1800000000000000); \
         UPDATE file_reservations SET expires_ts=4102444860000000 WHERE id=301; \
         DELETE FROM file_reservations WHERE id=250; \
         INSERT INTO file_reservations \
         (id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts) \
         VALUES (302,1,1,'inserted-between-pages.rs',1,'concurrent grant',1704067200000302,4102444800000000); \
         COMMIT",
    ).unwrap();

    for bearer in [None, Some("wrong-history-token")] {
        for uri in [&next_uri, &release_uri] {
            let (status, response) = reservation_read_http_rpc(
                port,
                bearer,
                &json!({
                    "jsonrpc": "2.0", "id": "gh377-denied", "method": "resources/read",
                    "params": {"uri": uri},
                }),
            );
            assert!(matches!(status, 401 | 403), "{status}: {response}");
            assert!(
                response.get("result").is_none(),
                "snapshot token bypassed authentication"
            );
        }
    }
    let (status, response) = reservation_read_http_rpc(
        port,
        Some(RESERVATION_READ_TEST_TOKEN),
        &json!({
            "jsonrpc": "2.0", "id": "gh377-wrong-release-scope", "method": "resources/read",
            "params": {"uri": format!(
                "resource://file_reservations/{slug}?snapshot_pages=true&snapshot_token={token}&snapshot_release=true&active_only=true&format=json"
            )},
        }),
    );
    assert_eq!(status, 200, "{response}");
    assert!(response.get("result").is_none());
    assert_eq!(
        response["error"]["data"]["error"]["type"],
        "PAGED_SNAPSHOT_SCOPE_MISMATCH"
    );

    // Unauthorized or mismatched releases must leave the capture usable.
    let captured = reservation_read_history_pages(port, &slug, &first);
    let ids = |rows: &[Value]| {
        rows.iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&captured), (1..=301).collect::<Vec<_>>());
    assert!(captured[299]["released_ts"].is_null());
    assert_eq!(captured[300]["expires_ts"], "2100-01-01T00:00:00.000000Z");
    let repeated = reservation_read_http_resource(
        port,
        &format!(
            "resource://file_reservations/{slug}?snapshot_pages=true&snapshot_token={token}&offset=0&active_only=false&format=json"
        ),
    );
    assert_eq!(
        repeated, first,
        "retrying an immutable page changed its contents"
    );
    assert_eq!(
        reservation_read_http_resource(port, &release_uri),
        json!({"schema_version": 1, "snapshot_token": token, "released": true})
    );
    let (status, response) = reservation_read_http_rpc(
        port,
        Some(RESERVATION_READ_TEST_TOKEN),
        &json!({
            "jsonrpc": "2.0", "id": "gh377-released-snapshot", "method": "resources/read",
            "params": {"uri": next_uri},
        }),
    );
    assert_eq!(status, 200, "{response}");
    assert!(response.get("result").is_none());
    assert_eq!(
        response["error"]["data"]["error"]["type"],
        "PAGED_SNAPSHOT_EXPIRED"
    );
    assert_eq!(
        reservation_read_http_resource(port, &release_uri),
        json!({"schema_version": 1, "snapshot_token": token, "released": false}),
        "releasing an already released token must be idempotent"
    );

    let fresh = reservation_read_http_resource(port, &initial_uri);
    assert_ne!(fresh["snapshot_token"], first["snapshot_token"]);
    let current = reservation_read_history_pages(port, &slug, &fresh);
    assert_eq!(
        ids(&current),
        (1..=302).filter(|id| *id != 250).collect::<Vec<_>>()
    );
    let released = current.iter().find(|row| row["id"] == 300).unwrap();
    assert_eq!(
        released["released_ts"],
        mcp_agent_mail_db::micros_to_iso(1_800_000_000_000_000)
    );
    let renewed = current.iter().find(|row| row["id"] == 301).unwrap();
    assert_eq!(renewed["expires_ts"], "2100-01-01T00:01:00.000000Z");
    assert_eq!(
        current.last().unwrap()["path_pattern"],
        "inserted-between-pages.rs"
    );
    writer.close_sync().unwrap();
}

/// Scripted transport faults complement the real-server test above. The peer
/// only accepts authenticated resources/read requests, never tools/call.
struct ReservationReadPeer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ReservationReadPeer {
    fn start(mut reply: impl FnMut(&Value) -> Value + Send + 'static) -> Self {
        Self::start_with_status(move |request| (200, reply(request)))
    }

    fn start_with_status(mut reply: impl FnMut(&Value) -> (u16, Value) + Send + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = stop.clone();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_requests = requests.clone();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !worker_stop.load(std::sync::atomic::Ordering::Relaxed)
                && Instant::now() < deadline
            {
                let (mut socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("accept private peer request: {error}"), // ubs:ignore — private test server must fail on unexpected accept errors
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /mcp/ HTTP/1.1"), "{line}");
                let mut content_len = None;
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').expect("HTTP header");
                    if key.eq_ignore_ascii_case("content-length") {
                        content_len = Some(value.trim().parse::<usize>().unwrap());
                    }
                    if key.eq_ignore_ascii_case("authorization") {
                        authorized =
                            value.trim() == format!("Bearer {RESERVATION_READ_TEST_TOKEN}");
                    }
                }
                assert!(authorized, "resource reader omitted its bearer token");
                let size = content_len.expect("content-length");
                assert!(size < 64 * 1024, "unbounded test request");
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                drop(reader);
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["method"], "resources/read");
                worker_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (status, payload) = reply(&request);
                let body = payload.to_string();
                write!(socket, "HTTP/1.1 {status} Test response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        Self {
            port,
            stop,
            requests,
            worker: Some(worker),
        }
    }
}

impl Drop for ReservationReadPeer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("scripted resource peer");
            }
        }
    }
}

fn reservation_read_resource_reply(request: &Value, payload: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": request["id"],
        "result": {"contents": [{"uri": request["params"]["uri"], "mimeType": "application/json", "text": payload.to_string()}]}
    })
}

fn reservation_read_snapshot(project: &str, slug: &str, rows: Vec<Value>) -> Value {
    json!({
        "schema_version": 1, "complete": true,
        "project": {"id": 1, "slug": slug, "human_key": project, "created_at": "2024-01-01T00:00:00Z"},
        "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}],
        "active_only": true, "captured_ts": "2024-02-01T00:00:00Z",
        "count": rows.len(), "reservations": rows,
    })
}

fn reservation_read_legacy_rows(count: usize) -> Vec<Value> {
    (1..=count)
        .map(|id| {
            // v0.3.39 returns holder names, not project_id/agent_id. A retired
            // holder can retain a lease despite being absent from the directory.
            json!({
                "id": id,
                "agent": if id == 27 { "RetiredVale" } else { "RusticGlen" },
                "path_pattern": format!("src/legacy-{id}/**"),
                "exclusive": id % 2 != 0,
                "reason": format!("legacy lease {id}"),
                "created_ts": format!("2024-01-01T00:{:02}:{:02}Z", id / 60, id % 60),
                "expires_ts": "2100-01-01T00:00:00Z",
                "released_ts": null,
            })
        })
        .collect()
}

fn conversation_read_message(id: i64, include_body: bool) -> Value {
    json!({
        "id": id, "project_id": 1, "sender_id": 1,
        "from": "RusticGlen", "from_program": "codex", "from_model": "test-model",
        "to": ["BlueLake"], "subject": format!("Context message {id}"), "topic": "delivery",
        "body_md": include_body.then(|| format!("Full conversation body {id}")),
        "attachments_json": "[]", "thread_id": "TKT-42", "importance": "high",
        "ack_required": true, "recipient_count": 2,
        "acked_count": if id == 43 { 2 } else { 1 },
        "created_ts": 1_704_067_200_000_000_i64 + id * 1_000_000,
    })
}

fn conversation_read_snapshot(project: &str, thread: bool, bodies: bool) -> Value {
    let identity = json!({"id": 1, "slug": "conversation-project", "human_key": project,
        "created_at": 1_704_067_200_000_000_i64});
    if thread {
        json!({
            "schema_version": 1, "complete": true, "project": identity,
            "captured_ts": 1_704_067_300_000_000_i64, "thread_id": "TKT-42",
            "subject": "Context message 41", "since_ts": null, "limit": 2,
            "include_bodies": bodies, "message_count": 3, "omitted_older": 1,
            "participants": ["RusticGlen", "BlueLake"],
            "messages": [conversation_read_message(42, bodies), conversation_read_message(43, bodies)],
        })
    } else {
        json!({
            "schema_version": 1, "complete": true, "project": identity,
            "captured_ts": 1_704_067_300_000_000_i64,
            "message": conversation_read_message(42, true), "thread_id": "TKT-42",
            "position": 2, "total_in_thread": 3,
            "previous": {"id": 41, "from": "BlueLake", "subject": "Earlier reply"},
            "next": {"id": 43, "from": "RusticGlen", "subject": "Later reply"},
        })
    }
}

#[test]
fn conversation_server_reads_render_complete_context_without_local_database_admission() {
    let env = TestEnv::new();
    let project = env
        .hostile_repo
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let expected_project = project.clone();
    let peer = ReservationReadPeer::start(move |request| {
        let uri = request["params"]["uri"].as_str().unwrap();
        let payload = if uri.starts_with("resource://project/") {
            json!({"id": 1, "slug": "conversation-project", "human_key": expected_project,
                "created_at": "2024-01-01T00:00:00Z", "agents": []})
        } else {
            assert!(
                uri.contains("project=conversation-project&context=true"),
                "{uri}"
            );
            let thread = uri.starts_with("resource://thread/TKT-42?");
            if thread {
                assert!(uri.contains("&limit=2&include_bodies="), "{uri}");
            } else {
                assert_eq!(
                    uri,
                    "resource://message/42?project=conversation-project&context=true&format=json"
                );
            }
            conversation_read_snapshot(
                &expected_project,
                thread,
                !uri.contains("include_bodies=false"),
            )
        };
        reservation_read_resource_reply(request, payload)
    });
    let unavailable = env.tmp.path().join("unusable-local.sqlite3");
    std::fs::write(
        &unavailable,
        b"This local file must never be opened as a database.\n",
    )
    .unwrap();
    let before = file_snapshot(&unavailable);
    let vars = reservation_read_env(
        &env,
        peer.port,
        &format!("sqlite:///{}", unavailable.display()),
    );
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "message",
            "42",
            "--project",
            &project,
            "--json",
            "--server",
        ],
    );
    let result: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    assert_eq!(result["_meta"]["project"], "conversation-project");
    let data = &result;
    assert_eq!(data["id"], 42);
    assert_eq!(data["position"], 2);
    assert_eq!(data["total_in_thread"], 3);
    assert_eq!(data["from_program"], "codex");
    assert_eq!(data["from_model"], "test-model");
    assert_eq!(data["body"], "Full conversation body 42");
    assert_eq!(data["ack_status"], "partial (1/2)");
    assert_eq!(data["previous"], "#41 BlueLake: Earlier reply");
    assert_eq!(data["next"], "#43 RusticGlen: Later reply");

    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "thread",
            "TKT-42",
            "--limit",
            "2",
            "--project",
            &project,
            "--json",
            "--server",
        ],
    );
    let result: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    let data = &result;
    assert_eq!(data["message_count"], 3);
    assert_eq!(data["omitted_older"], 1);
    assert_eq!(data["messages"][0]["position"], 2);
    assert_eq!(data["messages"][1]["position"], 3);
    assert_eq!(data["messages"][0]["body"], "Full conversation body 42");
    assert_eq!(data["messages"][1]["ack"], "done");

    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "thread",
            "TKT-42",
            "--limit",
            "2",
            "--project",
            &project,
            "--format",
            "toon",
            "--server",
        ],
    );
    let text = reservation_read_success(&out);
    assert!(text.contains("Context message 42"));
    assert!(!text.contains("Full conversation body"));
    assert_eq!(peer.requests.load(std::sync::atomic::Ordering::Relaxed), 9);
    assert_eq!(file_snapshot(&unavailable), before);
    assert!(!env.db_path.exists());
    assert!(snapshot_tree(&env.storage_root).is_empty());
}

#[test]
fn conversation_server_reads_fail_closed_on_incomplete_or_changed_context() {
    for (thread, failure) in [
        (false, "legacy-response"),
        (true, "legacy-response"),
        (false, "incomplete"),
        (true, "incomplete"),
        (false, "foreign-project"),
        (true, "wrong-window"),
        (false, "missing-neighbor"),
        (false, "wrong-message"),
        (true, "wrong-thread"),
        (false, "changed-project"),
        (true, "changed-project"),
        (false, "wrong-uri"),
        (true, "wrong-id"),
    ] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let mut project_reads = 0;
        let peer = ReservationReadPeer::start(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            if uri.starts_with("resource://project/") {
                project_reads += 1;
                return reservation_read_resource_reply(
                    request,
                    json!({
                        "id": 1, "slug": "conversation-project", "human_key": expected_project,
                        "created_at": if failure == "changed-project" && project_reads > 1 {
                            "2025-01-01T00:00:00Z"
                        } else { "2024-01-01T00:00:00Z" }, "agents": [],
                    }),
                );
            }
            let mut snapshot = conversation_read_snapshot(&expected_project, thread, true);
            match failure {
                "legacy-response" => {
                    snapshot = json!({"id": 42, "body_md": "partial legacy resource"})
                }
                "incomplete" => snapshot["complete"] = json!(false),
                "foreign-project" => snapshot["message"]["project_id"] = json!(2),
                "wrong-window" => {
                    snapshot["messages"].as_array_mut().unwrap().pop();
                }
                "missing-neighbor" => snapshot["previous"] = Value::Null,
                "wrong-message" => snapshot["message"]["id"] = json!(43),
                "wrong-thread" => snapshot["thread_id"] = json!("other-thread"),
                _ => {}
            }
            let mut reply = reservation_read_resource_reply(request, snapshot);
            match failure {
                "wrong-uri" => {
                    reply["result"]["contents"][0]["uri"] = json!("resource://message/43")
                }
                "wrong-id" => reply["id"] = json!("unrelated-request"),
                _ => {}
            }
            reply
        });
        let mut args = vec![
            "robot",
            if thread { "thread" } else { "message" },
            if thread { "TKT-42" } else { "42" },
            "--project",
            &project,
            "--json",
            "--server",
        ];
        if thread {
            args.extend(["--limit", "2"]);
        }
        let out = run_am_hermetic(
            &reservation_read_env(&env, peer.port, &env.database_url()),
            Some(env.hostile_repo()),
            &args,
        );
        eprintln!("conversation context failure scenario: thread={thread}, {failure}");
        reservation_read_failed_closed(&out);
        assert_eq!(
            peer.requests.load(std::sync::atomic::Ordering::Relaxed),
            if failure == "changed-project" { 3 } else { 2 },
            "must reach the intended context validation boundary: {failure}"
        );
        assert!(!env.db_path.exists());
        assert!(snapshot_tree(&env.storage_root).is_empty());
    }
}

#[test]
fn conversation_server_reads_use_real_resources_for_receipts_and_numeric_threads() {
    let (env, project, slug) = reservation_read_fixture();
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    for id in 41..=43 {
        insert_message(
            &conn,
            id,
            1,
            1,
            &format!("Real conversation {id}"),
            &format!("Real body {id}"),
        );
        conn.execute_sync(
            "UPDATE messages SET ack_required=1, created_ts=?, thread_id=? WHERE id=?",
            &[
                SqlValue::BigInt(1_704_067_200_000_000 + id * 1_000_000),
                if id == 41 {
                    SqlValue::Null
                } else {
                    SqlValue::Text("41".into())
                },
                SqlValue::BigInt(id),
            ],
        )
        .unwrap();
        insert_recipient(&conn, id, 1);
        insert_recipient(&conn, id, 2);
    }
    conn.execute_raw(
        "UPDATE message_recipients SET ack_ts=1704067300000000 \
         WHERE (message_id=42 AND agent_id=2) OR message_id=43;",
    )
    .unwrap();
    conn.close_sync().unwrap();
    mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&env.db_path).unwrap();
    let port = unused_loopback_port();
    let server = reservation_read_start_server(&env, port);
    let unavailable = env.tmp.path().join("conversation-client-unusable.sqlite3");
    std::fs::write(
        &unavailable,
        b"The client must use MCP, not this local file.\n",
    )
    .unwrap();
    let before = file_snapshot(&unavailable);
    let client_archive = env.tmp.path().join("conversation-client-archive");
    std::fs::create_dir_all(&client_archive).unwrap();
    let mut vars =
        reservation_read_env(&env, port, &format!("sqlite:///{}", unavailable.display()));
    vars.push(("STORAGE_ROOT".into(), client_archive.display().to_string()));

    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "message",
            "42",
            "--project",
            &project,
            "--json",
            "--server",
        ],
    );
    let result: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    assert_eq!(result["_meta"]["project"], slug);
    let data = &result;
    assert_eq!(data["thread"], "41");
    assert_eq!(data["position"], 2);
    assert_eq!(data["total_in_thread"], 3);
    assert_eq!(data["body"], "Real body 42");
    assert_eq!(data["ack_status"], "partial (1/2)");
    assert_eq!(data["previous"], "#41 RusticGlen: Real conversation 41");
    assert_eq!(data["next"], "#43 RusticGlen: Real conversation 43");
    assert_eq!(data["from_program"], "test");

    for prefix in [vec!["robot", "thread"], vec!["thread"]] {
        let mut args = prefix;
        args.extend([
            "41",
            "--limit",
            "2",
            "--project",
            &project,
            "--json",
            "--server",
        ]);
        let out = run_am_hermetic(&vars, Some(env.hostile_repo()), &args);
        let result: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
        let data = &result;
        assert_eq!(data["thread_id"], "41");
        assert_eq!(data["subject"], "Real conversation 41");
        assert_eq!(data["message_count"], 3);
        assert_eq!(data["omitted_older"], 1);
        assert_eq!(data["messages"][0]["position"], 2);
        assert_eq!(data["messages"][0]["ack"], "partial (1/2)");
        assert_eq!(data["messages"][0]["body"], "Real body 42");
        assert_eq!(data["messages"][1]["position"], 3);
        assert_eq!(data["messages"][1]["ack"], "done");
    }
    drop(server);
    assert_eq!(file_snapshot(&unavailable), before);
    assert!(snapshot_tree(&client_archive).is_empty());
}

#[test]
fn reservation_server_reads_reject_untrusted_identity_envelopes_and_rows() {
    for failure in [
        "project-mismatch",
        "changed-project",
        "wrong-id",
        "wrong-uri",
        "invalid-json",
        "missing-released",
        "invalid-exclusive",
        "invalid-timestamp",
        "malformed-legacy-array",
        "incomplete-snapshot",
        "wrong-count",
        "foreign-project",
        "unknown-holder",
        "snapshot-identity",
        "wrong-active-filter",
        "rpc-error",
    ] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let mut project_reads = 0;
        let peer = ReservationReadPeer::start(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            if uri.starts_with("resource://project/") {
                project_reads += 1;
                let mut descriptor = json!({"id": 1, "slug": "gh368-project", "human_key": expected_project, "created_at": "2024-01-01T00:00:00Z", "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]});
                if failure == "project-mismatch" {
                    descriptor["human_key"] = json!("/unrelated/project");
                } else if failure == "changed-project" && project_reads > 1 {
                    descriptor["created_at"] = json!("2025-01-01T00:00:00Z");
                }
                return reservation_read_resource_reply(request, descriptor);
            }
            assert!(uri.starts_with("resource://file_reservations/gh368-project?"));
            assert!(uri.contains("snapshot=true"));
            let mut row = json!({"id": 1, "project_id": 1, "agent_id": 1, "agent": "RusticGlen", "path_pattern": "src/**", "exclusive": true, "reason": "gh368", "created_ts": "2024-01-01T00:00:00Z", "expires_ts": "2100-01-01T00:00:00Z", "released_ts": null});
            match failure {
                "missing-released" => {
                    row.as_object_mut().unwrap().remove("released_ts");
                }
                "invalid-exclusive" => row["exclusive"] = json!("true"),
                "invalid-timestamp" => row["expires_ts"] = json!("not-a-time"),
                "foreign-project" => row["project_id"] = json!(2),
                "unknown-holder" => row["agent_id"] = json!(2),
                _ => {}
            }
            let mut snapshot =
                reservation_read_snapshot(&expected_project, "gh368-project", vec![row]);
            match failure {
                "malformed-legacy-array" => {
                    snapshot = snapshot["reservations"].clone();
                    snapshot[0].as_object_mut().unwrap().remove("reason");
                }
                "incomplete-snapshot" => snapshot["complete"] = json!(false),
                "wrong-count" => snapshot["count"] = json!(2),
                "snapshot-identity" => {
                    snapshot["project"]["created_at"] = json!("2025-01-01T00:00:00Z")
                }
                "wrong-active-filter" => snapshot["active_only"] = json!(false),
                _ => {}
            }
            let mut reply = reservation_read_resource_reply(request, snapshot);
            match failure {
                "wrong-id" => reply["id"] = json!("another-request"),
                "wrong-uri" => {
                    reply["result"]["contents"][0]["uri"] =
                        json!("resource://file_reservations/another-project")
                }
                "invalid-json" => reply["result"]["contents"][0]["text"] = json!("[{truncated"),
                "rpc-error" => {
                    reply = json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "database is busy (recovery in progress)"}})
                }
                _ => {}
            }
            reply
        });
        let out = run_am_hermetic(
            &reservation_read_env(&env, peer.port, &env.database_url()),
            Some(env.hostile_repo()),
            &[
                "reservations",
                "--project",
                &project,
                "--all",
                "--json",
                "--server",
            ],
        );
        eprintln!("GH368 negative scenario: {failure}");
        reservation_read_failed_closed(&out);
        let expected_reads = match failure {
            "project-mismatch" => 1,
            "changed-project" => 3,
            _ => 2,
        };
        assert_eq!(
            peer.requests.load(std::sync::atomic::Ordering::Relaxed),
            expected_reads,
            "{failure} must fail at the intended resource boundary, not earlier CLI setup"
        );
        assert!(
            !env.db_path.exists(),
            "server read created a local database"
        );
        assert!(
            snapshot_tree(&env.storage_root).is_empty(),
            "server read changed the local archive"
        );
    }
}

#[test]
fn reservation_server_reads_negotiate_legacy_pages_without_local_database_admission() {
    // R3 protocol/fault fixture: the real CLI and HTTP transport run, but the
    // peer substitutes the v0.3.39 resource contract. Compensating real-server
    // coverage is reservation_reads_direct_and_real_server_preserve_output_without_local_admission.
    // Complete native CLI/old-server qualification remains tracked by br-gh368.
    for count in [0, 27, 249] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let peer = ReservationReadPeer::start(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            let payload = if uri.starts_with("resource://project/") {
                json!({"id": 1, "slug": "gh368-project", "human_key": expected_project,
                    "created_at": "2024-01-01T00:00:00Z",
                    "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
            } else {
                let rows = reservation_read_legacy_rows(count);
                if uri.contains("snapshot=true") {
                    assert_eq!(
                        uri,
                        "resource://file_reservations/gh368-project?snapshot=true&active_only=true&format=json"
                    );
                    // v0.3.39 ignores snapshot=true and applies its default
                    // twenty-row page. It is not a completeness witness.
                    json!(rows.into_iter().take(20).collect::<Vec<_>>())
                } else {
                    assert_eq!(
                        uri,
                        "resource://file_reservations/gh368-project?active_only=true&limit=250&offset=0&format=json"
                    );
                    json!(rows)
                }
            };
            reservation_read_resource_reply(request, payload)
        });
        let unavailable = env.tmp.path().join("legacy-client-unusable.sqlite3");
        std::fs::write(
            &unavailable,
            b"The legacy server owns the reservation data.\n",
        )
        .unwrap();
        let before = file_snapshot(&unavailable);
        let vars = reservation_read_env(
            &env,
            peer.port,
            &format!("sqlite:///{}", unavailable.display()),
        );
        let out = run_am_hermetic(
            &vars,
            Some(env.hostile_repo()),
            &[
                "reservations",
                "--project",
                &project,
                "--all",
                "--json",
                "--server",
            ],
        );
        let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
        let rows = data["all_active"].as_array().unwrap();
        assert_eq!(rows.len(), count, "the twenty-row probe must be discarded");
        let paths: std::collections::HashSet<_> = rows
            .iter()
            .map(|row| row["path"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            paths,
            (1..=count)
                .map(|id| format!("src/legacy-{id}/**"))
                .collect()
        );
        assert_eq!(data["reservation_read_attestation"]["source"], "mcp_server");
        assert_eq!(
            data["reservation_read_attestation"]["database_matches_server"],
            Value::Null
        );

        if count == 27 {
            assert!(rows.iter().any(|row| row["agent"] == "RetiredVale"));
            let out = run_am_hermetic(
                &vars,
                Some(env.hostile_repo()),
                &["file_reservations", "active", &project, "--server"],
            );
            let text = reservation_read_success(&out);
            assert!(text.contains("src/legacy-27/**"));
            assert!(text.contains("RetiredVale"));

            let out = run_am_hermetic(
                &vars,
                Some(env.hostile_repo()),
                &[
                    "robot",
                    "navigate",
                    "resource://file_reservations/gh368-project?active_only=true&limit=2&offset=1",
                    "--project",
                    &project,
                    "--json",
                    "--server",
                ],
            );
            let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
            let page = data["data"]["reservations"].as_array().unwrap();
            assert_eq!(page.len(), 2);
            assert_eq!(page[0]["path"], "src/legacy-26/**");
            assert_eq!(page[1]["path"], "src/legacy-25/**");

            // A name in a legacy lease is not a substitute for the server's
            // registered-agent authority when the caller explicitly scopes it.
            let out = run_am_hermetic(
                &vars,
                Some(env.hostile_repo()),
                &[
                    "reservations",
                    "--project",
                    &project,
                    "--agent",
                    "RetiredVale",
                    "--json",
                    "--server",
                ],
            );
            reservation_read_failed_closed(&out);
        }
        assert_eq!(
            peer.requests.load(std::sync::atomic::Ordering::Relaxed),
            if count == 27 { 16 } else { 4 },
            "each read must verify the project around one separate bounded legacy request"
        );
        assert_eq!(file_snapshot(&unavailable), before);
        assert!(!env.db_path.exists());
        assert!(snapshot_tree(&env.storage_root).is_empty());
    }
}

#[test]
fn reservation_server_legacy_history_preserves_released_and_expired_rows() {
    let env = TestEnv::new();
    let project = env
        .hostile_repo
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let expected_project = project.clone();
    let peer = ReservationReadPeer::start(move |request| {
        let uri = request["params"]["uri"].as_str().unwrap();
        let payload = if uri.starts_with("resource://project/") {
            json!({"id": 1, "slug": "gh368-project", "human_key": expected_project,
                "created_at": "2024-01-01T00:00:00Z",
                "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
        } else {
            assert!(
                uri == "resource://file_reservations/gh368-project?snapshot=true&active_only=false&format=json"
                    || uri
                        == "resource://file_reservations/gh368-project?active_only=false&limit=250&offset=0&format=json",
                "history must keep active_only=false through negotiation: {uri}"
            );
            let mut rows = reservation_read_legacy_rows(3);
            rows[1]["released_ts"] = json!("2024-02-01T00:00:00Z");
            rows[2]["expires_ts"] = json!("2024-02-01T00:00:00Z");
            json!(rows)
        };
        reservation_read_resource_reply(request, payload)
    });
    let vars = reservation_read_env(&env, peer.port, &env.database_url());
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &["file_reservations", "list", &project, "--all", "--server"],
    );
    let text = reservation_read_success(&out);
    for id in 1..=3 {
        assert!(text.contains(&format!("src/legacy-{id}/**")));
    }
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "navigate",
            "resource://file_reservations/gh368-project?active_only=false&limit=2",
            "--project",
            &project,
            "--json",
            "--server",
        ],
    );
    let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    let page = data["data"]["reservations"].as_array().unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0]["path"], "src/legacy-3/**");
    assert_eq!(page[0]["released"], false);
    assert_eq!(page[1]["path"], "src/legacy-2/**");
    assert_eq!(page[1]["released"], true);
    assert_eq!(peer.requests.load(std::sync::atomic::Ordering::Relaxed), 8);
    assert!(!env.db_path.exists());
    assert!(snapshot_tree(&env.storage_root).is_empty());
}

#[test]
fn reservation_server_legacy_auth_refusal_never_uses_readable_local_mailbox() {
    let (env, project, slug) = reservation_read_fixture();
    let args = ["reservations", "--project", &project, "--all", "--json"];
    let direct = run_am_hermetic(
        &reservation_read_env(&env, 1, &env.database_url()),
        Some(env.hostile_repo()),
        &args,
    );
    let data: Value = serde_json::from_str(reservation_read_success(&direct)).unwrap();
    assert_eq!(data["all_active"].as_array().unwrap().len(), 3);
    let before = file_snapshot(&env.db_path);
    for status in [401, 403] {
        let expected_project = project.clone();
        let expected_slug = slug.clone();
        let peer = ReservationReadPeer::start_with_status(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            if uri.starts_with("resource://project/") {
                return (
                    200,
                    reservation_read_resource_reply(
                        request,
                        json!({"id": 1, "slug": expected_slug, "human_key": expected_project,
                            "created_at": "2024-01-01T00:00:00Z",
                            "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]}),
                    ),
                );
            }
            if uri.contains("snapshot=true") {
                assert_eq!(
                    uri,
                    format!(
                        "resource://file_reservations/{expected_slug}?snapshot=true&active_only=true&format=json"
                    )
                );
                return (
                    200,
                    reservation_read_resource_reply(
                        request,
                        json!(reservation_read_legacy_rows(1)),
                    ),
                );
            }
            assert_eq!(
                uri,
                format!(
                    "resource://file_reservations/{expected_slug}?active_only=true&limit=250&offset=0&format=json"
                )
            );
            (status, json!({"message": RESERVATION_READ_TEST_TOKEN}))
        });
        let mut server_args = args.to_vec();
        server_args.push("--server");
        let out = run_am_hermetic(
            &reservation_read_env(&env, peer.port, &env.database_url()),
            Some(env.hostile_repo()),
            &server_args,
        );
        reservation_read_failed_closed(&out);
        assert_eq!(peer.requests.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(file_snapshot(&env.db_path), before);
    }
}

#[test]
fn reservation_server_legacy_negotiation_fails_closed_without_retries_or_pagination() {
    for failure in [
        "malformed-probe",
        "oversized-probe",
        "malformed-page",
        "duplicate-page",
        "released-page",
        "full-page",
        "oversized-page",
        "page-object",
        "page-wrong-id",
        "page-wrong-uri",
        "page-rpc-error",
        "page-unauthorized",
        "page-forbidden",
        "page-redirect",
        "changed-project",
        "changed-roster",
    ] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let mut project_reads = 0;
        let peer = ReservationReadPeer::start_with_status(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            if uri.starts_with("resource://project/") {
                project_reads += 1;
                let mut descriptor = json!({"id": 1, "slug": "gh368-project",
                    "human_key": expected_project, "created_at": "2024-01-01T00:00:00Z",
                    "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]});
                if project_reads > 1 {
                    if failure == "changed-project" {
                        descriptor["created_at"] = json!("2025-01-01T00:00:00Z");
                    } else if failure == "changed-roster" {
                        descriptor["agents"][0]["id"] = json!(2);
                    }
                }
                return (200, reservation_read_resource_reply(request, descriptor));
            }
            if uri.contains("snapshot=true") {
                assert_eq!(
                    uri,
                    "resource://file_reservations/gh368-project?snapshot=true&active_only=true&format=json"
                );
                let mut rows = reservation_read_legacy_rows(if failure == "oversized-probe" {
                    251
                } else {
                    20
                });
                if failure == "malformed-probe" {
                    rows[0].as_object_mut().unwrap().remove("released_ts");
                }
                return (200, reservation_read_resource_reply(request, json!(rows)));
            }
            assert_eq!(
                uri,
                "resource://file_reservations/gh368-project?active_only=true&limit=250&offset=0&format=json",
                "negotiation must never request another page or a different resource"
            );
            let count = match failure {
                "full-page" => 250,
                "oversized-page" => 251,
                _ => 27,
            };
            let mut rows = reservation_read_legacy_rows(count);
            match failure {
                "malformed-page" => rows[0]["exclusive"] = json!("true"),
                "duplicate-page" => rows.push(rows[0].clone()),
                "released-page" => rows[0]["released_ts"] = json!("2024-02-01T00:00:00Z"),
                _ => {}
            }
            let payload = if failure == "page-object" {
                reservation_read_snapshot(&expected_project, "gh368-project", rows)
            } else {
                json!(rows)
            };
            let mut reply = reservation_read_resource_reply(request, payload);
            match failure {
                "page-wrong-id" => reply["id"] = json!("unrelated-request"),
                "page-wrong-uri" => {
                    reply["result"]["contents"][0]["uri"] =
                        json!("resource://file_reservations/another-project")
                }
                "page-rpc-error" => {
                    reply = json!({"jsonrpc": "2.0", "id": request["id"],
                        "error": {"code": -32603, "message": RESERVATION_READ_TEST_TOKEN}});
                }
                "page-unauthorized" | "page-forbidden" | "page-redirect" => {
                    let status = match failure {
                        "page-unauthorized" => 401,
                        "page-forbidden" => 403,
                        _ => 307,
                    };
                    return (status, json!({"message": RESERVATION_READ_TEST_TOKEN}));
                }
                _ => {}
            }
            (200, reply)
        });
        let mut commands = vec![vec![
            "reservations",
            "--project",
            &project,
            "--all",
            "--json",
            "--server",
        ]];
        if failure == "full-page" {
            commands.push(vec![
                "file_reservations",
                "active",
                &project,
                "--limit",
                "1",
                "--server",
            ]);
            commands.push(vec![
                "robot",
                "navigate",
                "resource://file_reservations/gh368-project?active_only=true&limit=1",
                "--project",
                &project,
                "--json",
                "--server",
            ]);
        }
        for args in &commands {
            let out = run_am_hermetic(
                &reservation_read_env(&env, peer.port, &env.database_url()),
                Some(env.hostile_repo()),
                args,
            );
            eprintln!("GH368 legacy failure scenario: {failure}, {args:?}");
            reservation_read_failed_closed(&out);
        }
        let expected_reads = match failure {
            "malformed-probe" | "oversized-probe" => 2,
            "changed-project" | "changed-roster" => 4,
            _ => 3,
        };
        assert_eq!(
            peer.requests.load(std::sync::atomic::Ordering::Relaxed),
            expected_reads * commands.len(),
            "{failure} must stop at its failing boundary without retries or OFFSET pages"
        );
        assert!(!env.db_path.exists());
        assert!(snapshot_tree(&env.storage_root).is_empty());
    }
}

#[test]
fn reservation_server_reads_preserve_active_leases_when_client_clock_is_ahead() {
    // R3 protocol fixture: the compiled CLI and HTTP transport are real. Both
    // server protocols say these leases are active at their authority's clock.
    // Local wall time may affect displays, but must not remove those leases.
    let expires = "2024-02-02T00:00:00Z";
    assert!(
        mcp_agent_mail_db::now_micros() > mcp_agent_mail_db::iso_to_micros(expires).unwrap(),
        "fixture must exercise a client clock ahead of the server"
    );
    for legacy in [false, true] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let peer = ReservationReadPeer::start(move |request| {
            let uri = request["params"]["uri"].as_str().unwrap();
            let agents = json!([
                {"id": 1, "name": "RusticGlen", "project_id": 1},
                {"id": 2, "name": "BlueLake", "project_id": 1}
            ]);
            let payload = if uri.starts_with("resource://project/") {
                json!({"id": 1, "slug": "gh368-project", "human_key": expected_project,
                    "created_at": "2024-01-01T00:00:00Z", "agents": agents})
            } else {
                let mut rows = reservation_read_legacy_rows(2);
                rows[0]["path_pattern"] = json!("src/**");
                rows[1]["path_pattern"] = json!("src/lib.rs");
                rows[1]["agent"] = json!("BlueLake");
                for row in &mut rows {
                    row["exclusive"] = json!(true);
                    row["expires_ts"] = json!(expires);
                }
                if legacy {
                    assert!(
                        uri == "resource://file_reservations/gh368-project?snapshot=true&active_only=true&format=json"
                            || uri
                                == "resource://file_reservations/gh368-project?active_only=true&limit=250&offset=0&format=json"
                    );
                    json!(rows)
                } else {
                    assert_eq!(
                        uri,
                        "resource://file_reservations/gh368-project?snapshot=true&active_only=true&format=json"
                    );
                    for (index, row) in rows.iter_mut().enumerate() {
                        row["project_id"] = json!(1);
                        row["agent_id"] = json!(index + 1);
                    }
                    let mut snapshot =
                        reservation_read_snapshot(&expected_project, "gh368-project", rows);
                    snapshot["agents"] = agents;
                    snapshot
                }
            };
            reservation_read_resource_reply(request, payload)
        });
        let vars = reservation_read_env(&env, peer.port, &env.database_url());
        let uri = "resource://file_reservations/gh368-project?active_only=true&limit=2";
        let cases = [
            vec![
                "reservations",
                "--project",
                &project,
                "--all",
                "--json",
                "--server",
            ],
            vec![
                "robot",
                "reservations",
                "--project",
                &project,
                "--all",
                "--json",
                "--server",
            ],
            vec![
                "robot",
                "navigate",
                uri,
                "--project",
                &project,
                "--json",
                "--server",
            ],
            vec!["file_reservations", "active", &project, "--server"],
            vec!["file_reservations", "list", &project, "--server"],
            vec!["file_reservations", "soon", &project, "--server"],
            vec![
                "file_reservations",
                "conflicts",
                &project,
                "src/lib.rs",
                "--server",
            ],
        ];
        for args in &cases {
            let out = run_am_hermetic(&vars, Some(env.hostile_repo()), args);
            let text = reservation_read_success(&out);
            if args.contains(&"--json") {
                let data: Value = serde_json::from_str(text).unwrap();
                let navigate = args.get(1) == Some(&"navigate");
                let rows = if navigate {
                    &data["data"]["reservations"]
                } else {
                    assert_eq!(data["conflicts"].as_array().unwrap().len(), 1);
                    assert_eq!(data["reservation_read_attestation"]["source"], "mcp_server");
                    &data["all_active"]
                };
                let actual: std::collections::HashSet<_> = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| {
                        (
                            row["path"].as_str().unwrap(),
                            row["agent"].as_str().unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(
                    actual,
                    std::collections::HashSet::from([
                        ("src/**", "RusticGlen"),
                        ("src/lib.rs", "BlueLake")
                    ]),
                    "legacy={legacy}, args={args:?}"
                );
            } else {
                for expected in ["src/**", "src/lib.rs", "RusticGlen", "BlueLake"] {
                    assert!(text.contains(expected), "missing {expected}: {text}");
                }
            }
        }
        assert_eq!(
            peer.requests.load(std::sync::atomic::Ordering::Relaxed),
            cases.len() * if legacy { 4 } else { 3 }
        );
        assert!(!env.db_path.exists());
        assert!(snapshot_tree(&env.storage_root).is_empty());
    }
}

#[test]
fn reservation_server_reads_accept_verified_empty_results_and_preserve_navigation_pages() {
    let env = TestEnv::new();
    let project = env
        .hostile_repo
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let expected_project = project.clone();
    let mut reservation_reads = 0;
    let peer = ReservationReadPeer::start(move |request| {
        let uri = request["params"]["uri"].as_str().unwrap();
        let payload = if uri.starts_with("resource://project/") {
            json!({"id": 1, "slug": "gh368-project", "human_key": expected_project, "created_at": "2024-01-01T00:00:00Z", "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
        } else {
            assert!(uri.starts_with("resource://file_reservations/gh368-project?"));
            assert!(
                uri.contains("snapshot=true&active_only=true&format=json")
                    && !uri.contains("limit=")
                    && !uri.contains("offset="),
                "expected a complete snapshot before applying local navigation: {uri}"
            );
            reservation_reads += 1;
            let rows = if reservation_reads == 1 {
                Vec::new()
            } else {
                // The MCP resource returns ascending creation order. Native
                // navigate uses descending creation order, then applies its
                // page. Passing limit/offset straight through selects the
                // wrong leases even if the JSON shape remains the same.
                (1..=9)
                    .map(|id| {
                        json!({
                            "id": id, "project_id": 1, "agent_id": 1,
                            "agent": "RusticGlen", "path_pattern": format!("page-{id}/**"),
                            "exclusive": id % 2 == 0, "reason": "gh368",
                            "created_ts": format!("2024-01-{id:02}T00:00:00Z"),
                            "expires_ts": "2100-01-01T00:00:00Z", "released_ts": null
                        })
                    })
                    .collect::<Vec<_>>()
            };
            reservation_read_snapshot(&expected_project, "gh368-project", rows)
        };
        reservation_read_resource_reply(request, payload)
    });
    let vars = reservation_read_env(&env, peer.port, &env.database_url());
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "reservations",
            "--project",
            &project,
            "--all",
            "--json",
            "--server",
        ],
    );
    let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    assert_eq!(data["all_active"], json!([]));
    assert_eq!(data["reservation_read_attestation"]["source"], "mcp_server");
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "robot",
            "navigate",
            "resource://file_reservations/gh368-project?active_only=true&limit=2&offset=7",
            "--project",
            &project,
            "--json",
            "--server",
        ],
    );
    let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    let rows = data["data"]["reservations"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "an explicitly requested full page is valid");
    assert_eq!(rows[0]["path"], "page-2/**");
    assert_eq!(rows[1]["path"], "page-1/**");
    assert_eq!(rows[0]["exclusive"], true);
    assert_eq!(rows[1]["exclusive"], false);
    assert!(
        rows.iter()
            .all(|row| row["expires_ts"].is_i64() && row["released"] == false)
    );
    assert!(!env.db_path.exists());
    assert!(snapshot_tree(&env.storage_root).is_empty());
    assert_eq!(peer.requests.load(std::sync::atomic::Ordering::Relaxed), 6);
}

#[test]
fn reservation_server_reads_return_more_than_one_resource_page() {
    let env = TestEnv::new();
    let project = env
        .hostile_repo
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    let expected_project = project.clone();
    let peer = ReservationReadPeer::start(move |request| {
        let uri = request["params"]["uri"].as_str().unwrap();
        let payload = if uri.starts_with("resource://project/") {
            json!({"id": 1, "slug": "gh368-project", "human_key": expected_project,
                "created_at": "2024-01-01T00:00:00Z",
                "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
        } else {
            assert_eq!(
                uri,
                "resource://file_reservations/gh368-project?snapshot=true&active_only=true&format=json"
            );
            let rows = (1..=301).map(|id| json!({
                "id": id, "project_id": 1, "agent_id": 1, "agent": "RusticGlen",
                "path_pattern": format!("src/lease-{id}/**"), "exclusive": true, "reason": "complete snapshot",
                "created_ts": "2024-01-01T00:00:00Z", "expires_ts": "2100-01-01T00:00:00Z", "released_ts": null,
            })).collect();
            reservation_read_snapshot(&expected_project, "gh368-project", rows)
        };
        reservation_read_resource_reply(request, payload)
    });
    let out = run_am_hermetic(
        &reservation_read_env(&env, peer.port, &env.database_url()),
        Some(env.hostile_repo()),
        &[
            "reservations",
            "--project",
            &project,
            "--all",
            "--json",
            "--server",
        ],
    );
    let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    let rows = data["all_active"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        301,
        "complete results must cross the old 250-row cap"
    );
    let paths: std::collections::HashSet<_> = rows
        .iter()
        .map(|row| row["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        paths,
        (1..=301).map(|id| format!("src/lease-{id}/**")).collect()
    );
    assert_eq!(
        peer.requests.load(std::sync::atomic::Ordering::Relaxed),
        3,
        "one complete reservation read must suffice, regardless of row count"
    );
    assert!(!env.db_path.exists());
    assert!(snapshot_tree(&env.storage_root).is_empty());
}

#[test]
fn reservation_server_navigation_rejects_conflicting_project_selectors() {
    for uri in [
        "resource://file_reservations/different-project?active_only=true",
        "resource://file_reservations/gh368-project?active_only=true&project=different-project",
    ] {
        let env = TestEnv::new();
        let project = env
            .hostile_repo
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let expected_project = project.clone();
        let peer = ReservationReadPeer::start(move |request| {
            let payload = if request["params"]["uri"]
                .as_str()
                .unwrap()
                .starts_with("resource://project/")
            {
                json!({"id": 1, "slug": "gh368-project", "human_key": expected_project, "created_at": "2024-01-01T00:00:00Z", "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
            } else {
                json!([])
            };
            reservation_read_resource_reply(request, payload)
        });
        let out = run_am_hermetic(
            &reservation_read_env(&env, peer.port, &env.database_url()),
            Some(env.hostile_repo()),
            &[
                "robot",
                "navigate",
                uri,
                "--project",
                &project,
                "--json",
                "--server",
            ],
        );
        reservation_read_failed_closed(&out);
        assert!(String::from_utf8_lossy(&out.stderr).contains("project"));
        assert!(!env.db_path.exists());
    }
}

#[cfg(unix)]
#[test]
fn reservation_server_reads_escape_project_paths_and_use_explicit_client_token() {
    let env = TestEnv::new();
    let project_path = env.hostile_repo.join("query +%#?é");
    std::fs::create_dir_all(&project_path).unwrap();
    let project = project_path.canonicalize().unwrap().display().to_string();
    let expected_project = project.clone();
    let peer = ReservationReadPeer::start(move |request| {
        let uri = request["params"]["uri"].as_str().unwrap();
        let payload = if uri.starts_with("resource://project/") {
            for encoded in ["%2F", "%20", "%2B", "%25", "%23", "%3F", "%C3%A9"] {
                assert!(
                    uri.contains(encoded),
                    "project component lost {encoded}: {uri}"
                );
            }
            // AGENT_NAME selects the agent, so only that identity is asked for.
            assert!(uri.ends_with("?format=json&agent=RusticGlen"), "{uri}");
            assert_eq!(
                uri.matches('?').count(),
                1,
                "project data became URI query syntax"
            );
            json!({"id": 1, "slug": "gh368-escaped-project", "human_key": expected_project, "created_at": "2024-01-01T00:00:00Z", "agents": [{"id": 1, "name": "RusticGlen", "project_id": 1}]})
        } else {
            assert!(uri.starts_with("resource://file_reservations/gh368-escaped-project?"));
            reservation_read_snapshot(&expected_project, "gh368-escaped-project", Vec::new())
        };
        reservation_read_resource_reply(request, payload)
    });
    let mut vars = reservation_read_env(&env, peer.port, &env.database_url());
    vars.push(("HTTP_BEARER_TOKEN".into(), "unused-server-setting".into()));
    vars.push((
        "AGENT_MAIL_TOKEN".into(),
        RESERVATION_READ_TEST_TOKEN.into(),
    ));
    let out = run_am_hermetic(
        &vars,
        Some(env.hostile_repo()),
        &[
            "reservations",
            "--project",
            &project,
            "--all",
            "--json",
            "--server",
        ],
    );
    let data: Value = serde_json::from_str(reservation_read_success(&out)).unwrap();
    assert_eq!(data["all_active"], json!([]));
    assert_eq!(data["_meta"]["project"], "gh368-escaped-project");
    assert_eq!(peer.requests.load(std::sync::atomic::Ordering::Relaxed), 3);
    assert!(!env.db_path.exists());
}

// ---- Acks ----

#[test]
fn acks_pending_empty_db() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "ack-pend", "/tmp/ack-pend");
    insert_agent(&conn, 1, 1, "GoldFox", "test", "test");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["acks", "pending", "ack-pend", "GoldFox"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn acks_overdue_empty_db() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "ack-over", "/tmp/ack-over");
    insert_agent(&conn, 1, 1, "GoldFox", "test", "test");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["acks", "overdue", "ack-over", "GoldFox"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn list_acks_with_seeded_project() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "ack-proj", "/tmp/ack-proj");
    insert_agent(&conn, 1, 1, "GoldFox", "test", "test");
    insert_agent(&conn, 2, 1, "RedLake", "test", "test");
    // Insert a message with ack_required from RedLake to GoldFox
    insert_message(
        &conn,
        1,
        1,
        2,
        "Need your review",
        "Please review the plan.",
    );
    insert_recipient(&conn, 1, 1);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["list-acks", "--project", "ack-proj", "--agent", "GoldFox"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn beads_show_renders_real_issue_and_preserves_json_response() {
    let env = TestEnv::new();
    let project_dir = std::fs::canonicalize(env.tmp.path()).expect("canonical project path");
    let beads_dir = project_dir.join(".beads");
    let mut child_env = env.isolated_env();
    child_env.extend([
        (
            "PATH".to_string(),
            std::env::var("PATH").expect("test PATH"),
        ),
        ("AM_BR_BIN".to_string(), "br".to_string()),
        ("AM_INTERFACE_MODE".to_string(), "cli".to_string()),
    ]);
    let run_br = |args: &[&str]| {
        let out = Command::new("br")
            .current_dir(env.tmp.path())
            .envs(child_env.iter().map(|(key, value)| (key, value)))
            .env("BEADS_DIR", &beads_dir)
            .env_remove("BEADS_DB")
            .env_remove("BD_DB")
            .env_remove("BD_DATABASE")
            .args([
                "--json",
                "--quiet",
                "--no-daemon",
                "--allow-stale",
                "--no-auto-import",
                "--no-auto-flush",
            ])
            .args(args)
            .output()
            .expect("run real br");
        assert!(
            out.status.success(),
            "br {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_br(&["init", "--prefix", "show"]);
    let created = run_br(&[
        "create",
        "Visible Beads title",
        "--description",
        "Visible Beads description",
        "--priority",
        "1",
    ]);
    let issue: Value = serde_json::from_slice(&created.stdout).expect("created issue JSON");
    let id = issue["id"].as_str().expect("created issue ID");
    let expected = run_br(&["show", id]);
    let project = project_dir.to_str().expect("UTF-8 project path");
    for format in ["table", "json"] {
        let args = ["beads", "show", id, "--path", project, "--format", format];
        let out = run_am(&child_env, Some(env.tmp.path()), &args, None);
        if !out.status.success() {
            write_artifact("beads_show_real_issue", &args, &out);
        }
        assert!(out.status.success(), "am beads show failed: {out:?}");
        if format == "json" {
            let actual: Value = serde_json::from_slice(&out.stdout).expect("am show JSON");
            let expected: Value = serde_json::from_slice(&expected.stdout).expect("br show JSON");
            assert_eq!(
                actual, expected,
                "JSON must retain the complete br response"
            );
        } else {
            let text = String::from_utf8_lossy(&out.stdout);
            for required in [
                id,
                "Visible Beads title",
                "Visible Beads description",
                "P1",
                "open",
            ] {
                assert!(text.contains(required), "missing {required:?} in {text:?}");
            }
        }
    }
}

#[test]
fn robot_handoff_dashboard_writes_artifacts_and_keeps_beads_read_only() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    let project_path = env.tmp.path().join("handoff_project");
    let beads_dir = project_path.join(".beads");
    std::fs::create_dir_all(&beads_dir).expect("create beads dir");
    let project_path_str = project_path.to_string_lossy().to_string();
    insert_project(&conn, 1, "handoff-proj", &project_path_str);
    insert_agent(&conn, 1, 1, "ActiveAgent", "codex-cli", "gpt-5");
    insert_agent(&conn, 2, 1, "ReservedAgent", "codex-cli", "gpt-5");
    insert_agent(&conn, 3, 1, "AckAgent", "codex-cli", "gpt-5");
    insert_agent(&conn, 4, 1, "InactiveAgent", "codex-cli", "gpt-5");
    insert_agent(&conn, 5, 1, "FreshAgent", "codex-cli", "gpt-5");

    let now_us = mcp_agent_mail_db::timestamps::now_micros();
    conn.execute_sync(
        "UPDATE agents SET last_active_ts = ? WHERE name = ?",
        &[
            SqlValue::BigInt(now_us),
            SqlValue::Text("ActiveAgent".to_string()),
        ],
    )
    .expect("mark active agent fresh");
    insert_file_reservation(
        &conn,
        1,
        1,
        2,
        "crates/mcp-agent-mail-cli/src/robot.rs",
        true,
        now_us + 2 * 60 * 60 * 1_000_000,
    );
    conn.execute_sync(
        "INSERT INTO messages (\
            id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts\
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &[
            SqlValue::BigInt(900),
            SqlValue::BigInt(1),
            SqlValue::BigInt(1),
            SqlValue::Text("br-handoff-ack".to_string()),
            SqlValue::Text("Ack needed".to_string()),
            SqlValue::Text("Please confirm handoff state.".to_string()),
            SqlValue::Text("normal".to_string()),
            SqlValue::Bool(true),
            SqlValue::BigInt(now_us - 2 * 60 * 60 * 1_000_000),
        ],
    )
    .expect("insert ack message");
    conn.execute_sync(
        "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) VALUES (?, ?, ?, ?, ?)",
        &[
            SqlValue::BigInt(900),
            SqlValue::BigInt(3),
            SqlValue::Text("to".to_string()),
            SqlValue::Null,
            SqlValue::Null,
        ],
    )
    .expect("insert ack recipient");

    let stale_at = mcp_agent_mail_db::micros_to_iso(now_us - 48 * 60 * 60 * 1_000_000);
    let fresh_at = mcp_agent_mail_db::micros_to_iso(now_us - 5 * 60 * 1_000_000);
    let issues_jsonl = [
        json!({
            "id": "br-handoff-active",
            "title": "Active owner should keep",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": [{"author": "ActiveAgent", "text": "still on it", "created_at": stale_at}]
        }),
        json!({
            "id": "br-handoff-reserved",
            "title": "Reservation should block",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": [{"author": "ReservedAgent", "text": "holding files", "created_at": stale_at}]
        }),
        json!({
            "id": "br-handoff-ack",
            "title": "Ack-required mail should ask owner",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": [{"author": "AckAgent", "text": "waiting", "created_at": stale_at}]
        }),
        json!({
            "id": "br-handoff-inactive",
            "title": "Inactive owner can be taken over",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": [{"author": "InactiveAgent", "text": "started", "created_at": stale_at}]
        }),
        json!({
            "id": "br-handoff-no-owner",
            "title": "No owner can be reopened",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": []
        }),
        json!({
            "id": "br-handoff-fresh-comment",
            "title": "Fresh comment should keep",
            "status": "in_progress",
            "updated_at": stale_at,
            "comments": [{"author": "FreshAgent", "text": "fresh handoff note", "created_at": fresh_at}]
        }),
    ]
    .into_iter()
    .map(|value| serde_json::to_string(&value).expect("serialize issue"))
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let issues_path = beads_dir.join("issues.jsonl");
    std::fs::write(&issues_path, &issues_jsonl).expect("write handoff issues");
    let before = std::fs::read_to_string(&issues_path).expect("read before issues");

    let out = run_am(
        &env.base_env(),
        Some(&project_path),
        &[
            "robot",
            "handoff",
            "--project",
            &project_path_str,
            "--include-fresh",
            "--dry-run",
            "--stale-minutes",
            "60",
            "--active-minutes",
            "30",
            "--fresh-comment-minutes",
            "30",
            "--format",
            "json",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "robot handoff should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("valid handoff JSON");
    let records = report["records"].as_array().expect("records array");
    let action_for = |id: &str| {
        records
            .iter()
            .find(|record| record["id"].as_str() == Some(id))
            .and_then(|record| record["action"].as_str())
            .unwrap_or("")
            .to_string()
    };
    let safe_command_for = |id: &str| {
        records
            .iter()
            .find(|record| record["id"].as_str() == Some(id))
            .and_then(|record| record["safe_command"].as_str())
            .unwrap_or("")
            .to_string()
    };
    assert_eq!(action_for("br-handoff-active"), "keep");
    assert_eq!(action_for("br-handoff-reserved"), "blocked_by_reservation");
    assert_eq!(action_for("br-handoff-ack"), "ask_owner");
    assert_eq!(action_for("br-handoff-inactive"), "takeover_candidate");
    assert_eq!(action_for("br-handoff-no-owner"), "reopen_candidate");
    assert_eq!(action_for("br-handoff-fresh-comment"), "keep");
    assert_eq!(
        report["dry_run"].as_bool(),
        Some(true),
        "handoff command must report dry-run/read-only mode"
    );
    assert!(
        records.iter().any(|record| {
            record["safe_command"].as_str().is_some_and(|command| {
                command.starts_with("cd ")
                    && command.contains(&project_path_str)
                    && command.contains("br update br-handoff-no-owner --status open --json")
            })
        }),
        "expected cwd-anchored proposed reopen command in report:\n{}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    let takeover_command = safe_command_for("br-handoff-inactive");
    assert!(
        takeover_command.starts_with("cd ")
            && takeover_command.contains(&project_path_str)
            && takeover_command.contains("br update br-handoff-inactive --claim --json"),
        "expected cwd-anchored proposed claim command, got: {takeover_command}"
    );
    let after = std::fs::read_to_string(&issues_path).expect("read after issues");
    assert_eq!(after, before, "robot handoff must not mutate beads JSONL");

    let run_root = stale_handoff_artifacts_dir().join(format!(
        "{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::create_dir_all(&run_root).expect("create handoff artifact root");
    write_json_artifact(&run_root, "handoff_report.json", &report);
    write_text_artifact(
        &run_root,
        "stdout.json",
        &String::from_utf8_lossy(&out.stdout),
    );
    write_text_artifact(
        &run_root,
        "stderr.txt",
        &String::from_utf8_lossy(&out.stderr),
    );
    write_text_artifact(&run_root, "issues_before.jsonl", &before);
    write_text_artifact(
        &run_root,
        "repro.txt",
        "rch exec -- cargo test -p mcp-agent-mail-cli --test it integration_runs::robot_handoff_dashboard_writes_artifacts_and_keeps_beads_read_only -- --nocapture\n",
    );
    eprintln!(
        "stale handoff dashboard artifact root: {}",
        run_root.display()
    );
}

// ---- Amctl ----

#[test]
fn amctl_env_shows_variables() {
    let env = TestEnv::new();
    let project = env.tmp.path().join("amctl_proj");
    init_git_repo(&project);

    let project_str = project.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["amctl", "env", "-p", &project_str],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("SLUG="),
        "expected SLUG= in output:\n{stdout}"
    );
    assert!(
        stdout.contains("PROJECT_UID="),
        "expected PROJECT_UID= in output:\n{stdout}"
    );
    assert!(
        stdout.contains("BRANCH="),
        "expected BRANCH= in output:\n{stdout}"
    );
    assert!(
        stdout.contains("AGENT="),
        "expected AGENT= in output:\n{stdout}"
    );
    assert!(
        stdout.contains("CACHE_KEY="),
        "expected CACHE_KEY= in output:\n{stdout}"
    );
    assert!(
        stdout.contains("ARTIFACT_DIR="),
        "expected ARTIFACT_DIR= in output:\n{stdout}"
    );
}

// ---- Clear and reset ----

#[test]
fn clear_and_reset_refuses_without_force_on_non_interactive() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["clear-and-reset-everything"],
        None,
    );
    assert!(
        !out.status.success(),
        "expected failure without --force on non-interactive stdin"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--force") || stderr.contains("non-interactive"),
        "expected force-required error in stderr:\n{stderr}"
    );
}

#[test]
fn clear_and_reset_with_force_and_no_archive_succeeds() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["clear-and-reset-everything", "--force", "--no-archive"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success with --force --no-archive\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // After reset, the database file should be removed
    assert!(
        !env.db_path.exists(),
        "expected database to be removed after reset"
    );
}

/// A running server holds the mailbox activity locks for its whole life. The
/// reset must stop it rather than fail "Resource is temporarily busy", then
/// wipe the mailbox it served.
#[cfg(target_os = "linux")]
#[test]
fn clear_and_reset_stops_a_running_server_holding_the_mailbox() {
    let env = TestEnv::new();
    let port = unused_loopback_port();
    let log_path = env.tmp.path().join("serve-http.log");
    let log = std::fs::File::create(&log_path).expect("create server log");
    let mut server = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("AM_ATC_ENABLED", "false")
        .env("HTTP_PORT", port.to_string())
        .current_dir(env.tmp.path())
        .args(["serve-http", "--no-tui", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(log.try_clone().expect("clone server log"))
        .stderr(log)
        .spawn()
        .expect("start HTTP server");

    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut serving = false;
    while Instant::now() < deadline && matches!(server.try_wait(), Ok(None)) {
        if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok()
            && env.db_path.exists()
        {
            serving = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !serving {
        let _ = server.kill();
        let _ = server.wait();
        panic!(
            "server never started serving:\n{}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
    }

    let out = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("HTTP_PORT", port.to_string())
        .current_dir(env.tmp.path())
        .args(["clear-and-reset-everything", "--force", "--no-archive"])
        .stdin(Stdio::null())
        .output()
        .expect("run clear-and-reset-everything");

    // Reap the server whatever the outcome, so a failure cannot leak it.
    let exit_deadline = Instant::now() + Duration::from_secs(30);
    let mut server_exited = false;
    while Instant::now() < exit_deadline {
        if matches!(server.try_wait(), Ok(Some(_))) {
            server_exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !server_exited {
        let _ = server.kill();
        let _ = server.wait();
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "reset must stop the running server instead of failing busy\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(&format!("Stopping Agent Mail process pid {}", server.id())),
        "reset should name the server it stopped\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        server_exited,
        "the server holding the mailbox should have been stopped"
    );
    assert!(
        !env.db_path.exists(),
        "database should be removed after the reset\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

// ---- Archive commands ----

#[test]
fn archive_list_json_empty_returns_array() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["archive", "list", "--json"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Either empty JSON array or message about no archives
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.trim().is_empty() {
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid JSON");
        assert!(value.is_array(), "expected JSON array");
    }
}

#[test]
fn archive_save_and_list_roundtrip() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    // Archive save requires the storage root to exist and at least one project
    std::fs::create_dir_all(&env.storage_root).expect("create storage root");
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "archive-proj", "/tmp/archive-proj");

    // Save archive
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["archive", "save", "--label", "test-snapshot"],
        None,
    );
    assert!(
        out.status.success(),
        "expected save success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // List archives
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["archive", "list", "--json"],
        None,
    );
    assert!(
        out.status.success(),
        "expected list success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid JSON");
    let arr = value.as_array().expect("JSON array");
    assert!(
        !arr.is_empty(),
        "expected at least one archive after save, got empty array"
    );
}

// ---- Share commands ----

#[test]
fn share_export_dry_run_succeeds() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "export-proj", "/tmp/export-proj");
    insert_agent(&conn, 1, 1, "GoldHawk", "test", "test");

    let output_dir = env.tmp.path().join("export_output");
    let output_str = output_dir.to_string_lossy().to_string();

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["share", "export", "-o", &output_str, "--dry-run"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success for dry-run export\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn share_verify_on_nonexistent_bundle_fails() {
    let env = TestEnv::new();
    let bundle = env.tmp.path().join("nonexistent-bundle");

    let bundle_str = bundle.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["share", "verify", &bundle_str],
        None,
    );
    assert!(
        !out.status.success(),
        "expected failure for nonexistent bundle"
    );
}

// ---- Docs commands ----

#[test]
fn docs_insert_blurbs_dry_run_scans_without_modifying() {
    let env = TestEnv::new();
    let scan_dir = env.tmp.path().join("docs_scan");
    std::fs::create_dir_all(&scan_dir).expect("create scan dir");

    // Create a markdown file with a blurb marker
    let md_file = scan_dir.join("test.md");
    std::fs::write(
        &md_file,
        "# Title\n\nSome content.\n\n<!-- am:blurb -->\n\nMore content.\n",
    )
    .expect("write markdown");

    let scan_dir_str = scan_dir.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "docs",
            "insert-blurbs",
            "--scan-dir",
            &scan_dir_str,
            "--dry-run",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Scanned"),
        "expected 'Scanned' in output:\n{stdout}"
    );
    assert!(
        stdout.contains("(dry run)"),
        "expected '(dry run)' marker:\n{stdout}"
    );
    // Verify file not modified
    let content = std::fs::read_to_string(&md_file).expect("read md");
    assert!(
        !content.contains("am:blurb:end"),
        "dry-run should not insert end markers"
    );
}

#[test]
fn docs_insert_blurbs_applies_end_markers() {
    let env = TestEnv::new();
    let scan_dir = env.tmp.path().join("docs_apply");
    std::fs::create_dir_all(&scan_dir).expect("create scan dir");

    let md_file = scan_dir.join("apply.md");
    std::fs::write(&md_file, "# Title\n\n<!-- am:blurb -->\n\nContent here.\n")
        .expect("write markdown");

    let scan_dir_str = scan_dir.to_string_lossy().to_string();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &[
            "docs",
            "insert-blurbs",
            "--scan-dir",
            &scan_dir_str,
            "--yes",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let content = std::fs::read_to_string(&md_file).expect("read md after apply");
    assert!(
        content.contains("<!-- am:blurb:end -->"),
        "expected end marker inserted:\n{content}"
    );
}

// ---- List projects ----

#[test]
fn list_projects_with_agents_shows_agent_names() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.display().to_string())
        .expect("open sqlite db");
    insert_project(&conn, 1, "agent-proj", "/tmp/agent-proj");
    insert_agent(&conn, 1, 1, "GoldHawk", "test", "test");

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["list-projects", "--include-agents", "--json"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(value.is_array(), "expected JSON array");
    let arr = value.as_array().unwrap();
    assert!(!arr.is_empty(), "expected at least one project");
    // Check that agent info is present
    let project = &arr[0];
    assert!(
        project.get("agents").is_some(),
        "expected agents field with --include-agents"
    );
}

#[test]
fn reconstruct_preview_and_repair_agree_on_reservation_lifecycle_merge() {
    check_reconstruct_preview_reservations(false, false);
}

#[test]
fn reconstruct_preview_and_repair_refuse_ambiguous_reservation_stable_keys() {
    check_reconstruct_preview_reservations(true, false);
}

#[test]
fn reconstruct_preview_models_receipt_reseed_without_touching_chain() {
    check_reconstruct_preview_reservations(false, true);
}

fn check_reconstruct_preview_reservations(ambiguous_source: bool, check_reseed: bool) {
    let preview_env = TestEnv::new();
    let repair_env = TestEnv::new();
    let project_dir = preview_env.storage_root.join("projects/parity-project");
    let profile_dir = project_dir.join("agents/BlueLake");
    let reservations_dir = project_dir.join("file_reservations");
    std::fs::create_dir_all(&profile_dir).unwrap();
    std::fs::create_dir_all(&reservations_dir).unwrap();
    std::fs::write(
        project_dir.join("project.json"),
        r#"{"slug":"parity-project","human_key":"/reconstruct-parity","created_at":0}"#,
    )
    .unwrap();
    std::fs::write(
        profile_dir.join("profile.json"),
        r#"{"name":"BlueLake","program":"codex-cli","model":"test","inception_ts":"2026-08-27T05:00:00Z","last_active_ts":"2026-08-27T05:00:00Z"}"#,
    )
    .unwrap();
    let mut reservation = json!({
        "id": 174, "project": "/reconstruct-parity", "agent": "BlueLake",
        "db_generation": "11111111111111111111111111111111",
        "path_pattern": "src/parity/**", "exclusive": true, "reason": "preview parity",
        "created_ts": "2026-08-27T06:22:00Z", "expires_ts": "2026-08-27T07:22:00Z",
        "released_ts": null,
    });
    std::fs::write(
        reservations_dir.join("id-174-g11111111111111111111111111111111.json"),
        serde_json::to_vec(&reservation).unwrap(),
    )
    .unwrap();
    mcp_agent_mail_db::reconstruct_from_archive(&preview_env.db_path, &preview_env.storage_root)
        .expect("build real source from active archive generation");
    reservation["released_ts"] = "2026-08-27T07:00:00Z".into();
    reservation["db_generation"] = "22222222222222222222222222222222".into();
    std::fs::write(
        reservations_dir.join("id-174-g22222222222222222222222222222222.json"),
        serde_json::to_vec(&reservation).unwrap(),
    )
    .unwrap();
    // The DB has a conflicting later release. Archive-first reconstruction
    // must keep the archive's terminal state, warn, and preserve one identity.
    let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(preview_env.db_path.to_str().unwrap())
        .unwrap();
    assert_eq!(
        conn.query_sync("SELECT COUNT(*) AS n FROM file_reservations", &[])
            .unwrap()[0]
            .get_named::<i64>("n")
            .unwrap(),
        1,
        "the fixture must contain an actual active reservation before salvage"
    );
    conn.execute_raw(
        "UPDATE file_reservations SET released_ts = 1787901000000000; \
         INSERT INTO file_reservation_releases (reservation_id, released_ts) \
         SELECT id, released_ts FROM file_reservations;",
    )
    .unwrap();
    if ambiguous_source {
        // A healthy SQLite image with an ambiguous semantic identity. Merely
        // classifying salvage as readable cannot detect this promotion refusal.
        conn.execute_raw(
            "INSERT INTO file_reservations \
             (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts) \
             SELECT 999, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts \
             FROM file_reservations; \
             INSERT INTO file_reservation_releases (reservation_id, released_ts) \
             VALUES (999, 1787901000000000);",
        )
        .unwrap();
    }
    drop(conn);
    assert!(
        mcp_agent_mail_db::sqlite_recovery_candidate_passes_full_integrity_check(
            &preview_env.db_path
        )
        .unwrap(),
        "the negative must be semantic ambiguity, not SQLite corruption"
    );

    // Independent byte-identical input copies; the actual repair cannot alter
    // what the preview inspected or accidentally validate its scratch output.
    std::fs::copy(&preview_env.db_path, &repair_env.db_path).unwrap();
    let mut pending = vec![preview_env.storage_root.clone()];
    while let Some(source) = pending.pop() {
        for entry in std::fs::read_dir(&source).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let destination = repair_env
                .storage_root
                .join(path.strip_prefix(&preview_env.storage_root).unwrap());
            if entry.file_type().unwrap().is_dir() {
                std::fs::create_dir_all(&destination).unwrap();
                pending.push(path);
            } else {
                assert!(entry.file_type().unwrap().is_file());
                std::fs::copy(path, destination).unwrap();
            }
        }
    }
    assert_eq!(
        std::fs::read(&preview_env.db_path).unwrap(),
        std::fs::read(&repair_env.db_path).unwrap()
    );
    let preview_archive = snapshot_tree(&preview_env.storage_root);
    let repair_archive = snapshot_tree(&repair_env.storage_root);
    assert_eq!(
        preview_archive.keys().collect::<Vec<_>>(),
        repair_archive.keys().collect::<Vec<_>>()
    );
    for (path, original) in &preview_archive {
        let copied = &repair_archive[path];
        // Copy timestamps differ; the before/after preview check below still
        // requires exact metadata preservation on the original tree.
        assert_eq!(copied.kind, original.kind);
        assert_eq!(copied.content_hash, original.content_hash);
        assert_eq!(copied.len, original.len);
        assert_eq!(copied.mode, original.mode);
    }
    let before = snapshot_tree(preview_env.tmp.path());
    let run = |env: &TestEnv, mode: &str| {
        Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .current_dir(env.hostile_repo())
            .args(["doctor", "reconstruct", mode, "--json"])
            .output()
            .unwrap()
    };
    let preview = run(&preview_env, "--dry-run");
    let preview_json: Value = serde_json::from_slice(&preview.stdout).unwrap_or_else(|error| {
        panic!(
            // ubs:ignore — reconstruct integration helper must reject a non-JSON dry-run response
            "preview stdout must be a single JSON value ({error}):\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&preview.stdout),
            String::from_utf8_lossy(&preview.stderr)
        )
    });
    assert_eq!(snapshot_tree(preview_env.tmp.path()), before);
    assert_eq!(preview_json["actions_taken"], 0);
    assert_eq!(preview_json["salvage"]["status"], "would_merge");
    #[cfg(unix)]
    {
        let unsafe_scratch = Command::new(am_bin())
            .env_clear()
            .envs(preview_env.isolated_env())
            .env("TMPDIR", &preview_env.storage_root)
            .current_dir(preview_env.hostile_repo())
            .args(["doctor", "reconstruct", "--dry-run", "--json"])
            .output()
            .unwrap();
        assert!(!unsafe_scratch.status.success());
        assert!(
            String::from_utf8_lossy(&unsafe_scratch.stderr)
                .contains("temporary directory must be outside the mailbox archive")
        );
        assert_eq!(snapshot_tree(preview_env.tmp.path()), before);
    }
    let repair_before = std::fs::read(&repair_env.db_path).unwrap();
    let repair_archive_before = snapshot_tree(&repair_env.storage_root);
    let repaired = run(&repair_env, "--yes");
    if ambiguous_source {
        assert!(!preview.status.success());
        assert!(!repaired.status.success());
        assert_eq!(preview_json["candidate_validation"]["would_refuse"], true);
        let preview_error = preview_json["candidate_validation"]["detail"]
            .as_str()
            .unwrap();
        let repair_error = String::from_utf8_lossy(&repaired.stderr);
        for expected in ["unique stable keys", "src/parity/**", "BlueLake"] {
            assert!(preview_error.contains(expected), "{preview_error}");
            assert!(repair_error.contains(expected), "{repair_error}");
        }
        assert_eq!(std::fs::read(&repair_env.db_path).unwrap(), repair_before);
        // Repair is allowed to retain forensics; authoritative archive files
        // still cannot be rewritten by a refused candidate.
        let repair_archive_after = snapshot_tree(&repair_env.storage_root);
        for (path, original) in repair_archive_before {
            assert_eq!(
                repair_archive_after.get(&path),
                Some(&original),
                "{}",
                path.display()
            );
        }
    } else {
        assert!(
            preview.status.success(),
            "{}",
            String::from_utf8_lossy(&preview.stderr)
        );
        assert!(
            repaired.status.success(),
            "{}",
            String::from_utf8_lossy(&repaired.stderr)
        );
        let repaired_json: Value = serde_json::from_slice(&repaired.stdout).unwrap_or_else(|error| {
            panic!(
                // ubs:ignore — GH#386 regression: real `--yes --json` stdout must be one JSON value
                "reconstruct --yes --json stdout must be a single JSON value ({error}):\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&repaired.stdout),
                String::from_utf8_lossy(&repaired.stderr)
            )
        });
        assert_eq!(repaired_json["status"], "ok");
        assert_eq!(repaired_json["salvage"]["status"], "ok");
        for disclosure in [&preview_json, &repaired_json] {
            assert_eq!(disclosure["salvage_outcome"], "merged");
            assert_eq!(disclosure["requires_lossy_recovery"], false);
            assert_eq!(disclosure["allow_state_loss"], false);
            assert_eq!(disclosure["state_loss_risks"], json!([]));
            assert!(disclosure["recovery_state_limitations"].is_array());
        }
        assert!(
            String::from_utf8_lossy(&repaired.stderr)
                .contains("Reconstructing database from archive at"),
            "progress lines should go to stderr in --json mode"
        );
        assert_eq!(preview_json["candidate_validation"]["status"], "valid");
        assert_eq!(
            preview_json["candidate_validation"]["recovered"]["reservations"],
            1
        );
        assert_eq!(
            preview_json["candidate_validation"]["recovered"]["source_verified"],
            true
        );
        assert!(
            preview_json["candidate_validation"]["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning.as_str().is_some_and(|text| {
                    text.contains("conflicting row/ledger release timestamp")
                        && text.contains("keeping the archive candidate")
                })),
            "preview must report the existing archive-first release precedence: {preview_json}"
        );
        let conn = mcp_agent_mail_db::DbConn::open_file(repair_env.db_path.to_str().unwrap())
            .expect("reopen promoted candidate through the runtime engine");
        let rows = conn
            .query_sync(
                "SELECT path_pattern, released_ts FROM file_reservations",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1, "lifecycle variants must share one identity");
        assert_eq!(
            rows[0].get_named::<String>("path_pattern").unwrap(),
            "src/parity/**"
        );
        assert_eq!(
            rows[0].get_named::<i64>("released_ts").unwrap(),
            1_787_814_000_000_000
        );
        conn.close_sync().unwrap();
        if check_reseed {
            let run_reseed = |mode: &str| {
                Command::new(am_bin())
                    .env_clear()
                    .envs(repair_env.isolated_env())
                    .current_dir(repair_env.hostile_repo())
                    .args([
                        "doctor",
                        "reconstruct",
                        mode,
                        "--json",
                        "--reseed-receipt-chain",
                    ])
                    .output()
                    .unwrap()
            };
            let healthy_before = snapshot_tree(repair_env.tmp.path());
            let refused = run_reseed("--dry-run");
            assert!(!refused.status.success());
            assert!(String::from_utf8_lossy(&refused.stderr).contains("verifies cleanly"));
            assert_eq!(snapshot_tree(repair_env.tmp.path()), healthy_before);

            // The successful real reconstruction above created a real receipt.
            // Add structural corruption without deleting or rewriting its proof.
            let receipt_path = healthy_before
                .keys()
                .find(|path| path.to_string_lossy().ends_with(".receipt.json"))
                .expect("successful promotion wrote a receipt");
            let broken_path = repair_env
                .tmp
                .path()
                .join(receipt_path)
                .with_file_name("broken.receipt.json");
            std::fs::write(&broken_path, b"{}").unwrap();
            let broken_before = snapshot_tree(repair_env.tmp.path());
            let reseed_preview = run_reseed("--dry-run");
            assert!(
                reseed_preview.status.success(),
                "{}",
                String::from_utf8_lossy(&reseed_preview.stderr)
            );
            let preview: Value = serde_json::from_slice(&reseed_preview.stdout).unwrap();
            assert_eq!(preview["candidate_validation"]["status"], "valid");
            assert_eq!(preview["would_reseed_receipt_chain"], true);
            assert_eq!(preview["actions_taken"], 0);
            assert_eq!(snapshot_tree(repair_env.tmp.path()), broken_before);

            let reseeded = run_reseed("--yes");
            assert!(
                reseeded.status.success(),
                "{}",
                String::from_utf8_lossy(&reseeded.stderr)
            );
            let conn = mcp_agent_mail_db::DbConn::open_file(repair_env.db_path.to_str().unwrap())
                .expect("reopen after the previewed receipt reseed");
            assert_eq!(
                conn.query_sync("SELECT COUNT(*) AS n FROM file_reservations", &[])
                    .unwrap()[0]
                    .get_named::<i64>("n")
                    .unwrap(),
                1
            );
            conn.close_sync().unwrap();
            assert!(
                snapshot_tree(repair_env.tmp.path()).keys().any(|path| {
                    path.to_string_lossy().contains(".broken-")
                        && path
                            .file_name()
                            .is_some_and(|name| name == "broken.receipt.json")
                }),
                "the real reseed must preserve the broken chain in quarantine"
            );
        }
    }
}

// ---- Serve commands (dry checks) ----

#[test]
fn explicit_sender_token_mode_refuses_persisted_identity_and_accepts_explicit_sources() {
    check_explicit_sender_token_mode(false);
}

#[test]
fn offline_registration_issues_and_persists_native_sender_credentials() {
    check_explicit_sender_token_mode(true);
}

fn check_explicit_sender_token_mode(direct_registration: bool) {
    let env = TestEnv::new();
    let project = env.hostile_repo().to_str().unwrap();
    let run = |args: &[&str], explicit_mode: bool, token_env: Option<&str>| {
        let mut command = Command::new(am_bin());
        command
            .env_clear()
            .envs(env.isolated_env())
            .env("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "true")
            .current_dir(project)
            .args(args);
        if explicit_mode {
            command.env("AGENT_MAIL_REQUIRE_EXPLICIT_SENDER_TOKEN", "1");
        }
        if let Some(token) = token_env {
            command.env("AGENT_MAIL_SENDER_TOKEN", token);
        }
        command.output().expect("run actual token-policy CLI")
    };
    let registration_args = [
        if direct_registration {
            "agents"
        } else {
            "macros"
        },
        if direct_registration {
            "register"
        } else {
            "start-session"
        },
        "--project",
        project,
        if direct_registration {
            "--name"
        } else {
            "--agent-name"
        },
        "BlueLake",
        "--program",
        "codex-cli",
        "--model",
        "test",
        "--json",
    ];
    let registration = run(&registration_args, false, None);
    assert!(
        registration.status.success(),
        "{}",
        String::from_utf8_lossy(&registration.stderr)
    );
    let identity: Value = serde_json::from_slice(&registration.stdout).unwrap();
    let agent = if direct_registration {
        &identity
    } else {
        &identity["agent"]
    };
    assert!(agent.get("registration_token").is_none());
    assert_eq!(agent["registration_token_returned"], false);
    let registration_token = stored_registration_token(&env, "BlueLake");
    let token = registration_token.as_str();
    assert!(!String::from_utf8_lossy(&registration.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&registration.stderr).contains(token));
    let send = [
        "mail",
        "send",
        "--project",
        project,
        "--from",
        "BlueLake",
        "--to",
        "BlueLake",
        "--subject",
        "explicit identity",
        "--body",
        "durable body",
        "--json",
    ];
    // The existing fail-closed *server* profile requires a valid token, proving
    // default CLI success actually used the persisted registration credential.
    let default_send = run(&send, false, None);
    assert!(
        default_send.status.success(),
        "{}",
        String::from_utf8_lossy(&default_send.stderr)
    );
    let receipt: Value = serde_json::from_slice(&default_send.stdout).unwrap();
    assert_eq!(receipt["receipt_mode"], "redacted");
    assert_eq!(receipt["verified_sender"], true);
    assert!(receipt["id"].as_i64().is_some_and(|id| id > 0));
    for forbidden in ["subject", "body_md", "attachments", "deliveries"] {
        assert!(receipt.get(forbidden).is_none(), "leaked {forbidden}");
    }
    let before_db = file_snapshot(&env.db_path);
    let before_archive = snapshot_tree(&env.storage_root);
    for token_env in [None, Some(" \t ")] {
        let refused = run(&send, true, token_env);
        assert!(!refused.status.success());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(
            error.contains("persisted identity tokens are not reused"),
            "{error}"
        );
        assert!(!error.contains(token));
        assert_eq!(file_snapshot(&env.db_path), before_db);
        assert_eq!(snapshot_tree(&env.storage_root), before_archive);
    }
    let token_path = env.tmp.path().join("sender-token");
    std::fs::write(&token_path, format!("  {token}\n")).unwrap();
    for (flag, value) in [
        ("--sender-token", token),
        ("--sender-token-file", token_path.to_str().unwrap()),
    ] {
        let mut args = send.to_vec();
        args.extend([flag, value]);
        let sent = run(&args, true, None);
        assert!(
            sent.status.success(),
            "{}",
            String::from_utf8_lossy(&sent.stderr)
        );
    }
    let sent = run(&send, true, Some(token));
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let conn = mcp_agent_mail_db::DbConn::open_file(env.db_path.to_str().unwrap()).unwrap();
    let rows = conn
        .query_sync("SELECT COUNT(*) AS n FROM messages", &[])
        .unwrap();
    let count = rows[0].get_named::<i64>("n").unwrap();
    conn.close_sync().unwrap();
    assert_eq!(
        count, 4,
        "only default and three explicitly authorized sends persist"
    );
    if direct_registration {
        // A second process re-registers the existing project/agent through the
        // same native tool, rotates its proof, and can immediately reuse it.
        let registered_again = run(&registration_args, false, None);
        assert!(
            registered_again.status.success(),
            "{}",
            String::from_utf8_lossy(&registered_again.stderr)
        );
        let refreshed: Value = serde_json::from_slice(&registered_again.stdout).unwrap();
        assert_eq!(refreshed["id"], agent["id"]);
        assert!(refreshed.get("registration_token").is_none());
        assert_eq!(refreshed["registration_token_returned"], false);
        let fresh_token = stored_registration_token(&env, "BlueLake");
        assert_ne!(fresh_token, token);
        for output in [&registered_again.stdout, &registered_again.stderr] {
            let text = String::from_utf8_lossy(output);
            assert!(!text.contains(token));
            assert!(!text.contains(&fresh_token));
        }
        let stale = run(&send, true, Some(token));
        assert!(
            !stale.status.success(),
            "rotation must invalidate the old token"
        );
        assert!(!String::from_utf8_lossy(&stale.stderr).contains(token));
        let sent = run(&send, false, None);
        assert!(
            sent.status.success(),
            "{}",
            String::from_utf8_lossy(&sent.stderr)
        );
        let receipt: Value = serde_json::from_slice(&sent.stdout).unwrap();
        assert_eq!(receipt["verified_sender"], true);

        let archived_projects: Vec<_> = std::fs::read_dir(env.storage_root.join("projects"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(archived_projects.len(), 1);
        let archived_project: Value = serde_json::from_slice(
            &std::fs::read(archived_projects[0].join("project.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(archived_project["human_key"], project);
        let profile =
            std::fs::read_to_string(archived_projects[0].join("agents/BlueLake/profile.json"))
                .unwrap();
        let archived: Value = serde_json::from_str(&profile).unwrap();
        assert_eq!(archived["name"], "BlueLake");
        assert!(archived.get("registration_token").is_none());
        assert!(!profile.contains(token));
        assert!(!profile.contains(&fresh_token));

        // Credential export is an explicit choice, still backed by the same
        // persisted token and private sender state as the default path.
        let mut show_args = registration_args.to_vec();
        show_args.push("--show-token");
        let shown = run(&show_args, false, None);
        assert!(
            shown.status.success(),
            "{}",
            String::from_utf8_lossy(&shown.stderr)
        );
        let exported: Value = serde_json::from_slice(&shown.stdout).unwrap();
        let exported_token = exported["registration_token"].as_str().unwrap();
        assert!(!exported_token.is_empty());
        assert_ne!(exported_token, fresh_token);
        assert_eq!(exported_token, stored_registration_token(&env, "BlueLake"));
        assert!(!String::from_utf8_lossy(&shown.stderr).contains(exported_token));
        let sent = run(&send, false, None);
        assert!(
            sent.status.success(),
            "{}",
            String::from_utf8_lossy(&sent.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&sent.stdout).unwrap()["verified_sender"],
            true
        );

        let before_db = file_snapshot(&env.db_path);
        let before_archive = snapshot_tree(&env.storage_root);
        let denied = Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("AM_REGISTRATION_PROOF_GATE_ENABLED", "true")
            .current_dir(project)
            .args(registration_args)
            .output()
            .unwrap();
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("proof"));
        assert_eq!(file_snapshot(&env.db_path), before_db);
        assert_eq!(snapshot_tree(&env.storage_root), before_archive);
        let owner = mcp_agent_mail_server::acquire_mailbox_activity_lock_for_storage_root(
            &env.storage_root,
            mcp_agent_mail_server::MailboxActivityLockMode::Exclusive,
        )
        .unwrap()
        .expect("real owner lock");
        let owned_archive = snapshot_tree(&env.storage_root);
        let denied = run(&registration_args, false, None);
        assert!(!denied.status.success());
        let error = String::from_utf8_lossy(&denied.stderr);
        assert!(
            error.contains("Refusing local SQLite fallback")
                || error.contains("mailbox activity lock is busy"),
            "{error}"
        );
        assert_eq!(file_snapshot(&env.db_path), before_db);
        assert_eq!(snapshot_tree(&env.storage_root), owned_archive);
        drop(owner);
    }
}

#[test]
fn serve_http_preserves_existing_client_configs_by_default() {
    check_serve_http_client_config_setup(false);
}

// GH#403: real cross-process flock contention must delay startup, including
// systemd admission, without turning a busy CLI writer into a restart loop.
#[cfg(target_os = "linux")]
mod startup_mailbox_locks {
    use super::*;
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    struct Server {
        child: std::process::Child,
        notify: UnixDatagram,
        notifications: Vec<String>,
        log_path: PathBuf,
        address: std::net::SocketAddr,
    }

    impl Server {
        fn start(env: &TestEnv, integrity_check: bool) -> Self {
            let port = unused_loopback_port();
            // Linux systemd accepts abstract sockets; avoid UNIX pathname
            // limits when CI supplies a long TMPDIR for the private fixture.
            let notify_name = format!(
                "am-startup-{}-{}",
                std::process::id(),
                env.tmp.path().file_name().unwrap().to_string_lossy()
            );
            let notify_address = SocketAddr::from_abstract_name(notify_name.as_bytes()).unwrap();
            let notify =
                UnixDatagram::bind_addr(&notify_address).expect("bind systemd notify socket");
            notify.set_nonblocking(true).unwrap();
            let log_path = env.tmp.path().join("startup-lock-server.log");
            let log = std::fs::File::create(&log_path).unwrap();
            // Cargo supplies this path when compiling integration tests; it
            // need not also exist in the test process's runtime environment.
            let child = Command::new(env!("CARGO_BIN_EXE_am"))
                .env_clear()
                .envs(env.isolated_env())
                .env("AM_ATC_ENABLED", "false")
                .env("INTEGRITY_CHECK_ON_STARTUP", integrity_check.to_string())
                .env("HTTP_PORT", port.to_string())
                .env("NOTIFY_SOCKET", format!("@{notify_name}"))
                .env("TMPDIR", env.tmp.path())
                .current_dir(env.hostile_repo())
                .args([
                    "serve-http",
                    "--no-tui",
                    "--no-auth",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                ])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("start actual server under mailbox contention");
            Self {
                child,
                notify,
                notifications: Vec::new(),
                log_path,
                address: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            }
        }

        fn log(&self) -> String {
            std::fs::read_to_string(&self.log_path).unwrap()
        }

        fn drain_notifications(&mut self) {
            let mut buffer = [0; 4096];
            loop {
                match self.notify.recv(&mut buffer) {
                    Ok(len) => self
                        .notifications
                        .push(String::from_utf8_lossy(&buffer[..len]).into_owned()),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("read systemd startup notification: {error}"),
                }
            }
        }

        fn assert_waiting(&mut self) {
            self.drain_notifications();
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "server exited while another process held the activity lock:\n{}",
                self.log()
            );
            assert!(
                !self.notifications.iter().any(|notice| ready_notice(notice)),
                "startup advertised readiness before acquiring the activity lock: {:?}",
                self.notifications
            );
            assert!(
                std::net::TcpStream::connect_timeout(&self.address, Duration::from_millis(50))
                    .is_err(),
                "server started serving without acquiring the activity lock"
            );
        }

        fn wait_for_contention(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                self.assert_waiting();
                if self.notifications.iter().any(|notice| wait_notice(notice)) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "server did not report its mailbox wait to systemd:\n{}",
                    self.log()
                );
                thread::sleep(Duration::from_millis(25));
            }
        }

        fn wait_for_readiness(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(45);
            loop {
                self.drain_notifications();
                assert!(
                    self.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                    "server did not become ready after the activity lock was released:\n{}",
                    self.log()
                );
                if self.notifications.iter().any(|notice| ready_notice(notice)) {
                    let mut socket =
                        std::net::TcpStream::connect_timeout(&self.address, Duration::from_secs(1))
                            .expect("READY must name a live listener");
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    socket
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    socket.write_all(b"GET /health/readiness HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: mcp_agent_mail_rust-agent\r\nConnection: close\r\n\r\n").unwrap();
                    let mut response = String::new();
                    BufReader::new(socket).read_line(&mut response).unwrap();
                    assert!(
                        response.starts_with("HTTP/1.1 200"),
                        "systemd READY preceded HTTP readiness: {response}\n{}",
                        self.log()
                    );
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn ready_notice(notice: &str) -> bool {
        notice.lines().any(|line| line == "READY=1")
    }

    fn wait_notice(notice: &str) -> bool {
        notice
            .lines()
            .any(|line| line.starts_with("STATUS=") && line.contains("mailbox"))
            && notice.lines().any(|line| {
                line.strip_prefix("EXTEND_TIMEOUT_USEC=")
                    .and_then(|value| value.parse::<u64>().ok())
                    .is_some_and(|micros| micros > 0)
            })
    }

    fn database_lock_path(env: &TestEnv) -> PathBuf {
        PathBuf::from(format!("{}.activity.lock", env.db_path.display()))
    }

    fn hold_activity_lock(env: &TestEnv, integrity_check: bool) -> std::fs::File {
        let path = if integrity_check {
            database_lock_path(env)
        } else {
            env.storage_root.join(".mailbox.activity.lock")
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&file).expect("hold real cross-process activity lock");
        file
    }

    #[test]
    fn serve_http_waits_through_live_contention_and_becomes_ready_after_release() {
        // The second case exercises runtime admission even when the integrity
        // probe is disabled; extending only the probe would leave that exit.
        for integrity_check in [true, false] {
            let env = TestEnv::new();
            init_cli_schema(&env.db_path);
            let held_lock = hold_activity_lock(&env, integrity_check);
            let before = file_snapshot(&env.db_path);
            let mut server = Server::start(&env, integrity_check);
            server.wait_for_contention();

            // Synchronize on the actual wait before measuring. This exceeds
            // the old 1.05 s retry limit and requires a second 5 s notification.
            let deadline = Instant::now() + Duration::from_millis(6500);
            while Instant::now() < deadline {
                server.assert_waiting();
                thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(
                file_snapshot(&env.db_path),
                before,
                "startup modified the mailbox before acquiring ownership"
            );
            assert!(
                server
                    .notifications
                    .iter()
                    .filter(|notice| wait_notice(notice))
                    .count()
                    >= 2,
                "systemd timeout was not renewed during sustained contention: {:?}",
                server.notifications
            );
            drop(held_lock);
            server.wait_for_readiness();
        }
    }

    #[test]
    fn serve_http_responds_to_sigterm_while_waiting_for_activity_lock() {
        let env = TestEnv::new();
        init_cli_schema(&env.db_path);
        let _held_lock = hold_activity_lock(&env, true);
        let before = file_snapshot(&env.db_path);
        let mut server = Server::start(&env, true);
        server.wait_for_contention();
        let pid = nix::unistd::Pid::from_raw(i32::try_from(server.child.id()).unwrap());
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM)
            .expect("send SIGTERM to this test's waiting server");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = server.child.try_wait().unwrap() {
                assert_eq!(
                    status.signal(),
                    Some(nix::sys::signal::Signal::SIGTERM as i32)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "startup lock wait ignored SIGTERM:\n{}",
                server.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(file_snapshot(&env.db_path), before);
    }

    #[test]
    fn serve_http_rejects_activity_lock_io_errors_without_waiting() {
        let env = TestEnv::new();
        init_cli_schema(&env.db_path);
        // Use the storage-root lock: the CLI's earlier database cleanup
        // intentionally quarantines non-file database-lock artifacts. A
        // directory fails deterministically even when this test runs as root.
        std::fs::create_dir(env.storage_root.join(".mailbox.activity.lock")).unwrap();
        let before = file_snapshot(&env.db_path);
        let mut server = Server::start(&env, false);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = server.child.try_wait().unwrap() {
                assert!(!status.success(), "invalid lock path was accepted");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "startup retried a permanent activity-lock I/O error:\n{}",
                server.log()
            );
            server.drain_notifications();
            thread::sleep(Duration::from_millis(25));
        }
        server.drain_notifications();
        assert!(
            server
                .notifications
                .iter()
                .all(|notice| !wait_notice(notice) && !ready_notice(notice)),
            "permanent lock error was advertised as a wait or success: {:?}",
            server.notifications
        );
        assert!(server.log().contains("Is a directory"), "{}", server.log());
        assert_eq!(file_snapshot(&env.db_path), before);
    }
}

#[test]
fn robot_metrics_reads_live_server_calls_and_labels_offline_fallback() {
    let env = TestEnv::new();
    let port = unused_loopback_port();
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let log_path = env.tmp.path().join("metrics-server.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut server = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("AM_ATC_ENABLED", "false")
        .env("HTTP_PORT", port.to_string())
        .current_dir(env.hostile_repo())
        .args([
            "serve-http",
            "--no-tui",
            "--no-auth",
            "--port",
            &port.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("start real metrics server");
    // Reap the owned server even when an assertion or startup probe fails.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline && server.try_wait().unwrap().is_none(),
                "server failed to start: {}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            thread::sleep(Duration::from_millis(50));
        }
        let metrics = || {
            let output = Command::new(am_bin())
                .env_clear()
                .envs(env.isolated_env())
                .env("HTTP_PORT", port.to_string())
                .current_dir(env.hostile_repo())
                .args(["robot", "metrics", "--json"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Value>(&output.stdout).expect("metrics JSON")
        };
        let before = metrics();
        assert_eq!(before["source"], "live-server", "{before}");
        let calls_before = before["total_calls"].as_u64().unwrap();
        for id in 1..=3 {
            let body = tool_call(id, "health_check", json!({})).to_string();
            let mut socket =
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(socket, "POST /mcp/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains("\"result\""), "{response}");
            assert!(!response.contains("\"isError\":true"), "{response}");
        }
        let after = metrics();
        assert_eq!(after["source"], "live-server", "{after}");
        assert_eq!(
            after["total_calls"].as_u64().unwrap(),
            calls_before + 3,
            "{after}"
        );
        let health = after["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "health_check")
            .expect("actual server health calls in metrics");
        assert_eq!(health["calls"], 3, "{health}");
    }));
    let _ = server.kill();
    server.wait().expect("reap metrics server");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    let offline = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .env("HTTP_PORT", port.to_string())
        .current_dir(env.hostile_repo())
        .args(["robot", "metrics", "--json"])
        .output()
        .unwrap();
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    let offline: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(offline["source"], "local-process", "{offline}");
    assert_eq!(offline["total_calls"], 0, "{offline}");
    assert!(
        offline["source_detail"]
            .as_str()
            .is_some_and(|detail| !detail.is_empty())
    );
}

#[test]
fn serve_http_updates_client_configs_only_with_explicit_setup() {
    check_serve_http_client_config_setup(true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn robot_health_preserves_real_daemon_memory_pressure() {
    check_robot_and_doctor_live_daemon_health(true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn robot_and_doctor_health_accept_real_healthy_daemon() {
    check_robot_and_doctor_live_daemon_health(false);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_robot_and_doctor_live_daemon_health(memory_pressure: bool) {
    struct OwnedServer(std::process::Child);
    impl Drop for OwnedServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let env = TestEnv::new();
    let port = unused_loopback_port();
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let log_path = env.tmp.path().join("health-pressure-server.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut server = OwnedServer(
        Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("AM_ATC_ENABLED", "false")
            .env("HTTP_PORT", port.to_string())
            // Exercise the real serving process's RSS sampler without putting
            // the host under pressure. The CLI keeps its ordinary thresholds.
            .envs(
                memory_pressure
                    .then_some([
                        ("MEMORY_WARNING_MB", "1"),
                        ("MEMORY_CRITICAL_MB", "2"),
                        ("MEMORY_FATAL_MB", "0"),
                    ])
                    .into_iter()
                    .flatten(),
            )
            .current_dir(env.hostile_repo())
            .args([
                "serve-http",
                "--no-tui",
                "--no-auth",
                "--port",
                &port.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start real health server"),
    );
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline && server.0.try_wait().unwrap().is_none(),
            "health server failed to start: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(50));
    }
    if !memory_pressure {
        // A blank daemon has no archive inventory or initialized lexical
        // index. Establish both through the real MCP tools before expecting
        // the CLI's broader health assessment to be completely green.
        let project_key = env.hostile_repo().display().to_string();
        for (id, tool, arguments) in [
            (41, "ensure_project", json!({"human_key": &project_key})),
            (
                42,
                "register_agent",
                json!({"project_key": &project_key, "program": "codex", "model": "test", "name": "BlueLake"}),
            ),
            (
                43,
                "send_message",
                json!({"project_key": &project_key, "sender_name": "BlueLake", "to": ["BlueLake"],
                    "subject": "Healthy daemon control", "body_md": "healthydaemoncontrolfixture"}),
            ),
            (
                44,
                "search_messages",
                json!({"project_key": &project_key, "query": "healthydaemoncontrolfixture"}),
            ),
        ] {
            let (status, response) =
                reservation_read_http_rpc(port, None, &tool_call(id, tool, arguments));
            assert_eq!(status, 200, "{tool}: {response}");
            assert!(response.get("error").is_none(), "{tool}: {response}");
            assert_ne!(response["result"]["isError"], true, "{tool}: {response}");
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            let _: Value = serde_json::from_str(text).expect("real tool JSON payload");
            assert!(
                Instant::now() < deadline,
                "healthy fixture startup exceeded its deadline"
            );
        }
    }
    let health = loop {
        let output = Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("HTTP_PORT", port.to_string())
            .env("AGENT_MAIL_URL", format!("http://127.0.0.1:{port}/mcp/"))
            .current_dir(env.hostile_repo())
            .args(["robot", "health", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\nserver:\n{}",
            String::from_utf8_lossy(&output.stderr),
            std::fs::read_to_string(&log_path).unwrap()
        );
        let health: Value = serde_json::from_slice(&output.stdout).expect("robot health JSON");
        assert!(
            Instant::now() < deadline && server.0.try_wait().unwrap().is_none(),
            "healthy fixture did not converge within its original startup deadline: {health}"
        );
        if memory_pressure || health["overall"] == "healthy" {
            break health;
        }
        thread::sleep(Duration::from_millis(50));
    };
    if !memory_pressure {
        assert_eq!(health["overall"], "healthy", "{health}");
        assert_eq!(health["health_level"], "green", "{health}");
        assert!(
            health["probes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|probe| { probe["name"] == "server_health" && probe["status"] == "ok" }),
            "{health}"
        );
    } else {
        assert_eq!(health["overall"], "unhealthy", "{health}");
        assert_eq!(health["health_level"], "red", "{health}");
        assert_eq!(health["capacity_health_level"], "red", "{health}");
        let probes = health["probes"].as_array().unwrap();
        let server_probe = probes
            .iter()
            .find(|probe| probe["name"] == "server_health")
            .unwrap();
        assert_eq!(server_probe["status"], "fail", "{server_probe}");
        assert!(
            server_probe["detail"]
                .as_str()
                .unwrap()
                .contains("pressure=red")
        );
        let pressure = probes
            .iter()
            .find(|probe| probe["name"] == "backpressure")
            .unwrap();
        assert_eq!(pressure["status"], "red", "{pressure}");
        assert!(
            pressure["detail"]
                .as_str()
                .unwrap()
                .starts_with("live server:")
        );
        assert!(pressure["detail"].as_str().unwrap().contains("memory"));
        let circuits = probes
            .iter()
            .find(|probe| probe["name"] == "circuit_breakers")
            .unwrap();
        assert!(
            circuits["detail"]
                .as_str()
                .unwrap()
                .starts_with("live server:")
        );
        assert!(
            health["_alerts"].as_array().unwrap().iter().any(|alert| {
                alert["severity"] == "error"
                    && alert["summary"]
                        .as_str()
                        .is_some_and(|summary| summary.contains("pressure=red"))
            }),
            "{health}"
        );
    }
    let doctor = || {
        Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("HTTP_PORT", port.to_string())
            .env("AGENT_MAIL_URL", format!("http://127.0.0.1:{port}/mcp/"))
            .current_dir(env.hostile_repo())
            .args(["doctor", "health"])
            .output()
            .unwrap()
    };
    let output = doctor();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("database_target: live_server"),
        "{stdout}\n{stderr}"
    );
    if memory_pressure {
        assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
        assert!(stdout.contains("fail: live server"), "{stdout}\n{stderr}");
        assert!(stdout.contains("pressure=red"), "{stdout}\n{stderr}");
        assert!(!stdout.contains("live mailbox needs"), "{stdout}\n{stderr}");
    } else {
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains("ok: live mailbox healthy"),
            "{stdout}\n{stderr}"
        );
        // The producer's real staging limit holds off refresh while doctor
        // observes a zero-byte backup left beside this private mailbox.
        for n in 0..mcp_agent_mail_db::recovery_retention::staging::MAX_RETAINED_STAGES {
            std::fs::create_dir(
                env.tmp
                    .path()
                    .join(format!(".mcp-agent-mail-proactive-backup-case{n}")),
            )
            .unwrap();
        }
        let backup = env.db_path.with_added_extension("bak");
        if backup.exists() {
            std::fs::rename(&backup, env.tmp.path().join("original-backup")).unwrap();
        }
        std::fs::File::create_new(&backup).unwrap();
        let blocked = doctor();
        let report = String::from_utf8_lossy(&blocked.stdout);
        assert_eq!(blocked.status.code(), Some(1), "{report}");
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("proactive_backup: fail") && line.contains("empty")),
            "{report}"
        );
        assert!(
            report.contains("automatic_backup_staging: fail"),
            "{report}"
        );
        assert!(report.contains("backup_retention:"), "{report}");
        assert_eq!(std::fs::metadata(backup).unwrap().len(), 0);
    }
}

fn check_serve_http_client_config_setup(setup: bool) {
    let env = TestEnv::new();
    let project = env.hostile_repo();
    // Bound real Git discovery even when RCH nests fixtures in its checkout.
    // Do not use discovery environment overrides: the secret writer correctly
    // rejects those because they could hide a tracked credential destination.
    init_git_repo(&env.home_dir);
    init_git_repo(project);
    // Detection keys Claude installation off its config root, not ~/.claude.json.
    std::fs::create_dir_all(env.home_dir.join(".claude/projects")).unwrap();
    std::fs::create_dir_all(env.xdg_config_home.join("claude-code/projects")).unwrap();
    let seed = Command::new(am_bin())
        .env_clear()
        .envs(env.isolated_env())
        .current_dir(project)
        .args([
            "setup",
            "run",
            "--yes",
            "--agent",
            "claude,cursor",
            "--no-hooks",
            "--token",
            "isolated-startup-test-token",
            "--port",
            "8765",
        ])
        .output()
        .expect("seed actual client setup");
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let config_paths = [
        project.join("cursor.mcp.json"),
        env.home_dir.join(".cursor/mcp.json"),
        env.home_dir.join(".claude.json"),
        env.user_config_env_path(),
    ];
    let mut before: Vec<_> = config_paths
        .iter()
        .map(|path| {
            (
                path.clone(),
                std::fs::read(path).expect("read seeded config"),
            )
        })
        .collect();
    let cache_dir = env.storage_root.join(".setup-self-heal");
    let cache_existed = cache_dir.exists();
    if !setup && cache_existed {
        for entry in std::fs::read_dir(&cache_dir).unwrap() {
            let path = entry.unwrap().path();
            before.push((path.clone(), std::fs::read(path).unwrap()));
        }
    }
    let port = unused_loopback_port();
    let log_path = env.tmp.path().join("serve-http.log");
    let log = std::fs::File::create(&log_path).expect("create server log");
    let mut command = Command::new(am_bin());
    command
        .env_clear()
        .envs(env.isolated_env())
        .env("AM_ATC_ENABLED", "false")
        .env("HTTP_PORT", port.to_string())
        .current_dir(project)
        .args(["serve-http", "--no-tui", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(log.try_clone().expect("clone server log"))
        .stderr(log);
    if setup {
        command.arg("--setup");
    }
    let mut child = command.spawn().expect("start actual HTTP server");
    let deadline = Instant::now() + Duration::from_secs(45);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut healthy = false;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        if let Ok(mut socket) =
            std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100))
        {
            let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = socket.set_write_timeout(Some(Duration::from_millis(200)));
            if socket.write_all(format!("GET /health/liveness HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).is_ok() {
                let mut response = [0; 256];
                if let Ok(count) = socket.read(&mut response) {
                    healthy = String::from_utf8_lossy(&response[..count]).starts_with("HTTP/1.1 200");
                }
            }
        }
        if healthy {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Liveness answers as soon as the listener serves, but `--setup` repairs
    // client configs only after the server's own readiness self-probe, so
    // stopping on the first 200 raced the repair. With setup, wait (bounded)
    // for every client config to name this server; without it, give a wrong
    // startup rewrite the same chance to land before asserting it did not.
    if healthy {
        if setup {
            let expected = format!("http://127.0.0.1:{port}/mcp/");
            let clients: Vec<_> = config_paths
                .iter()
                .filter(|path| **path != env.user_config_env_path())
                .collect();
            let settle_deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < settle_deadline
                && matches!(child.try_wait(), Ok(None))
                && !clients.iter().all(|path| {
                    std::fs::read_to_string(path).is_ok_and(|content| content.contains(&expected))
                })
            {
                thread::sleep(Duration::from_millis(100));
            }
        } else {
            thread::sleep(Duration::from_secs(3));
        }
    }
    // Reap this test's own server before assertions, including startup failures.
    let _ = child.kill();
    let _ = child.wait();
    let log = std::fs::read_to_string(&log_path).expect("read server log");
    assert!(healthy, "server never reached HTTP liveness:\n{log}");
    for (path, bytes) in before {
        let after = std::fs::read(&path).unwrap();
        if setup && path != env.user_config_env_path() {
            let content = String::from_utf8_lossy(&after);
            assert!(
                content.contains(&format!("http://127.0.0.1:{port}/mcp/")),
                "explicit setup did not update {}:\n{content}\n{log}",
                path.display()
            );
            assert!(!content.contains("http://127.0.0.1:8765/mcp/"));
        } else {
            assert_eq!(after, bytes, "startup rewrote {}:\n{log}", path.display());
        }
    }
    if !setup {
        assert_eq!(
            cache_dir.exists(),
            cache_existed,
            "startup created a setup cache"
        );
    }
}

#[test]
fn legacy_am_serve_reports_migration_preflight() {
    let env = TestEnv::new();
    let out = run_am(&env.base_env(), Some(env.tmp.path()), &["serve"], None);

    assert_eq!(
        out.status.code(),
        Some(mcp_agent_mail_cli::LEGACY_AM_SERVE_EXIT_CODE),
        "legacy am serve should use the dedicated migration exit code\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "legacy am serve preflight must not write stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    for fragment in [
        "legacy `am serve` is retired",
        "classification: legacy-subcommand-migration",
        "retry_policy: do-not-retry-unchanged",
        "am serve-http",
        "am serve-stdio",
        "mcp-agent-mail serve",
    ] {
        assert!(
            stderr.contains(fragment),
            "legacy am serve stderr missing {fragment:?}\nActual stderr:\n{stderr}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cli_serves_integrity_checked_tailwind_without_exposing_mailbox_pages() {
    use base64::Engine as _;
    use sha2::Digest as _;

    struct OwnedServer(std::process::Child);
    impl Drop for OwnedServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let env = TestEnv::new();
    let port = unused_loopback_port();
    let token = mcp_agent_mail_core::setup::generate_token().expect("secure test bearer token");
    let log_path = env.tmp.path().join("asset-daemon.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut server = OwnedServer(
        Command::new(am_bin())
            .env_clear()
            .envs(env.isolated_env())
            .env("HTTP_BEARER_TOKEN", &token)
            .env("HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED", "false")
            .env("AM_ATC_ENABLED", "false")
            .env("TMPDIR", env.tmp.path())
            .current_dir(&env.hostile_repo)
            .args([
                "serve-http",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-tui",
            ])
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(45);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        assert!(Instant::now() < deadline, "asset daemon did not bind");
        thread::sleep(Duration::from_millis(50));
    }
    let request = |method: &str, path: &str| {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: mcp_agent_mail_rust-agent\r\nConnection: close\r\n\r\n").unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        (
            String::from_utf8(response[..split].to_vec()).unwrap(),
            response[split + 4..].to_vec(),
        )
    };
    let path = "/mail/static/tailwind-3.4.17.min.js";
    let (headers, script) = request("GET", path);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: text/javascript")
    );
    assert_eq!(script.len(), 407_279);
    let integrity = format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&script))
    );
    assert_eq!(
        integrity,
        "sha256-F26JRmGqnNyaXLpscgBEy797i9gNHJoUKnwksbbFDRU="
    );
    let (headers, _) = request("GET", "/mail");
    assert!(headers.starts_with("HTTP/1.1 401"), "{headers}");
    let (headers, html) = request("GET", &format!("/mail?token={token}"));
    assert!(
        headers.starts_with("HTTP/1.1 200"),
        "{headers}\n{}",
        std::fs::read_to_string(&log_path).unwrap()
    );
    let html = String::from_utf8(html).unwrap().replace("&#x2f;", "/");
    assert!(html.contains(&format!("src=\"{path}\"")));
    assert!(html.contains(&format!("integrity=\"{integrity}\"")));
    assert!(!html.contains("https://cdn.tailwindcss.com"));
    let (headers, body) = request("HEAD", path);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-length: 407279")
    );
    assert!(body.is_empty());
    let (headers, _) = request("GET", "/mail/static/vendor_manifest.json");
    assert!(headers.starts_with("HTTP/1.1 401"), "{headers}");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_discovers_nondefault_mailbox_daemon_port() {
    struct OwnedServer(std::process::Child);
    impl Drop for OwnedServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut env = TestEnv::new();
    // Percent-encoding makes this URI exceed the request-ID limit without
    // inflating its ASCII archive slug or exceeding a filesystem component.
    env.hostile_repo = env.hostile_repo.join("é".repeat(100));
    std::fs::create_dir_all(&env.hostile_repo).unwrap();
    let project = env.hostile_repo.to_str().unwrap();
    let port = unused_loopback_port();
    let log_path = env.tmp.path().join("discovered-daemon.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let command = || {
        let mut cmd = Command::new(am_bin());
        cmd.env_clear()
            .envs(env.isolated_env())
            .env_remove("HTTP_HOST")
            .env_remove("HTTP_PORT")
            .env("TMPDIR", env.tmp.path())
            .env("AM_ATC_ENABLED", "false")
            .current_dir(&env.hostile_repo);
        cmd
    };
    let mut server_command = command();
    server_command
        .args([
            "serve-http",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--no-tui",
            "--no-auth",
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    let mut server = OwnedServer(server_command.spawn().unwrap());
    let registration = [
        "macros",
        "start-session",
        "--project",
        project,
        "--agent-name",
        "BlueLake",
        "--program",
        "codex-cli",
        "--model",
        "test",
        "--json",
    ];
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            // Seed only the explicit private endpoint. Verify discovery with a
            // read before permitting an automatically routed mutation.
            let out = command()
                .env("HTTP_PORT", port.to_string())
                .args(registration)
                .output()
                .unwrap();
            if out.status.success() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "registration failed: {}\n{}",
                String::from_utf8_lossy(&out.stderr),
                std::fs::read_to_string(&log_path).unwrap()
            );
        }
        assert!(Instant::now() < deadline, "daemon did not bind");
        thread::sleep(Duration::from_millis(100));
    }
    let out = command()
        .args(["agents", "list", "--project", project, "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("BlueLake"));
    let out = command().args(registration).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let send = [
        "mail",
        "send",
        "--project",
        project,
        "--from",
        "BlueLake",
        "--to",
        "BlueLake",
        "--subject",
        "discovered-port-proof",
        "--body",
        "durable port discovery body",
        "--json",
    ];
    let out = command().args(send).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let inbox = [
        "inbox",
        "--project",
        project,
        "--agent",
        "BlueLake",
        "--all",
        "--include-bodies",
        "--json",
    ];
    let out = command().args(inbox).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("discovered-port-proof"));

    // A deliberately unavailable explicit port must not be silently replaced.
    // The owned-mailbox refusal still queues the user's unsent message.
    let out = command().env("HTTP_PORT", "1").args(send).output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("UNSENT"), "{error}");
    assert!(error.contains(":1/"), "{error}");
    assert!(
        error.contains(&format!("AGENT_MAIL_URL=http://127.0.0.1:{port}/mcp/")),
        "{error}"
    );
    let out = command()
        .env("HTTP_PORT", "1")
        .env("AGENT_MAIL_URL", format!("http://127.0.0.1:{port}/mcp/"))
        .args(inbox)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("discovered-port-proof"));

    // Once the listener is gone its hint is stale; local reopen still sees
    // the message committed through the actual daemon.
    drop(server);
    let out = command()
        .env("HTTP_PORT", "1")
        .args(inbox)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("discovered-port-proof"));
}

/// br-eos8u: a client that sees a live server own a non-default mailbox, but
/// cannot tie a listener to it, stops with an error. Its own TMPDIR hides the
/// daemon's listener hints, so the only endpoint left is the default one, which
/// could belong to another mailbox's server.
#[cfg(target_os = "linux")]
#[test]
fn cli_refuses_a_mailbox_server_it_cannot_confirm() {
    struct OwnedServer(std::process::Child);
    impl Drop for OwnedServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let env = TestEnv::new();
    let project = env.hostile_repo.to_str().unwrap();
    let port = unused_loopback_port();
    let log_path = env.tmp.path().join("unconfirmed-daemon.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let client_tmp = env.tmp.path().join("client-tmp");
    std::fs::create_dir_all(&client_tmp).unwrap();
    let command = |tmpdir: &std::path::Path| {
        let mut cmd = Command::new(am_bin());
        cmd.env_clear()
            .envs(env.isolated_env())
            .env_remove("HTTP_HOST")
            .env_remove("HTTP_PORT")
            .env("TMPDIR", tmpdir)
            .env("HTTP_BEARER_TOKEN", "unconfirmed-server-token")
            .env("AM_ATC_ENABLED", "false")
            .current_dir(&env.hostile_repo);
        cmd
    };
    let mut server_command = command(env.tmp.path());
    server_command
        .args([
            "serve-http",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--no-tui",
            "--no-auth",
        ])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    let mut server = OwnedServer(server_command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(45);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        assert!(Instant::now() < deadline, "daemon did not bind");
        thread::sleep(Duration::from_millis(100));
    }
    let agents_list = ["agents", "list", "--project", project, "--json"];
    let out = command(&client_tmp).args(agents_list).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("could not be confirmed"), "{stderr}");
    assert!(stderr.contains("nothing was sent to"), "{stderr}");
    assert!(
        stderr.contains(&format!("owner PID {}", server.0.id())),
        "{stderr}"
    );
    assert!(stderr.contains("HTTP_PORT"), "{stderr}");
    assert!(!stderr.contains("unconfirmed-server-token"), "{stderr}");
    // The daemon's own TMPDIR reaches the same listener, so only the guess was
    // refused. The daemon has no such project, and the refusal is its answer.
    let out = command(env.tmp.path()).args(agents_list).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("list_agents via server failed"), "{stderr}");
    assert!(stderr.contains("NOT_FOUND"), "{stderr}");
    assert!(!stderr.contains("could not be confirmed"), "{stderr}");
}

#[test]
fn serve_http_help_exits_zero() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["serve-http", "--help"],
        None,
    );
    assert!(
        out.status.success(),
        "expected help success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--host") || stdout.contains("--port"),
        "expected serve-http help to mention --host/--port"
    );
}

#[test]
fn serve_stdio_help_exits_zero() {
    let env = TestEnv::new();
    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["serve-stdio", "--help"],
        None,
    );
    assert!(
        out.status.success(),
        "expected help success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---- Doctor repair dry-run ----

#[test]
fn doctor_repair_dry_run_exits_zero() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "repair", "--dry-run", "--yes"],
        None,
    );
    assert!(
        out.status.success(),
        "expected success for doctor repair --dry-run\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn doctor_repair_project_scoped_cli_e2e_and_fail_closed_limits() {
    let env = TestEnv::new();
    init_cli_schema(&env.db_path);

    let alpha_dir = env.tmp.path().join("alpha");
    let beta_dir = env.tmp.path().join("beta");
    std::fs::create_dir_all(&alpha_dir).expect("mkdir alpha");
    std::fs::create_dir_all(&beta_dir).expect("mkdir beta");

    let beta_archive_file = env
        .storage_root
        .join("projects/beta-proj/messages/2026/12/msg.md");
    std::fs::create_dir_all(beta_archive_file.parent().unwrap()).expect("mkdir beta archive");
    std::fs::write(&beta_archive_file, b"beta archive immutable bytes\n")
        .expect("write beta archive");

    {
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(env.db_path.display().to_string())
            .expect("open seeded db");
        conn.execute_raw("PRAGMA foreign_keys = OFF;")
            .expect("fk off");
        conn.execute_raw(
            "INSERT OR REPLACE INTO db_identity (singleton, generation_id) VALUES (0, 'e2e-gh432-gen');",
        )
        .expect("seed db_identity");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'alpha-proj', ?, 100)",
            &[mcp_agent_mail_db::sqlmodel_core::Value::Text(
                alpha_dir.display().to_string(),
            )],
        )
        .expect("insert alpha");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (2, 'beta-proj', ?, 200)",
            &[mcp_agent_mail_db::sqlmodel_core::Value::Text(
                beta_dir.display().to_string(),
            )],
        )
        .expect("insert beta");
        conn.execute_raw(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES \
             (1, 1, 'AlphaOne', 'codex', 'gpt-5', 'alpha', 100, 100), \
             (2, 2, 'BetaOne', 'codex', 'gpt-5', 'beta', 200, 200);",
        )
        .expect("insert agents");
        conn.execute_raw(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES \
             (90001, 1, 'to'), \
             (90002, 2, 'to');",
        )
        .expect("insert dangling recipients in both projects");
    }

    // 1. Empty selector must fail closed (exit 2) without widening.
    let empty_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "repair", "", "--yes", "--json"],
        None,
    );
    assert_eq!(empty_out.status.code(), Some(2));
    let empty_json: serde_json::Value =
        serde_json::from_slice(&empty_out.stdout).expect("empty selector json");
    assert_eq!(empty_json["status"], "refused");
    assert_eq!(empty_json["widened_scope"], false);
    assert_eq!(empty_json["implicit_unscoped_retry"], false);
    assert_eq!(empty_json["limits"][0]["kind"], "empty_project_selector");

    // 2. Unknown selector fails closed (exit 2) without widening.
    let unknown_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "repair", "missing-proj", "--yes", "--json"],
        None,
    );
    assert_eq!(unknown_out.status.code(), Some(2));
    let unknown_json: serde_json::Value =
        serde_json::from_slice(&unknown_out.stdout).expect("unknown selector json");
    assert_eq!(
        unknown_json["limits"][0]["kind"],
        "unknown_project_selector"
    );
    assert_eq!(unknown_json["widened_scope"], false);
    assert_eq!(unknown_json["implicit_unscoped_retry"], false);

    // 3. Dry-run and apply on alpha-proj repairs ONLY alpha-proj, leaving beta-proj untouched.
    let dry_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "repair", "alpha-proj", "--dry-run", "--json"],
        None,
    );
    assert!(
        dry_out.status.success(),
        "dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&dry_out.stdout),
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json: serde_json::Value =
        serde_json::from_slice(&dry_out.stdout).expect("dry-run json");
    assert_eq!(dry_json["status"], "ok");
    assert_eq!(dry_json["summary"]["deleted_dangling_recipients"], 1);
    assert_eq!(
        dry_json["out_of_scope_untouched"]["other_project_dangling_recipients"],
        1
    );

    let apply_out = run_am(
        &env.base_env(),
        Some(env.tmp.path()),
        &["doctor", "repair", "alpha-proj", "--yes", "--json"],
        None,
    );
    assert!(
        apply_out.status.success(),
        "apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply_json: serde_json::Value =
        serde_json::from_slice(&apply_out.stdout).expect("apply json");
    assert_eq!(apply_json["status"], "ok");
    assert_eq!(apply_json["summary"]["deleted_dangling_recipients"], 1);
    assert_eq!(apply_json["widened_scope"], false);
    assert_eq!(apply_json["implicit_unscoped_retry"], false);

    let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(env.db_path.display().to_string())
        .expect("reopen db");
    let alpha_rem: i64 = conn
        .query_sync(
            "SELECT COUNT(*) FROM message_recipients WHERE message_id = 90001",
            &[],
        )
        .unwrap()[0]
        .get_as(0)
        .unwrap();
    let beta_rem: i64 = conn
        .query_sync(
            "SELECT COUNT(*) FROM message_recipients WHERE message_id = 90002",
            &[],
        )
        .unwrap()[0]
        .get_as(0)
        .unwrap();
    assert_eq!(alpha_rem, 0, "alpha dangling recipient should be repaired");
    assert_eq!(beta_rem, 1, "beta dangling recipient must remain untouched");
    assert_eq!(
        std::fs::read(&beta_archive_file).expect("read beta archive"),
        b"beta archive immutable bytes\n"
    );
}

// ---- Service install: descriptor limit (br-kp1in.17) ----

/// `am service install` renders `LimitNOFILE=65536` into the systemd user unit,
/// and re-running it over a unit from an older release (the installer's upgrade
/// path runs exactly this) replaces that unit instead of keeping its limit-less
/// content, then reloads and restarts so the new limit takes effect. A fake
/// `systemctl` on PATH records the calls; no real service is touched.
#[cfg(target_os = "linux")]
#[test]
fn service_install_renders_descriptor_limit_and_upgrades_an_older_unit() {
    let env = TestEnv::new();
    let fake_bin = env.tmp.path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake bin dir");
    let systemctl_log = env.tmp.path().join("systemctl.log");
    let systemctl = fake_bin.join("systemctl");
    std::fs::write(
        &systemctl,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n",
            systemctl_log.display()
        ),
    )
    .expect("write fake systemctl");
    set_executable(&systemctl);
    let runtime_dir = env.tmp.path().join("run");
    std::fs::create_dir_all(&runtime_dir).expect("create runtime dir");

    let mut service_env = env.base_env();
    service_env.extend(env.hermetic_env());
    service_env.retain(|(key, _)| key != "PATH");
    service_env.extend([
        (
            "PATH".to_string(),
            format!("{}:/usr/local/bin:/usr/bin:/bin", fake_bin.display()),
        ),
        (
            "XDG_RUNTIME_DIR".to_string(),
            runtime_dir.display().to_string(),
        ),
        (
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            format!("unix:path={}/bus", runtime_dir.display()),
        ),
        ("AM_INTERFACE_MODE".to_string(), "cli".to_string()),
    ]);
    let unit_path = env.home_dir.join(".config/systemd/user/agent-mail.service");
    let install = || {
        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999", "--no-auth"],
        );
        assert!(
            out.status.success(),
            "service install failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&unit_path).expect("rendered unit")
    };

    let fresh = install();
    assert_eq!(
        fresh.matches("\nLimitNOFILE=65536\n").count(),
        1,
        "fresh unit: {fresh}"
    );

    // An older release's unit: same service, no descriptor limit.
    let older = fresh.replace("LimitNOFILE=65536\n", "");
    assert!(
        !older.contains("LimitNOFILE"),
        "fixture must lack the limit"
    );
    std::fs::write(&unit_path, &older).expect("write older unit");
    std::fs::write(&systemctl_log, "").expect("reset systemctl log");

    let upgraded = install();
    assert_eq!(
        upgraded.matches("\nLimitNOFILE=65536\n").count(),
        1,
        "upgraded unit: {upgraded}"
    );
    let calls = std::fs::read_to_string(&systemctl_log).expect("systemctl log");
    let daemon_reload = calls
        .lines()
        .position(|line| line == "--user daemon-reload")
        .unwrap_or_else(|| panic!("no daemon-reload: {calls}"));
    let restart = calls
        .lines()
        .position(|line| line == "--user restart agent-mail.service")
        .unwrap_or_else(|| panic!("no restart: {calls}"));
    assert!(
        daemon_reload < restart,
        "reload must precede restart: {calls}"
    );
}

#[cfg(target_os = "linux")]
fn private_service_test_environment(env: &TestEnv) -> (Vec<(String, String)>, PathBuf) {
    let fake_bin = env.tmp.path().join("fake-service-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake service bin");
    let calls_path = env.tmp.path().join("private-service-systemctl.log");
    let systemctl = fake_bin.join("systemctl");
    std::fs::write(
        &systemctl,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            calls_path.display()
        ),
    )
    .expect("write fake systemctl");
    set_executable(&systemctl);
    let runtime_dir = env.tmp.path().join("service-run");
    std::fs::create_dir_all(&runtime_dir).expect("create service runtime directory");

    let mut service_env = env.isolated_env();
    service_env.retain(|(key, _)| key != "PATH");
    service_env.extend([
        (
            "PATH".to_string(),
            format!("{}:/usr/local/bin:/usr/bin:/bin", fake_bin.display()),
        ),
        (
            "XDG_RUNTIME_DIR".to_string(),
            runtime_dir.display().to_string(),
        ),
        (
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            format!("unix:path={}/bus", runtime_dir.display()),
        ),
        ("AM_INTERFACE_MODE".to_string(), "cli".to_string()),
    ]);
    (service_env, calls_path)
}

/// GH#405: the installed definition must never carry the bearer itself, even
/// when replacing a legacy world-readable unit. Exercise the real CLI writer,
/// including a custom absolute XDG path containing spaces and exact token bytes.
#[cfg(target_os = "linux")]
#[test]
fn service_install_keeps_tokens_private_and_repairs_legacy_permissions() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let env = TestEnv::new();
    let (mut service_env, calls_path) = private_service_test_environment(&env);
    let xdg = env.tmp.path().join("private config");
    let token_path = xdg.join("mcp-agent-mail/service-token");
    let unit_path = env.home_dir.join(".config/systemd/user/agent-mail.service");
    let token = "service-token 'quoted' \"double\" \\backslash $cash %value & <tag>";
    service_env.retain(|(key, _)| key != "XDG_CONFIG_HOME");
    service_env.extend([
        ("XDG_CONFIG_HOME".to_string(), xdg.display().to_string()),
        ("HTTP_BEARER_TOKEN".to_string(), token.to_string()),
    ]);

    for reinstall in [false, true] {
        let previous_inodes = if reinstall {
            std::fs::write(
                &unit_path,
                format!("[Service]\nEnvironment=HTTP_BEARER_TOKEN={token}\n"),
            )
            .expect("write legacy credential-bearing unit");
            std::fs::write(&token_path, "stale-service-token").expect("write stale credential");
            for path in [&unit_path, &token_path] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
                    .expect("simulate legacy public permissions");
            }
            Some((
                std::fs::metadata(&unit_path)
                    .expect("legacy unit metadata")
                    .ino(),
                std::fs::metadata(&token_path)
                    .expect("legacy token metadata")
                    .ino(),
            ))
        } else {
            None
        };

        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999"],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "install failed: {stdout}\n{stderr}");
        assert!(
            !stdout.contains(token) && !stderr.contains(token),
            "install disclosed bearer"
        );
        let unit = std::fs::read_to_string(&unit_path).expect("read installed unit");
        assert!(!unit.contains(token), "unit disclosed bearer");
        assert!(
            !unit.contains("HTTP_BEARER_TOKEN="),
            "unit embeds direct bearer environment"
        );
        assert!(
            unit.contains(&format!(
                "Environment=\"HTTP_BEARER_TOKEN_FILE={}\"",
                token_path.display()
            )),
            "unit must point to the private credential under the selected XDG directory: {unit}"
        );
        assert_eq!(
            std::fs::read(&token_path).expect("read service token"),
            token.as_bytes()
        );
        for path in [&unit_path, &token_path] {
            assert_eq!(
                std::fs::metadata(path)
                    .expect("private file metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{} must be private after install and reinstall",
                path.display()
            );
        }
        if let Some((unit_inode, token_inode)) = previous_inodes {
            assert_ne!(
                std::fs::metadata(&unit_path)
                    .expect("new unit metadata")
                    .ino(),
                unit_inode,
                "reinstall must replace the unit atomically"
            );
            assert_ne!(
                std::fs::metadata(&token_path)
                    .expect("new token metadata")
                    .ino(),
                token_inode,
                "reinstall must replace the token atomically"
            );
        }
    }

    let calls = std::fs::read_to_string(calls_path).expect("systemctl calls");
    let expected = "--user daemon-reload\n--user enable agent-mail.service\n--user restart agent-mail.service\n";
    assert_eq!(
        calls,
        expected.repeat(2),
        "each install must reload before restart"
    );
    assert!(
        !env.xdg_config_home
            .join("mcp-agent-mail/service-token")
            .exists(),
        "custom XDG install must not leave a second credential under HOME"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_without_auth_does_not_persist_or_reference_a_token() {
    for configured_token in [None, Some("unused-service-secret")] {
        let env = TestEnv::new();
        let (mut service_env, _) = private_service_test_environment(&env);
        let mut args = vec!["service", "install", "--port", "18999"];
        if let Some(token) = configured_token {
            service_env.push(("HTTP_BEARER_TOKEN".to_string(), token.to_string()));
            args.push("--no-auth");
        }
        let out = run_am_hermetic(&service_env, Some(env.tmp.path()), &args);
        assert!(
            out.status.success(),
            "token-free install: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let unit =
            std::fs::read_to_string(env.home_dir.join(".config/systemd/user/agent-mail.service"))
                .expect("installed token-free unit");
        assert!(
            !unit.contains("HTTP_BEARER_TOKEN"),
            "token-free unit has a credential setting"
        );
        assert!(
            !env.xdg_config_home
                .join("mcp-agent-mail/service-token")
                .exists(),
            "token-free install must not create a credential file"
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("unused-service-secret"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("unused-service-secret"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_preserves_legacy_and_file_only_credentials_on_reinstall() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new();
    let (service_env, calls_path) = private_service_test_environment(&env);
    let unit_path = env.home_dir.join(".config/systemd/user/agent-mail.service");
    let token_path = env.xdg_config_home.join("mcp-agent-mail/service-token");
    let token = "legacy-only-service-secret";
    std::fs::create_dir_all(unit_path.parent().expect("unit directory"))
        .expect("create unit directory");
    std::fs::write(
        &unit_path,
        format!("[Service]\nEnvironment=HTTP_BEARER_TOKEN={token}\n"),
    )
    .expect("write legacy unit");
    std::fs::set_permissions(&unit_path, std::fs::Permissions::from_mode(0o644))
        .expect("legacy unit mode");

    // The first process migrates a legacy inline token. The second must find
    // that same token via the new definition's file reference, with no ambient
    // HTTP_BEARER_TOKEN or config.env available in either process.
    for phase in ["legacy-only", "file-only"] {
        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999"],
        );
        assert!(
            out.status.success(),
            "{phase} reinstall: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let unit = std::fs::read_to_string(&unit_path).expect("migrated unit");
        assert!(!unit.contains(token) && !unit.contains("HTTP_BEARER_TOKEN="));
        assert!(unit.contains(&format!("HTTP_BEARER_TOKEN_FILE={}", token_path.display())));
        assert_eq!(
            std::fs::read(&token_path).expect("retained credential"),
            token.as_bytes()
        );
        for path in [&unit_path, &token_path] {
            assert_eq!(
                std::fs::metadata(path)
                    .expect("private metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(!String::from_utf8_lossy(&out.stdout).contains(token));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(token));
    }

    let completed_calls = std::fs::read_to_string(&calls_path).expect("successful manager calls");
    for file_value in [
        env.tmp.path().join("missing-token").display().to_string(),
        "\"unterminated".to_string(),
    ] {
        let broken_unit = format!("[Service]\nEnvironment=HTTP_BEARER_TOKEN_FILE={file_value}\n");
        std::fs::write(&unit_path, &broken_unit).expect("write broken managed reference");
        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999"],
        );
        assert!(
            !out.status.success(),
            "invalid managed credential must not become an unauthenticated install"
        );
        assert_eq!(
            std::fs::read_to_string(&unit_path).expect("retained definition"),
            broken_unit
        );
        assert_eq!(
            std::fs::read(&token_path).expect("retained credential"),
            token.as_bytes()
        );
        assert_eq!(
            std::fs::read_to_string(&calls_path).expect("manager calls"),
            completed_calls
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains(token));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(token));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_rejects_linked_credential_targets_before_manager_calls() {
    use std::os::unix::fs::symlink;

    for linked_directory in [false, true] {
        let env = TestEnv::new();
        let (mut service_env, calls_path) = private_service_test_environment(&env);
        service_env.push((
            "HTTP_BEARER_TOKEN".to_string(),
            "must-stay-private".to_string(),
        ));
        let config_dir = env.xdg_config_home.join("mcp-agent-mail");
        let outside = env.tmp.path().join("outside-credentials");
        std::fs::create_dir_all(&outside).expect("outside directory");
        let outside_token = outside.join("service-token");
        std::fs::write(&outside_token, "do-not-overwrite").expect("outside credential");
        if linked_directory {
            symlink(&outside, &config_dir).expect("symlink credential directory");
        } else {
            std::fs::create_dir_all(&config_dir).expect("credential directory");
            symlink(&outside_token, config_dir.join("service-token")).expect("symlink credential");
        }
        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999"],
        );
        assert!(
            !out.status.success(),
            "linked credential path must fail closed"
        );
        assert!(
            !calls_path.exists(),
            "unsafe credentials must fail before calling systemctl"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_token).expect("outside credential"),
            "do-not-overwrite"
        );
        assert!(
            !env.home_dir
                .join(".config/systemd/user/agent-mail.service")
                .exists(),
            "unsafe credential install must not publish a service definition"
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("must-stay-private"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("must-stay-private"));
    }
}

/// Start a new CLI process with only the file reference. This checks the real
/// Config loader, rather than proving only that a renderer emits the key.
#[cfg(target_os = "linux")]
#[test]
fn service_install_reads_private_token_file_in_a_fresh_process() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new();
    let (mut service_env, _) = private_service_test_environment(&env);
    let source = env.tmp.path().join("source-token");
    let token = "file-token 'quoted' \"double\" \\backslash $cash %value & <tag>";
    std::fs::write(&source, token).expect("write source token");
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
        .expect("private source");
    service_env.push((
        "HTTP_BEARER_TOKEN_FILE".to_string(),
        source.display().to_string(),
    ));

    let out = run_am_hermetic(
        &service_env,
        Some(env.tmp.path()),
        &["service", "install", "--port", "18999"],
    );
    assert!(
        out.status.success(),
        "file-backed service install: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let installed = env.xdg_config_home.join("mcp-agent-mail/service-token");
    assert_eq!(
        std::fs::read(&installed).expect("persisted loaded token"),
        token.as_bytes()
    );
    assert_eq!(
        std::fs::read(&source).expect("source token unchanged"),
        token.as_bytes()
    );
    let unit =
        std::fs::read_to_string(env.home_dir.join(".config/systemd/user/agent-mail.service"))
            .expect("installed unit");
    assert!(!unit.contains(token) && !unit.contains("HTTP_BEARER_TOKEN="));
    assert!(unit.contains(&format!("HTTP_BEARER_TOKEN_FILE={}", installed.display())));
    assert!(!String::from_utf8_lossy(&out.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(token));
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_fails_closed_for_missing_or_unsafe_token_file() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for case in ["missing", "symlink", "empty"] {
        let env = TestEnv::new();
        let (mut service_env, calls_path) = private_service_test_environment(&env);
        let source = env.tmp.path().join("source-token");
        if case == "symlink" {
            let outside = env.tmp.path().join("outside-token");
            std::fs::write(&outside, "source-secret").expect("outside token");
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600))
                .expect("private outside");
            symlink(&outside, &source).expect("symlink source");
        } else if case != "missing" {
            std::fs::write(&source, if case == "empty" { "" } else { "source-secret" })
                .expect("source token");
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
                .expect("source mode");
        }
        service_env.extend([
            (
                "HTTP_BEARER_TOKEN_FILE".to_string(),
                source.display().to_string(),
            ),
            (
                "HTTP_BEARER_TOKEN".to_string(),
                "must-not-fallback".to_string(),
            ),
        ]);
        let out = run_am_hermetic(
            &service_env,
            Some(env.tmp.path()),
            &["service", "install", "--port", "18999"],
        );
        assert!(
            !out.status.success(),
            "{case} explicit credential file must fail closed"
        );
        assert!(
            !calls_path.exists(),
            "{case} credential file reached systemctl"
        );
        assert!(
            !env.home_dir
                .join(".config/systemd/user/agent-mail.service")
                .exists(),
            "{case} credential file published a unit"
        );
        assert!(
            !env.xdg_config_home
                .join("mcp-agent-mail/service-token")
                .exists(),
            "{case} credential file fell back to a different token"
        );
        for secret in ["source-secret", "must-not-fallback"] {
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains(secret),
                "{case} leaked a secret"
            );
            assert!(
                !String::from_utf8_lossy(&out.stderr).contains(secret),
                "{case} leaked a secret"
            );
        }
    }
}

/// Hermetic env for one `am` run against a private HOME and mailbox. The
/// listener port is one nothing listens on, so mutations take the local path
/// instead of reaching a live daemon.
fn user_env_guard_env(root: &Path, port: u16) -> Vec<(String, String)> {
    let home = root.join("home");
    let storage = root.join("storage");
    [
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("HOME", home.display().to_string()),
        (
            "XDG_CONFIG_HOME",
            home.join(".config").display().to_string(),
        ),
        (
            "XDG_DATA_HOME",
            home.join(".local/share").display().to_string(),
        ),
        ("XDG_CACHE_HOME", home.join(".cache").display().to_string()),
        ("STORAGE_ROOT", storage.display().to_string()),
        (
            "DATABASE_URL",
            format!("sqlite:///{}/storage.sqlite3", storage.display()),
        ),
        ("AM_INTERFACE_MODE", "cli".to_string()),
        ("AM_ATC_ENABLED", "false".to_string()),
        ("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1".to_string()),
        ("HTTP_HOST", "127.0.0.1".to_string()),
        ("HTTP_PORT", port.to_string()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

/// br-ww5js: through the real `execute` path, an unsafe (symlinked) user
/// `config.env` makes config-consuming mutations fail closed before they open
/// any mailbox state and without echoing the credential, while an exempt
/// reflection verb still runs. The control arm, with a regular private
/// `config.env`, shows the same registration does create the mailbox, so the
/// missing storage in the unsafe arm is the guard's doing.
#[cfg(unix)]
#[test]
fn unsafe_user_config_env_blocks_mutations_before_side_effects() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let port = unused_loopback_port();
    let unsafe_root = tmp.path().join("unsafe");
    let control_root = tmp.path().join("control");
    for root in [&unsafe_root, &control_root] {
        std::fs::create_dir_all(root.join("home/.config/mcp-agent-mail")).expect("config dir");
        std::fs::create_dir_all(root.join("project")).expect("project dir");
    }
    let elsewhere = tmp.path().join("elsewhere.env");
    std::fs::write(&elsewhere, "HTTP_BEARER_TOKEN=elsewhere-secret\n").expect("target env");
    std::os::unix::fs::symlink(
        &elsewhere,
        unsafe_root.join("home/.config/mcp-agent-mail/config.env"),
    )
    .expect("symlinked config.env");
    let control_env = control_root.join("home/.config/mcp-agent-mail/config.env");
    std::fs::write(&control_env, "HTTP_BEARER_TOKEN=control-secret\n").expect("control env");
    std::fs::set_permissions(
        &control_env,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .expect("chmod control env");

    let project = unsafe_root.join("project");
    let project_key = project.to_str().expect("utf-8 project path");
    let env = user_env_guard_env(&unsafe_root, port);
    // Temp paths contain no whitespace, so each command splits into its argv.
    for command in [
        format!("agents register --project {project_key} --program x --model y"),
        format!(
            "mail send --project {project_key} --from BlueLake --to RedStone --subject s --body b"
        ),
        format!("file_reservations reserve {project_key} BlueLake src/**"),
        "doctor fix --yes".to_string(),
    ] {
        let args: Vec<&str> = command.split_whitespace().collect();
        let out = run_am_hermetic(&env, Some(&project), &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} must fail closed: {stdout}");
        assert!(
            stderr.contains("refusing unsafe user configuration authority"),
            "{args:?}: {stderr}"
        );
        assert!(
            !format!("{stdout}{stderr}").contains("elsewhere-secret"),
            "{args:?} disclosed the credential"
        );
        assert!(
            !unsafe_root.join("storage").exists(),
            "{args:?} created mailbox state despite the unsafe authority"
        );
    }
    let reflection = run_am_hermetic(
        &env,
        Some(&project),
        &["doctor", "capabilities", "--format", "json"],
    );
    assert!(
        reflection.status.success(),
        "exempt reflection must still run"
    );
    assert!(!unsafe_root.join("storage").exists());

    let control_project = control_root.join("project");
    let control_command = format!(
        "agents register --project {} --program x --model y",
        control_project.display()
    );
    let control_args: Vec<&str> = control_command.split_whitespace().collect();
    let control = run_am_hermetic(
        &user_env_guard_env(&control_root, port),
        Some(&control_project),
        &control_args,
    );
    assert!(
        control.status.success(),
        "control registration: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    assert!(
        control_root.join("storage").exists(),
        "control must create the mailbox"
    );
}
