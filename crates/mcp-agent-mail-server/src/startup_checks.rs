//! Startup verification probes for `AgentMailTUI`.
//!
//! Each probe checks one aspect of the runtime environment and returns
//! a [`ProbeResult`] with a human-friendly error message and remediation
//! hints when something is wrong.

use crate::{
    MailboxActivityLockMode, acquire_mailbox_activity_lock_for_database_url,
    resolve_server_database_url_sqlite_path,
};
use mcp_agent_mail_core::{Config, disk::is_sqlite_memory_database_url};
use mcp_agent_mail_db::DbPoolConfig;
use std::collections::BTreeSet;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// ──────────────────────────────────────────────────────────────────────
// Database lock detection (br-db-lock)
// ──────────────────────────────────────────────────────────────────────

/// Result of checking whether the database is available or locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbLockStatus {
    /// Database is available and not exclusively locked.
    Available,
    /// Database is currently locked by another process (retryable).
    Locked,
    /// Database file is missing (not yet initialized).
    Missing,
    /// Could not determine database status due to an error.
    Error(String),
}

/// Check if the database file is exclusively locked by another process.
#[must_use]
pub fn check_db_lock_status(config: &Config) -> DbLockStatus {
    if is_sqlite_memory_database_url(&config.database_url) {
        return DbLockStatus::Available;
    }

    let Some(sqlite_path) = resolve_server_database_url_sqlite_path(&config.database_url) else {
        return DbLockStatus::Error("Failed to resolve sqlite path from DATABASE_URL".to_string());
    };

    if !sqlite_path.exists() {
        return DbLockStatus::Missing;
    }

    // Try to open the file with an exclusive flock to see if another am is holding it
    // during a sensitive operation (like backfill or migration).
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&sqlite_path)
    {
        Ok(file) => {
            use fs2::FileExt;
            // We use try_lock_exclusive() to see if we CAN take it.
            // If it's already held by another process using flock, this will fail.
            match file.try_lock_exclusive() {
                Ok(()) => {
                    let _ = file.unlock();
                    DbLockStatus::Available
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    DbLockStatus::Locked
                }
                Err(error) => DbLockStatus::Error(error.to_string()),
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("Resource temporarily unavailable")
                || msg.contains("database is locked")
            {
                DbLockStatus::Locked
            } else {
                DbLockStatus::Error(msg)
            }
        }
    }
}

/// Report only the holder's PID. Its arguments may contain credentials and
/// an interpreter name cannot establish that the process is safe to stop.
#[cfg(target_os = "linux")]
fn identify_lock_holder(db_path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;

    // Get the inode and device of the database file.
    let meta = std::fs::metadata(db_path).ok()?;
    let target_ino = meta.ino();
    let target_dev = meta.dev();
    // Extract major/minor from dev_t (Linux encoding).
    let target_major = ((target_dev >> 8) & 0xfff) as u32;
    let target_minor = ((target_dev & 0xff) | ((target_dev >> 12) & 0xfff00)) as u32;

    // Parse /proc/locks line by line looking for FLOCK entries that match.
    // Format: "1: FLOCK  ADVISORY  WRITE 12345 08:01:654321 0 EOF"
    // The device major:minor fields are in hexadecimal, inode is decimal.
    let locks_content = std::fs::read_to_string("/proc/locks").ok()?;
    for line in locks_content.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        // fields[1] = lock type (FLOCK/POSIX), fields[4] = PID, fields[5] = maj:min:ino
        if fields[1] != "FLOCK" {
            continue;
        }
        let dev_ino = fields[5];
        let parts: Vec<&str> = dev_ino.split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let Ok(major) = u32::from_str_radix(parts[0], 16) else {
            continue;
        };
        let Ok(minor) = u32::from_str_radix(parts[1], 16) else {
            continue;
        };
        let Ok(ino) = parts[2].parse::<u64>() else {
            continue;
        };
        if ino != target_ino || major != target_major || minor != target_minor {
            continue;
        }
        // Found a matching flock — extract the PID.
        let Ok(pid) = fields[4].parse::<u32>() else {
            continue;
        };
        return Some(pid);
    }
    None
}

/// macOS/BSD fallback: use `lsof` to find the process holding the DB file.
#[cfg(not(target_os = "linux"))]
fn identify_lock_holder(db_path: &Path) -> Option<u32> {
    pids_holding_file(db_path).first().copied()
}

// ──────────────────────────────────────────────────────────────────────
// Database file holder detection via /proc/*/fd (br-db-lock)
// ──────────────────────────────────────────────────────────────────────

/// Find all PIDs that have the given file open (via `/proc/*/fd/` symlink targets).
///
/// This is more comprehensive than the flock-based `identify_lock_holder` because
/// it catches SQLite WAL-mode readers/writers that hold the file open without an
/// explicit flock.  Automatically excludes the current process.
#[cfg(target_os = "linux")]
#[must_use]
pub fn pids_holding_file(path: &std::path::Path) -> Vec<u32> {
    pids_holding_file_filtered(path, |_| true)
}

/// Internal variant of [`pids_holding_file`] that lets callers prune candidate
/// PIDs *before* the expensive per-FD scan. Used by
/// [`agent_mail_pids_holding_file`] so we don't open every FD of every process
/// on the host just to discard non-Agent-Mail PIDs at the end.
///
/// Performance and safety notes:
/// - `read_link` on a /proc fd magic link returns the kernel's resolved
///   target path WITHOUT touching the target filesystem — one syscall per
///   FD. Following the link with `stat(2)`/`metadata` (previous behavior)
///   walks into the target filesystem, and a stat into a dead FUSE mount
///   blocks in `request_wait_answer` forever, wedging single-threaded
///   startup before the listener binds (br-piwvy, ts1 incident).
/// - Only fds whose resolved path string equals the canonicalized probe
///   target are stat-confirmed for `(dev, ino)`; that stat lands on the
///   probe target's own filesystem, which we already statted above.
///   Non-file FDs (sockets, pipes, anon inodes) and deleted-fd targets
///   (" (deleted)" suffix) mismatch on the string compare and are skipped
///   without ever touching a foreign filesystem.
/// - The `pre_filter` callback runs after parsing the PID but before opening
///   `/proc/<pid>/fd`, so a callback that rejects ~99% of host PIDs
///   (e.g. `pid_is_agent_mail`) collapses the cost to O(matched PIDs × FDs).
#[cfg(target_os = "linux")]
#[must_use]
fn pids_holding_file_filtered<F: Fn(u32) -> bool>(
    path: &std::path::Path,
    pre_filter: F,
) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;

    let Ok(target_meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let target_ino = target_meta.ino();
    let target_dev = target_meta.dev();
    let Ok(canonical_target) = std::fs::canonicalize(path) else {
        return Vec::new();
    };
    let my_pid = std::process::id();

    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };

    let mut holders = Vec::new();
    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        if !pre_filter(pid) {
            continue;
        }
        let fd_dir = format!("/proc/{pid}/fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd_entry in fds.flatten() {
            let Ok(link_target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            if link_target != canonical_target {
                continue;
            }
            if let Ok(link_meta) = std::fs::metadata(&link_target) {
                if link_meta.ino() == target_ino && link_meta.dev() == target_dev {
                    holders.push(pid);
                    break; // One match per PID is enough
                }
            }
        }
    }

    holders
}

/// Find all PIDs that have the given file open (via `lsof`).
///
/// macOS has no `/proc` filesystem, so we shell out to `lsof` and parse the
/// output.  Automatically excludes the current process.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn pids_holding_file(path: &std::path::Path) -> Vec<u32> {
    let my_pid = std::process::id();
    let Ok(output) = std::process::Command::new("lsof")
        .args(["-t", "-w"])
        .arg(path)
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split_whitespace()
        .filter_map(|s| s.parse::<u32>().ok())
        .filter(|&pid| pid != my_pid)
        .collect()
}

/// Find Agent Mail PIDs that have the given database file open.
///
/// Filters by the Agent Mail binary signature *before* walking each
/// candidate PID's `/proc/<pid>/fd/` directory — `pid_is_agent_mail` only
/// has to read `/proc/<pid>/cmdline` and `/proc/<pid>/exe`, while the FD
/// scan can do ~100 syscalls per process. On a typical host this drops
/// the call from O(host PIDs × FDs per PID) to O(am PIDs × FDs per PID),
/// usually a 50–500× reduction.
#[cfg(target_os = "linux")]
#[must_use]
pub fn agent_mail_pids_holding_file(path: &std::path::Path) -> Vec<u32> {
    pids_holding_file_filtered(path, pid_is_agent_mail)
}

/// Find Agent Mail PIDs that have the given database file open (macOS).
///
/// macOS has no `/proc`, so this stays on the original two-step path:
/// shell out to `lsof` (which is already filtered to the target file) and
/// then drop any returned PIDs that are not Agent Mail processes.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn agent_mail_pids_holding_file(path: &std::path::Path) -> Vec<u32> {
    pids_holding_file(path)
        .into_iter()
        .filter(|pid| pid_is_agent_mail(*pid))
        .collect()
}

// ──────────────────────────────────────────────────────────────────────
// Port detection types (br-7ri2)
// ──────────────────────────────────────────────────────────────────────

/// Result of checking whether a port is available or already in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortStatus {
    /// Port is free and available for binding.
    Free,
    /// Port is in use by an Agent Mail server (can be reused).
    AgentMailServer,
    /// Port is in use by another process (cannot be reused).
    OtherProcess {
        /// Description of what we know about the other process.
        description: String,
    },
    /// Could not determine port status due to an error.
    Error {
        /// The error kind.
        kind: std::io::ErrorKind,
        /// Human-readable error description.
        message: String,
    },
}

impl PortStatus {
    /// Returns true if the port can be used (either free or Agent Mail server reuse).
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        matches!(self, Self::Free | Self::AgentMailServer)
    }

    /// Returns true if an Agent Mail server is already running.
    #[must_use]
    pub const fn is_agent_mail_server(&self) -> bool {
        matches!(self, Self::AgentMailServer)
    }
}

/// Default timeout for health check connections.
///
/// Keep this short to avoid multi-second startup stalls when probing a port
/// occupied by an unrelated process that accepts TCP but does not speak HTTP.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_HEALTH_BODY_BYTES: usize = 4096;
const LISTENER_PID_HINT_DIR: &str = "mcp-agent-mail-port-pids";
pub(crate) const HEALTH_SIGNATURE_HEADER_NAME: &str = "x-agent-mail-health";
pub(crate) const HEALTH_SIGNATURE_HEADER_VALUE: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthProbeStatus {
    AgentMailServer,
    OtherListener,
    /// Something accepted the connection and then did not answer in time.
    Silent,
    NoResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListenerPidHint {
    pid: u32,
    exe_path: Option<String>,
    /// Unix timestamp (seconds) when the hint was written.
    /// Used to reject stale hints from recycled PIDs.
    created_epoch_secs: Option<u64>,
}

/// Maximum age of a PID hint file before it's considered stale (seconds).
/// Stale hints are ignored to prevent PID recycling attacks.
/// Override via `AM_PID_HINT_MAX_AGE_SECS` env var.
fn pid_hint_max_age_secs() -> u64 {
    std::env::var("AM_PID_HINT_MAX_AGE_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(86400) // 24 hours default
        .max(60) // safety floor: never less than 1 minute
}

/// Check the status of a port: free, occupied by Agent Mail, or occupied by another process.
///
/// This is a cross-platform replacement for lsof-based detection. It uses:
/// 1. `TcpListener::bind()` to check if the port is available
/// 2. HTTP health check to identify if an existing listener is Agent Mail
/// 3. A `connect()` probe to distinguish an active listener from a stale
///    `AddrInUse` caused by kernel socket cleanup (TIME_WAIT on accepted
///    peers after the server process exits, brief windows during process
///    teardown, etc.). If nothing is actually accepting connections,
///    the bind failure is transient and the port is reported as `Free`.
///
/// # Arguments
/// * `host` - The host address to check (e.g., "127.0.0.1")
/// * `port` - The port number to check
///
/// # Returns
/// A `PortStatus` indicating whether the port is free, has an Agent Mail server, or is in use by
/// another process.
#[must_use]
pub fn check_port_status(host: &str, port: u16) -> PortStatus {
    check_port_status_at_mcp_path(host, port, "/mcp/")
}

/// Check a port using the MCP route configured for the server that would own
/// it.
///
/// This is the ownership-sensitive counterpart to [`check_port_status`]. A
/// green liveness route does not prove that an MCP client can use its configured
/// endpoint: in particular, a trailing-slash or custom-path regression can
/// return 405 from MCP while `/healthz` is still 200. Callers deciding whether
/// to stop, replace, or defer to a peer must use this function with
/// [`Config::http_path`].
#[must_use]
pub fn check_port_status_at_mcp_path(host: &str, port: u16, mcp_path: &str) -> PortStatus {
    let addr = format!("{host}:{port}");
    let bind_host = normalize_bind_host_for_socket(host);

    // Step 1: Try to bind to the port
    match TcpListener::bind((bind_host.as_ref(), port)) {
        Ok(listener) => {
            // Some kernels permit a wildcard listener to coexist with a
            // pre-existing listener bound to one specific local address. In
            // that case a successful wildcard bind does not prove exclusive
            // ownership: traffic can be split between two processes. Drop our
            // probe listener before discovery so it cannot find itself.
            if !is_wildcard_host(host) {
                return PortStatus::Free;
            }
            drop(listener);
            // Prefer non-invasive listener discovery. A connect-only fallback
            // is useful when `ss`/`lsof` is unavailable, but probing it first
            // needlessly consumes an accept slot before the MCP ownership
            // request that follows.
            if listener_port_holder_pids(host, port).is_empty()
                && !port_has_active_listener(host, port)
            {
                return PortStatus::Free;
            }
        }
        Err(e) => {
            match e.kind() {
                std::io::ErrorKind::AddrInUse => {
                    // Port is in use - check if it's an Agent Mail server
                }
                kind => {
                    // Other error (permission denied, address not available, etc.)
                    return PortStatus::Error {
                        kind,
                        message: e.to_string(),
                    };
                }
            }
        }
    }

    // Step 2: Port is in use - prove that its configured MCP route works.
    let health_probe_status = agent_mail_mcp_probe(host, port, mcp_path);
    if matches!(health_probe_status, HealthProbeStatus::AgentMailServer) {
        return PortStatus::AgentMailServer;
    }

    // Step 3: An unavailable probe can fall back to process-level
    // identification via listener PID lookup + /proc/{pid}/cmdline. Do not
    // let that fallback turn a reachable but broken MCP route (for example a
    // signed 405) into a healthy peer: lifecycle decisions must see the route
    // failure and leave the listener alone.
    if matches!(health_probe_status, HealthProbeStatus::NoResponse)
        && is_agent_mail_by_pid(host, port)
    {
        return PortStatus::AgentMailServer;
    }

    // Step 4: Neither health nor PID-based identification flagged an Agent
    // Mail process, but `bind()` still failed. That normally means some
    // unrelated process is listening — but it can also mean the port has
    // *no* listener and bind() is transiently refusing because lingering
    // TIME_WAIT peers (or an in-flight teardown from a just-killed server)
    // block the local address. An active listener answers `connect()`
    // within milliseconds on loopback; a port with nothing accepting
    // returns `ECONNREFUSED` immediately. If connect refuses, report the
    // port as free so the caller can retry bind with `SO_REUSEADDR` and
    // proceed instead of surfacing a spurious "Unknown process listening"
    // error to the operator.
    if matches!(health_probe_status, HealthProbeStatus::NoResponse)
        && listener_port_holder_pids(host, port).is_empty()
        && !port_has_active_listener(host, port)
    {
        tracing::debug!(
            %addr,
            "bind() returned AddrInUse but nothing is accepting on this port — \
             treating as Free (likely TIME_WAIT residue from a recently-killed server)"
        );
        return PortStatus::Free;
    }

    PortStatus::OtherProcess {
        description: format!("Unknown process listening on {addr}"),
    }
}

/// Returns `true` if at least one resolved socket address for `host:port`
/// answers a `connect()` without returning `ECONNREFUSED`.
///
/// Used as an authoritative cross-platform signal that *something* is
/// accepting on the port, independent of `ss`/`lsof` availability or
/// permissions. `ECONNREFUSED` is a direct kernel answer that the port
/// has no listener; timeouts and other errors are treated conservatively
/// as "might be a listener" so we don't mistakenly declare a wedged or
/// firewalled listener to be absent.
fn port_has_active_listener(host: &str, port: u16) -> bool {
    let connect_host = normalize_connect_host_for_health_check(host);
    let host_for_resolution = connect_host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or_else(|| connect_host.as_ref());
    let Ok(addrs) = (host_for_resolution, port).to_socket_addrs() else {
        // Name resolution failed — we can't prove absence of a listener, so
        // remain conservative and treat the port as occupied.
        return true;
    };

    let mut any_attempted = false;
    for addr in addrs {
        any_attempted = true;
        match TcpStream::connect_timeout(&addr, HEALTH_CHECK_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(_) => {
                // Timeout / unreachable / other: be conservative — do not
                // conclude "no listener" on the basis of an ambiguous error.
                return true;
            }
        }
    }

    if !any_attempted {
        // No addresses resolved — can't prove absence of a listener. Stay
        // conservative and treat the port as occupied.
        return true;
    }
    // Every resolved address returned ECONNREFUSED. No process is accepting
    // on this port — bind() is failing transiently.
    false
}

fn normalize_bind_host_for_socket(host: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = host.trim();
    trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .map_or_else(
            || std::borrow::Cow::Borrowed(trimmed),
            std::borrow::Cow::Borrowed,
        )
}

fn normalize_connect_host_for_health_check(host: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return std::borrow::Cow::Borrowed("127.0.0.1");
    }

    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);

    match unbracketed {
        "0.0.0.0" => std::borrow::Cow::Borrowed("127.0.0.1"),
        "::" => std::borrow::Cow::Borrowed("[::1]"),
        _ => {
            if unbracketed.contains(':') && !trimmed.starts_with('[') {
                std::borrow::Cow::Owned(format!("[{unbracketed}]"))
            } else {
                std::borrow::Cow::Borrowed(trimmed)
            }
        }
    }
}

/// Attempt to connect to a port and verify it is an Agent Mail server through
/// the MCP transport it actually serves.
///
/// A liveness endpoint alone cannot detect a broken mounted MCP route. Send a
/// small JSON-RPC POST to the configured MCP path instead. A signed 401 still
/// proves the request reached Agent Mail's bearer-auth gate without requiring
/// this ownership probe to know the secret.
fn agent_mail_mcp_probe(host: &str, port: u16, mcp_path: &str) -> HealthProbeStatus {
    let connect_host = normalize_connect_host_for_health_check(host);
    let host_for_resolution = connect_host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or_else(|| connect_host.as_ref());
    let Ok(addrs) = (host_for_resolution, port).to_socket_addrs() else {
        return HealthProbeStatus::NoResponse;
    };
    agent_mail_mcp_probe_addrs(connect_host.as_ref(), port, mcp_path, addrs)
}

/// Probe the configured MCP endpoint synchronously for a peer that is safe to
/// treat as the current Agent Mail owner.
///
/// Unlike the generic liveness endpoint, this POST exercises the route clients
/// will actually call. It is deliberately token-free: a signed 401 establishes
/// ownership while still keeping the bearer token out of this probe.
#[must_use]
pub fn probe_agent_mail_mcp_blocking(config: &Config) -> bool {
    matches!(
        agent_mail_mcp_probe(&config.http_host, config.http_port, &config.http_path),
        HealthProbeStatus::AgentMailServer
    )
}

/// Whether the listener on `host:port` is an Agent Mail process that accepts
/// connections but answers nothing, as a frozen server does.
///
/// [`check_port_status`] calls that another process, because nobody may adopt
/// or defer to a server that does not answer. A repair has to know whose it is.
#[must_use]
pub fn agent_mail_listener_is_silent(host: &str, port: u16) -> bool {
    matches!(
        agent_mail_mcp_probe(host, port, "/mcp/"),
        HealthProbeStatus::Silent
    ) && is_agent_mail_by_pid(host, port)
}

#[cfg(test)]
fn is_agent_mail_mcp_check_addrs(
    connect_host: &str,
    port: u16,
    mcp_path: &str,
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
) -> bool {
    matches!(
        agent_mail_mcp_probe_addrs(connect_host, port, mcp_path, addrs),
        HealthProbeStatus::AgentMailServer
    )
}

fn agent_mail_mcp_probe_addrs(
    connect_host: &str,
    port: u16,
    mcp_path: &str,
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
) -> HealthProbeStatus {
    let mut status = HealthProbeStatus::NoResponse;
    for addr in addrs {
        match probe_agent_mail_mcp_addr(connect_host, port, mcp_path, addr) {
            HealthProbeStatus::AgentMailServer => return HealthProbeStatus::AgentMailServer,
            HealthProbeStatus::OtherListener => status = HealthProbeStatus::OtherListener,
            HealthProbeStatus::Silent if status == HealthProbeStatus::NoResponse => {
                status = HealthProbeStatus::Silent;
            }
            HealthProbeStatus::Silent | HealthProbeStatus::NoResponse => {}
        }
    }
    status
}

fn probe_agent_mail_mcp_addr(
    connect_host: &str,
    port: u16,
    mcp_path: &str,
    addr: std::net::SocketAddr,
) -> HealthProbeStatus {
    // Try to connect with a short timeout
    let Ok(stream) = TcpStream::connect_timeout(&addr, HEALTH_CHECK_TIMEOUT) else {
        return HealthProbeStatus::NoResponse;
    };

    // Set read/write timeouts
    let _ = stream.set_read_timeout(Some(HEALTH_CHECK_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_CHECK_TIMEOUT));

    let body = r#"{"jsonrpc":"2.0","id":"startup-port-probe","method":"tools/list","params":{}}"#;
    // Exercise the actual MCP POST route so trailing-slash regressions are not
    // hidden behind a green liveness endpoint.
    let request = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {connect_host}:{port}\r\n\
         Connection: close\r\n\
         User-Agent: mcp-agent-mail-startup-check\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {body}",
        normalize_mcp_probe_path(mcp_path),
        body.len(),
    );

    let mut stream = stream;
    let mut silent = false;
    let timed_out = |error: &std::io::Error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    };
    let result = (|| -> bool {
        if let Err(error) = stream.write_all(request.as_bytes()) {
            silent = timed_out(&error);
            return false;
        }

        // Read response, bounded by MAX_HEALTH_BODY_BYTES to prevent memory exhaustion DoS
        // from malicious or misbehaving services listening on this port.
        let mut reader = BufReader::new((&stream).take((MAX_HEALTH_BODY_BYTES + 4096) as u64));
        let mut status_line = String::new();
        if let Err(error) = reader.read_line(&mut status_line) {
            silent = status_line.is_empty() && timed_out(&error);
            return false;
        }

        // A 2xx response proves MCP dispatch worked. A signed 401 proves this
        // protected server reached its MCP auth gate. A 405 must never pass.
        if !status_line.starts_with("HTTP/1.") {
            return false;
        }

        // Parse status code
        let parts: Vec<&str> = status_line.split_whitespace().collect();
        if parts.len() < 2 {
            return false;
        }

        let status_code: u16 = match parts[1].parse() {
            Ok(code) => code,
            Err(_) => return false,
        };

        if !(200..=299).contains(&status_code) && status_code != 401 {
            return false;
        }

        let mut headers = String::new();
        let mut header_bytes = 0_usize;
        loop {
            let mut line = String::new();
            let Ok(bytes) = reader.read_line(&mut line) else {
                return false;
            };
            if bytes == 0 {
                return false;
            }
            if line == "\r\n" {
                break;
            }
            header_bytes = header_bytes.saturating_add(bytes);
            if header_bytes > MAX_HEALTH_BODY_BYTES {
                return false;
            }
            headers.push_str(&line);
        }

        has_agent_mail_signature(&headers)
    })();

    // Ensure we explicitly close the connection per UBS warning.
    let _ = stream.shutdown(std::net::Shutdown::Both);

    if result {
        HealthProbeStatus::AgentMailServer
    } else if silent {
        HealthProbeStatus::Silent
    } else {
        HealthProbeStatus::OtherListener
    }
}

fn normalize_mcp_probe_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }

    let mut normalized = trimmed.to_string();
    if !normalized.starts_with('/') {
        normalized.insert(0, '/');
    }
    if !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

#[allow(dead_code)]
fn parse_content_length(headers: &str) -> Option<usize> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    })
}

fn has_agent_mail_signature(headers: &str) -> bool {
    headers.lines().any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        let name = name.trim();
        let value = value.trim();
        name.eq_ignore_ascii_case(HEALTH_SIGNATURE_HEADER_NAME)
            && value.eq_ignore_ascii_case(HEALTH_SIGNATURE_HEADER_VALUE)
    })
}

/// Fallback: identify the process holding `port` by PID.
///
/// Uses bounded listener PID discovery (`ss` on Linux, `lsof` elsewhere), then
/// reads `/proc/{pid}/cmdline` or `/proc/{pid}/exe` to check if it's an Agent
/// Mail binary. This catches cases where the HTTP health check times out or the
/// server is temporarily unresponsive but IS an `am` process.
fn is_agent_mail_by_pid(host: &str, port: u16) -> bool {
    !agent_mail_port_holder_pids_with_hint(host, port).is_empty()
}

/// macOS exposes a few root-owned system directories through stable aliases
/// such as `/var -> /private/var`. Rejecting those aliases makes ordinary
/// `TMPDIR` paths unusable, while following arbitrary user-controlled links
/// would defeat the no-symlink checks below. Permit only Apple's exact,
/// canonical root aliases; every later path component is still inspected with
/// `symlink_metadata` and rejected if it is itself a link.
#[cfg(target_os = "macos")]
fn is_trusted_platform_directory_alias(path: &Path) -> bool {
    let expected = match path.to_str() {
        Some("/etc") => Path::new("/private/etc"),
        Some("/tmp") => Path::new("/private/tmp"),
        Some("/var") => Path::new("/private/var"),
        _ => return false,
    };
    std::fs::canonicalize(path).is_ok_and(|resolved| resolved == expected)
}

#[cfg(not(target_os = "macos"))]
const fn is_trusted_platform_directory_alias(_path: &Path) -> bool {
    false
}

fn path_existing_prefix_has_symlink(path: &Path) -> Result<bool, String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        use std::path::Component;

        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "refusing to traverse listener PID hint path with parent traversal: {}",
                    path.display()
                ));
            }
            Component::Normal(segment) => current.push(segment),
        }

        match std::fs::symlink_metadata(&current) {
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    && !is_trusted_platform_directory_alias(&current) =>
            {
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(false)
}

fn write_listener_pid_hint_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_real_directory_tree(parent, "listener PID hint directory")?;
    validate_real_file_target_path(path, "listener PID hint path")?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("listener-pid-hint");

    for attempt in 0..64 {
        let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{attempt}", std::process::id()));
        validate_real_file_target_path(&tmp_path, "listener PID hint temp path")?;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let write_result = (|| -> Result<(), String> {
                    file.write_all(content.as_bytes()).map_err(|error| {
                        format!(
                            "write staged listener PID hint {}: {error}",
                            tmp_path.display()
                        )
                    })?;
                    file.sync_data().map_err(|error| {
                        format!(
                            "sync staged listener PID hint {}: {error}",
                            tmp_path.display()
                        )
                    })?;
                    drop(file);
                    validate_real_file_target_path(path, "listener PID hint path")?;
                    match std::fs::rename(&tmp_path, path) {
                        Ok(()) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::AlreadyExists
                                    | std::io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            let publish_error = error.to_string();
                            validate_real_file_target_path(path, "listener PID hint path")?;
                            match std::fs::remove_file(path) {
                                Ok(()) => {}
                                Err(remove_error)
                                    if remove_error.kind() == std::io::ErrorKind::NotFound => {}
                                Err(remove_error) => {
                                    return Err(format!(
                                        "replace existing listener PID hint {} after rename failure ({publish_error}): {remove_error}",
                                        path.display()
                                    ));
                                }
                            }
                            std::fs::rename(&tmp_path, path).map_err(|rename_error| {
                                format!(
                                    "publish replacement listener PID hint {} after rename failure ({publish_error}): {rename_error}",
                                    path.display()
                                )
                            })?;
                        }
                        Err(error) => {
                            return Err(format!(
                                "publish listener PID hint {}: {error}",
                                path.display()
                            ));
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = write_result {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(error);
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!(
                    "open staged listener PID hint {}: {error}",
                    tmp_path.display()
                ));
            }
        }
    }

    Err(format!(
        "failed to allocate unique staged listener PID hint next to {}",
        path.display()
    ))
}

#[must_use]
pub fn write_listener_pid_hint(host: &str, port: u16) -> PathBuf {
    let path = listener_pid_hint_path(host, port);
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let hint = ListenerPidHint {
        pid: std::process::id(),
        exe_path: current_executable_hint_path(),
        created_epoch_secs: Some(now_secs),
    };
    let content = format_listener_pid_hint(&hint);
    if let Err(error) = write_listener_pid_hint_atomic(&path, &content) {
        tracing::debug!(path = %path.display(), %error, "failed to write listener PID hint");
    } else if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    path
}

/// Return Agent Mail PIDs currently listening on `port`.
#[must_use]
pub fn agent_mail_port_holder_pids(port: u16) -> Vec<u32> {
    port_holder_pids(port)
        .into_iter()
        .filter(|pid| pid_is_agent_mail(*pid))
        .collect()
}

/// Return Agent Mail PIDs currently listening on `host:port`, preferring a
/// previously recorded PID hint before falling back to system-wide listener
/// discovery.
#[must_use]
pub fn agent_mail_port_holder_pids_with_hint(host: &str, port: u16) -> Vec<u32> {
    if let Some(pid) = hinted_agent_mail_pid(host, port) {
        return vec![pid];
    }
    listener_port_holder_pids(host, port)
        .into_iter()
        .filter(|pid| pid_is_agent_mail(*pid))
        .collect()
}

/// Return listener PIDs currently holding `host:port`, preferring a recorded
/// hint before falling back to system-wide listener discovery.
#[must_use]
pub fn listener_port_holder_pids_with_hint(host: &str, port: u16) -> Vec<u32> {
    if let Some(pid) = hinted_agent_mail_pid(host, port) {
        return vec![pid];
    }
    listener_port_holder_pids(host, port)
}

/// Discover the sole recorded listener currently owned by `pid`.
///
/// Hints are candidates, never authority: the operating system must confirm
/// socket ownership. Callers must separately verify the PID's mailbox locks.
/// Ambiguous listeners are deliberately not selected.
#[must_use]
pub fn verified_listener_for_pid(pid: u32) -> Option<(String, u16)> {
    let directory = listener_pid_hint_path("127.0.0.1", 0)
        .parent()?
        .to_path_buf();
    let mut found = None;
    for (index, entry) in std::fs::read_dir(directory).ok()?.enumerate() {
        if index >= 1024 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some((encoded, port)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".pid"))
            .and_then(|s| s.rsplit_once('-'))
        else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        if !encoded.is_ascii() || encoded.len() % 2 != 0 {
            continue;
        }
        let bytes: Result<Vec<_>, _> = (0..encoded.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&encoded[i..i + 2], 16))
            .collect();
        let Ok(bytes) = bytes else { continue };
        let Ok(host) = String::from_utf8(bytes) else {
            continue;
        };
        // Do not let a hint introduce DNS lookups or remote destinations.
        let address = host.trim_matches(['[', ']']);
        if address != "localhost" && address.parse::<std::net::IpAddr>().is_err() {
            continue;
        }
        // A daemon can run longer than the generic hint TTL. This path has a
        // known mailbox owner and verifies its live socket, so hint age alone
        // must not disable discovery of a healthy long-running daemon.
        if read_listener_pid_hint_inner(&host, port, false).is_none_or(|hint| hint.pid != pid) {
            continue;
        }
        if listener_port_holder_pids(&host, port) != [pid] {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((host, port));
    }
    found
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn agent_mail_pids_all_stopped(pids: &[u32]) -> bool {
    !pids.is_empty() && pids.iter().all(|pid| pid_is_stopped(*pid))
}

/// Check if all the given PIDs have exited (macOS/BSD version).
///
/// Uses `ps -p <pid>` to probe whether each process is still alive.
/// Returns `true` when every PID is gone.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn agent_mail_pids_all_stopped(pids: &[u32]) -> bool {
    !pids.is_empty()
        && pids.iter().all(|&pid| {
            // `ps -p <pid>` exits 0 if alive, 1 if gone.
            !std::process::Command::new("ps")
                .args(["-p", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
}

fn listener_pid_hint_path(host: &str, port: u16) -> PathBuf {
    // Prefer the core `TMPDIR` lookup so the process-env override machinery
    // (used by tests via `with_process_env_overrides_for_test`) can isolate
    // the listener hint directory from the real system `/tmp`. Otherwise
    // concurrent test runs — and the symlink-safety regression tests in
    // particular — collide on a shared path under `std::env::temp_dir()`.
    let base = mcp_agent_mail_core::config::process_env_value("TMPDIR")
        .filter(|value| !value.trim().is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from);
    base.join(LISTENER_PID_HINT_DIR)
        .join(format!("{}-{port}.pid", encode_pid_hint_component(host)))
}

fn current_executable_hint_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let canonical = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(canonical.display().to_string())
}

fn format_listener_pid_hint(hint: &ListenerPidHint) -> String {
    let ts = hint.created_epoch_secs.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    });
    match hint.exe_path.as_deref() {
        Some(exe_path) if !exe_path.trim().is_empty() => {
            format!("{}\n{exe_path}\n{ts}\n", hint.pid)
        }
        _ => format!("{}\n\n{ts}\n", hint.pid),
    }
}

fn encode_pid_hint_component(value: &str) -> String {
    use std::fmt::Write as _;

    let trimmed = value.trim();
    let raw = if trimmed.is_empty() {
        b"host".as_slice()
    } else {
        trimmed.as_bytes()
    };
    let mut encoded = String::with_capacity(raw.len().saturating_mul(2));
    for byte in raw {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn parse_listener_pid_hint(content: &str) -> Option<ListenerPidHint> {
    let mut lines = content.lines();
    let pid = lines.next()?.trim().parse::<u32>().ok()?;
    // Line 2: exe_path (may be empty)
    let exe_line = lines.next().unwrap_or("");
    let exe_path = if exe_line.trim().is_empty() {
        None
    } else {
        Some(exe_line.trim().to_string())
    };
    // Line 3: creation timestamp (epoch seconds) — optional for
    // backwards compatibility with older hint files.
    let created_epoch_secs = lines
        .next()
        .and_then(|line| line.trim().parse::<u64>().ok());
    Some(ListenerPidHint {
        pid,
        exe_path,
        created_epoch_secs,
    })
}

fn read_listener_pid_hint(host: &str, port: u16) -> Option<ListenerPidHint> {
    read_listener_pid_hint_inner(host, port, true)
}

fn read_listener_pid_hint_inner(
    host: &str,
    port: u16,
    enforce_age: bool,
) -> Option<ListenerPidHint> {
    let path = listener_pid_hint_path(host, port);
    match path_existing_prefix_has_symlink(&path) {
        Ok(true) => {
            tracing::debug!(path = %path.display(), "rejecting symlinked listener PID hint path");
            return None;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "failed to validate listener PID hint path");
            return None;
        }
    }
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "failed to stat listener PID hint path");
            return None;
        }
    }
    let content = std::fs::read_to_string(&path).ok()?;
    let hint = parse_listener_pid_hint(&content)?;
    // Reject stale hints to prevent PID recycling attacks.
    // If no timestamp is present (old format), accept the hint but log a warning.
    if enforce_age && let Some(created) = hint.created_epoch_secs {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let max_age = pid_hint_max_age_secs();
        if now.saturating_sub(created) > max_age {
            tracing::debug!(
                pid = hint.pid,
                age_secs = now.saturating_sub(created),
                max_age_secs = max_age,
                "rejecting stale PID hint file"
            );
            return None;
        }
    }
    Some(hint)
}

fn hinted_pid_matches_listener(hint: &ListenerPidHint, listeners: &[u32]) -> bool {
    if !listeners.contains(&hint.pid) {
        return false;
    }

    hint.exe_path.as_deref().map_or_else(
        || pid_is_agent_mail(hint.pid),
        |expected_path| {
            pid_executable_path_matches(hint.pid, expected_path) || pid_is_agent_mail(hint.pid)
        },
    )
}

#[cfg(target_os = "linux")]
fn hinted_agent_mail_pid(host: &str, port: u16) -> Option<u32> {
    let hint = read_listener_pid_hint(host, port)?;
    let listeners = listener_port_holder_pids(host, port);
    hinted_pid_matches_listener(&hint, &listeners).then_some(hint.pid)
}

#[cfg(not(target_os = "linux"))]
fn hinted_agent_mail_pid(host: &str, port: u16) -> Option<u32> {
    let hint = read_listener_pid_hint(host, port)?;
    let listeners = listener_port_holder_pids(host, port);
    hinted_pid_matches_listener(&hint, &listeners).then_some(hint.pid)
}

#[cfg(target_os = "linux")]
fn pid_is_stopped(pid: u32) -> bool {
    matches!(pid_process_state(pid), Some('T' | 't'))
}

#[cfg(target_os = "linux")]
fn pid_process_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_state(&stat)
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_state(stat: &str) -> Option<char> {
    let close_paren = stat.rfind(')')?;
    stat.get(close_paren + 2..)?.chars().next()
}

fn port_holder_pids(port: u16) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let pids = port_holder_pids_via_ss(port);
        if !pids.is_empty() {
            return pids;
        }
    }

    port_holder_pids_via_lsof(port)
}

fn listener_port_holder_pids(host: &str, port: u16) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let pids = port_holder_pids_via_ss_for_host(host, port);
        if !pids.is_empty() {
            return pids;
        }
    }

    port_holder_pids_via_lsof_for_host(host, port)
}

#[cfg(target_os = "linux")]
fn port_holder_pids_via_ss(port: u16) -> Vec<u32> {
    let output = match std::process::Command::new("ss")
        .args(["-H", "-ltnp", &format!("sport = :{port}")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };

    parse_ss_port_holder_pids(String::from_utf8_lossy(&output.stdout).as_ref())
}

#[cfg(target_os = "linux")]
fn port_holder_pids_via_ss_for_host(host: &str, port: u16) -> Vec<u32> {
    let output = match std::process::Command::new("ss")
        .args(["-H", "-ltnp", &format!("sport = :{port}")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };

    parse_ss_port_holder_pids_for_host(String::from_utf8_lossy(&output.stdout).as_ref(), host)
}

fn port_holder_pids_via_lsof(port: u16) -> Vec<u32> {
    let output = match std::process::Command::new("lsof")
        .args(["-ti", &format!("tcp:{port}")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() || !output.stdout.is_empty() => output,
        _ => return Vec::new(),
    };

    parse_lsof_port_holder_pids(String::from_utf8_lossy(&output.stdout).as_ref())
}

fn port_holder_pids_via_lsof_for_host(host: &str, port: u16) -> Vec<u32> {
    let output = match std::process::Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpn"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() || !output.stdout.is_empty() => output,
        _ => return Vec::new(),
    };

    parse_lsof_port_holder_pids_for_host(String::from_utf8_lossy(&output.stdout).as_ref(), host)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_ss_port_holder_pids(output: &str) -> Vec<u32> {
    let mut pids = BTreeSet::new();
    for segment in output.split("pid=").skip(1) {
        let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(pid) = digits.parse::<u32>() {
            pids.insert(pid);
        }
    }
    pids.into_iter().collect()
}

#[cfg(target_os = "linux")]
fn parse_ss_port_holder_pids_for_host(output: &str, host: &str) -> Vec<u32> {
    let mut pids = BTreeSet::new();
    for line in output.lines() {
        let Some(local_addr) = line.split_whitespace().nth(3) else {
            continue;
        };
        let Some(listener_host) = extract_socket_host(local_addr) else {
            continue;
        };
        if !listener_host_matches_request(listener_host, host) {
            continue;
        }
        for segment in line.split("pid=").skip(1) {
            let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(pid) = digits.parse::<u32>() {
                pids.insert(pid);
            }
        }
    }
    pids.into_iter().collect()
}

fn parse_lsof_port_holder_pids(output: &str) -> Vec<u32> {
    let mut pids = BTreeSet::new();
    for token in output.split_whitespace() {
        if let Ok(pid) = token.trim().parse::<u32>() {
            pids.insert(pid);
        }
    }
    pids.into_iter().collect()
}

fn parse_lsof_port_holder_pids_for_host(output: &str, host: &str) -> Vec<u32> {
    let mut pids = BTreeSet::new();
    let mut current_pid = None;

    for line in output.lines() {
        let Some(prefix) = line.chars().next() else {
            continue;
        };
        let value = &line[prefix.len_utf8()..];
        match prefix {
            'p' => {
                current_pid = value.trim().parse::<u32>().ok();
            }
            'n' => {
                let Some(pid) = current_pid else {
                    continue;
                };
                let endpoint = value
                    .trim()
                    .strip_prefix("TCP ")
                    .unwrap_or_else(|| value.trim())
                    .split_whitespace()
                    .next()
                    .unwrap_or_default();
                let Some(listener_host) = extract_socket_host(endpoint) else {
                    continue;
                };
                if listener_host_matches_request(listener_host, host) {
                    pids.insert(pid);
                }
            }
            _ => {}
        }
    }

    pids.into_iter().collect()
}

fn extract_socket_host(endpoint: &str) -> Option<&str> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, _) = rest.split_once("]:")?;
        return Some(host);
    }
    let (host, _) = trimmed.rsplit_once(':')?;
    Some(host)
}

fn listener_host_matches_request(listener_host: &str, requested_host: &str) -> bool {
    let listener_host = normalize_socket_host(listener_host);
    let requested_host = normalize_socket_host(requested_host);

    if is_wildcard_host(&requested_host) {
        return wildcard_request_conflicts_with_listener(&listener_host, &requested_host);
    }
    if is_wildcard_host(&listener_host) {
        return true;
    }
    if requested_host.eq_ignore_ascii_case("localhost") {
        return is_loopback_host(&listener_host);
    }
    if listener_host.eq_ignore_ascii_case("localhost") {
        return is_loopback_host(&requested_host);
    }
    match (
        parse_canonical_ip(&listener_host),
        parse_canonical_ip(&requested_host),
    ) {
        (Some(listener_ip), Some(requested_ip)) => {
            // Direct IP match (covers IPv4-mapped IPv6 via canonicalization).
            listener_ip == requested_ip
            // Cross-family loopback: on dual-stack systems 127.0.0.1 and ::1
            // both serve loopback traffic and conflict with each other.
            // Only match cross-family (V4↔V6), not same-family different-address
            // (e.g. 127.0.0.1 vs 127.0.0.2 are distinct listeners).
            || (listener_ip.is_loopback()
                && requested_ip.is_loopback()
                && listener_ip.is_ipv4() != requested_ip.is_ipv4())
        }
        _ => listener_host.eq_ignore_ascii_case(&requested_host),
    }
}

fn wildcard_request_conflicts_with_listener(listener_host: &str, requested_host: &str) -> bool {
    if is_wildcard_host(listener_host) || listener_host.eq_ignore_ascii_case("localhost") {
        return true;
    }

    match (
        parse_canonical_ip(listener_host),
        parse_canonical_ip(requested_host),
    ) {
        // For wildcard bind requests, specific listeners only conflict when they
        // occupy the same address family. We still treat wildcard/named listeners
        // conservatively above because they may overlap the requested bind.
        (Some(listener_ip), Some(requested_ip)) => listener_ip.is_ipv4() == requested_ip.is_ipv4(),
        // Be conservative for named hosts: if we cannot prove they do not conflict,
        // keep them in the candidate set so restart logic can inspect the listener PID.
        _ => true,
    }
}

fn normalize_socket_host(host: &str) -> String {
    host.trim().trim_matches(['[', ']']).to_string()
}

fn parse_canonical_ip(host: &str) -> Option<IpAddr> {
    let ip = host.parse::<IpAddr>().ok()?;
    Some(canonicalize_ip(ip))
}

fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

fn is_wildcard_host(host: &str) -> bool {
    let host = normalize_socket_host(host);
    host == "*"
        || matches!(parse_canonical_ip(&host), Some(IpAddr::V4(v4)) if v4.is_unspecified())
        || matches!(parse_canonical_ip(&host), Some(IpAddr::V6(v6)) if v6.is_unspecified())
}

fn is_loopback_host(host: &str) -> bool {
    parse_canonical_ip(host).is_some_and(|ip| ip.is_loopback())
}

/// Check if a PID belongs to an Agent Mail process by inspecting its
/// command line or executable path. This intentionally requires an explicit
/// Agent Mail binary signature; ambiguous names like `am` are not sufficient.
fn pid_is_agent_mail(pid: u32) -> bool {
    pid_command_line(pid).is_some_and(|command| command_line_has_agent_mail_signature(&command))
        || pid_executable_basename(pid)
            .is_some_and(|basename| executable_name_has_agent_mail_signature(&basename))
}

/// What a process holding the mailbox is to a stdio client (br-e7qjn).
///
/// A stdio server listens on no port, so the free HTTP port that proves an
/// HTTP holder stale says nothing about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioHolder {
    /// Not an Agent Mail stdio server: an HTTP server, a CLI command, or a
    /// process whose command line could not be read.
    NotStdio,
    /// A stdio server whose client has gone: it now belongs to init or a
    /// service manager.
    Orphaned,
    /// A stdio server whose parent, the client that started it, still runs,
    /// or whose parent could not be read.
    Attached,
}

/// Classify a mailbox holder for the startup takeover check (br-e7qjn).
#[must_use]
pub fn stdio_holder(pid: u32) -> StdioHolder {
    if !pid_command_line(pid).is_some_and(|command| command_line_is_stdio_server(&command)) {
        return StdioHolder::NotStdio;
    }
    let parent = pid_parent(pid);
    let parent_name = parent.filter(|&ppid| ppid > 1).and_then(pid_short_name);
    if parent_means_orphaned(parent, parent_name.as_deref()) {
        StdioHolder::Orphaned
    } else {
        StdioHolder::Attached
    }
}

/// `am serve-stdio`, or `mcp-agent-mail` with no subcommand (its default
/// transport is stdio).
fn command_line_is_stdio_server(command: &str) -> bool {
    let mut tokens = command.split_whitespace();
    let Some(argv0) = tokens.next() else {
        return false;
    };
    let basename = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    if !executable_name_has_agent_mail_signature(basename) {
        return false;
    }
    let rest: Vec<&str> = tokens.collect();
    if rest.contains(&"serve-stdio") {
        return true;
    }
    let name = basename.to_ascii_lowercase();
    matches!(
        name.trim_end_matches(".exe"),
        "mcp-agent-mail" | "mcp_agent_mail"
    ) && rest.iter().all(|token| token.starts_with('-'))
}

/// A parent that cannot be read counts as a live client: refusing a start is
/// recoverable, ending another client's server is not.
fn parent_means_orphaned(parent: Option<u32>, parent_name: Option<&str>) -> bool {
    match parent {
        None => false,
        Some(0 | 1) => true,
        Some(_) => parent_name.is_some_and(|name| {
            matches!(
                name.rsplit('/').next().unwrap_or(name),
                "systemd" | "init" | "launchd"
            )
        }),
    }
}

#[cfg(target_os = "linux")]
fn pid_parent(pid: u32) -> Option<u32> {
    // The command name in field 2 may hold spaces and parentheses; the
    // fields after its closing parenthesis are state, then the parent PID.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn pid_parent(pid: u32) -> Option<u32> {
    ps_output_value(pid, "ppid=")?.trim().parse().ok()
}

#[cfg(target_os = "linux")]
fn pid_short_name(pid: u32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_owned())
}

#[cfg(not(target_os = "linux"))]
fn pid_short_name(pid: u32) -> Option<String> {
    pid_executable_basename(pid)
}

/// Whether the client that started this stdio server has gone (br-e7qjn).
///
/// A stdio server reads its standard input only once startup is done, so while
/// it waits for the mailbox it would not otherwise notice that its client closed
/// the input, leaving nothing for the server to read. Requests a client wrote
/// before closing are left for the server: only a hang-up with no unread bytes
/// counts. Anything uncertain (a terminal, a file, an error) counts as a client
/// that is still there.
#[cfg(unix)]
#[must_use]
pub fn stdio_client_gone() -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;

    let stdin = std::io::stdin();
    let fd = stdin.as_fd();
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    if !matches!(poll(&mut fds, PollTimeout::ZERO), Ok(1)) {
        return false;
    }
    let Some(events) = fds[0].revents() else {
        return false;
    };
    if !events.contains(PollFlags::POLLHUP) {
        return false;
    }
    let Ok(input) = fd.try_clone_to_owned().map(std::fs::File::from) else {
        return false;
    };
    let Ok(metadata) = input.metadata() else {
        return false;
    };
    if metadata.file_type().is_socket() {
        // std's only stable peek is `TcpStream::peek`: recv(2) with
        // MSG_PEEK, which consumes nothing from any stream socket, the Unix
        // socket pairs that Node.js clients give their servers included.
        let socket = std::net::TcpStream::from(std::os::fd::OwnedFd::from(input));
        return matches!(socket.peek(&mut [0_u8; 1]), Ok(0));
    }
    metadata.file_type().is_fifo() && hung_up_pipe_is_drained(events, metadata.len())
}

/// Linux reports a hung-up pipe readable only while bytes remain in it and
/// gives a pipe no size; macOS and the BSDs report it readable either way and
/// give the unread byte count as its size.
#[cfg(unix)]
const fn hung_up_pipe_is_drained(events: nix::poll::PollFlags, size: u64) -> bool {
    if cfg!(target_os = "linux") {
        !events.contains(nix::poll::PollFlags::POLLIN)
    } else {
        size == 0
    }
}

#[cfg(not(unix))]
#[must_use]
pub const fn stdio_client_gone() -> bool {
    false
}

fn pid_executable_path_matches(pid: u32, expected_path: &str) -> bool {
    #[cfg(target_os = "linux")]
    let Some(actual_path) = pid_executable_path(pid) else {
        return false;
    };

    #[cfg(target_os = "linux")]
    {
        canonicalize_process_path(expected_path)
            == canonicalize_process_path(actual_path.to_string_lossy().as_ref())
    }

    #[cfg(not(target_os = "linux"))]
    {
        pid_command_line(pid)
            .is_some_and(|command| command_line_starts_with_process_path(&command, expected_path))
    }
}

fn canonicalize_process_path(path: &str) -> PathBuf {
    let candidate = PathBuf::from(path);
    std::fs::canonicalize(&candidate).unwrap_or(candidate)
}

#[cfg(any(test, not(target_os = "linux")))]
fn process_path_prefix_matches(command: &str, candidate_path: &str) -> bool {
    let trimmed = command.trim_start();
    trimmed == candidate_path
        || trimmed
            .strip_prefix(candidate_path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

#[cfg(any(test, not(target_os = "linux")))]
fn command_line_starts_with_process_path(command: &str, expected_path: &str) -> bool {
    if expected_path.trim().is_empty() {
        return false;
    }
    if process_path_prefix_matches(command, expected_path) {
        return true;
    }

    let canonical = canonicalize_process_path(expected_path);
    canonical
        .to_str()
        .is_some_and(|path| path != expected_path && process_path_prefix_matches(command, path))
}

fn command_line_has_agent_mail_signature(command: &str) -> bool {
    let Some(argv0) = command.split_whitespace().next() else {
        return false;
    };
    let basename = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    executable_name_has_agent_mail_signature(basename)
}

fn executable_name_has_agent_mail_signature(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "am" | "am.exe"
            | "agent-mail"
            | "agent-mail.exe"
            | "agent_mail"
            | "agent_mail.exe"
            | "mcp-agent-mail"
            | "mcp_agent_mail"
            | "mcp-agent-mail.exe"
            | "mcp_agent_mail.exe"
            | "mcp-agent-mail-cli"
            | "mcp_agent_mail_cli"
            | "mcp-agent-mail-cli.exe"
            | "mcp_agent_mail_cli.exe"
    )
}

#[cfg(target_os = "linux")]
fn pid_command_line(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let segments: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|segment| !segment.is_empty())
        .map(|segment| String::from_utf8_lossy(segment).into_owned())
        .collect();
    (!segments.is_empty()).then(|| segments.join(" "))
}

#[cfg(any(test, not(target_os = "linux")))]
fn parse_ps_output_value(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(not(target_os = "linux"))]
fn ps_output_value(pid: u32, column: &str) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", column])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_ps_output_value(&output.stdout)
}

#[cfg(not(target_os = "linux"))]
fn pid_command_line(pid: u32) -> Option<String> {
    ps_output_value(pid, "command=")
}

#[cfg(target_os = "linux")]
fn pid_executable_basename(pid: u32) -> Option<String> {
    let actual_path = pid_executable_path(pid)?;
    actual_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

#[cfg(not(target_os = "linux"))]
fn pid_executable_basename(pid: u32) -> Option<String> {
    ps_output_value(pid, "comm=")
}

#[cfg(target_os = "linux")]
fn pid_executable_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

// ──────────────────────────────────────────────────────────────────────
// Probe result types
// ──────────────────────────────────────────────────────────────────────

/// Outcome of a single startup probe.
#[derive(Debug, Clone)]
pub enum ProbeResult {
    /// Probe passed.
    Ok { name: &'static str },
    /// Probe failed with remediation guidance.
    Fail(ProbeFailure),
}

/// Details of a failed probe.
#[derive(Debug, Clone)]
pub struct ProbeFailure {
    /// Short probe identifier (e.g., "port", "database", "storage").
    pub name: &'static str,
    /// One-line problem description.
    pub problem: String,
    /// Actionable remediation steps.
    pub fix: String,
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] Problem: {}\n        Fix: {}",
            self.name, self.problem, self.fix
        )
    }
}

/// Aggregate result of all startup probes.
#[derive(Debug)]
pub struct StartupReport {
    pub results: Vec<ProbeResult>,
}

const STARTUP_PRIMARY_FAILURE_PRIORITY: &[&str] = &[
    "database",
    "db-lock",
    "storage",
    "integrity",
    "port",
    "auth",
    "http-path",
];

fn startup_failure_priority(name: &str) -> usize {
    STARTUP_PRIMARY_FAILURE_PRIORITY
        .iter()
        .position(|candidate| *candidate == name)
        .unwrap_or(STARTUP_PRIMARY_FAILURE_PRIORITY.len())
}

impl StartupReport {
    /// Returns all failures.
    #[must_use]
    pub fn failures(&self) -> Vec<&ProbeFailure> {
        self.results
            .iter()
            .filter_map(|r| match r {
                ProbeResult::Fail(f) => Some(f),
                ProbeResult::Ok { .. } => None,
            })
            .collect()
    }

    /// Whether all probes passed.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.failures().is_empty()
    }

    /// Returns the failure that best explains why startup is blocked.
    #[must_use]
    pub fn primary_failure(&self) -> Option<&ProbeFailure> {
        self.failures()
            .into_iter()
            .min_by_key(|failure| startup_failure_priority(failure.name))
    }

    /// Format a human-readable error block for terminal output.
    ///
    /// Rendering must not open the process default mailbox. Only a probe
    /// that actually attempted recovery can supply recovery diagnostics.
    #[must_use]
    pub fn format_errors(&self) -> String {
        use fmt::Write;
        let failures = self.failures();
        let Some(primary) = self.primary_failure() else {
            return String::new();
        };
        let secondary: Vec<_> = failures
            .into_iter()
            .filter(|failure| !std::ptr::eq(*failure, primary))
            .collect();
        let mut out = String::new();
        out.push_str("\n  Startup probe summary:\n\n");
        let _ = writeln!(
            out,
            "  Primary issue: [{}] {}",
            primary.name, primary.problem
        );
        let _ = writeln!(out, "  Next action: {}", primary.fix);
        if !secondary.is_empty() {
            let _ = writeln!(
                out,
                "\n  Secondary findings: {} additional failing probe(s).",
                secondary.len()
            );
            for (i, fail) in secondary.iter().enumerate() {
                let _ = writeln!(out, "  {}. [{}] {}", i + 1, fail.name, fail.problem);
                let _ = writeln!(out, "     Next action: {}", fail.fix);
            }
        }

        out
    }
}

/// Threshold (seconds) beyond which a held recovery lock is considered stalled
/// for the purpose of startup error context.
const STARTUP_RECOVERY_STALL_THRESHOLD_SECS: u64 = 300; // 5 minutes

fn recovery_failure(config: &Config, problem: String, guidance: &str) -> ProbeResult {
    let mut fix = guidance.to_owned();
    if let Some(context) = format_recovery_context(config) {
        fix.push_str(&context);
    }
    ProbeResult::Fail(ProbeFailure {
        name: "integrity",
        problem,
        fix,
    })
}

/// Build the recovery-context section appended to startup errors.
///
/// Inspects the recovery lock, ownership, durability state, admission
/// controller, and deferred-write backlog to surface:
/// - Active recovery mode and phase
/// - Current lock owner / competing PIDs
/// - Elapsed time since recovery started
/// - Stall detection and reason
/// - Deferred-write backlog summary
/// - Next recommended action
/// - Most recent forensic bundle path (if any)
fn format_recovery_context(config: &Config) -> Option<String> {
    use fmt::Write;
    use mcp_agent_mail_db::mailbox_verdict::{
        DurabilityState, VerdictOptions, compute_mailbox_verdict,
    };
    use mcp_agent_mail_db::pool::{
        MailboxOwnershipDisposition, inspect_mailbox_ownership, inspect_mailbox_recovery_lock,
        resolve_mailbox_sqlite_path,
    };

    let resolved = resolve_mailbox_sqlite_path(&config.database_url).ok()?;
    let db_path = PathBuf::from(&resolved.canonical_path);
    let storage_root = &config.storage_root;

    // No directory, no mailbox: nothing is in recovery. The primary issue
    // already names the missing path; "corrupt, run doctor repair" would
    // send the operator the wrong way.
    if db_path.parent().is_some_and(|parent| !parent.exists()) {
        return None;
    }

    let recovery_lock = inspect_mailbox_recovery_lock(&db_path);
    let ownership = inspect_mailbox_ownership(&db_path, storage_root.as_path());

    let verdict = compute_mailbox_verdict(
        &config.database_url,
        storage_root.as_path(),
        &VerdictOptions {
            skip_integrity_check: true,
            ..VerdictOptions::default()
        },
    );
    let durability = DurabilityState::from_mailbox_state(verdict.state);

    // Only emit context when something is wrong.
    if durability == DurabilityState::Healthy && !recovery_lock.active {
        return None;
    }

    let mut out = String::new();
    out.push_str("\n  Recovery context:\n");
    let _ = writeln!(out, "    Mode:   {durability}");

    // Phase descriptor.
    let phase = if recovery_lock.active {
        "lock_held"
    } else if recovery_lock.exists {
        "lock_stale"
    } else {
        match durability {
            DurabilityState::Corrupt => "corrupt_no_lock",
            _ => "degraded_no_lock",
        }
    };
    let _ = writeln!(out, "    Phase:  {phase}");

    let owner_desc = match ownership.disposition {
        MailboxOwnershipDisposition::Unowned => "none".to_string(),
        MailboxOwnershipDisposition::ActiveOtherOwner => ownership.processes.first().map_or_else(
            || "active (unknown pid)".to_string(),
            |proc| format!("pid {} (active)", proc.pid),
        ),
        MailboxOwnershipDisposition::StaleLiveProcess => ownership.processes.first().map_or_else(
            || "stale (unknown pid)".to_string(),
            |proc| format!("pid {} (stale)", proc.pid),
        ),
        MailboxOwnershipDisposition::DeletedExecutable => ownership.processes.first().map_or_else(
            || "deleted executable".to_string(),
            |proc| format!("pid {} (deleted executable)", proc.pid),
        ),
        MailboxOwnershipDisposition::SplitBrain => format!(
            "split-brain ({} competing pids)",
            ownership.competing_pids.len()
        ),
    };
    let _ = writeln!(out, "    Owner:  {owner_desc}");

    if recovery_lock.active {
        let lock_holder = recovery_lock
            .pid
            .map_or("unknown".to_string(), |pid| format!("pid {pid}"));
        let _ = writeln!(out, "    Lock:   recovery lock held by {lock_holder}");
    }

    // ── Elapsed time since recovery lock created ─────────────────────────
    let lock_path = PathBuf::from(&recovery_lock.lock_path);
    let elapsed_secs = if lock_path.exists() {
        std::fs::metadata(&lock_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mtime| {
                std::time::SystemTime::now()
                    .duration_since(mtime)
                    .ok()
                    .map(|d| d.as_secs())
            })
    } else {
        None
    };
    if let Some(age) = elapsed_secs {
        let _ = writeln!(out, "    Elapsed: {}", format_recovery_elapsed(age));
    }

    // ── Stall detection ──────────────────────────────────────────────────
    let adm = mcp_agent_mail_db::recovery_admission().status();
    let dw_status = mcp_agent_mail_db::deferred_write_queue().status();
    let mut stall_reasons: Vec<&str> = Vec::new();

    if recovery_lock.active {
        if let Some(age) = elapsed_secs {
            if age >= STARTUP_RECOVERY_STALL_THRESHOLD_SECS {
                stall_reasons.push("lock held beyond stall threshold");
            }
        }
    }
    if adm.suppressed {
        stall_reasons.push("admission suppressed after repeated failures");
    }
    if matches!(
        dw_status.pressure,
        mcp_agent_mail_db::BacklogPressure::HardStop
    ) {
        stall_reasons.push("deferred-write queue at hard-stop");
    }
    if recovery_lock.exists && !recovery_lock.active && durability != DurabilityState::Healthy {
        stall_reasons.push("stale recovery lock from dead process");
    }

    if !stall_reasons.is_empty() {
        let _ = writeln!(out, "    Stall:  YES ({})", stall_reasons.join("; "));
    } else if recovery_lock.active {
        let _ = writeln!(out, "    Stall:  no (still within budget)");
    }

    // ── Deferred-write backlog ───────────────────────────────────────────
    if dw_status.active || dw_status.sealed || dw_status.queued > 0 {
        let pressure_label = match dw_status.pressure {
            mcp_agent_mail_db::BacklogPressure::Normal => "normal",
            mcp_agent_mail_db::BacklogPressure::Elevated => "elevated",
            mcp_agent_mail_db::BacklogPressure::Critical => "critical",
            mcp_agent_mail_db::BacklogPressure::HardStop => "hard_stop",
        };
        let _ = writeln!(
            out,
            "    Backlog: {}/{} writes queued, oldest {}s, pressure={pressure_label}",
            dw_status.queued, dw_status.capacity, dw_status.oldest_age_secs,
        );
    }

    // ── Admission controller ─────────────────────────────────────────────
    if adm.consecutive_failures > 0 || adm.suppressed {
        let _ = writeln!(
            out,
            "    Admission: {} consecutive failures, {} attempts in window{}",
            adm.consecutive_failures,
            adm.attempts_in_window,
            if adm.suppressed { ", SUPPRESSED" } else { "" },
        );
    }

    // ── Next action (enriched with stall context) ────────────────────────
    let stalled = !stall_reasons.is_empty();
    let has_owner = ownership.disposition != MailboxOwnershipDisposition::Unowned;
    let next_action = if recovery_lock.active || has_owner {
        "Inspect `am doctor locks` and wait for the owner to finish before making changes."
    } else if recovery_lock.exists {
        "Inspect the stale recovery lock with `am doctor locks`."
    } else if adm.suppressed {
        "Recovery paused after repeated failures. Inspect `am doctor check --json`."
    } else if stalled {
        "Recovery appears stalled. Inspect `am doctor locks` and the recovery logs."
    } else {
        match durability {
            DurabilityState::Healthy => "No action required",
            DurabilityState::DegradedReadOnly => {
                "Inspect `am doctor check --json` before making changes."
            }
            DurabilityState::Recovering => "Wait for recovery to finish or investigate the stall.",
            DurabilityState::Corrupt => {
                "Preserve the database family and archive. Inspect `am doctor check --json`."
            }
        }
    };
    let _ = writeln!(out, "    Action: {next_action}");

    // Find latest forensic bundle.
    let forensics_dir = if storage_root.is_dir() {
        storage_root.join("doctor").join("forensics")
    } else {
        db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("doctor")
            .join("forensics")
    };
    if forensics_dir.is_dir() {
        if let Some(bundle) = find_latest_bundle_in(&forensics_dir) {
            let _ = writeln!(out, "    Bundle: {}", bundle.display());
        }
    }

    Some(out)
}

/// Format elapsed recovery time as a compact human-readable string.
fn format_recovery_elapsed(total_secs: u64) -> String {
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let m = total_secs / 60;
        let s = total_secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else {
        let h = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        format!("{h}h {m}m")
    }
}

/// Scan a forensics root for the most recently modified bundle directory.
fn find_latest_bundle_in(forensics_dir: &std::path::Path) -> Option<PathBuf> {
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;
    let families = std::fs::read_dir(forensics_dir).ok()?;
    for family_entry in families.flatten() {
        let family_path = family_entry.path();
        if !family_path.is_dir() {
            continue;
        }
        let Ok(bundles) = std::fs::read_dir(&family_path) else {
            continue;
        };
        for bundle_entry in bundles.flatten() {
            let bundle_path = bundle_entry.path();
            if !bundle_path.is_dir() {
                continue;
            }
            let mtime = bundle_entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if latest.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
                latest = Some((mtime, bundle_path));
            }
        }
    }
    latest.map(|(_, path)| path)
}

// ──────────────────────────────────────────────────────────────────────
// Individual probes
// ──────────────────────────────────────────────────────────────────────

/// Check that the HTTP path starts with `/` and ends with `/`.
fn probe_http_path(config: &Config) -> ProbeResult {
    let path = &config.http_path;
    if path.is_empty() || !path.starts_with('/') {
        return ProbeResult::Fail(ProbeFailure {
            name: "http-path",
            problem: format!("HTTP path {path:?} must start with '/'"),
            fix: "Set HTTP_PATH to a value like '/mcp/' or '/api/'".into(),
        });
    }
    if !path.ends_with('/') {
        return ProbeResult::Fail(ProbeFailure {
            name: "http-path",
            problem: format!("HTTP path {path:?} should end with '/'"),
            fix: format!("Set HTTP_PATH=\"{path}/\" (append trailing slash)"),
        });
    }
    ProbeResult::Ok { name: "http-path" }
}

/// Check that the configured port is available for binding.
///
/// Uses cross-platform port detection via the configured MCP endpoint:
/// - If the port is free, the probe passes.
/// - If an Agent Mail server is already running, the probe fails with reuse guidance.
/// - If another process is using the port, the probe fails with guidance.
fn probe_port(config: &Config) -> ProbeResult {
    match check_port_status_at_mcp_path(&config.http_host, config.http_port, &config.http_path) {
        PortStatus::Free => ProbeResult::Ok { name: "port" },

        PortStatus::AgentMailServer => ProbeResult::Fail(ProbeFailure {
            name: "port",
            problem: format!(
                "An Agent Mail server is already running on {}:{}",
                config.http_host, config.http_port
            ),
            fix: "Reuse the running server (for CLI: use --reuse-running), stop the existing server, or choose a different HTTP_PORT".into(),
        }),

        PortStatus::OtherProcess { description } => ProbeResult::Fail(ProbeFailure {
            name: "port",
            problem: format!(
                "Port {} is already in use on {} by another process. {}",
                config.http_port, config.http_host, description
            ),
            fix: format!(
                "Stop the other process using port {}, or set HTTP_PORT to a different port",
                config.http_port
            ),
        }),

        PortStatus::Error { kind, message } => {
            let (problem, fix) = match kind {
                std::io::ErrorKind::PermissionDenied => (
                    format!(
                        "Permission denied binding to {}:{}",
                        config.http_host, config.http_port
                    ),
                    if config.http_port < 1024 {
                        format!(
                            "Ports below 1024 require elevated privileges. Use HTTP_PORT={} or higher",
                            1024
                        )
                    } else {
                        "Check your firewall or OS security settings".into()
                    },
                ),
                std::io::ErrorKind::AddrNotAvailable => (
                    format!(
                        "Address {}:{} is not available",
                        config.http_host, config.http_port
                    ),
                    format!(
                        "The host {:?} may not be a valid local address. Try HTTP_HOST=127.0.0.1 or HTTP_HOST=0.0.0.0",
                        config.http_host
                    ),
                ),
                _ => (
                    format!(
                        "Cannot bind to {}:{}: {}",
                        config.http_host, config.http_port, message
                    ),
                    "Check network configuration and try a different port/host".into(),
                ),
            };
            ProbeResult::Fail(ProbeFailure {
                name: "port",
                problem,
                fix,
            })
        }
    }
}

fn path_is_real_directory(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn validate_real_existing_directory(path: &std::path::Path, label: &str) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        use std::path::Component;

        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "refusing to traverse {label} with parent traversal: {}",
                    path.display()
                ));
            }
            Component::Normal(segment) => {
                current.push(segment);
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.file_type().is_dir() => {}
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if !is_trusted_platform_directory_alias(&current) {
                            return Err(format!(
                                "{label} {} must not be a symlink",
                                current.display()
                            ));
                        }
                    }
                    Ok(_) => {
                        return Err(format!(
                            "{label} {} exists but is not a directory",
                            current.display()
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Err(format!("{label} {} does not exist", current.display()));
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
        }
    }
    Ok(())
}

fn validate_real_file_target_path(path: &std::path::Path, label: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        validate_real_existing_directory(parent, &format!("{label} parent"))?;
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("{label} {} must not be a symlink", path.display()))
        }
        Ok(_) => Err(format!(
            "{label} {} exists but is not a file",
            path.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn ensure_real_directory_tree(path: &std::path::Path, label: &str) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        use std::path::Component;

        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "refusing to traverse {label} with parent traversal: {}",
                    path.display()
                ));
            }
            Component::Normal(segment) => {
                current.push(segment);
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.file_type().is_dir() => {}
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if !is_trusted_platform_directory_alias(&current) {
                            return Err(format!(
                                "{label} {} must not be a symlink",
                                current.display()
                            ));
                        }
                    }
                    Ok(_) => {
                        return Err(format!(
                            "{label} {} exists but is not a directory",
                            current.display()
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&current).map_err(|create_err| {
                            format!("cannot create {label} {}: {create_err}", current.display())
                        })?;
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
        }
    }
    Ok(())
}

/// Check that the storage root directory exists (or can be created) and is writable.
fn probe_storage_root(config: &Config) -> ProbeResult {
    let root = &config.storage_root;

    if let Err(problem) = ensure_real_directory_tree(root, "storage directory") {
        return ProbeResult::Fail(ProbeFailure {
            name: "storage",
            problem,
            fix: format!(
                "Use a real, non-symlinked directory for STORAGE_ROOT: {}",
                root.display()
            ),
        });
    }

    // A privileged supervisor may be able to write through an explicitly
    // read-only directory. Respect the operator's mode before probing it.
    #[cfg(unix)]
    if root
        .symlink_metadata()
        .is_ok_and(|meta| meta.permissions().readonly())
    {
        return ProbeResult::Fail(ProbeFailure {
            name: "storage",
            problem: format!("Storage directory {} is read-only", root.display()),
            fix: "Select a writable STORAGE_ROOT or review its permissions.".into(),
        });
    }

    // Check writability via a unique, create_new probe to avoid clobbering files.
    let probe_nonce = std::time::SystemTime::now() // ubs:ignore -- Nonsecret filename; create_new below refuses collisions.
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe_path = root.join(format!(
        ".am_startup_probe-{}-{probe_nonce}",
        std::process::id()
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe_path)
    {
        Ok(mut file) => {
            if let Err(e) = file.write_all(b"ok") {
                drop(file);
                let _ = std::fs::remove_file(&probe_path);
                return ProbeResult::Fail(ProbeFailure {
                    name: "storage",
                    problem: format!("Storage directory {} is not writable: {e}", root.display()),
                    fix: format!("Check permissions: chmod u+w {}", root.display()),
                });
            }
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            ProbeResult::Ok { name: "storage" }
        }
        Err(e) => ProbeResult::Fail(ProbeFailure {
            name: "storage",
            problem: format!("Storage directory {} is not writable: {e}", root.display()),
            fix: format!("Check permissions: chmod u+w {}", root.display()),
        }),
    }
}

/// Check that the database URL is plausible and the database is reachable.
fn probe_database(config: &Config) -> ProbeResult {
    let url = &config.database_url;

    // Basic URL format check
    if url.is_empty() {
        return ProbeResult::Fail(ProbeFailure {
            name: "database",
            problem: "DATABASE_URL is empty".into(),
            fix: "Set DATABASE_URL to a SQLite path like 'sqlite:///./storage.sqlite3'".into(),
        });
    }

    // For SQLite URLs, check parent directory exists.
    if url.starts_with("sqlite://") || url.starts_with("sqlite+aiosqlite://") {
        if is_sqlite_memory_database_url(url) {
            return ProbeResult::Ok { name: "database" };
        }
        let Some(path) = resolve_server_database_url_sqlite_path(url) else {
            return ProbeResult::Fail(ProbeFailure {
                name: "database",
                problem: format!("Invalid SQLite database URL: {url}"),
                fix: "Use a valid SQLite URL like 'sqlite:///./storage.sqlite3'".into(),
            });
        };
        if let Err(problem) = validate_real_file_target_path(&path, "database path") {
            return ProbeResult::Fail(ProbeFailure {
                name: "database",
                problem,
                fix: format!(
                    "Use a real, non-symlinked database path for {}",
                    path.display()
                ),
            });
        }
    }

    ProbeResult::Ok { name: "database" }
}

/// Run `PRAGMA quick_check` on the database to detect corruption.
///
/// When corruption is detected, attempts automatic recovery:
///
/// 1. Restore from a healthy exact `.bak` or published
///    `.bak.YYYYMMDD_HHMMSS[-NN]` file. Historical `.backup-*` generations
///    and `.recovery` WAL families are excluded until recovery can settle and
///    stage an unambiguous complete family.
/// 2. When an authoritative archive exists, reconstruct only if readable
///    salvage preserves database-only coordination state. Archive-only
///    candidates require an explicit operator decision before promotion.
/// 3. Without durable archive state, use the non-archive recovery policy.
///
/// Startup only fails if recovery itself fails. Successful recovery
/// logs a warning and allows startup to continue.
///
/// Skipped when `INTEGRITY_CHECK_ON_STARTUP=false` or for in-memory databases.
#[allow(dead_code)]
/// Run the startup integrity probe for `config`'s database. Public so the
/// legacy-import regression can run it from a fresh process against a
/// freshly imported target (GH#268).
pub fn probe_integrity(config: &Config) -> ProbeResult {
    probe_integrity_with_cancellation(config, &mut || false)
}

fn probe_integrity_with_cancellation(
    config: &Config,
    cancelled: &mut impl FnMut() -> bool,
) -> ProbeResult {
    #[cfg(test)]
    record_startup_work(0);
    if !config.integrity_check_on_startup {
        return ProbeResult::Ok { name: "integrity" };
    }

    if is_sqlite_memory_database_url(&config.database_url) {
        return ProbeResult::Ok { name: "integrity" };
    }

    let resolved_db_path = resolve_server_database_url_sqlite_path(&config.database_url);
    if let Some(path) = resolved_db_path.as_ref() {
        if let Err(problem) = validate_real_file_target_path(path, "database path") {
            return ProbeResult::Fail(ProbeFailure {
                name: "integrity",
                problem,
                fix: format!(
                    "Use a real, non-symlinked database path for {}",
                    path.display()
                ),
            });
        }
    }

    let _integrity_activity_lock = match wait_for_mailbox_activity_lock(
        "integrity probe",
        || {
            acquire_mailbox_activity_lock_for_database_url(
                &config.database_url,
                MailboxActivityLockMode::Exclusive,
            )
        },
        cancelled,
    ) {
        Ok(lock) => lock,
        Err(error) => {
            return ProbeResult::Fail(ProbeFailure {
                name: "integrity",
                problem: format!(
                    "Failed to acquire mailbox activity lock for integrity probe: {error}"
                ),
                fix: "Check DATABASE_URL, the activity-lock path, and filesystem permissions."
                    .into(),
            });
        }
    };

    // A legitimate writer may have created or restored the primary while we
    // waited. Only the state observed under the activity lock can authorize
    // missing-primary recovery.
    let database_file_missing = resolved_db_path.as_ref().is_some_and(|path| !path.exists());

    // Fresh installs need no integrity/recovery work. Check this under the lock
    // too: a direct CLI initializer may have created the mailbox during the wait.
    if database_file_missing && !path_is_real_directory(&config.storage_root.join("projects")) {
        return ProbeResult::Ok { name: "integrity" };
    }

    // `run_startup_integrity_check` owns recovery for a database it can open,
    // but deliberately reports a missing primary as `IntegrityCorruption` so
    // its caller can decide whether durable archive state should be rebuilt.
    // Preserve that one caller-owned recovery before constructing the probe
    // pool; every error returned by the integrity check below is terminal and
    // must not trigger another attempt.
    if database_file_missing {
        tracing::warn!(
            database_url = %config.database_url,
            "startup integrity probe found a missing SQLite primary with archive state; attempting one admitted recovery"
        );
        return attempt_probe_recovery(config);
    }

    let pool_config = DbPoolConfig {
        database_url: config.database_url.clone(),
        storage_root: Some(config.storage_root.clone()),
        min_connections: 1,
        max_connections: 1,
        run_migrations: false,
        warmup_connections: 0,
        ..DbPoolConfig::default()
    };

    let pool = match mcp_agent_mail_db::DbPool::new(&pool_config) {
        Ok(p) => p,
        Err(e) => {
            let err_str = e.to_string();
            // `DbPool::new` is deliberately lazy: it validates configuration
            // and constructs the in-memory pool, but it does not open SQLite.
            // Live lock, WAL, and corruption failures therefore cannot occur
            // here. They are classified by `run_startup_integrity_check`,
            // whose single recovery path owns durable admission and retry.
            return ProbeResult::Fail(ProbeFailure {
                name: "integrity",
                problem: format!(
                    "Integrity probe could not initialize the mailbox pool for {}: {}",
                    pool_config.database_url,
                    classify_integrity_open_root_cause(&err_str)
                ),
                fix: "Check DATABASE_URL, filesystem permissions, and parent-directory existence before retrying. Set `INTEGRITY_CHECK_ON_STARTUP=false` only if you intentionally want to skip startup integrity probing."
                    .into(),
            });
        }
    };

    match pool.run_startup_integrity_check() {
        Ok(_) => {
            #[cfg(test)]
            record_startup_work(1);
            // A database that lost its newest commits still opens cleanly and
            // keeps its generation, so it would issue reservation ids again
            // that the archive holds for other reservations. Every such
            // reservation fails to publish, and its release then blocks all
            // sends (GH#441). As below, a failure here does not stop startup.
            match pool.advance_reservation_id_floor_from_archive() {
                Ok(Some(new_floor)) => tracing::warn!(
                    new_floor,
                    "startup: advanced the reservation id allocator past the archive (GH#441)"
                ),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    error = %error,
                    "startup: reservation id floor check failed; continuing without advance (GH#441)"
                ),
            }
            // The admitted integrity check above has already proved the
            // database. Only archive drift is needed here: the full mailbox
            // verdict repeats size-proportional database sanity probes,
            // discovers owners and writes an archive writability probe whose
            // results this recovery decision never consumes.
            let archive = pool.check_startup_archive();
            if let Ok((drift, _)) = &archive
                && drift.state == mcp_agent_mail_db::MailboxArchiveDriftState::ArchiveAhead
            {
                tracing::warn!(
                    detail = %drift.detail,
                    "startup integrity probe found archive-backed state ahead of healthy sqlite; attempting archive reconciliation (not confirmed corruption)"
                );
                return attempt_probe_recovery(config);
            }
            // mcp_agent_mail#160 belt-and-suspenders: even when archive
            // drift didn't trip the recovery path, make sure the messages
            // ID allocator is at or ahead of the archive's max so no
            // INSERT can re-use an id the archive already considers
            // canonical. Failures here are logged but non-fatal — the
            // alternative (refusing to start) would be worse than the
            // worst case we're guarding against (duplicate-id allocation,
            // which already produces a yellow doctor signal).
            #[cfg(test)]
            record_startup_work(2);
            match archive.map(|(_, floor)| floor) {
                Ok(Some(new_floor)) => {
                    tracing::warn!(
                        new_floor,
                        "startup: advanced messages id allocator floor to match archive (mcp_agent_mail#160)"
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "startup: id-floor advance check failed; continuing without advance (mcp_agent_mail#160)"
                    );
                }
            }
            ProbeResult::Ok { name: "integrity" }
        }
        Err(e) => {
            let err_str = e.to_string();

            if let Some(diagnosis) = diagnose_unopenable_namespace_sidecar(config, &err_str) {
                return diagnosis;
            }
            if mcp_agent_mail_db::is_lock_error(&err_str) {
                return integrity_busy_probe_failure(config, &err_str);
            }

            // `DbPool::run_startup_integrity_check` owns the complete
            // integrity recovery attempt, including post-recovery reopen and
            // verification. An error here is therefore terminal evidence from
            // that attempt. Calling `attempt_probe_recovery` again would start
            // a second recovery against the same generation, double-account
            // its failure, and potentially trip the durable breaker during a
            // single startup probe.
            let db_target = resolve_server_database_url_sqlite_path(&config.database_url)
                .map_or_else(
                    || config.database_url.clone(),
                    |path| path.display().to_string(),
                );
            tracing::warn!(
                error = %err_str,
                database = %db_target,
                "database-owned startup integrity recovery failed; refusing a second recovery attempt"
            );
            recovery_failure(
                config,
                format!(
                    "Startup integrity recovery failed for {db_target}: {}",
                    classify_recovery_failure_root_cause(&err_str)
                ),
                "Preserve the complete database family and archive. Inspect `am doctor check --json` and `am doctor reconstruct --dry-run --json` before rebuilding. If reconstruction reports unavailable read/ack, contact, or delivery-cursor state, restore a verified backup. Only an operator can explicitly accept those losses.",
            )
        }
    }
}

fn compact_probe_detail(detail: &str) -> String {
    let compact = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "unspecified error".to_string()
    } else {
        compact
    }
}

fn classify_integrity_busy_root_cause(detail: &str) -> String {
    let compact = compact_probe_detail(detail);
    let lower = compact.to_ascii_lowercase();

    if lower.contains("mailbox activity lock is busy") {
        format!(
            "mailbox activity lock is already held by another Agent Mail runtime or mutating `am doctor` command ({compact})"
        )
    } else if lower.contains("database is locked")
        || lower.contains("database is busy")
        || lower.contains("resource temporarily unavailable")
        || lower.contains("busy timeout")
    {
        format!(
            "SQLite reports a concurrent writer, recovery owner, or file lock on the mailbox ({compact})"
        )
    } else {
        format!("mailbox is busy and could not be probed safely ({compact})")
    }
}

fn classify_integrity_open_root_cause(detail: &str) -> String {
    let compact = compact_probe_detail(detail);
    let lower = compact.to_ascii_lowercase();

    if lower.contains("permission denied") {
        format!("filesystem permissions blocked opening the SQLite mailbox ({compact})")
    } else if lower.contains("no such file or directory") {
        format!("the SQLite path or its parent directory does not exist ({compact})")
    } else if lower.contains("read-only") || lower.contains("readonly") {
        format!(
            "the SQLite mailbox is read-only but startup needs write-capable access ({compact})"
        )
    } else {
        format!(
            "pool initialization failed before the integrity probe could inspect the mailbox ({compact})"
        )
    }
}

fn classify_recovery_failure_root_cause(detail: &str) -> String {
    let compact = compact_probe_detail(detail);
    let lower = compact.to_ascii_lowercase();

    if lower.contains("archive reconciliation failed on healthy primary") {
        format!(
            "archive reconciliation failed while the primary database was healthy; automatic reconstruction was not attempted ({compact})"
        )
    } else if lower.contains("mailbox mutation refused")
        || lower.contains("wait for the active owner to finish")
        || lower.contains("supervised restart or operator intervention")
    {
        format!(
            "another process still owns the mailbox, so automatic recovery refused to compete ({compact})"
        )
    } else if lower.contains("quarantined recovery artifact") {
        format!(
            "quarantined recovery artifacts already exist and automatic recovery stopped to preserve evidence ({compact})"
        )
    } else if lower.contains("unhealthy sqlite candidate")
        || lower.contains("candidate activation failed")
    {
        format!(
            "automatic recovery built a replacement SQLite candidate that failed validation ({compact})"
        )
    } else if lower.contains("failed to quarantine") || lower.contains("rollback") {
        format!(
            "automatic recovery could not safely quarantine or roll back mailbox artifacts ({compact})"
        )
    } else if lower.contains("refusing blank reinitialization")
        || lower.contains("refusing archive salvage reconstruction")
    {
        format!(
            "automatic recovery failed closed to avoid data loss while durable artifacts still exist ({compact})"
        )
    } else {
        format!("automatic recovery did not produce a safe validated mailbox candidate ({compact})")
    }
}

/// GH#268: FrankenSQLite reports a namespace sidecar it cannot open as
/// `unable to open database file: '<db>-fsqlite-ns-gate'`, and the shared
/// error classifier files that message under busy/retryable. A sidecar this
/// process cannot open for a filesystem reason is not a busy mailbox: report
/// the OS error, the directory ownership, and the process identity so the
/// operator can fix the environment, and keep the probe out of both the
/// "wait for the owner" advice and any recovery path.
fn diagnose_unopenable_namespace_sidecar(config: &Config, detail: &str) -> Option<ProbeResult> {
    if !detail
        .to_ascii_lowercase()
        .contains("unable to open database")
    {
        return None;
    }
    let sidecar =
        quoted_path_in_message(detail).filter(|path| is_franken_namespace_sidecar_name(path))?;
    let db_target = resolve_server_database_url_sqlite_path(&config.database_url).map_or_else(
        || config.database_url.clone(),
        |path| path.display().to_string(),
    );
    let context = namespace_sidecar_environment_summary(&sidecar);
    let (problem, fix) = match namespace_sidecar_access_probe(&sidecar) {
        Err(reason) => (
            format!(
                "FrankenSQLite cannot open its namespace sidecar {} for {db_target}: {reason}. \
                 The mailbox is not busy; this is a filesystem access problem ({context}). \
                 No recovery was attempted.",
                sidecar.display()
            ),
            "Make the mailbox directory and its storage.sqlite3-fsqlite-ns-* sidecars readable and writable by the user running the server (chown/chmod, or the pod's runAsUser/fsGroup), keep the volume mounted read-write, then restart. Nothing needs repair.".to_string(),
        ),
        Ok(()) => (
            format!(
                "FrankenSQLite could not open its namespace sidecar {} for {db_target} although this process can open it ({context}). \
                 The engine refused a sidecar it did not create, most likely one left by a different user or an aborted run. \
                 No recovery was attempted.",
                sidecar.display()
            ),
            "Confirm no Agent Mail process owns the mailbox (`am doctor locks`), then remove the stale storage.sqlite3-fsqlite-ns-gate and storage.sqlite3-fsqlite-ns-use pair (or chown them to the server user) and restart.".to_string(),
        ),
    };
    Some(ProbeResult::Fail(ProbeFailure {
        name: "integrity",
        problem,
        fix,
    }))
}

fn quoted_path_in_message(message: &str) -> Option<PathBuf> {
    let start = message.find('\'')? + 1;
    let rest = &message[start..];
    let end = rest.find('\'')?;
    let quoted = rest[..end].trim();
    (!quoted.is_empty()).then(|| PathBuf::from(quoted))
}

fn is_franken_namespace_sidecar_name(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with("-fsqlite-ns-gate") || name.ends_with("-fsqlite-ns-use"))
}

/// Try what the engine tries: open the sidecar read-write, or, when it does
/// not exist yet, create a file in its directory. Returns the OS error text.
fn namespace_sidecar_access_probe(sidecar: &std::path::Path) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(sidecar)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(parent) = sidecar.parent() else {
                return Err("the sidecar path has no parent directory".to_string());
            };
            let probe = parent.join(format!(".am-access-probe-{}", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
            {
                Ok(_) => {
                    let _ = std::fs::remove_file(&probe);
                    Ok(())
                }
                Err(error) => Err(format!(
                    "the sidecar does not exist and a new file cannot be created in {}: {error}",
                    parent.display()
                )),
            }
        }
        Err(error) => Err(format!("open read-write failed: {error}")),
    }
}

/// Ownership and mode of the sidecar (if present) and its directory, plus the
/// identity of this process, in one line for the operator.
fn namespace_sidecar_environment_summary(sidecar: &std::path::Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let describe = |path: &std::path::Path| -> String {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) => format!(
                    "{} mode {:o} uid {} gid {}",
                    path.display(),
                    metadata.mode() & 0o7777,
                    metadata.uid(),
                    metadata.gid()
                ),
                Err(error) => format!("{} {error}", path.display()),
            }
        };
        let mut parts = vec![describe(sidecar)];
        if let Some(parent) = sidecar.parent() {
            parts.push(describe(parent));
        }
        parts.push(format!("process {}", current_process_identity()));
        parts.join("; ")
    }
    #[cfg(not(unix))]
    {
        format!("{}; process pid {}", sidecar.display(), std::process::id())
    }
}

#[cfg(target_os = "linux")]
fn current_process_identity() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(|rest| rest.split_whitespace().next().unwrap_or("?").to_string())
            .unwrap_or_else(|| "?".to_string())
    };
    format!(
        "pid {} uid {} gid {}",
        std::process::id(),
        field("Uid:"),
        field("Gid:")
    )
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_process_identity() -> String {
    format!("pid {}", std::process::id())
}

fn integrity_busy_probe_failure(config: &Config, detail: &str) -> ProbeResult {
    let db_target = resolve_server_database_url_sqlite_path(&config.database_url).map_or_else(
        || config.database_url.clone(),
        |path| path.display().to_string(),
    );
    ProbeResult::Fail(ProbeFailure {
        name: "integrity",
        problem: format!(
            "Integrity probe blocked for {db_target}: {}",
            classify_integrity_busy_root_cause(detail)
        ),
        fix: "Wait for the current mailbox owner to finish, or stop the conflicting `am`, `mcp-agent-mail`, or mutating `am doctor` process and retry."
            .into(),
    })
}

/// Wait for startup admission without turning legitimate mailbox activity into
/// a supervisor restart loop (GH#403). Ordinary CLI lock acquisitions remain
/// nonblocking. Only contention is retryable; filesystem/configuration errors
/// must still fail promptly.
///
/// This runs before the standalone server installs its signal handlers, so
/// SIGINT/SIGTERM retain their normal termination behavior during the wait.
/// Refresh Type=notify's startup deadline without ever claiming readiness.
/// Embedded callers supply their cancellation authority; the bounded sleep
/// keeps shutdown responsive without installing process-global signal handlers.
pub(crate) fn wait_for_mailbox_activity_lock<T>(
    phase: &'static str,
    mut acquire: impl FnMut() -> std::io::Result<T>,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<T> {
    const MAX_BACKOFF: Duration = Duration::from_secs(1);
    const STATUS_INTERVAL: Duration = Duration::from_secs(5);

    let started = std::time::Instant::now();
    let mut backoff = Duration::from_millis(150);
    let mut next_status = Duration::ZERO;
    let mut waited = false;
    loop {
        if cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                format!("server startup cancelled while waiting for {phase}"),
            ));
        }
        match acquire() {
            Ok(lock) => {
                if waited {
                    tracing::info!(
                        target: "mcp_agent_mail_server::startup",
                        phase,
                        waited_secs = started.elapsed().as_secs(),
                        "startup_mailbox_activity_lock_acquired"
                    );
                    // Lock contention may have consumed the unit's entire
                    // normal 300s activation budget. Give the remaining
                    // integrity/preflight work that budget again on progress.
                    crate::sd_notify(&format!(
                        "STATUS=Mailbox activity lock acquired for {phase}; continuing startup\nEXTEND_TIMEOUT_USEC=300000000"
                    ));
                }
                return Ok(lock);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let elapsed = started.elapsed();
                if elapsed >= next_status {
                    tracing::warn!(
                        target: "mcp_agent_mail_server::startup",
                        phase,
                        waited_secs = elapsed.as_secs(),
                        %error,
                        "startup_mailbox_activity_lock_waiting"
                    );
                    crate::sd_notify(&format!(
                        "STATUS=Waiting for mailbox activity lock during {phase}\nEXTEND_TIMEOUT_USEC=15000000"
                    ));
                    next_status = elapsed + STATUS_INTERVAL;
                }
                waited = true;
                std::thread::sleep(backoff);
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static PROBE_RECOVERY_ATTEMPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    // Count real startup operations without replacing their filesystem/DB path.
    static STARTUP_WORK_COUNTS: std::cell::Cell<[u32; 4]> = const { std::cell::Cell::new([0; 4]) };
}

#[cfg(test)]
fn record_startup_work(index: usize) {
    let mut counts = STARTUP_WORK_COUNTS.get();
    counts[index] += 1;
    STARTUP_WORK_COUNTS.set(counts);
}

#[cfg(test)]
pub(super) fn take_startup_work_counts() -> [u32; 4] {
    STARTUP_WORK_COUNTS.replace([0; 4])
}

#[cfg(test)]
fn reset_probe_recovery_attempt_count() {
    PROBE_RECOVERY_ATTEMPTS.set(0);
}

#[cfg(test)]
fn probe_recovery_attempt_count() -> u32 {
    PROBE_RECOVERY_ATTEMPTS.get()
}

/// Attempt file-level recovery when the integrity probe detects corruption.
///
/// Uses the archive-aware recovery path which tries, in order:
/// 1. Restore from a healthy exact `.bak` or published
///    `.bak.YYYYMMDD_HHMMSS[-NN]` backup. Historical `.backup-*` generations
///    and `.recovery` WAL families are excluded until family-aware settlement
///    exists.
/// 2. Reconstruct from the Git archive with validated salvage or checkpoint authority.
///
/// A candidate without complete salvage or validated checkpoint authority is
/// retained for operator review, never promoted automatically or replaced by
/// an empty database.
#[allow(dead_code)]
fn attempt_probe_recovery(config: &Config) -> ProbeResult {
    #[cfg(test)]
    PROBE_RECOVERY_ATTEMPTS.set(PROBE_RECOVERY_ATTEMPTS.get().saturating_add(1));

    let Some(db_path) = resolve_server_database_url_sqlite_path(&config.database_url) else {
        return ProbeResult::Fail(ProbeFailure {
            name: "integrity",
            problem:
                "Automatic recovery cannot start: DATABASE_URL does not resolve to a filesystem SQLite path"
                    .into(),
            fix: "Set DATABASE_URL to a real SQLite file path such as `sqlite:///.../storage.sqlite3`."
                .into(),
        });
    };
    if let Err(problem) = validate_real_file_target_path(&db_path, "database path") {
        return ProbeResult::Fail(ProbeFailure {
            name: "integrity",
            problem,
            fix: format!(
                "Use a real, non-symlinked database path for {}",
                db_path.display()
            ),
        });
    }

    let storage_root = std::path::Path::new(&config.storage_root);

    // Capture live DB family, lock holders, and process inventory *before*
    // any repair or reconstruct mutates the mailbox state.
    let pre_snapshot =
        mcp_agent_mail_db::capture_pre_recovery_snapshot(&db_path, "startup-integrity")
            .with_environment(storage_root, &config.database_url);
    tracing::info!(
        trigger = pre_snapshot.trigger,
        db_bytes = ?pre_snapshot.db_bytes,
        journal_bytes = ?pre_snapshot.journal_bytes,
        wal_bytes = ?pre_snapshot.wal_bytes,
        holders = pre_snapshot.process_holders.len(),
        recovery_lock_active = pre_snapshot.recovery_lock_active,
        "startup pre-recovery snapshot captured"
    );

    let result = if path_is_real_directory(storage_root)
        && path_is_real_directory(&storage_root.join("projects"))
    {
        mcp_agent_mail_db::ensure_sqlite_file_healthy_with_archive(&db_path, storage_root)
    } else {
        mcp_agent_mail_db::ensure_sqlite_file_healthy(&db_path)
    };

    match result {
        Ok(()) => {
            tracing::warn!(
                path = %db_path.display(),
                "database/archive reconciliation completed; startup will continue (this does not establish database corruption)"
            );
            ProbeResult::Ok { name: "integrity" }
        }
        Err(e) => recovery_failure(
            config,
            format!(
                "Automatic recovery failed for {}: {}",
                db_path.display(),
                classify_recovery_failure_root_cause(&e.to_string())
            ),
            "Preserve the complete database family, archive, and startup logs. Run `am doctor check --json` and inspect the reported schema/replay error before retrying. A reconciliation failure does not prove corruption and must not be worked around by deleting WAL or recovery artifacts. See docs/OPERATOR_COOKBOOK.md for pre-upgrade verification.",
        ),
    }
}

/// Check auth configuration consistency.
fn probe_auth(config: &Config) -> ProbeResult {
    // Warn if bearer token is set but very short (likely a mistake)
    if let Some(ref token) = config.http_bearer_token
        && token.len() < 8
    {
        return ProbeResult::Fail(ProbeFailure {
            name: "auth",
            problem: "HTTP_BEARER_TOKEN is set but very short (< 8 chars)".into(),
            fix: "Use a longer token for security, or unset HTTP_BEARER_TOKEN to disable auth"
                .into(),
        });
    }

    if config.http_jwt_enabled {
        let jwks_url_present = config
            .http_jwt_jwks_url
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        let secret_present = config
            .http_jwt_secret
            .as_deref()
            .is_some_and(|s| !s.is_empty());

        if !jwks_url_present && !secret_present {
            return ProbeResult::Fail(ProbeFailure {
                name: "auth",
                problem:
                    "JWT authentication is enabled but neither HTTP_JWT_JWKS_URL nor HTTP_JWT_SECRET is set"
                        .into(),
                fix: "Set HTTP_JWT_SECRET for HS256/HS384/HS512, or set HTTP_JWT_JWKS_URL for asymmetric algorithms (RS*/ES*)".into(),
            });
        }

        // If we're using a static secret without JWKS, only HS* algorithms make sense.
        if secret_present && !jwks_url_present {
            let mut algorithms: Vec<jsonwebtoken::Algorithm> = config
                .http_jwt_algorithms
                .iter()
                .filter_map(|s| s.parse::<jsonwebtoken::Algorithm>().ok())
                .collect();
            if algorithms.is_empty() {
                algorithms.push(jsonwebtoken::Algorithm::HS256);
            }
            let has_non_hs = algorithms.iter().any(|a| {
                !matches!(
                    a,
                    jsonwebtoken::Algorithm::HS256
                        | jsonwebtoken::Algorithm::HS384
                        | jsonwebtoken::Algorithm::HS512
                )
            });
            if has_non_hs {
                return ProbeResult::Fail(ProbeFailure {
                    name: "auth",
                    problem: "HTTP_JWT_SECRET is set but HTTP_JWT_ALGORITHMS includes non-HS* algorithms".into(),
                    fix: "Either restrict HTTP_JWT_ALGORITHMS to HS256/HS384/HS512 when using HTTP_JWT_SECRET, or set HTTP_JWT_JWKS_URL for asymmetric algorithms (RS*/ES*)".into(),
                });
            }
        }
    }

    ProbeResult::Ok { name: "auth" }
}

// ──────────────────────────────────────────────────────────────────────
// Main entry point
// ──────────────────────────────────────────────────────────────────────

/// Run a lightweight archive-DB consistency check on recent messages.
///
/// Samples the last `limit` messages from the DB and verifies that their
/// canonical archive files exist on disk. Reports count of missing files
/// but does NOT block startup (warnings only).
fn probe_consistency(
    config: &Config,
    cancelled: Option<&AtomicBool>,
) -> std::io::Result<ProbeResult> {
    let checkpoint = || {
        if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "startup consistency probe cancelled",
            ))
        } else {
            Ok(())
        }
    };
    checkpoint()?;
    let pool_config = DbPoolConfig {
        database_url: config.database_url.clone(),
        storage_root: Some(config.storage_root.clone()),
        run_migrations: false,
        ..DbPoolConfig::default()
    };

    let Ok(pool) = mcp_agent_mail_db::DbPool::new(&pool_config) else {
        // If we can't open DB, skip consistency check (integrity probe
        // will catch the root cause).
        checkpoint()?;
        return Ok(ProbeResult::Ok {
            name: "consistency",
        });
    };

    // Sample last 100 messages for consistency check
    checkpoint()?;
    let limit = 100i64;
    let Ok(refs) = pool.sample_recent_message_refs(limit) else {
        // DB query failed; skip silently (other probes will catch DB issues).
        checkpoint()?;
        return Ok(ProbeResult::Ok {
            name: "consistency",
        });
    };

    checkpoint()?;
    if refs.is_empty() {
        return Ok(ProbeResult::Ok {
            name: "consistency",
        });
    }

    let report = if let Some(cancelled) = cancelled {
        mcp_agent_mail_storage::check_archive_consistency_cancellable(
            &config.storage_root,
            &refs,
            cancelled,
        )?
    } else {
        mcp_agent_mail_storage::check_archive_consistency(&config.storage_root, &refs)
    };
    checkpoint()?;

    if report.missing > 0 {
        tracing::warn!(
            sampled = report.sampled,
            found = report.found,
            missing = report.missing,
            missing_ids = ?report.missing_ids,
            "Archive-DB consistency: {} of {} sampled messages missing archive files",
            report.missing,
            report.sampled,
        );
    }

    // Consistency is advisory; never block startup
    Ok(ProbeResult::Ok {
        name: "consistency",
    })
}

/// Run the archive consistency probe as an advisory one-shot.
///
/// Intended for background execution so startup critical path stays focused on
/// hard readiness checks while still preserving consistency diagnostics.
pub fn run_consistency_probe_advisory(config: &Config) {
    let _ = probe_consistency(config, None);
}

pub(crate) fn run_consistency_probe_advisory_cancellable(
    config: &Config,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    probe_consistency(config, Some(cancelled)).map(drop)
}

/// Minimum recommended file descriptor limit for production workloads.
///
/// Under burst/multi-agent load, each connection + WAL + archive file can
/// consume FDs. Below this threshold the server may run out of FDs under
/// moderate concurrency.
const MIN_RECOMMENDED_NOFILE: u64 = 256;

/// Try to read the soft file descriptor limit from `/proc/self/limits` (Linux)
/// or `/dev/fd` directory scanning (macOS/BSD fallback).
///
/// Returns `None` if the limit cannot be determined.
fn read_fd_soft_limit() -> Option<u64> {
    // Linux: parse /proc/self/limits
    if let Ok(content) = std::fs::read_to_string("/proc/self/limits") {
        for line in content.lines() {
            if line.starts_with("Max open files") {
                // Format: "Max open files            1024                 1048576              files"
                let parts: Vec<&str> = line.split_whitespace().collect();
                // The soft limit is the 4th token (0-indexed: 3)
                if parts.len() >= 5
                    && let Ok(soft) = parts[3].parse::<u64>()
                {
                    return Some(soft);
                }
            }
        }
    }

    // macOS/BSD fallback: count entries in /dev/fd is unreliable,
    // so we skip the check on platforms without /proc.
    None
}

/// Check effective file descriptor limit and warn if too low for burst workloads.
///
/// See: <https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/18>
fn probe_fd_limit(_config: &Config) -> ProbeResult {
    if let Some(soft_limit) = read_fd_soft_limit() {
        if soft_limit < MIN_RECOMMENDED_NOFILE {
            tracing::warn!(
                soft_limit,
                recommended = MIN_RECOMMENDED_NOFILE,
                "file descriptor limit (ulimit -n) is low; may cause failures under burst load"
            );
            return ProbeResult::Ok { name: "fd_limit" };
        }
        tracing::debug!(soft_limit, "file descriptor limit check passed");
    }
    ProbeResult::Ok { name: "fd_limit" }
}

/// Check if the database file is exclusively locked by another process.
fn probe_db_lock(config: &Config) -> ProbeResult {
    match check_db_lock_status(config) {
        DbLockStatus::Available | DbLockStatus::Missing => ProbeResult::Ok { name: "db-lock" },
        DbLockStatus::Locked => {
            let Some(sqlite_path) = resolve_server_database_url_sqlite_path(&config.database_url)
            else {
                return ProbeResult::Ok { name: "db-lock" }; // Should be caught by probe_database
            };

            let holder = identify_lock_holder(&sqlite_path)
                .map_or_else(|| "another process".to_owned(), |pid| format!("PID {pid}"));
            ProbeResult::Fail(ProbeFailure {
                name: "db-lock",
                problem: format!(
                    "DB lock probe blocked for {}: SQLite file is exclusively locked by {holder}",
                    sqlite_path.display(),
                ),
                fix: "Inspect `am doctor locks` and wait for the current owner to release the database."
                    .into(),
            })
        }
        DbLockStatus::Error(msg) => ProbeResult::Fail(ProbeFailure {
            name: "db-lock",
            problem: format!("DB lock probe failed: {}", compact_probe_detail(&msg)),
            fix: "Check database file permissions and path validity.".into(),
        }),
    }
}

/// Check the mailbox before CLI startup can rotate locks, migrate or repair it.
///
/// Stop on the first failure, before opening an invalid path or touching the
/// archive of a locked database. The server checks again after preparation.
///
/// # Errors
/// Returns the blocking database path, lock or storage finding.
pub fn preflight_mailbox_recovery(config: &Config) -> Result<(), ProbeFailure> {
    for probe in [probe_database, probe_db_lock, probe_storage_root] {
        if let ProbeResult::Fail(failure) = probe(config) {
            return Err(failure);
        }
    }
    Ok(())
}

/// Run independent checks even after a failure, but do not wait for integrity
/// admission when a prerequisite has already made startup impossible.
fn shared_runtime_startup_probes(
    config: &Config,
    cancelled: &mut impl FnMut() -> bool,
) -> Vec<ProbeResult> {
    let mut results = vec![
        // The default SQLite database lives under this directory on first run.
        timed_startup_phase("storage", || probe_storage_root(config)),
        timed_startup_phase("database", || probe_database(config)),
        timed_startup_phase("db-lock", || probe_db_lock(config)),
    ];
    if results
        .iter()
        .all(|result| matches!(result, ProbeResult::Ok { .. }))
    {
        results.push(timed_startup_phase("integrity", || {
            probe_integrity_with_cancellation(config, cancelled)
        }));
    }
    results.push(timed_startup_phase("fd-limit", || probe_fd_limit(config)));
    results
}

/// Log when a startup phase begins and ends, and how long it took.
///
/// A finish event means the call returned, not that it passed. A start with no
/// finish also identifies a phase that stalls or panics.
pub fn timed_startup_phase<T>(phase: &'static str, run: impl FnOnce() -> T) -> T {
    tracing::info!(
        target: "mcp_agent_mail_server::startup",
        phase,
        "startup_phase_started"
    );
    let started = std::time::Instant::now();
    let result = run();
    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    tracing::info!(
        target: "mcp_agent_mail_server::startup",
        phase,
        duration_us,
        "startup_phase_finished"
    );
    result
}

/// Best-effort rotation of old backup detritus in `storage_root`. Errors are
/// logged at warn level and otherwise ignored — rotation failures must never
/// prevent the server from starting. The listener waits for this pass, so a
/// backlog beyond the budget is left for the background loop.
fn rotate_backups_best_effort(config: &Config) {
    #[cfg(test)]
    record_startup_work(3);
    let Some(database_path) = resolve_server_database_url_sqlite_path(&config.database_url) else {
        return;
    };
    let keep = crate::backup_rotation::resolved_keep_per_kind();
    match crate::backup_rotation::rotate_storage_backups_within(
        &config.storage_root,
        &database_path,
        keep,
        crate::backup_rotation::COLD_START_ROTATION_BUDGET,
    ) {
        Ok(report) => crate::integrity_guard::report_backup_rotation(&report, "startup"),
        Err(err) => {
            tracing::warn!(
                storage_root = %config.storage_root.display(),
                %err,
                "backup rotation failed; continuing"
            );
        }
    }
}

/// Run the full HTTP/TUI startup probe set.
#[must_use]
pub fn run_startup_probes(config: &Config) -> StartupReport {
    run_startup_probes_with_cancellation(config, &mut || false)
}

pub(crate) fn run_startup_probes_with_cancellation(
    config: &Config,
    cancelled: &mut impl FnMut() -> bool,
) -> StartupReport {
    let mut results =
        run_http_startup_preflight_probes_with_cancellation(config, cancelled).results;
    results.push(timed_startup_phase("port", || probe_port(config)));
    StartupReport { results }
}

/// Run the HTTP/TUI startup probes that do not depend on replacing the listener.
///
/// Call this before deciding whether it is safe to tear down an existing server.
#[must_use]
pub fn run_http_startup_preflight_probes(config: &Config) -> StartupReport {
    run_http_startup_preflight_probes_with_cancellation(config, &mut || false)
}

fn run_http_startup_preflight_probes_with_cancellation(
    config: &Config,
    cancelled: &mut impl FnMut() -> bool,
) -> StartupReport {
    let existing_agent_mail_server = timed_startup_phase("listener-detection", || {
        matches!(
            check_port_status_at_mcp_path(&config.http_host, config.http_port, &config.http_path),
            PortStatus::AgentMailServer
        )
    });

    // Best-effort housekeeping — rotate old backup detritus in `storage_root`,
    // but only when no Agent Mail server is already running. Running it during
    // a live server's steady state risks racing against an in-flight corrupt-
    // or reconstruct-backup write; we let the next cold start handle cleanup.
    if !existing_agent_mail_server {
        timed_startup_phase("backup-rotation", || rotate_backups_best_effort(config));
    }
    let mut results = vec![
        timed_startup_phase("http-path", || probe_http_path(config)),
        timed_startup_phase("auth", || probe_auth(config)),
        // Create STORAGE_ROOT before validating the default database's parent.
        timed_startup_phase("storage", || probe_storage_root(config)),
        timed_startup_phase("database", || probe_database(config)),
    ];
    if existing_agent_mail_server {
        tracing::info!(
            host = %config.http_host,
            port = config.http_port,
            "HTTP preflight detected an existing Agent Mail listener; deferring db-lock and integrity probes until after port handoff"
        );
    } else {
        results.push(timed_startup_phase("db-lock", || probe_db_lock(config)));
    }
    if !existing_agent_mail_server
        && results
            .iter()
            .all(|result| matches!(result, ProbeResult::Ok { .. }))
    {
        results.push(timed_startup_phase("integrity", || {
            probe_integrity_with_cancellation(config, cancelled)
        }));
    }
    results.push(timed_startup_phase("fd-limit", || probe_fd_limit(config)));
    StartupReport { results }
}

/// Run the stdio startup probe set.
///
/// Stdio transport does not bind an HTTP listener, so HTTP-path/auth/port
/// checks are intentionally omitted to avoid noisy false positives.
#[must_use]
pub fn run_stdio_startup_probes(config: &Config) -> StartupReport {
    run_stdio_startup_probes_with_cancellation(config, &mut || false)
}

pub(crate) fn run_stdio_startup_probes_with_cancellation(
    config: &Config,
    cancelled: &mut impl FnMut() -> bool,
) -> StartupReport {
    StartupReport {
        results: shared_runtime_startup_probes(config, cancelled),
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use fs2::FileExt;

    #[derive(Debug, Default)]
    struct StartupPhaseEvent {
        phase: String,
        message: String,
        duration_us: Option<u64>,
    }

    impl tracing::field::Visit for StartupPhaseEvent {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            if field.name() == "message" {
                self.message = format!("{value:?}");
            }
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "phase" {
                self.phase = value.to_owned();
            }
        }

        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            if field.name() == "duration_us" {
                self.duration_us = Some(value);
            }
        }
    }

    #[derive(Clone, Default)]
    struct StartupPhaseCapture(std::sync::Arc<std::sync::Mutex<Vec<StartupPhaseEvent>>>);

    impl tracing::Subscriber for StartupPhaseCapture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            // Production enables this crate's prefix through LOG_LEVEL.
            // Opting in an arbitrary custom target here would hide a wiring bug.
            metadata.target() == concat!(env!("CARGO_CRATE_NAME"), "::startup")
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = StartupPhaseEvent::default();
            event.record(&mut fields);
            self.0.lock().expect("startup phase events").push(fields);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    impl StartupPhaseCapture {
        fn assert_phases(&self, expected: &[&str]) {
            let events = self.0.lock().expect("startup phase events");
            assert_eq!(events.len(), 2 * expected.len(), "{events:?}");
            for (pair, phase) in events.as_chunks::<2>().0.iter().zip(expected) {
                assert_eq!(&pair[0].phase, phase);
                assert_eq!(&pair[1].phase, phase);
                assert!(pair[0].message.contains("startup_phase_started"));
                assert!(pair[0].duration_us.is_none());
                assert!(pair[1].message.contains("startup_phase_finished"));
                assert!(pair[1].duration_us.is_some());
            }
        }
    }

    #[test]
    fn startup_phase_records_elapsed_work_and_preserves_failure() {
        let dir = tempfile::tempdir().expect("private phase fixture");
        let capture = StartupPhaseCapture::default();
        let result = tracing::subscriber::with_default(capture.clone(), || {
            timed_startup_phase("missing-file", || {
                std::thread::sleep(Duration::from_millis(2));
                std::fs::read(dir.path().join("missing"))
            })
        });
        assert_eq!(
            result.expect_err("original I/O failure").kind(),
            std::io::ErrorKind::NotFound
        );
        capture.assert_phases(&["missing-file"]);
        let events = capture.0.lock().expect("startup phase events");
        assert!(
            events[1]
                .duration_us
                .is_some_and(|duration| duration >= 1_000),
            "phase timing must include the work, even when it fails: {events:?}"
        );
    }

    #[test]
    fn startup_phase_events_cover_cold_start_after_a_probe_failure() {
        let dir = tempfile::tempdir().expect("private startup fixture");
        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        config.http_port = 0;
        config.database_url = format!("sqlite:///{}", dir.path().join("storage.sqlite3").display());
        config.storage_root = dir.path().join("storage");
        config.http_jwt_enabled = true;
        config.http_jwt_secret = None;
        config.http_jwt_jwks_url = None;
        let capture = StartupPhaseCapture::default();
        let report =
            tracing::subscriber::with_default(capture.clone(), || run_startup_probes(&config));
        assert_eq!(report.results.len(), 7);
        assert!(
            report
                .failures()
                .iter()
                .any(|failure| failure.name == "auth")
        );
        capture.assert_phases(&[
            "listener-detection",
            "backup-rotation",
            "http-path",
            "auth",
            "storage",
            "database",
            "db-lock",
            "fd-limit",
            "port",
        ]);
    }

    fn persisted_startup_fixture(dir: &Path, message_count: i64) -> Config {
        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        config.http_port = 0;
        config.database_url = format!("sqlite:///{}", dir.join("storage.sqlite3").display());
        config.storage_root = dir.join("archive");
        config.boot_check_mode = "abort".into();
        let archive = mcp_agent_mail_storage::ensure_archive(&config, "startup-timing")
            .expect("initialize private Git archive");
        std::fs::write(
            archive.root.join("project.json"),
            r#"{"slug":"startup-timing","human_key":"/startup-timing","created_at":0}"#,
        )
        .expect("project identity");
        for name in ["BlueLake", "GreenCedar"] {
            let agent_dir = archive.root.join("agents").join(name);
            std::fs::create_dir_all(&agent_dir).expect("agent directory");
            std::fs::write(
                agent_dir.join("profile.json"),
                serde_json::json!({"agent_name": name, "program": "test", "model": "test"})
                    .to_string(),
            )
            .expect("agent profile");
        }
        let messages_dir = archive.root.join("messages/2026/11");
        std::fs::create_dir_all(&messages_dir).expect("canonical messages directory");

        // Canonical SQLite only constructs the retained fixture. The measured
        // preparation below still executes the production FrankenSQLite path.
        let db_path = dir.join("storage.sqlite3");
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(db_path.display().to_string())
            .expect("fixture database");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("full base mailbox schema");
        conn.execute_raw(
            "BEGIN; \
             INSERT INTO projects (id, slug, human_key, created_at) \
             VALUES (1, 'startup-timing', '/startup-timing', 0); \
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) \
             VALUES (1, 1, 'BlueLake', 'test', 'test', 0, 0), \
                    (2, 1, 'GreenCedar', 'test', 'test', 0, 0);",
        )
        .expect("fixture identities");
        let body = "retained startup timing message ".repeat(16);
        for id in 1..=message_count {
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
                 VALUES ({id}, 1, 1, 'Startup timing', '{body}', 1793577600000000); \
                 INSERT INTO message_recipients (message_id, agent_id) VALUES ({id}, 2);"
            ))
            .expect("persist message and recipient");
            let metadata = serde_json::json!({
                "id": id,
                "from": "BlueLake",
                "to": ["GreenCedar"],
                "subject": "Startup timing",
                "created_ts": "2026-11-02T00:00:00Z",
                "importance": "normal"
            });
            std::fs::write(
                messages_dir.join(format!("2026-11-02T00-00-00Z__startup-timing__{id}.md")),
                format!("---json\n{metadata}\n---\n\n{body}\n"),
            )
            .expect("canonical archive message");
        }
        conn.execute_raw("COMMIT").expect("commit retained mailbox");
        drop(conn);
        commit_startup_fixture_archive(&config.storage_root);
        config
    }

    fn commit_startup_fixture_archive(root: &Path) {
        let repo = git2::Repository::open(root).expect("open fixture Git repo");
        let mut index = repo.index().expect("fixture index");
        index
            .add_all(["projects"], git2::IndexAddOption::DEFAULT, None)
            .expect("stage retained archive");
        index.write().expect("persist fixture index");
        let tree_id = index.write_tree().expect("archive tree");
        let tree = repo.find_tree(tree_id).expect("find archive tree");
        let parent = repo
            .head()
            .expect("initialized archive HEAD")
            .peel_to_commit()
            .expect("initial archive commit");
        let signature = git2::Signature::now("Startup Fixture", "startup@example.invalid")
            .expect("fixture Git signature");
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Retained startup fixture",
            &tree,
            &[&parent],
        )
        .expect("commit retained archive files");
    }

    #[test]
    fn startup_phase_attribution_for_persisted_mailbox_sizes() {
        const TEST: &str =
            "startup_checks::tests::startup_phase_attribution_for_persisted_mailbox_sizes";
        if crate::tests::run_prepared_http_test_in_child(TEST) {
            return;
        }
        // This attributes the preparation window, not listener readiness or an
        // incumbent-relative speedup. Fixture construction warms OS caches.
        for message_count in [100_i64, 10_000] {
            let dir = tempfile::tempdir().expect("private retained mailbox");
            let config = persisted_startup_fixture(dir.path(), message_count);
            let db_path = dir.path().join("storage.sqlite3");
            let database_bytes = std::fs::metadata(&db_path).expect("fixture size").len();
            let capture = StartupPhaseCapture::default();
            let started = std::time::Instant::now();
            let result = tracing::subscriber::with_default(capture.clone(), || {
                crate::prepare_http_startup(&config)
            });
            let prepare_us = started.elapsed().as_micros();
            for event in capture.0.lock().expect("phase measurements").iter() {
                if let Some(duration_us) = event.duration_us {
                    println!(
                        "startup_size_attribution messages={message_count} database_bytes={database_bytes} prepare_us={prepare_us} phase={} duration_us={duration_us}",
                        event.phase
                    );
                }
            }
            let _startup = result.expect("full retained-mail startup must succeed");
            capture.assert_phases(&[
                "listener-detection",
                "backup-rotation",
                "http-path",
                "auth",
                "storage",
                "database",
                "db-lock",
                "integrity",
                "fd-limit",
                "port",
                "archive-preflight",
            ]);
            let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                .expect("runtime engine reads retained mailbox after preparation");
            let rows = conn
                .query_sync(
                    "SELECT COUNT(*) AS count, MAX(id) AS max_id, SUM(length(body_md)) AS body_bytes FROM messages",
                    &[],
                )
                .expect("retained messages");
            assert_eq!(rows[0].get_named::<i64>("count").unwrap(), message_count);
            assert_eq!(rows[0].get_named::<i64>("max_id").unwrap(), message_count);
            let body_bytes = i64::try_from("retained startup timing message ".len() * 16).unwrap();
            assert_eq!(
                rows[0].get_named::<i64>("body_bytes").unwrap(),
                message_count * body_bytes
            );
            let recipients = conn
                .query_sync("SELECT COUNT(*) AS count FROM message_recipients", &[])
                .expect("retained recipients");
            assert_eq!(
                recipients[0].get_named::<i64>("count").unwrap(),
                message_count
            );
            drop(conn);
            let drift =
                mcp_agent_mail_db::inspect_mailbox_archive_drift(&db_path, &config.storage_root);
            assert_eq!(
                drift.state,
                mcp_agent_mail_db::MailboxArchiveDriftState::Aligned
            );
            assert_eq!(
                i64::try_from(drift.archive_messages).unwrap(),
                message_count
            );
        }
    }

    fn sidecar_diagnosis_config(db: &Path) -> Config {
        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db.display());
        config
    }

    fn expect_integrity_failure(result: Option<ProbeResult>) -> (String, String) {
        match result {
            Some(ProbeResult::Fail(ProbeFailure { name, problem, fix })) => {
                assert_eq!(name, "integrity");
                (problem, fix)
            }
            other => panic!("expected an integrity failure diagnosis, got {other:?}"),
        }
    }

    /// GH#268: a namespace sidecar the process cannot create is an
    /// environment failure, not a busy mailbox, and must not suggest waiting
    /// for an owner or entering recovery.
    #[cfg(unix)]
    #[test]
    fn unopenable_namespace_sidecar_is_reported_as_environment_not_busy() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mailbox = dir.path().join("mailbox");
        std::fs::create_dir_all(&mailbox).unwrap();
        let db = mailbox.join("storage.sqlite3");
        std::fs::write(&db, b"placeholder").unwrap();
        let gate = mailbox.join("storage.sqlite3-fsqlite-ns-gate");
        let config = sidecar_diagnosis_config(&db);
        let detail = format!(
            "Connection error: unable to open database file: '{}'",
            gate.display()
        );

        std::fs::set_permissions(&mailbox, std::fs::Permissions::from_mode(0o555)).unwrap();
        let restore = RestoreMode(mailbox.clone());
        if std::fs::write(mailbox.join("write-probe"), b"x").is_ok() {
            // Directory modes are not enforced for this user (root); nothing to prove.
            return;
        }
        let result = diagnose_unopenable_namespace_sidecar(&config, &detail);
        drop(restore);

        let (problem, fix) = expect_integrity_failure(result);
        assert!(
            problem.contains("cannot open its namespace sidecar")
                && problem.contains("a new file cannot be created in")
                && problem.contains("The mailbox is not busy")
                && problem.contains("No recovery was attempted"),
            "{problem}"
        );
        assert!(
            problem.contains("mode 555"),
            "directory mode must be reported: {problem}"
        );
        assert!(fix.contains("chown/chmod"), "{fix}");
        assert!(!fix.contains("Wait for the current mailbox owner"), "{fix}");
    }

    #[test]
    fn openable_namespace_sidecar_is_reported_as_stale_not_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("storage.sqlite3");
        std::fs::write(&db, b"placeholder").unwrap();
        let gate = dir.path().join("storage.sqlite3-fsqlite-ns-gate");
        std::fs::write(&gate, b"").unwrap();
        let config = sidecar_diagnosis_config(&db);
        let detail = format!("unable to open database file: '{}'", gate.display());

        let (problem, fix) =
            expect_integrity_failure(diagnose_unopenable_namespace_sidecar(&config, &detail));
        assert!(
            problem.contains("although this process can open it")
                && problem.contains("No recovery was attempted"),
            "{problem}"
        );
        assert!(
            fix.contains("am doctor locks") && fix.contains("stale"),
            "{fix}"
        );
        assert!(
            gate.exists(),
            "the diagnosis must not remove the sidecar it inspected"
        );
    }

    #[test]
    fn namespace_sidecar_diagnosis_ignores_unrelated_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("storage.sqlite3");
        let config = sidecar_diagnosis_config(&db);
        assert!(diagnose_unopenable_namespace_sidecar(&config, "database is locked").is_none());
        assert!(
            diagnose_unopenable_namespace_sidecar(
                &config,
                &format!("unable to open database file: '{}'", db.display())
            )
            .is_none(),
            "only namespace sidecars are diagnosed here; the main file keeps the open classifier"
        );
        assert!(
            diagnose_unopenable_namespace_sidecar(&config, "unable to open database file")
                .is_none()
        );
        assert_eq!(
            quoted_path_in_message("x: 'a/b-fsqlite-ns-use' y"),
            Some(PathBuf::from("a/b-fsqlite-ns-use"))
        );
    }

    fn default_config() -> Config {
        Config::default()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pids_holding_file_finds_child_holder_via_readlink_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("held.db");
        std::fs::write(&target, b"held").expect("seed file");
        // A child that opens the file and sleeps; `tail -f` keeps the fd open.
        let mut child = std::process::Command::new("tail")
            .arg("-f")
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn tail -f holder");
        let child_pid = child.id();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut found = false;
        while std::time::Instant::now() < deadline {
            if pids_holding_file(&target).contains(&child_pid) {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // Probing through a symlinked spelling of the same path must also
        // match: the kernel fd path is canonical, so the probe target is
        // canonicalized before the readlink string compare (br-piwvy).
        let link = dir.path().join("held-link.db");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let via_link = found && pids_holding_file(&link).contains(&child_pid);

        let other = dir.path().join("unheld.db");
        std::fs::write(&other, b"unheld").expect("seed other");
        let other_holders = pids_holding_file(&other);

        let _ = child.kill();
        let _ = child.wait();

        assert!(found, "child holding the file must be reported");
        assert!(
            via_link,
            "symlinked probe spelling must canonicalize and match"
        );
        assert!(
            !other_holders.contains(&child_pid),
            "child must not be reported for a file it does not hold"
        );
    }

    #[test]
    fn default_config_passes_http_path() {
        let config = default_config();
        let result = probe_http_path(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn empty_http_path_fails() {
        let mut config = default_config();
        config.http_path = String::new();
        let result = probe_http_path(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn no_leading_slash_fails() {
        let mut config = default_config();
        config.http_path = "mcp/".into();
        let result = probe_http_path(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn no_trailing_slash_fails() {
        let mut config = default_config();
        config.http_path = "/mcp".into();
        let result = probe_http_path(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn valid_http_path_passes() {
        let mut config = default_config();
        config.http_path = "/mcp/".into();
        let result = probe_http_path(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn default_config_passes_auth() {
        let config = default_config();
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn short_bearer_token_fails() {
        let mut config = default_config();
        config.http_bearer_token = Some("abc".into());
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn valid_bearer_token_passes() {
        let mut config = default_config();
        config.http_bearer_token = Some("a-secure-token-here".into());
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn empty_database_url_fails() {
        let mut config = default_config();
        config.database_url = String::new();
        let result = probe_database(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn default_database_url_passes() {
        let config = default_config();
        let result = probe_database(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn probe_database_does_not_hijack_missing_relative_target_with_absolute_decoy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let absolute_db = temp.path().join("probe-absolute.sqlite3");
        let decoy_bytes = b"absolute preflight decoy";
        std::fs::write(&absolute_db, decoy_bytes).expect("create absolute decoy");

        let relative_path =
            std::path::PathBuf::from(absolute_db.to_string_lossy().trim_start_matches('/'));
        assert!(
            !relative_path.exists(),
            "fixture requires a missing configured relative target"
        );

        let mut config = default_config();
        // Explicit CWD-relative spelling; three slashes alone would name the
        // absolute decoy by contract.
        config.database_url = format!("sqlite:///./{}", relative_path.display());

        let result = probe_database(&config);
        let ProbeResult::Fail(failure) = result else {
            panic!("missing relative parent should fail without using the decoy: {result:?}");
        };
        assert!(failure.problem.contains("does not exist"));
        assert_eq!(std::fs::read(&absolute_db).unwrap(), decoy_bytes);
    }

    #[test]
    fn integrity_probe_missing_db_without_archive_is_ok_for_fresh_startup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("fresh.sqlite3");
        let storage_root = temp.path().join("storage");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { name: "integrity" }),
            "fresh startup with a missing DB should not surface IntegrityCorruption: {result:?}"
        );
    }

    #[test]
    fn integrity_probe_missing_db_with_archive_refuses_after_one_caller_owned_recovery() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("missing-with-archive.sqlite3");
        let storage_root = temp.path().join("storage");
        let project_dir = storage_root.join("projects").join("test-proj");
        let agent_dir = project_dir.join("agents").join("SwiftFox");
        let message_dir = project_dir.join("messages").join("2026").join("01");
        std::fs::create_dir_all(&agent_dir).expect("create agent archive directory");
        std::fs::create_dir_all(&message_dir).expect("create message archive directory");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"test-proj","human_key":"/tmp/test-proj"}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"name":"SwiftFox","program":"coder","model":"test","inception_ts":"2026-01-15T10:00:00Z","last_active_ts":"2026-01-15T10:00:01Z"}"#,
        )
        .expect("write agent profile");
        std::fs::write(
            message_dir.join("2026-01-15T10-05-00Z__test__7.md"),
            "---json\n{\"id\":7,\"from\":\"SwiftFox\",\"to\":[\"CalmLake\"],\"subject\":\"Test\",\"thread_id\":\"t1\",\"importance\":\"normal\",\"ack_required\":false,\"created_ts\":\"2026-01-15T10:05:00Z\",\"attachments\":[]}\n---\n\nTest body\n",
        )
        .expect("write archived message");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;

        reset_probe_recovery_attempt_count();
        let result = probe_integrity(&config);
        let ProbeResult::Fail(failure) = result else {
            panic!("missing DB with archive-only state must require operator review: {result:?}");
        };
        assert!(
            failure.problem.contains("--allow-state-loss"),
            "startup must explain why archive-only promotion was refused: {}",
            failure.problem
        );
        assert_eq!(
            probe_recovery_attempt_count(),
            1,
            "a missing primary with archive state needs exactly one caller-owned recovery"
        );

        assert!(
            !db_path.exists(),
            "no replacement may become the live mailbox"
        );
        assert!(
            !temp
                .path()
                .join(".mcp-agent-mail-recovery-receipts")
                .exists(),
            "neither archive-only nor blank promotion may publish a receipt"
        );
        let candidate = std::fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with("missing-with-archive.sqlite3.reconstruct-failed-")
                })
            })
            .expect("refused candidate remains available for inspection");
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(candidate.to_string_lossy().as_ref())
                .expect("open retained reconstruction candidate");
        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM messages",
                &[],
            )
            .expect("query reconstructed messages");
        assert_eq!(rows[0].get_named::<i64>("count").expect("message count"), 1);
        assert_eq!(rows[0].get_named::<i64>("max_id").expect("max id"), 7);
    }

    #[test]
    fn sqlite_memory_url_with_query_passes() {
        let mut config = default_config();
        config.database_url = "sqlite:///:memory:?cache=shared".into();
        let result = probe_database(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn sqlite_url_with_missing_parent_and_query_fails() {
        let mut config = default_config();
        let nonce = std::time::SystemTime::now() // ubs:ignore -- Test-only missing-path fixture name.
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        config.database_url = format!("sqlite:///am-startup-missing-{nonce}/db.sqlite3?mode=rwc");
        let result = probe_database(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[cfg(unix)]
    #[test]
    fn probe_database_rejects_symlinked_database_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_db = dir.path().join("real.sqlite3");
        let linked_db = dir.path().join("linked.sqlite3");
        std::fs::write(&real_db, b"placeholder").unwrap();
        symlink(&real_db, &linked_db).unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", linked_db.display());
        let result = probe_database(&config);

        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "database", ref problem, .. }) if problem.contains("must not be a symlink")),
            "symlinked database path should fail: {result:?}"
        );
    }

    #[test]
    fn writable_storage_root_passes() {
        let tmp = std::env::temp_dir().join("am_test_startup_probe");
        let _ = std::fs::create_dir_all(&tmp);
        let mut config = default_config();
        config.storage_root = tmp.clone();
        let result = probe_storage_root(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn nonexistent_storage_root_gets_created() {
        let tmp = std::env::temp_dir().join("am_test_startup_probe_create");
        let _ = std::fs::remove_dir_all(&tmp);
        let mut config = default_config();
        config.storage_root = tmp.clone();
        let result = probe_storage_root(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
        assert!(tmp.is_dir());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn probe_storage_root_rejects_symlinked_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_root = dir.path().join("real-root");
        let linked_root = dir.path().join("linked-root");
        std::fs::create_dir_all(&real_root).unwrap();
        symlink(&real_root, &linked_root).unwrap();

        let mut config = default_config();
        config.storage_root = linked_root;
        let result = probe_storage_root(&config);

        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "storage", ref problem, .. }) if problem.contains("must not be a symlink")),
            "symlinked storage root should fail: {result:?}"
        );
        assert_eq!(
            std::fs::read_dir(&real_root).unwrap().count(),
            0,
            "probe must not write through the symlinked storage root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_storage_root_rejects_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real-parent");
        let linked_parent = dir.path().join("linked-parent");
        std::fs::create_dir_all(&real_parent).unwrap();
        symlink(&real_parent, &linked_parent).unwrap();

        let mut config = default_config();
        config.storage_root = linked_parent.join("mailbox");
        let result = probe_storage_root(&config);

        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "storage", ref problem, .. }) if problem.contains("must not be a symlink")),
            "symlinked storage parent should fail: {result:?}"
        );
        assert!(
            !real_parent.join("mailbox").exists(),
            "probe must not create storage directories through a symlinked parent"
        );
    }

    #[test]
    fn storage_probe_does_not_clobber_existing_probe_file() {
        let nonce = std::time::SystemTime::now() // ubs:ignore -- Test-only directory fixture name.
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("am_test_startup_probe_no_clobber_{nonce}"));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);

        let existing = tmp.join(".am_startup_probe");
        std::fs::write(&existing, b"do-not-touch").unwrap();

        let mut config = default_config();
        config.storage_root = tmp.clone();
        let result = probe_storage_root(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
        assert_eq!(std::fs::read(&existing).unwrap(), b"do-not-touch");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn probe_database_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real-db-parent");
        let linked_parent = dir.path().join("linked-db-parent");
        std::fs::create_dir_all(&real_parent).unwrap();
        symlink(&real_parent, &linked_parent).unwrap();

        let mut config = default_config();
        config.database_url = format!(
            "sqlite:///{}",
            linked_parent.join("storage.sqlite3").display()
        );
        let result = probe_database(&config);

        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "database", ref problem, .. }) if problem.contains("must not be a symlink")),
            "symlinked database parent should fail: {result:?}"
        );
    }

    #[test]
    fn format_errors_empty_when_all_pass() {
        let report = StartupReport {
            results: vec![
                ProbeResult::Ok { name: "ok1" },
                ProbeResult::Ok { name: "ok2" },
            ],
        };
        assert!(report.is_ok());
        assert_eq!(report.format_errors(), "");
    }

    #[test]
    fn format_errors_shows_failures() {
        let report = StartupReport {
            results: vec![
                ProbeResult::Ok { name: "ok" },
                ProbeResult::Fail(ProbeFailure {
                    name: "port",
                    problem: "Port 8765 is in use".into(),
                    fix: "Use a different port".into(),
                }),
            ],
        };
        assert!(!report.is_ok());
        let errors = report.format_errors();
        assert!(errors.contains("Port 8765 is in use"));
        assert!(errors.contains("Use a different port"));
    }

    #[test]
    fn format_errors_prioritizes_primary_root_cause_before_secondary_findings() {
        let report = StartupReport {
            results: vec![
                ProbeResult::Fail(ProbeFailure {
                    name: "integrity",
                    problem: "SQLite integrity check could not run because the mailbox is busy"
                        .into(),
                    fix: "Stop the running process and retry.".into(),
                }),
                ProbeResult::Fail(ProbeFailure {
                    name: "db-lock",
                    problem: "Database file is exclusively locked by PID 42".into(),
                    fix: "Stop PID 42 or wait for it to finish.".into(),
                }),
            ],
        };

        let errors = report.format_errors();
        let primary_pos = errors
            .find("Primary issue: [db-lock]")
            .expect("primary issue");
        let secondary_pos = errors
            .find("1. [integrity]")
            .expect("secondary integrity finding");
        assert!(
            primary_pos < secondary_pos,
            "expected db-lock to lead the output:\n{errors}"
        );
        assert!(
            errors.contains("Secondary findings: 1 additional failing probe(s)."),
            "expected secondary summary in output:\n{errors}"
        );

        let report = StartupReport {
            results: vec![
                ProbeResult::Fail(ProbeFailure {
                    name: "fd-limit",
                    problem: "descriptor limit too low".into(),
                    fix: "Raise the descriptor limit.".into(),
                }),
                ProbeResult::Fail(ProbeFailure {
                    name: "http-path",
                    problem: "HTTP path must start with '/'".into(),
                    fix: "Use /mcp/.".into(),
                }),
            ],
        };
        assert_eq!(
            report.primary_failure().expect("primary HTTP issue").name,
            "http-path",
            "the named probe priority must apply regardless of report order"
        );
        assert!(
            report
                .format_errors()
                .contains("Primary issue: [http-path]")
        );
    }

    #[test]
    fn probe_failure_display() {
        let fail = ProbeFailure {
            name: "test",
            problem: "something broke".into(),
            fix: "fix it".into(),
        };
        let display = fail.to_string();
        assert!(display.contains("something broke"));
        assert!(display.contains("fix it"));
    }

    #[test]
    fn run_startup_probes_returns_results() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", dir.path().join("storage.sqlite3").display());
        config.storage_root = dir.path().join("storage");
        let report = run_startup_probes(&config);
        // When an existing Agent Mail server is detected on the default port, the
        // preflight defers db-lock + integrity probes (6 results). Otherwise all 8
        // probes run. Both are valid depending on the machine state.
        assert!(
            report.results.len() == 8 || report.results.len() == 6,
            "expected 6 or 8 probes, got {}",
            report.results.len()
        );
    }

    #[test]
    fn startup_probes_accept_first_use_of_nested_storage_root() {
        let dir = tempfile::tempdir().expect("private cold-start fixture");
        let probes = [
            ("http", run_startup_probes as fn(&Config) -> StartupReport),
            ("stdio", run_stdio_startup_probes),
        ];
        for (transport, run_probes) in probes {
            let mut config = default_config();
            config.http_host = "127.0.0.1".into();
            config.http_port = 0;
            config.storage_root = dir.path().join(transport).join("mailbox");
            let database = config.storage_root.join("storage.sqlite3");
            config.database_url = mcp_agent_mail_core::disk::sqlite_url_from_path(&database);
            assert!(!config.storage_root.exists());

            let report = run_probes(&config);

            assert!(report.is_ok(), "{transport} cold startup: {report:?}");
            assert!(config.storage_root.is_dir());
            assert!(
                !database.exists(),
                "preflight must leave database initialization to startup"
            );
        }
    }

    #[test]
    fn startup_probes_distinguish_blocked_storage_and_missing_explicit_database_parent() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("occupied");
        std::fs::write(&blocked, b"unrelated file").unwrap();
        let missing = dir.path().join("not-configured");
        let database = missing.join("mail.sqlite3");
        let mut config = Config {
            storage_root: blocked.join("archive"),
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&database),
            ..default_config()
        };
        for invalid_storage in [true, false] {
            let report = run_stdio_startup_probes(&config);
            let failures = report.failures();
            assert_eq!(
                failures.iter().any(|f| f.name == "storage"
                    && f.problem.contains("not a directory")
                    && f.fix.contains("STORAGE_ROOT")),
                invalid_storage,
                "{report:?}"
            );
            assert!(failures.iter().any(|f| f.name == "database"
                && f.problem.contains("does not exist")
                && f.fix.contains("mail.sqlite3")));
            assert_eq!(std::fs::read(&blocked).unwrap(), b"unrelated file");
            assert!(!missing.exists());
            config.storage_root = dir.path().join("writable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn startup_probes_preserve_database_and_sidecars_in_read_only_storage() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("archive");
        std::fs::create_dir(&root).unwrap();
        let pieces = [
            "storage.sqlite3",
            "storage.sqlite3-wal",
            "storage.sqlite3-shm",
        ];
        for piece in pieces {
            std::fs::write(root.join(piece), piece).unwrap();
        }
        let config = Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &root.join("storage.sqlite3"),
            ),
            storage_root: root.clone(),
            http_host: "127.0.0.1".into(),
            http_port: 0,
            ..default_config()
        };
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
        for check in [run_stdio_startup_probes, run_http_startup_preflight_probes] {
            let _ = take_startup_work_counts();
            let report = check(&config);
            assert!(
                report.failures().iter().any(|failure| {
                    failure.name == "storage" && failure.problem.contains("read-only")
                }),
                "{report:?}"
            );
            assert_eq!(take_startup_work_counts()[0], 0, "unexpected recovery");
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), pieces.len());
            for piece in pieces {
                assert_eq!(std::fs::read(root.join(piece)).unwrap(), piece.as_bytes());
            }
        }
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn run_stdio_startup_probes_omits_http_only_checks() {
        // These probes open the real mailbox; never touch the shared default paths.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", dir.path().join("storage.sqlite3").display());
        config.storage_root = dir.path().join("storage");
        let capture = StartupPhaseCapture::default();
        let report = tracing::subscriber::with_default(capture.clone(), || {
            run_stdio_startup_probes(&config)
        });
        assert_eq!(report.results.len(), 5);
        assert!(!report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok {
                name: "port" | "http-path" | "auth"
            } | ProbeResult::Fail(ProbeFailure {
                name: "port" | "http-path" | "auth",
                ..
            })
        )));
        assert!(report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok { name: "integrity" }
                | ProbeResult::Fail(ProbeFailure {
                    name: "integrity",
                    ..
                })
        )));
        capture.assert_phases(&["storage", "database", "db-lock", "integrity", "fd-limit"]);
    }

    #[test]
    fn run_http_startup_preflight_probes_omits_port_check() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();
        // Private mailbox paths: the probes really run, and the default
        // relative database/storage paths are shared with every other test
        // in this binary that also leaves them at their defaults.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = default_config();
        config.http_port = port;
        config.database_url = format!("sqlite:///{}", dir.path().join("storage.sqlite3").display());
        config.storage_root = dir.path().join("storage");

        let report = run_http_startup_preflight_probes(&config);
        assert!(
            report.is_ok(),
            "preflight report should ignore occupied port"
        );
        assert!(!report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok { name: "port" } | ProbeResult::Fail(ProbeFailure { name: "port", .. })
        )));
        assert!(report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok { name: "http-path" }
                | ProbeResult::Fail(ProbeFailure {
                    name: "http-path",
                    ..
                })
        )));
    }

    #[test]
    fn jwt_without_jwks_or_secret_fails() {
        let mut config = default_config();
        config.http_jwt_enabled = true;
        config.http_jwt_jwks_url = None;
        config.http_jwt_secret = None;
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn jwt_with_secret_passes() {
        let mut config = default_config();
        config.http_jwt_enabled = true;
        config.http_jwt_jwks_url = None;
        config.http_jwt_secret = Some("e2e-secret".into());
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn jwt_with_jwks_passes() {
        let mut config = default_config();
        config.http_jwt_enabled = true;
        config.http_jwt_jwks_url = Some("http://127.0.0.1:1/jwks".into());
        config.http_jwt_secret = None;
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn jwt_secret_with_rs256_fails() {
        let mut config = default_config();
        config.http_jwt_enabled = true;
        config.http_jwt_secret = Some("secret".into());
        config.http_jwt_jwks_url = None;
        config.http_jwt_algorithms = vec!["RS256".into()];
        let result = probe_auth(&config);
        assert!(matches!(result, ProbeResult::Fail(_)));
    }

    #[test]
    fn run_http_startup_preflight_probes_skips_db_sensitive_checks_when_agent_mail_listener_exists()
    {
        let dir = tempfile::tempdir().expect("private handoff fixture");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"alive"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 X-Agent-Mail-Health: 1\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        config.http_port = port;
        config.database_url = format!("sqlite:///{}", dir.path().join("storage.sqlite3").display());
        config.storage_root = dir.path().join("storage");

        let capture = StartupPhaseCapture::default();
        let report = tracing::subscriber::with_default(capture.clone(), || {
            run_http_startup_preflight_probes(&config)
        });
        assert!(
            report.is_ok(),
            "preflight report should defer db-sensitive checks while an Agent Mail listener is present"
        );
        assert!(!report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok { name: "db-lock" }
                | ProbeResult::Fail(ProbeFailure {
                    name: "db-lock",
                    ..
                })
        )));
        assert!(!report.results.iter().any(|result| matches!(
            result,
            ProbeResult::Ok { name: "integrity" }
                | ProbeResult::Fail(ProbeFailure {
                    name: "integrity",
                    ..
                })
        )));
        capture.assert_phases(&[
            "listener-detection",
            "http-path",
            "auth",
            "storage",
            "database",
            "fd-limit",
        ]);

        server_thread.join().expect("join test server");
    }

    // ──────────────────────────────────────────────────────────────────────
    // Port status detection tests (br-7ri2)
    // ──────────────────────────────────────────────────────────────────────

    #[test]
    fn port_status_free_is_usable() {
        let status = PortStatus::Free;
        assert!(status.is_usable());
        assert!(!status.is_agent_mail_server());
    }

    #[test]
    fn port_status_agent_mail_is_usable() {
        let status = PortStatus::AgentMailServer;
        assert!(status.is_usable());
        assert!(status.is_agent_mail_server());
    }

    #[test]
    fn port_status_other_process_not_usable() {
        let status = PortStatus::OtherProcess {
            description: "nginx".into(),
        };
        assert!(!status.is_usable());
        assert!(!status.is_agent_mail_server());
    }

    #[test]
    fn port_status_error_not_usable() {
        let status = PortStatus::Error {
            kind: std::io::ErrorKind::PermissionDenied,
            message: "access denied".into(),
        };
        assert!(!status.is_usable());
        assert!(!status.is_agent_mail_server());
    }

    #[test]
    fn check_port_status_free_on_random_port() {
        // Use port 0 to get a random available port, then check a nearby high port
        // that's almost certainly free
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("listener addr").port();
        drop(listener);

        // The port we just released should be free
        let status = check_port_status("127.0.0.1", port);
        assert!(
            matches!(status, PortStatus::Free),
            "expected Free, got {status:?}"
        );
    }

    #[test]
    fn check_port_status_in_use_by_other_process() {
        // Bind to a random port and keep it held
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("listener addr").port();

        // The port should be detected as in use
        let status = check_port_status("127.0.0.1", port);
        assert!(
            matches!(status, PortStatus::OtherProcess { .. }),
            "expected OtherProcess, got {status:?}"
        );

        // Explicitly drop to release
        drop(listener);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_frozen_agent_mail_server_is_recognised_but_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let tmpdir = dir.path().to_string_lossy().into_owned();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("TMPDIR", tmpdir.as_str())],
            || {
                // The kernel completes connections to it; nothing reads them.
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                assert!(
                    !agent_mail_listener_is_silent("127.0.0.1", port),
                    "a silent process that is not Agent Mail"
                );

                // The hint names this process as the port's Agent Mail server.
                let _ = write_listener_pid_hint("127.0.0.1", port);
                assert!(agent_mail_listener_is_silent("127.0.0.1", port));
                let status = check_port_status("127.0.0.1", port);
                assert!(
                    matches!(status, PortStatus::OtherProcess { .. }),
                    "a server that answers nothing must not be reused, got {status:?}"
                );

                drop(listener);
                assert!(!agent_mail_listener_is_silent("127.0.0.1", port));
            },
        );
    }

    #[test]
    fn port_has_active_listener_returns_true_when_something_is_bound() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("listener addr").port();

        assert!(
            port_has_active_listener("127.0.0.1", port),
            "expected active listener to be detected on 127.0.0.1:{port}"
        );

        drop(listener);
    }

    #[test]
    fn port_has_active_listener_returns_false_when_nothing_is_bound() {
        // Grab a port, release it, then probe: connect() should return
        // ECONNREFUSED because nothing is listening on that address. This
        // is the key signal we use to distinguish a transient AddrInUse
        // (e.g., TIME_WAIT residue after a just-killed server) from a
        // truly-occupied port.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("listener addr").port();
        drop(listener);

        assert!(
            !port_has_active_listener("127.0.0.1", port),
            "expected no active listener on released port 127.0.0.1:{port}"
        );
    }

    #[test]
    fn port_has_active_listener_handles_wildcard_host() {
        // A wildcard bind host (0.0.0.0) is normalized to a loopback target
        // for the connect probe — otherwise the probe would try to reach
        // every local interface. This test pins that behavior: a listener
        // bound to 127.0.0.1 should be visible when probing "0.0.0.0".
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("listener addr").port();

        assert!(
            port_has_active_listener("0.0.0.0", port),
            "expected wildcard-host probe to detect loopback listener on port {port}"
        );

        drop(listener);
    }

    #[test]
    fn check_port_status_detects_agent_mail_server() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"healthy"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 X-Agent-Mail-Health: 1\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        let status = check_port_status("127.0.0.1", port);
        assert!(
            matches!(status, PortStatus::AgentMailServer),
            "expected AgentMailServer, got {status:?}"
        );

        server_thread.join().expect("join test server");
    }

    #[test]
    fn check_port_status_detects_agent_mail_server_for_wildcard_host() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"healthy"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 X-Agent-Mail-Health: 1\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        let status = check_port_status("0.0.0.0", port);
        assert!(
            matches!(status, PortStatus::AgentMailServer),
            "expected AgentMailServer, got {status:?}"
        );

        server_thread.join().expect("join test server");
    }

    #[test]
    fn check_port_status_accepts_raw_ipv6_loopback_host() {
        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            return;
        };
        let port = listener.local_addr().expect("listener addr").port();
        drop(listener);

        let status = check_port_status("::1", port);
        assert!(
            matches!(status, PortStatus::Free),
            "expected Free, got {status:?}"
        );
    }

    #[test]
    fn mcp_probe_tries_all_resolved_addresses() {
        let dead_listener = TcpListener::bind("127.0.0.1:0").expect("bind dead listener");
        let dead_port = dead_listener
            .local_addr()
            .expect("dead listener addr")
            .port();
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0").expect("bind live listener");
        let live_port = live_listener
            .local_addr()
            .expect("live listener addr")
            .port();
        let live_addr = std::net::SocketAddr::from(([127, 0, 0, 1], live_port));
        let dead_addr = std::net::SocketAddr::from(([127, 0, 0, 1], dead_port));

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = live_listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader
                .read_line(&mut request_line)
                .expect("read request line");
            assert_eq!(request_line, "POST /mcp/ HTTP/1.1\r\n");
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"healthy"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 X-Agent-Mail-Health: 1\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        assert!(is_agent_mail_mcp_check_addrs(
            "127.0.0.1",
            live_port,
            "/mcp/",
            [dead_addr, live_addr]
        ));

        server_thread.join().expect("join test server");
    }

    #[test]
    fn signed_mcp_post_405_is_not_treated_as_agent_mail() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept MCP probe");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader
                .read_line(&mut request_line)
                .expect("read request line");
            assert_eq!(request_line, "POST /mcp/ HTTP/1.1\r\n");
            let response = "HTTP/1.1 405 Method Not Allowed\r\n\
                X-Agent-Mail-Health: 1\r\n\
                Content-Length: 0\r\n\
                Connection: close\r\n\
                \r\n";
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        });

        assert!(matches!(
            check_port_status("127.0.0.1", port),
            PortStatus::OtherProcess { .. }
        ));
        server_thread.join().expect("join test server");
    }

    #[test]
    fn check_port_status_uses_normalized_configured_mcp_path() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept MCP probe");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader
                .read_line(&mut request_line)
                .expect("read request line");
            assert_eq!(request_line, "POST /custom/mcp/ HTTP/1.1\r\n");
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let response = "HTTP/1.1 401 Unauthorized\r\n\
                X-Agent-Mail-Health: 1\r\n\
                Content-Length: 0\r\n\
                Connection: close\r\n\
                \r\n";
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        });

        assert!(matches!(
            check_port_status_at_mcp_path("127.0.0.1", port, "custom/mcp"),
            PortStatus::AgentMailServer
        ));
        server_thread.join().expect("join test server");
    }

    #[test]
    fn blocking_mcp_owner_probe_honors_configured_path() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept MCP probe");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader
                .read_line(&mut request_line)
                .expect("read request line");
            assert_eq!(request_line, "POST /custom/owner/ HTTP/1.1\r\n");

            let response = "HTTP/1.1 401 Unauthorized\r\n\
                X-Agent-Mail-Health: 1\r\n\
                Content-Length: 0\r\n\
                Connection: close\r\n\
                \r\n";
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        });

        let config = Config {
            http_host: "127.0.0.1".to_string(),
            http_port: port,
            http_path: "custom/owner".to_string(),
            ..Config::default()
        };
        assert!(probe_agent_mail_mcp_blocking(&config));
        server_thread.join().expect("join test server");
    }

    #[test]
    fn normalize_connect_host_for_health_check_preserves_ipv6_loopback() {
        assert_eq!(
            normalize_connect_host_for_health_check("0.0.0.0"),
            std::borrow::Cow::Borrowed("127.0.0.1")
        );
        assert_eq!(
            normalize_connect_host_for_health_check("::"),
            std::borrow::Cow::Borrowed("[::1]")
        );
        assert_eq!(
            normalize_connect_host_for_health_check("[::]"),
            std::borrow::Cow::Borrowed("[::1]")
        );
    }

    #[test]
    fn parse_content_length_ignores_case_and_whitespace() {
        let headers = "Content-Type: application/json\r\ncontent-length: 18\r\n";
        assert_eq!(parse_content_length(headers), Some(18));
    }

    #[test]
    fn agent_mail_health_signature_header_is_detected() {
        let headers = "Content-Type: application/json\r\nX-Agent-Mail-Health: 1\r\n";
        assert!(has_agent_mail_signature(headers));
    }

    #[test]
    fn server_header_alone_is_not_agent_mail_signature() {
        let headers = "Content-Type: application/json\r\nServer: mcp-agent-mail-test\r\n";
        assert!(!has_agent_mail_signature(headers));
    }

    #[test]
    fn generic_ready_json_without_signature_is_not_agent_mail() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"ready"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        let status = check_port_status("127.0.0.1", port);
        assert!(
            matches!(status, PortStatus::OtherProcess { .. }),
            "expected OtherProcess for unsigned generic ready payload, got {status:?}"
        );

        server_thread.join().expect("join test server");
    }

    #[test]
    fn command_line_signature_rejects_unrelated_processes() {
        assert!(!command_line_has_agent_mail_signature(
            "/usr/bin/python worker.py --label=mcp-agent-mail"
        ));
        assert!(!executable_name_has_agent_mail_signature("python3"));
        assert!(!executable_name_has_agent_mail_signature("node"));
    }

    #[test]
    fn command_line_signature_accepts_am_binary() {
        assert!(command_line_has_agent_mail_signature(
            "/usr/local/bin/am serve"
        ));
        assert!(executable_name_has_agent_mail_signature("am"));
        assert!(executable_name_has_agent_mail_signature("agent-mail"));
    }

    #[test]
    fn command_line_signature_accepts_agent_mail_binary_names() {
        assert!(command_line_has_agent_mail_signature(
            "/usr/local/bin/mcp-agent-mail serve"
        ));
        assert!(command_line_has_agent_mail_signature(
            "/opt/tools/mcp_agent_mail daemon"
        ));
        assert!(command_line_has_agent_mail_signature(
            "/home/ubuntu/.cargo/bin/mcp-agent-mail-cli serve-http"
        ));
        assert!(executable_name_has_agent_mail_signature("mcp-agent-mail"));
        assert!(executable_name_has_agent_mail_signature(
            "mcp-agent-mail-cli"
        ));
        assert!(executable_name_has_agent_mail_signature(
            "mcp_agent_mail.exe"
        ));
        assert!(executable_name_has_agent_mail_signature(
            "mcp_agent_mail_cli.exe"
        ));
    }

    #[test]
    fn stdio_server_command_lines_are_recognized() {
        assert!(command_line_is_stdio_server(
            "/usr/local/bin/am serve-stdio"
        ));
        assert!(command_line_is_stdio_server("am serve-stdio"));
        assert!(command_line_is_stdio_server("/opt/bin/mcp-agent-mail"));
        assert!(command_line_is_stdio_server("mcp-agent-mail --verbose"));
        assert!(!command_line_is_stdio_server("am serve-http --port 8765"));
        assert!(!command_line_is_stdio_server(
            "/usr/local/bin/mcp-agent-mail serve --port 8765"
        ));
        assert!(!command_line_is_stdio_server("am doctor check"));
        assert!(!command_line_is_stdio_server("am"));
        assert!(!command_line_is_stdio_server("python3 serve-stdio"));
        assert!(!command_line_is_stdio_server(""));
    }

    #[test]
    fn only_init_or_a_service_manager_parent_orphans_a_stdio_server() {
        assert!(parent_means_orphaned(Some(1), None));
        assert!(parent_means_orphaned(Some(0), None));
        assert!(parent_means_orphaned(Some(812), Some("systemd")));
        assert!(parent_means_orphaned(Some(812), Some("/sbin/launchd")));
        assert!(!parent_means_orphaned(Some(812), Some("node")));
        assert!(!parent_means_orphaned(Some(812), Some("claude")));
        assert!(!parent_means_orphaned(Some(812), None));
        assert!(!parent_means_orphaned(None, None));
    }

    #[cfg(unix)]
    #[test]
    fn pid_parent_reads_the_parent_of_a_running_process() {
        assert_eq!(
            pid_parent(std::process::id()),
            Some(std::os::unix::process::parent_id())
        );
        // The test harness is no Agent Mail binary.
        assert_eq!(stdio_holder(std::process::id()), StdioHolder::NotStdio);
    }

    #[test]
    fn process_path_prefix_matches_handles_spaces_in_executable_path() {
        let command = "/Applications/Agent Mail.app/Contents/MacOS/mcp-agent-mail serve --no-auth";
        let executable_path = "/Applications/Agent Mail.app/Contents/MacOS/mcp-agent-mail";
        assert!(process_path_prefix_matches(command, executable_path));
        assert!(command_line_starts_with_process_path(
            command,
            executable_path
        ));
    }

    #[test]
    fn process_path_prefix_matches_rejects_partial_prefixes() {
        let command = "/opt/tools/mcp-agent-mail-helper serve";
        assert!(!process_path_prefix_matches(
            command,
            "/opt/tools/mcp-agent-mail"
        ));
    }

    #[test]
    fn parse_ps_output_value_uses_first_nonempty_trimmed_line() {
        assert_eq!(
            parse_ps_output_value(b"\n  /usr/local/bin/mcp-agent-mail  \nignored\n"),
            Some("/usr/local/bin/mcp-agent-mail".to_string())
        );
    }

    #[test]
    fn parse_ss_port_holder_pids_extracts_unique_pids() {
        let output = r#"LISTEN 0 4096 127.0.0.1:8765 0.0.0.0:* users:(("am",pid=1234,fd=7),("helper",pid=5678,fd=8),("am",pid=1234,fd=9))"#;
        assert_eq!(parse_ss_port_holder_pids(output), vec![1234, 5678]);
    }

    #[test]
    fn parse_lsof_port_holder_pids_extracts_unique_pids() {
        let output = "1234\n5678\n1234\n";
        assert_eq!(parse_lsof_port_holder_pids(output), vec![1234, 5678]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_ss_port_holder_pids_for_host_filters_non_matching_hosts() {
        let output = concat!(
            "LISTEN 0 4096 127.0.0.1:8765 0.0.0.0:* users:((\"am\",pid=1234,fd=7))\n",
            "LISTEN 0 4096 127.0.0.2:8765 0.0.0.0:* users:((\"am\",pid=5678,fd=8))\n",
            "LISTEN 0 4096 [::1]:8765 [::]:* users:((\"am\",pid=9999,fd=9))\n"
        );
        assert_eq!(
            parse_ss_port_holder_pids_for_host(output, "127.0.0.1"),
            vec![1234, 9999]
        );
        assert_eq!(
            parse_ss_port_holder_pids_for_host(output, "127.0.0.2"),
            vec![5678, 9999]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_ss_port_holder_pids_for_wildcard_request_matches_specific_conflicting_hosts() {
        let output = concat!(
            "LISTEN 0 4096 127.0.0.1:8765 0.0.0.0:* users:((\"am\",pid=1234,fd=7))\n",
            "LISTEN 0 4096 127.0.0.2:8765 0.0.0.0:* users:((\"am\",pid=5678,fd=8))\n",
            "LISTEN 0 4096 [::1]:8765 [::]:* users:((\"am\",pid=9999,fd=9))\n"
        );
        assert_eq!(
            parse_ss_port_holder_pids_for_host(output, "0.0.0.0"),
            vec![1234, 5678]
        );
        assert_eq!(parse_ss_port_holder_pids_for_host(output, "::"), vec![9999]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_proc_stat_state_extracts_state_after_command_name() {
        assert_eq!(parse_proc_stat_state("123 (am) T 1 2 3 4"), Some('T'));
        assert_eq!(
            parse_proc_stat_state("124 (am worker) t 1 2 3 4"),
            Some('t')
        );
    }

    #[test]
    fn listener_pid_hint_path_sanitizes_host() {
        let path = listener_pid_hint_path("::1", 8765);
        let file_name = path.file_name().expect("file name");
        assert_eq!(file_name.to_string_lossy(), "3a3a31-8765.pid");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_listener_for_pid_requires_one_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let tmpdir = dir.path().to_string_lossy().into_owned();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("TMPDIR", tmpdir.as_str())],
            || {
                let pid = std::process::id();
                assert!(verified_listener_for_pid(pid).is_none());
                let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = first.local_addr().unwrap().port();
                let hint_path = write_listener_pid_hint("127.0.0.1", port);
                let old_hint = ListenerPidHint {
                    pid,
                    exe_path: current_executable_hint_path(),
                    created_epoch_secs: Some(0),
                };
                std::fs::write(hint_path, format_listener_pid_hint(&old_hint)).unwrap();
                assert!(read_listener_pid_hint("127.0.0.1", port).is_none());
                assert_eq!(
                    verified_listener_for_pid(pid),
                    Some(("127.0.0.1".into(), port))
                );
                assert!(verified_listener_for_pid(u32::MAX).is_none());
                let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let _ = write_listener_pid_hint("127.0.0.1", second.local_addr().unwrap().port());
                assert!(
                    verified_listener_for_pid(pid).is_none(),
                    "ambiguous listeners"
                );
                drop(first);
                drop(second);
                assert!(verified_listener_for_pid(pid).is_none(), "stale hints");
            },
        );
    }

    #[test]
    fn listener_pid_hint_path_distinguishes_hosts_that_old_sanitizer_collided() {
        let dotted = listener_pid_hint_path("127.0.0.1", 8765);
        let underscored = listener_pid_hint_path("127_0_0_1", 8765);
        assert_ne!(dotted, underscored);
    }

    #[cfg(unix)]
    #[test]
    fn write_listener_pid_hint_rejects_symlinked_hint_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let tmpdir = dir.path().to_string_lossy().into_owned();
        symlink(outside.path(), dir.path().join(LISTENER_PID_HINT_DIR)).unwrap();

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("TMPDIR", tmpdir.as_str())],
            || {
                let path = write_listener_pid_hint("127.0.0.1", 8765);
                assert_eq!(path, listener_pid_hint_path("127.0.0.1", 8765));
                assert!(
                    !path.exists(),
                    "listener PID hint should not be written through a symlinked hint directory"
                );
                assert!(
                    outside.path().read_dir().unwrap().next().is_none(),
                    "listener PID hint write must not traverse a symlinked directory"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_listener_pid_hint_ignores_symlinked_hint_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let tmpdir = dir.path().to_string_lossy().into_owned();

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("TMPDIR", tmpdir.as_str())],
            || {
                let path = listener_pid_hint_path("127.0.0.1", 8765);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let outside = dir.path().join("outside.pid");
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                std::fs::write(
                    &outside,
                    format_listener_pid_hint(&ListenerPidHint {
                        pid: 4242,
                        exe_path: Some("/usr/bin/am".to_string()),
                        created_epoch_secs: Some(now_secs),
                    }),
                )
                .unwrap();
                symlink(&outside, &path).unwrap();

                assert!(
                    read_listener_pid_hint("127.0.0.1", 8765).is_none(),
                    "symlinked listener PID hint files must be ignored"
                );
            },
        );
    }

    #[test]
    fn write_listener_pid_hint_replaces_existing_hint_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmpdir = dir.path().to_string_lossy().into_owned();

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("TMPDIR", tmpdir.as_str())],
            || {
                let path = listener_pid_hint_path("127.0.0.1", 8765);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let stale_hint = "1\n/usr/bin/other\n1\n";
                std::fs::write(&path, stale_hint).unwrap();

                let written = write_listener_pid_hint("127.0.0.1", 8765);
                assert_eq!(written, path);

                let updated = std::fs::read_to_string(&path).unwrap();
                assert_ne!(updated, stale_hint);
                let hint =
                    parse_listener_pid_hint(&updated).expect("parse refreshed listener PID hint");
                assert_eq!(hint.pid, std::process::id());
                assert!(hint.created_epoch_secs.is_some());
            },
        );
    }

    #[test]
    fn parse_lsof_port_holder_pids_for_host_filters_non_matching_hosts() {
        let output = concat!(
            "p1234\n",
            "nTCP 127.0.0.1:8765 (LISTEN)\n",
            "p5678\n",
            "nTCP 127.0.0.2:8765 (LISTEN)\n",
            "p9999\n",
            "nTCP *:8765 (LISTEN)\n"
        );
        assert_eq!(
            parse_lsof_port_holder_pids_for_host(output, "127.0.0.1"),
            vec![1234, 9999]
        );
        assert_eq!(
            parse_lsof_port_holder_pids_for_host(output, "127.0.0.2"),
            vec![5678, 9999]
        );
    }

    #[test]
    fn listener_host_matches_request_handles_conflicting_listener_hosts() {
        assert!(listener_host_matches_request("*", "127.0.0.1"));
        assert!(listener_host_matches_request("0.0.0.0", "127.0.0.1"));
        assert!(listener_host_matches_request("::", "127.0.0.1"));
        assert!(listener_host_matches_request(
            "::ffff:127.0.0.1",
            "127.0.0.1"
        ));
        assert!(listener_host_matches_request("127.0.0.1", "localhost"));
        assert!(!listener_host_matches_request("127.0.0.2", "127.0.0.1"));
        assert!(listener_host_matches_request("127.0.0.1", "0.0.0.0"));
        assert!(!listener_host_matches_request("127.0.0.1", "::"));
        assert!(!listener_host_matches_request("::1", "0.0.0.0"));
        assert!(listener_host_matches_request("::1", "::"));
    }

    #[test]
    fn wildcard_host_detection_normalizes_configured_host_text() {
        assert!(is_wildcard_host(" 0.0.0.0 "));
        assert!(is_wildcard_host(" [::] "));
        assert!(is_wildcard_host("*"));
        assert!(!is_wildcard_host("127.0.0.1"));
        assert!(!is_wildcard_host("::1"));
    }

    #[test]
    fn probe_port_passes_when_free() {
        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        let mut last_failure: Option<(u16, ProbeResult)> = None;

        // Retry a handful of ephemeral ports to avoid rare race collisions where
        // another process binds the released port between probe setup and check.
        for _ in 0..16 {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
            let port = listener.local_addr().expect("get local addr").port();
            drop(listener);

            config.http_port = port;
            let result = probe_port(&config);
            if matches!(result, ProbeResult::Ok { .. }) {
                return;
            }
            last_failure = Some((port, result));
        }

        if let Some((port, result)) = last_failure {
            panic!("expected Ok after retries, last port={port}, got {result:?}");
        }
    }

    #[test]
    fn probe_port_fails_when_other_process() {
        // Hold a port open
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind to random port");
        let port = listener.local_addr().expect("get local addr").port();

        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        config.http_port = port;

        let result = probe_port(&config);
        assert!(
            matches!(result, ProbeResult::Fail(_)),
            "expected Fail, got {result:?}"
        );

        drop(listener);
    }

    #[test]
    fn probe_port_fails_when_agent_mail_server_running() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();

        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                let bytes = reader.read_line(&mut line).expect("read request line");
                if bytes == 0 || line == "\r\n" {
                    break;
                }
            }

            let body = r#"{"status":"healthy"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Server: mcp-agent-mail-test\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write health response");
            stream.flush().expect("flush health response");
        });

        let mut config = default_config();
        config.http_host = "127.0.0.1".into();
        config.http_port = port;

        let result = probe_port(&config);
        assert!(
            matches!(result, ProbeResult::Fail(_)),
            "expected Fail, got {result:?}"
        );

        server_thread.join().expect("join test server");
    }

    // -----------------------------------------------------------------------
    // probe_integrity tests
    // -----------------------------------------------------------------------

    #[test]
    fn probe_integrity_skipped_when_disabled() {
        let mut config = default_config();
        config.integrity_check_on_startup = false;
        let result = probe_integrity(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn probe_integrity_passes_for_memory_db() {
        let mut config = default_config();
        config.database_url = "sqlite:///:memory:".into();
        let result = probe_integrity(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }));
    }

    #[test]
    fn probe_integrity_refuses_archive_only_recovery_of_corrupt_db() {
        // Recovery admission is process-wide, even for distinct fixture paths.
        const TEST: &str =
            "startup_checks::tests::probe_integrity_refuses_archive_only_recovery_of_corrupt_db";
        if crate::tests::run_prepared_http_test_in_child(TEST) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corrupt.db");
        let storage_root = dir.path().join("storage");

        // Write corrupt data.
        std::fs::write(&db_path, b"not-a-sqlite-db").unwrap();

        // Create archive with a project.
        let proj = storage_root.join("projects").join("test");
        let agent_dir = proj.join("agents").join("RedFox");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"RedFox","role":"Tester","model":"test","registered_ts":"2026-01-01T00:00:00"}"#,
        )
        .unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;

        reset_probe_recovery_attempt_count();
        let result = probe_integrity(&config);
        let ProbeResult::Fail(failure) = result else {
            panic!("archive-only recovery must not silently reset the mailbox: {result:?}");
        };
        assert!(
            failure.problem.contains("--allow-state-loss"),
            "startup must retain the state-loss refusal: {}",
            failure.problem
        );
        assert!(failure.fix.contains("--dry-run --json"));
        assert!(failure.fix.contains("verified backup"));
        assert_eq!(
            probe_recovery_attempt_count(),
            0,
            "a terminal DB-owned refusal must not trigger a second server-owned recovery"
        );
        assert_eq!(
            std::fs::read(&db_path).unwrap(),
            b"not-a-sqlite-db",
            "the unreadable source must remain available at its original path"
        );
        assert!(
            !dir.path()
                .join(".mcp-agent-mail-recovery-receipts")
                .exists(),
            "a refused candidate must not publish a promotion receipt"
        );
        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("corrupt.db.reconstruct-failed-")),
            "the completed but refused candidate must be retained for review"
        );
    }

    #[test]
    fn probe_integrity_recovers_corrupt_db_without_archive() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corrupt_no_archive.db");

        // Write corrupt data.
        std::fs::write(&db_path, b"not-a-sqlite-db").unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        // storage_root is default (nonexistent) so no archive is available.
        config.storage_root = dir.path().join("no-storage");

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { .. }),
            "probe_integrity should reinit from scratch when no archive; got: {result:?}"
        );
    }

    #[test]
    fn probe_integrity_does_not_retry_database_owned_recovery_failure() {
        const TEST: &str =
            "startup_checks::tests::probe_integrity_does_not_retry_database_owned_recovery_failure";
        if crate::tests::run_prepared_http_test_in_child(TEST) {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("single_recovery_attempt.db");
        std::fs::write(&db_path, b"not-a-sqlite-db").expect("write corrupt db");

        // The DB-owned recovery gets far enough to arm its durable breaker,
        // then fails deterministically while creating the forensic bundle.
        // A second server-owned attempt would replace the original terminal
        // error with `Automatic recovery failed for ...` and charge this one
        // startup probe against recovery admission twice.
        std::fs::write(dir.path().join("doctor"), b"blocks doctor directory")
            .expect("block forensic bundle directory");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("missing-storage-root");

        reset_probe_recovery_attempt_count();
        let result = probe_integrity(&config);
        let ProbeResult::Fail(failure) = result else {
            panic!("failed DB-owned recovery must fail startup: {result:?}");
        };
        assert!(
            failure
                .problem
                .starts_with("Startup integrity recovery failed for "),
            "the original DB-owned recovery failure must be retained: {}",
            failure.problem
        );
        assert!(
            failure
                .problem
                .contains("failed to create mailbox forensic bundle"),
            "the terminal failure must retain the first recovery attempt's root cause: {}",
            failure.problem
        );
        assert!(
            !failure
                .problem
                .starts_with("Automatic recovery failed for "),
            "the server must not replace the terminal DB-owned failure with a second recovery result: {}",
            failure.problem
        );
        assert_eq!(
            probe_recovery_attempt_count(),
            0,
            "a terminal DB-owned recovery failure must not invoke the server recovery entrypoint"
        );

        let breaker = mcp_agent_mail_db::recovery_breaker::load(&db_path)
            .expect("load recovery breaker")
            .expect("failed recovery must persist breaker state");
        assert_eq!(
            breaker.consecutive_failures, 1,
            "one startup integrity probe must account exactly one failed recovery attempt"
        );
    }

    #[test]
    fn probe_integrity_passes_healthy_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("healthy.db");

        // Create a valid SQLite DB.
        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw("CREATE TABLE t(x TEXT)").unwrap();
        drop(conn);

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { .. }),
            "healthy DB should pass probe_integrity; got: {result:?}"
        );
    }

    #[test]
    fn probe_integrity_preserves_archive_writability_probe_artifact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("storage.sqlite3");
        let storage_root = dir.path().join("archive");
        std::fs::create_dir(&storage_root).expect("archive root");
        let probe_path = storage_root.join(".write_probe");
        let original = b"pre-existing archive artifact: do not overwrite or remove";
        std::fs::write(&probe_path, original).expect("preserve archive sentinel");
        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open database");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize real mailbox schema");
        drop(conn);

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;
        let _ = take_startup_work_counts();

        let result = probe_integrity(&config);
        assert!(matches!(result, ProbeResult::Ok { .. }), "{result:?}");
        assert_eq!(
            take_startup_work_counts(),
            [1, 1, 1, 0],
            "integrity, archive drift and ID-floor checks must still run"
        );
        assert_eq!(
            std::fs::read(&probe_path).expect("archive artifact must survive startup"),
            original,
            "post-integrity inventory checking must not run unrelated writability probes"
        );
    }

    #[test]
    fn stdio_startup_probes_preserve_sqlite_family_when_breaker_is_malformed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("storage.sqlite3");
        let wal_path = db_path.with_file_name("storage.sqlite3-wal");
        let shm_path = db_path.with_file_name("storage.sqlite3-shm");
        let breaker_path = mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(&db_path);
        let db_bytes = b"not-a-sqlite-database";
        let wal_bytes = vec![0_u8; mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize];
        let shm_bytes = b"stale-shm";
        std::fs::write(&db_path, db_bytes).expect("write corrupt db");
        std::fs::write(&wal_path, &wal_bytes).expect("write wal");
        std::fs::write(&shm_path, shm_bytes).expect("write shm");
        std::fs::write(&breaker_path, b"malformed breaker authority")
            .expect("write malformed breaker");
        let breaker_bytes = std::fs::read(&breaker_path).expect("read breaker before startup");
        let breaker_lock_path = mcp_agent_mail_db::recovery_breaker::breaker_lock_path(&db_path);
        assert!(
            std::fs::symlink_metadata(&breaker_lock_path).is_err(),
            "fixture must begin without a breaker-election artifact"
        );

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("storage");

        let report = run_stdio_startup_probes(&config);
        let failure = report
            .failures()
            .into_iter()
            .find(|failure| failure.name == "integrity")
            .unwrap_or_else(|| {
                panic!("malformed breaker authority must fail startup closed: {report:?}")
            });
        assert!(
            failure
                .problem
                .contains("durable recovery-breaker state could not be trusted"),
            "startup should surface the durable admission refusal: {}",
            failure.problem
        );
        assert_eq!(
            std::fs::read(&db_path).expect("read db after refused recovery"),
            db_bytes.to_vec(),
            "refused startup recovery must preserve the primary bytes"
        );
        assert_eq!(
            std::fs::read(&wal_path).expect("read wal after refused recovery"),
            wal_bytes,
            "refused startup recovery must preserve the WAL bytes and name"
        );
        assert_eq!(
            std::fs::read(&shm_path).expect("read shm after refused recovery"),
            shm_bytes.to_vec(),
            "refused startup recovery must preserve the SHM bytes and name"
        );
        assert_eq!(
            std::fs::read(&breaker_path).expect("read breaker after refused recovery"),
            breaker_bytes,
            "startup must not rewrite malformed breaker authority"
        );
        assert!(
            std::fs::symlink_metadata(&breaker_lock_path).is_err(),
            "authoritative refusal must not create a breaker-election artifact"
        );

        let renamed_family_members = std::fs::read_dir(dir.path())
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                name.starts_with("storage.sqlite3.corrupt-")
                    || name.starts_with("storage.sqlite3-wal.")
                    || name.starts_with("storage.sqlite3-shm.")
            })
            .collect::<Vec<_>>();
        assert!(
            renamed_family_members.is_empty(),
            "refused startup recovery must not create renamed family members: {renamed_family_members:?}"
        );
    }

    #[test]
    fn stdio_startup_probes_refuse_tripped_breaker_before_opening_damaged_wal_family() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tripped-before-open.sqlite3");
        {
            let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                .expect("create healthy primary");
            conn.execute_raw("PRAGMA journal_mode = DELETE;")
                .expect("detach fixture WAL mode");
            conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .expect("initialize primary schema");
        }
        let db_bytes = std::fs::read(&db_path).expect("read primary before startup");
        let wal_path = db_path.with_file_name("tripped-before-open.sqlite3-wal");
        let shm_path = db_path.with_file_name("tripped-before-open.sqlite3-shm");
        std::fs::write(&wal_path, b"truncated-wal").expect("write truncated WAL");
        std::fs::write(&shm_path, b"coordination-shm").expect("write SHM fixture");
        let breaker_config = mcp_agent_mail_db::recovery_breaker::config_from_env();
        let breaker_state = mcp_agent_mail_db::recovery_breaker::RecoveryBreakerState {
            schema: 1,
            db_fingerprint: mcp_agent_mail_db::recovery_breaker::fingerprint_db(&db_path),
            consecutive_failures: breaker_config.max_consecutive_failures,
            last_failure_unix: i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock after epoch")
                    .as_secs(),
            )
            .unwrap_or(i64::MAX),
            last_failure_reason: "startup fixture is circuit-broken".to_string(),
            tripped: true,
            attempt_in_progress: false,
        };
        mcp_agent_mail_db::recovery_breaker::store(&db_path, &breaker_state)
            .expect("store tripped breaker");
        let breaker_path = mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(&db_path);
        let breaker_lock_path = mcp_agent_mail_db::recovery_breaker::breaker_lock_path(&db_path);
        let breaker_bytes = std::fs::read(&breaker_path).expect("read breaker before startup");
        assert!(
            std::fs::symlink_metadata(&breaker_lock_path).is_err(),
            "fixture must begin without a breaker-election artifact"
        );

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("storage");

        mcp_agent_mail_db::pool::recovery_admission().reset();
        reset_probe_recovery_attempt_count();
        let report = run_stdio_startup_probes(&config);
        let failure = report
            .failures()
            .into_iter()
            .find(|failure| failure.name == "integrity")
            .unwrap_or_else(|| {
                panic!("tripped breaker must fail startup before SQLite opens: {report:?}")
            });
        assert!(
            failure.problem.contains("circuit-broken"),
            "startup should surface the durable circuit refusal: {}",
            failure.problem
        );
        assert_eq!(
            probe_recovery_attempt_count(),
            0,
            "the server recovery entrypoint must not run after DB admission refuses"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), db_bytes);
        assert_eq!(std::fs::read(&wal_path).unwrap(), b"truncated-wal");
        assert_eq!(std::fs::read(&shm_path).unwrap(), b"coordination-shm");
        assert_eq!(std::fs::read(&breaker_path).unwrap(), breaker_bytes);
        assert!(
            std::fs::symlink_metadata(&breaker_lock_path).is_err(),
            "authoritative refusal must not create a breaker-election artifact"
        );
        let renamed_family_members = std::fs::read_dir(dir.path())
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                name.starts_with("tripped-before-open.sqlite3.corrupt-")
                    || name.starts_with("tripped-before-open.sqlite3-wal.")
                    || name.starts_with("tripped-before-open.sqlite3-shm.")
            })
            .collect::<Vec<_>>();
        assert!(
            renamed_family_members.is_empty(),
            "refused startup must not publish family or forensic artifacts: {renamed_family_members:?}"
        );
        mcp_agent_mail_db::pool::recovery_admission().reset();
    }

    #[test]
    fn probe_integrity_tolerates_header_only_wal_before_pool_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("header_only_wal.db");
        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize base schema");
        drop(conn);
        mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&db_path)
            .expect("checkpoint seeded db before adding header-only wal");

        let wal_path = db_path.with_file_name("header_only_wal.db-wal");
        let shm_path = db_path.with_file_name("header_only_wal.db-shm");
        std::fs::write(
            &wal_path,
            vec![0_u8; mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize],
        )
        .expect("write header-only wal");
        std::fs::write(&shm_path, b"stale-shm").expect("write stale shm");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("storage");

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { .. }),
            "startup integrity should clean header-only WAL and continue: {result:?}"
        );

        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS count FROM sqlite_master WHERE type = 'table' AND name = 'projects'",
                &[],
            )
            .expect("query db after startup integrity");
        assert_eq!(
            rows[0].get_named::<i64>("count").expect("table count"),
            1,
            "startup integrity should preserve the healthy main database"
        );
    }

    #[test]
    fn probe_integrity_waits_for_mailbox_activity_lock_release() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("busy.db");
        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize mailbox schema");
        drop(conn);

        let shared_lock = acquire_mailbox_activity_lock_for_database_url(
            &format!("sqlite:///{}", db_path.display()),
            MailboxActivityLockMode::Shared,
        )
        .expect("acquire shared mailbox activity lock");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("storage");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let releaser = std::thread::spawn(move || {
            let started = started_rx.recv_timeout(Duration::from_secs(5));
            // Exceed the old eight-attempt/1.05s budget after the probe enters
            // lock admission, rather than depending on thread scheduling.
            std::thread::sleep(Duration::from_millis(1_500));
            drop(shared_lock);
            started.expect("probe reached lock admission");
        });
        let mut started_tx = Some(started_tx);

        reset_probe_recovery_attempt_count();
        let result = probe_integrity_with_cancellation(&config, &mut || {
            if let Some(tx) = started_tx.take() {
                tx.send(()).expect("announce lock admission");
            }
            false
        });
        releaser.join().expect("lock releaser");
        assert!(
            matches!(result, ProbeResult::Ok { name: "integrity" }),
            "probe must wait for legitimate activity and then check integrity: {result:?}"
        );
        assert_eq!(probe_recovery_attempt_count(), 0);
    }

    #[test]
    fn probe_integrity_rechecks_missing_primary_after_activity_lock_wait() {
        let dir = tempfile::tempdir().expect("private mailbox fixture");
        let db_path = dir.path().join("created-during-wait.db");
        let storage_root = dir.path().join("storage");
        std::fs::create_dir_all(storage_root.join("projects")).expect("archive directory");
        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;
        let writer_lock = acquire_mailbox_activity_lock_for_database_url(
            &config.database_url,
            MailboxActivityLockMode::Exclusive,
        )
        .expect("hold initializer's activity lock");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("probe reached lock admission with a missing primary");
            let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                .expect("initializer creates primary while holding activity lock");
            conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .expect("initialize mailbox schema");
            drop(conn);
            drop(writer_lock);
        });
        let mut started_tx = Some(started_tx);

        reset_probe_recovery_attempt_count();
        let result = probe_integrity_with_cancellation(&config, &mut || {
            if let Some(tx) = started_tx.take() {
                tx.send(()).expect("announce lock admission");
            }
            false
        });
        writer.join().expect("mailbox initializer");
        assert!(
            matches!(result, ProbeResult::Ok { name: "integrity" }),
            "the newly initialized primary must be checked, not reconstructed: {result:?}"
        );
        assert_eq!(
            probe_recovery_attempt_count(),
            0,
            "pre-lock missing-primary evidence cannot authorize recovery"
        );
    }

    #[test]
    fn probe_integrity_reports_activity_lock_io_errors_without_retrying() {
        let dir = tempfile::tempdir().expect("private mailbox fixture");
        let db_path = dir.path().join("unavailable.db");
        std::fs::create_dir(db_path.with_file_name("unavailable.db.activity.lock"))
            .expect("directory cannot be opened as a lock file, even by root");
        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = dir.path().join("storage");
        let mut checkpoints = 0;

        let result = probe_integrity_with_cancellation(&config, &mut || {
            checkpoints += 1;
            // Bound a regression that accidentally treats every I/O error as
            // contention, while retaining the real lock-file open failure.
            checkpoints > 1
        });

        assert_eq!(checkpoints, 1, "permanent I/O failure must not retry");
        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "integrity", ref problem, .. }) if problem.contains("Failed to acquire mailbox activity lock") && !problem.contains("cancelled")),
            "the real lock-file error must remain visible: {result:?}"
        );
    }

    /// GH#441: a crash or a restore took the newest rows from the database,
    /// while the archive kept the reservations that those rows recorded.
    #[test]
    fn startup_does_not_reissue_reservation_ids_that_the_archive_holds() {
        use asupersync::{Cx, Outcome};
        use fastmcp_core::block_on;
        use mcp_agent_mail_db::{DbPool, queries};
        use mcp_agent_mail_storage::StorageError;

        const PROJECT: &str = "/data/projects/am-reservation-reissue";

        fn ok<T: fmt::Debug, E: fmt::Debug>(outcome: Outcome<T, E>) -> T {
            match outcome {
                Outcome::Ok(value) => value,
                other => panic!("fixture step failed: {other:?}"),
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let config_for = |database: &str| {
            let mut config = default_config();
            config.database_url = format!("sqlite:///{}", dir.path().join(database).display());
            config.storage_root = dir.path().join("archive");
            config
        };
        let open = |config: &Config| {
            DbPool::new(&DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                warmup_connections: 0,
                ..DbPoolConfig::default()
            })
            .expect("open pool")
        };
        let cx = Cx::for_testing();
        // Reserve one path and publish it to the archive, as a tool call does.
        let reserve = |config: &Config, agent: &str, path: &str| {
            let pool = open(config);
            let project = ok(block_on(queries::ensure_project(&cx, &pool, PROJECT)));
            let project_id = project.id.expect("project id");
            let owner = ok(block_on(queries::register_agent(
                &cx, &pool, project_id, agent, "test", "test", None, None, None,
            )));
            let row = ok(block_on(queries::create_file_reservations(
                &cx,
                &pool,
                project_id,
                owner.id.expect("agent id"),
                &[path],
                3_600,
                true,
                "reissue",
            )))
            .remove(0);
            let archive = mcp_agent_mail_storage::ensure_archive(config, &project.slug)
                .expect("project archive");
            let published = mcp_agent_mail_storage::write_file_reservation_record(
                &archive,
                config,
                &serde_json::json!({
                    "id": row.id,
                    "project": PROJECT,
                    "agent": agent,
                    "path_pattern": path,
                    "exclusive": true,
                    "reason": row.reason,
                    "created_ts": mcp_agent_mail_db::micros_to_iso(row.created_ts),
                    "expires_ts": mcp_agent_mail_db::micros_to_iso(row.expires_ts),
                    "revision": row.revision,
                    "db_generation": ok(block_on(queries::db_generation_id(&cx, &pool))),
                }),
            );
            (row.id, published)
        };

        // Two copies of the database from before the reservations.
        let live = config_for("live.sqlite3");
        let pool = open(&live);
        ok(block_on(queries::ensure_project(&cx, &pool, PROJECT)));
        assert!(ok(block_on(queries::db_generation_id(&cx, &pool))).is_some());
        drop(pool);
        let live_path = dir.path().join("live.sqlite3");
        let conn = mcp_agent_mail_db::DbConn::open_file(live_path.to_string_lossy().as_ref())
            .expect("open live database");
        conn.execute_raw("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint before copying");
        drop(conn);
        for copy in ["unchecked.sqlite3", "restored.sqlite3"] {
            std::fs::copy(&live_path, dir.path().join(copy)).expect("copy database");
        }
        for (path, id) in [("src/one.rs", 1), ("src/two.rs", 2)] {
            let (reserved, published) = reserve(&live, "GreenLake", path);
            assert_eq!(reserved, Some(id));
            published.expect("publish a new reservation");
        }

        // Control: without the startup check the first id is issued again.
        let (reissued, refused) = reserve(&config_for("unchecked.sqlite3"), "BlueLake", "src/b.rs");
        assert_eq!(reissued, Some(1));
        assert!(
            matches!(
                refused,
                Err(StorageError::ReservationPublicationConflict { id: 1, .. })
            ),
            "{refused:?}"
        );

        let restored = config_for("restored.sqlite3");
        let result = probe_integrity(&restored);
        assert!(matches!(result, ProbeResult::Ok { .. }), "{result:?}");
        let (reserved, published) = reserve(&restored, "BlueLake", "src/b.rs");
        assert_eq!(reserved, Some(3), "ids 1 and 2 belong to GreenLake");
        published.expect("the archive accepts a new id");
    }

    #[test]
    fn probe_integrity_recovers_when_archive_is_ahead_of_healthy_db() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("healthy_but_stale.db");
        let storage_root = tmp.path().join("storage");

        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&messages_dir).unwrap();
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"Alice","program":"coder","model":"test","registered_ts":"2026-03-22T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__first__1.md"),
            r#"---json
{
  "id": 1,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "First copy",
  "importance": "normal",
  "created_ts": "2026-03-22T12:00:00Z"
}
---

first body
"#,
        )
        .unwrap();

        mcp_agent_mail_db::reconstruct_from_archive(&db_path, &storage_root)
            .expect("seed initial reconstructed db");

        std::fs::write(
            messages_dir.join("2026-03-22T12-05-00Z__second__2.md"),
            r#"---json
{
  "id": 2,
  "from": "Alice",
  "to": ["Carol"],
  "subject": "Archive only",
  "importance": "urgent",
  "created_ts": "2026-03-22T12:05:00Z"
}
---

second body
"#,
        )
        .unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = storage_root;

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { .. }),
            "archive-ahead healthy db should be auto-reconciled; got: {result:?}"
        );

        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM messages",
                &[],
            )
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("count").expect("message count"), 2);
        assert_eq!(rows[0].get_named::<i64>("max_id").expect("max id"), 2);
    }

    #[cfg(unix)]
    #[test]
    fn probe_integrity_does_not_recover_from_archive_through_symlinked_storage_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corrupt.db");
        let real_storage_root = dir.path().join("real-storage");
        let linked_storage_root = dir.path().join("linked-storage");

        std::fs::write(&db_path, b"not-a-sqlite-db").unwrap();

        let proj = real_storage_root.join("projects").join("test");
        let agent_dir = proj.join("agents").join("RedFox");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"RedFox","role":"Tester","model":"test","registered_ts":"2026-01-01T00:00:00"}"#,
        )
        .unwrap();
        symlink(&real_storage_root, &linked_storage_root).unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());
        config.storage_root = linked_storage_root;

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Ok { .. }),
            "probe_integrity should still recover without trusting a symlinked archive root: {result:?}"
        );

        let conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref()).unwrap();
        let table_rows = conn
            .query_sync(
                "SELECT COUNT(*) AS count FROM sqlite_master WHERE type = 'table' AND name = 'projects'",
                &[],
            )
            .unwrap();
        let has_projects_table = table_rows[0]
            .get_named::<i64>("count")
            .expect("projects table count")
            > 0;
        if has_projects_table {
            let rows = conn
                .query_sync("SELECT COUNT(*) AS count FROM projects", &[])
                .unwrap();
            assert_eq!(
                rows[0].get_named::<i64>("count").expect("project count"),
                0,
                "startup recovery must not import archive state through a symlinked storage root"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn probe_integrity_rejects_symlinked_database_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_db = dir.path().join("real-corrupt.db");
        let linked_db = dir.path().join("linked-corrupt.db");
        std::fs::write(&real_db, b"not-a-sqlite-db").unwrap();
        symlink(&real_db, &linked_db).unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", linked_db.display());

        let result = probe_integrity(&config);
        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "integrity", ref problem, .. }) if problem.contains("must not be a symlink")),
            "symlinked database path should fail integrity probe: {result:?}"
        );
        assert_eq!(std::fs::read(&real_db).unwrap(), b"not-a-sqlite-db");
        assert!(
            std::fs::symlink_metadata(&linked_db)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn integrity_busy_probe_failure_mentions_busy_database() {
        let mut config = default_config();
        config.database_url = "sqlite:///tmp/test-busy.sqlite3".into();

        let result = integrity_busy_probe_failure(&config, "database is busy");
        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "integrity", ref problem, ref fix }) if problem.contains("Integrity probe blocked") && problem.contains("concurrent writer, recovery owner, or file lock") && fix.contains("Wait for the current mailbox owner")),
            "busy integrity failures should point users at live lock holders; got: {result:?}"
        );
    }

    #[test]
    fn integrity_busy_probe_failure_mentions_mailbox_activity_lock_root_cause() {
        let mut config = default_config();
        config.database_url = "sqlite:///tmp/test-mailbox-lock.sqlite3".into();

        let detail = "mailbox activity lock is busy for storage root /tmp/mail (shared lock /tmp/mail/.mailbox.activity.lock): another Agent Mail runtime or mutating `am doctor` operation is already active";
        let result = integrity_busy_probe_failure(&config, detail);
        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { ref problem, .. }) if problem.contains("mailbox activity lock is already held by another Agent Mail runtime or mutating `am doctor` command")),
            "mailbox activity contention should be called out explicitly: {result:?}"
        );
    }

    #[test]
    fn classify_integrity_open_root_cause_mentions_permissions() {
        let detail = classify_integrity_open_root_cause("Permission denied (os error 13)");
        assert!(
            detail.contains("filesystem permissions blocked opening the SQLite mailbox"),
            "unexpected open-failure classification: {detail}"
        );
    }

    #[test]
    fn classify_recovery_failure_root_cause_mentions_competing_owner() {
        let detail = classify_recovery_failure_root_cause(
            "mailbox mutation refused for /tmp/storage.sqlite3: split-brain detected; wait for the active owner to finish instead of competing recovery",
        );
        assert!(
            detail.contains("another process still owns the mailbox"),
            "unexpected recovery-failure classification: {detail}"
        );
    }

    // -----------------------------------------------------------------------
    // probe_db_lock tests
    // -----------------------------------------------------------------------

    #[test]
    fn probe_db_lock_passes_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("available.db");
        std::fs::write(&db_path, b"data").unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());

        let result = probe_db_lock(&config);
        assert!(matches!(result, ProbeResult::Ok { name: "db-lock" }));
    }

    #[test]
    fn probe_db_lock_passes_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("missing.db");

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());

        let result = probe_db_lock(&config);
        assert!(matches!(result, ProbeResult::Ok { name: "db-lock" }));
    }

    #[test]
    fn probe_db_lock_fails_when_locked() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("locked.db");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&db_path)
            .unwrap();
        file.lock_exclusive().unwrap();

        let mut config = default_config();
        config.database_url = format!("sqlite:///{}", db_path.display());

        let result = probe_db_lock(&config);
        assert!(
            matches!(result, ProbeResult::Fail(ProbeFailure { name: "db-lock", ref problem, .. }) if problem.contains("DB lock probe blocked for")),
            "locked database should identify the db-lock probe as the failing surface: {result:?}"
        );

        config.storage_root = dir.path().join("untouched");
        let refusal = preflight_mailbox_recovery(&config).unwrap_err();
        assert_eq!(refusal.name, "db-lock");
        assert!(refusal.fix.contains("am doctor locks"));
        assert!(!refusal.fix.contains("kill"));
        assert!(!config.storage_root.exists());
        file.unlock().unwrap();
    }

    // ── Recovery context ─────────────────────────────────────────────────

    #[test]
    fn recovery_context_is_silent_when_the_database_directory_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("missing");
        let config = Config {
            database_url: format!("sqlite:///{}", storage.join("storage.sqlite3").display()),
            storage_root: storage,
            ..default_config()
        };
        assert_eq!(format_recovery_context(&config), None);
        assert!(!config.storage_root.exists());
    }

    #[test]
    fn recovery_context_still_reports_an_unreadable_database_file() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("storage.sqlite3");
        std::fs::write(&db_path, b"not a sqlite database, just bytes").unwrap();
        let config = Config {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root: dir.path().to_owned(),
            ..default_config()
        };
        let context = format_recovery_context(&config)
            .expect("an unreadable database file still gets recovery context");
        assert!(context.contains("Mode:"), "{context}");
        let report = StartupReport {
            results: vec![recovery_failure(&config, "damaged".into(), "Preserve data")],
        };
        let errors = report.format_errors();
        assert!(errors.contains("Recovery context:"), "{errors}");
        assert!(!errors.contains("repair --yes"), "{errors}");
    }

    #[test]
    fn recovery_context_never_diagnoses_an_unrelated_mailbox_on_preflight_failure() {
        let dir = tempfile::tempdir().unwrap();
        let decoy = dir.path().join("storage.sqlite3");
        std::fs::write(&decoy, b"unrelated invalid database").unwrap();
        let db_url = format!("sqlite:///{}", decoy.display());
        let storage_str = dir.path().to_string_lossy().into_owned();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", db_url.as_str()),
                ("STORAGE_ROOT", storage_str.as_str()),
            ],
            || {
                for name in ["storage", "database", "db-lock", "integrity"] {
                    let report = StartupReport {
                        results: vec![ProbeResult::Fail(ProbeFailure {
                            name,
                            problem: "Permission denied".into(),
                            fix: "Check permissions".into(),
                        })],
                    };
                    let errors = report.format_errors();
                    assert!(errors.contains("Check permissions"), "{errors}");
                    assert!(!errors.contains("Recovery context:"), "{errors}");
                    assert!(!errors.contains("corrupt"), "{errors}");
                    assert!(!errors.contains("repair"), "{errors}");
                }
                assert_eq!(
                    std::fs::read(&decoy).unwrap(),
                    b"unrelated invalid database"
                );
            },
        );
    }

    // ── Recovery elapsed formatting tests (br-rqv3i.7) ──────────────────

    #[test]
    fn format_recovery_elapsed_seconds() {
        assert_eq!(super::format_recovery_elapsed(0), "0s");
        assert_eq!(super::format_recovery_elapsed(45), "45s");
        assert_eq!(super::format_recovery_elapsed(59), "59s");
    }

    #[test]
    fn format_recovery_elapsed_minutes() {
        assert_eq!(super::format_recovery_elapsed(60), "1m");
        assert_eq!(super::format_recovery_elapsed(90), "1m 30s");
        assert_eq!(super::format_recovery_elapsed(155), "2m 35s");
    }

    #[test]
    fn format_recovery_elapsed_hours() {
        assert_eq!(super::format_recovery_elapsed(3600), "1h 0m");
        assert_eq!(super::format_recovery_elapsed(4320), "1h 12m");
        assert_eq!(super::format_recovery_elapsed(7200), "2h 0m");
    }
}
